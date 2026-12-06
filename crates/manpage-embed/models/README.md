# Model weights

The encoder's weights are **not** in this repository: `model.onnx` is 127 MiB
and `build.rs` turns it into another 127 MiB of Burnpack. A checkout without
them still builds and tests — `BgeSmall` is simply absent, gated on
`cfg(have_onnx_model)` — so only the semantic half is missing.

These are somebody else's weights and they keep their own licences — MIT for
the encoder, Apache-2.0 for the reranker, with the texts and their provenance
in [`third-party/licenses/`](../../../third-party/licenses/). That matters
here and not only at release time: `build.rs` compiles the encoder into any
binary this checkout produces, so a binary you share from a development
build is already a redistribution. DESIGN.md §54.

To fetch them:

```bash
scripts/fetch-models.sh
```

That script holds the pinned revision of each repository and the sha256 of
every file, verifies what it downloads, and re-downloads nothing that is
already right — so it doubles as a check (`--check`) and takes `encoder` or
`reranker` if you want only one. DESIGN.md §48 is about why the pin exists:
these bytes are compiled into the binary that ships, and until the script
they were the one input to this project with no recorded provenance at all.

Two traps it exists to hold, both of which were live in the hand-written
`curl` loop that used to be here. The loop ended `-o "$(basename "$f")"`, and
`basename` maps both `config.json` and `1_Pooling/config.json` to the same
name: the pooling config landed on top of the model config, leaving 190 bytes
where the 743-byte `BertModel` config belongs. `build.rs` reads only
`model.onnx`, so nothing failed and the file it destroyed was the one the
paragraph below calls worth keeping. And the loop fetched from
`resolve/main`, so two checkouts a month apart could embed different weights
into binaries whose build stamps said nothing about it.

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
scripts/fetch-models.sh reranker
```

Upstream has since renamed that repository to
`cross-encoder/ms-marco-MiniLM-L6-v2` — no hyphen before the 6. The old URL
still works because it redirects, which is why nobody noticed; the script
names the current one and `build.rs` keeps the old spelling for the local
directory, so the two differ on purpose.

Two traps in that repository's `config.json`, both worth knowing before
anybody debugs a wrong score:

  * `_name_or_path` says `ms-marco-MiniLM-L-12-v2`. It is wrong — the config
    was copied from the 12-layer sibling and only `num_hidden_layers`
    corrected to 6. Trust the layer count, not the name.
  * `sbert_ce_default_activation_function` is `Identity`, so the model emits
    a **raw logit** and nothing downstream of it squashes one. `minilm.rs`
    applies the sigmoid, and the reason it must is in
    `manpage_index::rerank::Judgment`: the page prior multiplies relevance, so a
    negative value would rank a preferred page below a disliked one.

Where weights should come from in a shipped server is settled: they are
compiled into the binary, and the binary is what ships. DESIGN.md §47 has the
decision, the arithmetic that rules out a package registry, and the reason a
local server fetching them at runtime was the worse of the three answers
§9.6 left open. Nothing here changes — a checkout still needs these files to
build the semantic half — but the server a user installs does not read them.

## If `cargo` cannot load the workspace

A checkout that fetched the weights before the `man-*` → `manpage-*` rename
has them at the old path. The weights are gitignored, so the rename could not
move them, and `crates/man-embed/` is left as a directory with no
`Cargo.toml`. The workspace's `members = ["crates/*"]` glob picks it up and
every cargo command fails first:

```
error: failed to load manifest for workspace member `…/crates/man-embed`
```

Move them rather than deleting the directory the error names — deleting it
costs a 127 MiB re-fetch:

```bash
mv crates/man-embed/models/* crates/manpage-embed/models/
rmdir crates/man-embed/models crates/man-embed
```

Then `scripts/fetch-models.sh --check` verifies every byte without fetching.

If the old path held **symlinks** into another checkout rather than real
files, the move relocates the links, not the weights. Repair the checkout
holding the real copies first, or repoint the links at
`crates/manpage-embed/models/…` afterwards — otherwise they dangle,
`build.rs` reads the weights as absent (`Path::exists` follows symlinks), and
the two gated suites compile to nothing.

**Then touch `build.rs`, or the repair will not take effect.** A move or a
repointed symlink presents the weights with their original dates, which are
older than the build that already ran, so cargo sees nothing changed, does
not re-run the build script, and leaves the encoder switched off. The
"is absent" warning keeps printing — which looks like the move having failed,
when only the fingerprint is stale. A fresh *fetch* does not need this,
because fetched files are newer than the last build.

```bash
touch crates/manpage-embed/build.rs     # or: cargo clean -p manpage-embed
for s in embed store; do echo "$s: $(cargo test -p manpage-embed --test "$s" -- --list | grep -c ': test$')"; done
```

`embed` should report 7 and `store` 9; this is the check
`.github/workflows/ci.yml` runs in both directions. Check per suite, because a
combined count over all five test files cannot show which one is empty — and
run it *after* the touch, since before it the loop reports 0 and 0 whether the
move worked or not. Empty suites pass, so a green run proves nothing here. `build.rs` warns the first time it finds
the weights absent, but `cargo::rerun-if-changed` means it does not re-run
while the path stays missing, so later builds say nothing at all.

Do this before any `git add -A` in such a checkout. `.gitignore` covers
`crates/manpage-embed/models/*`, the new path; the old one is untracked and
*not* ignored, so a blanket add would stage 127 MiB of weights. The move fixes
that as a side effect, by putting them back under the path that ignores
them.
