//! Does anything still read a model out of the build directory?
//!
//! `burn-onnx`'s generated `Model::default` is `Model::from_file` with the
//! absolute `OUT_DIR` path of the build that produced it baked in as a string
//! literal. Calling it gives a binary that reads its weights from a directory
//! that exists on the machine it was built on, which is the defect DESIGN.md
//! §47 is about, and §44 is the same defect at 1/180th the size.
//!
//! There is no runtime assertion that can catch this: during a test `OUT_DIR`
//! is right there, so a model loaded the wrong way loads perfectly. The thing
//! that distinguishes the two is in the source, so that is where this looks.
//! §44.6 said a reviewer was the only guard against the pattern returning;
//! this is the part of that guard a machine can hold.

/// The two modules that construct a generated `Model`.
const SOURCES: [(&str, &str); 2] = [
    ("bge.rs", include_str!("../src/bge.rs")),
    ("minilm.rs", include_str!("../src/minilm.rs")),
];

/// The module's code with its comments dropped.
///
/// A comment has to be able to name the call it is warning about — the one
/// above `WEIGHTS` does — so a check that reads prose as code fails the
/// moment anyone documents the rule it enforces. That happened on the first
/// run of this test.
fn code(src: &str) -> String {
    src.lines()
        .filter(|line| !line.trim_start().starts_with("//"))
        .collect::<Vec<_>>()
        .join("\n")
}

#[test]
fn no_model_is_constructed_from_a_build_time_path() {
    for (name, src) in SOURCES {
        let src = code(src);
        assert!(
            !src.contains("Model::default()"),
            "{name} calls Model::default(), which is from_file() with this \
             build's OUT_DIR baked in: the binary then reads its weights out \
             of the build directory and panics once that is gone. Load from \
             bytes instead — see DESIGN.md §47.",
        );
        assert!(
            !src.contains("Model::from_file("),
            "{name} calls Model::from_file, which reads weights at runtime \
             from a path fixed at build time — DESIGN.md §47.",
        );
    }
}

#[test]
fn both_models_are_loaded_from_bytes() {
    for (name, src) in SOURCES {
        let src = code(src);
        assert!(
            src.contains("Model::from_bytes("),
            "{name} no longer loads its weights from bytes; if the model \
             moved somewhere else, move this test with it.",
        );
        assert!(
            src.contains(r#"include_bytes!(concat!(env!("OUT_DIR")"#),
            "{name} should carry its weights with include_bytes! of the \
             burnpack file beside the generated code.",
        );
    }
}
