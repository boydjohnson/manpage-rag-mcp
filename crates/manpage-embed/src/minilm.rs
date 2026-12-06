//! `ms-marco-MiniLM-L-6-v2`, driven through the generated Burn cross-encoder.
//!
//! A cross-encoder is not a second embedder. It takes the query and the
//! passage as **one** tokenized input, separated by `[SEP]` and distinguished
//! by segment ids, and returns a single number. That is why DESIGN.md §22
//! reached for it after the cheap calibration failed: the number is a
//! judgment about the pair, not a distance between two vectors that were
//! each computed without knowing the other existed.

use burn::prelude::*;
use burn::tensor::Bytes;
use tokenizers::{Tokenizer, TruncationParams, TruncationStrategy};

use crate::rerank_generated::Model;
use crate::{Error, Result};
use manpage_index::rerank::{Judgment, Passage, Reranker};

/// The model's position-embedding limit, and a hard one.
///
/// `max_position_embeddings` is 512 and the embeddings table has exactly that
/// many rows, so a longer input does not degrade — it indexes past the end.
/// The tokenizer is configured to truncate here rather than the caller being
/// trusted to clip, because [`manpage_index::rerank::PASSAGE_CHARS`] is a byte
/// budget and tokens are not bytes: technical prose full of flags and
/// punctuation tokenizes badly, and 2,000 characters of `OPTIONS` can exceed
/// 512 tokens where 2,000 characters of prose would not.
const MAX_TOKENS: usize = 512;

/// The reranker's weights, carried in the binary for the reason
/// [`crate::BgeSmall`]'s `WEIGHTS` gives.
const WEIGHTS: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/rerank_model/model.bpk"));

/// How many pairs go through one forward pass.
///
/// Smaller than the encoder's 32 because a pair is roughly twice the input
/// of a passage and the batch is padded to its longest member, so the same
/// token count arrives in half the rows.
const BATCH: usize = 16;

/// How many candidates this reranker asks for by default.
///
/// A starting point to measure from, not a tuned value. §18.4 bounds the
/// recoverable paraphrase misses at about 3 of 9 with a window of 192, and
/// says nothing about what a pair costs on this machine; the two have to be
/// traded off against each other with numbers rather than guessed.
pub const DEFAULT_WINDOW: usize = 32;

pub struct MiniLmCrossEncoder {
    model: Model,
    tokenizer: Tokenizer,
    device: Device,
    window: usize,
}

impl MiniLmCrossEncoder {
    /// Load the reranker, reading the tokenizer from `tokenizer.json` beside
    /// the ONNX file the build generated from.
    ///
    /// For a caller that has the file at hand when it runs; an installed
    /// binary wants [`Self::from_bytes`], as [`crate::BgeSmall::new`] says.
    pub fn new(tokenizer_json: &std::path::Path) -> Result<Self> {
        let tokenizer = Tokenizer::from_file(tokenizer_json)
            .map_err(|error| Error::Tokenize(error.to_string()))?;
        Self::with_tokenizer(tokenizer)
    }

    /// Load the reranker from a `tokenizer.json` already in memory, as
    /// [`crate::open_reranker`] does with `include_bytes!`.
    pub fn from_bytes(tokenizer_json: &[u8]) -> Result<Self> {
        let tokenizer = Tokenizer::from_bytes(tokenizer_json)
            .map_err(|error| Error::Tokenize(error.to_string()))?;
        Self::with_tokenizer(tokenizer)
    }

    fn with_tokenizer(mut tokenizer: Tokenizer) -> Result<Self> {
        // `LongestFirst` truncates whichever of the two is longer, which on
        // this corpus is always the passage. Truncating the query instead
        // would change the question being asked, and a reranker that
        // silently answers a shorter question is worse than one that reads
        // less of the page.
        tokenizer
            .with_truncation(Some(TruncationParams {
                max_length: MAX_TOKENS,
                strategy: TruncationStrategy::LongestFirst,
                ..Default::default()
            }))
            .map_err(|error| Error::Tokenize(error.to_string()))?;
        let device = Device::default();
        Ok(Self {
            model: Model::from_bytes(Bytes::from_bytes_vec(WEIGHTS.to_vec()), &device),
            tokenizer,
            device,
            window: DEFAULT_WINDOW,
        })
    }

    /// Ask for a different window — for a sweep, which is the only caller
    /// that should be choosing this by hand.
    pub fn with_window(mut self, window: usize) -> Self {
        self.window = window;
        self
    }

    /// The raw logits for `(query, passage)` pairs, in order — before the
    /// squash, for the diagnostics that need to see the model's own scale.
    pub fn logits(&self, query: &str, passages: &[Passage]) -> Result<Vec<f32>> {
        self.score(query, passages)
    }

    /// Score one batch of `(query, passage)` pairs, in order.
    fn score(&self, query: &str, passages: &[Passage]) -> Result<Vec<f32>> {
        let mut out = Vec::with_capacity(passages.len());
        for group in passages.chunks(BATCH) {
            out.extend(self.score_one_batch(query, group)?);
        }
        Ok(out)
    }

    fn score_one_batch(&self, query: &str, passages: &[Passage]) -> Result<Vec<f32>> {
        let pairs: Vec<(String, String)> = passages
            .iter()
            .map(|passage| (query.to_string(), passage.text.clone()))
            .collect();
        // A pair, not two sequences concatenated by hand: the tokenizer
        // inserts `[SEP]` and fills the segment ids, and the segment ids are
        // the whole mechanism — they are how the model knows which half is
        // the question.
        let encodings = self
            .tokenizer
            .encode_batch(pairs, true)
            .map_err(|error| Error::Tokenize(error.to_string()))?;

        let width = encodings
            .iter()
            .map(|e| e.get_ids().len().min(MAX_TOKENS))
            .max()
            .unwrap_or(1)
            .max(1);
        let rows = encodings.len();

        let mut ids = Vec::with_capacity(rows * width);
        let mut mask = Vec::with_capacity(rows * width);
        let mut types = Vec::with_capacity(rows * width);
        for encoding in &encodings {
            let taken = encoding.get_ids().len().min(width);
            ids.extend(encoding.get_ids()[..taken].iter().map(|id| *id as i32));
            mask.extend(
                encoding.get_attention_mask()[..taken]
                    .iter()
                    .map(|m| *m as i32),
            );
            types.extend(encoding.get_type_ids()[..taken].iter().map(|t| *t as i32));
            ids.extend(std::iter::repeat_n(0i32, width - taken));
            mask.extend(std::iter::repeat_n(0i32, width - taken));
            types.extend(std::iter::repeat_n(0i32, width - taken));
        }

        let shape = [rows, width];
        let input_ids = Tensor::<2, Int>::from_data(TensorData::new(ids, shape), &self.device);
        let attention_mask =
            Tensor::<2, Int>::from_data(TensorData::new(mask, shape), &self.device);
        let token_type_ids =
            Tensor::<2, Int>::from_data(TensorData::new(types, shape), &self.device);

        let logits = self
            .model
            .forward(input_ids, attention_mask, token_type_ids);
        Ok(logits
            .into_data()
            .convert::<f32>()
            .try_into_vec::<f32>()
            .expect("the classifier head is f32"))
    }
}

/// Squash a raw logit into the `0.0..=1.0` the boundary promises.
///
/// The model's own config says `sbert_ce_default_activation_function` is
/// `Identity`: it emits a raw logit, roughly -11 to +11 on this kind of text,
/// and nothing downstream of it applies an activation. So the squashing
/// happens here, and it is not cosmetic — [`manpage_index::rerank::Judgment`]
/// promises a bounded value because the page prior multiplies it, and a
/// negative relevance would make a preferred page rank below a disliked one
/// on the same evidence.
///
/// Monotonic, so it reorders nothing. What it changes is whether the number
/// can be compared across queries and read against a threshold, which is the
/// entire reason §22 wanted a cross-encoder.
fn sigmoid(logit: f32) -> f32 {
    1.0 / (1.0 + (-logit).exp())
}

impl Reranker for MiniLmCrossEncoder {
    fn judge(&self, query: &str, passages: &[Passage]) -> manpage_index::Result<Vec<Judgment>> {
        // The boundary's error type is the index's and this crate's is its
        // own, so it is boxed across — the same arrangement the semantic
        // half has, and for the same reason: `manpage-index` deliberately knows
        // nothing about models.
        let scores = self
            .score(query, passages)
            .map_err(|error| manpage_index::Error::Rerank(Box::new(error)))?;
        Ok(passages
            .iter()
            .zip(scores)
            .map(|(passage, logit)| Judgment {
                chunk_id: passage.chunk_id.clone(),
                relevance: sigmoid(logit),
            })
            .collect())
    }

    fn window(&self) -> usize {
        self.window
    }

    fn is_ready(&self) -> bool {
        true
    }

    fn model_id(&self) -> Option<String> {
        Some("ms-marco-MiniLM-L-6-v2".to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_squash_is_bounded_monotonic_and_centred() {
        assert!((sigmoid(0.0) - 0.5).abs() < 1e-6);
        assert!(sigmoid(-40.0) >= 0.0 && sigmoid(-40.0) < 1e-6);
        assert!(sigmoid(40.0) <= 1.0 && sigmoid(40.0) > 1.0 - 1e-6);
        // Monotonic, which is why it cannot change an ordering — only what
        // the numbers mean.
        let mut last = f32::NEG_INFINITY;
        for step in -200..=200 {
            let value = sigmoid(step as f32 / 10.0);
            assert!(value >= last, "not monotonic at {step}");
            assert!((0.0..=1.0).contains(&value), "out of bounds at {step}");
            last = value;
        }
    }
}
