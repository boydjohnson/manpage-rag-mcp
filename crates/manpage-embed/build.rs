//! Turn the ONNX exports into Burn code.
//!
//! Two models, generated independently into their own directories. Neither is
//! in the repository — see `models/README.md` — so a checkout without them
//! still builds, with the corresponding half absent.
//!
//! The encoder is the *spike* described in DESIGN.md §9.3: if `burn-onnx` can
//! take bge-small's graph, we get a 12-layer BERT encoder without
//! hand-writing one. The reranker is the same question asked again of a
//! 6-layer BERT with a classification head (DESIGN.md §23), and the answer
//! turned out to be the same.

fn main() {
    println!("cargo::rustc-check-cfg=cfg(have_onnx_model)");
    println!("cargo::rustc-check-cfg=cfg(have_rerank_model)");

    generate(
        "models/bge-small-en-v1.5/model.onnx",
        "model/",
        "have_onnx_model",
        "the encoder",
    );
    generate(
        "models/ms-marco-MiniLM-L-6-v2/model.onnx",
        "rerank_model/",
        "have_rerank_model",
        "the reranker",
    );
}

fn generate(onnx: &str, out_dir: &str, cfg: &str, what: &str) {
    println!("cargo::rerun-if-changed={onnx}");
    if !std::path::Path::new(onnx).exists() {
        println!(
            "cargo::warning=manpage-embed: {onnx} is absent, building without {what}. \
             See crates/manpage-embed/models/README.md."
        );
        return;
    }
    burn_onnx::ModelGen::new()
        .input(onnx)
        .out_dir(out_dir)
        .run_from_script();
    println!("cargo::rustc-cfg={cfg}");
}
