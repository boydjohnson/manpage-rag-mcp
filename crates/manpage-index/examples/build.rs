//! Build an index over this host's manual pages, then query it.
//!
//! ```text
//! cargo run --release -p manpage-index --example build -- /tmp/manpage-index
//! # Rewrite every page's documents, changed or not. The lexical half of
//! # what DESIGN.md §34 added to `manpage-embed`'s example, which is the only
//! # way to reach the force path without an encoder beside it.
//! cargo run --release -p manpage-index --example build -- /tmp/manpage-index --force
//! cargo run --release -p manpage-index --example build -- /tmp/manpage-index --query "throttle bandwidth"
//! cargo run --release -p manpage-index --example build -- /tmp/manpage-index --flag tar:--strip-components
//! ```
//!
//! With no `--query` or `--flag` it reindexes and runs a sample of queries, so
//! retrieval quality can be eyeballed against the real corpus.

use std::path::PathBuf;
use std::time::Instant;

use manpage_index::ManIndex;
use manpage_index::query::{FlagRequest, ReindexRequest, SearchRequest, SectionRequest};

const SAMPLES: &[&str] = &[
    "throttle bandwidth during transfer",
    "epoll edge triggered",
    "extract archive strip leading directories",
    "--strip-components",
    "set file permissions recursively",
    "what does exit status 2 mean",
    "schedule a command to run later",
    "O_CLOEXEC",
];

fn main() -> anyhow::Result<()> {
    let mut args = std::env::args().skip(1);
    let dir = args
        .next()
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("target/manpage-index"));

    let mut query = None;
    let mut flag = None;
    let mut section = None;
    let mut evaluate = false;
    let mut force = false;
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--query" => query = args.next(),
            "--flag" => flag = args.next(),
            "--section" => section = args.next(),
            "--eval" => evaluate = true,
            "--force" => force = true,
            other => anyhow::bail!("unknown argument {other}"),
        }
    }

    let mut index = ManIndex::open(&dir)?;

    if evaluate {
        return show_eval(&index);
    }

    if query.is_none() && flag.is_none() && section.is_none() {
        build(&mut index, force)?;
    }

    if let Some(query) = query {
        show_search(&index, &query)?;
    } else if let Some(spec) = flag {
        let (page, wanted) = spec
            .split_once(':')
            .ok_or_else(|| anyhow::anyhow!("--flag expects page:flag, e.g. tar:--format"))?;
        show_flag(&index, page, wanted)?;
    } else if let Some(name) = section {
        show_section(&index, &name)?;
    } else {
        for sample in SAMPLES {
            show_search(&index, sample)?;
        }
    }
    Ok(())
}

fn build(index: &mut ManIndex, force: bool) -> anyhow::Result<()> {
    eprintln!("indexing into {}", index.directory().display());
    let started = Instant::now();
    let report = index.reindex(
        &ReindexRequest::new().forced(force),
        &mut |tick| {
            // The pass decides how often to report now, so this prints what it
            // is given rather than striding again on top of it.
            match tick.total {
                Some(total) => eprintln!("  {} {}/{total}", tick.phase.label(), tick.done),
                None => eprintln!("  {} {}", tick.phase.label(), tick.done),
            }
        },
        &manpage_index::cancel::Cancel::none(),
    )?;
    println!("\n=== reindex in {:?}", started.elapsed());
    println!(
        "indexed {} updated {} skipped {} shadowed {} removed {} failed {}",
        report.indexed,
        report.updated,
        report.skipped,
        report.shadowed,
        report.removed,
        report.failed
    );

    let stats = index.stats()?;
    println!(
        "pages {} chunks {} flag entries {} see-also edges {}",
        stats.pages, stats.chunks, stats.flag_entries, stats.see_also_edges
    );
    println!("top sections:");
    for (section, count) in stats.per_section.iter().take(8) {
        println!("  {section:<6} {count:>6}");
    }
    println!("on disk: {}", disk_usage(index.directory()));
    Ok(())
}

fn show_search(index: &ManIndex, query: &str) -> anyhow::Result<()> {
    let started = Instant::now();
    let hits = index.search(&SearchRequest::new(query))?;
    println!(
        "\n=== {query:?}  ({:?}, {} hits)",
        started.elapsed(),
        hits.len()
    );
    for hit in &hits {
        println!(
            "  {:>6.4}  {}({})  {}",
            hit.score, hit.page_name, hit.section, hit.heading
        );
        println!("          {}", hit.snippet);
    }
    Ok(())
}

fn show_flag(index: &ManIndex, page: &str, flag: &str) -> anyhow::Result<()> {
    let started = Instant::now();
    let response = index.lookup_flag(&FlagRequest::new(page, flag))?;
    println!(
        "\n=== {page} {flag}  ({:?}, page_found={})",
        started.elapsed(),
        response.page_found
    );
    for found in response.exact.iter().chain(&response.near) {
        println!("  [{}] {}", found.flags.join(" "), found.term);
        println!("      {}", first_line(&found.body));
    }
    if response.exact.is_empty() && !response.near.is_empty() {
        println!("  (no exact match; the above are near matches)");
    }
    Ok(())
}

fn show_section(index: &ManIndex, name: &str) -> anyhow::Result<()> {
    let Some(response) = index.get_section(&SectionRequest::new(name))? else {
        println!("{name}: not indexed");
        return Ok(());
    };
    println!(
        "\n=== {}({})  {:?}",
        response.page_name, response.section, response.summary
    );
    println!("headings: {}", response.available_headings.join(", "));
    for section in &response.sections {
        println!("-- {} (truncated={})", section.heading, section.truncated);
        println!("{}", section.body);
    }
    println!(
        "see also: {}",
        response
            .see_also
            .iter()
            .take(8)
            .map(|reference| format!(
                "{}({}){}",
                reference.target_name,
                reference.target_section,
                if reference.exists_locally { "" } else { "*" }
            ))
            .collect::<Vec<_>>()
            .join(", ")
    );
    Ok(())
}

fn first_line(text: &str) -> String {
    text.lines()
        .find(|line| !line.trim().is_empty())
        .unwrap_or("")
        .chars()
        .take(100)
        .collect()
}

fn disk_usage(dir: &std::path::Path) -> String {
    fn walk(dir: &std::path::Path) -> u64 {
        let Ok(entries) = std::fs::read_dir(dir) else {
            return 0;
        };
        entries
            .filter_map(Result::ok)
            .map(|entry| match entry.file_type() {
                Ok(kind) if kind.is_dir() => walk(&entry.path()),
                Ok(_) => entry.metadata().map(|meta| meta.len()).unwrap_or(0),
                Err(_) => 0,
            })
            .sum()
    }
    format!("{:.1} MiB", walk(dir) as f64 / (1024.0 * 1024.0))
}

/// Score the labelled set against the lexical half alone.
///
/// Here as well as in `manpage-embed` because this one needs no model, so it runs
/// on any checkout and answers "did a change to the lexical side help?"
/// without an hour of embedding in the way.
fn show_eval(index: &ManIndex) -> anyhow::Result<()> {
    use manpage_index::eval;
    use manpage_index::query::DEFAULT_SEARCH_LIMIT;

    let cases = eval::cases();
    let report = eval::score(index, &cases, DEFAULT_SEARCH_LIMIT)?;
    let stats = index.stats()?;
    println!(
        "{} pages, {} chunks; {} cases, {} scored, {} skipped",
        stats.pages,
        stats.chunks,
        cases.len(),
        report.scored,
        report.skipped
    );
    println!(
        "recall@{} {:.1}%  MRR {:.3}",
        report.limit,
        report.recall() * 100.0,
        report.mrr
    );
    for miss in report.misses() {
        println!(
            "  x  {}   (top was {})",
            miss.intent,
            miss.top.as_deref().unwrap_or("nothing")
        );
    }
    Ok(())
}
