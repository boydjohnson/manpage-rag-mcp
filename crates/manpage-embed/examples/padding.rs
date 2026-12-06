//! How much of the encoder's work is padding.
//!
//! `BgeSmall::encode` forms batches with `texts.chunks(BATCH)` over the
//! passage stream in corpus order, and `encode_one_batch` pads each batch to
//! its own longest member rather than to `MAX_TOKENS` — the right choice
//! against padding everything to 512, and still not free. A batch holding one
//! long passage pads the other 31 up to it, and every padded position is a
//! full forward pass through twelve layers that produces nothing.
//!
//! A GPU running those wasted positions reports the same utilisation as one
//! running useful ones, which is why this is measured here rather than
//! inferred from a utilisation meter: DESIGN.md records ten samples at
//! 99–100% device utilisation during a cold index, and that reading is
//! consistent with any amount of padding at all.
//!
//! Two numbers, over the same corpus the indexer walks:
//!
//! * **as shipped** — batches in corpus order, which is what runs today;
//! * **length-sorted** — the same passages sorted by token length before
//!   batching, which is the cheapest counterfactual and an upper bound on
//!   what bucketing could buy. It changes no vector: the model sees the same
//!   token ids, so the embeddings are identical and only the padding moves.
//!
//! ```text
//! cargo run --release -p manpage-embed --example padding
//! ```
//!
//! Tokenizing the corpus is CPU work and the figure is a property of the
//! corpus, not of a device, so this runs without the GPU and without
//! embedding anything.

/// Mirrors `bge::BATCH`, which is private.
#[cfg(have_onnx_model)]
const BATCH: usize = 32;

/// Mirrors `bge::MAX_TOKENS`, which is private. `encode_one_batch` clamps
/// each member's length to this before taking the batch maximum.
#[cfg(have_onnx_model)]
const MAX_TOKENS: usize = 512;

/// Mirrors `store::FLUSH_EVERY`, which is private: how many passages are
/// buffered before `encode` is called, and therefore the largest window a
/// sort could reorder without buffering more than the pipeline already does.
#[cfg(have_onnx_model)]
const FLUSH_EVERY: usize = 2_048;

#[cfg(not(have_onnx_model))]
fn main() {
    eprintln!("no model: see crates/manpage-embed/models/README.md");
}

#[cfg(have_onnx_model)]
fn main() -> anyhow::Result<()> {
    use std::time::Instant;
    use tokenizers::Tokenizer;

    let tokenizer_json = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("models/bge-small-en-v1.5/tokenizer.json");
    let tokenizer = Tokenizer::from_file(&tokenizer_json)
        .map_err(|error| anyhow::anyhow!("tokenizer: {error}"))?;

    let roots = manpage_parser::man_roots(&[]);
    let groups = manpage_parser::resolve(manpage_parser::discover(&roots)).groups;
    let parser = manpage_parser::ManParser::new().with_include_roots(roots);

    // Corpus order, exactly as the indexer buffers it: `store.rs` fills
    // `pending` to FLUSH_EVERY = 2_048 and hands it to `encode`, which cuts
    // it into batches of 32. 2_048 is 64 whole batches, so a flush boundary
    // never splits one and `chunks(32)` over the whole stream is the same
    // partition the encoder sees.
    let started = Instant::now();
    let mut lengths: Vec<usize> = Vec::new();
    // Byte length beside token length, because `store.rs` has no tokenizer:
    // the key it can actually sort on is `text.len()`, and whether that
    // proxy recovers the same padding is a measurement, not an assumption.
    let mut bytes: Vec<usize> = Vec::new();
    let mut pages = 0usize;
    for group in &groups {
        let Ok(page) = parser.parse_group(group) else {
            continue;
        };
        pages += 1;
        let texts: Vec<String> = manpage_embed::passages(&page)
            .into_iter()
            .map(|passage| passage.text)
            .collect();
        if texts.is_empty() {
            continue;
        }
        bytes.extend(texts.iter().map(String::len));
        let encodings = tokenizer
            .encode_batch(texts, true)
            .map_err(|error| anyhow::anyhow!("tokenize: {error}"))?;
        lengths.extend(
            encodings
                .iter()
                .map(|encoding| encoding.get_ids().len().min(MAX_TOKENS)),
        );
    }
    println!(
        "{pages} pages, {} passages tokenized in {:?}",
        lengths.len(),
        started.elapsed()
    );

    let useful: usize = lengths.iter().sum();
    let shipped = padded_positions(&lengths);

    let mut sorted = lengths.clone();
    sorted.sort_unstable();
    let bucketed = padded_positions(&sorted);

    // The implementable version. A global sort needs every passage in memory
    // before any is embedded; sorting inside the flush window does not, and
    // is a change to `store.rs` rather than to the shape of the pipeline.
    let mut windowed_lengths = lengths.clone();
    for window in windowed_lengths.chunks_mut(FLUSH_EVERY) {
        window.sort_unstable();
    }
    let windowed = padded_positions(&windowed_lengths);

    // The same window sort, keyed on bytes instead of tokens: each window is
    // permuted by byte length and the token lengths follow that permutation,
    // which is what the pipeline would actually do.
    let mut by_bytes: Vec<usize> = Vec::with_capacity(lengths.len());
    for window in 0..lengths.len().div_ceil(FLUSH_EVERY) {
        let lo = window * FLUSH_EVERY;
        let hi = (lo + FLUSH_EVERY).min(lengths.len());
        let mut order: Vec<usize> = (lo..hi).collect();
        order.sort_unstable_by_key(|&i| bytes[i]);
        by_bytes.extend(order.into_iter().map(|i| lengths[i]));
    }
    let windowed_bytes = padded_positions(&by_bytes);

    println!();
    println!("token positions the model is asked to compute");
    println!("  useful (no padding at all)   {useful:>12}");
    println!(
        "  as shipped, corpus order     {shipped:>12}   efficiency {:>5.1}%",
        100.0 * useful as f64 / shipped as f64
    );
    println!(
        "  window-sorted on bytes       {windowed_bytes:>12}   efficiency {:>5.1}%",
        100.0 * useful as f64 / windowed_bytes as f64
    );
    println!(
        "  window-sorted on tokens      {windowed:>12}   efficiency {:>5.1}%",
        100.0 * useful as f64 / windowed as f64
    );
    println!(
        "  globally length-sorted       {bucketed:>12}   efficiency {:>5.1}%",
        100.0 * useful as f64 / bucketed as f64
    );
    println!();
    println!(
        "the byte-keyed window sort cuts positions by {:.1}% ({:.2}x fewer)",
        100.0 * (shipped - windowed_bytes) as f64 / shipped as f64,
        shipped as f64 / windowed_bytes as f64
    );
    println!(
        "a global sort, which needs the whole corpus buffered, cuts {:.1}% ({:.2}x)",
        100.0 * (shipped - bucketed) as f64 / shipped as f64,
        shipped as f64 / bucketed as f64
    );

    // The distribution, because a mean hides whether the waste is a few
    // outliers or the whole corpus. A batch's cost is its longest member, so
    // the tail is what matters and the mean is the wrong summary.
    let mut tail = lengths.clone();
    tail.sort_unstable();
    let at = |q: f64| tail[((tail.len() - 1) as f64 * q) as usize];
    println!();
    println!(
        "passage tokens: min {} p50 {} p90 {} p99 {} max {}",
        tail[0],
        at(0.50),
        at(0.90),
        at(0.99),
        tail[tail.len() - 1]
    );
    let widths: Vec<usize> = lengths
        .chunks(BATCH)
        .map(|batch| batch.iter().copied().max().unwrap_or(1).max(1))
        .collect();
    let mut sorted_widths = widths.clone();
    sorted_widths.sort_unstable();
    println!(
        "batch widths  : min {} p50 {} p90 {} p99 {} max {}   ({} batches)",
        sorted_widths[0],
        sorted_widths[(sorted_widths.len() - 1) / 2],
        sorted_widths[(sorted_widths.len() - 1) * 9 / 10],
        sorted_widths[(sorted_widths.len() - 1) * 99 / 100],
        sorted_widths[sorted_widths.len() - 1],
        widths.len()
    );
    Ok(())
}

/// Positions a run of batches actually computes: each batch costs its width
/// times its member count, padding included.
#[cfg(have_onnx_model)]
fn padded_positions(lengths: &[usize]) -> usize {
    lengths
        .chunks(BATCH)
        .map(|batch| batch.iter().copied().max().unwrap_or(1).max(1) * batch.len())
        .sum()
}
