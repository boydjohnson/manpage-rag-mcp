<p align="center">
  <img src="assets/header.svg" alt="manpage-rag" width="100%">
</p>

Help your agent by giving it searchable access to the commands found in your
manpages. It answers from the manuals installed on the machine it runs on
rather than from memory, so the flags it quotes are the ones that machine
actually has.

A local MCP server over stdio: hybrid search over per-heading chunks, exact
flag lookup, and the `SEE ALSO` cross-reference graph — with bounded
responses, so a lookup costs tens of tokens instead of dumping a 25 KB
`OPTIONS` section.

## manpage-mcp-server

An MCP server over stdio. It publishes eight tools: `search_man`,
`get_man_section`, `lookup_flag`, `get_see_also`, `list_environments`,
`register_environment`, `forget_environment` and `reindex_man_pages`. With
`--read-only` it publishes the five that only read, withholding the three
that write; the index is never written without an explicit call either way.

### Install

Releases are at
[**/releases**](https://github.com/boydjohnson/manpage-rag-mcp/releases). The
current build is **`v0.1.0-rc2`**. Nothing stable is cut yet, so every
release is marked pre-release and a download has to name the tag — once
`v0.1.0` lands, `/releases/latest` starts resolving and the tag below can be
dropped.

| platform | archive |
| --- | --- |
| macOS, Apple silicon | `manpage-mcp-server-v0.1.0-rc2-aarch64-apple-darwin.tar.gz` |
| macOS, Intel | `manpage-mcp-server-v0.1.0-rc2-x86_64-apple-darwin.tar.gz` |
| Linux, x86-64 | `manpage-mcp-server-v0.1.0-rc2-x86_64-unknown-linux-gnu.tar.gz` |

```bash
gh release download v0.1.0-rc2 --repo boydjohnson/manpage-rag-mcp \
  --pattern '*-aarch64-apple-darwin.tar.gz' --pattern 'SHA256SUMS'
```

Every release publishes `SHA256SUMS`, and each archive is attested, so both
halves can be checked before anything is unpacked:

```bash
# on macOS: shasum -a 256 -c --ignore-missing SHA256SUMS
sha256sum -c --ignore-missing SHA256SUMS
gh attestation verify manpage-mcp-server-v0.1.0-rc2-*.tar.gz \
  --repo boydjohnson/manpage-rag-mcp
```

`sha256sum` says `OK`; `gh attestation verify` says nothing at all and exits
`0`, which is success rather than a no-op — add `--format json` if you want
to read what it checked.

Unpack it and put the `manpage-mcp-server` binary on your `PATH`. The archive
carries the binary, the encoder's `config.json` files, both licences and a
`NOTICE` naming the version and commit it was built from.

One caveat worth reading before picking a file: all three archives are
checked at every release, but only two have been *started* — on Apple
silicon and on Linux x86-64. The Intel macOS binary is the right
architecture and nothing more is known about it.

### What it answers well

Ask in prose, naming no tool. The top three hits are three different tools,
each with the flag that does it:

```
search_man("resume a download that was interrupted partway")

wget(1)       OPTIONS               --continue
openrsync(1)  DESCRIPTION           --partial-dir
sftp(1)       INTERACTIVE COMMANDS  reget
```

Ask for a flag by name and the answer is exact rather than a guess — and
when there is no such flag, you get the ones on that page that resemble it
instead of a confident invention:

```
lookup_flag("tar", "--strip-components")

tar(1) OPTIONS — --strip-components count
  Remove the specified number of leading path elements. Pathnames with
  fewer elements will be silently skipped. Note that the pathname is
  edited after checking inclusion/exclusion patterns but before security
  checks.
```

Both of those are this host's answers, not illustrations.

### Build it yourself

The encoder's weights are compiled into the binary, so a plain
`cargo install` produces a different and worse program — the lexical-only
half, with no vector search. Fetch the weights first:

```bash
git clone https://github.com/boydjohnson/manpage-rag-mcp
cd manpage-rag-mcp
./scripts/fetch-models.sh encoder
cargo install --path crates/manpage-mcp-server
```

Building needs a C toolchain: the parser depends on `libmandoc-rs`,
which vendors a pinned copy of libmandoc.

### Point a client at it

```json
{
  "mcpServers": {
    "manpage-rag": {
      "command": "manpage-mcp-server",
      "args": ["--read-only"]
    }
  }
}
```

The index directory defaults to `<data dir>/manpage-rag` — on macOS
`~/Library/Application Support`, elsewhere `$XDG_DATA_HOME` or
`~/.local/share`. `--index <dir>` overrides it, and so does
`$MANPAGE_RAG_INDEX`. A directory that does not exist is *created*, so a
typo produces an empty index and a server that answers every query with
nothing rather than an error; if you moved an index built before the
`man-rag` → `manpage-rag` rename, the old name is used while the new one is
absent and a line on stderr says so.

Nothing is indexed until something indexes it. Call `reindex_man_pages` with
no arguments, which walks this host's manual path and takes a few minutes,
or build the index out of band with `manpage-index`'s example above. Every
tool fails with the same instruction until then.

Diagnostics go to stderr — stdout carries protocol frames and nothing else.
`$MANPAGE_RAG_LOG` sets the filter and defaults to `warn`.

## Try it

All of this runs against the manuals already on your machine, and none of it
needs the server.

Show one page's structured record:

```bash
cargo run -p manpage-parser --example show -- /usr/share/man/man1/tar.1
```

Parse every page on the host and report coverage:

```bash
cargo run --release -p manpage-parser --example sweep
```

Dump the libmandoc syntax tree, for a file or for roff source lines:

```bash
cargo run -p manpage-parser --example ast -- '.Sh NAME' '.Nm tar' '.Nd an example'
```

Build a lexical index over the host:

```bash
cargo run --release -p manpage-index --example build -- /tmp/manpage-index
```

Then query what it built, by prose or by flag:

```bash
cargo run --release -p manpage-index --example build -- /tmp/manpage-index --query "extract an archive"
```

```bash
cargo run --release -p manpage-index --example build -- /tmp/manpage-index --flag tar:--strip-components
```

## manpage-parser

Parses both macro packages (`man(7)` and `mdoc(7)`), resolves `.so` aliases,
reads gzip and zstd, and lowers each page into per-heading chunks carrying the
flag tokens and flag/description pairs that exact lookup needs.

```rust
let roots = manpage_parser::man_roots(&[]);
let parser = manpage_parser::ManParser::new().with_include_roots(roots.clone());

for file in manpage_parser::discover(&roots) {
    let page = parser.parse(&file)?;
    println!("{} — {:?}", page.id, page.summary);
}
```

On this host `sweep` finds 27,142 pages across 19 manual roots and reads the
24,077 that survive duplicate resolution in ~23s with no failures, yielding
96,467 flag entries and 49,467 cross-reference edges. The 3,065 it passes over
are extra copies of a `(name, section)` an earlier manual root already
supplied — eight `node(1)`s, one per toolchain on the `MANPATH` — resolved the
way `man(1)` resolves them.

## manpage-index

Chunk-level BM25 (`tantivy`) over the parser's output, with exact flag, section
and heading matching; SQLite holds the prose, the flag entries, the `SEE ALSO`
graph and the fingerprints that make reindexing incremental. Lexical and
semantic result lists are fused by rank, so attaching a vector retriever later
changes no call sites.

```rust
let mut index = manpage_index::ManIndex::open("~/.cache/manpage-rag")?;
index.reindex(&[], false, &mut |done, total| eprintln!("{done}/{total}"))?;

for hit in index.search(&SearchRequest::new("throttle bandwidth per transfer"))? {
    println!("{}({}) {} — {}", hit.page_name, hit.section, hit.heading, hit.snippet);
}

let flag = index.lookup_flag(&FlagRequest::new("tar", "--strip-components"))?;
```

## Tests

```bash
cargo test --workspace
```

## Embeddings and hybrid search

`manpage-embed` imports [bge-small-en-v1.5](https://huggingface.co/BAAI/bge-small-en-v1.5)
from its ONNX export at build time with `burn-onnx`, which writes a 12-layer
BERT encoder as ordinary Burn code — there is no ONNX runtime to ship — and
stores the vectors in [`arroy`](https://docs.rs/arroy) over LMDB.

It depends on `manpage-index` rather than the reverse, implementing that crate's
`SemanticIndex` trait. So the lexical half never compiles a model: its tests
run in 15 seconds with no GPU and no weights on disk, and `ManIndex` is
lexical-only until a store is attached.

```rust
let store = VectorStore::open(&dir.join("vectors"), BgeSmall::new(&tokenizer)?)?;
let mut index = ManIndex::open(dir.join("index"))?.with_semantic(Box::new(store));
index.reindex(&[], false, &mut |done, total| eprintln!("{done}/{total}"))?;
```

This host's corpus comes to 321,757 passages: one per flag entry, plus
~900-byte overlapping windows over the prose of sections that have no flags.

The weights are not in the repository; see
[crates/manpage-embed/models/README.md](crates/manpage-embed/models/README.md). Without
them the workspace still builds and tests, with the encoder absent.

```bash
# What the embedding job comes to, without embedding any of it.
cargo run --release -p manpage-embed --example index -- --count

# Build the hybrid index over this host and query it.
cargo run --release -p manpage-embed --example index --features metal -- /tmp/manpage-rag

# Rank passages against queries the lexical index gets wrong.
cargo run --release -p manpage-embed --example probe --features manpage-embed/metal
```

There is deliberately no throughput command in that list any more. One used
to be documented here — `--bench 256` — and `probe.rs` stopped parsing it in
`cd46e4a` while this line stayed, so the table below is not reproducible by
anything in the tree. DESIGN.md §9.4 says where the figures came from and why
a replacement harness should not copy the old one.

Backends are a build flag and change only how long the first build takes —
every one of them agrees with the others to within 3.3e-07 absolute, measured
across all 98,304 components of 256 vectors (DESIGN.md §9.4.2):

| Feature | Passages/s on this Mac | 300,000 passages |
| --- | --- | --- |
| `metal` | 146.8 | ~34 min |
| `wgpu` (portable GPU) | 40.7 | ~2.1 h |
| `accelerate` (CPU + Apple BLAS) | 29.4 | ~2.8 h |
| `flex` (portable CPU, default) | 16.1 | ~5.2 h |

`metal`, `wgpu` and `vulkan` are one wgpu runtime with the shader compiler
swapped (MSL, WGSL, SPIR-V), so `wgpu` runs on any Metal, Vulkan or DX12 GPU
with no vendor SDK, and each platform has a faster native sibling. `flex` is
the default so a checkout builds anywhere. See DESIGN.md §9.4.

## License

Licensed under either of [Apache License 2.0](LICENSE-APACHE) or
[MIT](LICENSE-MIT) at your option. `Cargo.toml` has declared
`MIT OR Apache-2.0` since the first commit; the texts arrived with
DESIGN.md §54, which is the section about noticing that.

Unless you state otherwise, any contribution you intentionally submit for
inclusion in this work is dual licensed as above, with no additional terms.

### The model weights are not covered by that

A build with the weights on disk compiles the encoder **into the binary**, so
any binary you share from such a checkout redistributes
`BAAI/bge-small-en-v1.5` along with it. That is allowed — the model is MIT —
on the condition that its own copyright and permission notices travel with
the copy. They are in [`third-party/licenses/`](third-party/licenses/), with
the revision each one covers and where the text came from; release archives
carry them in `licenses/`. §54 is the check, including the part where this
project had asserted the licence without carrying it.
