//! Build the hybrid index over this host's manual pages.
//!
//! ```text
//! # How many passages the corpus comes to, without embedding any of them.
//! cargo run --release -p manpage-embed --example index -- --count
//!
//! # The real thing.
//! cargo run --release -p manpage-embed --example index --features metal -- /tmp/manpage-rag
//!
//! # Re-embed everything already indexed, changed or not. DESIGN.md §34
//! # times this; §33 times the incremental pass beside it.
//! cargo run --release -p manpage-embed --example index --features metal -- \
//!     /tmp/manpage-rag --force
//!
//! # Just one environment, for a tree that was registered a moment ago.
//! cargo run --release -p manpage-embed --example index --features metal -- \
//!     /tmp/manpage-rag --scope host-b
//! ```

use std::time::Instant;

#[cfg(have_onnx_model)]
use manpage_index::query::ReindexRequest;

fn main() -> anyhow::Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.first().is_some_and(|a| a == "--count") {
        return count();
    }
    if args.first().is_some_and(|a| a == "--trees") {
        // Rebuild the trees over the vectors already stored, at a chosen
        // count. No encoder, no re-embed: recall bought at build time
        // instead of at query time (DESIGN.md §3.7.12).
        return rebuild_trees(
            args.get(1).map_or("target/manpage-rag", String::as_str),
            args.get(2).and_then(|n| n.parse().ok()).unwrap_or(110),
        );
    }
    if args.first().is_some_and(|a| a == "--query") {
        return query(
            args.get(1).map_or("target/manpage-rag", String::as_str),
            &args[2..],
        );
    }

    // Environments are persisted state, and registering one is the only
    // way to reach a manual tree that is on no `manpath` — a host's pages
    // copied to `/tmp/that-host/man` over ssh, say (DESIGN.md §10.5).
    // Until the MCP server exists this is where that lives, because
    // otherwise the mechanism is unreachable outside the tests.
    if args.first().is_some_and(|a| a == "--register") {
        let (Some(name), Some(root)) = (args.get(1), args.get(2)) else {
            eprintln!("usage: --register <name> <root>... [--in <dir>]");
            return Ok(());
        };
        let roots: Vec<std::path::PathBuf> = args[2..]
            .iter()
            .take_while(|arg| !arg.starts_with("--"))
            .map(Into::into)
            .collect();
        let _ = root;
        return register(index_dir(&args), name, roots);
    }
    if args.first().is_some_and(|a| a == "--forget") {
        let Some(name) = args.get(1) else {
            eprintln!("usage: --forget <name> [--in <dir>]");
            return Ok(());
        };
        return forget(index_dir(&args), name);
    }
    if args.first().is_some_and(|a| a == "--environments") {
        return environments(index_dir(&args));
    }

    let scope = args
        .iter()
        .position(|arg| arg == "--scope")
        .and_then(|at| args.get(at + 1))
        .map(String::as_str);
    build(
        args.first()
            .filter(|arg| !arg.starts_with("--"))
            .map_or("target/manpage-rag", String::as_str),
        scope,
        args.iter().any(|arg| arg == "--force"),
    )
}

/// The index directory, from `--in <dir>` or the default.
///
/// A flag rather than a positional, because the environment subcommands
/// already take names and roots positionally and a bare path among them
/// would be ambiguous.
fn index_dir(args: &[String]) -> String {
    args.iter()
        .position(|arg| arg == "--in")
        .and_then(|at| args.get(at + 1))
        .cloned()
        .unwrap_or_else(|| "target/manpage-rag".to_string())
}

fn open_meta_only(dir: &str) -> anyhow::Result<manpage_index::ManIndex> {
    Ok(manpage_index::ManIndex::open(
        std::path::Path::new(dir).join("index"),
    )?)
}

fn register(dir: String, name: &str, roots: Vec<std::path::PathBuf>) -> anyhow::Result<()> {
    let mut index = open_meta_only(&dir)?;
    index.register_environment(name, roots.clone())?;
    println!("registered {name} over {roots:?}");
    println!("it claims nothing until the next reindex walks those roots");
    Ok(())
}

fn forget(dir: String, name: &str) -> anyhow::Result<()> {
    let mut index = open_meta_only(&dir)?;
    if index.forget_environment(name)? {
        println!("forgot {name}; its pages stay indexed until the next reindex");
    } else {
        println!("no environment named {name}");
    }
    Ok(())
}

fn environments(dir: String) -> anyhow::Result<()> {
    let index = open_meta_only(&dir)?;
    for env in index.environments()? {
        println!(
            "{:<24} {:?} extends {:?} trusted {} roots {}",
            env.name,
            env.origin,
            env.extends,
            env.trusted,
            env.roots.len()
        );
    }
    Ok(())
}

/// Passage statistics, parse-only: the cost of the embedding job before
/// paying it.
fn count() -> anyhow::Result<()> {
    let roots = manpage_parser::man_roots(&[]);
    let groups = manpage_parser::resolve(manpage_parser::discover(&roots)).groups;
    let parser = manpage_parser::ManParser::new().with_include_roots(roots);

    let started = Instant::now();
    let mut passages = 0usize;
    let mut bytes = 0usize;
    let mut longest = 0usize;
    let mut pages = 0usize;
    let mut from_flags = 0usize;
    for group in &groups {
        let Ok(page) = parser.parse_group(group) else {
            continue;
        };
        pages += 1;
        let flag_passages: usize = page
            .chunks
            .iter()
            .map(|chunk| chunk.flag_entries.len())
            .sum();
        from_flags += flag_passages;
        for passage in manpage_embed::passages(&page) {
            passages += 1;
            bytes += passage.text.len();
            longest = longest.max(passage.text.len());
        }
    }
    println!("{pages} pages in {:?}", started.elapsed());
    println!("passages      {passages}");
    println!("  from flags  {from_flags}");
    println!("  windows     {}", passages - from_flags);
    println!("mean length   {} chars", bytes / passages.max(1));
    println!("longest       {longest} chars");
    println!(
        "vectors       {:.0} MiB at 384 f32",
        (passages * 384 * 4) as f64 / 1048576.0
    );
    Ok(())
}

#[cfg(not(have_onnx_model))]
fn rebuild_trees(_dir: &str, _trees: usize) -> anyhow::Result<()> {
    eprintln!("no model: see crates/manpage-embed/models/README.md");
    Ok(())
}

#[cfg(have_onnx_model)]
fn rebuild_trees(dir: &str, trees: usize) -> anyhow::Result<()> {
    use manpage_embed::{BgeSmall, VectorStore};
    use manpage_index::semantic::SemanticIndex;

    let dir = std::path::Path::new(dir);
    let tokenizer = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("models/bge-small-en-v1.5/tokenizer.json");
    let mut store =
        VectorStore::open(&dir.join("vectors"), BgeSmall::new(&tokenizer)?)?.with_tree_count(trees);
    println!("{} vectors, {} trees", store.len(), store.trees()?);
    let started = Instant::now();
    store.rebuild_trees()?;
    println!(
        "{trees} trees asked, {} built, in {:?}",
        store.trees()?,
        started.elapsed()
    );
    Ok(())
}

#[cfg(not(have_onnx_model))]
fn query(_dir: &str, _extra: &[String]) -> anyhow::Result<()> {
    eprintln!("no model: see crates/manpage-embed/models/README.md");
    Ok(())
}

/// Run the sample queries against an index that is already built.
///
/// Separate from [`build`] because the ranking questions worth asking of a
/// 24,000-page corpus are asked repeatedly, and rebuilding it to ask one takes
/// an hour and three quarters.
#[cfg(have_onnx_model)]
fn query(dir: &str, extra: &[String]) -> anyhow::Result<()> {
    use manpage_embed::{BgeSmall, VectorStore};
    use manpage_index::ManIndex;

    let dir = std::path::Path::new(dir);
    let tokenizer = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("models/bge-small-en-v1.5/tokenizer.json");
    let embedder = BgeSmall::new(&tokenizer)?;
    let store = VectorStore::open(&dir.join("vectors"), embedder)?;
    let index = ManIndex::open(dir.join("index"))?.with_semantic(Box::new(store));

    let stats = index.stats()?;
    println!(
        "pages {} chunks {} flag entries {} environments {} claims {} \
         confined lexically {} model {:?}",
        stats.pages,
        stats.chunks,
        stats.flag_entries,
        stats.environments,
        stats.claims,
        stats.confines_lexically,
        stats.embedding_model
    );

    // `--fusion 0.8/1.0` overrides the lexical/semantic weights, so a bare
    // name can be checked against a weight change without a rebuild. The
    // labelled set has no bare-name cases (its one-word entries are all
    // flags, which never reach the embedder), so a weight chosen on the set
    // has to be sanity-checked by hand here.
    let mut index = index;
    let mut limit = manpage_index::query::DEFAULT_SEARCH_LIMIT;
    let mut lists = false;
    let mut environment: Option<String> = None;
    let mut rest: Vec<&str> = Vec::new();
    let mut extra = extra.iter();
    while let Some(arg) = extra.next() {
        if arg == "--fusion" {
            let spec = extra.next().map(String::as_str).unwrap_or_default();
            let (lexical, semantic) = spec.split_once('/').unwrap_or(("1.0", "1.0"));
            let fusion = manpage_index::rrf::Fusion {
                lexical_weight: lexical.parse().unwrap_or(1.0),
                semantic_weight: semantic.parse().unwrap_or(1.0),
                ..index.fusion()
            };
            eprintln!(
                "fusion lexical {} semantic {}",
                fusion.lexical_weight, fusion.semantic_weight
            );
            index.set_fusion(fusion);
        } else if arg == "--limit" {
            // Raising the limit also widens the over-fetch window, which is
            // how to tell a page the ranking demoted from one the retrievers
            // never fetched at all.
            limit = extra.next().and_then(|n| n.parse().ok()).unwrap_or(limit);
        } else if arg == "--bonus" {
            // The bare-name queries are the labelled set's blind spot
            // (§3.7.4), and the best-rank bonus is the knob most likely to
            // disturb them: it pays a page for a rank one retriever gave it,
            // and a bare name is exactly where the two retrievers disagree.
            let value = extra
                .next()
                .and_then(|spec| spec.parse().ok())
                .unwrap_or(0.0);
            eprintln!("best bonus {value}");
            index.set_fusion(manpage_index::rrf::Fusion {
                best_bonus: value,
                ..index.fusion()
            });
        } else if arg == "--lists" {
            lists = true;
        } else if arg == "--env" {
            environment = extra.next().map(ToString::to_string);
            eprintln!("environment {environment:?}");
        } else if arg == "--cited" {
            let value = extra
                .next()
                .and_then(|spec| spec.parse().ok())
                .unwrap_or(0.0);
            eprintln!("prior importance {value}");
            index.set_prior(manpage_index::prior::Prior {
                importance: value,
                ..index.prior()
            });
        } else if arg == "--qualified" {
            let value = extra
                .next()
                .and_then(|spec| spec.parse().ok())
                .unwrap_or(1.0);
            eprintln!("prior qualified {value}");
            index.set_prior(manpage_index::prior::Prior {
                qualified: value,
                ..index.prior()
            });
        } else {
            rest.push(arg);
        }
    }

    let queries: &[&str] = if rest.is_empty() { SAMPLES } else { &rest };
    if lists {
        return dump_lists(&index, queries, limit);
    }
    run_queries_in(&index, queries, limit, environment.as_deref())
}

/// Print the semantic list as the store returns it: score, page, chunk.
///
/// The one view neither the eval harness nor `run_queries` gives, and the
/// one that says whether a page is missing because it matched badly or
/// because it was crowded out by pages that matched the same.
#[cfg(have_onnx_model)]
fn dump_lists(
    index: &manpage_index::ManIndex,
    queries: &[&str],
    limit: usize,
) -> anyhow::Result<()> {
    use manpage_index::query::SearchRequest;

    let want = limit * index.fusion().over_fetch;

    for query in queries {
        let hits = index.semantic_search(query, want)?;
        let ids: Vec<String> = hits.iter().map(|hit| hit.chunk_id.clone()).collect();
        let rows = index.chunks(&ids)?;
        let mut pages: Vec<String> = Vec::new();
        println!(
            "\n=== {query:?}  semantic list, {} of {want} asked",
            hits.len()
        );
        for (rank, hit) in hits.iter().enumerate() {
            let Some(row) = rows.get(&hit.chunk_id) else {
                continue;
            };
            let page = format!("{}({})", row.page_name, row.section);
            if !pages.contains(&page) {
                pages.push(page.clone());
            }
            if rank < 12 {
                println!(
                    "  {:>3}  {:.4}  {page}  {}",
                    rank + 1,
                    -hit.score,
                    row.heading
                );
            }
        }
        println!("  … {} distinct pages in {} hits", pages.len(), hits.len());

        let lexical = index.lexical_search(&SearchRequest::new(*query).with_limit(limit))?;
        let ids: Vec<String> = lexical.iter().map(|hit| hit.chunk_id.clone()).collect();
        let rows = index.chunks(&ids)?;
        let mut pages: Vec<String> = Vec::new();
        println!("--- lexical list, {} hits", lexical.len());
        for (rank, hit) in lexical.iter().enumerate() {
            let Some(row) = rows.get(&hit.chunk_id) else {
                continue;
            };
            let page = format!("{}({})", row.page_name, row.section);
            if !pages.contains(&page) {
                pages.push(page.clone());
            }
            if rank < 8 {
                println!(
                    "  {:>3}  {:.4}  {page}  {}",
                    rank + 1,
                    hit.score,
                    row.heading
                );
            }
        }
        println!("  … {} distinct pages", pages.len());
    }
    Ok(())
}

#[cfg(not(have_onnx_model))]
fn build(_dir: &str, _scope: Option<&str>, _force: bool) -> anyhow::Result<()> {
    eprintln!("no model: see crates/manpage-embed/models/README.md");
    Ok(())
}

#[cfg(have_onnx_model)]
/// Build or refresh the index.
///
/// `scope` confines the pass to one environment's search path, which is
/// what makes a tree registered a moment ago cheap to index: the point of
/// `--register` is unreachable without it, since the alternative is walking
/// every root on the manpath to prove nothing on them moved.
fn build(dir: &str, scope: Option<&str>, force: bool) -> anyhow::Result<()> {
    use manpage_embed::{BgeSmall, Embedder, VectorStore};
    use manpage_index::ManIndex;

    let dir = std::path::Path::new(dir);
    let tokenizer = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("models/bge-small-en-v1.5/tokenizer.json");
    let embedder = BgeSmall::new(&tokenizer)?;
    eprintln!("model {}", embedder.model_id());

    let store = VectorStore::open(&dir.join("vectors"), embedder)?;
    let mut index = ManIndex::open(dir.join("index"))?.with_semantic(Box::new(store));

    let started = Instant::now();
    let request = match scope {
        Some(name) => ReindexRequest::new().in_environment(name),
        None => ReindexRequest::new(),
    }
    .forced(force);
    let report = index.reindex(
        &request,
        &mut |tick| {
            let elapsed = started.elapsed().as_secs_f64();
            match tick.total {
                Some(total) => {
                    eprintln!(
                        "  {} {}/{total}  {elapsed:.0}s",
                        tick.phase.label(),
                        tick.done
                    )
                }
                None => eprintln!("  {} {}  {elapsed:.0}s", tick.phase.label(), tick.done),
            }
        },
        &manpage_index::cancel::Cancel::none(),
    )?;
    println!("\n=== reindex in {:?}", started.elapsed());
    println!(
        "scope {} indexed {} updated {} skipped {} folded {} shadowed {} \
         removed {} dropped {} failed {}",
        report.scope.as_deref().unwrap_or("(every root)"),
        report.indexed,
        report.updated,
        report.skipped,
        report.folded,
        report.shadowed,
        report.removed,
        report.dropped,
        report.failed
    );
    if let Some(check) = report.semantic_recall {
        println!(
            "semantic recall {:.1}% mean, {:.1}% worst, over {} probes at {}",
            check.mean * 100.0,
            check.worst * 100.0,
            check.probes,
            check.window
        );
    }
    let stats = index.stats()?;
    println!(
        "pages {} chunks {} flag entries {} environments {} claims {} \
         confined lexically {} model {:?}",
        stats.pages,
        stats.chunks,
        stats.flag_entries,
        stats.environments,
        stats.claims,
        stats.confines_lexically,
        stats.embedding_model
    );

    run_queries(&index, SAMPLES, manpage_index::query::DEFAULT_SEARCH_LIMIT)
}

/// Queries worth asking of a real corpus, and why each one is here.
#[cfg(have_onnx_model)]
const SAMPLES: &[&str] = &[
    // Intent with none of the page's own words in it: curl spells this
    // `--limit-rate`, rsync `--bwlimit`, and neither says "throttle".
    "throttle bandwidth during transfer",
    "set file permissions recursively",
    "extract archive strip leading directories",
    // A token, not a sentence. The lexical half must own this one outright.
    "--strip-components",
    "what does exit status 2 mean",
    "watch a file for changes",
    "generate an ssh key",
];

#[cfg(have_onnx_model)]
fn run_queries(
    index: &manpage_index::ManIndex,
    queries: &[&str],
    limit: usize,
) -> anyhow::Result<()> {
    run_queries_in(index, queries, limit, None)
}

#[cfg(have_onnx_model)]
fn run_queries_in(
    index: &manpage_index::ManIndex,
    queries: &[&str],
    limit: usize,
    environment: Option<&str>,
) -> anyhow::Result<()> {
    use manpage_index::query::SearchRequest;

    for query in queries {
        let started = Instant::now();
        let mut request = SearchRequest::new(*query).with_limit(limit);
        request.environment = environment.map(str::to_string);
        let hits = index.search(&request)?;
        println!(
            "\n=== {query:?}  ({:?}, {} hits)",
            started.elapsed(),
            hits.len()
        );
        for hit in hits {
            println!(
                "  {:.4}  {}({})  {}",
                hit.score, hit.page_name, hit.section, hit.heading
            );
            println!("          {}", hit.snippet.replace('\n', " "));
        }
    }
    Ok(())
}
