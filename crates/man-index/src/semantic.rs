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

use crate::Result;

/// A ranked semantic retriever over chunks.
pub trait SemanticIndex: Send + Sync {
    /// Chunk ids for `query`, best first, at most `limit`.
    fn search(&self, query: &str, limit: usize) -> Result<Vec<String>>;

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
    fn search(&self, _query: &str, _limit: usize) -> Result<Vec<String>> {
        Ok(Vec::new())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_placeholder_retriever_returns_nothing_and_is_not_ready() {
        let semantic = NoSemantics;
        assert!(semantic.search("anything", 10).unwrap().is_empty());
        assert!(!semantic.is_ready());
        assert!(semantic.model_id().is_none());
    }
}
