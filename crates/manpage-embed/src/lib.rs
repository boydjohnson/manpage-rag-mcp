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
pub use store::{Audit, VectorStore};

/// Turns text into vectors.
///
/// Queries and passages go through *different* methods on purpose. bge asks
/// for an instruction prefix on queries only, and the asymmetry is real: a
/// query here is a statement of intent ("throttle bandwidth during transfer")
/// and a passage is documentation. Encoding them as the same kind of text
/// throws away the one hint the model is trained to use.
pub trait Embedder: Send + Sync {
    /// Embed documentation. Order of the output matches the input.
    ///
    /// `embedded` is called with two numbers: the texts finished since the
    /// last call, and how many of `texts` are still to go. The second is
    /// what lets a caller state a total instead of guessing one — this call
    /// knows exactly how much work it was given, and nothing outside it
    /// does. It is called as often as the implementation can honestly say
    /// it has finished some, which for a batching encoder is once a batch.
    /// This is the innermost point at which a reindex can be observed, and
    /// therefore the only one that helps: a pass embedding 300 passages
    /// does it in a single `flush`, so a reporter any further out has
    /// nothing to say until the whole thing is over. See
    /// `manpage_index::progress`.
    ///
    /// It is a required argument rather than a second method for the
    /// reason `Confinement` is one argument rather than three: an
    /// implementation that reports nothing should have to write that down.
    /// Passing `&mut |_| {}` is how it says so.
    fn embed_passages(
        &self,
        texts: &[String],
        embedded: &mut dyn FnMut(usize, usize),
    ) -> Result<Vec<Vec<f32>>>;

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

#[cfg(have_rerank_model)]
mod minilm;
#[cfg(have_rerank_model)]
pub use minilm::{DEFAULT_WINDOW, MiniLmCrossEncoder};

#[cfg(have_onnx_model)]
mod generated {
    //! bge-small-en-v1.5 as `burn-onnx` generated it: twelve transformer
    //! blocks of ordinary Burn code, one submodule each.
    #![allow(clippy::all, dead_code, unused_imports)]
    include!(concat!(env!("OUT_DIR"), "/model/model.rs"));
}

#[cfg(have_rerank_model)]
mod rerank_generated {
    //! ms-marco-MiniLM-L-6-v2 as `burn-onnx` generated it: six transformer
    //! blocks and a one-output classification head, in six submodules.
    //!
    //! A separate module from [`super::generated`] because both files define
    //! a `Model`, and separate `out_dir`s because `burn-onnx` writes one
    //! graph per directory. Nothing is shared between the two: they are
    //! different architectures that happen to agree on a hidden size.
    #![allow(clippy::all, dead_code, unused_imports)]
    include!(concat!(env!("OUT_DIR"), "/rerank_model/model.rs"));
}

/// Open the reranker for this build, if it has one.
///
/// `Ok(None)` on a build without the weights, which is the same bargain
/// [`open_semantic`] strikes: the fused order is then the final order, and
/// `man://index/stats` says so by reporting no `rerank_model`.
pub fn open_reranker() -> Result<Option<Box<dyn manpage_index::rerank::Reranker>>> {
    #[cfg(not(have_rerank_model))]
    {
        Ok(None)
    }
    #[cfg(have_rerank_model)]
    {
        // Carried in the binary, for the reason [`open_semantic`] gives.
        const TOKENIZER: &[u8] = include_bytes!("../models/ms-marco-MiniLM-L-6-v2/tokenizer.json");
        Ok(Some(Box::new(MiniLmCrossEncoder::from_bytes(TOKENIZER)?)))
    }
}

/// Open the semantic half for an index directory, if this build has a model.
///
/// `Ok(None)` is not a failure: a build made without the ONNX export has no
/// model compiled in (see `models/README.md`), and an index served by its
/// lexical half alone still answers — worse, measurably so, but it answers,
/// and the alternative is a server that refuses to start. §10.1's numbers
/// are the lexical column of the labelled set.
///
/// The tokenizer is compiled in, beside the weights, so the binary carries
/// everything it needs to encode. It used to be read at startup from a path
/// fixed at build time — `CARGO_MANIFEST_DIR` joined with the model
/// directory — on the reasoning that this project is run from its checkout.
/// `cargo install` makes that false the moment the checkout moves or the
/// build directory is cleaned up, and the failure is total and late: the
/// weights are already linked in, so the binary is whole and exits on its
/// first startup with `tokenizing failed: No such file or directory`, before
/// it can serve a frame. Nothing passes a path in because nothing needs to.
pub fn open_semantic(
    dir: &std::path::Path,
) -> Result<Option<Box<dyn manpage_index::semantic::SemanticIndex>>> {
    #[cfg(not(have_onnx_model))]
    {
        let _ = dir;
        Ok(None)
    }
    #[cfg(have_onnx_model)]
    {
        const TOKENIZER: &[u8] = include_bytes!("../models/bge-small-en-v1.5/tokenizer.json");
        let embedder = BgeSmall::from_bytes(TOKENIZER)?;
        let store = VectorStore::open(&dir.join("vectors"), embedder)?;
        Ok(Some(Box::new(store)))
    }
}
