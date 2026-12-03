//! What the vector store holds, without rebuilding or re-embedding it.
//!
//!     cargo run --release -p man-embed --features metal --example store -- <dir>
//!
//! DESIGN.md §10.3 item 7 records that nothing in the server reports its own
//! state; this is the smallest version of that — enough to check a reindex
//! actually forgot the passages it removed, rather than trusting that it did.

use man_index::semantic::SemanticIndex;

fn main() -> anyhow::Result<()> {
    let dir = std::env::args()
        .nth(1)
        .unwrap_or_else(|| "target/man-rag".to_string());
    let tokenizer = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("models/bge-small-en-v1.5/tokenizer.json");
    let store = man_embed::VectorStore::open(
        &std::path::Path::new(&dir).join("vectors"),
        man_embed::BgeSmall::new(&tokenizer)?,
    )?;
    println!("vectors {}", store.len());
    println!("trees   {}", store.trees()?);
    Ok(())
}
