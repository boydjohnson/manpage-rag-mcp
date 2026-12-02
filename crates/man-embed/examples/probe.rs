//! Does the generated encoder actually understand manual-page prose?
//!
//! ```text
//! cargo run --release -p man-embed --example probe
//! ```
//!
//! Ranks a handful of real passages against queries the lexical index gets
//! wrong. If the weights loaded correctly the right passage wins; if the
//! import were subtly broken the ordering would be noise, which is the one
//! failure mode a compile check cannot catch.

#[cfg(not(have_onnx_model))]
fn main() {
    eprintln!("no model: see crates/man-embed/models/README.md");
}

#[cfg(have_onnx_model)]
fn main() -> anyhow::Result<()> {
    use man_embed::{BgeSmall, Embedder};

    let models = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("models/bge-small-en-v1.5/tokenizer.json");
    let started = std::time::Instant::now();
    let embedder = BgeSmall::new(&models)?;
    eprintln!("loaded {} in {:?}", embedder.model_id(), started.elapsed());

    // `--bench N` measures throughput on passages the size of real ones,
    // because the first full build's cost is the number that decides whether
    // the CPU backend is usable at all.
    let mut args = std::env::args().skip(1);
    if args.next().as_deref() == Some("--bench") {
        let count: usize = args.next().and_then(|n| n.parse().ok()).unwrap_or(256);
        let corpus: Vec<String> = (0..count)
            .map(|i| {
                let (_, text) = PASSAGES[i % PASSAGES.len()];
                format!("{text} (passage {i})")
            })
            .collect();
        let started = std::time::Instant::now();
        let vectors = embedder.embed_passages(&corpus)?;
        let elapsed = started.elapsed();
        let rate = count as f64 / elapsed.as_secs_f64();
        println!(
            "{count} passages in {elapsed:?} = {rate:.1}/s; \
             300,000 would take {:.1} min",
            300_000.0 / rate / 60.0
        );
        assert_eq!(vectors.len(), count);
        return Ok(());
    }

    let passages: Vec<String> = PASSAGES.iter().map(|(_, text)| text.to_string()).collect();
    let started = std::time::Instant::now();
    let vectors = embedder.embed_passages(&passages)?;
    eprintln!(
        "embedded {} passages in {:?} ({:.1}/s)",
        passages.len(),
        started.elapsed(),
        passages.len() as f64 / started.elapsed().as_secs_f64()
    );

    for query in QUERIES {
        let q = embedder.embed_query(query)?;
        let mut scored: Vec<(f32, &str)> = vectors
            .iter()
            .zip(PASSAGES)
            .map(|(v, (label, _))| (dot(&q, v), *label))
            .collect();
        scored.sort_by(|a, b| b.0.total_cmp(&a.0));
        println!("\n=== {query:?}");
        for (score, label) in scored.iter().take(4) {
            println!("  {score:.4}  {label}");
        }
    }
    Ok(())
}

#[cfg(have_onnx_model)]
fn dot(a: &[f32], b: &[f32]) -> f32 {
    a.iter().zip(b).map(|(x, y)| x * y).sum()
}

#[cfg(have_onnx_model)]
const QUERIES: &[&str] = &[
    "set file permissions recursively",
    "throttle bandwidth during transfer",
    "extract an archive without the leading directory",
    "what does exit status 2 mean",
];

/// Real text, reduced, from pages on this host. The labels are what a correct
/// answer looks like.
#[cfg(have_onnx_model)]
const PASSAGES: &[(&str, &str)] = &[
    (
        "chmod(1) DESCRIPTION",
        "chmod(1) — DESCRIPTION: The chmod utility modifies the file mode bits of the listed files. The -R option changes the modes of the file hierarchy rooted in each file operand, descending into directories.",
    ),
    (
        "curl(1) OPTIONS --limit-rate",
        "curl(1) — OPTIONS: --limit-rate <speed> Specify the maximum transfer rate you want curl to use, for both downloads and uploads. This feature is useful if you have a limited pipe and would like your request not to use your entire bandwidth.",
    ),
    (
        "bsdtar(1) OPTIONS --strip-components",
        "bsdtar(1) — OPTIONS: --strip-components count Remove the specified number of leading path elements. Pathnames with fewer elements will be silently skipped.",
    ),
    (
        "bash(1) EXIT STATUS",
        "bash(1) — EXIT STATUS: The exit status of an executed command is the value returned by the waitpid system call. Exit statuses fall between 0 and 255. A status of 2 indicates incorrect usage.",
    ),
    ("ls(1) NAME", "ls(1) — NAME: ls — list directory contents"),
    (
        "zip_file_set_comment(3) NAME",
        "zip_file_set_comment(3) — NAME: zip_file_set_comment — set comment for file in zip",
    ),
    (
        "openssl(1) NAME",
        "openssl(1) — NAME: openssl — OpenSSL command line program for cryptography",
    ),
];
