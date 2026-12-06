//! Score the labelled set, lexical-only against hybrid.
//!
//!     cargo run --release -p manpage-embed --example eval -- <index-dir> [--verbose]
//!     cargo run --release -p manpage-embed --example eval -- <index-dir> --sweep
//!     cargo run --release -p manpage-embed --example eval -- <index-dir> --filters
//!     cargo run --release -p manpage-embed --example eval -- <index-dir> --misdirect
//!
//! `--misdirect` is the other half of `--filters`: it derives a too-narrow
//! filter and a plainly wrong one from each case and scores those, because
//! §16's filters all come from the answer key and are therefore always
//! right. §17.
//!
//! `--filters` scores the chosen set twice, once as written and once with
//! its section filters stripped, which is the only way to say what §13's
//! confinement is worth; it also reports whether any hit came back outside
//! the filter it was asked under.
//!
//! `--sweep` scores the fusion rules against each other instead. The pair
//! worth reading first is `ties->lexical` against `ties->semantic`: they
//! differ only in which list wins a collision neither retriever asked to
//! win, so the gap between them is how much of the ranking is decided by
//! nothing at all.
//!
//! Lives here rather than in `manpage-index` because only this crate can build
//! the semantic half, and the comparison between the two halves is the whole
//! reason the set exists.

// Only the measuring half times anything.
#[cfg(have_onnx_model)]
use std::time::Instant;

/// Which labelled set to score against, and whether to ask it as written.
///
/// A flag rather than two binaries because the point of §15 is that these
/// are the same measurement over different vocabulary, and a change has to
/// be shown against both. `--paraphrases` applies to the scoring run and to
/// every sweep.
///
/// A set is asked **as written**, filters included, because a case's filters
/// are part of its question (DESIGN.md §16). That means the paraphrase set's
/// headline numbers moved when it gained filters, which is why the label
/// says so: every table this program prints names the question set that
/// produced it, so no number of §15's can be mistaken for a number of
/// §16's. `--blind` strips the filters, which is how §15's figures stay
/// reproducible with one flag.
#[cfg(have_onnx_model)]
fn chosen_cases(args: &[String]) -> (String, Vec<manpage_index::eval::Case>) {
    // `--cases PATH` scores a set that is not bundled. The point is not
    // convenience: a set written by somebody else, frozen in a file, is the
    // only kind of evidence here that was not produced by an instrument
    // written by the author of the retriever (DESIGN.md §18), and running
    // these instruments over it has to need no code change.
    let external = args
        .windows(2)
        .find(|pair| pair[0] == "--cases")
        .map(|pair| pair[1].clone());
    if let Some(path) = external {
        let text = std::fs::read_to_string(&path)
            .unwrap_or_else(|error| panic!("cannot read {path}: {error}"));
        let cases = manpage_index::eval::parse(&text)
            .unwrap_or_else(|error| panic!("{path} is malformed: {error}"));
        let name = std::path::Path::new(&path)
            .file_stem()
            .map_or_else(|| path.clone(), |stem| stem.to_string_lossy().into_owned());
        return (name, cases);
    }
    let (name, cases) = if args.iter().any(|arg| arg == "--paraphrases") {
        ("paraphrase", manpage_index::eval::paraphrases())
    } else {
        ("labelled", manpage_index::eval::cases())
    };
    if args.iter().any(|arg| arg == "--blind") {
        return (
            format!("{name}, blind"),
            manpage_index::eval::unfiltered(&cases),
        );
    }
    let carrying = cases.iter().filter(|case| case.is_filtered()).count();
    let name = if carrying == 0 {
        name.to_string()
    } else {
        format!("{name}, {carrying} filtered")
    };
    (name, cases)
}

/// Without the encoder there is nothing here to measure.
///
/// Every mode below needs the semantic half, so the gate is on `main` rather
/// than threaded through each one. This used to be ungated while the helpers
/// it calls were not, which compiled only on a machine that had already
/// downloaded the weights — invisible exactly where the work was being done,
/// and a `cargo test --workspace` failure for everyone else. A peer session
/// building a clean checkout found it; the lesson recorded is that a `cfg`
/// no developer on the project can be without is a `cfg` nobody tests.
#[cfg(not(have_onnx_model))]
fn main() {
    eprintln!("no model: see crates/manpage-embed/models/README.md");
}

#[cfg(have_onnx_model)]
fn main() -> anyhow::Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let dir = args
        .iter()
        .find(|arg| !arg.starts_with("--"))
        .map_or("target/manpage-rag", String::as_str);
    let verbose = args.iter().any(|arg| arg == "--verbose");
    if args.iter().any(|arg| arg == "--sweep") {
        let (label, cases) = chosen_cases(&args);
        return sweep(dir, Scan::Rules, &label, cases);
    }
    if args.iter().any(|arg| arg == "--weights") {
        let (label, cases) = chosen_cases(&args);
        return sweep(dir, Scan::Weights, &label, cases);
    }
    if args.iter().any(|arg| arg == "--priors") {
        let (label, cases) = chosen_cases(&args);
        return sweep(dir, Scan::Priors, &label, cases);
    }
    if args.iter().any(|arg| arg == "--grid") {
        let (label, cases) = chosen_cases(&args);
        return sweep(dir, Scan::Grid, &label, cases);
    }
    if args.iter().any(|arg| arg == "--sharpness") {
        let (label, cases) = chosen_cases(&args);
        return sweep(dir, Scan::Sharpness, &label, cases);
    }
    if args.iter().any(|arg| arg == "--bonus") {
        let (label, cases) = chosen_cases(&args);
        return sweep(dir, Scan::Bonus, &label, cases);
    }
    if args.iter().any(|arg| arg == "--window") {
        let (label, cases) = chosen_cases(&args);
        return sweep(dir, Scan::Window, &label, cases);
    }
    if args.iter().any(|arg| arg == "--scores") {
        let (label, cases) = chosen_cases(&args);
        return sweep(dir, Scan::Scores, &label, cases);
    }
    if args.iter().any(|arg| arg == "--audit") {
        let (label, cases) = chosen_cases(&args);
        return audit(dir, &label, cases);
    }
    if args.iter().any(|arg| arg == "--filters") {
        let (label, cases) = chosen_cases(&args);
        return filters(dir, verbose, &label, cases);
    }
    if args.iter().any(|arg| arg == "--calibrate") {
        let (label, cases) = chosen_cases(&args);
        return calibrate(dir, verbose, &label, cases);
    }
    if args.iter().any(|arg| arg == "--rerank") {
        let (label, cases) = chosen_cases(&args);
        return rerank(dir, verbose, &label, cases);
    }
    if args.iter().any(|arg| arg == "--misdirect") {
        let (label, cases) = chosen_cases(&args);
        return misdirect(dir, verbose, &label, cases);
    }
    if args.iter().any(|arg| arg == "--depth") {
        return depth(dir);
    }
    let (label, cases) = chosen_cases(&args);
    run(dir, verbose, &label, cases)
}

/// `--oversample N` multiplies arroy's `search_k`.
///
/// A separate process per value rather than a loop, because LMDB refuses to
/// open one environment twice and the setting is fixed when the store is
/// opened. DESIGN.md §3.7.12.
#[cfg(have_onnx_model)]
fn flag(name: &str) -> Option<usize> {
    let mut args = std::env::args();
    while let Some(arg) = args.next() {
        if arg == name {
            return args.next().and_then(|value| value.parse().ok());
        }
    }
    None
}

#[cfg(have_onnx_model)]
fn oversampling() -> Option<std::num::NonZeroUsize> {
    flag("--oversample").and_then(std::num::NonZeroUsize::new)
}

/// `--at N` scores at a window other than the shipped six.
///
/// DESIGN.md §49.9.6 is why this exists. Recall@6 did not move across four
/// oversampling factors while the arroy probe mean moved 10 points, which
/// leaves two readings — the proxy has stopped tracking, or a window of six
/// is too narrow for a change of *order* to show up in it at all. The second
/// is testable only by widening the window, and every call site here had
/// `DEFAULT_SEARCH_LIMIT` written into it.
///
/// Clamped to `MAX_SEARCH_LIMIT`, because `SearchRequest::with_limit` clamps
/// there anyway (`query.rs`) and a flag that silently asked for more than it
/// got would be the §40 defect in a new place. Announced in the header of
/// every table, for the reason §15's `--paraphrases` is: a recall figure
/// whose window is not stated is a figure that will be compared with the
/// wrong thing.
#[cfg(have_onnx_model)]
fn window() -> usize {
    use manpage_index::query::{DEFAULT_SEARCH_LIMIT, MAX_SEARCH_LIMIT};
    flag("--at").map_or(DEFAULT_SEARCH_LIMIT, |at| at.clamp(1, MAX_SEARCH_LIMIT))
}

/// The store, with `--oversample` applied and announced.
#[cfg(have_onnx_model)]
fn open_store(
    dir: &std::path::Path,
    embedder: manpage_embed::BgeSmall,
) -> anyhow::Result<manpage_embed::VectorStore<manpage_embed::BgeSmall>> {
    let mut store = manpage_embed::VectorStore::open(&dir.join("vectors"), embedder)?;
    if let Some(factor) = oversampling() {
        eprintln!("oversampling search_k x{factor}");
        store = store.with_oversampling(factor);
    }
    if let Some(budget) = flag("--search-k").and_then(std::num::NonZeroUsize::new) {
        eprintln!("search_k pinned at {budget}");
        store = store.with_search_k(budget);
    }
    Ok(store)
}

/// Which family of configurations to score against each other.
#[cfg(have_onnx_model)]
#[derive(Clone, Copy, PartialEq)]
enum Scan {
    /// Fusion rules: tie-breaks, `k`, the epsilon-weight pair.
    Rules,
    /// The lexical/semantic weight ratio.
    Weights,
    /// The prior over pages (DESIGN.md §3.7.5).
    Priors,
    /// Weights × over-fetch × prior together, because they interact.
    Grid,
    /// The best-rank bonus × `k` × over-fetch (DESIGN.md §3.7.10).
    Bonus,
    /// The candidate window alone (DESIGN.md §3.7.11).
    Window,
    /// `score_weight` × tie-break: what reading the retrievers' own scores
    /// is worth (DESIGN.md §14).
    ///
    /// The scores were gathered and discarded on every search before this
    /// (§12.3). The arithmetic says the knob cannot fix §12's paraphrase
    /// miss — min-max confidence puts every list's rank 1 at 1.0 — so what
    /// this scan asks is the narrower question the labelled set can
    /// actually answer: does using the scores order the hits the retrievers
    /// *did* find any better.
    Scores,
    /// `k` × over-fetch (DESIGN.md §3.7.10).
    ///
    /// §3.7.4 found `k` to be no lever and that finding is now suspect: it
    /// was measured at over-fetch 4, before entry documents, and before
    /// §3.7.9 showed what `k` actually controls here. `w/(k + r)` is flat in
    /// `r` when `k` is large, so a page one retriever ranked 5th scores
    /// almost what a page it ranked 60th scores, and two mediocre agreements
    /// beat one strong single-list signal. A small `k` is the one knob that
    /// changes that trade.
    Sharpness,
}

/// Cases to print the rank of on every row.
///
/// Aggregates hide the mechanism: a setting can gain a case here and lose
/// one there and look identical. These five are the ones §3.7.9 measured as
/// fetched and then lost, so they are the cases a sharper `k` is supposed to
/// recover, and watching them by name is how a theory gets falsified rather
/// than confirmed.
#[cfg(have_onnx_model)]
const WATCHED: &[&str] = &[
    "walk the entries of a directory",
    "get the time with nanosecond resolution",
    "copy a file and keep its timestamps",
    "create a temporary file safely",
    "find out which program is using a port",
];

/// The watched cases' ranks, as `7/32/-/-/-`.
#[cfg(have_onnx_model)]
fn watched(report: &manpage_index::eval::Report) -> String {
    WATCHED
        .iter()
        .map(|intent| {
            report
                .outcomes
                .iter()
                .find(|outcome| outcome.intent == *intent)
                .and_then(|outcome| outcome.rank)
                .map_or_else(|| "-".to_string(), |rank| rank.to_string())
        })
        .collect::<Vec<_>>()
        .join("/")
}

/// The best-rank bonus against the window, at the shipped weights and prior.
///
/// The question the sharpness scan could not answer: whether a page only the
/// embedder found can be paid for the rank it got without unseating the
/// agreements. `b = 0` is today.
/// `score_weight` against the tie-break, at the shipped rule otherwise.
///
/// Both because they read the same `confidence()`: the tie-break consults it
/// only where two fused scores are exactly equal, and the score term folds
/// it into the score itself. §3.7.4 reports that the shipped weights leave
/// no cross-list collisions, which would make the tie-break inert — so it is
/// in the scan to confirm that rather than to be trusted about it.
#[cfg(have_onnx_model)]
fn score_scan() -> Vec<(String, Setting)> {
    use manpage_index::prior::Prior;
    use manpage_index::rrf::{Fusion, TieBreak};

    let mut rows = Vec::new();
    for tie_break in [TieBreak::Id, TieBreak::Confidence] {
        for score_weight in [0.0, 0.1, 0.25, 0.5, 0.75, 1.0] {
            rows.push((
                format!("c{score_weight:.2} {tie_break:?}"),
                Setting {
                    fusion: Fusion {
                        score_weight,
                        tie_break,
                        ..Fusion::default()
                    },
                    prior: Prior::default(),
                },
            ));
        }
    }
    rows
}

#[cfg(have_onnx_model)]
fn bonus_scan() -> Vec<(String, Setting)> {
    use manpage_index::prior::Prior;
    use manpage_index::rrf::Fusion;

    let mut rows = Vec::new();
    for k in [40.0, 60.0, 80.0] {
        for best_bonus in [0.0, 0.6, 0.8, 0.9, 1.0, 1.25] {
            for over_fetch in [16, 24] {
                rows.push((
                    format!("k {k:.0} b{best_bonus:.2} x{over_fetch}"),
                    Setting {
                        fusion: Fusion {
                            k,
                            best_bonus,
                            over_fetch,
                            ..Fusion::default()
                        },
                        prior: Prior::default(),
                    },
                ));
            }
        }
    }
    rows
}

/// The window alone, at everything else as shipped.
///
/// §3.7.9 found that widening it demotes the answers only the embedder
/// found, and §3.7.10 gave those answers a term of their own. Whether the
/// first finding survives the second is this scan.
#[cfg(have_onnx_model)]
fn window_scan() -> Vec<(String, Setting)> {
    use manpage_index::prior::Prior;
    use manpage_index::rrf::Fusion;

    let mut rows = Vec::new();
    for best_bonus in [0.0, 0.8] {
        for over_fetch in [16, 24, 32, 48, 64, 96, 128] {
            rows.push((
                format!("x{over_fetch} b{best_bonus:.1}"),
                Setting {
                    fusion: Fusion {
                        over_fetch,
                        best_bonus,
                        ..Fusion::default()
                    },
                    prior: Prior::default(),
                },
            ));
        }
    }
    rows
}

/// `k` against the window, at the shipped weights and prior.
#[cfg(have_onnx_model)]
fn sharpness_scan() -> Vec<(String, Setting)> {
    use manpage_index::prior::Prior;
    use manpage_index::rrf::Fusion;

    let mut rows = Vec::new();
    for k in [2.0, 5.0, 10.0, 20.0, 30.0, 60.0, 120.0] {
        for over_fetch in [8, 16, 24] {
            rows.push((
                format!("k {k:>5.0} x{over_fetch}"),
                Setting {
                    fusion: Fusion {
                        k,
                        over_fetch,
                        ..Fusion::default()
                    },
                    prior: Prior::default(),
                },
            ));
        }
    }
    rows
}

/// For every case the shipped configuration misses, where the right answer
/// actually is.
///
/// The one question worth asking of a miss, and the one the pass/fail
/// columns cannot answer: a page sitting at rank 9 is a ranking problem and
/// a page that is nowhere in a 300-deep search is a retrieval problem, and
/// nothing that fixes one will touch the other.
#[cfg(have_onnx_model)]
fn depth(dir: &str) -> anyhow::Result<()> {
    use manpage_embed::BgeSmall;
    use manpage_index::ManIndex;
    use manpage_index::query::{DEFAULT_SEARCH_LIMIT, SearchRequest};
    use manpage_index::{eval, rrf};

    const DEEP: usize = 50;

    let cases = eval::cases();
    let dir = std::path::Path::new(dir);
    let tokenizer = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("models/bge-small-en-v1.5/tokenizer.json");
    let store = open_store(dir, BgeSmall::new(&tokenizer)?)?;
    let mut index = ManIndex::open(dir.join("index"))?.with_semantic(Box::new(store));

    let shipped = eval::score(&index, &cases, DEFAULT_SEARCH_LIMIT)?;
    let missed: Vec<&eval::Case> = shipped
        .misses()
        .iter()
        .filter_map(|outcome| cases.iter().find(|case| case.intent == outcome.intent))
        .collect();
    println!(
        "{} misses at {DEFAULT_SEARCH_LIMIT}, looked for at {DEEP}\n",
        missed.len()
    );

    // Deep search widens the window as well as the result, so a page the
    // shipped window cannot hold may still be found here; that is the
    // distinction being drawn, not a confound.
    index.set_fusion(rrf::Fusion {
        over_fetch: 8,
        ..rrf::Fusion::default()
    });

    let mut ranking = 0;
    let mut retrieval = 0;
    for case in &missed {
        let hits = index.search(&SearchRequest::new(&case.intent).with_limit(DEEP))?;
        let found = hits.iter().position(|hit| {
            case.accept
                .iter()
                .any(|(name, section)| name == &hit.page_name && section == &hit.section)
        });
        let wanted: Vec<String> = case
            .accept
            .iter()
            .map(|(name, section)| format!("{name}({section})"))
            .collect();
        match found {
            Some(at) => {
                ranking += 1;
                println!(
                    "  rank {:>3}  {}  -> {}",
                    at + 1,
                    case.intent,
                    wanted.join(" ")
                );
            }
            None => {
                retrieval += 1;
                println!("  absent    {}  -> {}", case.intent, wanted.join(" "));
            }
        }
    }
    println!(
        "\n{ranking} ranking (the answer is fetched and ordered too low), \
         {retrieval} retrieval (not in {DEEP} hits at all)"
    );
    Ok(())
}

/// A scan along the weight ratio, to tell a trend from a jitter.
///
/// One case is 1.4 points of recall and MRR differences here run to
/// hundredths, so a single winning row proves nothing; the question this
/// answers is whether the metric moves monotonically with the ratio or
/// hops about.
#[cfg(have_onnx_model)]
fn weight_scan() -> Vec<(String, manpage_index::rrf::Fusion)> {
    use manpage_index::rrf::Fusion;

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
fn candidates() -> Vec<(&'static str, manpage_index::rrf::Fusion)> {
    use manpage_index::rrf::{DEFAULT_K, Fusion, TieBreak};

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
        ("k 10, tie->id", Fusion { k: 10.0, ..base }),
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
        // The window, which bounds what the prior can reach at all.
        (
            "over-fetch 8",
            Fusion {
                over_fetch: 8,
                ..Fusion::default()
            },
        ),
        (
            "over-fetch 12",
            Fusion {
                over_fetch: 12,
                ..Fusion::default()
            },
        ),
        (
            "over-fetch 16",
            Fusion {
                over_fetch: 16,
                ..Fusion::default()
            },
        ),
    ]
}

/// Priors worth scoring, each isolated before anything is combined.
/// A fully specified configuration.
///
/// Both halves, always, even when a scan varies only one: a row that
/// inherits the other half from whatever the previous row left behind is a
/// table that cannot be read. (It bit this file once — the rule scan
/// silently carried the prior's new default and its "baseline" row stopped
/// meaning what it said.)
#[cfg(have_onnx_model)]
#[derive(Clone, Copy)]
struct Setting {
    fusion: manpage_index::rrf::Fusion,
    prior: manpage_index::prior::Prior,
}

#[cfg(have_onnx_model)]
fn prior_scan() -> Vec<(String, manpage_index::prior::Prior)> {
    use manpage_index::prior::Prior;

    let mut rows = vec![
        ("none".to_string(), Prior::none()),
        ("default".to_string(), Prior::default()),
    ];
    // One knob at a time, because the three effects pull in different
    // directions and a combined row cannot say which of them did the work.
    for qualified in [0.95, 0.9, 0.85, 0.8, 0.75, 0.7, 0.5, 0.25] {
        rows.push((
            format!("qualified {qualified:.2}"),
            Prior {
                qualified,
                ..Prior::none()
            },
        ));
    }
    for command in [1.1, 1.25, 1.5, 2.0] {
        rows.push((
            format!("command {command:.2}"),
            Prior {
                command,
                ..Prior::none()
            },
        ));
    }
    for importance in [0.1, 0.2, 0.4, 0.8, 1.5] {
        rows.push((
            format!("cited {importance:.1}"),
            Prior {
                importance,
                ..Prior::none()
            },
        ));
        rows.push((
            format!("qual .8 + cited {importance:.1}"),
            Prior {
                importance,
                ..Prior::default()
            },
        ));
    }
    for exact_name in [1.5, 3.0] {
        rows.push((
            format!("exact name {exact_name:.1}"),
            Prior {
                exact_name,
                ..Prior::none()
            },
        ));
    }
    // And then the pairs, to see whether they add or cancel.
    rows.push((
        "qualified .5 + cmd 1.25".to_string(),
        Prior {
            qualified: 0.5,
            command: 1.25,
            ..Prior::none()
        },
    ));
    rows.push((
        "qualified .5 + name 1.5".to_string(),
        Prior {
            qualified: 0.5,
            exact_name: 1.5,
            ..Prior::none()
        },
    ));
    rows.push((
        "qualified .9 + name 1.5".to_string(),
        Prior {
            qualified: 0.9,
            exact_name: 1.5,
            ..Prior::none()
        },
    ));
    // The two that survived, jointly: they interact, and the citation ridge
    // is too bumpy on 74 cases to read one knob at a time.
    for qualified in [0.8, 0.65, 0.5] {
        for importance in [0.2, 0.3, 0.4, 0.6, 0.8, 1.0, 1.25] {
            rows.push((
                format!("qual {qualified:.2} cited {importance:.1}"),
                Prior {
                    qualified,
                    importance,
                    ..Prior::none()
                },
            ));
        }
    }
    rows
}

/// The joint grid. One knob at a time was enough until it wasn't: the prior
/// changed which weight ratio wins, and the window changed both.
#[cfg(have_onnx_model)]
fn grid() -> Vec<(String, Setting)> {
    use manpage_index::prior::Prior;
    use manpage_index::rrf::Fusion;

    let mut rows = Vec::new();
    for (label, lexical) in [("equal", 1.0), ("0.8/1.0", 0.8)] {
        for over_fetch in [16, 32, 48] {
            for (prior_label, prior) in [("no prior", Prior::none()), ("qual .8", Prior::default())]
            {
                rows.push((
                    format!("{label} x{over_fetch} {prior_label}"),
                    Setting {
                        fusion: Fusion {
                            lexical_weight: lexical,
                            over_fetch,
                            // The bonus is part of the baseline now, so the
                            // grid asks about weights and prior at the rule
                            // actually shipped rather than at plain RRF.
                            best_bonus: Fusion::default().best_bonus,
                            ..Fusion::plain_rrf()
                        },
                        prior,
                    },
                ));
            }
        }
    }
    rows
}

#[cfg(have_onnx_model)]
fn sweep(
    dir: &str,
    scan: Scan,
    label: &str,
    cases: Vec<manpage_index::eval::Case>,
) -> anyhow::Result<()> {
    use manpage_embed::BgeSmall;
    use manpage_index::ManIndex;
    use manpage_index::eval;
    use manpage_index::query::DEFAULT_SEARCH_LIMIT;

    let dir = std::path::Path::new(dir);
    let tokenizer = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("models/bge-small-en-v1.5/tokenizer.json");
    let store = open_store(dir, BgeSmall::new(&tokenizer)?)?;
    let mut index = ManIndex::open(dir.join("index"))?.with_semantic(Box::new(store));
    let stats = index.stats()?;
    println!(
        "{} {label} cases at {DEFAULT_SEARCH_LIMIT}, {} pages, {} chunks\n",
        cases.len(),
        stats.pages,
        stats.chunks
    );

    println!(
        "{:<24} {:>6} {:>8} {:>8} {:>8} {:>9} {:>8}  watched",
        "configuration", "found", "recall", "MRR", "tied", "tied hits", "ms/query"
    );
    let chosen = manpage_index::prior::Prior::default();
    let listed: Vec<(String, Setting)> = match scan {
        Scan::Weights => weight_scan()
            .into_iter()
            .map(|(name, fusion)| {
                (
                    name,
                    Setting {
                        fusion,
                        prior: chosen,
                    },
                )
            })
            .collect(),
        Scan::Rules => candidates()
            .into_iter()
            .map(|(name, fusion)| {
                (
                    name.to_string(),
                    Setting {
                        fusion,
                        prior: chosen,
                    },
                )
            })
            .collect(),
        Scan::Priors => prior_scan()
            .into_iter()
            .map(|(name, prior)| {
                (
                    name,
                    Setting {
                        fusion: manpage_index::rrf::Fusion::default(),
                        prior,
                    },
                )
            })
            .collect(),
        Scan::Grid => grid(),
        Scan::Sharpness => sharpness_scan(),
        Scan::Bonus => bonus_scan(),
        Scan::Window => window_scan(),
        Scan::Scores => score_scan(),
    };
    let mut rows = Vec::new();
    for (name, setting) in listed {
        index.set_fusion(setting.fusion);
        index.set_prior(setting.prior);
        let started = Instant::now();
        let report = eval::score(&index, &cases, DEFAULT_SEARCH_LIMIT)?;
        let per_query = started.elapsed().as_secs_f64() * 1000.0 / cases.len() as f64;
        println!(
            "{name:<24} {:>6} {:>7.1}% {:>8.3} {:>8} {:>9} {:>8.0}  {}",
            report.found,
            report.recall() * 100.0,
            report.mrr,
            report.tied,
            report.tied_hits,
            per_query,
            watched(&report)
        );
        rows.push((name.clone(), report));
    }

    if scan != Scan::Rules {
        return Ok(());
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

#[cfg(have_onnx_model)]
fn run(
    dir: &str,
    verbose: bool,
    label: &str,
    cases: Vec<manpage_index::eval::Case>,
) -> anyhow::Result<()> {
    use manpage_embed::BgeSmall;
    use manpage_index::ManIndex;
    use manpage_index::eval;

    let at = window();
    let dir = std::path::Path::new(dir);
    println!("{} {label} cases, recall and MRR at {at}", cases.len());

    // Lexical first, so a host with no weights still gets half the answer.
    let lexical = ManIndex::open(dir.join("index"))?;
    let stats = lexical.stats()?;
    println!(
        "{} pages, {} chunks, model {:?}\n",
        stats.pages, stats.chunks, stats.embedding_model
    );
    let started = Instant::now();
    let lex = eval::score(&lexical, &cases, at)?;
    let lex_time = started.elapsed();
    drop(lexical);

    let tokenizer = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("models/bge-small-en-v1.5/tokenizer.json");
    let embedder = BgeSmall::new(&tokenizer)?;
    let store = open_store(dir, embedder)?;
    let hybrid_index = ManIndex::open(dir.join("index"))?.with_semantic(Box::new(store));
    let started = Instant::now();
    let hyb = eval::score(&hybrid_index, &cases, at)?;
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
            (Some(was), Some(now)) if was != now => moved.push((after.intent.as_str(), was, now)),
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

/// Score the chosen set with its filters against the same set asked blind.
///
/// DESIGN.md §13 made a section filter confine both retrievers instead of
/// one, and until the case format carried filters there was nothing but five
/// hand-typed queries to say what that was worth. This is the same cases
/// twice — once as written, once with [`manpage_index::eval::unfiltered`]
/// stripping the clause — so the difference is the filter's effect on
/// ranking and nothing else.
///
/// It also reports the contract: a hit outside its case's filter. That
/// number is not a ranking preference and it must be zero.
#[cfg(have_onnx_model)]
fn filters(
    dir: &str,
    verbose: bool,
    label: &str,
    cases: Vec<manpage_index::eval::Case>,
) -> anyhow::Result<()> {
    use manpage_embed::BgeSmall;
    use manpage_index::ManIndex;
    use manpage_index::eval;
    use manpage_index::query::DEFAULT_SEARCH_LIMIT;

    let dir = std::path::Path::new(dir);
    let blind = eval::unfiltered(&cases);
    let carrying = cases.iter().filter(|case| case.is_filtered()).count();
    println!(
        "{} {label} cases, {carrying} carrying a filter, recall and MRR at \
         {DEFAULT_SEARCH_LIMIT}",
        cases.len()
    );
    if carrying == 0 {
        println!(
            "\nnothing to compare: this set asks no filtered questions, so \
             both runs are the same run"
        );
        return Ok(());
    }

    let lexical = ManIndex::open(dir.join("index"))?;
    let lex_blind = eval::score(&lexical, &blind, DEFAULT_SEARCH_LIMIT)?;
    let lex_filtered = eval::score(&lexical, &cases, DEFAULT_SEARCH_LIMIT)?;
    drop(lexical);

    let tokenizer = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("models/bge-small-en-v1.5/tokenizer.json");
    let embedder = BgeSmall::new(&tokenizer)?;
    let store = open_store(dir, embedder)?;
    let hybrid = ManIndex::open(dir.join("index"))?.with_semantic(Box::new(store));
    let hyb_blind = eval::score(&hybrid, &blind, DEFAULT_SEARCH_LIMIT)?;
    let hyb_filtered = eval::score(&hybrid, &cases, DEFAULT_SEARCH_LIMIT)?;

    println!(
        "\n{:<22} {:>8} {:>8} {:>8} {:>10} {:>9}",
        "", "scored", "found", "recall", "MRR", "outside"
    );
    let rows = [
        ("lexical, blind", &lex_blind),
        ("lexical, filtered", &lex_filtered),
        ("hybrid, blind", &hyb_blind),
        ("hybrid, filtered", &hyb_filtered),
    ];
    for (name, report) in rows {
        println!(
            "{name:<22} {:>8} {:>8} {:>7.1}% {:>10.3} {:>9}",
            report.scored,
            report.found,
            report.recall() * 100.0,
            report.mrr,
            report.outside
        );
    }
    for (name, blind, filtered) in [
        ("lexical delta", &lex_blind, &lex_filtered),
        ("hybrid delta", &hyb_blind, &hyb_filtered),
    ] {
        println!(
            "{name:<22} {:>8} {:>+8} {:>+7.1}% {:>+10.3}",
            "",
            filtered.found as i64 - blind.found as i64,
            (filtered.recall() - blind.recall()) * 100.0,
            filtered.mrr - blind.mrr
        );
    }

    // The contract, stated separately from the ranking numbers because it is
    // a different kind of claim: recall is a preference and this is a bug.
    let outside = lex_filtered.outside + hyb_filtered.outside;
    if outside == 0 {
        println!(
            "\ncontract: no hit outside its filter, over {} filtered \
             questions in each configuration",
            hyb_filtered.filtered
        );
    } else {
        println!(
            "\ncontract VIOLATED: {outside} hits outside their filter \
             ({} lexical, {} hybrid)",
            lex_filtered.outside, hyb_filtered.outside
        );
    }

    let mut gained = Vec::new();
    let mut lost = Vec::new();
    let mut moved = Vec::new();
    for (before, after) in hyb_blind.outcomes.iter().zip(&hyb_filtered.outcomes) {
        debug_assert_eq!(before.intent, after.intent);
        if before.skipped {
            continue;
        }
        match (before.rank, after.rank) {
            (None, Some(rank)) => gained.push((after.intent.as_str(), rank)),
            (Some(rank), None) => lost.push((after.intent.as_str(), rank)),
            (Some(was), Some(now)) if was != now => moved.push((after.intent.as_str(), was, now)),
            _ => {}
        }
    }
    println!("\n=== {} found only once the filter was sent", gained.len());
    for (intent, rank) in &gained {
        println!("  +  rank {rank}  {intent}");
    }
    println!("\n=== {} lost by sending the filter", lost.len());
    for (intent, rank) in &lost {
        println!("  -  was rank {rank}  {intent}");
    }
    if verbose {
        println!("\n=== {} re-ranked", moved.len());
        for (intent, was, now) in &moved {
            let arrow = if now < was { "up" } else { "down" };
            println!("  {arrow:>4}  {was} -> {now}  {intent}");
        }
    }
    Ok(())
}

/// The cosine behind a `SemanticHit`'s score.
///
/// `VectorStore` reports scores the way arroy does, `-(1 - cos) / 2`, which
/// is monotone in the cosine and not readable as one — printing it raw made
/// a healthy 0.834 look like a broken -0.083 once already (§12.2). That
/// this conversion has to live in a diagnostic, duplicated from `why.rs`,
/// is itself the thing §14.5 is about: the absolute quantity exists, and
/// the contract at `SemanticIndex::search` does not carry it, so every
/// consumer re-derives it from knowledge of which retriever answered.
#[cfg(have_onnx_model)]
fn cosine(score: f32) -> f32 {
    1.0 + 2.0 * score
}

/// Does an absolute similarity tell a case that was answered from one that
/// was not?
///
/// Four findings now want the same missing thing — §14.5's calibrated
/// score, §17.4's wrong-filter warning, §18.3's uninformative fused score,
/// §21.1's doubly-incommensurable ranks — and the obvious cheap answer is
/// that the semantic half already computes an absolute quantity and throws
/// it away. arroy reports `-(1 - cos)/2`, so the cosine is recoverable, and
/// `confidence()` min-maxing it within a list is what destroys the scale.
///
/// So: is a no-match gate available from that cosine alone, before anything
/// as expensive as a cross-encoder? This prints the top cosine of the
/// semantic list beside whether the whole system answered the case, and
/// summarises the two groups. A gate exists only if the worst cosine among
/// the answered cases is above the best among the unanswered — and the
/// program says so rather than leaving it to be eyeballed.
#[cfg(have_onnx_model)]
fn calibrate(
    dir: &str,
    verbose: bool,
    label: &str,
    cases: Vec<manpage_index::eval::Case>,
) -> anyhow::Result<()> {
    use manpage_embed::BgeSmall;
    use manpage_index::ManIndex;
    use manpage_index::eval;
    use manpage_index::query::DEFAULT_SEARCH_LIMIT;

    let dir = std::path::Path::new(dir);
    let tokenizer = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("models/bge-small-en-v1.5/tokenizer.json");
    let store = open_store(dir, BgeSmall::new(&tokenizer)?)?;
    let index = ManIndex::open(dir.join("index"))?.with_semantic(Box::new(store));

    let report = eval::score(&index, &cases, DEFAULT_SEARCH_LIMIT)?;
    println!(
        "{} {label} cases: {} answered, {} not, {} skipped\n",
        cases.len(),
        report.found,
        report.scored - report.found,
        report.skipped
    );

    // The top of the *semantic* list, because that is the number a server
    // would gate on: the lexical half has no comparable quantity at all,
    // which is half of why §14.5 is still open.
    let mut answered: Vec<(f32, f32, &str)> = Vec::new();
    let mut missed: Vec<(f32, f32, &str)> = Vec::new();
    for (case, outcome) in cases.iter().zip(&report.outcomes) {
        if outcome.skipped {
            continue;
        }
        let hits = index.semantic_search(&case.intent, DEFAULT_SEARCH_LIMIT)?;
        let Some(best) = hits.first() else { continue };
        let top = cosine(best.score);
        // The margin the caller suggested as an alternative basis: how far
        // the best hit stands above the last one the caller is shown.
        let margin = hits.last().map_or(0.0, |worst| top - cosine(worst.score));
        let row = (top, margin, case.intent.as_str());
        if outcome.rank.is_some() {
            answered.push(row);
        } else {
            missed.push(row);
        }
    }

    for (name, rows) in [("answered", &answered), ("not answered", &missed)] {
        if rows.is_empty() {
            continue;
        }
        let tops: Vec<f32> = rows.iter().map(|row| row.0).collect();
        let margins: Vec<f32> = rows.iter().map(|row| row.1).collect();
        let mean = |values: &[f32]| values.iter().sum::<f32>() / values.len() as f32;
        let low = |values: &[f32]| values.iter().copied().fold(f32::MAX, f32::min);
        let high = |values: &[f32]| values.iter().copied().fold(f32::MIN, f32::max);
        println!(
            "{name:<13} n={:<3} top cosine {:.3}..{:.3} mean {:.3}   margin \
             {:.3}..{:.3} mean {:.3}",
            rows.len(),
            low(&tops),
            high(&tops),
            mean(&tops),
            low(&margins),
            high(&margins),
            mean(&margins)
        );
    }

    // The verdict, stated rather than left to be read off the ranges.
    for (what, pick) in [("top cosine", 0usize), ("rank-1-to-rank-n margin", 1usize)] {
        if answered.is_empty() || missed.is_empty() {
            continue;
        }
        let value = |row: &(f32, f32, &str)| if pick == 0 { row.0 } else { row.1 };
        let worst_answered = answered.iter().map(value).fold(f32::MAX, f32::min);
        let best_missed = missed.iter().map(value).fold(f32::MIN, f32::max);
        if worst_answered > best_missed {
            println!(
                "\n{what}: SEPARATES — every answered case above {worst_answered:.3}, \
                 every unanswered below {best_missed:.3}. A gate exists in \
                 ({best_missed:.3}, {worst_answered:.3})."
            );
        } else {
            let overlap = missed
                .iter()
                .map(value)
                .filter(|v| *v > worst_answered)
                .count();
            println!(
                "\n{what}: does NOT separate — worst answered {worst_answered:.3} \
                 sits below {overlap} of {} unanswered cases, the best at \
                 {best_missed:.3}. No absolute gate on this quantity.",
                missed.len()
            );
        }
    }

    if verbose {
        println!("\n=== answered, by top cosine");
        let mut rows = answered.clone();
        rows.sort_by(|a, b| a.0.total_cmp(&b.0));
        for (top, margin, intent) in &rows {
            println!("  {top:.3}  margin {margin:.3}  {intent}");
        }
        println!("\n=== not answered, by top cosine");
        let mut rows = missed.clone();
        rows.sort_by(|a, b| b.0.total_cmp(&a.0));
        for (top, margin, intent) in &rows {
            println!("  {top:.3}  margin {margin:.3}  {intent}");
        }
    }
    Ok(())
}

/// What the cross-encoder is worth, as a ranker and as a gate.
///
/// Two questions in one pass, because they are answered by the same forward
/// passes and because §23 predicts they come apart. §18.4 wanted a reranker
/// for recall — the paraphrase misses sit at semantic ranks 100 to 207,
/// inside a fetched window of 192, so reordering that window could recover
/// about 3 of 9. §22 wanted it for an absolute score, after measuring that
/// the bi-encoder's top cosine is 0.718 on answered cases and 0.720 on
/// unanswered ones. Nothing says one model must serve both.
///
/// The gate half deliberately does not read `SearchHit::score`. A judged
/// hit's score is `relevance * prior_weight`, and the prior is exactly the
/// thing that would make the number incomparable between a command page and
/// a library page. So the passages the system returned are rebuilt from
/// `chunks()` and judged directly, which is both the quantity a server
/// would gate on and the quantity §22 could not get.
///
/// The stub's gate is `all(have_onnx_model, not(have_rerank_model))` and not
/// `not(all(..))`, which is the narrower of the two and the correct one: it
/// exists to give the real `main` something to call when the encoder is
/// present and the reranker is not. Without the encoder there is no `main`
/// to call it, and the broader gate left it with no caller — the same dead
/// stub §25.9 is about, reintroduced in the commit that wrote §25.9. Caught
/// by `clippy --all-targets -- -D warnings` on a weightless checkout,
/// which is the check that exists because of the first four.
#[cfg(all(have_onnx_model, not(have_rerank_model)))]
fn rerank(
    _dir: &str,
    _verbose: bool,
    _label: &str,
    _cases: Vec<manpage_index::eval::Case>,
) -> anyhow::Result<()> {
    eprintln!(
        "needs both models: see crates/manpage-embed/models/README.md \
         (the encoder for the hybrid baseline, the reranker for the rest)"
    );
    Ok(())
}

#[cfg(all(have_onnx_model, have_rerank_model))]
fn rerank(
    dir: &str,
    verbose: bool,
    label: &str,
    cases: Vec<manpage_index::eval::Case>,
) -> anyhow::Result<()> {
    use manpage_embed::{BgeSmall, MiniLmCrossEncoder};
    use manpage_index::ManIndex;
    use manpage_index::eval;
    use manpage_index::query::DEFAULT_SEARCH_LIMIT;
    use manpage_index::rerank::{Passage, Reranker};

    let dir = std::path::Path::new(dir);
    let tokenizer = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("models/bge-small-en-v1.5/tokenizer.json");
    let store = open_store(dir, BgeSmall::new(&tokenizer)?)?;
    let mut index = ManIndex::open(dir.join("index"))?.with_semantic(Box::new(store));

    let ce_tokenizer = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("models/ms-marco-MiniLM-L-6-v2/tokenizer.json");

    println!(
        "{} {label} cases, recall and MRR at {DEFAULT_SEARCH_LIMIT}\n",
        cases.len()
    );
    println!(
        "{:<14}{:>9}{:>9}{:>11}{:>12}",
        "window", "found", "recall", "MRR", "elapsed"
    );

    // Window 0 is the baseline: `NoReranking`, which is what the index ships
    // with, so the first row is comparable with every earlier section.
    let mut baseline = None;
    for window in [0usize, 8, 16, 32, 64, 192] {
        if window == 0 {
            index.set_reranker(Box::new(manpage_index::rerank::NoReranking));
        } else {
            index.set_reranker(Box::new(
                MiniLmCrossEncoder::new(&ce_tokenizer)?.with_window(window),
            ));
        }
        let started = std::time::Instant::now();
        let report = eval::score(&index, &cases, DEFAULT_SEARCH_LIMIT)?;
        let elapsed = started.elapsed();
        let scored = report.scored.max(1);
        let recall = report.found as f32 / scored as f32 * 100.0;
        let name = if window == 0 {
            "none".to_string()
        } else {
            window.to_string()
        };
        println!(
            "{name:<14}{:>9}{:>8.1}%{:>11.3}{:>11.2}s",
            report.found,
            recall,
            report.mrr,
            elapsed.as_secs_f32()
        );
        if window == 0 {
            baseline = Some(report);
        } else if let Some(base) = &baseline {
            let delta = report.found as i64 - base.found as i64;
            if delta != 0 || (report.mrr - base.mrr).abs() > 0.0005 {
                println!(
                    "{:<14}{:>+9}{:>8.1}%{:>+11.3}",
                    "  vs none",
                    delta,
                    (report.found as f32 - base.found as f32) / scored as f32 * 100.0,
                    report.mrr - base.mrr
                );
            }
        }
    }

    // The gate. Judged over the hits the shipped configuration returns, so
    // the question is the one a server actually faces: given this answer,
    // can it tell whether it answered?
    index.set_reranker(Box::new(manpage_index::rerank::NoReranking));
    let judge = MiniLmCrossEncoder::new(&ce_tokenizer)?;
    let report = eval::score(&index, &cases, DEFAULT_SEARCH_LIMIT)?;
    println!("\n=== the gate: best relevance among the {DEFAULT_SEARCH_LIMIT} hits returned");

    let mut answered: Vec<(f32, &str)> = Vec::new();
    let mut missed: Vec<(f32, &str)> = Vec::new();
    for (case, outcome) in cases.iter().zip(&report.outcomes) {
        if outcome.skipped {
            continue;
        }
        let hits = index.search(&case.request(DEFAULT_SEARCH_LIMIT))?;
        let ids: Vec<String> = hits.iter().map(|hit| hit.chunk_id.clone()).collect();
        let rows = index.chunks(&ids)?;
        let passages: Vec<Passage> = ids
            .iter()
            .filter_map(|id| rows.get(id))
            .map(|row| Passage::clipped(&row.chunk_id, &row.heading, &row.body))
            .collect();
        if passages.is_empty() {
            continue;
        }
        let best = judge
            .judge(&case.intent, &passages)?
            .iter()
            .map(|judgment| judgment.relevance)
            .fold(0.0f32, f32::max);
        let row = (best, case.intent.as_str());
        if outcome.rank.is_some() {
            answered.push(row);
        } else {
            missed.push(row);
        }
    }

    for (name, rows) in [("answered", &answered), ("not answered", &missed)] {
        if rows.is_empty() {
            continue;
        }
        let values: Vec<f32> = rows.iter().map(|row| row.0).collect();
        let mean = values.iter().sum::<f32>() / values.len() as f32;
        let low = values.iter().copied().fold(f32::MAX, f32::min);
        let high = values.iter().copied().fold(f32::MIN, f32::max);
        println!(
            "{name:<13} n={:<3} relevance {low:.6}..{high:.6} mean {mean:.6}",
            rows.len()
        );
    }

    if !answered.is_empty() && !missed.is_empty() {
        let worst_answered = answered.iter().map(|row| row.0).fold(f32::MAX, f32::min);
        let best_missed = missed.iter().map(|row| row.0).fold(f32::MIN, f32::max);
        if worst_answered > best_missed {
            println!(
                "\nrelevance: SEPARATES — every answered case above \
                 {worst_answered:.6}, every unanswered below {best_missed:.6}. \
                 A gate exists in ({best_missed:.6}, {worst_answered:.6})."
            );
        } else {
            let overlap = missed
                .iter()
                .map(|row| row.0)
                .filter(|value| *value > worst_answered)
                .count();
            println!(
                "\nrelevance: does NOT separate — worst answered \
                 {worst_answered:.6} sits below {overlap} of {} unanswered \
                 cases, the best at {best_missed:.6}.",
                missed.len()
            );
            // Where it does not separate cleanly, the useful question is
            // what a threshold costs: §22 could not ask this, because its
            // quantity had no usable range at all.
            let mut best_gate = (0.0f32, 0usize, 0usize);
            for step in 0..=1000 {
                let cut = step as f32 / 1000.0;
                let kept = answered.iter().filter(|row| row.0 >= cut).count();
                let refused = missed.iter().filter(|row| row.0 < cut).count();
                if kept + refused > best_gate.1 + best_gate.2 {
                    best_gate = (cut, kept, refused);
                }
            }
            println!(
                "best single threshold {:.3}: keeps {} of {} answered, \
                 refuses {} of {} unanswered",
                best_gate.0,
                best_gate.1,
                answered.len(),
                best_gate.2,
                missed.len()
            );
        }
    }

    if verbose {
        for (name, rows, descending) in [
            ("answered, by relevance", &answered, false),
            ("not answered, by relevance", &missed, true),
        ] {
            println!("\n=== {name}");
            let mut rows = rows.to_vec();
            if descending {
                rows.sort_by(|a, b| b.0.total_cmp(&a.0));
            } else {
                rows.sort_by(|a, b| a.0.total_cmp(&b.0));
            }
            for (value, intent) in &rows {
                println!("  {value:.6}  {intent}");
            }
        }
    }
    Ok(())
}

/// Score a set under a right filter, a narrow one and a wrong one.
///
/// §16.4 measured what confinement is worth when the caller's filter is
/// correct, and §16.6 recorded what it could not see: these filters come
/// from the answer key, so they are always right. This is the other half.
/// Both ways of being wrong are derived mechanically from the cases rather
/// than written by hand, because writing 38 wrong filters would be choosing
/// which wrong answers to measure.
///
/// Recall under a misdirected filter is zero by construction — no accepted
/// page is inside the window — so the number to read there is not recall
/// but `outside`, and the probe beside it: how many of those cases the
/// unconfined semantic half still reaches, which is what §12.4's leak was
/// accidentally rescuing.
#[cfg(have_onnx_model)]
fn misdirect(
    dir: &str,
    verbose: bool,
    label: &str,
    cases: Vec<manpage_index::eval::Case>,
) -> anyhow::Result<()> {
    use manpage_embed::BgeSmall;
    use manpage_index::ManIndex;
    use manpage_index::eval;
    use manpage_index::query::DEFAULT_SEARCH_LIMIT;

    let dir = std::path::Path::new(dir);
    if !cases.iter().any(|case| case.is_filtered()) {
        println!(
            "{label}: this set asks no filtered questions, so there is no \
             filter to get wrong"
        );
        return Ok(());
    }

    let blind = eval::unfiltered(&cases);
    let narrow = eval::narrowed(&cases);
    let wrong = eval::misdirected(&cases);

    // Each variant speaks for a different part of the set — a case already
    // naming one group cannot be narrowed, a case straddling section 1
    // cannot be coherently misdirected — so each comparison is drawn over
    // the cases it applies to. Mixing them would put a question asked three
    // ways in one row with a question asked two.
    let narrowable: Vec<usize> = (0..cases.len())
        .filter(|at| narrow[*at].sections != cases[*at].sections)
        .collect();
    let misdirectable: Vec<usize> = (0..cases.len())
        .filter(|at| wrong[*at].is_filtered())
        .collect();
    println!(
        "{} {label} cases at {DEFAULT_SEARCH_LIMIT}: {} can be narrowed, {} \
         can be misdirected",
        cases.len(),
        narrowable.len(),
        misdirectable.len()
    );

    let tokenizer = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("models/bge-small-en-v1.5/tokenizer.json");
    let embedder = BgeSmall::new(&tokenizer)?;
    let store = open_store(dir, embedder)?;
    let index = ManIndex::open(dir.join("index"))?.with_semantic(Box::new(store));

    let pick =
        |set: &[manpage_index::eval::Case], keep: &[usize]| -> Vec<manpage_index::eval::Case> {
            keep.iter().map(|at| set[*at].clone()).collect()
        };
    let table = |title: &str,
                 rows: Vec<(&str, Vec<manpage_index::eval::Case>)>|
     -> anyhow::Result<Vec<(String, manpage_index::eval::Report)>> {
        println!("\n{title}");
        println!(
            "{:<26} {:>8} {:>8} {:>8} {:>10} {:>9}",
            "filter sent", "scored", "found", "recall", "MRR", "outside"
        );
        let mut out = Vec::new();
        for (name, set) in rows {
            let report = eval::score(&index, &set, DEFAULT_SEARCH_LIMIT)?;
            println!(
                "{name:<26} {:>8} {:>8} {:>7.1}% {:>10.3} {:>9}",
                report.scored,
                report.found,
                report.recall() * 100.0,
                report.mrr,
                report.outside
            );
            out.push((name.to_string(), report));
        }
        Ok(out)
    };

    let narrowing = table(
        &format!(
            "=== over the {} cases that can be narrowed",
            narrowable.len()
        ),
        vec![
            ("none", pick(&blind, &narrowable)),
            ("right (§16)", pick(&cases, &narrowable)),
            ("narrow: one real group", pick(&narrow, &narrowable)),
        ],
    )?;

    let misdirection = table(
        &format!(
            "=== over the {} cases that can be misdirected",
            misdirectable.len()
        ),
        vec![
            ("none", pick(&blind, &misdirectable)),
            ("right (§16)", pick(&cases, &misdirectable)),
            ("wrong: no real group", pick(&wrong, &misdirectable)),
        ],
    )?;

    // Under a misdirected filter every accepted page is outside the window,
    // so `found` is zero unless the confinement leaks. That makes this the
    // one row where recall is a contract check rather than a quality
    // measure, and it is stated as one.
    let (_, wrong_report) = &misdirection[2];
    if wrong_report.found == 0 && wrong_report.outside == 0 {
        println!(
            "\nthe wrong filter is honoured exactly: no answer found, no hit \
             outside it. The caller got what they asked for, which was nothing."
        );
    } else {
        println!(
            "\nthe confinement LEAKS: {} answers found and {} hits outside the \
             filter, where a misdirected question admits neither",
            wrong_report.found, wrong_report.outside
        );
    }

    // Two things from one probe, both asked of the semantic half with
    // nothing confining it at all. First: how many of these questions it
    // still reaches, which is what §12.4's leak was accidentally rescuing.
    // Second: how much of its unconfined window lands outside the caller's
    // filter — the evidence the index already holds that the filter is
    // wrong. That second one is run against the right filters too, because
    // a signal that fires on both says nothing.
    println!(
        "\n=== the unconfined semantic half, on the same {} cases",
        misdirectable.len()
    );
    let reached =
        eval::unconfined_reach(&index, &pick(&wrong, &misdirectable), DEFAULT_SEARCH_LIMIT)?;
    println!(
        "reaches an accepted page for {} of {}, which is an upper bound on \
         what §12.4's leak rescued: the pre-§13 answer fused this list with a \
         confined lexical one, and fusion could still rank it out of the top \
         {DEFAULT_SEARCH_LIMIT}.",
        reached.reached, reached.asked
    );

    // Could the index have warned instead of leaking? It knows where its
    // own unconfined best answers are, so a filter that excludes all of
    // them is suspect. Measured against both filter kinds, because a
    // signal that fires as often on a right filter as a wrong one is not a
    // signal.
    println!(
        "\n{:<26} {:>14} {:>16}",
        "filter it is judged by", "mean outside", "all outside"
    );
    for (name, set) in [
        ("right (§16)", pick(&cases, &misdirectable)),
        ("wrong: no real group", pick(&wrong, &misdirectable)),
    ] {
        let reach = eval::unconfined_reach(&index, &set, DEFAULT_SEARCH_LIMIT)?;
        println!(
            "{name:<26} {:>13.1}% {:>11} of {:<3}",
            reach.outside_mean * 100.0,
            reach.all_outside,
            reach.asked
        );
    }

    if verbose {
        println!("\n=== narrowing, case by case");
        for (before, after) in narrowing[1].1.outcomes.iter().zip(&narrowing[2].1.outcomes) {
            if before.skipped {
                continue;
            }
            match (before.rank, after.rank) {
                (Some(was), None) => println!("  -  was rank {was}  {}", after.intent),
                (None, Some(now)) => println!("  +  now rank {now}  {}", after.intent),
                (Some(was), Some(now)) if was != now => {
                    let arrow = if now < was { "up" } else { "down" };
                    println!("  {arrow:>4}  {was} -> {now}  {}", after.intent);
                }
                _ => {}
            }
        }
        println!("\n=== what a misdirected question got back instead");
        for outcome in &misdirection[2].1.outcomes {
            if outcome.skipped {
                continue;
            }
            println!(
                "  ?  {}\n       top: {}",
                outcome.intent,
                outcome.top.as_deref().unwrap_or("nothing")
            );
        }
    }
    Ok(())
}

/// Audit the paraphrase set's defining property (DESIGN.md §15).
///
/// Per case: how many of the intent's content words appear in the target
/// page's own text, and whether the lexical half alone already finds it.
/// Both in the retriever's own terms — the same tokenizer, the same stopword
/// list, the same definition of a word as `text_query` uses — because a
/// claim about vocabulary overlap measured any other way is a claim about a
/// different index.
#[cfg(have_onnx_model)]
fn audit(dir: &str, label: &str, chosen: Vec<manpage_index::eval::Case>) -> anyhow::Result<()> {
    use manpage_index::ManIndex;
    use manpage_index::eval;
    use manpage_index::query::DEFAULT_SEARCH_LIMIT;

    // With `--cases PATH` only that set is audited, because the two bundled
    // ones are there to be compared with each other and an outside set is
    // there to be judged on its own terms.
    let external = label != "paraphrase" && label != "labelled";
    let sets = if external {
        vec![(label.to_string(), chosen)]
    } else {
        vec![
            ("paraphrases".to_string(), eval::paraphrases()),
            ("cases".to_string(), eval::cases()),
        ]
    };
    let index = ManIndex::open(std::path::Path::new(dir).join("index"))?;
    for (label, cases) in sets {
        let rows = eval::audit(&index, &cases, DEFAULT_SEARCH_LIMIT)?;
        let scoreable: Vec<&eval::Overlap> =
            rows.iter().filter(|row| row.against.is_some()).collect();
        let leaking: Vec<&&eval::Overlap> =
            scoreable.iter().filter(|row| row.lexical_found).collect();
        let mean = if scoreable.is_empty() {
            0.0
        } else {
            scoreable.iter().map(|row| row.share()).sum::<f32>() / scoreable.len() as f32
        };
        let borrowing = scoreable
            .iter()
            .filter(|row| row.borrows_vocabulary())
            .count();
        println!(
            "\n=== {label}: {} cases, {} scoreable here, mean word overlap \
             {:.0}%, {borrowing} sharing a word in under 0.2% of pages, \
             {} in BM25's own top six",
            rows.len(),
            scoreable.len(),
            mean * 100.0,
            leaking.len()
        );
        // Worst overlap first: the cases most likely to be in the wrong file.
        // Rarest shared word first: the count of shared words is dominated
        // by common ones, so it ranks a genuine paraphrase above a borrowed
        // one. What a case has to answer for is sharing something *telling*.
        let mut sorted = scoreable.clone();
        sorted.sort_by(|a, b| {
            let key = |row: &eval::Overlap| row.rarest.as_ref().map_or(1.0, |(_, share)| *share);
            key(a)
                .partial_cmp(&key(b))
                .unwrap_or(std::cmp::Ordering::Equal)
        });
        for row in sorted.iter().take(if label == "cases" { 6 } else { 60 }) {
            let (name, section) = row.against.as_ref().expect("scoreable");
            let (rarest, share) = row.rarest.clone().unwrap_or(("-".to_string(), 1.0));
            println!(
                "  {}{} rarest {rarest:?} in {:.2}% of pages, {}/{} words shared  -> {}({})",
                if row.borrows_vocabulary() {
                    "BORROWS "
                } else {
                    ""
                },
                if row.lexical_found { "LEX" } else { "   " },
                share * 100.0,
                row.shared.len(),
                row.total,
                name,
                section,
            );
            println!("         {}", row.intent);
        }
        for row in rows.iter().filter(|row| row.against.is_none()) {
            println!("  skipped (no such page here): {}", row.intent);
        }
    }
    Ok(())
}
