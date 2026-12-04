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
    /// Whatever the semantic retriever failed at. Boxed because this crate
    /// deliberately knows nothing about embeddings: a vector store lives
    /// behind [`semantic::SemanticIndex`] and brings its own error type, and
    /// naming it here would drag the whole model stack into the lexical path.
    #[error("semantic index: {0}")]
    Semantic(#[source] Box<dyn std::error::Error + Send + Sync>),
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
/// a forest that split materially worse than either, while 0.50 on the
/// worst probe catches the shape of the failure that actually happened —
/// a forest that indexes most of the space adequately and one region of it
/// badly. A mean of 0.872 reads as healthy. A worst of 0.300 does not, and
/// should not have.
const RECALL_FLOOR_MEAN: f32 = 0.80;
const RECALL_FLOOR_WORST: f32 = 0.50;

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
        let mut lexical = LexicalIndex::open(&dir.join("tantivy"))?;
        lexical.set_confining(
            meta.get_meta(LEXICAL_SCHEME)?.as_deref() == Some(LEXICAL_ENV_SCHEME),
        );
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
        self.semantic.search(query, limit, None)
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
        let name = name.unwrap_or(man_parser::HOST);
        self.meta
            .env_id(name)?
            .ok_or_else(|| Error::NoSuchEnvironment {
                name: name.to_string(),
            })
    }

    /// Every environment this index resolves against.
    pub fn environments(&self) -> Result<Vec<man_parser::Environment>> {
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
            .put_environment(&man_parser::Environment::registered(name, roots))?;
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

    pub fn reindex(
        &mut self,
        roots: &[PathBuf],
        force: bool,
        progress: &mut dyn FnMut(usize, usize),
    ) -> Result<ReindexReport> {
        let started = Instant::now();
        let discovered_roots = man_parser::man_roots(roots);

        // A registered environment's roots are not on the manpath — that is
        // what makes it registered — so they have to be walked too or it
        // would resolve nothing but what the host already had.
        let registered: Vec<man_parser::Environment> = self
            .meta
            .environments()?
            .into_iter()
            .filter(|env| env.origin == man_parser::Origin::Registered)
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
        let mut all_roots = discovered_roots.clone();
        all_roots.extend(untrusted_roots.iter().cloned());

        // Two parsers, because trust follows provenance (§3.3, §10.5). A
        // tree that arrived over `scp` from another machine must not resolve
        // its `.so` includes into this host's manual, which is exactly what
        // `untrusted()` confines: includes stay inside the page's own root
        // and may not traverse a symlink out of it.
        self.parser = ManParser::new().with_include_roots(discovered_roots.clone());
        let foreign = ManParser::new()
            .with_include_roots(untrusted_roots.clone())
            .untrusted();

        let envs =
            man_parser::with_registered(man_parser::environments(&discovered_roots), &registered);
        let mut env_ids = Vec::with_capacity(envs.len());
        let mut env_names = std::collections::HashMap::new();
        for env in &envs {
            let id = self.meta.put_environment(env)?;
            env_ids.push(id);
            env_names.insert(id, env.name.clone());
        }

        let found = man_parser::discover(&all_roots);
        let discovered = found.len();
        let resolved = man_parser::resolve_within(found, &untrusted_roots);
        let pages = resolved.groups.len();
        // Every file contributes exactly one name to exactly one group, so
        // the names account for every file that was not folded away.
        let named: usize = resolved.groups.iter().map(|g| g.names.len()).sum();
        let mut report = ReindexReport {
            // Reported from the host's own resolution rather than applied:
            // a page one environment shadows is another environment's only
            // copy, so nothing is discarded any more (DESIGN.md §10.5).
            shadowed: resolved.shadowed_in(&discovered_roots),
            aliases: named.saturating_sub(pages),
            ..ReindexReport::default()
        };
        tracing::info!(discovered, pages, environments = envs.len(), "resolved");

        // Every environment's resolution, bucketed by the page it lands on.
        // One pass over each environment's claims rather than one query per
        // page per environment: sixteen environments over sixteen thousand
        // pages is a quarter of a million lookups either way, and this way
        // they are vector pushes.
        let mut claims: Vec<Vec<(i64, String, Section)>> = vec![Vec::new(); pages];
        for (env, env_id) in envs.iter().zip(&env_ids) {
            for claim in resolved.resolve_for(&env.search_path(&envs)) {
                claims[claim.group].push((*env_id, claim.name.clone(), claim.section.clone()));
            }
        }
        let digests: Vec<String> = claims
            .iter()
            .map(|rows| claim_digest(rows, &env_names))
            .collect();
        // The same claims as a set of environment names, which is all the
        // lexical half needs: it filters by environment, not by the name a
        // page is claimed under.
        let labels: Vec<Vec<String>> = claims
            .iter()
            .map(|rows| env_labels(rows, &env_names))
            .collect();

        // Decide everything with read-only queries first, so the write
        // transactions below stay short.
        let mut todo = Vec::new();
        let mut stale_chunks: Vec<String> = Vec::new();
        let mut live_paths = std::collections::HashSet::with_capacity(pages);

        for (at, group) in resolved.groups.into_iter().enumerate() {
            let path = group.file.path.to_string_lossy().to_string();
            live_paths.insert(path.clone());
            match self.meta.fingerprint(&path)? {
                Some((size, mtime))
                    if !force
                        && group.file.looks_unchanged(size, mtime)
                        && self.meta.claim_digest(&path)?.as_deref() == Some(&digests[at]) =>
                {
                    report.skipped += 1;
                }
                Some(_) => {
                    stale_chunks.extend(self.meta.chunk_ids_for_path(&path)?);
                    report.updated += 1;
                    todo.push((group, path, at));
                }
                None => {
                    report.indexed += 1;
                    todo.push((group, path, at));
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
            for (group, path, at) in batch {
                MetaStore::remove_path(&transaction, path)?;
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
                        MetaStore::insert_page(
                            &transaction,
                            &group.file,
                            &page,
                            &meta::PageClaims {
                                rows: &claims[*at],
                                digest: &digests[*at],
                            },
                            indexed_at,
                        )?;
                        self.lexical
                            .add_page(&writer, &page, &group.names, &labels[*at])?;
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

        // Each environment's reach, handed to the semantic retriever so it
        // can confine a query instead of filtering afterwards. After the
        // commit, because a retriever that buffers has not assigned its
        // passages anything to be named by until it flushes — and for every
        // environment rather than the ones that changed, because a page's
        // claims moving changes the reach of every environment that could
        // see it and recomputing is one query.
        for (env, env_id) in envs.iter().zip(&env_ids) {
            let chunks = self.meta.chunks_in(*env_id)?;
            self.semantic.set_environment(&env.name, &chunks)?;
        }

        // And then asks how well they came out. Only when something
        // changed: `commit` rebuilds nothing otherwise, so the trees — and
        // therefore the answer — are the ones the last reindex measured,
        // and a no-op reindex should stay a no-op.
        if report.indexed + report.updated + report.removed > 0 {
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
        // required. A pass that skipped pages says nothing either way:
        // those pages were labelled by whichever pass last wrote them, and
        // if that pass predates the field they carry no label at all. So
        // the flag is only ever set by a complete pass, and once set it
        // stays — every later write labels too.
        if report.skipped == 0 && self.lexical.can_confine() {
            self.meta.set_meta(LEXICAL_SCHEME, LEXICAL_ENV_SCHEME)?;
            self.lexical.set_confining(true);
        }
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
        let env_name = request.environment.as_deref().unwrap_or(man_parser::HOST);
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
        let lexical_hits = self.lexical.search(request, over_fetch)?;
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
            self.semantic
                .search(&request.query, limit * over_fetch, Some(env_name))?
        };
        let (semantic_ids, semantic_scores) = self.reachable(
            env_id,
            semantic_hits.iter().map(|hit| (&hit.chunk_id, hit.score)),
        )?;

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
            .take(limit * over_fetch)
            .map(|(id, _)| id.clone())
            .collect();
        // Both lists were filtered before fusion, so everything here is
        // already reachable; the filter stays on as the invariant's own
        // check rather than as the place it is enforced.
        let rows = self.meta.chunks_by_id(&candidates, Some(env_id))?;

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

    /// `man://index/stats`.
    pub fn stats(&self) -> Result<IndexStats> {
        let mut stats = self.meta.stats()?;
        if stats.embedding_model.is_none() {
            stats.embedding_model = self.semantic.model_id();
        }
        stats.confines_lexically = self.lexical.confining();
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

/// Hash of a page's whole claim set, under its environments' names.
///
/// Names rather than ids, so an index whose environments were renumbered
/// does not look as though every page in it moved. Sorted, because the
/// order claims are collected in follows the environment list and the digest
/// must not depend on it.
fn claim_digest(
    rows: &[(i64, String, Section)],
    names: &std::collections::HashMap<i64, String>,
) -> String {
    let mut keys: Vec<(&str, &str, &str)> = rows
        .iter()
        .map(|(id, name, section)| {
            (
                names.get(id).map(String::as_str).unwrap_or(""),
                name.as_str(),
                section.as_str(),
            )
        })
        .collect();
    keys.sort_unstable();
    let mut hasher = blake3::Hasher::new();
    for (env, name, section) in keys {
        for part in [env, name, section] {
            hasher.update(part.as_bytes());
            hasher.update(&[0x1f]);
        }
    }
    hasher.finalize().to_hex()[..24].to_string()
}

/// The distinct environments a page's claims belong to.
fn env_labels(
    rows: &[(i64, String, Section)],
    names: &std::collections::HashMap<i64, String>,
) -> Vec<String> {
    let mut labels: Vec<String> = Vec::new();
    for (id, _, _) in rows {
        if let Some(name) = names.get(id)
            && !labels.contains(name)
        {
            labels.push(name.clone());
        }
    }
    labels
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
