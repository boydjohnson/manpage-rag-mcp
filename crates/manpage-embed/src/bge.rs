//! bge-small-en-v1.5, driven through the generated Burn encoder.

use burn::prelude::*;
use burn::tensor::Bytes;
use tokenizers::{Encoding, Tokenizer};

use crate::generated::Model;
use crate::{Embedder, Error, Result, pool};

/// How many tokens of a passage the encoder sees.
///
/// The model's own limit, and sized against it deliberately rather than
/// trimmed for speed. [`crate::passage::MAX_PASSAGE`] caps a passage at 1,400
/// bytes, which is under 512 tokens even for text that tokenizes badly — and
/// technical prose full of flags and punctuation does tokenize badly. The
/// alternative is truncation, which throws away the end of an answer and
/// reports nothing. It costs almost nothing in practice: batches are padded
/// to their own longest member, not to this, and the mean passage on this
/// host is 473 bytes.
const MAX_TOKENS: usize = 512;

/// What bge asks to be prepended to a query, and only to a query.
const QUERY_PREFIX: &str = "Represent this sentence for searching relevant passages: ";

/// How many passages are encoded in one forward pass.
const BATCH: usize = 32;

/// The encoder's weights, as `burn-onnx` wrote them beside the generated code.
///
/// Compiled in rather than read at startup. The generated `Model::default`
/// calls `Model::from_file` with the absolute `OUT_DIR` path baked in as a
/// string literal, so a binary built that way reads 126.7 MiB out of its
/// build directory every time it starts and panics if that directory has
/// moved. `include_bytes!` is the remedy §44 applied to the tokenizer;
/// DESIGN.md §47 is about why it stopped there.
const WEIGHTS: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/model/model.bpk"));

pub struct BgeSmall {
    model: Model,
    tokenizer: Tokenizer,
    device: Device,
}

impl BgeSmall {
    /// Load the encoder, reading the tokenizer from `tokenizer.json` beside
    /// the ONNX file the build generated from.
    ///
    /// For a caller that has the file at hand when it runs: a test, an
    /// example, or a sweep pointed at a checkout. An installed binary has no
    /// checkout to point at, and wants [`Self::from_bytes`].
    pub fn new(tokenizer_json: &std::path::Path) -> Result<Self> {
        let tokenizer = Tokenizer::from_file(tokenizer_json)
            .map_err(|error| Error::Tokenize(error.to_string()))?;
        Ok(Self::with_tokenizer(tokenizer))
    }

    /// Load the encoder from a `tokenizer.json` already in memory.
    ///
    /// For the same file compiled in with `include_bytes!`, which is how
    /// [`crate::open_semantic`] loads it: the weights are already in the
    /// binary, and a tokenizer read from a build-time path at startup is the
    /// one piece that could go missing after the build.
    pub fn from_bytes(tokenizer_json: &[u8]) -> Result<Self> {
        let tokenizer = Tokenizer::from_bytes(tokenizer_json)
            .map_err(|error| Error::Tokenize(error.to_string()))?;
        Ok(Self::with_tokenizer(tokenizer))
    }

    fn with_tokenizer(tokenizer: Tokenizer) -> Self {
        let device = Device::default();
        Self {
            model: Model::from_bytes(Bytes::from_bytes_vec(WEIGHTS.to_vec()), &device),
            tokenizer,
            device,
        }
    }

    /// Encode a buffer, returning one unit-length vector per input, in the
    /// order the inputs were given.
    ///
    /// A batch costs its width times its member count, and the width is its
    /// longest member, so which passages share a batch decides how much of
    /// the work is padding. In corpus order it was mostly padding: DESIGN.md
    /// §31.3 measured 43.4% of computed token positions useful, because the
    /// median passage is 77 tokens and the median batch was padded to 288 —
    /// a batch of 32 taken in corpus order nearly always catches one long
    /// passage and the other 31 ride up to it.
    ///
    /// So the buffer is tokenized once and grouped by token length. §32
    /// measures the result at 97.1%, against 100% for sorting the whole
    /// corpus, which would mean buffering all of it.
    ///
    /// The key has to be the token length. Byte length is the key that needs
    /// no tokenizer and it does not work: §32 measures it at 67.7%, because
    /// flag-dense prose tokenizes far denser than text, so the byte order is
    /// not the token order. Tokenizing the whole buffer here is the same work
    /// the per-batch calls did, and it is what makes the exact key free.
    fn encode(
        &self,
        texts: &[String],
        embedded: &mut dyn FnMut(usize, usize),
    ) -> Result<Vec<Vec<f32>>> {
        if texts.is_empty() {
            return Ok(Vec::new());
        }
        let encodings = self
            .tokenizer
            .encode_batch(texts.to_vec(), true)
            .map_err(|error| Error::Tokenize(error.to_string()))?;

        let mut order: Vec<usize> = (0..texts.len()).collect();
        order.sort_unstable_by_key(|&i| encodings[i].get_ids().len().min(MAX_TOKENS));

        let mut out: Vec<Vec<f32>> = vec![Vec::new(); texts.len()];
        let mut finished = 0usize;
        for group in order.chunks(BATCH) {
            let batch: Vec<&Encoding> = group.iter().map(|&i| &encodings[i]).collect();
            for (&index, vector) in group.iter().zip(self.encode_one_batch(&batch)?) {
                out[index] = vector;
            }
            // After the batch rather than before: what is being reported is
            // work finished. The group is the finest honest granularity —
            // inside `encode_one_batch` the whole batch is one forward pass
            // through the model, with nothing to subdivide.
            finished += group.len();
            embedded(group.len(), texts.len() - finished);
        }
        // The permutation is undone here rather than pushed onto the caller,
        // so `store.rs` still zips vectors against its own buffer and still
        // assigns arroy ids in its own order. The index this builds is the
        // one the unsorted pipeline built, ids included; only the GPU's work
        // changes.
        Ok(out)
    }

    fn encode_one_batch(&self, encodings: &[&Encoding]) -> Result<Vec<Vec<f32>>> {
        // Pad to the longest member of *this* batch rather than to MAX_TOKENS:
        // a batch of one-line NAME summaries should not pay for 256 positions.
        let width = encodings
            .iter()
            .map(|e| e.get_ids().len().min(MAX_TOKENS))
            .max()
            .unwrap_or(1)
            .max(1);

        let rows = encodings.len();
        let mut ids = Vec::with_capacity(rows * width);
        let mut mask = Vec::with_capacity(rows * width);

        for encoding in encodings {
            let taken = encoding.get_ids().len().min(width);
            ids.extend(encoding.get_ids()[..taken].iter().map(|id| *id as i32));
            mask.extend(encoding.get_attention_mask()[..taken].iter().copied());
            ids.extend(std::iter::repeat_n(0i32, width - taken));
            mask.extend(std::iter::repeat_n(0u32, width - taken));
        }

        let shape = [rows, width];
        let input_ids = Tensor::<2, Int>::from_data(TensorData::new(ids, shape), &self.device);
        let attention_mask = Tensor::<2, Int>::from_data(
            TensorData::new(mask.iter().map(|m| *m as i32).collect::<Vec<_>>(), shape),
            &self.device,
        );
        // Every passage is a single segment, so the type ids are all zero.
        let token_type_ids = Tensor::<2, Int>::from_data(
            TensorData::new(vec![0i32; rows * width], shape),
            &self.device,
        );

        let hidden = self
            .model
            .forward(input_ids, attention_mask, token_type_ids);
        let [_, _, dims] = hidden.dims();
        let flat: Vec<f32> = hidden
            .into_data()
            .convert::<f32>()
            .try_into_vec::<f32>()
            .expect("hidden state is f32");

        let mut vectors = Vec::with_capacity(rows);
        for row in 0..rows {
            let start = row * width * dims;
            let tokens: Vec<Vec<f32>> = (0..width)
                .map(|t| flat[start + t * dims..start + (t + 1) * dims].to_vec())
                .collect();
            // CLS, not mean: see pool.rs.
            let mut vector = pool::cls_pool(&tokens);
            pool::normalize(&mut vector);
            vectors.push(vector);
        }
        Ok(vectors)
    }
}

impl Embedder for BgeSmall {
    fn embed_passages(
        &self,
        texts: &[String],
        embedded: &mut dyn FnMut(usize, usize),
    ) -> Result<Vec<Vec<f32>>> {
        self.encode(texts, embedded)
    }

    fn embed_query(&self, text: &str) -> Result<Vec<f32>> {
        let prefixed = format!("{QUERY_PREFIX}{text}");
        // One text, on a query path nobody is watching the progress of.
        Ok(self
            .encode(std::slice::from_ref(&prefixed), &mut |_, _| {})?
            .pop()
            .unwrap_or_default())
    }

    fn model_id(&self) -> &str {
        "bge-small-en-v1.5"
    }

    fn dimensions(&self) -> usize {
        384
    }
}
