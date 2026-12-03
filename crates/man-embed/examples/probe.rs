//! Score a query against candidate passage texts, without building anything.
//!
//! The question this answers is whether a change to [`man_embed::passages`]
//! is worth a two-hour rebuild. DESIGN.md §3.7.7 found that most remaining
//! misses are retrieval failures — the right page is not in the candidate
//! window because the query and the passage share no words — and the cheapest
//! test of a proposed passage format is to embed both forms and compare.
//!
//! ```text
//! cargo run --release -p man-embed --example probe --features metal
//! ```

fn main() -> anyhow::Result<()> {
    run()
}

#[cfg(not(have_onnx_model))]
fn run() -> anyhow::Result<()> {
    eprintln!("no model: see crates/man-embed/models/README.md");
    Ok(())
}

/// A real miss from the labelled set: the query, the passage as it is built
/// today, and the same passage with the page's NAME summary folded into the
/// context. The summaries and bodies are quoted from this host's manual.
#[cfg(have_onnx_model)]
const CASES: &[(&str, &str, &str)] = &[
    (
        "copy a file and keep its timestamps",
        "cp(1) — OPTIONS: -p — Cause cp to preserve the following attributes of each source file in the copy: modification time, access time, file flags, file mode, ACL, user ID, and group ID, as allowed by permissions.",
        "cp(1) — copy files — OPTIONS: -p — Cause cp to preserve the following attributes of each source file in the copy: modification time, access time, file flags, file mode, ACL, user ID, and group ID, as allowed by permissions.",
    ),
    (
        "ignore case while searching",
        "grep(1) — DESCRIPTION: -i, --ignore-case — Perform case insensitive matching. By default, grep is case sensitive.",
        "grep(1) — print lines that match patterns — DESCRIPTION: -i, --ignore-case — Perform case insensitive matching. By default, grep is case sensitive.",
    ),
    (
        "read a file as it is being written",
        "tail(1) — DESCRIPTION: -f — The -f option causes tail to not stop when end of file is reached, but rather to wait for additional data to be appended to the input.",
        "tail(1) — display the last part of a file — DESCRIPTION: -f — The -f option causes tail to not stop when end of file is reached, but rather to wait for additional data to be appended to the input.",
    ),
    (
        "pull the human readable text out of a binary",
        "strings(1) — DESCRIPTION: strings looks for ASCII strings in a binary file or standard input.",
        "strings(1) — find the printable strings in a object, or other binary, file — DESCRIPTION: strings looks for ASCII strings in a binary file or standard input.",
    ),
    (
        "keep a process running after i log out",
        "nohup(1) — DESCRIPTION: The nohup utility invokes utility with its arguments and at this time sets the signal SIGHUP to be ignored.",
        "nohup(1) — invoke a utility immune to hangups — DESCRIPTION: The nohup utility invokes utility with its arguments and at this time sets the signal SIGHUP to be ignored.",
    ),
    (
        "walk the entries of a directory",
        "directory(3) — DESCRIPTION: readdir — The readdir() function returns a pointer to the next directory entry.",
        "directory(3) — directory operations — DESCRIPTION: readdir — The readdir() function returns a pointer to the next directory entry.",
    ),
    (
        "which shared libraries does this binary need",
        "otool(1) — DESCRIPTION: -L — Display the names and version numbers of the shared libraries that the object file uses.",
        "otool(1) — object file displaying tool — DESCRIPTION: -L — Display the names and version numbers of the shared libraries that the object file uses.",
    ),
    (
        "what exit status should my program return",
        "sysexits(3) — DESCRIPTION: EX_USAGE — The command was used incorrectly, e.g., with the wrong number of arguments.",
        "sysexits(3) — preferable exit codes for programs — DESCRIPTION: EX_USAGE — The command was used incorrectly, e.g., with the wrong number of arguments.",
    ),
];

#[cfg(have_onnx_model)]
fn run() -> anyhow::Result<()> {
    use man_embed::{BgeSmall, Embedder};

    let tokenizer = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("models/bge-small-en-v1.5/tokenizer.json");
    let embedder = BgeSmall::new(&tokenizer)?;

    println!(
        "{:<44} {:>9} {:>9} {:>8}",
        "query", "today", "+summary", "delta"
    );
    let mut better = 0;
    let mut total = 0.0f32;
    for (query, today, enriched) in CASES {
        let question = embedder.embed_query(query)?;
        let both = embedder.embed_passages(&[today.to_string(), enriched.to_string()])?;
        let before = cosine(&question, &both[0]);
        let after = cosine(&question, &both[1]);
        if after > before {
            better += 1;
        }
        total += after - before;
        let clipped: String = query.chars().take(43).collect();
        println!(
            "{clipped:<44} {before:>9.4} {after:>9.4} {:>+8.4}",
            after - before
        );
    }
    println!(
        "\n{better} of {} improved, mean delta {:+.4}",
        CASES.len(),
        total / CASES.len() as f32
    );
    Ok(())
}

#[cfg(have_onnx_model)]
fn cosine(a: &[f32], b: &[f32]) -> f32 {
    let dot: f32 = a.iter().zip(b).map(|(x, y)| x * y).sum();
    let left: f32 = a.iter().map(|x| x * x).sum::<f32>().sqrt();
    let right: f32 = b.iter().map(|x| x * x).sum::<f32>().sqrt();
    dot / (left * right).max(f32::EPSILON)
}
