//! The vector half of the index: `arroy` trees over LMDB.

use std::path::Path;

use arroy::distances::Cosine;
use heed::types::{Bytes, Str, U32};
use heed::{CommitOrAbort, Database, Env, EnvOpenOptions};
use manpage_index::semantic::{Confinement, RecallCheck, SemanticHit, SemanticIndex};
use manpage_parser::ManPage;
use rand::SeedableRng;
use roaring::RoaringBitmap;

use crate::{Embedder, Error, Result, passage};

/// Arroy wants one `u16` index per vector space; we have exactly one.
const SPACE: u16 = 0;

/// LMDB maps its whole file; this is a ceiling, not an allocation.
/// 300,000 × 384 × `f32` is 440 MiB of vectors, and arroy's trees roughly
/// double that, so 4 GiB leaves room to grow without a resize dance.
/// Key prefixes in the `facets` database, one per axis.
///
/// Two axes in one database so that a query narrowing both reads one db
/// twice rather than two dbs once, and so that `clear` on a reindex cannot
/// leave one axis stale while the other is rewritten.
const SECTION_KEY: &str = "s:";
const HEADING_KEY: &str = "h:";

const MAP_SIZE: usize = 4 * 1024 * 1024 * 1024;

/// How many vectors to hold in memory before writing a batch to LMDB.
const FLUSH_EVERY: usize = 2_048;

/// The trees are built from a fixed seed, so two indexes built from the same
/// corpus answer the same way. An approximate index that is also
/// irreproducible is untestable.
const SEED: u64 = 0x6d616e2d726167;

/// How much of arroy's node budget to buy by default.
///
/// §3.7.12 measured this knob and left it off, because at the time it won no
/// cases: the approximate search returned 84.9% of the true window and the
/// 15% it lost happened not to be any labelled answer. That was a property
/// of one corpus's trees, not of the retriever, and §10.5 found it out the
/// hard way — adding 8,675 vectors reshuffled the trees, and three labelled
/// answers fell out of the window for no other reason. At ×4 they come back
/// and the scan is flat from there, so this is the cheapest point on a
/// plateau rather than a peak. DESIGN.md §3.7.12, §10.5.
const OVERSAMPLING: usize = 4;

/// Passage id, big-endian so LMDB's byte order is also numeric order.
type PassageId = U32<heed::byteorder::BigEndian>;

pub struct VectorStore<E> {
    env: Env,
    /// The vectors and their trees.
    vectors: arroy::Database<'static, Cosine>,
    /// Passage id to the chunk a hit resolves to, and the flag entry it was
    /// built from when it was built from one. See [`encode_owner`].
    owner: Database<'static, PassageId, Str>,
    /// Chunk id to its passage ids, as little-endian `u32`s. Needed only to
    /// delete a chunk's vectors when its page changes.
    passages: Database<'static, Str, Bytes>,
    /// Small scalars: the next passage id, the model that wrote the vectors.
    state: Database<'static, Str, Str>,
    /// Environment name to the passage ids it can reach, as a serialized
    /// roaring bitmap — arroy's own candidate type, so the query path does
    /// no conversion. DESIGN.md §10.5.
    candidates: Database<'static, Str, Bytes>,
    /// Section and heading reach, keyed `s:<section>` and `h:<heading>`.
    facets: Database<'static, Str, Bytes>,
    embedder: E,
    /// Multiplies arroy's `search_k`, which decides how much of the corpus a
    /// query actually scores. See [`Self::with_oversampling`].
    oversampling: Option<std::num::NonZeroUsize>,
    /// How many trees to build. `None` leaves it to arroy, which sized this
    /// corpus at 110. See [`Self::with_tree_count`].
    tree_count: Option<usize>,
    /// An absolute node budget, which [`Self::with_oversampling`] cannot
    /// express because its default moves with the tree count.
    search_k: Option<std::num::NonZeroUsize>,
    next_id: u32,
    /// Buffered passages awaiting a batch embed.
    pending: Vec<passage::Passage>,
    /// Chunks whose existing vectors are about to be superseded by something
    /// in `pending`, and have to go before it is written.
    ///
    /// DESIGN.md §35: without this a forced pass added a second copy of every
    /// vector in the corpus and deleted nothing, because `flush` appends to a
    /// chunk's id list and the only deletion path takes the chunks of pages
    /// that have left the disk — of which a forced pass has none.
    ///
    /// Recorded when a page is buffered and drained by the next `flush`,
    /// which is what makes it correct for a chunk whose passages straddle a
    /// flush boundary: the deletion happens once, before the first of its new
    /// ids exists, and the second flush appends to what the first wrote
    /// rather than deleting it.
    stale: Vec<String>,
    /// Whether anything was written since the last [`SemanticIndex::commit`].
    dirty: bool,
}

impl<E: Embedder> VectorStore<E> {
    /// Open the store in `dir`, creating it when absent.
    ///
    /// Refuses to reuse vectors written by a different model: embeddings from
    /// two models share a coordinate space only by coincidence, and a
    /// mismatch would show up as quietly terrible results rather than an
    /// error.
    pub fn open(dir: &Path, embedder: E) -> Result<Self> {
        std::fs::create_dir_all(dir).map_err(|source| Error::Io {
            path: dir.to_path_buf(),
            source,
        })?;
        let env = unsafe {
            EnvOpenOptions::new()
                .map_size(MAP_SIZE)
                // Six: vectors, owner, passages, state, candidates, facets.
                // LMDB fixes this at open time and does not persist it, so
                // raising it needs no migration — but a store opened with a
                // smaller number than it holds cannot see the rest.
                .max_dbs(6)
                .open(dir)
        }?;

        // heed 0.23 hands out databases only from inside this closure, and
        // only makes them `'static` once the creating transaction commits.
        let wtxn = env.write_txn()?;
        let (vectors, owner, passages, state, candidates, facets) = env
            .create_databases_and_commit(wtxn, |dbo, wtxn| {
                let vectors = dbo
                    .database_options()
                    .types::<arroy::internals::KeyCodec, arroy::internals::NodeCodec<Cosine>>()
                    .name("vectors")
                    .create(wtxn)?;
                let owner = dbo.create_database::<PassageId, Str>(wtxn, Some("owner"))?;
                let passages = dbo.create_database::<Str, Bytes>(wtxn, Some("passages"))?;
                let state = dbo.create_database::<Str, Str>(wtxn, Some("state"))?;
                let candidates = dbo.create_database::<Str, Bytes>(wtxn, Some("candidates"))?;
                // Separate from `candidates` rather than sharing its keyspace
                // under a prefix: an environment name is an arbitrary string
                // the user chooses, so an environment called `2` and the
                // section `2` would collide, and the collision would present
                // as a query confined to the wrong thing rather than as an
                // error.
                let facets = dbo.create_database::<Str, Bytes>(wtxn, Some("facets"))?;
                Ok::<_, heed::Error>(CommitOrAbort::<_, ()>::Commit((
                    vectors, owner, passages, state, candidates, facets,
                )))
            })?
            .unwrap_commit();

        let mut wtxn = env.write_txn()?;
        let next_id = state
            .get(&wtxn, "next_id")?
            .and_then(|raw| raw.parse().ok())
            .unwrap_or(0);
        let stored_model = state.get(&wtxn, "model")?.map(str::to_string);
        match stored_model {
            Some(model) if model != embedder.model_id() => {
                return Err(Error::ModelMismatch {
                    stored: model,
                    opened_with: embedder.model_id().to_string(),
                });
            }
            Some(_) => {}
            None => state.put(&mut wtxn, "model", embedder.model_id())?,
        }
        wtxn.commit()?;

        Ok(Self {
            env,
            vectors,
            owner,
            passages,
            state,
            candidates,
            facets,
            embedder,
            oversampling: std::num::NonZeroUsize::new(OVERSAMPLING),
            tree_count: None,
            search_k: None,
            next_id,
            pending: Vec::new(),
            stale: Vec::new(),
            dirty: false,
        })
    }

    /// Scale how much of the corpus a query scores, overriding
    /// [`OVERSAMPLING`].
    ///
    /// arroy inspects `search_k` nodes and defaults it to `n_trees × count`,
    /// which on this corpus returns 84.9% of the true candidate window and
    /// as little as 36% on the worst query — losing 28 of the chunks that
    /// belong in a window's first six, summed over the labelled set. This
    /// multiplies that budget, and passing 1 asks for arroy's own default,
    /// which is what the recall diagnostics compare against.
    /// DESIGN.md §3.7.12.
    #[must_use]
    pub fn with_oversampling(mut self, oversampling: std::num::NonZeroUsize) -> Self {
        self.oversampling = Some(oversampling);
        self
    }

    /// Fix the node budget outright.
    ///
    /// Needed to compare tree counts honestly: arroy's default `search_k` is
    /// `n_trees × count`, so doubling the trees doubles the work per query
    /// and any recall gain is confounded with simply looking harder. Pinning
    /// the budget asks the real question — whether more trees find more with
    /// the *same* effort.
    #[must_use]
    pub fn with_search_k(mut self, search_k: std::num::NonZeroUsize) -> Self {
        self.search_k = Some(search_k);
        self
    }

    /// Build this many trees instead of letting arroy choose.
    ///
    /// The other side of [`Self::with_oversampling`]: recall can be bought
    /// at query time by scoring more nodes, or at build time by having more
    /// trees to score. The second is paid once, and the vectors are
    /// untouched by it — rebuilding trees needs no encoder and no re-embed,
    /// which makes it the cheap experiment. DESIGN.md §3.7.12.
    #[must_use]
    pub fn with_tree_count(mut self, trees: usize) -> Self {
        self.tree_count = Some(trees);
        self
    }

    /// Rebuild the trees over the vectors already stored.
    ///
    /// [`SemanticIndex::commit`] skips a build it judges unnecessary, which
    /// is right on the indexing path and wrong here: changing
    /// [`Self::with_tree_count`] changes nothing arroy tracks, so the
    /// rebuild has to be asked for.
    pub fn rebuild_trees(&mut self) -> Result<()> {
        self.dirty = true;
        self.build()
    }

    /// Embed everything buffered and write it to LMDB.
    fn flush(&mut self, embedded: &mut dyn FnMut(usize, usize)) -> Result<()> {
        // Before the new ids exist, so that a chunk being re-embedded ends
        // the flush with one set of vectors rather than two. §35.
        if !self.stale.is_empty() {
            let stale = std::mem::take(&mut self.stale);
            self.forget(&stale)?;
        }
        if self.pending.is_empty() {
            return Ok(());
        }
        let batch = std::mem::take(&mut self.pending);
        let texts: Vec<String> = batch.iter().map(|p| p.text.clone()).collect();
        // The reporter goes all the way in, so the ticks come out of the
        // encoder's own batch loop rather than once per flush. A flush is
        // up to FLUSH_EVERY passages and minutes of work on a CPU backend;
        // reporting only at its edges is what left a caller watching
        // nothing. See `manpage_index::progress`.
        let vectors = self.embedder.embed_passages(&texts, embedded)?;

        let writer = arroy::Writer::<Cosine>::new(self.vectors, SPACE, self.embedder.dimensions());
        let mut wtxn = self.env.write_txn()?;
        // One chunk owns several passages, so ids are gathered per chunk
        // before writing: LMDB has no append-to-value.
        let mut added: std::collections::HashMap<&str, Vec<u32>> = std::collections::HashMap::new();
        for (item, vector) in batch.iter().zip(&vectors) {
            let id = self.next_id;
            self.next_id = self.next_id.checked_add(1).ok_or(Error::Full)?;
            writer.add_item(&mut wtxn, id, vector)?;
            self.owner.put(
                &mut wtxn,
                &id,
                &encode_owner(&item.chunk_id, item.entry_id.as_deref()),
            )?;
            added.entry(&item.chunk_id).or_default().push(id);
        }
        for (chunk_id, ids) in added {
            let mut all = read_ids(self.passages.get(&wtxn, chunk_id)?);
            all.extend(ids);
            self.passages.put(&mut wtxn, chunk_id, &write_ids(&all))?;
        }
        self.state
            .put(&mut wtxn, "next_id", &self.next_id.to_string())?;
        wtxn.commit()?;
        self.dirty = true;
        Ok(())
    }

    fn reader_count(&self) -> Result<u64> {
        let rtxn = self.env.read_txn()?;
        Ok(self.owner.len(&rtxn)?)
    }
}

impl<E: Embedder> SemanticIndex for VectorStore<E> {
    fn search(
        &self,
        query: &str,
        limit: usize,
        confine: &Confinement<'_>,
    ) -> manpage_index::Result<Vec<SemanticHit>> {
        self.hits_with(query, limit, None, confine)
            .map_err(|error| manpage_index::Error::Semantic(Box::new(error)))
    }

    fn set_facets(
        &mut self,
        sections: &[(String, Vec<String>)],
        headings: &[(String, Vec<String>)],
    ) -> manpage_index::Result<()> {
        self.record_facets(sections, headings)
            .map_err(|error| manpage_index::Error::Semantic(Box::new(error)))
    }

    fn set_environment(&mut self, name: &str, chunk_ids: &[String]) -> manpage_index::Result<()> {
        self.record_environment(name, chunk_ids)
            .map_err(|error| manpage_index::Error::Semantic(Box::new(error)))
    }

    fn forget_environment(&mut self, name: &str) -> manpage_index::Result<()> {
        self.drop_environment(name)
            .map_err(|error| manpage_index::Error::Semantic(Box::new(error)))
    }

    fn recall_check(
        &self,
        probes: usize,
        window: usize,
    ) -> manpage_index::Result<Option<RecallCheck>> {
        self.measure_recall(probes, window)
            .map_err(|error| manpage_index::Error::Semantic(Box::new(error)))
    }

    fn index_pages(
        &mut self,
        pages: &[ManPage],
        embedded: &mut dyn FnMut(usize, usize),
    ) -> manpage_index::Result<()> {
        self.buffer(pages, embedded)
            .map_err(|error| manpage_index::Error::Semantic(Box::new(error)))
    }

    /// The buffer's tail, embedded and reported before the trees are built.
    ///
    /// `build` below still flushes, so this is reporting and nothing else:
    /// a caller that skips it gets the same index, just silently.
    fn flush_pending(
        &mut self,
        embedded: &mut dyn FnMut(usize, usize),
    ) -> manpage_index::Result<()> {
        self.flush(embedded)
            .map_err(|error| manpage_index::Error::Semantic(Box::new(error)))
    }

    fn forget_chunks(&mut self, chunk_ids: &[String]) -> manpage_index::Result<()> {
        self.forget(chunk_ids)
            .map_err(|error| manpage_index::Error::Semantic(Box::new(error)))
    }

    fn commit(&mut self) -> manpage_index::Result<()> {
        self.build()
            .map_err(|error| manpage_index::Error::Semantic(Box::new(error)))
    }

    fn model_id(&self) -> Option<String> {
        Some(self.embedder.model_id().to_string())
    }

    fn is_ready(&self) -> bool {
        !self.dirty && self.reader_count().is_ok_and(|count| count > 0)
    }

    fn len(&self) -> u64 {
        self.reader_count().unwrap_or(0)
    }
}

impl<E: Embedder> VectorStore<E> {
    fn buffer(&mut self, pages: &[ManPage], embedded: &mut dyn FnMut(usize, usize)) -> Result<()> {
        for page in pages {
            let passages = passage::passages(page);
            // Per page rather than per passage: a chunk has several passages
            // and all of them are superseded together, so the chunk is named
            // once. A chunk with no passages left to it has no vectors to
            // lose either, so the set built from the new passages is the
            // whole of what this page can supersede.
            let chunks: std::collections::BTreeSet<&str> =
                passages.iter().map(|p| p.chunk_id.as_str()).collect();
            self.stale.extend(chunks.into_iter().map(str::to_string));
            self.pending.extend(passages);
            if self.pending.len() >= FLUSH_EVERY {
                self.flush(embedded)?;
            }
        }
        Ok(())
    }

    fn forget(&mut self, chunk_ids: &[String]) -> Result<()> {
        if chunk_ids.is_empty() {
            return Ok(());
        }
        let writer = arroy::Writer::<Cosine>::new(self.vectors, SPACE, self.embedder.dimensions());
        let mut wtxn = self.env.write_txn()?;
        let mut removed = false;
        for chunk_id in chunk_ids {
            let ids = read_ids(self.passages.get(&wtxn, chunk_id)?);
            for id in ids {
                writer.del_item(&mut wtxn, id)?;
                self.owner.delete(&mut wtxn, &id)?;
                removed = true;
            }
            self.passages.delete(&mut wtxn, chunk_id)?;
        }
        wtxn.commit()?;
        // Deleting items leaves the trees referring to them, so this needs a
        // rebuild exactly as much as adding does.
        self.dirty |= removed;
        Ok(())
    }

    /// Build the trees, which is what makes writes searchable.
    fn build(&mut self) -> Result<()> {
        // Still flushes, so `commit` alone remains sufficient to get every
        // passage into the index. A pass that called `flush_pending` first
        // leaves nothing here to do, and this is a no-op.
        self.flush(&mut |_, _| {})?;
        let mut wtxn = self.env.write_txn()?;
        let writer = arroy::Writer::<Cosine>::new(self.vectors, SPACE, self.embedder.dimensions());
        if !writer.need_build(&wtxn)? && !self.dirty {
            return Ok(());
        }
        let mut rng = rand::rngs::StdRng::seed_from_u64(SEED);
        let mut builder = writer.builder(&mut rng);
        if let Some(trees) = self.tree_count {
            builder.n_trees(trees);
        }
        builder.build(&mut wtxn)?;
        wtxn.commit()?;
        self.dirty = false;
        Ok(())
    }

    /// [`SemanticIndex::search`] with arroy's accuracy knob exposed.
    ///
    /// `search_k` is how many nodes the query may inspect, and it defaults to
    /// `n_trees × count` — so the number of candidates actually scored is a
    /// function of the tree shape, not of the corpus. This is the only way to
    /// ask whether a passage that *should* be in the window is missing
    /// because of the vectors or because of the search, and the two call for
    /// completely different fixes. A diagnostic: `search` uses the default.
    pub fn hits_with(
        &self,
        query: &str,
        limit: usize,
        search_k: Option<std::num::NonZeroUsize>,
        confine: &Confinement<'_>,
    ) -> Result<Vec<SemanticHit>> {
        if limit == 0 {
            return Ok(Vec::new());
        }
        let rtxn = self.env.read_txn()?;
        let Some(reader) = open_reader(&rtxn, self.vectors)? else {
            return Ok(Vec::new());
        };
        let vector = self.embedder.embed_query(query)?;
        // Declared before the query builder that borrows it, so it outlives
        // the borrow.
        //
        // The three axes intersect: an environment's reach, then the
        // sections asked for, then the headings. Each is `None` when it does
        // not narrow anything — no environment given, no values asked for,
        // or nothing recorded to narrow by — and `None` intersected with a
        // set is that set, so a query that narrows nothing reaches arroy
        // with no candidate list at all and pays nothing for the feature.
        let candidates = match confine.environment {
            Some(name) => self.candidates_for(&rtxn, name)?,
            None => None,
        };
        let sections = self.facet_candidates(&rtxn, SECTION_KEY, confine.sections)?;
        let headings = self.facet_candidates(&rtxn, HEADING_KEY, confine.headings)?;
        let candidates = [candidates, sections, headings]
            .into_iter()
            .flatten()
            .reduce(|left, right| left & right);

        // Over-fetch, because several passages of one chunk may all match and
        // they collapse to one result. A page documenting twenty flags would
        // otherwise fill the whole list with itself.
        let mut query_builder = reader.nns(limit.saturating_mul(4).max(limit));
        if let Some(candidates) = &candidates {
            query_builder.candidates(candidates);
        }
        if let Some(search_k) = search_k.or(self.search_k) {
            query_builder.search_k(search_k);
        } else if let Some(oversampling) = self.oversampling {
            query_builder.oversampling(oversampling);
        }
        let hits = query_builder.by_vector(&rtxn, &vector)?;

        let mut out: Vec<SemanticHit> = Vec::with_capacity(limit);
        for (item, distance) in hits {
            let Some(owner) = self.owner.get(&rtxn, &item)? else {
                continue;
            };
            let (chunk_id, entry_id) = decode_owner(owner);
            // Keep the best rank for each chunk and drop the rest. The
            // entry that survives with it is therefore the chunk's
            // best-ranked passage, which is the only one of its passages
            // that was ever going to be reported.
            if !out.iter().any(|seen| seen.chunk_id == chunk_id) {
                out.push(SemanticHit {
                    chunk_id: chunk_id.to_string(),
                    entry_id: entry_id.map(str::to_string),
                    // Negated because arroy's Cosine is a *distance* — nearer
                    // is smaller — and a `SemanticHit` score is
                    // higher-is-better. Only the order matters: fusion
                    // rescales this within the query before comparing it with
                    // anything.
                    score: -distance,
                });
                if out.len() == limit {
                    break;
                }
            }
        }
        Ok(out)
    }
}

impl<E: Embedder> VectorStore<E> {
    /// The true nearest chunks, by reading every vector in the store.
    ///
    /// Two seconds and 494 MB of I/O, so this is no one's query path — but
    /// an approximate index that is never checked against an exact one is an
    /// index whose recall nobody knows. It is the denominator for
    /// [`Self::hits_with`], and the only way to tell a retrieval failure
    /// from a ranking failure without guessing.
    pub fn exact_hits(&self, query: &str, limit: usize) -> Result<Vec<SemanticHit>> {
        if limit == 0 {
            return Ok(Vec::new());
        }
        let rtxn = self.env.read_txn()?;
        let Some(reader) = open_reader(&rtxn, self.vectors)? else {
            return Ok(Vec::new());
        };
        let query = self.embedder.embed_query(query)?;
        let norm: f32 = query.iter().map(|x| x * x).sum::<f32>().sqrt();

        let mut scored: Vec<(f32, u32)> = Vec::with_capacity(reader.n_items() as usize);
        for item in reader.iter(&rtxn)? {
            let (id, vector) = item?;
            let dot: f32 = query.iter().zip(&vector).map(|(x, y)| x * y).sum();
            let other: f32 = vector.iter().map(|x| x * x).sum::<f32>().sqrt();
            let cosine = dot / (norm * other).max(f32::EPSILON);
            // Reported as arroy reports it, so a caller can compare the two
            // lists without knowing which produced which.
            scored.push((-(1.0 - cosine) / 2.0, id));
        }
        scored.sort_by(|left, right| right.0.total_cmp(&left.0));

        let mut out: Vec<SemanticHit> = Vec::with_capacity(limit);
        for (score, id) in scored {
            let Some(owner) = self.owner.get(&rtxn, &id)? else {
                continue;
            };
            let (chunk_id, entry_id) = decode_owner(owner);
            if !out.iter().any(|seen| seen.chunk_id == chunk_id) {
                out.push(SemanticHit {
                    chunk_id: chunk_id.to_string(),
                    entry_id: entry_id.map(str::to_string),
                    score,
                });
                if out.len() == limit {
                    break;
                }
            }
        }
        Ok(out)
    }

    /// Measure the trees against an exact search, using the stored vectors
    /// as the queries.
    ///
    /// Probing with points that are already in the index is what makes this
    /// need no queries, no encoder and no labelled data — which is the whole
    /// reason it can run on anyone's corpus at the end of a reindex. It is
    /// also why the number it reports is optimistic: a query drawn from the
    /// dataset sits exactly on a leaf the trees were built around, so a real
    /// question is at least this hard to answer and probably harder. As a
    /// regression detector that is fine, and as an absolute figure it is a
    /// ceiling rather than an estimate. §3.7.12's 84.9% was measured the
    /// other way, with real queries, and the two numbers are not comparable.
    ///
    /// The probes are spread evenly through the id space rather than chosen
    /// at random, so two runs over one index agree: a check whose own value
    /// moves is no use for noticing that something else moved.
    ///
    /// One pass over every vector serves all the probes at once. Doing it
    /// per probe would be `probes` passes over 494 MB, which is the
    /// difference between a few seconds and a few minutes.
    fn measure_recall(&self, probes: usize, window: usize) -> Result<Option<RecallCheck>> {
        if probes == 0 || window == 0 {
            return Ok(None);
        }
        let rtxn = self.env.read_txn()?;
        let Some(reader) = open_reader(&rtxn, self.vectors)? else {
            return Ok(None);
        };
        let items = reader.item_ids();
        // Fewer vectors than the window asks for leaves nothing to be
        // approximate about: every search is exact and the figure would be
        // a tautology.
        if items.len() <= window as u64 {
            return Ok(None);
        }

        let step = (items.len() / probes as u64).max(1);
        let chosen: Vec<u32> = items.iter().step_by(step as usize).take(probes).collect();
        let mut queries = Vec::with_capacity(chosen.len());
        for &id in &chosen {
            let Some(vector) = reader.item_vector(&rtxn, id)? else {
                continue;
            };
            let norm = vector.iter().map(|x| x * x).sum::<f32>().sqrt();
            queries.push((id, vector, norm.max(f32::EPSILON)));
        }
        if queries.is_empty() {
            return Ok(None);
        }

        // The exact window for every probe, in one pass. A bounded
        // insertion into a `window`-length list beats a heap here: `window`
        // is tens, and almost every candidate loses to the worst kept one
        // after the first few hundred vectors, so the common case is a
        // single comparison.
        let mut exact: Vec<Vec<(f32, u32)>> = vec![Vec::with_capacity(window + 1); queries.len()];
        for item in reader.iter(&rtxn)? {
            let (id, vector) = item?;
            let norm = vector
                .iter()
                .map(|x| x * x)
                .sum::<f32>()
                .sqrt()
                .max(f32::EPSILON);
            for (at, (probe, query, query_norm)) in queries.iter().enumerate() {
                // A probe is its own nearest neighbour, in both lists, so
                // counting it would add the same constant to each and
                // flatter the result.
                if id == *probe {
                    continue;
                }
                let dot: f32 = query.iter().zip(&vector).map(|(x, y)| x * y).sum();
                let cosine = dot / (query_norm * norm);
                let keep = &mut exact[at];
                if keep.len() == window && cosine <= keep[window - 1].0 {
                    continue;
                }
                let at_pos = keep.partition_point(|(seen, _)| *seen > cosine);
                keep.insert(at_pos, (cosine, id));
                keep.truncate(window);
            }
        }

        let mut total = 0.0f32;
        let mut worst = 1.0f32;
        let mut counted = 0usize;
        for (at, (probe, _, _)) in queries.iter().enumerate() {
            let truth: std::collections::HashSet<u32> =
                exact[at].iter().map(|(_, id)| *id).collect();
            if truth.is_empty() {
                continue;
            }
            // The shipped configuration, so the figure describes what a
            // caller actually gets rather than an arroy default nothing
            // uses.
            let mut query_builder = reader.nns(window + 1);
            if let Some(search_k) = self.search_k {
                query_builder.search_k(search_k);
            } else if let Some(oversampling) = self.oversampling {
                query_builder.oversampling(oversampling);
            }
            let Some(found) = query_builder.by_item(&rtxn, *probe)? else {
                continue;
            };
            let hit = found
                .iter()
                .filter(|(id, _)| id != probe)
                .take(window)
                .filter(|(id, _)| truth.contains(id))
                .count();
            let fraction = hit as f32 / truth.len() as f32;
            total += fraction;
            worst = worst.min(fraction);
            counted += 1;
        }
        if counted == 0 {
            return Ok(None);
        }
        Ok(Some(RecallCheck {
            probes: counted,
            window,
            mean: total / counted as f32,
            worst,
        }))
    }

    /// Record which passages an environment can reach, as the bitmap arroy
    /// filters with.
    ///
    /// The chunk ids come from the metadata store, which is the only half of
    /// the index that knows what a claim is; this half knows which passages
    /// belong to a chunk. Neither could build this alone, which is why it
    /// crosses the boundary as a chunk list rather than as a query.
    fn record_environment(&mut self, name: &str, chunk_ids: &[String]) -> Result<()> {
        // Anything still buffered has no passage ids yet — they are assigned
        // by `flush` — so a page embedded earlier in this same reindex would
        // be missing from the bitmap and invisible to the semantic half of
        // its own environment. That is how it first went wrong: the bitmaps
        // were built before the commit that flushes, the lexical half has no
        // environment clause to go blind with, and the result searched
        // correctly while half of it did nothing.
        // Nothing to report: by the time a pass reaches this, its
        // passages are flushed and this is a no-op. It stays for the case
        // that brought it here — a caller doing this outside a pass.
        self.flush(&mut |_, _| {})?;
        let mut wtxn = self.env.write_txn()?;
        let mut bitmap = RoaringBitmap::new();
        for chunk_id in chunk_ids {
            bitmap.extend(read_ids(self.passages.get(&wtxn, chunk_id)?));
        }
        let mut raw = Vec::with_capacity(bitmap.serialized_size());
        bitmap
            .serialize_into(&mut raw)
            .map_err(|source| Error::Io {
                path: name.into(),
                source,
            })?;
        self.candidates.put(&mut wtxn, name, &raw)?;
        wtxn.commit()?;
        Ok(())
    }

    /// Replace every section and heading bitmap in one transaction.
    ///
    /// Written whole rather than as a delta, and cleared first, because a
    /// section that no longer has any chunks must stop confining to the
    /// chunks it used to have. One transaction because there are around
    /// 6,700 of these on this host — 25 sections and the rest headings — and
    /// a write txn each would make a no-op reindex slower than the reindex.
    fn record_facets(
        &mut self,
        sections: &[(String, Vec<String>)],
        headings: &[(String, Vec<String>)],
    ) -> Result<()> {
        // Same reason as `record_environment`: passages buffered but not
        // flushed have no ids to be named by, so a page embedded earlier in
        // this reindex would be missing from its own section's bitmap.
        // Nothing to report: by the time a pass reaches this, its
        // passages are flushed and this is a no-op. It stays for the case
        // that brought it here — a caller doing this outside a pass.
        self.flush(&mut |_, _| {})?;
        let mut wtxn = self.env.write_txn()?;
        self.facets.clear(&mut wtxn)?;
        let mut raw = Vec::new();
        for (prefix, entries) in [(SECTION_KEY, sections), (HEADING_KEY, headings)] {
            for (value, chunk_ids) in entries {
                let mut bitmap = RoaringBitmap::new();
                for chunk_id in chunk_ids {
                    bitmap.extend(read_ids(self.passages.get(&wtxn, chunk_id)?));
                }
                // A value every one of whose chunks has no passages — every
                // chunk of it skipped by `passage::SKIP`, say — is still
                // written, as an empty bitmap. Dropping it would make it
                // indistinguishable from a value this store has never heard
                // of, and those two have to answer differently: the first
                // confines to nothing, the second cannot confine at all.
                raw.clear();
                raw.reserve(bitmap.serialized_size());
                bitmap
                    .serialize_into(&mut raw)
                    .map_err(|source| Error::Io {
                        path: value.into(),
                        source,
                    })?;
                let key = format!("{prefix}{value}");
                self.facets.put(&mut wtxn, &key, &raw)?;
            }
        }
        wtxn.commit()?;
        Ok(())
    }

    /// The union of the named facet bitmaps, or `None` to confine nothing.
    ///
    /// `None` when nothing has been recorded at all, which is a store written
    /// before facets existed: it cannot honour the axis, and saying so lets
    /// the caller fall back rather than silently answering the empty set.
    /// A key that is absent from a populated db contributes nothing, because
    /// a section this corpus does not have really does reach no chunks.
    fn facet_candidates(
        &self,
        rtxn: &heed::RoTxn,
        prefix: &str,
        values: &[String],
    ) -> Result<Option<RoaringBitmap>> {
        if values.is_empty() || self.facets.is_empty(rtxn)? {
            return Ok(None);
        }
        let mut union = RoaringBitmap::new();
        for value in values {
            let key = format!("{prefix}{value}");
            if let Some(raw) = self.facets.get(rtxn, &key)? {
                union |= RoaringBitmap::deserialize_from(raw).map_err(|source| Error::Io {
                    path: value.into(),
                    source,
                })?;
            }
        }
        Ok(Some(union))
    }

    /// Whether this store has facet bitmaps to confine by.
    pub fn has_facets(&self) -> Result<bool> {
        let rtxn = self.env.read_txn()?;
        Ok(!self.facets.is_empty(&rtxn)?)
    }

    fn drop_environment(&mut self, name: &str) -> Result<()> {
        let mut wtxn = self.env.write_txn()?;
        self.candidates.delete(&mut wtxn, name)?;
        wtxn.commit()?;
        Ok(())
    }

    /// The candidate bitmap for an environment, or `None` for no filter.
    ///
    /// `None` means two different things on purpose, and the difference is
    /// the one that matters. A store with *no* environments recorded at all
    /// predates them, or belongs to an index that never ran a reindex after
    /// gaining them: filtering there would answer nothing for every query,
    /// which is the same silent catastrophe an empty name table would have
    /// been, so it searches everything instead. A store that does have
    /// environments and not this one answers nothing, because that is the
    /// truthful answer — an environment with no recorded reach reaches
    /// nothing, and the metadata store says the same.
    fn candidates_for(&self, rtxn: &heed::RoTxn, name: &str) -> Result<Option<RoaringBitmap>> {
        if self.candidates.is_empty(rtxn)? {
            return Ok(None);
        }
        let Some(raw) = self.candidates.get(rtxn, name)? else {
            return Ok(Some(RoaringBitmap::new()));
        };
        Ok(Some(RoaringBitmap::deserialize_from(raw).map_err(
            |source| Error::Io {
                path: name.into(),
                source,
            },
        )?))
    }

    /// How many passages an environment can reach, for the diagnostics.
    pub fn environment_len(&self, name: &str) -> Result<Option<u64>> {
        let rtxn = self.env.read_txn()?;
        if self.candidates.is_empty(&rtxn)? {
            return Ok(None);
        }
        Ok(self.candidates_for(&rtxn, name)?.map(|bitmap| bitmap.len()))
    }

    /// How many trees the build produced, which is what `search_k` is a
    /// multiple of.
    pub fn trees(&self) -> Result<usize> {
        let rtxn = self.env.read_txn()?;
        Ok(open_reader(&rtxn, self.vectors)?.map_or(0, |reader| reader.n_trees()))
    }

    /// Count what the store holds, from the store, rather than inferring it
    /// from what the writer is supposed to have done.
    ///
    /// DESIGN.md §34.2 inferred a store's growth from its file size and got
    /// the mechanism wrong, and §34.3 then offered three candidate
    /// explanations for a recall loss, all three of which this counts out.
    /// Every field here is read from a database rather than derived: the
    /// four counts disagree with each other when a write path is wrong, and
    /// a disagreement is the whole signal.
    pub fn audit(&self) -> Result<Audit> {
        let rtxn = self.env.read_txn()?;
        let reader = open_reader(&rtxn, self.vectors)?;
        let mut audit = Audit {
            items: reader.as_ref().map_or(0, |reader| reader.n_items()),
            trees: reader.as_ref().map_or(0, |reader| reader.n_trees()),
            owners: self.owner.len(&rtxn)?,
            chunks: self.passages.len(&rtxn)?,
            next_id: self
                .state
                .get(&rtxn, "next_id")?
                .and_then(|raw| raw.parse().ok())
                .unwrap_or(0),
            ..Audit::default()
        };

        // Per chunk: how many passage ids it claims, and how many of those
        // ids carry a vector some *other* id of the same chunk also carries.
        // A chunk's passages are distinct texts, so a repeated vector within
        // one chunk is a second copy of a passage rather than a coincidence.
        for entry in self.passages.iter(&rtxn)? {
            let (_, raw) = entry?;
            let ids = read_ids(Some(raw));
            audit.widest = audit.widest.max(ids.len());
            audit.passages += ids.len() as u64;
            let mut seen: std::collections::HashMap<Vec<u8>, usize> =
                std::collections::HashMap::with_capacity(ids.len());
            let mut repeated = false;
            for id in ids {
                let Some(reader) = &reader else { continue };
                let Some(vector) = reader.item_vector(&rtxn, id)? else {
                    audit.missing_vectors += 1;
                    continue;
                };
                // Bit-identical, not near: two embeddings of one text differ
                // in the last bits when their batches were different widths
                // (§32), so exact equality undercounts copies rather than
                // inventing them.
                let key: Vec<u8> = vector.iter().flat_map(|x| x.to_le_bytes()).collect();
                let count = seen.entry(key).or_default();
                *count += 1;
                if *count > 1 {
                    audit.repeated_vectors += 1;
                    repeated = true;
                }
            }
            if repeated {
                audit.chunks_with_repeats += 1;
            }
        }
        Ok(audit)
    }
}

/// What a store holds, counted. See [`VectorStore::audit`].
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct Audit {
    /// Vectors arroy will search.
    pub items: u64,
    /// Trees over them.
    pub trees: usize,
    /// Rows in the id-to-chunk map, which is how a hit gets a name.
    pub owners: u64,
    /// Chunks with at least one passage.
    pub chunks: u64,
    /// Passage ids the chunk map claims, summed. Equal to `items` when every
    /// vector is claimed by exactly one chunk and no claim dangles.
    pub passages: u64,
    /// The counter the next passage id comes from.
    pub next_id: u32,
    /// The most passage ids any one chunk claims.
    pub widest: usize,
    /// Ids whose vector is bit-identical to another id's of the same chunk.
    pub repeated_vectors: u64,
    /// Chunks holding at least one such pair.
    pub chunks_with_repeats: u64,
    /// Ids the chunk map claims that arroy has no vector for.
    pub missing_vectors: u64,
}

/// Open a reader, or `None` when nothing has been built yet.
fn open_reader<'t>(
    rtxn: &'t heed::RoTxn,
    database: arroy::Database<'static, Cosine>,
) -> Result<Option<arroy::Reader<'t, Cosine>>> {
    match arroy::Reader::open(rtxn, SPACE, database) {
        Ok(reader) => Ok(Some(reader)),
        // A store that has been written to but never built, or never written
        // to at all, is a normal state during a first index — not an error.
        Err(arroy::Error::MissingMetadata(_)) => Ok(None),
        Err(error) => Err(error.into()),
    }
}

/// Separates the chunk a passage resolves to from the entry it was built
/// from.
///
/// `0x1f`, the same byte `manpage_parser::chunk_id` separates its fields with,
/// and for the same reason: both ids are hex, so no id can contain it and no
/// pair of ids can be confused for another pair.
const OWNER_SEPARATOR: char = '\x1f';

/// Pack a passage's owner into the one string LMDB stores for it.
///
/// A chunk id alone where there is no entry, which is also exactly what a
/// store written before this field existed holds — so [`decode_owner`] reads
/// such a store as entries it cannot attribute rather than refusing it, and
/// adding the entry needed no migration and no model-version bump. The one
/// thing it cannot do is invent the attribution retroactively: an old store
/// answers with `None` until it is reindexed.
fn encode_owner(chunk_id: &str, entry_id: Option<&str>) -> String {
    match entry_id {
        Some(entry_id) => format!("{chunk_id}{OWNER_SEPARATOR}{entry_id}"),
        None => chunk_id.to_string(),
    }
}

/// Split what [`encode_owner`] packed.
fn decode_owner(raw: &str) -> (&str, Option<&str>) {
    match raw.split_once(OWNER_SEPARATOR) {
        Some((chunk_id, entry_id)) => (chunk_id, Some(entry_id)),
        None => (raw, None),
    }
}

fn read_ids(raw: Option<&[u8]>) -> Vec<u32> {
    raw.unwrap_or_default()
        .as_chunks::<4>()
        .0
        .iter()
        .map(|four| u32::from_le_bytes(*four))
        .collect()
}

fn write_ids(ids: &[u32]) -> Vec<u8> {
    ids.iter().flat_map(|id| id.to_le_bytes()).collect()
}

#[cfg(test)]
mod tests {
    use super::{decode_owner, encode_owner, read_ids, write_ids};

    #[test]
    fn owners_round_trip_with_and_without_an_entry() {
        let packed = encode_owner("chunk", Some("entry"));
        assert_eq!(decode_owner(&packed), ("chunk", Some("entry")));
        assert_eq!(decode_owner(&encode_owner("chunk", None)), ("chunk", None));
    }

    #[test]
    fn an_owner_written_before_the_entry_existed_still_reads() {
        // Every value in a store built before `encode_owner` is a bare chunk
        // id, and reading one has to mean "no attribution" rather than a
        // parse failure -- that property is what makes this change need no
        // migration.
        assert_eq!(decode_owner("bare-chunk-id"), ("bare-chunk-id", None));
    }

    #[test]
    fn passage_ids_round_trip() {
        let ids = vec![0u32, 1, 7, 4_294_967_295];
        assert_eq!(read_ids(Some(&write_ids(&ids))), ids);
    }

    #[test]
    fn a_chunk_with_no_passages_reads_as_empty() {
        assert!(read_ids(None).is_empty());
        assert!(read_ids(Some(&[])).is_empty());
    }
}
