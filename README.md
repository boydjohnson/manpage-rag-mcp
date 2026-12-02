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
  man-index/       tantivy + arroy + SQLite hybrid store, RRF ranker   [not started]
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

On this host the sweep reads 27,142 pages from 19 manual roots in ~28s with no
failures, yielding 128,081 flag entries and 60,248 cross-reference edges.

## Tests

```bash
cargo test --workspace
```
