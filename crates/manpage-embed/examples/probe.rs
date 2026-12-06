//! Why is the right page not among the candidates? Three answers, separated.
//!
//! DESIGN.md §10.3 has one open item: eleven cases of the labelled set are
//! retrieval failures, where the right page is not among the candidates at
//! all. §3.7.7 read that as a vocabulary gap — the question and the manual
//! share no words — and proposed expanding the passage to close it. That
//! diagnosis was never checked, and there are three distinct things it could
//! be:
//!
//! 1. **the vectors** — the passage genuinely does not match the question,
//!    and no amount of searching will find it;
//! 2. **the search** — the passage matches well enough to belong in the
//!    window, and arroy's approximate index does not return it;
//! 3. **the window** — the passage is fetched and loses later, in fusion or
//!    the prior.
//!
//! Each calls for a completely different fix, and only the first is the
//! vocabulary gap. So this probe measures all three for every miss:
//!
//! - `bar ann` / `bar exact` — the cosine of the worst candidate in the
//!   96-wide window, as arroy returns it and as an exhaustive scan of all
//!   321,757 vectors says it should be. The gap between these two columns is
//!   recall lost to the trees.
//! - `recall` — how many of the true best 96 chunks arroy actually returned.
//! - `today` — the target page's best passage, found by embedding every
//!   passage of the page rather than by transcribing one.
//! - `asked` — today's text plus questions written from the passage alone,
//!   with the labelled query's distinctive words kept out. What a build-time
//!   generator might plausibly produce.
//! - `oracle` — today's text plus the labelled query verbatim. Unachievable
//!   by construction: it is the ceiling, and if it does not clear the bar
//!   then no generator will and the approach is dead before a rebuild.
//!
//! Clearing the bar is necessary, not sufficient: a passage in the window
//! still has to survive fusion and the prior to reach the top six.
//!
//! ```text
//! cargo run --release -p manpage-embed --example probe --features metal -- DIR
//! ```

fn main() -> anyhow::Result<()> {
    if std::env::args().any(|arg| arg == "--recall") {
        return recall();
    }
    run()
}

#[cfg(not(have_onnx_model))]
fn recall() -> anyhow::Result<()> {
    eprintln!("no model: see crates/manpage-embed/models/README.md");
    Ok(())
}

/// How much of the true candidate window arroy actually returns, against
/// `search_k`.
///
/// §3.7.9 measured 87% on ten queries at a window of 96 and left the knob
/// alone. This asks the same question over all 74 intents at the window
/// actually shipped, and asks the one that matters next to it: of the
/// candidates lost, how many were near the *top* of the true window, where
/// losing one costs an answer, rather than at its bottom, where losing one
/// costs nothing.
#[cfg(have_onnx_model)]
fn recall() -> anyhow::Result<()> {
    use manpage_embed::{BgeSmall, VectorStore};
    use manpage_index::ManIndex;
    use std::num::NonZeroUsize;
    use std::time::Instant;

    let dir = std::env::args()
        .nth(1)
        .unwrap_or_else(|| "target/manpage-rag".to_string());
    let dir = std::path::Path::new(&dir);
    let tokenizer = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("models/bge-small-en-v1.5/tokenizer.json");
    let store = VectorStore::open(&dir.join("vectors"), BgeSmall::new(&tokenizer)?)?;
    let index = ManIndex::open(dir.join("index"))?;
    let window = LIMIT * index.fusion().over_fetch;
    let cases = manpage_index::eval::cases();
    let trees = store.trees()?;

    // arroy asks for `limit * 4` neighbours and defaults `search_k` to
    // `n_trees * count`, so the default is this multiplier at 1.
    let asked = window * 4;
    eprintln!(
        "{} intents, window {window}, {trees} trees, default search_k {} ({asked} asked x {trees})",
        cases.len(),
        asked * trees
    );

    // The exact window is the denominator and does not depend on search_k,
    // so it is computed once per query however many settings are scanned.
    eprintln!("scoring every vector for each intent, once...");
    let truth: Vec<Vec<String>> = cases
        .iter()
        .map(|case| {
            store
                .exact_hits(&case.intent, window)
                .map(|hits| hits.into_iter().map(|hit| hit.chunk_id).collect())
        })
        .collect::<Result<_, _>>()?;

    println!(
        "{:>10} {:>9} {:>9} {:>9} {:>9} {:>10}  worst intent",
        "search_k", "recall", "worst", "top 6", "top 32", "ms/query"
    );
    for multiplier in [1, 2, 4, 8, 16] {
        let search_k = NonZeroUsize::new(asked * trees * multiplier);
        let started = Instant::now();
        let mut returned = 0usize;
        let mut total = 0usize;
        let mut worst = 1.0f32;
        let mut worst_intent = String::new();
        // Lost candidates, split by where they sat in the true window: the
        // first six are the answer, the rest are the pool the prior reorders.
        let mut top_six = 0usize;
        let mut top_thirty_two = 0usize;
        for (case, exact) in cases.iter().zip(&truth) {
            let hits = store.hits_with(
                &case.intent,
                window,
                search_k,
                &manpage_index::semantic::Confinement::default(),
            )?;
            let got: std::collections::HashSet<&str> =
                hits.iter().map(|hit| hit.chunk_id.as_str()).collect();
            let found = exact
                .iter()
                .filter(|chunk_id| got.contains(chunk_id.as_str()))
                .count();
            returned += found;
            total += exact.len();
            if !exact.is_empty() {
                let rate = found as f32 / exact.len() as f32;
                if rate < worst {
                    worst = rate;
                    worst_intent = case.intent.clone();
                }
            }
            top_six += exact
                .iter()
                .take(6)
                .filter(|chunk_id| !got.contains(chunk_id.as_str()))
                .count();
            top_thirty_two += exact
                .iter()
                .take(32)
                .filter(|chunk_id| !got.contains(chunk_id.as_str()))
                .count();
        }
        let per_query = started.elapsed().as_secs_f64() * 1000.0 / cases.len() as f64;
        println!(
            "{:>9}x {:>8.1}% {:>8.1}% {:>9} {:>9} {:>10.0}  {worst_intent}",
            multiplier,
            100.0 * returned as f32 / total as f32,
            100.0 * worst,
            top_six,
            top_thirty_two,
            per_query
        );
    }
    println!(
        "
`top 6` and `top 32` count candidates lost from the head of the true"
    );
    println!("window, summed over all intents: the ones whose loss can cost an answer.");
    Ok(())
}

#[cfg(not(have_onnx_model))]
fn run() -> anyhow::Result<()> {
    eprintln!("no model: see crates/manpage-embed/models/README.md");
    Ok(())
}

/// One retrieval miss, and what a generator would have to have written.
#[cfg(have_onnx_model)]
struct Case {
    /// The labelled intent, verbatim from `cases.txt`.
    query: &'static str,
    /// The page that answers it, as `(name, section)`.
    page: (&'static str, &'static str),
    /// Questions written from the target passage, with the query's own
    /// distinctive words kept out — "modification date" where the query says
    /// "timestamps". Writing these having already seen the query is the
    /// weakness of this probe, and the reason the oracle column exists.
    asked: &'static str,
}

/// The eleven retrieval misses of §3.7.8, less `-ltrh`.
///
/// `-ltrh` is a bundled flag, not a sentence: it never reaches the embedder
/// (§9.5.2), so no passage format can affect it. It is a miss in the flag
/// path and belongs to a different fix.
#[cfg(have_onnx_model)]
const CASES: &[Case] = &[
    Case {
        query: "copy a file and keep its timestamps",
        page: ("cp", "1"),
        asked: "How do I copy a file without changing its modification date? \
                Does cp keep ownership and permissions? Duplicate a file and \
                retain its attributes.",
    },
    Case {
        query: "create a temporary file safely",
        page: ("mkstemp", "3"),
        asked: "How do I make a scratch file without a race condition? \
                Generate a unique file name no other process can predict. \
                Open a throwaway file for writing.",
    },
    Case {
        query: "find out which program is using a port",
        page: ("lsof", "8"),
        asked: "Which process has this socket open? What is listening on a \
                TCP address? Show the open network connections of a running \
                program.",
    },
    Case {
        query: "get the time with nanosecond resolution",
        page: ("clock_gettime", "3"),
        asked: "How do I read a high precision clock? Measure elapsed time \
                more finely than seconds. Read a monotonic timer for timing \
                code.",
    },
    Case {
        query: "keep a process running after i log out",
        page: ("nohup", "1"),
        asked: "How do I stop a command dying when the terminal closes? Run \
                something that survives the shell exiting. Detach a long job \
                from my session.",
    },
    Case {
        query: "pull the human readable text out of a binary",
        page: ("strings", "1"),
        asked: "How do I see the words inside a compiled program? Extract \
                readable characters from an object file. What literals does \
                this executable contain?",
    },
    Case {
        query: "read a file as it is being written",
        page: ("tail", "1"),
        asked: "How do I watch a log grow in real time? Follow a file and \
                print new lines as they arrive. Keep showing the end of a \
                file that is still changing.",
    },
    Case {
        query: "turn a folder into a single file i can email",
        page: ("tar", "1"),
        asked: "How do I bundle a whole directory into one file? Package a \
                tree of files for sending somewhere else. Make one compressed \
                file out of many.",
    },
    Case {
        query: "walk the entries of a directory",
        page: ("readdir", "3"),
        asked: "How do I list what is inside a directory from C? Iterate over \
                the files in a folder programmatically. Step through a \
                directory stream one name at a time.",
    },
    Case {
        query: "what exit status should my program return",
        page: ("sysexits", "3"),
        asked: "Which code should a command return when it fails? Conventional \
                values for a program to exit with. What number means the \
                arguments were wrong?",
    },
];

/// The limit the server ships, and what the window is a multiple of.
#[cfg(have_onnx_model)]
const LIMIT: usize = manpage_index::query::DEFAULT_SEARCH_LIMIT;

#[cfg(have_onnx_model)]
fn run() -> anyhow::Result<()> {
    use manpage_embed::{BgeSmall, Embedder, VectorStore};
    use manpage_index::ManIndex;

    let dir = std::env::args()
        .nth(1)
        .unwrap_or_else(|| "target/manpage-rag".to_string());
    let dir = std::path::Path::new(&dir);
    let tokenizer = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("models/bge-small-en-v1.5/tokenizer.json");

    // The store is held directly rather than through `ManIndex`, because
    // `exact_hits` is not on the trait and LMDB refuses to open the same
    // environment twice in one process. The index is here only to resolve a
    // chunk id to the page it belongs to.
    let store = VectorStore::open(&dir.join("vectors"), BgeSmall::new(&tokenizer)?)?;
    let index = ManIndex::open(dir.join("index"))?;
    let embedder = BgeSmall::new(&tokenizer)?;
    let window = LIMIT * index.fusion().over_fetch;

    // The manual itself, for the target pages. Parsing one page is cheap; it
    // is the walk that costs, so it happens once.
    let parser = manpage_parser::ManParser::new();
    let roots = manpage_parser::man_roots(&[]);
    let groups = manpage_parser::resolve(manpage_parser::discover(&roots)).groups;
    eprintln!(
        "{} pages, {} trees, window {window} chunks",
        groups.len(),
        store.trees()?
    );

    // Calibration, before any of it is believed: the bars are read off
    // arroy's reported distance and the passage columns are scored by this
    // process's own encoder. Same model, different code path, and a silent
    // disagreement would invalidate every row below.
    for case in CASES.iter().take(3) {
        let question = embedder.embed_query(case.query)?;
        let hits = store.hits_with(
            case.query,
            window,
            None,
            &manpage_index::semantic::Confinement::default(),
        )?;
        let Some(top) = hits.first() else { continue };
        let Some(row) = index
            .chunks(std::slice::from_ref(&top.chunk_id))?
            .remove(&top.chunk_id)
        else {
            continue;
        };
        let Some(group) = find(&groups, &row.page_name, row.section.as_str()) else {
            continue;
        };
        let page = parser.parse_group(group)?;
        let texts: Vec<String> = manpage_embed::passages(&page)
            .into_iter()
            .filter(|passage| passage.chunk_id == top.chunk_id)
            .map(|passage| passage.text)
            .collect();
        if texts.is_empty() {
            continue;
        }
        let mine = embedder
            .embed_passages(&texts, &mut |_, _| {})?
            .iter()
            .map(|vector| cosine(&question, vector))
            .fold(f32::MIN, f32::max);
        eprintln!(
            "calibrate {}({}) rank 1: store {:.4}, recomputed {:.4}, delta {:+.4}",
            row.page_name,
            row.section,
            cosine_of(top.score),
            mine,
            mine - cosine_of(top.score)
        );
    }
    eprintln!();

    println!(
        "{:<38} {:>7} {:>7} {:>6} {:>7} {:>7} {:>7} {:>6} {:>7}",
        "query", "bar ann", "exact", "recall", "today", "asked", "oracle", "rank", "fetched"
    );
    // One more column, printed after the six: whether arroy returned the
    // target at all.
    let mut totals = Totals::default();
    for case in CASES {
        let question = embedder.embed_query(case.query)?;

        // The bar: the worst candidate the semantic half returns, and the
        // worst it *would* return with a perfect index. A passage that does
        // not beat these is not fetched, however well it scores alone.
        let approximate = store.hits_with(
            case.query,
            window,
            None,
            &manpage_index::semantic::Confinement::default(),
        )?;
        let exact = store.exact_hits(case.query, window)?;
        let bar_ann = approximate.last().map_or(0.0, |hit| cosine_of(hit.score));
        let bar_exact = exact.last().map_or(0.0, |hit| cosine_of(hit.score));
        let returned: std::collections::HashSet<&str> = approximate
            .iter()
            .map(|hit| hit.chunk_id.as_str())
            .collect();
        let recall = exact
            .iter()
            .filter(|hit| returned.contains(hit.chunk_id.as_str()))
            .count();

        // Today: every passage of the target page, best one wins. Found
        // rather than transcribed, so the number is the real one.
        let Some(group) = find(&groups, case.page.0, case.page.1) else {
            println!("{:<38} {:>7}", case.query, "no page");
            continue;
        };
        let page = parser.parse_group(group)?;
        let passages = manpage_embed::passages(&page);
        let texts: Vec<String> = passages.iter().map(|p| p.text.clone()).collect();
        let vectors = embedder.embed_passages(&texts, &mut |_, _| {})?;
        let (best, today) = vectors
            .iter()
            .enumerate()
            .map(|(at, vector)| (at, cosine(&question, vector)))
            .max_by(|left, right| left.1.total_cmp(&right.1))
            .unwrap_or((0, 0.0));

        // Where the page truly stands, among chunks: its rank in the exact
        // list, which is the one number that says whether this case is about
        // the vectors at all.
        let rank = exact
            .iter()
            .position(|hit| hit.chunk_id == passages[best].chunk_id)
            .map(|at| at + 1);
        // And whether arroy actually handed it over, which is a different
        // question from whether it belongs there.
        let fetched = returned.contains(passages[best].chunk_id.as_str());

        // The two expansions, appended to the passage that is already best.
        let asked_text = format!("{} {}", texts[best], case.asked);
        let oracle_text = format!("{} {}", texts[best], case.query);
        let expanded = embedder.embed_passages(&[asked_text, oracle_text], &mut |_, _| {})?;
        let asked = cosine(&question, &expanded[0]);
        let oracle = cosine(&question, &expanded[1]);

        totals.count += 1;
        totals.recall += recall;
        totals.in_exact += usize::from(rank.is_some());
        totals.fetched += usize::from(fetched);
        totals.asked += usize::from(asked > bar_exact);
        totals.oracle += usize::from(oracle > bar_exact);

        let clipped: String = case.query.chars().take(37).collect();
        let rank = rank.map_or_else(|| format!(">{window}"), |at| at.to_string());
        println!(
            "{clipped:<38} {bar_ann:>7.4} {bar_exact:>7.4} {:>6} {today:>7.4} {asked:>7.4} \
             {oracle:>7.4} {rank:>6} {:>7}",
            format!("{recall}/{window}"),
            if fetched { "yes" } else { "no" }
        );
    }

    let cases = totals.count.max(1);
    println!(
        "\narroy returns {:.0}% of the true window on average",
        100.0 * totals.recall as f32 / (cases * window) as f32
    );
    println!(
        "{} of {cases} targets are inside the *exact* window today, before any expansion",
        totals.in_exact
    );
    println!(
        "{} of {cases} were actually returned by arroy",
        totals.fetched
    );
    println!(
        "against the exact bar, asked clears it in {} and oracle in {}",
        totals.asked, totals.oracle
    );
    println!("(clearing it means fetched, not returned: fusion and the prior still rank it)");
    Ok(())
}

#[cfg(have_onnx_model)]
#[derive(Default)]
struct Totals {
    count: usize,
    recall: usize,
    in_exact: usize,
    fetched: usize,
    asked: usize,
    oracle: usize,
}

#[cfg(have_onnx_model)]
fn find<'a>(
    groups: &'a [manpage_parser::PageGroup],
    name: &str,
    section: &str,
) -> Option<&'a manpage_parser::PageGroup> {
    groups.iter().find(|group| {
        group
            .names
            .iter()
            .any(|(page, group_section)| page == name && group_section.as_str() == section)
    })
}

/// arroy's `Cosine` reports `(1 - cos) / 2`, and a `SemanticHit` score is its
/// negation, so a score comes back to a cosine as `1 + 2s`.
#[cfg(have_onnx_model)]
fn cosine_of(score: f32) -> f32 {
    1.0 + 2.0 * score
}

#[cfg(have_onnx_model)]
fn cosine(a: &[f32], b: &[f32]) -> f32 {
    let dot: f32 = a.iter().zip(b).map(|(x, y)| x * y).sum();
    let left: f32 = a.iter().map(|x| x * x).sum::<f32>().sqrt();
    let right: f32 = b.iter().map(|x| x * x).sum::<f32>().sqrt();
    dot / (left * right).max(f32::EPSILON)
}
