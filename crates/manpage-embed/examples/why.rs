//! Why did *this* query miss? The same three answers, for a query not in the set.
//!
//! `probe` asks this of the labelled set's own misses. The set contains no
//! pure-synonym query — DESIGN.md §11.6's caller found that by writing one —
//! so this takes the query on the command line instead, and reports where
//! the target page sits in each of the four places it could be lost:
//!
//! 1. **the vectors** — `exact` is an exhaustive cosine scan of every
//!    vector. If the target is not here, no search or fusion change can
//!    recover it: the embedding simply does not put the question near the
//!    passage, and this is the vocabulary gap.
//! 2. **the trees** — `ann` is what arroy actually returns for the same
//!    window. The gap between `exact` and `ann` is recall lost to the
//!    approximate index.
//! 3. **the other half** — `lex` is the same query through a
//!    lexical-only index. It says whether BM25 was ever going to help.
//! 4. **the window** — `final` is what `search` returns: RRF over both
//!    halves, cut to `limit`, reordered by the page prior. A target in
//!    `ann` but not `final` was retrieved and then dropped; the prior
//!    lives inside `search`, so this column cannot separate the two, and
//!    `--priors off` is the experiment that does.
//!
//! Each column is the target's best rank, or `-` when it is absent. The
//! first three are read over the whole over-fetch window, so a rank there
//! above `limit` is a chunk the fused answer could still have used.
//!
//! ```text
//! cargo run --release -p manpage-embed --example why --no-default-features \
//!     --features metal -- DIR TARGET "the query" ["another query"...]
//! ```

#[cfg(not(have_onnx_model))]
fn main() {
    eprintln!("no model: see crates/manpage-embed/models/README.md");
}

#[cfg(have_onnx_model)]
fn main() -> anyhow::Result<()> {
    use manpage_embed::{BgeSmall, VectorStore};
    use manpage_index::ManIndex;
    use manpage_index::query::SearchRequest;
    use manpage_index::semantic::SemanticIndex as _;

    let mut args: Vec<String> = std::env::args().skip(1).collect();
    // `--show N`: also print the semantic half's own top N, with page names.
    // A rank alone says the target was beaten; this says by what, which is
    // the difference between a weak embedding and a crowded one.
    let mut show = 0usize;
    // `--sections 2,3`: what the caller's one filter actually does. It
    // reaches the lexical retriever only (lexical.rs:338), so this is how to
    // see whether narrowing helps a prose query or hurts it.
    let mut sections: Vec<manpage_index::query::SectionFilter> = Vec::new();
    if let Some(at) = args.iter().position(|arg| arg == "--sections") {
        let raw = args.get(at + 1).cloned().unwrap_or_default();
        sections = raw
            .split(',')
            .filter(|part| !part.trim().is_empty())
            .map(|part| part.trim().parse())
            .collect::<std::result::Result<Vec<_>, _>>()?;
        args.drain(at..=at + 1);
    }
    if let Some(at) = args.iter().position(|arg| arg == "--show") {
        show = args
            .get(at + 1)
            .and_then(|n| n.parse().ok())
            .unwrap_or_else(|| {
                eprintln!("--show needs a count");
                std::process::exit(2);
            });
        args.drain(at..=at + 1);
    }
    // `--headings NAME,DESCRIPTION`: the caller's other filter, which sits
    // beside the section one in the lexical retriever and reaches the
    // semantic half no more than it does.
    let mut headings: Vec<String> = Vec::new();
    if let Some(at) = args.iter().position(|arg| arg == "--headings") {
        headings = args
            .get(at + 1)
            .cloned()
            .unwrap_or_default()
            .split(',')
            .filter(|part| !part.trim().is_empty())
            .map(|part| part.trim().to_string())
            .collect();
        args.drain(at..=at + 1);
    }
    let (dir, target, queries) = match args.split_first() {
        Some((dir, rest)) if rest.len() >= 2 => (dir.clone(), rest[0].clone(), rest[1..].to_vec()),
        _ => {
            eprintln!("usage: why DIR TARGET_PAGE \"query\" [\"query\"...]");
            std::process::exit(2);
        }
    };
    let dir = std::path::Path::new(&dir);
    let tokenizer = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("models/bge-small-en-v1.5/tokenizer.json");

    // One store, shared. `ManIndex` takes ownership of the retriever it
    // searches with, and the raw retriever has to stay reachable to be asked
    // directly — but LMDB refuses a second open of one environment in a
    // single process, so the two views have to be the same store behind an
    // `Arc`. `Shared` exists only to put `SemanticIndex` on that `Arc`,
    // which the orphan rule will not let this example do otherwise.
    let raw = std::sync::Arc::new(VectorStore::open(
        &dir.join("vectors"),
        BgeSmall::new(&tokenizer)?,
    )?);
    let index = ManIndex::open(dir.join("index"))?
        .with_semantic(Box::new(Shared(std::sync::Arc::clone(&raw))));
    // The same index without the semantic half, to say what BM25 alone sees.
    let lexical = ManIndex::open(dir.join("index"))?;

    // The confinement the index will apply, in the spellings a retriever
    // compares by equality: exact section names and canonical headings.
    let section_names: Vec<String> = sections
        .iter()
        .map(|filter| match filter {
            manpage_index::query::SectionFilter::Exact(section) => section.as_str().to_string(),
            // A bare group cannot be expanded without the index's own list
            // of sections, and this is a diagnostic: say so rather than
            // confine to something that is not what was asked.
            manpage_index::query::SectionFilter::Group(group) => group.to_string(),
        })
        .collect();
    let heading_names: Vec<String> = headings
        .iter()
        .map(|heading| manpage_parser::headings::canonicalize_query(heading))
        .filter(|heading| !heading.is_empty())
        .collect();

    let limit = 6usize;
    let window = limit * index.fusion().over_fetch;
    // Big enough to order the whole corpus: `exact_hits` scans every vector
    // regardless, so asking for all of them costs only the larger heap.
    let corpus = usize::try_from(raw.len()).unwrap_or(usize::MAX);
    // How wide to read the fused and lexical lists. `MANPAGE_RAG_DEEP` so a
    // target that is absent from the window can still be located: "absent"
    // and "rank 900" call for different fixes.
    let depth = std::env::var("MANPAGE_RAG_DEEP")
        .ok()
        .and_then(|value| value.parse().ok())
        .unwrap_or(window);

    // Which chunks belong to the target page, so a rank can be read off any
    // list of chunk ids without asking the index again per row.
    let mine = index.chunk_ids_of_page(&target)?;
    if mine.is_empty() {
        eprintln!("no page named {target} in this index");
        std::process::exit(1);
    }
    println!(
        "target {target}: {} chunks, window {window}, limit {limit}\n",
        mine.len()
    );
    let rank_of = |ids: &[String]| -> String {
        ids.iter()
            .position(|id| mine.contains(id))
            .map(|at| (at + 1).to_string())
            .unwrap_or_else(|| "-".to_string())
    };

    println!(
        "{:>5} {:>5} {:>5} {:>6} {:>5}   {:<52} top hit",
        "exact", "ann", "lex", "fused", "final", "query"
    );
    for query in &queries {
        // The whole ordering, not just the window: a target outside the
        // window has a rank and a score there too, and "absent" is the one
        // answer that cannot distinguish a near miss from a model that
        // never had the passage anywhere near the question.
        // The same confinement `search` will use, so `ann` and `final` are
        // asked the same question. `exact` stays unconfined: it is the
        // denominator, and what it answers is "where is this page in the
        // whole corpus", which a filter would change the meaning of.
        let confinement = manpage_index::semantic::Confinement::default()
            .with_sections(&section_names)
            .with_headings(&heading_names);
        let whole = raw.exact_hits(query, corpus)?;
        let exact: Vec<String> = whole.iter().map(|hit| hit.chunk_id.clone()).collect();
        let deep = whole
            .iter()
            .position(|hit| mine.contains(&hit.chunk_id))
            .map(|at| (at + 1, whole[at].score, whole[at].chunk_id.clone()));
        let ceiling = whole.first().map(|hit| hit.score).unwrap_or(0.0);
        let ann: Vec<String> = raw
            .hits_with(query, window, None, &confinement)?
            .into_iter()
            .map(|hit| hit.chunk_id)
            .collect();
        let mut request = SearchRequest::new(query);
        request.limit = Some(limit);
        request.sections = sections.clone();
        request.headings = headings.clone();
        let hits = index.search(&request)?;
        let fused: Vec<String> = hits.iter().map(|hit| hit.chunk_id.clone()).collect();
        let first = hits
            .first()
            .map(|hit| format!("{}({})", hit.page_name, hit.section))
            .unwrap_or_else(|| "(none)".to_string());
        let outside = hits
            .iter()
            .filter(|hit| {
                !sections.is_empty() && !sections.iter().any(|want| want.matches(&hit.section))
            })
            .count();
        let mut wide = SearchRequest::new(query);
        wide.limit = Some(depth);
        wide.sections = sections.clone();
        wide.headings = headings.clone();
        let lex: Vec<String> = lexical
            .search(&wide)?
            .into_iter()
            .map(|hit| hit.chunk_id)
            .collect();
        // The fused list at the window's full width, not the caller's six.
        // "Absent from the top six" cannot tell a target fusion ranked 40th
        // from one fusion dropped, and only the first is reachable by
        // re-ranking what is already there.
        let deep_fused: Vec<String> = index
            .search(&wide)?
            .into_iter()
            .map(|hit| hit.chunk_id)
            .collect();
        // How much the lexical half gave up to produce that `lex` column.
        // A relaxed pass required one word of the query instead of two
        // thirds, so its rank 1 can be a chunk sharing a single common noun
        // with the question.
        let relaxed = lexical.lexical_relaxation(&request)?;
        let shown: String = query.chars().take(52).collect();
        if std::env::var_os("MANPAGE_RAG_LENS").is_some() {
            println!(
                "        list lengths: exact {} ann {} lex {} fused {} final {}",
                exact.len(),
                ann.len(),
                lex.len(),
                deep_fused.len(),
                fused.len()
            );
        }
        println!(
            "{:>5} {:>5} {:>5} {:>6} {:>5}   {shown:<52} {first}",
            rank_of(&exact),
            rank_of(&ann),
            rank_of(&lex),
            rank_of(&deep_fused),
            rank_of(&fused),
        );
        println!("        lexical pass: {relaxed:?}");
        if !sections.is_empty() {
            println!(
                "        {outside} of {} returned hits are outside the asked-for sections",
                hits.len()
            );
        }
        if !headings.is_empty() {
            let wrong = hits
                .iter()
                .filter(|hit| {
                    !headings
                        .iter()
                        .any(|want| want.eq_ignore_ascii_case(&hit.heading))
                })
                .count();
            println!(
                "        {wrong} of {} returned hits are outside the asked-for headings: {}",
                hits.len(),
                hits.iter()
                    .map(|hit| format!("{}({}) {}", hit.page_name, hit.section, hit.heading))
                    .collect::<Vec<_>>()
                    .join(", ")
            );
        }
        match deep {
            Some((at, score, ref id)) => {
                // Which of the target's chunks answered. A page is found by
                // one passage, and `pool.rs` warns that a short one pools
                // toward a generic centroid: knowing it was the 56-character
                // NAME line rather than DESCRIPTION is the difference
                // between a windowing problem and a model one.
                let which = index
                    .chunks(std::slice::from_ref(id))?
                    .get(id)
                    .map(|row| row.heading.clone())
                    .unwrap_or_else(|| "(gone)".to_string());
                println!(
                    "        target's true place: {at} of {}, cosine {:.3} \
                     against the best hit's {:.3}, on {which}",
                    whole.len(),
                    cosine(score),
                    cosine(ceiling),
                );
            }
            None => println!("        target absent from the whole ordering"),
        }
        if show > 0 {
            let head: Vec<String> = exact.iter().take(show).cloned().collect();
            let rows = index.chunks(&head)?;
            for (at, id) in head.iter().enumerate() {
                let (name, heading) = rows
                    .get(id)
                    .map(|row| {
                        (
                            format!("{}({})", row.page_name, row.section),
                            row.heading.clone(),
                        )
                    })
                    .unwrap_or_else(|| ("(gone)".to_string(), String::new()));
                println!(
                    "      {:>3}. {:.3}  {name:<28} {heading}",
                    at + 1,
                    cosine(whole[at].score)
                );
            }
            println!();
        }
    }
    Ok(())
}

/// `SemanticIndex` over a shared store: only `search` is reached here.
#[cfg(have_onnx_model)]
struct Shared(std::sync::Arc<manpage_embed::VectorStore<manpage_embed::BgeSmall>>);

#[cfg(have_onnx_model)]
impl manpage_index::semantic::SemanticIndex for Shared {
    fn search(
        &self,
        query: &str,
        limit: usize,
        confine: &manpage_index::semantic::Confinement<'_>,
    ) -> manpage_index::Result<Vec<manpage_index::semantic::SemanticHit>> {
        self.0.search(query, limit, confine)
    }
}

/// A `SemanticHit`'s score as the cosine it came from.
///
/// `VectorStore` reports scores the way arroy does, `-(1 - cos) / 2`, so that
/// the exact and approximate lists can be compared without knowing which
/// produced which. The convention is right there and wrong here: it is
/// monotone in the cosine but not readable as one, and a diagnostic that
/// prints it raw invites exactly the misreading it caused when this ran — a
/// healthy 0.834 looks like a broken -0.083.
#[cfg(have_onnx_model)]
fn cosine(score: f32) -> f32 {
    1.0 + 2.0 * score
}
