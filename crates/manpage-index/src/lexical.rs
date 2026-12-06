//! BM25 search over chunks, with exact flag matching and hard filters.

use std::path::Path;

use manpage_parser::{ManPage, ManSectionChunk};
use tantivy::collector::TopDocs;
use tantivy::query::{BooleanQuery, Occur, Query, TermSetQuery};
use tantivy::schema::Value;
use tantivy::{Index, IndexReader, IndexWriter, ReloadPolicy, TantivyDocument, Term, doc};

use crate::query::{SearchRequest, SectionFilter};
use crate::schema::{self, Fields};
use crate::{Error, Result};

/// How much memory the writer may use before flushing a segment.
const WRITER_BUDGET: usize = 128 * 1024 * 1024;

/// Flags carried per chunk in a search response. A chunk like tar(1)'s
/// `OPTIONS` names 127 flags; sending them all would defeat the point.
const MAX_HIT_FLAGS: usize = 12;

/// How many documents to fetch per chunk wanted.
///
/// A chunk is one document plus one per flag entry, and a query about an
/// option matches several of a page's entries at once, so asking for exactly
/// as many documents as chunks wanted returns far fewer chunks than that.
/// 4 is what the vector store uses for the identical problem.
const DOCUMENTS_PER_CHUNK: usize = 4;

pub struct LexicalIndex {
    index: Index,
    reader: IndexReader,
    fields: Fields,
    confining: bool,
}

impl LexicalIndex {
    /// Open the index in `dir`, creating it when absent.
    pub fn open(dir: &Path) -> Result<Self> {
        std::fs::create_dir_all(dir).map_err(|source| Error::Io {
            path: dir.to_path_buf(),
            source,
        })?;

        let directory =
            tantivy::directory::MmapDirectory::open(dir).map_err(tantivy::TantivyError::from)?;
        let index = if Index::exists(&directory).map_err(tantivy::TantivyError::from)? {
            Index::open(directory)?
        } else {
            let (schema, _) = schema::build();
            Index::create(directory, schema, tantivy::IndexSettings::default())?
        };

        let fields = schema::fields_of(&index.schema())?;
        let reader = index
            .reader_builder()
            .reload_policy(ReloadPolicy::Manual)
            .try_into()?;
        Ok(Self {
            index,
            reader,
            fields,
            confining: false,
        })
    }

    /// Whether this index can carry environment labels at all.
    ///
    /// False for a tantivy directory written before the field existed: the
    /// schema lives in the directory and [`Index::open`] uses the one it
    /// finds, so the field cannot be added to an index in place. Such an
    /// index keeps answering over everything and the claims filter in
    /// [`crate::ManIndex::search`] keeps the answers right; rebuilding is
    /// what turns the clause on.
    pub fn can_confine(&self) -> bool {
        self.fields.environments.is_some()
    }

    /// Start (or stop) confining queries to the environment they name.
    ///
    /// Separate from [`Self::can_confine`] because the field existing is not
    /// enough: a `Must` clause over it excludes every document that carries
    /// no label, so it is only safe once *every* document has one. The
    /// caller owns that question — it is the one that knows whether a
    /// reindex wrote the whole corpus — and [`crate::ManIndex`] records the
    /// answer in its metadata so a later process does not have to re-derive
    /// it.
    pub fn set_confining(&mut self, confining: bool) {
        self.confining = confining && self.can_confine();
    }

    pub fn confining(&self) -> bool {
        self.confining
    }

    pub fn writer(&self) -> Result<IndexWriter> {
        Ok(self.index.writer::<TantivyDocument>(WRITER_BUDGET)?)
    }

    /// Make committed changes visible to subsequent searches.
    pub fn refresh(&self) -> Result<()> {
        self.reader.reload()?;
        Ok(())
    }

    /// Add every chunk of `page`. Callers delete the page's old chunks first.
    /// Index a page's chunks under every name the page answers to.
    ///
    /// `names` is the page's alias group. The alias names go into the
    /// searchable name fields alongside the canonical one, because a search
    /// for `tar` must reach the page `tar.1` symlinks to, and a search for
    /// `slogin` must reach ssh(1). Only the canonical name is reported back
    /// on a hit; these are for matching.
    /// `environments` is every environment whose resolution reaches this
    /// page, so a query can be confined to one inside the retriever instead
    /// of filtered after it. Written on both the chunk and the flag-entry
    /// documents, because both are retrievable and either can be the one
    /// that has to be excluded.
    pub fn add_page(
        &self,
        writer: &IndexWriter,
        page: &ManPage,
        names: &[(String, manpage_parser::Section)],
        environments: &[String],
    ) -> Result<()> {
        let summary = page.summary.clone().unwrap_or_default();
        let aliases: Vec<&str> = names
            .iter()
            .map(|(name, _)| name.as_str())
            .filter(|name| *name != page.id.name)
            .collect();
        for chunk in &page.chunks {
            writer.add_document(self.document(chunk, &summary, &aliases, environments))?;
            // And one document per flag entry, resolving to the same chunk.
            //
            // The two halves of this index had different granularity, and it
            // cost real answers. `manpage-embed` embeds one vector per entry;
            // this side indexed whole chunks, so on a page whose options
            // live inside a long DESCRIPTION — BSD `grep(1)` has no OPTIONS
            // section, and its DESCRIPTION is 8,906 bytes — a query like
            // "ignore case while searching" could not reach
            // `-i, --ignore-case  Perform case insensitive matching` at all.
            // Field-length normalization buried it, and `git-check-ignore(1)`
            // won on having "ignore" in its name. DESIGN.md §3.7.8.
            for entry in &chunk.flag_entries {
                writer.add_document(self.entry_document(chunk, entry, environments))?;
            }
        }
        Ok(())
    }

    fn document(
        &self,
        chunk: &ManSectionChunk,
        summary: &str,
        aliases: &[&str],
        environments: &[String],
    ) -> TantivyDocument {
        let f = &self.fields;
        let mut document = doc!(
            f.chunk_id => chunk.chunk_id.clone(),
            f.page_name => chunk.page_name.clone(),
            f.page_name_exact => chunk.page_name.clone(),
            f.section => chunk.section.as_str().to_string(),
            f.heading => chunk.heading.clone(),
            f.body => chunk.body.clone(),
            f.summary => summary.to_string(),
        );
        for alias in aliases {
            document.add_text(f.page_name, alias);
            document.add_text(f.page_name_exact, alias);
        }
        if let Some(group) = chunk.section.group() {
            document.add_u64(f.section_group, u64::from(group));
        }
        // Multi-valued: one raw token per flag spelling.
        for flag in &chunk.flags {
            document.add_text(f.flags, flag);
        }
        for entry in &chunk.flag_entries {
            for flag in &entry.flags {
                document.add_text(f.entry_flags, flag);
            }
        }
        self.label(&mut document, environments);
        document
    }

    /// One environment name per value, untokenized.
    ///
    /// A no-op on an index whose schema predates the field, which is what
    /// keeps such an index openable rather than refused.
    fn label(&self, document: &mut TantivyDocument, environments: &[String]) {
        if let Some(field) = self.fields.environments {
            for environment in environments {
                document.add_text(field, environment);
            }
        }
    }

    /// One flag entry as its own retrievable document.
    ///
    /// Deliberately carries no page name, alias or summary. Those belong to
    /// the chunk document, which is the one that should answer a query naming
    /// the page; repeating them here would also add 96,467 copies of every
    /// page name to the name fields' corpus statistics, and §3.7.2 already
    /// records how sensitive this index is to those.
    fn entry_document(
        &self,
        chunk: &ManSectionChunk,
        entry: &manpage_parser::FlagEntry,
        environments: &[String],
    ) -> TantivyDocument {
        let f = &self.fields;
        let body = if entry.body.trim().is_empty() {
            entry.term.clone()
        } else {
            format!("{} — {}", entry.term, entry.body)
        };
        let mut document = doc!(
            f.chunk_id => chunk.chunk_id.clone(),
            f.section => chunk.section.as_str().to_string(),
            f.heading => chunk.heading.clone(),
            f.body => body,
        );
        if let Some(group) = chunk.section.group() {
            document.add_u64(f.section_group, u64::from(group));
        }
        for flag in &entry.flags {
            document.add_text(f.flags, flag);
            document.add_text(f.entry_flags, flag);
        }
        // Which entry this is, so a hit can say so. The chunk document
        // carries no such value, and the absence is the answer there.
        if let Some(field) = f.entry_id {
            document.add_text(field, entry.entry_id.clone());
        }
        self.label(&mut document, environments);
        document
    }

    /// Remove one chunk by id.
    pub fn delete_chunk(&self, writer: &IndexWriter, chunk_id: &str) {
        writer.delete_term(Term::from_field_text(self.fields.chunk_id, chunk_id));
    }

    /// Ranked chunk ids for `request`, best first.
    ///
    /// `over_fetch` asks for more than the caller wants, so that fusion with a
    /// semantic list has something to work with.
    pub fn search(&self, request: &SearchRequest, over_fetch: usize) -> Result<Found> {
        let searcher = self.reader.searcher();
        let wanted = request.effective_limit().saturating_mul(over_fetch).max(1);
        // Over-fetch *documents* to end up with `wanted` distinct chunks:
        // a chunk now has one document plus one per flag entry, and several
        // of them can match the same query. The vector store does the same
        // thing for the same reason.
        let limit = wanted.saturating_mul(DOCUMENTS_PER_CHUNK);

        // Three passes, each looser than the last, and each tried only when
        // the one before it came back empty. Precision first; something
        // rather than nothing in the end.
        let mut relaxed = Relax::Nothing;
        let mut found = self.run(&searcher, request, Relax::Nothing, limit)?;
        if found.is_empty() {
            relaxed = Relax::Terms;
            found = self.run(&searcher, request, Relax::Terms, limit)?;
        }
        // `-xzf` is three flags written together, and no page documents it
        // under that name. Expanding it is a *fallback*: done eagerly it would
        // add `-x`, `-z` and `-f` noise to every query that mentions a real
        // multi-letter single-dash flag such as find(1)'s `-name`.
        if found.is_empty() && has_cluster(&request.query) {
            relaxed = Relax::Clusters;
            found = self.run(&searcher, request, Relax::Clusters, limit)?;
        }
        // A pass that found nothing gave nothing up: reporting `Terms` for an
        // empty list would have fusion discount a list that does not exist.
        if found.is_empty() {
            relaxed = Relax::Nothing;
        }
        let mut out: Vec<Scored> = Vec::with_capacity(wanted);
        // Chunk id to where its hit sits in `out`, rather than a set: a
        // later document of a chunk already taken is still read for its
        // attribution, which means going back to the hit it belongs to.
        let mut seen: std::collections::HashMap<String, usize> = std::collections::HashMap::new();
        for (score, address) in found {
            // Full, and no hit left that this document or any after it
            // could still attribute: `found` is score-ordered, so a chunk
            // scoring above this document is past the only window a tie of
            // its own could appear in. Without the second half of this
            // condition the loop would stop at `wanted` documents and the
            // attribution below would never see the tie it exists for;
            // with it, the extra reads are bounded by one run of equal
            // scores.
            if out.len() == wanted
                && !out
                    .iter()
                    .any(|kept| kept.entry_id.is_none() && kept.score.total_cmp(&score).is_eq())
            {
                break;
            }
            let document: TantivyDocument = searcher.doc(address)?;
            let Some(chunk_id) = document
                .get_first(self.fields.chunk_id)
                .and_then(|value| value.as_str())
            else {
                continue;
            };
            // Which flag entry this document is, where it is one. The only
            // place the two granularities this index holds are still
            // distinguishable: one document per chunk and one per flag
            // entry go into the same ranking, and by the time a hit is a
            // chunk id the difference is gone.
            let entry_id = self
                .fields
                .entry_id
                .and_then(|field| document.get_first(field))
                .and_then(|value| value.as_str())
                .map(str::to_string);

            // Keep each chunk's best-scoring document and drop the rest;
            // `found` is score-ordered, so the first one seen is the best.
            if let Some(&at) = seen.get(chunk_id) {
                // Except for what the best one could not say. A document
                // that ties the score and names an entry says which flag
                // the chunk matched on, and that tie is not an edge case,
                // it is the flag query: a flag clause is constant-scored
                // (`FLAG_MENTION`, `FLAG_DEFINITION`) and a chunk's own
                // document carries every flag its entries do, so
                // `--strip-components` scores tar(1)'s `OPTIONS` document
                // and its one matching entry document *exactly* alike —
                // with the chunk document returned first, being the one
                // written first. Only a tie is read this way: a document
                // the chunk's own outscored is not what the chunk matched
                // on.
                let kept = &mut out[at];
                if kept.entry_id.is_none()
                    && entry_id.is_some()
                    && kept.score.total_cmp(&score).is_eq()
                {
                    kept.entry_id = entry_id;
                }
                continue;
            }
            // Full, so this chunk is not being taken — the loop is only
            // still here to attribute the ones that were.
            if out.len() == wanted {
                continue;
            }
            let mut flags: Vec<String> = document
                .get_all(self.fields.flags)
                .filter_map(|value| value.as_str().map(str::to_string))
                .collect();
            flags.truncate(MAX_HIT_FLAGS);
            seen.insert(chunk_id.to_string(), out.len());
            out.push(Scored {
                chunk_id: chunk_id.to_string(),
                score,
                flags,
                entry_id,
            });
        }
        Ok(Found { hits: out, relaxed })
    }

    /// Run one pass of `request` at the given looseness.
    fn run(
        &self,
        searcher: &tantivy::Searcher,
        request: &SearchRequest,
        relax: Relax,
        limit: usize,
    ) -> Result<Vec<(f32, tantivy::DocAddress)>> {
        Ok(searcher.search(
            &self.build_query(request, relax)?,
            &TopDocs::with_limit(limit).order_by_score(),
        )?)
    }

    fn build_query(&self, request: &SearchRequest, relax: Relax) -> Result<Box<dyn Query>> {
        let (text, flag_tokens) = split_query(&request.query);

        let mut should: Vec<(Occur, Box<dyn Query>)> = Vec::new();
        if let Some(prose) = self.text_query(&text, relax)? {
            should.push((Occur::Should, prose));
        }
        for token in &flag_tokens {
            self.push_flag_clauses(&mut should, token);
            if relax == Relax::Clusters {
                for letter in cluster_letters(token) {
                    self.push_flag_clauses(&mut should, &letter);
                }
            }
        }

        if should.is_empty() {
            return Err(Error::EmptyQuery);
        }

        let mut clauses: Vec<(Occur, Box<dyn Query>)> =
            vec![(Occur::Must, Box::new(BooleanQuery::new(should)))];

        if let Some(filter) = self.section_filter(&request.sections) {
            clauses.push((Occur::Must, filter));
        }
        if let Some(filter) = self.heading_filter(&request.headings) {
            clauses.push((Occur::Must, filter));
        }
        if let Some(filter) = self.environment_filter(request.environment.as_deref()) {
            clauses.push((Occur::Must, filter));
        }
        Ok(Box::new(BooleanQuery::new(clauses)))
    }

    /// The prose half of a query: every word, against every prose field.
    ///
    /// Built by hand rather than handed to [`QueryParser`], because none of
    /// what the parser offers applies here. Its grammar is for a human typing
    /// `body:epoll AND -deprecated`; an agent asks "throttle bandwidth during
    /// transfer", where every `-`, `:` and `^` is a literal character that has
    /// to be scrubbed before the parser will accept it. And the parser can
    /// only AND every word or OR every word, which is the whole problem
    /// [`min_terms`] exists to solve.
    /// How many body documents carry `word`, and how many there are.
    ///
    /// The audit's weighting. A shared word is only evidence of shared
    /// vocabulary if the word is uncommon: a paraphrase case and its target
    /// both saying "file" says nothing, since a third of this corpus says
    /// "file", while both saying "screenful" says the query was written out
    /// of the manual. Counting shared words equally made the first audit
    /// report 54% mean overlap and rank a genuine paraphrase above a
    /// borrowed one.
    pub fn frequency(&self, word: &str) -> Result<(u64, u64)> {
        let searcher = self.reader.searcher();
        let term = Term::from_field_text(self.fields.body, word);
        Ok((searcher.doc_freq(&term)?, searcher.num_docs()))
    }

    /// The words this half will actually look for in `query`.
    ///
    /// `split_query` strips flag tokens and query syntax, the body field's
    /// own analyzer splits and lowercases what is left, and the stopword
    /// list drops the function words. Exposed because a claim about
    /// vocabulary overlap is otherwise unfalsifiable: DESIGN.md §15 is a
    /// case set whose defining property is that its queries do not share
    /// their targets' words, and "share a word" has to mean the same thing
    /// there as it does in `text_query` or the property is decoration.
    pub fn content_words(&self, query: &str) -> Result<Vec<String>> {
        let (text, _flags) = split_query(query);
        Ok(drop_stopwords(self.tokenize(&text)?))
    }

    fn text_query(&self, text: &str, relax: Relax) -> Result<Option<Box<dyn Query>>> {
        let words = drop_stopwords(self.tokenize(text)?);
        if words.is_empty() {
            return Ok(None);
        }

        let f = &self.fields;
        let per_word: Vec<(Occur, Box<dyn Query>)> = words
            .iter()
            .map(|word| {
                // A page whose *name* carries the word is almost always what
                // was meant; its one-line summary is the next best thing.
                let fields = vec![
                    (Occur::Should, term_query(f.body, word)),
                    (Occur::Should, boosted(term_query(f.page_name, word), 4.0)),
                    (Occur::Should, boosted(term_query(f.summary, word), 2.0)),
                ];
                (
                    Occur::Should,
                    Box::new(BooleanQuery::new(fields)) as Box<dyn Query>,
                )
            })
            .collect();

        let required = if relax == Relax::Nothing {
            min_terms(per_word.len())
        } else {
            1
        };
        Ok(Some(Box::new(BooleanQuery::with_minimum_required_clauses(
            per_word, required,
        ))))
    }

    /// Split `text` exactly as the body field was split when it was indexed.
    ///
    /// Reusing the field's own analyzer is the point: a query term that went
    /// through a different pipeline than the index did matches nothing, and
    /// does so silently.
    fn tokenize(&self, text: &str) -> Result<Vec<String>> {
        let mut analyzer = self.index.tokenizer_for_field(self.fields.body)?;
        let mut stream = analyzer.token_stream(text);
        let mut words: Vec<String> = Vec::new();
        while stream.advance() {
            let word = &stream.token().text;
            if !words.iter().any(|seen| seen == word) {
                words.push(word.clone());
            }
        }
        Ok(words)
    }

    /// Both ways a chunk can carry a flag, as alternatives.
    ///
    /// Each spelling gets its own clauses rather than joining one set query,
    /// so a page documenting all of `-x`, `-z` and `-f` outscores one that
    /// documents only `-f`.
    fn push_flag_clauses(&self, should: &mut Vec<(Occur, Box<dyn Query>)>, token: &str) {
        should.push((
            Occur::Should,
            const_score(term_query(self.fields.flags, token), FLAG_MENTION),
        ));
        should.push((
            Occur::Should,
            const_score(term_query(self.fields.entry_flags, token), FLAG_DEFINITION),
        ));
    }

    /// Exact sections and numeric groups are one set of alternatives.
    ///
    /// Scored zero, as every filter here is: see
    /// [`Self::environment_filter`].
    fn section_filter(&self, filters: &[SectionFilter]) -> Option<Box<dyn Query>> {
        if filters.is_empty() {
            return None;
        }
        let mut terms = Vec::with_capacity(filters.len());
        for filter in filters {
            match filter {
                SectionFilter::Exact(section) => {
                    terms.push(Term::from_field_text(self.fields.section, section.as_str()));
                }
                SectionFilter::Group(group) => {
                    terms.push(Term::from_field_u64(
                        self.fields.section_group,
                        u64::from(*group),
                    ));
                }
            }
        }
        Some(filter(terms))
    }

    /// Confine the pass to one environment, scoring nothing.
    fn environment_filter(&self, environment: Option<&str>) -> Option<Box<dyn Query>> {
        let field = self.fields.environments.filter(|_| self.confining)?;
        let name = environment.unwrap_or(manpage_parser::HOST);
        Some(filter(vec![Term::from_field_text(field, name)]))
    }

    fn heading_filter(&self, headings: &[String]) -> Option<Box<dyn Query>> {
        let terms: Vec<Term> = headings
            .iter()
            .map(|heading| manpage_parser::headings::canonicalize_query(heading))
            .filter(|heading| !heading.is_empty())
            .map(|heading| Term::from_field_text(self.fields.heading, &heading))
            .collect();
        (!terms.is_empty()).then(|| filter(terms))
    }
}

/// How loose a search pass is. Each variant includes the one before it.
///
/// Public because it is the lexical half's own statement about how much it
/// had to give up to find anything, and that is the one *absolute* quality
/// signal either retriever produces. BM25 scores and cosines are comparable
/// only within a query; "I had to drop to a single word" is comparable
/// across all of them. DESIGN.md §14 is what that is worth.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Relax {
    /// Require [`min_terms`] of the query's words, and take flags literally.
    Nothing,
    /// Require a single word. For a query whose wording the corpus does not
    /// share: one hit beats a confident nothing.
    Terms,
    /// Also match the letters of a bundled flag cluster individually.
    Clusters,
}

impl Relax {
    /// Whether this pass found its hits by giving something up.
    ///
    /// `Nothing` required two thirds of the query's words. The other two
    /// required one word, which for a prose query means a hit can share a
    /// single common noun with the question and still be ranked first —
    /// `file(1)` for "make sure only one process touches a file at a time".
    pub fn is_relaxed(self) -> bool {
        !matches!(self, Self::Nothing)
    }
}

/// A lexical pass: its hits, and how loose the pass that found them was.
#[derive(Clone, Debug)]
pub struct Found {
    pub hits: Vec<Scored>,
    pub relaxed: Relax,
}

/// How many of a query's words a chunk must carry on the first pass.
///
/// Matched loosely, "throttle bandwidth during transfer" returns every chunk
/// containing the word "transfer" — hundreds of them, ordered by nothing more
/// relevant than which field was shortest. Matched strictly, with every word
/// required, it returns the single chunk on this host that has all four, or
/// none at all the moment one word is phrased differently. Neither is the
/// answer; two thirds of the words is. That is enough to drop a chunk that
/// merely shares a common word, and loose enough to survive one unlucky
/// synonym. Short queries are already precise, so they are required whole,
/// and `search` retries with a single word if a pass finds nothing.
/// Function words, dropped from queries but not from the index.
///
/// The index keeps them: a phrase search would need them, and a man page that
/// says "without" means it. A *query* is where they do damage. "throttle
/// bandwidth during transfer" is four words of which two carry the question,
/// and leaving "during" in lets a chunk satisfy [`min_terms`] on "during" plus
/// one other word — which is how a curl timeout default comes back as an
/// answer about bandwidth. Nothing on this host is found by the word "during".
const STOPWORDS: &[&str] = &[
    "a", "an", "and", "are", "as", "at", "be", "but", "by", "can", "do", "does", "during", "for",
    "from", "had", "has", "have", "how", "i", "if", "in", "into", "is", "it", "its", "me", "of",
    "on", "or", "should", "so", "that", "the", "their", "then", "there", "these", "they", "this",
    "to", "was", "were", "what", "when", "which", "while", "will", "with", "would", "you", "your",
];

/// Drop function words, unless that would leave nothing to search for.
///
/// "what is it" is a bad query, but answering it with an error is worse than
/// answering it badly.
fn drop_stopwords(words: Vec<String>) -> Vec<String> {
    let mut kept: Vec<String> = Vec::with_capacity(words.len());
    for word in &words {
        if !STOPWORDS.contains(&word.as_str()) {
            kept.push(word.clone());
        }
    }
    if kept.is_empty() { words } else { kept }
}

fn min_terms(count: usize) -> usize {
    match count {
        0..=2 => count,
        n => n * 2 / 3,
    }
}

/// What an exact flag match contributes, regardless of what BM25 would say.
///
/// A flag is not a word and a flag field is not prose. `bsdtar(1)`'s OPTIONS
/// names 127 flags; `npm-install(1)` mentions `--strip-components` once while
/// explaining what it does to a tarball. BM25 divides by field length, so the
/// page that documents the flag scores *lower* for carrying it than the page
/// that name-drops it — the thorough page penalized for being thorough. A
/// constant score takes that arithmetic out: the flag either appears or it
/// does not, and the only thing separating two chunks that carry it is whether
/// they define it.
const FLAG_MENTION: tantivy::Score = 1.0;
const FLAG_DEFINITION: tantivy::Score = 4.0;

fn boosted(query: Box<dyn Query>, boost: tantivy::Score) -> Box<dyn Query> {
    Box::new(tantivy::query::BoostQuery::new(query, boost))
}

fn const_score(query: Box<dyn Query>, score: tantivy::Score) -> Box<dyn Query> {
    Box::new(tantivy::query::ConstScoreQuery::new(query, score))
}

/// A required clause that decides eligibility and contributes nothing to
/// the order of what is eligible.
///
/// The zero is the point. A bare [`TermSetQuery`] combines its matches with
/// tantivy's `DoNothingCombiner` and scores a constant 1.0, so each one used
/// as a `Must` clause adds 1.0 to every surviving score. That reorders
/// nothing here — an affine shift survives [`crate::rrf`], which min-max
/// rescales each list before it compares anything — but the number does not
/// stay inside the ranking: it is what [`crate::ManIndex::lexical_search`]
/// reports, and a BM25 score inflated by however many filters the request
/// happened to carry is a diagnostic that lies about the retriever it is
/// there to explain.
fn filter(terms: Vec<Term>) -> Box<dyn Query> {
    const_score(Box::new(TermSetQuery::new(terms)), 0.0)
}

fn term_query(field: tantivy::schema::Field, token: &str) -> Box<dyn Query> {
    Box::new(tantivy::query::TermQuery::new(
        Term::from_field_text(field, token),
        tantivy::schema::IndexRecordOption::Basic,
    ))
}

/// The individual flags a bundled token stands for: `-xzf` is `-x -z -f`.
///
/// Only single-dash tokens of two or more alphanumerics qualify; `--verbose`
/// is one flag and `-C` is already single.
pub fn cluster_letters(token: &str) -> Vec<String> {
    let Some(body) = token.strip_prefix('-') else {
        return Vec::new();
    };
    if body.starts_with('-') || body.chars().count() < 2 {
        return Vec::new();
    }
    if !body.chars().all(|c| c.is_ascii_alphanumeric()) {
        return Vec::new();
    }
    body.chars().map(|c| format!("-{c}")).collect()
}

/// Whether any token in `query` could be a bundled flag cluster.
fn has_cluster(query: &str) -> bool {
    let (_, flags) = split_query(query);
    flags.iter().any(|flag| !cluster_letters(flag).is_empty())
}

/// One lexical hit.
#[derive(Clone, Debug, PartialEq)]
pub struct Scored {
    pub chunk_id: String,
    pub score: f32,
    pub flags: Vec<String>,
    /// The flag entry whose document won this chunk, when one did.
    ///
    /// `None` when the chunk's own document outscored every entry of it,
    /// and on an index whose schema predates the field.
    pub entry_id: Option<String>,
}

/// Split a user query into free text and exact flag tokens.
///
/// Two problems solved at once. Tantivy's query grammar reads a leading `-` as
/// negation, so the query `tar --strip-components` would *exclude* every page
/// mentioning it — the opposite of what was asked. And flags are not words:
/// they belong in an untokenized field. So flag-shaped tokens are pulled out
/// for exact matching and the remaining text is reduced to characters with no
/// meaning in the grammar.
pub fn split_query(query: &str) -> (String, Vec<String>) {
    let mut flags = Vec::new();
    let mut text = String::with_capacity(query.len());

    for token in query.split_whitespace() {
        let trimmed = token.trim_matches(|c: char| matches!(c, ',' | ';' | '"' | '\'' | '(' | ')'));
        if manpage_parser::flags::is_flag_token(trimmed) {
            let flag = trimmed
                .split_once('=')
                .map_or(trimmed, |(flag, _)| flag)
                .to_string();
            if !flags.contains(&flag) {
                flags.push(flag);
            }
            continue;
        }
        for ch in trimmed.chars() {
            // Keep only what cannot be read as query syntax.
            if ch.is_alphanumeric() || matches!(ch, '_' | '.' | '-') {
                text.push(ch);
            } else {
                text.push(' ');
            }
        }
        text.push(' ');
    }
    (text.trim().to_string(), flags)
}

#[cfg(test)]
mod tests {
    use super::{drop_stopwords, min_terms, split_query};

    fn words(text: &str) -> Vec<String> {
        text.split_whitespace().map(str::to_string).collect()
    }

    #[test]
    fn two_thirds_of_a_query_is_required() {
        // "throttle bandwidth during transfer", once "during" is gone.
        assert_eq!(min_terms(3), 2);
        assert_eq!(min_terms(6), 4);
        // Short queries are precise already, and are required whole.
        assert_eq!(min_terms(1), 1);
        assert_eq!(min_terms(2), 2);
    }

    #[test]
    fn requiring_terms_never_requires_more_than_there_are() {
        for count in 0..40 {
            assert!(min_terms(count) <= count, "{count} words");
        }
    }

    #[test]
    fn function_words_are_dropped() {
        assert_eq!(
            drop_stopwords(words("what is the flag to throttle bandwidth")),
            words("flag throttle bandwidth")
        );
    }

    #[test]
    fn a_query_of_nothing_but_function_words_survives() {
        // A bad query answered badly beats a bad query answered with an error.
        let all_stopwords = words("what is it");
        assert_eq!(drop_stopwords(all_stopwords.clone()), all_stopwords);
    }

    #[test]
    fn flag_tokens_leave_the_text_query() {
        // A leading dash means negation to tantivy's grammar, so this query
        // must not reach the parser intact.
        let (text, flags) = split_query("tar --strip-components");
        assert_eq!(text, "tar");
        assert_eq!(flags, ["--strip-components"]);
    }

    #[test]
    fn values_are_stripped_from_flag_tokens() {
        let (_, flags) = split_query("--format=mtree");
        assert_eq!(flags, ["--format"]);
    }

    #[test]
    fn query_syntax_characters_are_neutralized() {
        let (text, flags) = split_query(r#"epoll: edge^triggered (flag) "quoted" a+b"#);
        assert!(flags.is_empty());
        for ch in [':', '^', '(', ')', '"', '+'] {
            assert!(!text.contains(ch), "{ch} survived in {text:?}");
        }
        assert!(text.contains("epoll"));
        assert!(text.contains("edge"));
        assert!(text.contains("triggered"));
    }

    #[test]
    fn natural_language_queries_pass_through() {
        let (text, flags) = split_query("throttle bandwidth per cgroup");
        assert_eq!(text, "throttle bandwidth per cgroup");
        assert!(flags.is_empty());
    }

    #[test]
    fn duplicate_flags_collapse() {
        let (_, flags) = split_query("-v -v --verbose");
        assert_eq!(flags, ["-v", "--verbose"]);
    }

    #[test]
    fn an_all_flag_query_leaves_no_text() {
        let (text, flags) = split_query("-xzf");
        assert!(text.is_empty());
        assert_eq!(flags, ["-xzf"]);
    }

    #[test]
    fn bundled_flags_expand_to_their_letters() {
        assert_eq!(super::cluster_letters("-xzf"), ["-x", "-z", "-f"]);
        assert_eq!(super::cluster_letters("-rf"), ["-r", "-f"]);
    }

    #[test]
    fn single_and_long_flags_are_not_clusters() {
        for single in ["-C", "-1", "--verbose", "--strip-components", "-", "--"] {
            assert!(
                super::cluster_letters(single).is_empty(),
                "{single} was treated as a cluster"
            );
        }
        // A long option with an embedded dash is not a bundle of letters.
        assert!(super::cluster_letters("-no-color").is_empty());
    }

    #[test]
    fn cluster_detection_follows_the_query() {
        assert!(super::has_cluster("tar -xzf"));
        assert!(!super::has_cluster("tar --extract"));
        assert!(!super::has_cluster("extract an archive"));
    }
}
