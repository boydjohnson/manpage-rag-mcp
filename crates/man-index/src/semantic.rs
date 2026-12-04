//! The semantic retriever boundary.
//!
//! The vector store itself (`arroy` over LMDB) lands with `man-embed`, because
//! it cannot be built or benchmarked without an embedding model. What matters
//! now is the *shape* of the boundary, because it decides the index layout:
//!
//! **A semantic hit resolves to a chunk id.** tar(1)'s `OPTIONS` chunk is 25 KB
//! and names 127 flags, which is far too much text for one vector, so the
//! embedding granularity will be finer than a chunk: one vector per
//! [`man_parser::FlagEntry`], plus windowed slices of chunks that have no
//! entries. Those vectors map back to their parent chunk before they are
//! returned here, so fusion compares one id space and a caller never has to
//! know which granularity answered.

use man_parser::ManPage;

use crate::Result;

/// One semantic hit: a chunk, and how well it matched.
///
/// `score` is higher-is-better on whatever scale the retriever uses — a
/// negated vector distance is as good as a similarity — because fusion only
/// ever compares it with the other scores from the *same* retriever on the
/// *same* query, after rescaling. See [`crate::rrf::TieBreak::Confidence`].
#[derive(Clone, Debug, PartialEq)]
pub struct SemanticHit {
    pub chunk_id: String,
    pub score: f32,
}

/// How much of the true nearest-neighbour window the approximate search
/// actually returns.
///
/// An approximate index has a recall, and until this existed nothing but the
/// labelled set could see it. §3.7.12 measured 84.9% on one forest and
/// concluded the missing 15% cost nothing; §10.5 then grew the corpus by 4%,
/// the trees were rebuilt, and three labelled answers fell into that 15%.
/// The deficiency had not changed — only which chunks it happened to hold —
/// and a server with no labelled set of its own had no way to notice.
///
/// So this is a self-check, not an evaluation. It says how well the trees
/// index the vectors that are in them; it says nothing about whether those
/// vectors answer anyone's question.
#[derive(Clone, Copy, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct RecallCheck {
    /// How many probes were run.
    pub probes: usize,
    /// How many neighbours each probe asked for.
    pub window: usize,
    /// Mean fraction of the exact window the approximate search returned.
    pub mean: f32,
    /// The worst single probe. A healthy mean hides a forest that fails
    /// badly on one region of the space, and §3.7.12's worst query was
    /// 35.9% against a mean of 84.9%, so the two are reported together.
    pub worst: f32,
}

/// A ranked semantic retriever over chunks.
///
/// The write half is part of the trait rather than a separate interface
/// because [`crate::ManIndex::reindex`] already owns the hard parts —
/// deciding what changed, batching the writes, reporting progress — and
/// a second traversal of 24,000 pages to feed a vector store would be a
/// second place for the two indexes to disagree about what is in them.
///
/// Every write method defaults to doing nothing, so a lexical-only index
/// needs no vector store and pays nothing for the possibility of one.
pub trait SemanticIndex: Send + Sync {
    /// Hits for `query`, best first, at most `limit`.
    ///
    /// `environment` confines the search to the chunks that environment can
    /// reach, as last given to [`Self::set_environment`]. `None` searches
    /// everything, which is what the recall diagnostics want and what a
    /// retriever with no environments recorded does anyway.
    ///
    /// The confinement has to happen *here* rather than by filtering the
    /// result, and DESIGN.md §10.5 has the measurement that says so: an
    /// approximate retriever returns its own top-N, so a chunk the caller
    /// cannot see consumes a slot before anything downstream exists to
    /// remove it. Two copies of one page sit at nearly the same distance
    /// from a query and fill that top-N together.
    fn search(
        &self,
        query: &str,
        limit: usize,
        environment: Option<&str>,
    ) -> Result<Vec<SemanticHit>>;

    /// Record which chunks an environment can reach.
    ///
    /// Called once per environment at the end of a reindex, with the whole
    /// set rather than a delta: an environment's reach changes when any
    /// page's claims change, and recomputing it is a single query where
    /// tracking it incrementally would be a second place for the two halves
    /// of the index to disagree.
    fn set_environment(&mut self, name: &str, chunk_ids: &[String]) -> Result<()> {
        let _ = (name, chunk_ids);
        Ok(())
    }

    /// Forget an environment's candidate set.
    fn forget_environment(&mut self, name: &str) -> Result<()> {
        let _ = name;
        Ok(())
    }

    /// Measure the approximate search against an exact one.
    ///
    /// Called at the end of a reindex that changed something, so a forest
    /// that splits this corpus badly is reported rather than discovered
    /// later by a labelled set the server does not have. `None` from a
    /// retriever that cannot answer it, including one with nothing indexed.
    ///
    /// The cost is one pass over every vector, so it is priced for once per
    /// reindex and nowhere near a query path.
    fn recall_check(&self, probes: usize, window: usize) -> Result<Option<RecallCheck>> {
        let _ = (probes, window);
        Ok(None)
    }

    /// Embed and store the passages of `pages`.
    ///
    /// Called once per batch of a reindex, after that batch's metadata is
    /// committed, so a store that buffers can flush on its own schedule.
    fn index_pages(&mut self, pages: &[ManPage]) -> Result<()> {
        let _ = pages;
        Ok(())
    }

    /// Forget every vector belonging to these chunks.
    ///
    /// Called with the chunks of changed and deleted pages, the same list the
    /// lexical index deletes, so the two cannot drift.
    fn forget_chunks(&mut self, chunk_ids: &[String]) -> Result<()> {
        let _ = chunk_ids;
        Ok(())
    }

    /// Make writes searchable.
    ///
    /// Separate from [`Self::index_pages`] because for an approximate index
    /// this is where the real cost is: arroy builds its trees here, over
    /// every vector at once, and doing that per batch would rebuild them
    /// hundreds of times.
    fn commit(&mut self) -> Result<()> {
        Ok(())
    }

    /// How many vectors are stored, for `man://index/stats`.
    fn len(&self) -> u64 {
        0
    }

    fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Identifier of the embedding model, for `man://index/stats`.
    fn model_id(&self) -> Option<String> {
        None
    }

    /// Whether this retriever can answer. A built index with no embeddings yet
    /// is a normal state, not an error.
    fn is_ready(&self) -> bool {
        false
    }
}

/// The retriever used until `man-embed` exists: lexical search alone.
///
/// Fusing one list is the identity, so every query path is already exercised
/// and nothing has to change when the real retriever arrives.
#[derive(Clone, Copy, Debug, Default)]
pub struct NoSemantics;

impl SemanticIndex for NoSemantics {
    fn search(&self, _query: &str, _limit: usize, _env: Option<&str>) -> Result<Vec<SemanticHit>> {
        Ok(Vec::new())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_placeholder_retriever_returns_nothing_and_is_not_ready() {
        let semantic = NoSemantics;
        assert!(semantic.search("anything", 10, None).unwrap().is_empty());
        assert!(!semantic.is_ready());
        assert!(semantic.model_id().is_none());
    }
}
