//! Score the labelled set, lexical-only against hybrid.
//!
//!     cargo run --release -p man-embed --example eval -- <index-dir> [--verbose]
//!
//! Lives here rather than in `man-index` because only this crate can build
//! the semantic half, and the comparison between the two halves is the whole
//! reason the set exists.

use std::time::Instant;

fn main() -> anyhow::Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let dir = args
        .iter()
        .find(|arg| !arg.starts_with("--"))
        .map_or("target/man-rag", String::as_str);
    let verbose = args.iter().any(|arg| arg == "--verbose");
    run(dir, verbose)
}

#[cfg(not(have_onnx_model))]
fn run(_dir: &str, _verbose: bool) -> anyhow::Result<()> {
    eprintln!("no model: see crates/man-embed/models/README.md");
    Ok(())
}

#[cfg(have_onnx_model)]
fn run(dir: &str, verbose: bool) -> anyhow::Result<()> {
    use man_embed::{BgeSmall, VectorStore};
    use man_index::ManIndex;
    use man_index::eval;
    use man_index::query::DEFAULT_SEARCH_LIMIT;

    let dir = std::path::Path::new(dir);
    let cases = eval::cases();
    println!("{} cases, recall and MRR at {DEFAULT_SEARCH_LIMIT}", cases.len());

    // Lexical first, so a host with no weights still gets half the answer.
    let lexical = ManIndex::open(dir.join("index"))?;
    let stats = lexical.stats()?;
    println!(
        "{} pages, {} chunks, model {:?}\n",
        stats.pages, stats.chunks, stats.embedding_model
    );
    let started = Instant::now();
    let lex = eval::score(&lexical, &cases, DEFAULT_SEARCH_LIMIT)?;
    let lex_time = started.elapsed();
    drop(lexical);

    let tokenizer = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("models/bge-small-en-v1.5/tokenizer.json");
    let embedder = BgeSmall::new(&tokenizer)?;
    let store = VectorStore::open(&dir.join("vectors"), embedder)?;
    let hybrid_index = ManIndex::open(dir.join("index"))?.with_semantic(Box::new(store));
    let started = Instant::now();
    let hyb = eval::score(&hybrid_index, &cases, DEFAULT_SEARCH_LIMIT)?;
    let hyb_time = started.elapsed();

    println!(
        "{:<10} {:>8} {:>8} {:>8} {:>10}",
        "", "scored", "found", "recall", "MRR"
    );
    for (label, report) in [("lexical", &lex), ("hybrid", &hyb)] {
        println!(
            "{label:<10} {:>8} {:>8} {:>7.1}% {:>10.3}",
            report.scored,
            report.found,
            report.recall() * 100.0,
            report.mrr
        );
    }
    println!(
        "{:<10} {:>8} {:>+8} {:>+7.1}% {:>+10.3}",
        "delta",
        "",
        hyb.found as i64 - lex.found as i64,
        (hyb.recall() - lex.recall()) * 100.0,
        hyb.mrr - lex.mrr
    );
    println!(
        "\n{} skipped (no such page on this host), {:?} lexical, {:?} hybrid",
        lex.skipped, lex_time, hyb_time
    );

    // Per-case movement is the actionable part: a net recall gain that is
    // really six wins and five losses is not the same result as eleven wins.
    let mut gained = Vec::new();
    let mut lost = Vec::new();
    let mut moved = Vec::new();
    for (before, after) in lex.outcomes.iter().zip(&hyb.outcomes) {
        debug_assert_eq!(before.intent, after.intent);
        if before.skipped {
            continue;
        }
        match (before.rank, after.rank) {
            (None, Some(rank)) => gained.push((after.intent.as_str(), rank)),
            (Some(rank), None) => lost.push((after.intent.as_str(), rank)),
            (Some(was), Some(now)) if was != now => {
                moved.push((after.intent.as_str(), was, now))
            }
            _ => {}
        }
    }

    println!("\n=== {} found only by hybrid", gained.len());
    for (intent, rank) in &gained {
        println!("  +  rank {rank}  {intent}");
    }
    println!("\n=== {} lost by adding the semantic half", lost.len());
    for (intent, rank) in &lost {
        println!("  -  was rank {rank}  {intent}");
    }
    if verbose {
        println!("\n=== {} re-ranked", moved.len());
        for (intent, was, now) in &moved {
            let arrow = if now < was { "up" } else { "down" };
            println!("  {arrow:>4}  {was} -> {now}  {intent}");
        }
        println!("\n=== missed by both");
        for miss in hyb.misses() {
            if lex.outcomes.iter().any(|outcome| {
                outcome.intent == miss.intent && outcome.rank.is_none() && !outcome.skipped
            }) {
                println!(
                    "  x  {}   (top was {})",
                    miss.intent,
                    miss.top.as_deref().unwrap_or("nothing")
                );
            }
        }
        println!("\n=== skipped");
        for outcome in hyb.outcomes.iter().filter(|outcome| outcome.skipped) {
            println!("  ~  {}", outcome.intent);
        }
    }
    Ok(())
}
