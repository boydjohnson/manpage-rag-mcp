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

pub mod cancel;
pub mod eval;
pub mod lexical;
pub mod meta;
pub mod prior;
pub mod progress;
pub mod query;
pub mod rerank;
pub mod rrf;
pub mod schema;
pub mod semantic;
pub mod snippet;

use std::path::{Path, PathBuf};
use std::time::Instant;

use manpage_parser::{ManParser, Section};

use crate::lexical::LexicalIndex;
use crate::meta::MetaStore;
use crate::query::{
    FlagRequest, FlagResponse, IndexStats, ManRefOut, ReindexReport, ReindexRequest, SearchHit,
    SearchRequest, SectionFilter, SectionRequest, SectionResponse, SectionText,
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
    Parse(#[from] manpage_parser::Error),
    #[error("the query has no searchable terms")]
    EmptyQuery,
    #[error("no environment named {name}")]
    NoSuchEnvironment { name: String },
    /// The index on disk was built with other chunk ids than this build
    /// makes. Not a migration: every id in it is wrong, and the lexical and
    /// semantic stores are keyed by those ids.
    #[error(
        "index was built with id scheme {found}, this build needs {expected}: \
         remove the index directory and reindex"
    )]
    IdScheme {
        found: String,
        expected: &'static str,
    },
    /// A migration left the database inconsistent. Reported rather than
    /// returned quietly, because the alternative is an index that answers
    /// most questions and loses rows nobody asked about yet.
    #[error("{0}")]
    Corrupt(String),
    /// Whatever the semantic retriever failed at. Boxed because this crate
    /// deliberately knows nothing about embeddings: a vector store lives
    /// behind [`semantic::SemanticIndex`] and brings its own error type, and
    /// naming it here would drag the whole model stack into the lexical path.
    #[error("semantic index: {0}")]
    Semantic(#[source] Box<dyn std::error::Error + Send + Sync>),
    /// Whatever the reranker failed at, boxed for the same reason
    /// [`Self::Semantic`] is — and kept as its own variant rather than
    /// folded into that one because the two failures have different
    /// consequences. A semantic failure costs the query half its recall; a
    /// rerank failure costs it only the reordering, and a caller reading
    /// these in a log should not have to guess which happened.
    #[error("reranker: {0}")]
    Rerank(#[source] Box<dyn std::error::Error + Send + Sync>),
}

/// The most the over-fetch is multiplied by for a narrow environment, on an
/// index whose lexical half cannot confine itself.
///
/// Eight, because the inverse of a small share is a scan: the host's own
/// manual is the whole index and scales by one, `system` holds most of it,
/// and the tool environments that fall below an eighth are the ones the
/// candidate bitmap is for. A cap is a wrong answer where no cap is a slow
/// one, and a slow retriever that no longer answers in bounded time is the
/// worse failure for a tool an agent calls in a loop.
///
/// Dead on a labelled index, which is every index this build creates: both
/// retrievers confine themselves, nothing is thinned after ranking, and
/// `search` takes the flat over-fetch. It is reached only by an index
/// written before the `environments` field existed, where the post-filter
/// is still doing the work and this is still the right trade. DESIGN.md
/// §10.5.
const MAX_REACH_SCALE: f32 = 8.0;

/// How many probes the post-reindex recall check runs, and how deep.
///
/// 32 probes over a 50-deep window costs one pass over every vector and a
/// few seconds, against the hour a full build takes. The window is deeper
/// than any search returns on purpose: `DEFAULT_SEARCH_LIMIT` is 6 and the
/// interesting failure is a forest that finds the right region and not the
/// right point in it, which a 6-deep window cannot distinguish from one
/// that finds nothing.
const RECALL_PROBES: usize = 32;
const RECALL_WINDOW: usize = 50;

/// The environment labelling the lexical half's filter clause needs.
///
/// A key in `index_meta` rather than a question asked of the index, because
/// the thing that has to be true is not "the field exists" but "every
/// document carries a value" — a required clause over a field excludes
/// every document that has none, and no query can tell the difference
/// between a document that was left unlabelled and one that genuinely
/// belongs to no environment. Only a reindex that wrote the whole corpus
/// knows, and it is the one that writes this.
const LEXICAL_SCHEME: &str = "lexical_scheme";
const LEXICAL_ENV_SCHEME: &str = "env-v1";

/// Below either of these, the check warns rather than informs.
///
/// Set from the measurements rather than from taste. On this host's 224,085
/// vectors the shipped configuration reports a mean of 0.962 and a worst
/// probe of 0.760; arroy's own node budget, which is what §3.7.12 measured
/// and what §10.5 found had silently lost three labelled answers, reports
/// 0.872 and **0.300**.
///
/// So the mean is the weaker signal of the two and the floors are set
/// accordingly: 0.80 sits below both configurations' means and catches only
/// a forest that split materially worse than either, while the worst-probe
/// floor catches the shape of the failure that actually happened — a forest
/// that indexes most of the space adequately and one region of it badly. A
/// mean of 0.872 reads as healthy. A worst of 0.300 does not, and should
/// not have.
///
/// The worst-probe floor was 0.50 and is 0.40, because a healthy build of
/// this corpus came in at **0.480** and warned about nothing. Healthy
/// worsts measured here are 0.760, 0.700 and 0.480; the failure is 0.300.
/// The minimum of 32 probes is simply a noisy statistic — the minimum of
/// more probes is lower still, so more probes would widen it rather than
/// settle it — and if this floor ever has to be tight, the fix is a low
/// percentile instead of the minimum, not a different number here.
const RECALL_FLOOR_MEAN: f32 = 0.80;
const RECALL_FLOOR_WORST: f32 = 0.40;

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
    reranker: Box<dyn rerank::Reranker>,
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
        let mut lexical = LexicalIndex::open(&dir.join("tantivy"))?;
        lexical
            .set_confining(meta.get_meta(LEXICAL_SCHEME)?.as_deref() == Some(LEXICAL_ENV_SCHEME));
        Ok(Self {
            dir,
            meta,
            lexical,
            semantic: Box::new(NoSemantics),
            reranker: Box::new(rerank::NoReranking),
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

    /// Whether the semantic half can answer a query right now.
    ///
    /// [`SemanticIndex::is_ready`] has computed this since the trait existed
    /// — "a built index with no embeddings yet is a normal state, not an
    /// error" — and until DESIGN.md §42 nothing published it. §38.6 is what
    /// that cost: `search_man` reported a flag meaning *this process could
    /// embed a query* and a caller read it as *both halves answered*. The
    /// two differ exactly when a corpus indexed without the weights is
    /// served by a build that has them, and this is the method that can
    /// tell them apart.
    pub fn semantic_ready(&self) -> bool {
        self.semantic.is_ready()
    }

    /// Attach a reranker over the fused window. Without one, the fused
    /// order stands — see [`rerank`] for what the reranker is for, which is
    /// not primarily reordering.
    pub fn with_reranker(mut self, reranker: Box<dyn rerank::Reranker>) -> Self {
        self.reranker = reranker;
        self
    }

    pub fn set_reranker(&mut self, reranker: Box<dyn rerank::Reranker>) {
        self.reranker = reranker;
    }

    pub fn reranker(&self) -> &dyn rerank::Reranker {
        self.reranker.as_ref()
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

    /// A request's section and heading filters, as the retrievers need them.
    ///
    /// Sections are expanded from groups to the exact names this index holds
    /// — a bare `3` becomes every section in group 3 that is here — and
    /// headings are canonicalized, so `exit codes` becomes `EXIT STATUS`.
    /// Both so a retriever can compare by equality rather than reimplement
    /// the matching rules; see [`semantic::Confinement`].
    ///
    /// A section filter matching nothing this index holds comes back empty,
    /// and empty means "every section" to a retriever — so this alone would
    /// turn `sections: ["42"]` into no filter at all. That is why
    /// [`Self::outside_request`] reads the caller's own filter rather than
    /// this expansion: the retriever is told what to confine to, the guard
    /// is told what was asked for, and a section this host has never heard
    /// of returns nothing rather than everything.
    fn resolve_filters(&self, request: &SearchRequest) -> Result<(Vec<String>, Vec<String>)> {
        let sections = if request.sections.is_empty() {
            Vec::new()
        } else {
            self.meta
                .sections()?
                .into_iter()
                .filter(|section| request.sections.iter().any(|want| want.matches(section)))
                .map(|section| section.as_str().to_string())
                .collect()
        };
        let headings = request
            .headings
            .iter()
            .map(|heading| manpage_parser::headings::canonicalize_query(heading))
            .filter(|heading| !heading.is_empty())
            .collect();
        Ok((sections, headings))
    }

    /// Whether a hit breaks the filter the caller asked for.
    ///
    /// The last line of defence, and it is here because §12.4's bug was not
    /// that one retriever filtered badly but that nothing downstream
    /// checked. Confinement is what makes the answer *good* — a filtered
    /// window would have to be 76 deep to hold `flock(2)` at all — and this
    /// is what makes it *correct*, for any retriever, including one that
    /// cannot confine itself and one written later that forgets to.
    fn outside_request(row: &meta::ChunkRow, request: &SearchRequest) -> bool {
        let wrong_section = !request.sections.is_empty()
            && !request
                .sections
                .iter()
                .any(|want| want.matches(&row.section));
        let wrong_heading = !request.headings.is_empty()
            && !request
                .headings
                .iter()
                .any(|want| manpage_parser::headings::matches(&row.heading, want));
        wrong_section || wrong_heading
    }

    /// Ask the semantic half directly, bypassing fusion.
    ///
    /// Public for the same reason [`Self::chunks`] is: one retriever's own
    /// list is the only view that distinguishes a page that matched badly
    /// from one that was crowded out by pages matching the same. The index
    /// owns the store, and LMDB will not open the same environment twice in
    /// one process, so a diagnostic cannot just open its own.
    pub fn semantic_search(&self, query: &str, limit: usize) -> Result<Vec<semantic::SemanticHit>> {
        self.semantic
            .search(query, limit, &semantic::Confinement::default())
    }

    /// Ask the lexical half directly, bypassing fusion. The counterpart of
    /// [`Self::semantic_search`], and needed with it: which of the two lists
    /// is missing a page decides what kind of fix it needs.
    pub fn lexical_search(&self, request: &SearchRequest) -> Result<Vec<lexical::Scored>> {
        Ok(self.lexical.search(request, self.fusion.over_fetch)?.hits)
    }

    /// The words the lexical half will look for in `query`, after flag
    /// tokens, query syntax and function words are removed.
    ///
    /// For the §15 audit, which has to ask "does this query share a word
    /// with its target page" in the same terms the retriever would.
    pub fn content_words(&self, query: &str) -> Result<Vec<String>> {
        self.lexical.content_words(query)
    }

    /// How many of the index's documents carry `word`, and how many there
    /// are. For weighting the §15 audit by how telling a shared word is.
    pub fn word_frequency(&self, word: &str) -> Result<(u64, u64)> {
        self.lexical.frequency(word)
    }

    /// Every word of a page's own text, as the index tokenized it.
    ///
    /// The other half of the same audit: the set of words a query could
    /// overlap with. Built from the page's chunks rather than from the file,
    /// so it is what was indexed and not what was on disk.
    pub fn page_words(&self, name: &str, section: Option<&Section>) -> Result<Vec<String>> {
        let env_id = self.env(None)?;
        let exact = section.map(|section| query::SectionFilter::Exact(section.clone()));
        let Some(page) = self.meta.find_page(env_id, name, exact.as_ref())? else {
            return Ok(Vec::new());
        };
        let ids = self.meta.chunk_ids_for_page(page.page_id)?;
        let rows = self.meta.chunks_by_id(&ids, None)?;
        let mut text = String::new();
        // The name and headings too: a query word landing on the page name
        // is the strongest lexical match there is (`text_query` boosts it
        // fourfold), so leaving it out would understate the overlap.
        text.push_str(name);
        text.push(' ');
        for row in rows.values() {
            text.push_str(&row.heading);
            text.push(' ');
            text.push_str(&row.body);
            text.push(' ');
        }
        self.lexical.content_words(&text)
    }

    /// How much the lexical half had to relax to answer `request`.
    ///
    /// A diagnostic's view of the signal §14 weighs: `Relax::Nothing` means
    /// two thirds of the query's words were required, and anything else
    /// means the pass found nothing until it dropped to a single word.
    pub fn lexical_relaxation(&self, request: &SearchRequest) -> Result<lexical::Relax> {
        Ok(self
            .lexical
            .search(request, self.fusion.over_fetch)?
            .relaxed)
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
        self.meta.chunks_by_id(ids, None)
    }

    pub fn directory(&self) -> &Path {
        &self.dir
    }

    /// Index every page under `roots`, skipping files whose size and mtime are
    /// unchanged unless `force`.
    ///
    /// `progress` is called as pages are parsed, for MCP progress
    /// notifications during a first build.
    /// One retriever's list with everything the environment cannot reach
    /// removed, ranks closed up.
    ///
    /// This runs before fusion, and that is the only interesting thing about
    /// it. RRF scores a chunk's *position* in each list, so a chunk the
    /// caller cannot see must not hold a position: leaving it in and
    /// dropping it afterwards gives the right set of hits in an order that
    /// charges them for pages the caller was never going to be shown.
    /// DESIGN.md §10.5 has what that cost, measured.
    ///
    /// Kept now that both retrievers confine themselves, where it should
    /// find nothing to remove. It is the only check that does not depend on
    /// a retriever's own copy of the environment being current — a bitmap
    /// or a labelled document is state written by the last reindex, and
    /// `claims` is the thing those were derived from. A redundant indexed
    /// probe per candidate is the cheapest insurance in this file.
    fn reachable<'a>(
        &self,
        env_id: i64,
        hits: impl Iterator<Item = (&'a String, f32)>,
    ) -> Result<(Vec<String>, Vec<f32>)> {
        let (ids, scores): (Vec<String>, Vec<f32>) =
            hits.map(|(id, score)| (id.clone(), score)).unzip();
        let visible = self.meta.visible_chunks(env_id, &ids)?;
        Ok(ids
            .into_iter()
            .zip(scores)
            .zip(visible)
            .filter_map(|(hit, keep)| keep.then_some(hit))
            .unzip())
    }

    /// Resolve an environment name to its id, defaulting to the host's own
    /// manual.
    fn env(&self, name: Option<&str>) -> Result<i64> {
        let name = name.unwrap_or(manpage_parser::HOST);
        self.meta
            .env_id(name)?
            .ok_or_else(|| Error::NoSuchEnvironment {
                name: name.to_string(),
            })
    }

    /// Every environment this index resolves against.
    pub fn environments(&self) -> Result<Vec<manpage_parser::Environment>> {
        self.meta.environments()
    }

    /// Register an environment over the roots given, replacing any of the
    /// same name.
    ///
    /// The environment exists immediately and claims nothing: its roots have
    /// not been walked. [`Self::reindex`] walks them — it discovers over the
    /// manpath *and* every registered environment's roots — and that is when
    /// the pages under them become findable. Registered environments inherit
    /// nothing and are parsed as untrusted trees, which is the whole point
    /// of the mechanism: `/tmp/host-b/man` copied off another machine is not
    /// this host's manual and must not resolve `.so` includes into it.
    pub fn register_environment(&mut self, name: &str, roots: Vec<PathBuf>) -> Result<()> {
        self.meta
            .put_environment(&manpage_parser::Environment::registered(name, roots))?;
        Ok(())
    }

    /// Drop an environment and its claims. The pages stay indexed; the next
    /// reindex notices that their claims moved and rewrites them.
    pub fn forget_environment(&mut self, name: &str) -> Result<bool> {
        let dropped = self.meta.forget_environment(name)?;
        // Dropped from the retriever too, so a name that no longer resolves
        // cannot still be confining a query.
        self.semantic.forget_environment(name)?;
        Ok(dropped)
    }

    /// Index every page the request's scope reaches, skipping files whose
    /// size and mtime are unchanged unless forced.
    ///
    /// `progress` is called as pages are parsed, for MCP progress
    /// notifications during a first build.
    ///
    /// `cancel` is asked at every page, every batch and every embed flush,
    /// and a pass that is withdrawn stops taking new work and then finishes
    /// the way any pass finishes — see [`cancel`] for what that leaves
    /// behind and why it is not a new state to reason about. It is a
    /// required argument rather than an `Option` for the reason
    /// [`semantic::Confinement`] gives for being one struct rather than
    /// three: an axis every caller has to look at is one no caller can
    /// ignore by not mentioning it.
    pub fn reindex(
        &mut self,
        request: &ReindexRequest,
        progress: &mut dyn FnMut(&progress::Tick),
        cancel: &cancel::Cancel<'_>,
    ) -> Result<ReindexReport> {
        let started = Instant::now();
        let force = request.force;
        let discovered_roots = manpage_parser::man_roots(&request.roots);

        // A registered environment's roots are not on the manpath — that is
        // what makes it registered — so they have to be walked too or it
        // would resolve nothing but what the host already had.
        let registered: Vec<manpage_parser::Environment> = self
            .meta
            .environments()?
            .into_iter()
            .filter(|env| env.origin == manpage_parser::Origin::Registered)
            .collect();
        // Roots that are *only* registered, and whose environment has not
        // been trusted explicitly. A root on the manpath is the host's own
        // however many environments also name it, so trust follows
        // provenance and the host wins; `Environment::trust` is the caller's
        // override for a tree it vouches for.
        let mut untrusted_roots = Vec::new();
        for root in registered
            .iter()
            .filter(|env| !env.trusted)
            .flat_map(|env| &env.roots)
        {
            if !discovered_roots.contains(root) && !untrusted_roots.contains(root) {
                untrusted_roots.push(root.clone());
            }
        }

        // Two parsers, because trust follows provenance (§3.3, §10.5). A
        // tree that arrived over `scp` from another machine must not resolve
        // its `.so` includes into this host's manual, which is exactly what
        // `untrusted()` confines: includes stay inside the page's own root
        // and may not traverse a symlink out of it.
        self.parser = ManParser::new().with_include_roots(discovered_roots.clone());
        let foreign = ManParser::new()
            .with_include_roots(untrusted_roots.clone())
            .untrusted();

        let envs = manpage_parser::with_registered(
            manpage_parser::environments(&discovered_roots),
            &registered,
        );
        let mut env_ids = Vec::with_capacity(envs.len());
        let mut env_names = std::collections::HashMap::new();
        for env in &envs {
            let id = self.meta.put_environment(env)?;
            env_ids.push(id);
            env_names.insert(id, env.name.clone());
        }

        // What this pass walks, and which environments it may therefore
        // speak for.
        //
        // An environment can only be resolved correctly if every root on
        // its search path was walked: `resolve_for` applies first-root-wins
        // over the claims this pass discovered, and a root it never looked
        // at contributes no claim to be shadowed by. So the scope is not
        // "the environment named" but *every environment whose search path
        // this pass covers* — which for a full pass is all of them, and for
        // a pass scoped to `homebrew` is `homebrew` and the `system` it
        // extends. Taking the extra ones is free: their roots were walked
        // either way, and leaving them out would strand claims this pass is
        // in a position to get right.
        let walked = match request.environment.as_deref() {
            None => {
                let mut all = discovered_roots.clone();
                all.extend(untrusted_roots.iter().cloned());
                all
            }
            Some(name) => {
                let env = envs.iter().find(|env| env.name == name).ok_or_else(|| {
                    Error::NoSuchEnvironment {
                        name: name.to_string(),
                    }
                })?;
                // A scoped pass folds against the database rather than
                // against the pages it discovered, because the identical
                // page it would have folded into may be outside the scope.
                // That question is always answerable now: a page is keyed
                // by its content, so there is no such thing as an indexed
                // page whose content the index does not know. It used to
                // need a guard, and a migration to make the guard pass.
                env.search_path(&envs)
            }
        };
        let scope: Vec<i64> = envs
            .iter()
            .zip(&env_ids)
            .filter(|(env, _)| env.search_path(&envs).iter().all(|r| walked.contains(r)))
            .map(|(_, id)| *id)
            .collect();
        let scoped = request.environment.is_some();
        tracing::info!(
            roots = walked.len(),
            environments = scope.len(),
            scope = request.environment.as_deref().unwrap_or("(every root)"),
            "reindex scope"
        );

        let found = manpage_parser::discover(&walked);
        let discovered = found.len();
        let walked_paths: Vec<String> = found
            .iter()
            .map(|file| file.path.to_string_lossy().to_string())
            .collect();
        let resolved = manpage_parser::resolve_within(found, &untrusted_roots);
        let pages = resolved.groups.len();

        // Every path this pass established still exists, which is two sets
        // and not one.
        //
        // What the removal pass is really asking is "is this file still on
        // disk". Every file the walk returned is, and so is every group's
        // representative — and those are not the same list in either
        // direction. A file folded away into another group is on disk and is
        // nobody's representative; a `.so` stub pointing out of its own root
        // makes the *target* the representative, and
        // `/usr/share/man/man1/cvcp.1` is one line of `.so` pointing into
        // `/System/Library/Filesystems/acfs.fs`, which no manual root
        // contains and no walk will ever return. Judging liveness by the
        // walk alone deletes those 75 pages on this host and re-indexes them
        // on the pass after; judging it by the groups alone deletes the
        // fingerprint of every folded file, which is the bookkeeping a
        // scoped pass exists to leave behind.
        let live_paths: std::collections::HashSet<String> = walked_paths
            .into_iter()
            .chain(
                resolved
                    .groups
                    .iter()
                    .map(|group| group.file.path.to_string_lossy().to_string()),
            )
            .collect();
        // Every file contributes exactly one name to exactly one group, so
        // the names account for every file that was not folded away.
        let named: usize = resolved.groups.iter().map(|g| g.names.len()).sum();
        let mut report = ReindexReport {
            // Reported from the host's own resolution rather than applied:
            // a page one environment shadows is another environment's only
            // copy, so nothing is discarded any more (DESIGN.md §10.5).
            shadowed: resolved.shadowed_in(&discovered_roots),
            aliases: named.saturating_sub(pages),
            scope: request.environment.clone(),
            ..ReindexReport::default()
        };
        tracing::info!(discovered, pages, environments = envs.len(), "resolved");

        // Every environment in scope's resolution, bucketed by the page it
        // lands on. One pass over each environment's claims rather than one
        // query per page per environment: sixteen environments over sixteen
        // thousand pages is a quarter of a million lookups either way, and
        // this way they are vector pushes.
        let mut claims: Vec<Vec<(i64, String, Section)>> = vec![Vec::new(); pages];
        for (env, env_id) in envs.iter().zip(&env_ids) {
            if !scope.contains(env_id) {
                continue;
            }
            for claim in resolved.resolve_for(&env.search_path(&envs)) {
                claims[claim.group].push((*env_id, claim.name.clone(), claim.section.clone()));
            }
        }

        // Decide everything with read-only queries first, so the write
        // transactions below stay short.
        //
        // A scoped pass asks one more question per page here: which of the
        // page's claims belong to environments it is not speaking for. Those
        // have to be added back before either the claim digest or the
        // lexical index's environment labels can describe the whole page —
        // the digest covers every claim, and a document rewritten with only
        // this pass's labels would drop the others out of the clause.
        let mut digests: Vec<String> = Vec::with_capacity(pages);
        let mut labels: Vec<Vec<String>> = Vec::with_capacity(pages);
        // Every name the page is claimed under anywhere, which for a folded
        // page is more than the group this pass built knows about: the page
        // already indexed may answer to names from a tree outside the scope,
        // and the lexical documents are rewritten from scratch, so a name
        // left out here is a name that stops matching.
        let mut aliases: Vec<Vec<(String, Section)>> = Vec::with_capacity(pages);
        for (at, group) in resolved.groups.iter().enumerate() {
            let mut keys: Vec<(String, String, Section)> = claims[at]
                .iter()
                .map(|(id, name, section)| {
                    (
                        env_names.get(id).cloned().unwrap_or_default(),
                        name.clone(),
                        section.clone(),
                    )
                })
                .collect();
            if scoped && !group.content.is_empty() {
                keys.extend(self.meta.claims_outside(&group.content, &scope)?);
            }
            digests.push(claim_digest(&keys));
            let mut seen: Vec<String> = Vec::new();
            for (env, _, _) in &keys {
                if !env.is_empty() && !seen.contains(env) {
                    seen.push(env.clone());
                }
            }
            labels.push(seen);

            let mut names = group.names.clone();
            for (_, name, section) in &keys {
                if !names.iter().any(|(seen, at)| seen == name && at == section) {
                    names.push((name.clone(), section.clone()));
                }
            }
            aliases.push(names);
        }

        // What this pass has to take out, which is one question now: a page
        // the pass is about to remove is not a page another page may fold
        // into.
        //
        // A scoped pass may only answer that question for what it could
        // have seen. Every other indexed path belongs to an environment it
        // never looked for, and absence from a pass that did not look is not
        // evidence of anything.
        let in_scope = |path: &str| !scoped || walked.iter().any(|root| under(path, root));

        // Files that are no longer on disk. Only the file rows: which pages
        // that kills is not a question about paths, and is left to
        // `sweep_unheld_pages` once every file this pass accounts for has
        // been written. A deleted copy of a duplicated page kills no page at
        // all.
        let mut gone = Vec::new();
        for path in self.meta.indexed_paths()? {
            if !live_paths.contains(&path) && in_scope(&path) {
                gone.push(path);
            }
        }
        report.removed = gone.len();

        // Pages whose content this index already holds, and where.
        //
        // The database's half of §3.4's content fold. The fold itself sees
        // the whole corpus at once and so needs no help; what it cannot see
        // is the index — and there are two ways a page's content can already
        // be in there.
        //
        // Under *another* path, which is the copied tree a scoped pass was
        // built for: the byte-identical page it would have folded into sits
        // outside the roots it walked.
        //
        // Or under *this* path, unchanged, with only the set of names
        // claiming it having moved — a symlink appeared beside it, a `.so`
        // stub now folds into it, an environment was registered that can see
        // it. Nothing about the page's text is different, so its chunks and
        // its vectors are already right, down to the ids, which are hashes
        // of that text. Re-inserting the page would re-chunk it and put
        // 2,509 pages through the embedding model to compute vectors
        // identical to the ones being thrown away. That was three quarters
        // of a quarter-hour in §10.5's table, and it is the open item §3.7
        // recorded and did not fix.
        //
        // Either way the write is the same: replace the claims, rewrite the
        // lexical documents, and leave the text alone. Nothing has to be
        // excluded here any more. The page being folded into is identified
        // by the content this pass just hashed off disk, and a page keyed by
        // content is not something this pass can be in the middle of taking
        // away — under the old key it could be, because the row belonged to
        // a path and the pass might be removing that path, so the fold had
        // to check it was not claiming against a row on its way out.
        // What each page in `todo` would count as, kept beside it because
        // `indexed`, `updated` and `folded` are incremented here — in the
        // decision phase, before a single page is parsed. On a complete pass
        // intent and outcome are the same thing and this is never read. On a
        // withdrawn one they are not, and a report saying `indexed: 40` for
        // four written pages would be the worst kind of wrong: a number that
        // looks like a measurement. §51.4.
        #[derive(Clone, Copy, PartialEq)]
        enum Outcome {
            Indexed,
            Updated,
            Folded,
        }
        let mut intent: Vec<(usize, Outcome)> = Vec::new();
        let mut todo = Vec::new();
        // Keyed by the page it came off, because a pass that stops early
        // may never reach it. Releasing the claims of a page whose bytes
        // have *not* moved yet would unclaim a page that is still correctly
        // indexed, so the list is narrowed to what the loop actually wrote
        // before any of it is applied. §51.4.
        let mut displaced: Vec<(usize, String)> = Vec::new();
        let mut folds: std::collections::HashMap<usize, (i64, Vec<String>)> =
            std::collections::HashMap::new();

        for (at, group) in resolved.groups.iter().enumerate() {
            let path = group.file.path.to_string_lossy().to_string();
            let unchanged = !group.content.is_empty()
                && self
                    .meta
                    .claim_digest_of_content(&group.content)?
                    .as_deref()
                    == Some(&digests[at]);
            if let Some((size, mtime)) = self.meta.fingerprint(&path)?
                && !force
                && group.file.looks_unchanged(size, mtime)
                && unchanged
            {
                report.skipped += 1;
                continue;
            }

            // `force` is "read it all again and mean it", so it does not
            // take this path: a caller who forces a reindex is asking for
            // the vectors to be rebuilt, which is the one thing folding
            // declines to do.
            let held = if force || group.content.is_empty() {
                None
            } else {
                self.meta.page_by_content(&group.content)?
            };
            if let Some(page_id) = held {
                report.folded += 1;
                intent.push((at, Outcome::Folded));
                folds.insert(at, (page_id, self.meta.chunk_ids_for_page(page_id)?));
                todo.push((at, path));
                continue;
            }

            match self.meta.fingerprint(&path)? {
                Some(_) => {
                    report.updated += 1;
                    intent.push((at, Outcome::Updated));
                }
                None => {
                    report.indexed += 1;
                    intent.push((at, Outcome::Indexed));
                }
            }
            // The bytes this path is about to stop holding.
            //
            // Those bytes may well still be a page: another root's copy of
            // them is untouched and still on disk, which is exactly what
            // keying pages by content is for. But they are no longer what
            // *this* path supplies, so the claims this pass is responsible
            // for have to come off that page — otherwise a page that
            // changed its name leaves the old name claimed against the old
            // bytes, answered out of a file that no longer says any such
            // thing. Released after the writing, below, where the page that
            // is taking those claims over already exists.
            if let Some(old) = self.meta.file_content(&path)?
                && old != group.content
            {
                displaced.push((at, old));
            }
            todo.push((at, path));
        }

        let mut writer = self.lexical.writer()?;
        // A folded page keeps its chunks in SQLite and its vectors in the
        // store — they are the same chunks, under the same content-derived
        // ids — but its lexical documents are rewritten, because a label set
        // is not something tantivy can add to a document in place.
        for (_, chunks) in folds.values() {
            for chunk_id in chunks {
                self.lexical.delete_chunk(&writer, chunk_id);
            }
        }

        let total = todo.len();
        let indexed_at = now_secs();
        let mut done = 0;

        // Progress, which is three phases and not one: see `progress`. The
        // striders turn raw counts into about `reports` ticks each, so the
        // number of pages — or passages — between two reports is derived
        // from how many reports were asked for rather than fixed.
        let reports = request.report_target();
        let mut parsing = progress::Strider::new(reports);
        let mut embedding = progress::Strider::new(reports);
        // Passages embedded so far, across every batch. The store reports
        // deltas; the running total and the estimate live here, because the
        // store cannot see the pass and the pass must not have to ask.
        let mut passages = 0usize;

        // Whether the caller withdrew, and which pages the loop reached
        // before it did. A complete pass reaches all of them, so both are
        // inert on the path every pass before this one took.
        let mut stopped = false;
        let mut reached: std::collections::HashSet<usize> =
            std::collections::HashSet::with_capacity(todo.len());

        // Batched so a long rebuild neither holds one enormous transaction nor
        // pays per-page commit costs.
        const BATCH: usize = 500;
        {
            // The files that have gone from disk, dropped before anything
            // is written back.
            //
            // Only the files. Nothing is removed here on account of being
            // *rewritten*: a page row no longer belongs to a path, so
            // rewriting what a path holds does not displace a row that has
            // to be got out of the way first. That is also why this no
            // longer has to be one transaction for fear of a collision
            // between batches — there is nothing to collide with.
            let transaction = self.meta.transaction()?;
            for path in &gone {
                MetaStore::remove_path(&transaction, path)?;
            }
            transaction.commit()?;
        }

        for batch in todo.chunks(BATCH) {
            let mut parsed = Vec::with_capacity(batch.len());
            let transaction = self.meta.transaction()?;
            for (at, path) in batch {
                let group = &resolved.groups[*at];
                // Parses the group as one page, under the name the page
                // declares for itself rather than whichever of its names the
                // directory walk happened to reach first.
                let parser = if untrusted_roots.contains(&group.file.root) {
                    &foreign
                } else {
                    &self.parser
                };
                match parser.parse_group(group) {
                    Ok(page) => {
                        let page_claims = meta::PageClaims {
                            rows: &claims[*at],
                            digest: &digests[*at],
                        };
                        match folds.get(at) {
                            // The page is already indexed, byte for byte,
                            // under a path outside this pass. Record the
                            // claims against it and the fingerprint of the
                            // file that led here, so a later pass can skip
                            // the file without re-reading it — and index no
                            // second copy of anything.
                            Some((page_id, _)) => {
                                MetaStore::touch_file(
                                    &transaction,
                                    &group.file,
                                    &group.content,
                                    indexed_at,
                                )?;
                                MetaStore::replace_claims(
                                    &transaction,
                                    *page_id,
                                    &scope,
                                    &page_claims,
                                    (&page.id.name, &page.id.section),
                                )?;
                            }
                            None => {
                                MetaStore::write_page(
                                    &transaction,
                                    &group.file,
                                    &page,
                                    &scope,
                                    &page_claims,
                                    indexed_at,
                                )?;
                                parsed.push(page.clone());
                            }
                        }
                        // Every other file holding these same bytes, so
                        // the page is known to be held by all of them and
                        // not just by whichever copy the walk reached
                        // first. This is what makes the page survive a
                        // later pass rewriting one root's copy: the other
                        // root's file still names its content. It also
                        // means the next pass can skip those copies on
                        // their fingerprints instead of reading and
                        // hashing them again.
                        for duplicate in &group.duplicates {
                            MetaStore::touch_file(
                                &transaction,
                                duplicate,
                                &group.content,
                                indexed_at,
                            )?;
                        }
                        self.lexical
                            .add_page(&writer, &page, &aliases[*at], &labels[*at])?;
                    }
                    Err(error) => {
                        report.failed += 1;
                        tracing::warn!(path = %path, %error, "skipping page");
                    }
                }
                done += 1;
                // Reached, whether it parsed or not, which is what the
                // claim release below is entitled to act on. A page that
                // failed to parse is a page this pass has had its go at.
                reached.insert(*at);
                if parsing.wants(done, Some(total)) {
                    progress(&progress::Tick::new(
                        progress::Phase::Parse,
                        done,
                        Some(total),
                    ));
                }
                // The finest grain this pass can stop at: one page, after
                // its writes are in the transaction and before the next
                // page is read. The transaction below still commits, so
                // stopping here loses nothing that was done.
                if cancel.cancelled() {
                    stopped = true;
                    break;
                }
            }
            transaction.commit()?;
            // After the metadata is committed, so a store that buffers is
            // never holding vectors for pages this index does not have.
            //
            // The reporter is built here rather than held across the loop
            // because it borrows the counters and `progress` itself, and a
            // closure that lived longer would own them for the whole pass.
            {
                let mut embedded = |delta: usize, remaining: usize| {
                    passages += delta;
                    // Exact rather than extrapolated: the retriever has
                    // just said how much of this flush is left, and
                    // everything already embedded is counted. A later
                    // batch's passages are not in it, so the total grows
                    // at a batch boundary — which is honest, where a
                    // guess that happened to equal `done` was not.
                    let left = Some(passages + remaining);
                    if embedding.wants(passages, left) {
                        progress(&progress::Tick::new(progress::Phase::Embed, passages, left));
                    }
                    // Asked here too, so a pass withdrawn during the slow
                    // phase stops at the end of this flush rather than at
                    // the end of the next one. The flush itself cannot be
                    // interrupted: `index_pages` takes a reporter and not a
                    // predicate, and widening that reaches into every
                    // implementation of the trait. §51.7.
                    if cancel.cancelled() {
                        stopped = true;
                    }
                };
                self.semantic.index_pages(&parsed, &mut embedded)?;
            }
            if stopped {
                break;
            }
        }

        // The three counts decided before any parsing, narrowed to the pages
        // the loop reached. Guarded on `stopped` rather than applied always,
        // so a complete pass takes a path no arithmetic touches and these
        // figures stay the ones every section in DESIGN.md measured.
        if stopped {
            let counted = |want: Outcome| {
                intent
                    .iter()
                    .filter(|(at, outcome)| *outcome == want && reached.contains(at))
                    .count()
            };
            report.indexed = counted(Outcome::Indexed);
            report.updated = counted(Outcome::Updated);
            report.folded = counted(Outcome::Folded);
        }

        // Only the pages whose bytes this pass actually moved. On a complete
        // pass this is every entry and the filter does nothing, which is the
        // property that makes it safe: the behaviour it changes is the one
        // that did not exist before.
        let displaced: Vec<String> = displaced
            .into_iter()
            .filter(|(at, _)| reached.contains(at))
            .map(|(_, content)| content)
            .collect();

        // The two things that can only be decided once every file row this
        // pass meant to write has been written.
        //
        // First the claims this pass is responsible for, off the pages whose
        // bytes have moved out from under them. Then every page no file on
        // disk holds any more — which is the whole of removal, and the only
        // thing that takes a page's chunks and vectors with it. Nothing
        // above this point deletes a page, so nothing above it has to guess
        // whether some other root still supplies one.
        {
            let transaction = self.meta.transaction()?;
            for content in &displaced {
                MetaStore::release_claims(&transaction, content, &scope)?;
            }
            let (orphaned, dropped) = MetaStore::sweep_unheld_pages(&transaction)?;
            transaction.commit()?;
            report.dropped = dropped;
            for chunk_id in &orphaned {
                self.lexical.delete_chunk(&writer, chunk_id);
            }
            // The same list, so the two indexes cannot come to disagree
            // about which chunks exist.
            self.semantic.forget_chunks(&orphaned)?;
        }

        // Pages that outlived the path this pass took them off.
        //
        // Their rows and their text are right — another root holds those
        // bytes, which is why the sweep kept them — but their lexical
        // documents were written with a label for every environment that
        // claimed the page, and this pass has just released its own. Left
        // alone the clause keeps offering the page inside a scope that no
        // longer reaches it. No wrong answers come of it, because the claims
        // decide what becomes a hit, but it spends a retrieval slot on a
        // page that cannot win one, on every query, until whichever
        // environment does supply it happens to be reindexed.
        //
        // Rebuilt from the database, not from this pass's resolution, which
        // never looked at the roots that still hold the page. The claims
        // that are left are the answer: they say which environments reach it
        // and under what names. The bytes are the same bytes, so the parse
        // yields the same chunk ids and the vectors are untouched.
        for content in &displaced {
            let Some((path, root)) = self.meta.holder_of(content)? else {
                continue;
            };
            if self.meta.page_by_content(content)?.is_none() {
                continue;
            }
            let keys = self.meta.claims_outside(content, &scope)?;
            let mut names: Vec<(String, Section)> = Vec::new();
            let mut seen: Vec<String> = Vec::new();
            for (env, name, section) in &keys {
                if !env.is_empty() && !seen.contains(env) {
                    seen.push(env.clone());
                }
                if !names.iter().any(|(n, s)| n == name && s == section) {
                    names.push((name.clone(), section.clone()));
                }
            }
            let parser = if untrusted_roots
                .iter()
                .any(|r| r == std::path::Path::new(&root))
            {
                &foreign
            } else {
                &self.parser
            };
            match parser.parse_path(&path) {
                Ok(page) => {
                    for chunk_id in self.meta.chunk_ids_for_content(content)? {
                        self.lexical.delete_chunk(&writer, &chunk_id);
                    }
                    self.lexical.add_page(&writer, &page, &names, &seen)?;
                }
                Err(error) => {
                    tracing::warn!(path = %path, %error, "could not relabel a displaced page");
                }
            }
        }

        writer.commit()?;
        self.lexical.refresh()?;

        // Whatever is still buffered, embedded before the trees are built
        // and reported as it goes. This used to happen inside `commit`
        // below, which is why a 32-page pass reported `32 of 32` and then
        // worked for two more minutes: the pass had announced itself
        // finished and the embedding had not started. See `progress`.
        {
            let mut embedded = |delta: usize, remaining: usize| {
                passages += delta;
                let left = Some(passages + remaining);
                if embedding.wants(passages, left) {
                    progress(&progress::Tick::new(progress::Phase::Embed, passages, left));
                }
            };
            self.semantic.flush_pending(&mut embedded)?;
        }
        // The phase's closing count, where the strider has not already
        // sent it. Without the guard the last flush reports twice, because
        // a flush ending is exactly when `wants` fires.
        if passages > 0 && !embedding.already_reported(passages) {
            progress(&progress::Tick::new(
                progress::Phase::Embed,
                passages,
                Some(passages),
            ));
        }

        // Builds the approximate-search trees, which for a first index is by
        // far the longest step in this function. One step, not a count:
        // arroy builds over every vector at once and offers no way to watch
        // it. Reported as a phase anyway, because "started" and "finished"
        // is strictly more than a caller had before.
        progress(&progress::Tick::new(progress::Phase::Build, 0, Some(1)));
        self.semantic.commit()?;
        progress(&progress::Tick::new(progress::Phase::Build, 1, Some(1)));

        // Each environment's reach, handed to the semantic retriever so it
        // can confine a query instead of filtering afterwards. After the
        // commit, because a retriever that buffers has not assigned its
        // passages anything to be named by until it flushes — and for every
        // environment rather than the ones in scope, because removing a page
        // inside the scope takes every environment's claim on it with it.
        for (env, env_id) in envs.iter().zip(&env_ids) {
            let chunks = self.meta.chunks_in(*env_id)?;
            self.semantic.set_environment(&env.name, &chunks)?;
        }

        // And each section's and heading's reach, for the same reason and in
        // the same place. Whole rather than in scope, like the environments:
        // a reindex that removes a page changes what its section reaches,
        // and these are two queries over a table the reindex has just
        // rewritten anyway. Unconditional, so a store written before facets
        // existed gains them on the next reindex without a re-embedding —
        // `commit` above rebuilds no trees when nothing changed, which is
        // what makes that cheap.
        let by_section = self.meta.chunks_by_section()?;
        let by_heading = self.meta.chunks_by_heading()?;
        self.semantic.set_facets(&by_section, &by_heading)?;

        // And then asks how well they came out. Only when something
        // changed: `commit` rebuilds nothing otherwise, so the trees — and
        // therefore the answer — are the ones the last reindex measured,
        // and a no-op reindex should stay a no-op.
        // Not on a withdrawn pass. The figure is read as a property of the
        // corpus — §9's proxy was trusted for twenty sections on exactly
        // that reading — and one measured over a corpus half-written would
        // describe a forest nobody can rebuild. §51.4.
        if report.indexed + report.updated + report.removed > 0 && !stopped {
            report.semantic_recall = self.semantic.recall_check(RECALL_PROBES, RECALL_WINDOW)?;
            if let Some(check) = report.semantic_recall {
                self.meta.set_meta(
                    "semantic_recall",
                    &serde_json::to_string(&check).expect("four scalars serialize"),
                )?;
                if check.mean < RECALL_FLOOR_MEAN || check.worst < RECALL_FLOOR_WORST {
                    tracing::warn!(
                        mean = check.mean,
                        worst = check.worst,
                        probes = check.probes,
                        "the approximate index is returning less of its own \
                         window than expected; searches will miss pages that \
                         are indexed. More trees or a larger node budget \
                         (ManIndex's semantic store) buy it back"
                    );
                } else {
                    tracing::info!(mean = check.mean, worst = check.worst, "semantic recall");
                }
            }
        }
        // Every live page was written this pass, so every document in the
        // lexical index carries its environments and the clause can be
        // required. Only a full pass can say that: a scoped one wrote a
        // slice of the corpus and knows nothing about the documents outside
        // it, and a pass that skipped pages says nothing either way — those
        // pages were labelled by whichever pass last wrote them, and if that
        // pass predates the field they carry no label at all. So the flag is
        // only ever set by a complete pass that wrote everything, and once
        // set it stays, because every later write labels too.
        // `!stopped` belongs in this conjunction for the same reason
        // `report.skipped == 0` does, and the comment above is the argument:
        // the flag claims every live page carries its environments, and a
        // pass that stopped early wrote a prefix of them. Without this a
        // cancelled first pass would set it — nothing skipped, nothing
        // scoped — and the clause would be required against documents that
        // have no label at all. §51.4.
        if !scoped && report.skipped == 0 && !stopped && self.lexical.can_confine() {
            self.meta.set_meta(LEXICAL_SCHEME, LEXICAL_ENV_SCHEME)?;
            self.lexical.set_confining(true);
        }
        self.meta.set_meta("updated_at", &indexed_at.to_string())?;
        if let Some(model) = self.semantic.model_id() {
            self.meta.set_meta("embedding_model", &model)?;
        }

        report.cancelled = stopped;
        report.duration_ms = started.elapsed().as_millis() as u64;
        Ok(report)
    }

    /// Ask the reranker to judge the head of the fused window.
    ///
    /// Returns relevance by chunk id for the candidates it judged, and an
    /// empty map when there is no reranker — in which case nothing is
    /// fetched, nothing is copied and the fused order stands untouched,
    /// which is the property [`rerank::NoReranking`] exists to guarantee.
    ///
    /// `candidates` is in fused order, so the window is its prefix. A
    /// candidate whose row is missing (deleted since the last commit) is
    /// skipped rather than offered, because the reranker would have nothing
    /// to judge; it does not consume a slot of the window, since the window
    /// bounds the work the reranker does and a row that is not there is no
    /// work.
    fn judge(
        &self,
        query: &str,
        candidates: &[String],
        rows: &std::collections::HashMap<String, meta::ChunkRow>,
    ) -> Result<std::collections::HashMap<String, f32>> {
        let window = self.reranker.window();
        if window == 0 || candidates.is_empty() {
            return Ok(std::collections::HashMap::new());
        }
        let passages: Vec<rerank::Passage> = candidates
            .iter()
            .filter_map(|chunk_id| rows.get(chunk_id))
            .take(window)
            .map(|row| rerank::Passage::clipped(&row.chunk_id, &row.heading, &row.body))
            .collect();
        if passages.is_empty() {
            return Ok(std::collections::HashMap::new());
        }
        let judgments = self.reranker.judge(query, &passages)?;
        // A judgment for something that was not offered is dropped rather
        // than trusted. It would have to come from a reranker inventing a
        // chunk id, and a fabricated id that reached `ranked` would be
        // looked up in `rows`, miss, and silently shorten the answer — a
        // wrong result that looks like a thin corpus.
        let offered: std::collections::HashSet<&str> =
            passages.iter().map(|p| p.chunk_id.as_str()).collect();
        Ok(judgments
            .into_iter()
            .filter(|judgment| offered.contains(judgment.chunk_id.as_str()))
            .map(|judgment| (judgment.chunk_id, judgment.relevance))
            .collect())
    }

    /// `search_man`: hybrid ranked search over chunks.
    pub fn search(&self, request: &SearchRequest) -> Result<Vec<SearchHit>> {
        let limit = request.effective_limit();
        let env_name = request
            .environment
            .as_deref()
            .unwrap_or(manpage_parser::HOST);
        let env_id = self.env(Some(env_name))?;
        // A retriever that cannot be told about the environment ranks over
        // the whole index and is filtered afterwards, so a narrow
        // environment has to be asked for proportionally more before the
        // filter thins it to nothing — and the scale is capped, so an
        // environment narrower than [`MAX_REACH_SCALE`] could return fewer
        // than `limit` hits even though it held more. That is a wrong
        // answer bounded by a constant, which is the kind of bug that never
        // shows up in a mean.
        //
        // Once both halves filter inside themselves — arroy's candidate
        // bitmap and the lexical clause — the lists come back already
        // confined, nothing is thinned after ranking, and there is nothing
        // for the scale to compensate for. So it goes, cap and all: a
        // retriever asked for `limit * over_fetch` hits in an environment
        // now returns that many if the environment holds them.
        let over_fetch = if self.lexical.confining() {
            self.fusion.over_fetch
        } else {
            let reach = self.meta.claim_share(env_id)?;
            let scale = (1.0 / reach).clamp(1.0, MAX_REACH_SCALE);
            ((self.fusion.over_fetch as f32) * scale).ceil() as usize
        };
        // Resolved once and handed to both the semantic retriever and the
        // guard below, so the two cannot disagree about what was asked for.
        let (want_sections, want_headings) = self.resolve_filters(request)?;
        let lexical = self.lexical.search(request, over_fetch)?;
        let lexical_hits = lexical.hits;
        let (lexical_ids, lexical_scores) = self.reachable(
            env_id,
            lexical_hits.iter().map(|hit| (&hit.chunk_id, hit.score)),
        )?;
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
            // Confined inside arroy rather than filtered afterwards: see
            // [`semantic::SemanticIndex::search`].
            self.semantic.search(
                &request.query,
                limit * over_fetch,
                &semantic::Confinement::in_environment(Some(env_name))
                    .with_sections(&want_sections)
                    .with_headings(&want_headings),
            )?
        };
        let (semantic_ids, semantic_scores) = self.reachable(
            env_id,
            semantic_hits.iter().map(|hit| (&hit.chunk_id, hit.score)),
        )?;

        // Which entry won each chunk, in each list, before fusion flattens
        // the two into one ranking of chunk ids. Both retrievers return at
        // most one hit per chunk — each keeps its best-scoring document or
        // vector and drops the rest — so the position in the list is the
        // rank of the entry recorded beside it.
        let lexical_entries = attribution(
            lexical_hits
                .iter()
                .map(|hit| (hit.chunk_id.as_str(), hit.entry_id.as_deref())),
        );
        let semantic_entries = attribution(
            semantic_hits
                .iter()
                .map(|hit| (hit.chunk_id.as_str(), hit.entry_id.as_deref())),
        );

        let fused = rrf::fuse_scored(
            &[
                rrf::RankedList::weighted(&lexical_ids, self.fusion.lexical_weight)
                    .with_scores(&lexical_scores),
                rrf::RankedList::weighted(&semantic_ids, self.fusion.semantic_weight)
                    .with_scores(&semantic_scores),
            ],
            self.fusion.k,
            self.fusion.tie_break,
            self.fusion.best_bonus,
            self.fusion.score_weight,
        );

        // Resolve more than will be returned, because which hits survive the
        // per-page cap below cannot be known without knowing their pages.
        let candidates: Vec<String> = fused
            .iter()
            .take(limit * over_fetch)
            .map(|(id, _)| id.clone())
            .collect();
        // Both lists were filtered before fusion, so everything here is
        // already reachable; the filter stays on as the invariant's own
        // check rather than as the place it is enforced.
        let mut rows = self.meta.chunks_by_id(&candidates, Some(env_id))?;
        // And the same for the section and heading filters, which both
        // retrievers now confine by. A hit that is still outside them came
        // from a retriever that could not confine itself, and it is dropped
        // here rather than returned: §2 and `SearchParams` promise the
        // caller confinement, and before §12.4 that promise was kept by
        // nobody.
        if !request.sections.is_empty() || !request.headings.is_empty() {
            rows.retain(|_, row| !Self::outside_request(row, request));
        }

        // The rerank step sits here and nowhere else: it needs the passage
        // text, which `chunks_by_id` has only just fetched, and it has to
        // run before the `limit` is taken, because deciding which
        // candidates survive that cut is the whole point.
        let judged = self.judge(&request.query, &candidates, &rows)?;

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

        // Judged candidates rank above unjudged ones, and the two are never
        // compared on value. A relevance from a cross-encoder and a fused
        // RRF score are not the same quantity — §22 is precisely the finding
        // that the system has no scale both can be read on — so a
        // comparison between them would be arithmetic on two different
        // units. The tier is the honest answer: inside the window the
        // reranker's judgment decides the order, and candidates it was not
        // given keep their fused order *below* that, which is also what
        // makes a reranker with a window shorter than the fused list a
        // meaningful thing to configure.
        let mut ranked: Vec<(u8, String, f32)> = Vec::with_capacity(candidates.len());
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
            let (tier, score) = match judged.get(&chunk_id) {
                Some(relevance) => (1, *relevance),
                None => (0, score),
            };
            ranked.push((tier, chunk_id, score * weight));
        }
        ranked.sort_by(|a, b| {
            b.0.cmp(&a.0)
                .then_with(|| b.2.partial_cmp(&a.2).unwrap_or(std::cmp::Ordering::Equal))
                .then_with(|| a.1.cmp(&b.1))
        });

        let mut terms: Vec<String> = text.split_whitespace().map(str::to_string).collect();
        terms.extend(flags);

        let mut hits = Vec::with_capacity(limit);
        let mut per_page: std::collections::HashMap<(String, manpage_parser::Section), usize> =
            std::collections::HashMap::new();
        for (_, chunk_id, score) in ranked {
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
                // Built by `manpage_parser::uri` and nowhere else. This site
                // and `manpage-mcp-server`'s parser each used to spell the
                // encoding themselves, and §26.9 is the bill for that:
                // `heading.replace(' ', "_")` against
                // `raw.replace('_', " ")` is a round trip only for headings
                // with no literal underscore, and 950 of the live index's
                // 6,693 distinct headings have one.
                chunk_uri: format!(
                    "man://{}/{}/{}",
                    row.section,
                    manpage_parser::uri::encode_name(&row.page_name),
                    manpage_parser::uri::encode_heading(&row.heading)
                ),
                chunk_id,
                page_name: row.page_name.clone(),
                section: row.section.clone(),
                heading: row.heading.clone(),
                flags: row.flags.iter().take(12).cloned().collect(),
                score,
                snippet: snippet::extract(&row.body, &terms, snippet::DEFAULT_WIDTH),
                // Filled in below, once the per-page cap has decided which
                // of these hits there is any point attributing.
                matched_entry: None,
            });
        }
        // After the per-page cap rather than before it: the attribution
        // costs one SQLite read per hit, and the hits that lost that cap
        // are not hits.
        self.attribute(&mut hits, &lexical_entries, &semantic_entries)?;
        Ok(hits)
    }

    /// Record which flag entry won each hit, where one did.
    ///
    /// Both retrievers index something finer than the chunk they return —
    /// one vector per flag entry, one lexical document per flag entry — and
    /// both know which of those won. Fusion compares chunk ids and can
    /// carry neither, so the knowledge is picked back up here from the
    /// lists as they came in.
    ///
    /// When both lists attribute the same chunk to *different* entries, the
    /// one that ranked better in its own list wins, and a tie goes to the
    /// lexical half because it matched the query's literal words. Rank is
    /// the quantity the two lists can be compared on at all — it is the
    /// premise [`rrf`] is built on, and §22 is the finding that their
    /// scores are not comparable — so this reuses it rather than inventing
    /// a second rule.
    fn attribute(
        &self,
        hits: &mut [SearchHit],
        lexical: &std::collections::HashMap<&str, (usize, &str)>,
        semantic: &std::collections::HashMap<&str, (usize, &str)>,
    ) -> Result<()> {
        let mut wanted: Vec<String> = hits
            .iter()
            .filter_map(|hit| winning_entry(&hit.chunk_id, lexical, semantic))
            .map(str::to_string)
            .collect();
        wanted.sort();
        wanted.dedup();
        if wanted.is_empty() {
            return Ok(());
        }
        let found = self.meta.matched_entries(&wanted)?;
        for hit in hits {
            hit.matched_entry = winning_entry(&hit.chunk_id, lexical, semantic)
                .and_then(|entry_id| found.get(entry_id).cloned());
        }
        Ok(())
    }

    /// `get_man_section`: bounded text for named headings of one page.
    /// Every chunk id of the page `name` resolves to, for diagnostics.
    ///
    /// Retrieval works in chunk ids and a question about retrieval is asked
    /// about a page, so answering "where did this page rank" needs the
    /// translation. `manpage-embed`'s `why` example is the caller: it reads a
    /// target page's rank out of a raw retriever's output, which carries
    /// chunk ids and nothing else.
    pub fn chunk_ids_of_page(&self, name: &str) -> Result<Vec<String>> {
        let env_id = self.env(None)?;
        let Some(page) = self.meta.find_page(env_id, name, None)? else {
            return Ok(Vec::new());
        };
        self.meta.chunk_ids_for_page(page.page_id)
    }

    pub fn get_section(&self, request: &SectionRequest) -> Result<Option<SectionResponse>> {
        let env_id = self.env(request.environment.as_deref())?;
        let Some(page) = self
            .meta
            .find_page(env_id, &request.name, request.section.as_ref())?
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
                .map(|heading| manpage_parser::headings::canonicalize_query(heading))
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
            .sections_for_name(env_id, &request.name)?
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
            see_also: self.meta.see_also(env_id, page.page_id)?,
        }))
    }

    /// `lookup_flag`: the definition of one flag or symbol on one page.
    pub fn lookup_flag(&self, request: &FlagRequest) -> Result<FlagResponse> {
        let env_id = self.env(request.environment.as_deref())?;
        let Some(page) = self
            .meta
            .find_page(env_id, &request.name, request.section.as_ref())?
        else {
            return Ok(FlagResponse {
                exact: Vec::new(),
                near: Vec::new(),
                near_found: 0,
                near_by_prefix: false,
                page_found: false,
            });
        };
        let exact = self.meta.exact_flag(page.page_id, request.flag.trim())?;
        let near = if exact.is_empty() {
            self.meta.near_flags(page.page_id, request.flag.trim())?
        } else {
            crate::query::NearFlags::default()
        };
        Ok(FlagResponse {
            exact,
            near: near.matches,
            near_found: near.found,
            near_by_prefix: near.by_prefix,
            page_found: true,
        })
    }

    /// Whether this host's manual carries `name` in exactly `section`.
    ///
    /// Exact, not a section group: a caller asking about `printf(1)` is not
    /// asking about `printf(3)`.
    pub fn has_page(&self, name: &str, section: &manpage_parser::Section) -> Result<bool> {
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
        section: &manpage_parser::Section,
    ) -> Result<Option<(String, manpage_parser::Section)>> {
        let filter = SectionFilter::Exact(section.clone());
        Ok(self
            .meta
            .find_page(self.env(None)?, name, Some(&filter))?
            .map(|page| (page.name, page.section)))
    }

    /// `get_see_also`: cross references out of one page.
    pub fn see_also(
        &self,
        name: &str,
        section: Option<&SectionFilter>,
        environment: Option<&str>,
    ) -> Result<Option<Vec<ManRefOut>>> {
        let env_id = self.env(environment)?;
        let Some(page) = self.meta.find_page(env_id, name, section)? else {
            return Ok(None);
        };
        Ok(Some(self.meta.see_also(env_id, page.page_id)?))
    }

    /// Page names for completing a `name` argument.
    pub fn complete_page_names(
        &self,
        prefix: &str,
        limit: usize,
        environment: Option<&str>,
    ) -> Result<Vec<String>> {
        self.meta
            .complete_names(self.env(environment)?, prefix, limit)
    }

    /// Headings of the page claimed under `name`, for completing a
    /// `headings` argument.
    pub fn complete_headings(
        &self,
        name: &str,
        prefix: &str,
        limit: usize,
        environment: Option<&str>,
    ) -> Result<Vec<String>> {
        self.meta
            .complete_headings(self.env(environment)?, name, prefix, limit)
    }

    /// Flag tokens documented by the page claimed under `name`.
    pub fn complete_flags(
        &self,
        name: &str,
        prefix: &str,
        limit: usize,
        environment: Option<&str>,
    ) -> Result<Vec<String>> {
        self.meta
            .complete_flags(self.env(environment)?, name, prefix, limit)
    }

    /// `man://index/stats`.
    pub fn stats(&self) -> Result<IndexStats> {
        let mut stats = self.meta.stats()?;
        if stats.embedding_model.is_none() {
            stats.embedding_model = self.semantic.model_id();
        }
        stats.rerank_model = self.reranker.model_id();
        // Keyed off the model rather than off the count, so a store that is
        // attached and empty reports 0 and a missing store reports nothing.
        // The two are different states and a caller checking for drift after
        // a reindex needs to tell them apart.
        stats.vectors = self.semantic.model_id().map(|_| self.semantic.len());
        stats.confines_lexically = self.lexical.confining();
        Ok(stats)
    }
}

/// Chunk id to the rank and entry id of the hit that carried it.
///
/// One retriever's list, which holds at most one hit per chunk, so the first
/// value seen for a chunk is also its best and a later duplicate is ignored
/// rather than trusted. Hits with no entry are left out: they are the chunk
/// matching on its own prose, and absence is what says so.
fn attribution<'a>(
    hits: impl Iterator<Item = (&'a str, Option<&'a str>)>,
) -> std::collections::HashMap<&'a str, (usize, &'a str)> {
    let mut out: std::collections::HashMap<&str, (usize, &str)> = std::collections::HashMap::new();
    for (rank, (chunk_id, entry_id)) in hits.enumerate() {
        if let Some(entry_id) = entry_id {
            out.entry(chunk_id).or_insert((rank, entry_id));
        }
    }
    out
}

/// The entry one chunk is attributed to, across both lists.
///
/// Better rank wins; a tie goes to the lexical half. See
/// [`ManIndex::attribute`].
fn winning_entry<'a>(
    chunk_id: &str,
    lexical: &std::collections::HashMap<&'a str, (usize, &'a str)>,
    semantic: &std::collections::HashMap<&'a str, (usize, &'a str)>,
) -> Option<&'a str> {
    match (lexical.get(chunk_id), semantic.get(chunk_id)) {
        (Some((lexical_rank, lexical_entry)), Some((semantic_rank, semantic_entry))) => {
            Some(if semantic_rank < lexical_rank {
                semantic_entry
            } else {
                lexical_entry
            })
        }
        (Some((_, entry)), None) | (None, Some((_, entry))) => Some(entry),
        (None, None) => None,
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

/// Hash of a page's whole claim set, as `(environment name, name, section)`.
///
/// Names rather than ids, so an index whose environments were renumbered
/// does not look as though every page in it moved. Sorted, because the order
/// the claims were collected in is not a property of the page, and deduped,
/// because a pass scoped to one environment assembles the set from two
/// sources — what it resolved, and what the database holds for the
/// environments it is not speaking for.
fn claim_digest(keys: &[(String, String, Section)]) -> String {
    let mut keys: Vec<(&str, &str, &str)> = keys
        .iter()
        .map(|(env, name, section)| (env.as_str(), name.as_str(), section.as_str()))
        .collect();
    keys.sort_unstable();
    keys.dedup();
    let mut hasher = blake3::Hasher::new();
    for (env, name, section) in keys {
        for part in [env, name, section] {
            hasher.update(part.as_bytes());
            hasher.update(&[0x1f]);
        }
    }
    hasher.finalize().to_hex()[..24].to_string()
}

/// Whether `path` lies under `root`.
///
/// A string prefix rather than `Path::starts_with`, because both sides came
/// from the same root list: the question is which root a discovered file was
/// found under, not whether two paths are the same place by different names.
fn under(path: &str, root: &Path) -> bool {
    let root = root.to_string_lossy();
    path.len() > root.len()
        && path.starts_with(root.as_ref())
        && path.as_bytes()[root.len()] == b'/'
}

fn now_secs() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::{attribution, clip, winning_entry};

    #[test]
    fn a_list_attributes_each_chunk_to_its_best_entry() {
        let map = attribution(
            [
                ("chunk-a", Some("entry-1")),
                ("chunk-b", None),
                // A second hit for a chunk already seen cannot happen from
                // either retriever as written, and if one ever does the
                // better-ranked attribution is the one to keep.
                ("chunk-a", Some("entry-2")),
            ]
            .into_iter(),
        );
        assert_eq!(map.get("chunk-a"), Some(&(0, "entry-1")));
        assert_eq!(map.get("chunk-b"), None, "prose belongs to no entry");
    }

    #[test]
    fn the_better_ranked_list_names_the_entry_and_a_tie_goes_to_lexical() {
        let lexical = attribution([("chunk", Some("lexical-entry"))].into_iter());
        let semantic =
            attribution([("other", Some("x")), ("chunk", Some("semantic-entry"))].into_iter());
        // Lexical rank 0 against semantic rank 1.
        assert_eq!(
            winning_entry("chunk", &lexical, &semantic),
            Some("lexical-entry")
        );
        // Semantic rank 0 against lexical rank 1 reverses it.
        let lexical_later =
            attribution([("other", Some("x")), ("chunk", Some("lexical-entry"))].into_iter());
        let semantic_first = attribution([("chunk", Some("semantic-entry"))].into_iter());
        assert_eq!(
            winning_entry("chunk", &lexical_later, &semantic_first),
            Some("semantic-entry")
        );
        // Equal ranks: the half that matched the query's literal words.
        let semantic_first = attribution([("chunk", Some("semantic-entry"))].into_iter());
        assert_eq!(
            winning_entry("chunk", &lexical, &semantic_first),
            Some("lexical-entry")
        );
    }

    #[test]
    fn a_chunk_neither_list_attributed_is_left_alone() {
        let empty = attribution([("chunk", None)].into_iter());
        assert_eq!(winning_entry("chunk", &empty, &empty), None);
        assert_eq!(winning_entry("absent", &empty, &empty), None);
    }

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
