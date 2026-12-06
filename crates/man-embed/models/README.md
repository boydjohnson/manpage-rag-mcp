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
  curl -fL --create-dirs -o "${f#onnx/}" \
    "https://huggingface.co/BAAI/bge-small-en-v1.5/resolve/main/$f"
done
```

That loop used to end `-o "$(basename "$f")"`, and `basename` maps both
`config.json` and `1_Pooling/config.json` to the same name: the pooling config
landed on top of the model config, leaving 190 bytes where the 743-byte
`BertModel` config belongs. `build.rs` reads only `model.onnx`, so nothing
failed and the file it destroyed was the one the paragraph below calls worth
keeping. `${f#onnx/}` flattens the one path that should be flattened and
`--create-dirs` makes `1_Pooling/` for the one that should not.

`1_Pooling/config.json` is worth keeping even though nothing reads it: it is
the file that says this model pools on `[CLS]` and not on the token mean, and
getting that wrong degrades retrieval silently rather than loudly. See
`src/pool.rs`.

## The reranker

`ms-marco-MiniLM-L-6-v2` is the cross-encoder of DESIGN.md §22 and §23: a
6-layer BERT with a one-output classification head, 86.8 MiB of ONNX that
`burn-onnx` turns into 86.7 MiB of Burnpack. Absent, `MiniLmCrossEncoder` is
gated out on `cfg(have_rerank_model)` and the fused order is the final order.

```bash
mkdir -p crates/man-embed/models/ms-marco-MiniLM-L-6-v2
cd crates/man-embed/models/ms-marco-MiniLM-L-6-v2
for f in onnx/model.onnx tokenizer.json config.json; do
  curl -fL --create-dirs -o "${f#onnx/}" \
    "https://huggingface.co/cross-encoder/ms-marco-MiniLM-L-6-v2/resolve/main/$f"
done
```

Two traps in that repository's `config.json`, both worth knowing before
anybody debugs a wrong score:

  * `_name_or_path` says `ms-marco-MiniLM-L-12-v2`. It is wrong — the config
    was copied from the 12-layer sibling and only `num_hidden_layers`
    corrected to 6. Trust the layer count, not the name.
  * `sbert_ce_default_activation_function` is `Identity`, so the model emits
    a **raw logit** and nothing downstream of it squashes one. `minilm.rs`
    applies the sigmoid, and the reason it must is in
    `man_index::rerank::Judgment`: the page prior multiplies relevance, so a
    negative value would rank a preferred page below a disliked one.

Where weights should come from in a shipped server is settled: they are
compiled into the binary, and the binary is what ships. DESIGN.md §47 has the
decision, the arithmetic that rules out a package registry, and the reason a
local server fetching them at runtime was the worse of the three answers
§9.6 left open. Nothing here changes — a checkout still needs these files to
build the semantic half — but the server a user installs does not read them.
