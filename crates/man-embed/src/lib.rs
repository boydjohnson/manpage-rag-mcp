//! Sentence embeddings for manual-page passages.
//!
//! See DESIGN.md §9. The encoder is bge-small-en-v1.5, generated from its ONNX
//! export at build time by [`build.rs`]. Without the model file on disk the
//! crate still compiles and [`BgeSmall`] is absent, so a checkout that has
//! never downloaded weights still builds and tests the rest of the workspace.

mod passage;
mod pool;
mod store;

pub use passage::{Passage, passages};
pub use pool::{cls_pool, mean_pool, normalize};
pub use store::VectorStore;

/// Turns text into vectors.
///
/// Queries and passages go through *different* methods on purpose. bge asks
/// for an instruction prefix on queries only, and the asymmetry is real: a
/// query here is a statement of intent ("throttle bandwidth during transfer")
/// and a passage is documentation. Encoding them as the same kind of text
/// throws away the one hint the model is trained to use.
pub trait Embedder: Send + Sync {
    /// Embed documentation. Order of the output matches the input.
    fn embed_passages(&self, texts: &[String]) -> Result<Vec<Vec<f32>>>;

    /// Embed one question.
    fn embed_query(&self, text: &str) -> Result<Vec<f32>>;

    /// Identifies the vectors this embedder produces, so an index built with
    /// one model is never searched with another.
    fn model_id(&self) -> &str;

    fn dimensions(&self) -> usize;
}

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("tokenizing failed: {0}")]
    Tokenize(String),
    #[error("loading {path}: {source}")]
    Io {
        path: std::path::PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("vector store: {0}")]
    Arroy(#[from] arroy::Error),
    #[error("vector database: {0}")]
    Lmdb(#[from] heed::Error),
    /// Vectors from two models share a coordinate space only by coincidence.
    /// Searching one model's index with another's query vector returns
    /// plausible nonsense, so it is refused rather than reported as empty.
    #[error(
        "this index was built with {stored}, but was opened with {opened_with}; delete it to rebuild"
    )]
    ModelMismatch { stored: String, opened_with: String },
    #[error("the vector store is full: more than u32::MAX passages")]
    Full,
}

pub type Result<T> = std::result::Result<T, Error>;

#[cfg(have_onnx_model)]
mod bge;
#[cfg(have_onnx_model)]
pub use bge::BgeSmall;

#[cfg(have_onnx_model)]
mod generated {
    //! bge-small-en-v1.5 as `burn-onnx` generated it: twelve transformer
    //! blocks of ordinary Burn code, one submodule each.
    #![allow(clippy::all, dead_code, unused_imports)]
    include!(concat!(env!("OUT_DIR"), "/model/model.rs"));
}
