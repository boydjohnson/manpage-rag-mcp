//! Score the labelled set, lexical-only against hybrid.
//!
//!     cargo run --release -p man-embed --example eval -- <index-dir> [--verbose]
//!     cargo run --release -p man-embed --example eval -- <index-dir> --sweep
//!
//! `--sweep` scores the fusion rules against each other instead. The pair
//! worth reading first is `ties->lexical` against `ties->semantic`: they
//! differ only in which list wins a collision neither retriever asked to
//! win, so the gap between them is how much of the ranking is decided by
//! nothing at all.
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
    if args.iter().any(|arg| arg == "--sweep") {
        return sweep(dir, false);
    }
    if args.iter().any(|arg| arg == "--weights") {
        return sweep(dir, true);
    }
    run(dir, verbose)
}

#[cfg(not(have_onnx_model))]
fn sweep(_dir: &str, _weights: bool) -> anyhow::Result<()> {
    eprintln!("no model: see crates/man-embed/models/README.md");
    Ok(())
}

/// A scan along the weight ratio, to tell a trend from a jitter.
///
/// One case is 1.4 points of recall and MRR differences here run to
/// hundredths, so a single winning row proves nothing; the question this
/// answers is whether the metric moves monotonically with the ratio or
/// hops about.
#[cfg(have_onnx_model)]
fn weight_scan() -> Vec<(String, man_index::rrf::Fusion)> {
    use man_index::rrf::Fusion;

    let base = Fusion::plain_rrf();
    let mut rows = Vec::new();
    for (lexical, semantic) in [
        (1.0, 0.5),
        (1.0, 0.7),
        (1.0, 0.9),
        (1.0, 0.95),
        (1.0, 1.0),
        (0.95, 1.0),
        (0.9, 1.0),
        (0.85, 1.0),
        (0.8, 1.0),
        (0.7, 1.0),
        (0.5, 1.0),
    ] {
        rows.push((
            format!("w {lexical:.2}/{semantic:.2}"),
            Fusion {
                lexical_weight: lexical,
                semantic_weight: semantic,
                ..base
            },
        ));
    }
    rows
}

/// The fusion rules worth scoring against each other, and why each is here.
#[cfg(have_onnx_model)]
fn candidates() -> Vec<(&'static str, man_index::rrf::Fusion)> {
    use man_index::rrf::{DEFAULT_K, Fusion, TieBreak};

    let base = Fusion::plain_rrf();
    vec![
        // Every number in DESIGN.md before §3.7.4 was measured here.
        ("baseline (tie->id)", base),
        // What the scan below chose, and now the default.
        ("default w 0.8/1.0", Fusion::default()),
        // Same arithmetic, same ties, a tie-break that uses what the
        // retrievers reported instead of the alphabet.
        (
            "tie->confidence",
            Fusion {
                tie_break: TieBreak::Confidence,
                ..base
            },
        ),
        // The two halves of the noise measurement. An epsilon of weight
        // reorders nothing on its own; all it does is decide collisions, so
        // the difference between these two rows is the cost of having had
        // the alphabet decide them.
        (
            "ties->lexical",
            Fusion {
                semantic_weight: 0.999,
                ..base
            },
        ),
        (
            "ties->semantic",
            Fusion {
                lexical_weight: 0.999,
                ..base
            },
        ),
        // And then the weights as a real knob rather than a tie-break.
        (
            "w 1.0/0.8",
            Fusion {
                semantic_weight: 0.8,
                tie_break: TieBreak::Confidence,
                ..base
            },
        ),
        (
            "w 1.0/0.6",
            Fusion {
                semantic_weight: 0.6,
                tie_break: TieBreak::Confidence,
                ..base
            },
        ),
        (
            "w 0.8/1.0",
            Fusion {
                lexical_weight: 0.8,
                tie_break: TieBreak::Confidence,
                ..base
            },
        ),
        // k decides how much the top of each list is damped; it cannot
        // break a cross-list collision, and this row is here to show that.
        (
            "k 10, tie->id",
            Fusion {
                k: 10.0,
                ..base
            },
        ),
        (
            "k 10, ties->lexical",
            Fusion {
                k: 10.0,
                semantic_weight: 0.999,
                ..base
            },
        ),
        (
            "k 240, ties->lexical",
            Fusion {
                k: 4.0 * DEFAULT_K,
                semantic_weight: 0.999,
                ..base
            },
        ),
    ]
}

#[cfg(have_onnx_model)]
fn sweep(dir: &str, weights: bool) -> anyhow::Result<()> {
    use man_embed::{BgeSmall, VectorStore};
    use man_index::ManIndex;
    use man_index::eval;
    use man_index::query::DEFAULT_SEARCH_LIMIT;

    let dir = std::path::Path::new(dir);
    let cases = eval::cases();
    let tokenizer = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("models/bge-small-en-v1.5/tokenizer.json");
    let store = VectorStore::open(&dir.join("vectors"), BgeSmall::new(&tokenizer)?)?;
    let mut index = ManIndex::open(dir.join("index"))?.with_semantic(Box::new(store));
    let stats = index.stats()?;
    println!(
        "{} cases at {DEFAULT_SEARCH_LIMIT}, {} pages, {} chunks\n",
        cases.len(),
        stats.pages,
        stats.chunks
    );

    println!(
        "{:<22} {:>6} {:>8} {:>8} {:>8} {:>9}",
        "fusion", "found", "recall", "MRR", "tied", "tied hits"
    );
    let listed: Vec<(String, man_index::rrf::Fusion)> = if weights {
        weight_scan()
    } else {
        candidates()
            .into_iter()
            .map(|(name, fusion)| (name.to_string(), fusion))
            .collect()
    };
    let mut rows = Vec::new();
    for (name, fusion) in listed {
        index.set_fusion(fusion);
        let report = eval::score(&index, &cases, DEFAULT_SEARCH_LIMIT)?;
        println!(
            "{name:<22} {:>6} {:>7.1}% {:>8.3} {:>8} {:>9}",
            report.found,
            report.recall() * 100.0,
            report.mrr,
            report.tied,
            report.tied_hits
        );
        rows.push((name.clone(), report));
    }

    // The headline, stated rather than left to be eyeballed off the table.
    let by_name = |wanted: &str| {
        rows.iter()
            .find(|(name, _)| name == wanted)
            .map(|(_, report)| report)
    };
    if let (Some(lexical), Some(semantic)) = (by_name("ties->lexical"), by_name("ties->semantic")) {
        let gap = (lexical.found as i64 - semantic.found as i64).abs();
        println!(
            "\nties->lexical and ties->semantic differ by {gap} case(s) of {} and \
             {:.1} points of recall, on no ranking signal whatever.",
            lexical.scored,
            (lexical.recall() - semantic.recall()).abs() * 100.0
        );
    }
    Ok(())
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
