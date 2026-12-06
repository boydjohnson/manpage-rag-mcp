//! Dump every case's returned pages, for auditing the answer key by reading.
//!
//! The candidate pool is the **union** of both arms: the unreranked hybrid
//! search's top N and the reranked search's top N at each window audited.
//! The arm that produced a candidate is deliberately not printed.
//!
//! The first version of this tool pooled only the unreranked arm, on the
//! reasoning that a pool conditioned on the reranker's opinion would be
//! tuning the key to flatter it — which `paraphrases.txt` forbids. A peer
//! session pointed out that this gets the asymmetry backwards. Both arms
//! draw candidates from the same fused window, so the reranker surfaces
//! nothing the baseline could not reach; what it does is lift a page from
//! fused rank 40 into the top 6, where a baseline top-10 pool never looks.
//! Auditing one arm therefore labels that arm's correct-but-unlabelled hits
//! and leaves the other arm's unlabelled — and the credit lands in exactly
//! the comparison the audit exists to make fair. Pooling both and hiding
//! which is which is the fix.
//!
//! This tool needs **both** models: it opens the live vector store, which is
//! the encoder's, and it pools the reranked arm, which is the cross-encoder's.
//! So its gate is `all(have_onnx_model, have_rerank_model)` and not the
//! encoder alone — gating it on the encoder was a build failure in the
//! configuration that has the encoder and not the reranker, which is the
//! third of the three configurations and the one nobody had ever built.
//! It is gated at the top rather than inside, because an ungated `main`
//! over gated helpers is what broke the clean-checkout build once already.
#[cfg(all(have_onnx_model, have_rerank_model))]
use manpage_index::ManIndex;
#[cfg(all(have_onnx_model, have_rerank_model))]
use manpage_index::query::DEFAULT_SEARCH_LIMIT;

#[cfg(not(all(have_onnx_model, have_rerank_model)))]
fn main() {
    eprintln!("no model: see crates/manpage-embed/models/README.md");
}

/// The server's default index directory, both names, without depending on the
/// server crate to learn them.
///
/// This duplicates `manpage-mcp-server`'s `default_index_in` on purpose: an
/// example in `manpage-embed` should not pull in the binary crate for two
/// string joins. It has to check both names for the same reason the server
/// does — `ManIndex::open` calls `create_dir_all`, so a path that does not
/// exist is silently created and every query then answers from an empty
/// corpus. For an auditing tool whose whole output is scores, that is the
/// worst available failure: it reports confidently about nothing.
#[cfg(all(have_onnx_model, have_rerank_model))]
fn default_index() -> String {
    let data = std::env::var("HOME").unwrap() + "/Library/Application Support";
    let current = format!("{data}/manpage-rag");
    if std::path::Path::new(&current).exists() {
        return current;
    }
    let legacy = format!("{data}/man-rag");
    if std::path::Path::new(&legacy).is_dir() {
        eprintln!("keyaudit: {current} does not exist; using {legacy}");
        return legacy;
    }
    current
}

#[cfg(all(have_onnx_model, have_rerank_model))]
fn main() -> anyhow::Result<()> {
    let dir =
        std::path::Path::new(&std::env::args().nth(1).unwrap_or_else(default_index)).to_path_buf();
    let which = std::env::args().nth(2).unwrap_or_else(|| "labelled".into());
    let limit: usize = std::env::args()
        .nth(3)
        .and_then(|v| v.parse().ok())
        .unwrap_or(DEFAULT_SEARCH_LIMIT + 4);

    let tokenizer = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("models/bge-small-en-v1.5/tokenizer.json");
    let store = manpage_embed::VectorStore::open(
        &dir.join("vectors"),
        manpage_embed::BgeSmall::new(&tokenizer)?,
    )?;
    let mut index = ManIndex::open(dir.join("index"))?.with_semantic(Box::new(store));
    let ce_tokenizer = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("models/ms-marco-MiniLM-L-6-v2/tokenizer.json");
    // Windows pooled alongside the baseline. 8 is the best reranked
    // configuration measured so far and 32 the one that reaches deepest
    // without the latency becoming the story.
    let windows = [8usize, 32];

    let source = if which == "paraphrases" {
        include_str!("../../manpage-index/paraphrases.txt")
    } else {
        include_str!("../../manpage-index/cases.txt")
    };
    let cases = manpage_index::eval::parse(source).map_err(anyhow::Error::msg)?;

    for case in &cases {
        // Canonicalize the key before comparing, exactly as `eval::score`
        // does. Without this the audit reports a page as unlisted whenever
        // the key names it by an alias — `mkstemp(3)` is the page the index
        // calls `mktemp(3)` — and every one of those looks like a gap in the
        // key when it is a gap in the auditor.
        let mut key_pages: Vec<(String, manpage_parser::Section)> = Vec::new();
        for (name, section) in &case.accept {
            if let Some(page) = index.canonical(name, section)?
                && !key_pages.contains(&page)
            {
                key_pages.push(page);
            }
        }
        let key: Vec<String> = case
            .accept
            .iter()
            .map(|(name, section)| match index.canonical(name, section) {
                Ok(Some((canon, sec))) if canon != *name => {
                    format!("{name}({section})=>{canon}({sec})")
                }
                Ok(Some(_)) => format!("{name}({section})"),
                _ => format!("{name}({section})!MISSING"),
            })
            .collect::<Vec<_>>();
        println!("\n### {}", case.intent);
        println!("KEY {}", key.join(" "));
        // Pool the arms. The rank printed is the best rank the candidate
        // reached in any arm, because a rank is still worth seeing and
        // naming the arm is what has to be withheld.
        let mut pooled: Vec<(usize, manpage_index::query::SearchHit)> = Vec::new();
        for window in std::iter::once(0usize).chain(windows) {
            if window == 0 {
                index.set_reranker(Box::new(manpage_index::rerank::NoReranking));
            } else {
                index.set_reranker(Box::new(
                    manpage_embed::MiniLmCrossEncoder::new(&ce_tokenizer)?.with_window(window),
                ));
            }
            for (rank, hit) in index.search(&case.request(limit))?.into_iter().enumerate() {
                match pooled
                    .iter_mut()
                    .find(|(_, had)| had.chunk_id == hit.chunk_id)
                {
                    Some((best, _)) => *best = (*best).min(rank + 1),
                    None => pooled.push((rank + 1, hit)),
                }
            }
        }
        pooled.sort_by_key(|(rank, _)| *rank);
        let ids: Vec<String> = pooled.iter().map(|(_, hit)| hit.chunk_id.clone()).collect();
        let rows = index.chunks(&ids)?;
        for (rank, hit) in pooled.iter().map(|(rank, hit)| (*rank - 1, hit)) {
            let listed = key_pages
                .iter()
                .any(|(name, section)| *name == hit.page_name && *section == hit.section);
            let body = rows
                .get(&hit.chunk_id)
                .map(|row| {
                    row.body
                        .split_whitespace()
                        .take(40)
                        .collect::<Vec<_>>()
                        .join(" ")
                })
                .unwrap_or_default();
            println!(
                "  {}{:>2} {}({})/{}  {}",
                if listed { "*" } else { " " },
                rank + 1,
                hit.page_name,
                hit.section,
                hit.heading,
                body
            );
        }
    }
    Ok(())
}
