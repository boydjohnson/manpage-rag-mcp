# man-rag

A local MCP server giving agents surgical access to the host's manual pages:
hybrid search over per-heading chunks, exact flag lookup, and the `SEE ALSO`
cross-reference graph — with bounded responses, so a lookup costs tens of
tokens instead of dumping a 25 KB `OPTIONS` section.

See [DESIGN.md](DESIGN.md) for the data model, the MCP tool surface, and the
measurements behind the parsing decisions.

## Layout

```
crates/
  man-parser/      roff/mdoc -> structured ManPage & ManSectionChunk   [implemented]
  man-index/       BM25 + SQLite + RRF; vectors pending man-embed      [implemented]
  man-embed/       embedding provider trait + local backend            [not started]
  man-mcp-server/  rmcp server binary (stdio + optional HTTP)          [not started]
```

Building needs a C toolchain: `man-parser` depends on `libmandoc-rs`, which
vendors a pinned copy of libmandoc.

## man-parser

Parses both macro packages (`man(7)` and `mdoc(7)`), resolves `.so` aliases,
reads gzip and zstd, and lowers each page into per-heading chunks carrying the
flag tokens and flag/description pairs that exact lookup needs.

```rust
let roots = man_parser::man_roots(&[]);
let parser = man_parser::ManParser::new().with_include_roots(roots.clone());

for file in man_parser::discover(&roots) {
    let page = parser.parse(&file)?;
    println!("{} — {:?}", page.id, page.summary);
}
```

### Try it

Show one page's structured record:

```bash
cargo run -p man-parser --example show -- /usr/share/man/man1/tar.1
```

Parse every page on the host and report coverage:

```bash
cargo run --release -p man-parser --example sweep
```

Dump the libmandoc syntax tree, for a file or for roff source lines:

```bash
cargo run -p man-parser --example ast -- '.Sh NAME' '.Nm tar' '.Nd an example'
```

On this host the sweep finds 27,142 pages across 19 manual roots and reads the
24,077 that survive duplicate resolution in ~23s with no failures, yielding
96,467 flag entries and 49,467 cross-reference edges. The 3,065 it passes over
are extra copies of a `(name, section)` an earlier manual root already
supplied — eight `node(1)`s, one per toolchain on the `MANPATH` — resolved the
way `man(1)` resolves them.

## man-index

Chunk-level BM25 (`tantivy`) over the parser's output, with exact flag, section
and heading matching; SQLite holds the prose, the flag entries, the `SEE ALSO`
graph and the fingerprints that make reindexing incremental. Lexical and
semantic result lists are fused by rank, so attaching a vector retriever later
changes no call sites.

```rust
let mut index = man_index::ManIndex::open("~/.cache/man-rag")?;
index.reindex(&[], false, &mut |done, total| eprintln!("{done}/{total}"))?;

for hit in index.search(&SearchRequest::new("throttle bandwidth per transfer"))? {
    println!("{}({}) {} — {}", hit.page_name, hit.section, hit.heading, hit.snippet);
}

let flag = index.lookup_flag(&FlagRequest::new("tar", "--strip-components"))?;
```

### Try it

```bash
cargo run --release -p man-index --example build -- /tmp/man-index
```

Then query the index it built:

```bash
cargo run --release -p man-index --example build -- /tmp/man-index --query "extract an archive"
```

```bash
cargo run --release -p man-index --example build -- /tmp/man-index --flag tar:--strip-components
```

## Tests

```bash
cargo test --workspace
```
