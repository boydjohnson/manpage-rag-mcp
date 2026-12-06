//! Does the imported encoder behave like an embedding model?
//!
//! These only run where the weights are on disk (see `models/README.md`); the
//! crate's own gate makes `BgeSmall` absent otherwise. They are not a
//! numerical parity check against the reference implementation — that needs a
//! reference, see DESIGN.md §9.3 — but they do catch the failures that a
//! compile check cannot: weights that loaded into the wrong places, the wrong
//! pooling, a mask that does nothing.

#![cfg(have_onnx_model)]

use manpage_embed::{BgeSmall, Embedder};

const CHMOD: &str = "chmod(1) — DESCRIPTION: The chmod utility modifies the file mode bits of the listed files. The -R option changes the modes of the file hierarchy rooted in each file operand, descending into directories.";
const LIMIT_RATE: &str = "curl(1) — OPTIONS: --limit-rate <speed> Specify the maximum transfer rate you want curl to use, for both downloads and uploads. This feature is useful if you have a limited pipe and would like your request not to use your entire bandwidth.";
const STRIP: &str = "bsdtar(1) — OPTIONS: --strip-components count Remove the specified number of leading path elements. Pathnames with fewer elements will be silently skipped.";
const EXIT: &str = "bash(1) — EXIT STATUS: The exit status of an executed command is the value returned by the waitpid system call. Exit statuses fall between 0 and 255. A status of 2 indicates incorrect usage.";
const LS: &str = "ls(1) — NAME: ls — list directory contents";

fn embedder() -> BgeSmall {
    let tokenizer = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("models/bge-small-en-v1.5/tokenizer.json");
    BgeSmall::new(&tokenizer).expect("the weights are present but would not load")
}

fn dot(a: &[f32], b: &[f32]) -> f32 {
    a.iter().zip(b).map(|(x, y)| x * y).sum()
}

/// Rank `passages` against `query`, best first.
fn rank<'a>(embedder: &BgeSmall, query: &str, passages: &[(&'a str, &str)]) -> Vec<(&'a str, f32)> {
    let texts: Vec<String> = passages.iter().map(|(_, t)| t.to_string()).collect();
    let vectors = embedder
        .embed_passages(&texts, &mut |_, _| {})
        .expect("passages embed");
    let q = embedder.embed_query(query).expect("query embeds");
    let mut scored: Vec<(&str, f32)> = passages
        .iter()
        .zip(&vectors)
        .map(|((label, _), v)| (*label, dot(&q, v)))
        .collect();
    scored.sort_by(|a, b| b.1.total_cmp(&a.1));
    scored
}

#[test]
fn a_question_finds_the_page_that_answers_it_without_sharing_its_words() {
    let embedder = embedder();
    // "throttle" and "bandwidth" against a passage that says "limit-rate" and
    // "maximum transfer rate". This is the query the lexical index gets wrong,
    // and the entire reason the semantic half exists.
    let ranked = rank(
        &embedder,
        "throttle bandwidth during transfer",
        &[
            ("chmod", CHMOD),
            ("limit-rate", LIMIT_RATE),
            ("strip", STRIP),
            ("exit", EXIT),
            ("ls", LS),
        ],
    );
    assert_eq!(ranked[0].0, "limit-rate", "{ranked:?}");
    assert!(
        ranked[0].1 - ranked[1].1 > 0.1,
        "the right answer won by too little to trust: {ranked:?}"
    );
}

#[test]
fn an_intent_finds_the_flag_that_serves_it() {
    let embedder = embedder();
    let ranked = rank(
        &embedder,
        "extract an archive without the leading directory",
        &[
            ("chmod", CHMOD),
            ("strip", STRIP),
            ("exit", EXIT),
            ("ls", LS),
        ],
    );
    assert_eq!(ranked[0].0, "strip", "{ranked:?}");
}

#[test]
fn a_question_about_exit_codes_finds_exit_status() {
    let embedder = embedder();
    let ranked = rank(
        &embedder,
        "what does exit status 2 mean",
        &[
            ("chmod", CHMOD),
            ("strip", STRIP),
            ("exit", EXIT),
            ("ls", LS),
        ],
    );
    assert_eq!(ranked[0].0, "exit", "{ranked:?}");
    assert!(ranked[0].1 - ranked[1].1 > 0.2, "{ranked:?}");
}

#[test]
fn vectors_are_unit_length() {
    let embedder = embedder();
    // The store compares with an inner product, which is only a cosine if
    // this holds.
    let vectors = embedder
        .embed_passages(&[CHMOD.to_string(), LS.to_string()], &mut |_, _| {})
        .expect("embeds");
    for vector in &vectors {
        assert_eq!(vector.len(), embedder.dimensions());
        let norm = dot(vector, vector).sqrt();
        assert!((norm - 1.0).abs() < 1e-4, "norm was {norm}");
    }
}

#[test]
fn a_query_is_not_encoded_as_a_passage() {
    let embedder = embedder();
    // bge wants its instruction prefix on queries only. If `embed_query` and
    // `embed_passages` produced the same vector for the same text, the prefix
    // would have gone missing and nobody would notice.
    let text = "throttle bandwidth during transfer";
    let as_query = embedder.embed_query(text).expect("query");
    let as_passage = embedder
        .embed_passages(&[text.to_string()], &mut |_, _| {})
        .expect("passage")
        .remove(0);
    assert!(
        dot(&as_query, &as_passage) < 0.999,
        "the query prefix had no effect"
    );
}

#[test]
fn batching_moves_a_vector_only_in_the_last_bits() {
    let embedder = embedder();
    // Padding is masked in the attention, not absent from the reductions, so
    // a passage's vector depends slightly on how wide its batch was. This
    // assertion is the bound on "slightly", and it is deliberately not
    // equality.
    //
    // The name used to be `batching_does_not_change_a_vector`, which claimed
    // what equality would have claimed while the assertion allowed 1e-4 —
    // and DESIGN.md §31.3 then asserted, on the strength of that name, that
    // grouping passages by length "cannot cost recall". §32 measured it: the
    // grouping changes the vectors enough to move arroy's own recall probe
    // from 95.7%/76.0% to 95.2%/70.0%, while leaving recall on both labelled
    // sets identical and MRR within noise. The claim was nearly right and
    // the name was the reason nobody checked.
    let alone = embedder
        .embed_passages(&[LS.to_string()], &mut |_, _| {})
        .expect("alone")
        .remove(0);
    let crowded = embedder
        .embed_passages(
            &[LS.to_string(), CHMOD.to_string(), LIMIT_RATE.to_string()],
            &mut |_, _| {},
        )
        .expect("crowded")
        .remove(0);
    assert!(
        dot(&alone, &crowded) > 0.9999,
        "a longer neighbour moved the vector: {}",
        dot(&alone, &crowded)
    );
}

/// Does the tokenizer the binary carries encode as the file beside the
/// weights?
///
/// An installed binary has no checkout to read `tokenizer.json` from, so
/// [`BgeSmall::from_bytes`] on the compiled-in copy is what answers a query
/// in production, and [`BgeSmall::new`] on the path is what every other test
/// here measures. If those two ever stop being the same tokenizer, the
/// numbers in DESIGN.md describe a model the server does not run.
///
/// Compared exactly rather than to a tolerance. Two instances of one model
/// in one process over one input go through the same kernels in the same
/// order, so agreement is bit for bit or the inputs differ — and a tolerance
/// here would pass a tokenizer that merely resembled the one on disk, which
/// is the failure worth catching.
#[test]
fn the_carried_tokenizer_encodes_as_the_one_beside_the_weights() {
    const CARRIED: &[u8] = include_bytes!("../models/bge-small-en-v1.5/tokenizer.json");

    let from_path = embedder();
    let from_bytes = BgeSmall::from_bytes(CARRIED).expect("the compiled-in tokenizer parses");

    for text in [CHMOD, LIMIT_RATE, EXIT, LS] {
        let path = from_path.embed_query(text).expect("the file's tokenizer");
        let bytes = from_bytes.embed_query(text).expect("the carried tokenizer");
        assert_eq!(
            path, bytes,
            "the carried tokenizer encoded a passage differently from the one on disk: {text:?}"
        );
    }
}
