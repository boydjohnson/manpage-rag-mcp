//! What the vector store holds, without rebuilding or re-embedding it.
//!
//!     cargo run --release -p manpage-embed --features metal --example store -- <dir>
//!
//! DESIGN.md §10.3 item 7 records that nothing in the server reported its
//! own state; this is the smallest version of that — enough to check a
//! reindex actually forgot the passages it removed, rather than trusting
//! that it did.
//!
//! `--audit` counts the four things that have to agree — arroy's items, the
//! id-to-chunk map, the chunk-to-ids map and the id counter — and reports
//! how many vectors are second copies. DESIGN.md §35.
//!
//! `--recall [probes] [window]` runs the self-check a reindex runs, without
//! reindexing: one pass over every vector, so seconds rather than the hour a
//! rebuild costs. Useful for asking the question of an index that is already
//! built, and for asking it at a configuration the shipped one does not use
//! (`--oversample 1` is arroy's own budget).

//!
//! Opening the store needs the encoder, so without the weights there is
//! nothing to report; the whole example is gated rather than its helpers.

#[cfg(have_onnx_model)]
use manpage_index::semantic::SemanticIndex;

#[cfg(not(have_onnx_model))]
fn main() {
    eprintln!("no model: see crates/manpage-embed/models/README.md");
}

#[cfg(have_onnx_model)]
fn main() -> anyhow::Result<()> {
    let dir = std::env::args()
        .nth(1)
        .unwrap_or_else(|| "target/manpage-rag".to_string());
    let tokenizer = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("models/bge-small-en-v1.5/tokenizer.json");
    let store = manpage_embed::VectorStore::open(
        &std::path::Path::new(&dir).join("vectors"),
        manpage_embed::BgeSmall::new(&tokenizer)?,
    )?;
    println!("vectors {}", store.len());
    println!("trees   {}", store.trees()?);

    let args: Vec<String> = std::env::args().skip(1).collect();
    let number = |after: &str| -> Option<usize> {
        let at = args.iter().position(|arg| arg == after)?;
        args.get(at + 1)?.parse().ok()
    };
    let store = match number("--oversample").and_then(std::num::NonZeroUsize::new) {
        Some(factor) => store.with_oversampling(factor),
        None => store,
    };
    for name in args
        .iter()
        .skip_while(|arg| *arg != "--environments")
        .skip(1)
    {
        match store.environment_len(name)? {
            Some(reach) => println!("env {name:<24} {reach} passages"),
            None => println!("env {name:<24} no environments recorded"),
        }
    }
    if args.iter().any(|arg| arg == "--audit") {
        let audit = store.audit()?;
        println!("items   {}", audit.items);
        println!("owners  {}", audit.owners);
        println!("chunks  {}", audit.chunks);
        println!("claimed {}", audit.passages);
        println!("next_id {}", audit.next_id);
        println!("widest  {} passages in one chunk", audit.widest);
        println!(
            "repeats {} ids carry a vector another id of the same chunk carries, in {} chunks",
            audit.repeated_vectors, audit.chunks_with_repeats
        );
        println!(
            "dangling {} claimed ids have no vector",
            audit.missing_vectors
        );
    }
    if args.iter().any(|arg| arg == "--recall") {
        let probes = number("--recall").unwrap_or(32);
        let window = args
            .iter()
            .position(|arg| arg == "--recall")
            .and_then(|at| args.get(at + 2))
            .and_then(|raw| raw.parse().ok())
            .unwrap_or(50);
        match store.recall_check(probes, window)? {
            Some(check) => println!(
                "recall  {:.3} mean, {:.3} worst, {} probes at {}",
                check.mean, check.worst, check.probes, check.window
            ),
            None => println!("recall  not measurable"),
        }
    }
    Ok(())
}
