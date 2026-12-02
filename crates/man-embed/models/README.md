# Model weights

The encoder's weights are **not** in this repository: `model.onnx` is 127 MiB
and `build.rs` turns it into another 127 MiB of Burnpack. A checkout without
them still builds and tests — `BgeSmall` is simply absent, gated on
`cfg(have_onnx_model)` — so only the semantic half is missing.

To fetch them:

```bash
mkdir -p crates/man-embed/models/bge-small-en-v1.5
cd crates/man-embed/models/bge-small-en-v1.5
for f in onnx/model.onnx tokenizer.json config.json 1_Pooling/config.json; do
  curl -fL -o "$(basename "$f")" \
    "https://huggingface.co/BAAI/bge-small-en-v1.5/resolve/main/$f"
done
```

`1_Pooling/config.json` is worth keeping even though nothing reads it: it is
the file that says this model pools on `[CLS]` and not on the token mean, and
getting that wrong degrades retrieval silently rather than loudly. See
`src/pool.rs`.

Where weights should come from in a shipped server is still open — see
DESIGN.md §9.6.
