//! Turn the ONNX export of the embedding model into Burn code.
//!
//! This is the *spike* described in DESIGN.md §9.3: if `burn-onnx` can take
//! bge-small's graph, we get a 12-layer BERT encoder without hand-writing
//! one. The model is not in the repository — see `models/README.md` — so a
//! checkout without it still builds, with the encoder absent.

fn main() {
    let onnx = "models/bge-small-en-v1.5/model.onnx";
    println!("cargo::rerun-if-changed={onnx}");
    println!("cargo::rustc-check-cfg=cfg(have_onnx_model)");

    if !std::path::Path::new(onnx).exists() {
        println!(
            "cargo::warning=man-embed: {onnx} is absent, building without the encoder. \
             See crates/man-embed/models/README.md."
        );
        return;
    }

    burn_onnx::ModelGen::new()
        .input(onnx)
        .out_dir("model/")
        .run_from_script();
    println!("cargo::rustc-cfg=have_onnx_model");
}
