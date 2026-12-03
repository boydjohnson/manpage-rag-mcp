//! Hybrid index over chunked man pages.
//!
//! Three stores in one directory:
//!
//! - **`tantivy/`** — BM25 over chunk text, plus untokenized fields for exact
//!   flag, section and heading matching.
//! - **`meta.db`** — SQLite: the prose itself, flag entries, the `SEE ALSO`
//!   graph, and the file fingerprints incremental reindexing needs.
//! - **`vectors/`** — reserved for `arroy`; see [`semantic`].
//!
//! Ranked results from the lexical and semantic retrievers are fused by rank
//! ([`rrf`]), never by raw score, because BM25 and cosine similarity are not
//! comparable quantities.

pub mod eval;
pub mod lexical;
pub mod meta;
pub mod prior;
pub mod query;
pub mod rrf;
pub mod schema;
pub mod semantic;
pub mod snippet;

use std::path::{Path, PathBuf};
use std::time::Instant;

use man_parser::{ManParser, Section};

use crate::lexical::LexicalIndex;
use crate::meta::MetaStore;
use crate::query::{
    FlagRequest, FlagResponse, IndexStats, ManRefOut, ReindexReport, SearchHit, SearchRequest,
    SectionFilter, SectionRequest, SectionResponse, SectionText,
};
use crate::semantic::{NoSemantics, SemanticIndex};

pub type Result<T> = std::result::Result<T, Error>;

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("{path}: {source}")]
    Io {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("index database: {0}")]
    Database(#[from] rusqlite::Error),
    #[error("search index: {0}")]
    Tantivy(#[from] tantivy::TantivyError),
    #[error(transparent)]
    Parse(#[from] man_parser::Error),
    #[error("the query has no searchable terms")]
    EmptyQuery,
    /// Whatever the semantic retriever failed at. Boxed because this crate
    /// deliberately knows nothing about embeddings: a vector store lives
    /// behind [`semantic::SemanticIndex`] and brings its own error type, and
    /// naming it here would drag the whole model stack into the lexical path.
    #[error("semantic index: {0}")]
    Semantic(#[source] Box<dyn std::error::Error + Send + Sync>),
}

/// How many chunks of a single page one search may return.
///
/// Two: enough for a page whose answer is split between `DESCRIPTION` and
/// `OPTIONS`, few enough that one verbose page cannot spend the whole
/// response budget.
const MAX_HITS_PER_PAGE: usize = 2;

pub struct ManIndex {
    dir: PathBuf,
    meta: MetaStore,
    lexical: LexicalIndex,
    semantic: Box<dyn SemanticIndex>,
    parser: ManParser,
    fusion: rrf::Fusion,
    prior: prior::Prior,
}

impl ManIndex {
    /// Open the index in `dir`, creating it when absent.
    pub fn open(dir: impl AsRef<Path>) -> Result<Self> {
        let dir = dir.as_ref().to_path_buf();
        std::fs::create_dir_all(&dir).map_err(|source| Error::Io {
            path: dir.clone(),
            source,
        })?;
        let meta = MetaStore::open(&dir.join("meta.db"))?;
        let lexical = LexicalIndex::open(&dir.join("tantivy"))?;
        Ok(Self {
            dir,
            meta,
            lexical,
            semantic: Box::new(NoSemantics),
            parser: ManParser::new(),
            fusion: rrf::Fusion::default(),
            prior: prior::Prior::default(),
        })
    }

    /// Attach a semantic retriever. Without one, search is lexical only.
    pub fn with_semantic(mut self, semantic: Box<dyn SemanticIndex>) -> Self {
        self.semantic = semantic;
        self
    }

    /// Replace the fusion rule: `k`, the per-list weights, and how ties are
    /// settled.
    ///
    /// This is a knob because the choice is a measurement, not a preference —
    /// `examples/eval.rs --sweep` scores several of these against the
    /// labelled set, and DESIGN.md §3.7.4 records which one the numbers
    /// chose.
    pub fn with_fusion(mut self, fusion: rrf::Fusion) -> Self {
        self.fusion = fusion;
        self
    }

    /// As [`Self::with_fusion`], for a caller holding the index already — a
    /// sweep re-scores one open index rather than reopening it per
    /// configuration.
    pub fn set_fusion(&mut self, fusion: rrf::Fusion) {
        self.fusion = fusion;
    }

    pub fn fusion(&self) -> rrf::Fusion {
        self.fusion
    }

    /// Replace the prior over pages applied to the fused ranking.
    ///
    /// A knob for the same reason [`Self::with_fusion`] is: `examples/eval.rs
    /// --priors` scores these against the labelled set, and DESIGN.md §3.7.5
    /// records what the numbers chose.
    pub fn with_prior(mut self, prior: prior::Prior) -> Self {
        self.prior = prior;
        self
    }

    pub fn set_prior(&mut self, prior: prior::Prior) {
        self.prior = prior;
    }

    pub fn prior(&self) -> prior::Prior {
        self.prior
    }

    /// Ask the semantic half directly, bypassing fusion.
    ///
    /// Public for the same reason [`Self::chunks`] is: one retriever's own
    /// list is the only view that distinguishes a page that matched badly
    /// from one that was crowded out by pages matching the same. The index
    /// owns the store, and LMDB will not open the same environment twice in
    /// one process, so a diagnostic cannot just open its own.
    pub fn semantic_search(&self, query: &str, limit: usize) -> Result<Vec<semantic::SemanticHit>> {
        self.semantic.search(query, limit)
    }

    /// Ask the lexical half directly, bypassing fusion. The counterpart of
    /// [`Self::semantic_search`], and needed with it: which of the two lists
    /// is missing a page decides what kind of fix it needs.
    pub fn lexical_search(&self, request: &SearchRequest) -> Result<Vec<lexical::Scored>> {
        self.lexical.search(request, self.fusion.over_fetch)
    }

    /// Resolve chunk ids to their rows, for a caller holding ids from one
    /// retriever and wanting to know which pages they are.
    ///
    /// Public for the diagnostics: `examples/index.rs --lists` prints a
    /// retriever's own list, which is the only view that distinguishes a
    /// page that matched badly from one that was crowded out.
    pub fn chunks(
        &self,
        ids: &[String],
    ) -> Result<std::collections::HashMap<String, meta::ChunkRow>> {
        self.meta.chunks_by_id(ids)
    }

    pub fn directory(&self) -> &Path {
        &self.dir
    }

    /// Index every page under `roots`, skipping files whose size and mtime are
    /// unchanged unless `force`.
    ///
    /// `progress` is called as pages are parsed, for MCP progress
    /// notifications during a first build.
    /// Whether the names recorded for `path` are exactly the group's.
    ///
    /// The fingerprint answers "has this file changed", which is not the same
    /// question as "does this page still answer to the same names". A new
    /// symlink beside a page, or a new `.so` stub that folds into it, changes
    /// the second without touching the first, and the names are only written
    /// when the page is written — so without this check an alias added to an
    /// otherwise untouched page would never be indexed at all.
    fn names_are_current(&self, path: &str, group: &man_parser::PageGroup) -> Result<bool> {
        let recorded = self.meta.names_for_path(path)?;
        if recorded.len() != group.names.len() {
            return Ok(false);
        }
        Ok(group.names.iter().all(|name| recorded.contains(name)))
    }

    pub fn reindex(
        &mut self,
        roots: &[PathBuf],
        force: bool,
        progress: &mut dyn FnMut(usize, usize),
    ) -> Result<ReindexReport> {
        let started = Instant::now();
        let roots = man_parser::man_roots(roots);
        self.parser = ManParser::new().with_include_roots(roots.clone());

        let found = man_parser::discover(&roots);
        let discovered = found.len();
        let groups = man_parser::resolve(found);
        // Every non-shadowed file contributes exactly one name to exactly one
        // group, so the names account for everything that was not shadowed.
        let named: usize = groups.iter().map(|group| group.names.len()).sum();
        let mut report = ReindexReport {
            shadowed: discovered - named,
            aliases: named - groups.len(),
            ..ReindexReport::default()
        };

        // Decide everything with read-only queries first, so the write
        // transactions below stay short.
        let mut todo = Vec::new();
        let mut stale_chunks: Vec<String> = Vec::new();
        let mut live_paths = std::collections::HashSet::with_capacity(groups.len());

        for group in groups {
            let path = group.file.path.to_string_lossy().to_string();
            live_paths.insert(path.clone());
            match self.meta.fingerprint(&path)? {
                Some((size, mtime))
                    if !force
                        && group.file.looks_unchanged(size, mtime)
                        && self.names_are_current(&path, &group)? =>
                {
                    report.skipped += 1;
                }
                Some(_) => {
                    stale_chunks.extend(self.meta.chunk_ids_for_path(&path)?);
                    report.updated += 1;
                    todo.push((group, path));
                }
                None => {
                    report.indexed += 1;
                    todo.push((group, path));
                }
            }
        }

        let mut gone = Vec::new();
        for path in self.meta.indexed_paths()? {
            if !live_paths.contains(&path) {
                stale_chunks.extend(self.meta.chunk_ids_for_path(&path)?);
                gone.push(path);
            }
        }
        report.removed = gone.len();

        let mut writer = self.lexical.writer()?;
        for chunk_id in &stale_chunks {
            self.lexical.delete_chunk(&writer, chunk_id);
        }
        // The same list, so the two indexes cannot come to disagree about
        // which chunks exist.
        self.semantic.forget_chunks(&stale_chunks)?;

        let total = todo.len();
        let indexed_at = now_secs();
        let mut done = 0;

        // Batched so a long rebuild neither holds one enormous transaction nor
        // pays per-page commit costs.
        const BATCH: usize = 500;
        {
            let transaction = self.meta.transaction()?;
            for path in &gone {
                MetaStore::remove_path(&transaction, path)?;
            }
            transaction.commit()?;
        }

        for batch in todo.chunks(BATCH) {
            let mut parsed = Vec::with_capacity(batch.len());
            let transaction = self.meta.transaction()?;
            for (group, path) in batch {
                MetaStore::remove_path(&transaction, path)?;
                // Parses the group as one page, under the name the page
                // declares for itself rather than whichever of its names the
                // directory walk happened to reach first.
                match self.parser.parse_group(group) {
                    Ok(page) => {
                        MetaStore::insert_page(
                            &transaction,
                            &group.file,
                            &page,
                            &group.names,
                            indexed_at,
                        )?;
                        self.lexical.add_page(&writer, &page, &group.names)?;
                        parsed.push(page);
                    }
                    Err(error) => {
                        report.failed += 1;
                        tracing::warn!(path = %group.file.path.display(), %error, "skipping page");
                    }
                }
                done += 1;
                if done % 100 == 0 {
                    progress(done, total);
                }
            }
            transaction.commit()?;
            // After the metadata is committed, so a store that buffers is
            // never holding vectors for pages this index does not have.
            self.semantic.index_pages(&parsed)?;
        }
        progress(total, total);

        writer.commit()?;
        self.lexical.refresh()?;
        // Builds the approximate-search trees, which for a first index is by
        // far the longest step in this function.
        self.semantic.commit()?;
        self.meta.set_meta("updated_at", &indexed_at.to_string())?;
        if let Some(model) = self.semantic.model_id() {
            self.meta.set_meta("embedding_model", &model)?;
        }

        report.duration_ms = started.elapsed().as_millis() as u64;
        Ok(report)
    }

    /// `search_man`: hybrid ranked search over chunks.
    pub fn search(&self, request: &SearchRequest) -> Result<Vec<SearchHit>> {
        let limit = request.effective_limit();
        let lexical_hits = self.lexical.search(request, self.fusion.over_fetch)?;
        let lexical_ids: Vec<String> = lexical_hits
            .iter()
            .map(|hit| hit.chunk_id.clone())
            .collect();
        let lexical_scores: Vec<f32> = lexical_hits.iter().map(|hit| hit.score).collect();
        // Snippets are centred on the query's own words; flag tokens count
        // too, since a flag query should land on the flag.
        let (text, flags) = lexical::split_query(&request.query);

        // A query that is nothing but flag tokens gets no semantic list.
        //
        // `--strip-components` is a token to match, not a sentence to
        // understand. Embedding it anyway produces a vector for the words
        // "strip components", whose nearest neighbours on this host are
        // glTexImage2D(3G) and friends — texture *components*. That list is
        // not weak, it is unrelated, and RRF cannot tell the difference: its
        // rank 1 scores 1/(60+1), exactly what the lexical rank 1 scores, so
        // the tie fell to whichever chunk id sorted first and OpenGL won a
        // query about tar. The retriever's own prompt gives the rule away —
        // bge prefixes queries with "Represent this sentence for searching
        // relevant passages", and here there is no sentence.
        let semantic_hits = if text.is_empty() && !flags.is_empty() {
            Vec::new()
        } else {
            self.semantic
                .search(&request.query, limit * self.fusion.over_fetch)?
        };
        let semantic_ids: Vec<String> = semantic_hits
            .iter()
            .map(|hit| hit.chunk_id.clone())
            .collect();
        let semantic_scores: Vec<f32> = semantic_hits.iter().map(|hit| hit.score).collect();

        let fused = rrf::fuse_with(
            &[
                rrf::RankedList::weighted(&lexical_ids, self.fusion.lexical_weight)
                    .with_scores(&lexical_scores),
                rrf::RankedList::weighted(&semantic_ids, self.fusion.semantic_weight)
                    .with_scores(&semantic_scores),
            ],
            self.fusion.k,
            self.fusion.tie_break,
            self.fusion.best_bonus,
        );

        // Resolve more than will be returned, because which hits survive the
        // per-page cap below cannot be known without knowing their pages.
        let candidates: Vec<String> = fused
            .iter()
            .take(limit * self.fusion.over_fetch)
            .map(|(id, _)| id.clone())
            .collect();
        let rows = self.meta.chunks_by_id(&candidates)?;

        // The prior re-weights the fused score, so it can only reorder what
        // the retrievers already surfaced — a page neither list fetched
        // cannot be promoted into the answer by preferring its section.
        let page_terms: Vec<String> = text
            .split_whitespace()
            .map(|word| word.to_lowercase())
            .collect();
        // Citation counts, fetched for the candidate pages only — one query
        // per distinct page in the window, not per chunk, and not at all
        // unless the prior asks for them.
        let indegree = if self.prior.needs_indegree() {
            let mut pages: Vec<(String, Section)> = rows
                .values()
                .map(|row| (row.page_name.clone(), row.section.clone()))
                .collect();
            pages.sort();
            pages.dedup();
            self.meta.indegree(&pages)?
        } else {
            std::collections::HashMap::new()
        };

        let mut ranked: Vec<(String, f32)> = Vec::with_capacity(candidates.len());
        for (chunk_id, score) in fused.into_iter().take(limit * self.fusion.over_fetch) {
            // A chunk deleted since the last commit can still be in the
            // lexical index; skip rather than fail the search.
            let Some(row) = rows.get(&chunk_id) else {
                continue;
            };
            let weight = if self.prior.is_identity() {
                1.0
            } else {
                let cited = indegree
                    .get(&(row.page_name.clone(), row.section.as_str().to_string()))
                    .copied()
                    .unwrap_or(0);
                self.prior
                    .weight(&row.page_name, &row.section, &page_terms, cited)
            };
            ranked.push((chunk_id, score * weight));
        }
        ranked.sort_by(|a, b| {
            b.1.partial_cmp(&a.1)
                .unwrap_or(std::cmp::Ordering::Equal)
                .then_with(|| a.0.cmp(&b.0))
        });

        let mut terms: Vec<String> = text.split_whitespace().map(str::to_string).collect();
        terms.extend(flags);

        let mut hits = Vec::with_capacity(limit);
        let mut per_page: std::collections::HashMap<(String, man_parser::Section), usize> =
            std::collections::HashMap::new();
        for (chunk_id, score) in ranked {
            if hits.len() == limit {
                break;
            }
            let Some(row) = rows.get(&chunk_id) else {
                continue;
            };
            // At most MAX_HITS_PER_PAGE chunks of any one page. A query for
            // "set file permissions recursively" otherwise comes back as four
            // chunks of zip_file_set_comment(3) — the NAME, the SYNOPSIS, the
            // HISTORY and the SEE ALSO of a single page that does not answer
            // the question. Six results should be six chances at an answer.
            let page = (row.page_name.clone(), row.section.clone());
            let seen = per_page.entry(page).or_default();
            if *seen == MAX_HITS_PER_PAGE {
                continue;
            }
            *seen += 1;
            hits.push(SearchHit {
                chunk_uri: format!(
                    "man://{}/{}/{}",
                    row.section,
                    row.page_name,
                    row.heading.replace(' ', "_")
                ),
                chunk_id,
                page_name: row.page_name.clone(),
                section: row.section.clone(),
                heading: row.heading.clone(),
                flags: row.flags.iter().take(12).cloned().collect(),
                score,
                snippet: snippet::extract(&row.body, &terms, snippet::DEFAULT_WIDTH),
            });
        }
        Ok(hits)
    }

    /// `get_man_section`: bounded text for named headings of one page.
    pub fn get_section(&self, request: &SectionRequest) -> Result<Option<SectionResponse>> {
        let Some(page) = self
            .meta
            .find_page(&request.name, request.section.as_ref())?
        else {
            return Ok(None);
        };
        let available = self.meta.headings_for_page(page.page_id)?;

        let wanted: Vec<String> = if request.headings.is_empty() {
            SectionRequest::default_headings()
                .iter()
                .map(|heading| heading.to_string())
                .collect()
        } else {
            request
                .headings
                .iter()
                .map(|heading| man_parser::headings::canonicalize_query(heading))
                .collect()
        };

        // The cap is for the whole response, not per section, so a caller
        // asking for five headings cannot be handed five times the budget.
        let mut budget = request.effective_max_chars();
        let mut sections = Vec::new();
        for heading in wanted {
            let Some(body) = self.meta.body_for_heading(page.page_id, &heading)? else {
                continue;
            };
            let (body, truncated, omitted) = clip(&body, budget);
            budget = budget.saturating_sub(body.chars().count());
            sections.push(SectionText {
                heading,
                body,
                truncated,
                omitted_chars: omitted,
            });
            if budget == 0 {
                break;
            }
        }

        let other_sections: Vec<Section> = self
            .meta
            .sections_for_name(&request.name)?
            .into_iter()
            .filter(|section| *section != page.section)
            .collect();

        Ok(Some(SectionResponse {
            page_name: page.name,
            section: page.section,
            summary: page.summary,
            sections,
            available_headings: available,
            other_sections,
            see_also: self.meta.see_also(page.page_id)?,
        }))
    }

    /// `lookup_flag`: the definition of one flag or symbol on one page.
    pub fn lookup_flag(&self, request: &FlagRequest) -> Result<FlagResponse> {
        let Some(page) = self
            .meta
            .find_page(&request.name, request.section.as_ref())?
        else {
            return Ok(FlagResponse {
                exact: Vec::new(),
                near: Vec::new(),
                page_found: false,
            });
        };
        let exact = self.meta.exact_flag(page.page_id, request.flag.trim())?;
        let near = if exact.is_empty() {
            self.meta.near_flags(page.page_id, request.flag.trim())?
        } else {
            Vec::new()
        };
        Ok(FlagResponse {
            exact,
            near,
            page_found: true,
        })
    }

    /// Whether this host's manual carries `name` in exactly `section`.
    ///
    /// Exact, not a section group: a caller asking about `printf(1)` is not
    /// asking about `printf(3)`.
    pub fn has_page(&self, name: &str, section: &man_parser::Section) -> Result<bool> {
        Ok(self.canonical(name, section)?.is_some())
    }

    /// The name a page is published under, given any of its names.
    ///
    /// `readdir(3)` is one of eleven names for the page this host publishes
    /// as `directory(3)`, and a search hit reports the latter. Anything
    /// holding a name from outside the index — a label in the evaluation set,
    /// an agent quoting a `SEE ALSO` line — has to come through here first or
    /// it will compare a name against a different name for the same page and
    /// conclude the page is absent.
    pub fn canonical(
        &self,
        name: &str,
        section: &man_parser::Section,
    ) -> Result<Option<(String, man_parser::Section)>> {
        let filter = SectionFilter::Exact(section.clone());
        Ok(self
            .meta
            .find_page(name, Some(&filter))?
            .map(|page| (page.name, page.section)))
    }

    /// `get_see_also`: cross references out of one page.
    pub fn see_also(
        &self,
        name: &str,
        section: Option<&SectionFilter>,
    ) -> Result<Option<Vec<ManRefOut>>> {
        let Some(page) = self.meta.find_page(name, section)? else {
            return Ok(None);
        };
        Ok(Some(self.meta.see_also(page.page_id)?))
    }

    /// `man://index/stats`.
    pub fn stats(&self) -> Result<IndexStats> {
        let mut stats = self.meta.stats()?;
        if stats.embedding_model.is_none() {
            stats.embedding_model = self.semantic.model_id();
        }
        Ok(stats)
    }
}

/// Cut `body` to `budget` characters on a word boundary.
fn clip(body: &str, budget: usize) -> (String, bool, usize) {
    let total = body.chars().count();
    if total <= budget {
        return (body.to_string(), false, 0);
    }
    let mut kept: String = body.chars().take(budget).collect();
    // Prefer to end at a paragraph, then at a word.
    if let Some(cut) = kept.rfind("\n\n").filter(|cut| *cut > budget / 2) {
        kept.truncate(cut);
    } else if let Some(cut) = kept
        .rfind(char::is_whitespace)
        .filter(|cut| *cut > budget / 2)
    {
        kept.truncate(cut);
    }
    let omitted = total - kept.chars().count();
    (kept, true, omitted)
}

fn now_secs() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::clip;

    #[test]
    fn clipping_reports_what_it_dropped() {
        let body = "a".repeat(100);
        let (kept, truncated, omitted) = clip(&body, 40);
        assert!(truncated);
        assert_eq!(kept.chars().count() + omitted, 100);
    }

    #[test]
    fn text_within_budget_is_untouched() {
        let (kept, truncated, omitted) = clip("short", 40);
        assert_eq!(kept, "short");
        assert!(!truncated);
        assert_eq!(omitted, 0);
    }

    #[test]
    fn clipping_prefers_a_paragraph_break() {
        let body = format!("{}\n\n{}", "x".repeat(30), "y".repeat(80));
        let (kept, truncated, _) = clip(&body, 60);
        assert!(truncated);
        assert!(!kept.contains('y'), "{kept:?}");
    }

    #[test]
    fn clipping_never_splits_a_character() {
        let body = "—".repeat(100);
        let (kept, _, _) = clip(&body, 37);
        assert!(kept.chars().all(|c| c == '—'));
    }
}
