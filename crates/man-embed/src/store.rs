//! The vector half of the index: `arroy` trees over LMDB.

use std::path::Path;

use arroy::distances::Cosine;
use heed::types::{Bytes, Str, U32};
use heed::{CommitOrAbort, Database, Env, EnvOpenOptions};
use man_index::semantic::{SemanticHit, SemanticIndex};
use man_parser::ManPage;
use rand::SeedableRng;

use crate::{Embedder, Error, Result, passage};

/// Arroy wants one `u16` index per vector space; we have exactly one.
const SPACE: u16 = 0;

/// LMDB maps its whole file; this is a ceiling, not an allocation.
/// 300,000 × 384 × `f32` is 440 MiB of vectors, and arroy's trees roughly
/// double that, so 4 GiB leaves room to grow without a resize dance.
const MAP_SIZE: usize = 4 * 1024 * 1024 * 1024;

/// How many vectors to hold in memory before writing a batch to LMDB.
const FLUSH_EVERY: usize = 2_048;

/// The trees are built from a fixed seed, so two indexes built from the same
/// corpus answer the same way. An approximate index that is also
/// irreproducible is untestable.
const SEED: u64 = 0x6d616e2d726167;

/// Passage id, big-endian so LMDB's byte order is also numeric order.
type PassageId = U32<heed::byteorder::BigEndian>;

pub struct VectorStore<E> {
    env: Env,
    /// The vectors and their trees.
    vectors: arroy::Database<'static, Cosine>,
    /// Passage id to the chunk a hit resolves to.
    owner: Database<'static, PassageId, Str>,
    /// Chunk id to its passage ids, as little-endian `u32`s. Needed only to
    /// delete a chunk's vectors when its page changes.
    passages: Database<'static, Str, Bytes>,
    /// Small scalars: the next passage id, the model that wrote the vectors.
    state: Database<'static, Str, Str>,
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
    /// Buffered `(chunk_id, text)` awaiting a batch embed.
    pending: Vec<passage::Passage>,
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
                .max_dbs(4)
                .open(dir)
        }?;

        // heed 0.23 hands out databases only from inside this closure, and
        // only makes them `'static` once the creating transaction commits.
        let wtxn = env.write_txn()?;
        let (vectors, owner, passages, state) = env
            .create_databases_and_commit(wtxn, |dbo, wtxn| {
                let vectors = dbo
                    .database_options()
                    .types::<arroy::internals::KeyCodec, arroy::internals::NodeCodec<Cosine>>()
                    .name("vectors")
                    .create(wtxn)?;
                let owner = dbo.create_database::<PassageId, Str>(wtxn, Some("owner"))?;
                let passages = dbo.create_database::<Str, Bytes>(wtxn, Some("passages"))?;
                let state = dbo.create_database::<Str, Str>(wtxn, Some("state"))?;
                Ok::<_, heed::Error>(CommitOrAbort::<_, ()>::Commit((
                    vectors, owner, passages, state,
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
            embedder,
            oversampling: None,
            tree_count: None,
            search_k: None,
            next_id,
            pending: Vec::new(),
            dirty: false,
        })
    }

    /// Scale how much of the corpus a query scores.
    ///
    /// arroy inspects `search_k` nodes and defaults it to `n_trees × count`,
    /// which on this corpus returns 84.9% of the true candidate window and
    /// as little as 36% on the worst query — losing 28 of the chunks that
    /// belong in a window's first six, summed over the labelled set. This
    /// multiplies that budget. DESIGN.md §3.7.12.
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
    fn flush(&mut self) -> Result<()> {
        if self.pending.is_empty() {
            return Ok(());
        }
        let batch = std::mem::take(&mut self.pending);
        let texts: Vec<String> = batch.iter().map(|p| p.text.clone()).collect();
        let vectors = self.embedder.embed_passages(&texts)?;

        let writer = arroy::Writer::<Cosine>::new(self.vectors, SPACE, self.embedder.dimensions());
        let mut wtxn = self.env.write_txn()?;
        // One chunk owns several passages, so ids are gathered per chunk
        // before writing: LMDB has no append-to-value.
        let mut added: std::collections::HashMap<&str, Vec<u32>> = std::collections::HashMap::new();
        for (item, vector) in batch.iter().zip(&vectors) {
            let id = self.next_id;
            self.next_id = self.next_id.checked_add(1).ok_or(Error::Full)?;
            writer.add_item(&mut wtxn, id, vector)?;
            self.owner.put(&mut wtxn, &id, &item.chunk_id)?;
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
    fn search(&self, query: &str, limit: usize) -> man_index::Result<Vec<SemanticHit>> {
        self.hits_for(query, limit)
            .map_err(|error| man_index::Error::Semantic(Box::new(error)))
    }

    fn index_pages(&mut self, pages: &[ManPage]) -> man_index::Result<()> {
        self.buffer(pages)
            .map_err(|error| man_index::Error::Semantic(Box::new(error)))
    }

    fn forget_chunks(&mut self, chunk_ids: &[String]) -> man_index::Result<()> {
        self.forget(chunk_ids)
            .map_err(|error| man_index::Error::Semantic(Box::new(error)))
    }

    fn commit(&mut self) -> man_index::Result<()> {
        self.build()
            .map_err(|error| man_index::Error::Semantic(Box::new(error)))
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
    fn buffer(&mut self, pages: &[ManPage]) -> Result<()> {
        for page in pages {
            self.pending.extend(passage::passages(page));
            if self.pending.len() >= FLUSH_EVERY {
                self.flush()?;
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
        self.flush()?;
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

    fn hits_for(&self, query: &str, limit: usize) -> Result<Vec<SemanticHit>> {
        self.hits_with(query, limit, None)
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
    ) -> Result<Vec<SemanticHit>> {
        if limit == 0 {
            return Ok(Vec::new());
        }
        let rtxn = self.env.read_txn()?;
        let Some(reader) = open_reader(&rtxn, self.vectors)? else {
            return Ok(Vec::new());
        };
        let vector = self.embedder.embed_query(query)?;

        // Over-fetch, because several passages of one chunk may all match and
        // they collapse to one result. A page documenting twenty flags would
        // otherwise fill the whole list with itself.
        let mut query_builder = reader.nns(limit.saturating_mul(4).max(limit));
        if let Some(search_k) = search_k.or(self.search_k) {
            query_builder.search_k(search_k);
        } else if let Some(oversampling) = self.oversampling {
            query_builder.oversampling(oversampling);
        }
        let hits = query_builder.by_vector(&rtxn, &vector)?;

        let mut out: Vec<SemanticHit> = Vec::with_capacity(limit);
        for (item, distance) in hits {
            let Some(chunk_id) = self.owner.get(&rtxn, &item)? else {
                continue;
            };
            // Keep the best rank for each chunk and drop the rest.
            if !out.iter().any(|seen| seen.chunk_id == chunk_id) {
                out.push(SemanticHit {
                    chunk_id: chunk_id.to_string(),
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
            let Some(chunk_id) = self.owner.get(&rtxn, &id)? else {
                continue;
            };
            if !out.iter().any(|seen| seen.chunk_id == chunk_id) {
                out.push(SemanticHit {
                    chunk_id: chunk_id.to_string(),
                    score,
                });
                if out.len() == limit {
                    break;
                }
            }
        }
        Ok(out)
    }

    /// How many trees the build produced, which is what `search_k` is a
    /// multiple of.
    pub fn trees(&self) -> Result<usize> {
        let rtxn = self.env.read_txn()?;
        Ok(open_reader(&rtxn, self.vectors)?.map_or(0, |reader| reader.n_trees()))
    }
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
    use super::{read_ids, write_ids};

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
