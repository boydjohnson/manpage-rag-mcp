# man-rag-mcp — design

A local MCP server that gives an agent surgical access to the host's manual
pages: hybrid lexical + semantic search over per-heading chunks, exact flag
lookup, and the `SEE ALSO` cross-reference graph, with every tool response
bounded so a lookup costs tens of tokens rather than tens of thousands.

Target: MCP `2026-07-28` (compatible with `2025-11-25`), built on `rmcp`
(`tokio` + `rmcp-macros` + `schemars`).

## Status

| Crate | State |
| --- | --- |
| `man-parser` | **Implemented.** 27,142 pages on this host, 0 failures. |
| `man-index` | Not started. `tantivy` + `arroy` + SQLite, RRF ranking. |
| `man-embed` | Not started. Embedding provider trait + local backend. |
| `man-mcp-server` | Not started. `rmcp` stdio server, tools, resources, completions. |

## 1. Protocol and transport

- **stdio** is the primary transport (`transport::stdio`). Nothing may write to
  `stdout` except protocol frames: no `println!`, no logger defaulting to
  stdout. Diagnostics go to `stderr` or to MCP logging notifications
  (`context.peer.notify_log_message`).
- **Streamable HTTP** is optional, bound strictly to `127.0.0.1`, with
  DNS-rebinding host validation on.
- Capabilities in `get_info()`: `tools` (list + call), `resources` +
  `resources.templates`, `completions` (page names, sections, flag tokens).

## 2. What the host actually looks like

Every decision below is measured on this machine (macOS 27.2), because the
corpus is not what a Linux-shaped spec assumes.

| Measurement | Value |
| --- | --- |
| Manual roots on `manpath` | 19 |
| Pages discovered | 27,142 |
| `man(7)` macro package | 22,239 (81.9%) |
| `mdoc(7)` macro package | 4,903 (18.1%) |
| `.so` alias pages | ~1,000, of which ~150 point outside their own root |
| Pages under `/usr/share/man` | ~3,000 — a small minority |

Three consequences:

**Sections are not `1..=8`.** The corpus carries `3pm` (5,712 perl pages),
`3tcl`, `3x`, `3ssl`, `3o`, `1m` and `n` as well as the classic numbers. The
largest single section is `3` (9,322) and the second largest is `3pm`. So
`Section` is a string with a numeric *group* (`3pm`.group() == 3), and tool
filters accept both: `sections: [3]` matches `3pm`, `sections: ["3pm"]` does
not match `3`. A `u8` section would silently drop a fifth of the corpus.

**Pages are spread across the filesystem.** Homebrew (`/opt/homebrew/share/man`,
published as symlinks into the Cellar), the Xcode SDK, and per-language
toolchains hold most pages. Discovery reads `MANPATH`, then `manpath(1)`, then
platform defaults — never a hardcoded `/usr/share/man`.

**`man(7)` is the majority, not the exception.** This is the single most
important finding, because it rules out the obvious shortcut: `mandoc` ships a
Markdown writer, but `mandoc -T markdown` *rejects `man(7)` input*
(`BADARG: -Tmarkdown unsupported for man(7) input`). Normalizing via the
mandoc CLI's Markdown output would have covered 18% of this host.

## 3. Parsing: `libmandoc-rs`, not a hand-written roff parser

`man-parser` delegates roff to [`libmandoc-rs`](https://crates.io/crates/libmandoc-rs),
a safe Rust boundary around a pinned copy of libmandoc. It supplies an owned
AST with no pointers into the C parser, handles both macro packages plus `tbl`
and `eqn`, decodes gzip and zstd, and applies page-defined macros — which
matters because pod2man emits ~90 lines of its own macro definitions before
`.TH`, and 5,712 pages on this host are pod2man output.

Rejected alternatives:

- **A hand-written roff/mdoc parser.** The spec's original plan. Tractable for
  `man(7)`'s small macro set, much less so for mdoc, `tbl`, `eqn`, and
  page-defined macros. Not worth re-deriving when a pinned libmandoc is
  available behind a safe API.
- **Shelling out to `mandoc -T markdown`.** mdoc-only; see above.
- **Shelling out to `mandoc -T utf8`.** Universal, and bold/italic survive as
  backspace overstrike, but the text is reflowed to a fixed width and the
  semantic macro identity is gone — no way to tell `.Fl` from prose.
- **`mant-engine` / `mant-codec`** (the rest of the ManT project, same authors
  as `libmandoc-rs`). These are a complete competing document model: semantic
  IR, outline and query layers, versioned protocol responses. Adopting them
  would mean adopting someone else's chunk model, which is the one thing this
  project most needs to own. `libmandoc-rs` alone is the right layer.

`libmandoc-rs` vendors C, so builds need a C toolchain. Accepted.

### 3.1 What `libmandoc-rs` does *not* do

Four gaps sit between its AST and a useful chunk, each one a silent-data-loss
bug if missed. All four are covered by tests in `crates/man-parser/tests/parse.rs`.

1. **`man(7)` text keeps its roff escapes.** libmandoc processes escapes for
   mdoc during parsing, but `man(7)` text nodes arrive raw: git(1) reads
   `git \- the stupid content tracker` and `[\-v | \-\-version]`. Indexing that
   verbatim is the most effective possible way to make `lookup_flag("--version")`
   miss. `roff::decode` handles dashes, font and size escapes, zero-width
   escapes, and named special characters (via the crate's own catalog, falling
   back to the name rather than dropping text). It is idempotent, so mdoc text
   can go through it too — and must, since mdoc `Fl` arguments still arrive as
   `\-auto-compress`.

2. **`NormalizedSection` is mdoc-only, and has no `OPTIONS`.** For `man(7)` the
   section is always `None`. And because mdoc convention documents options
   inside `DESCRIPTION`, mdoc has no `OPTIONS` variant — a page with an
   `OPTIONS` heading comes back `Custom`, which is exactly the heading agents
   ask for most. So the raw heading text decides and the normalized section is
   the fallback, with aliases folded (`RETURN VALUE` → `RETURN VALUES`,
   `EXIT CODES` → `EXIT STATUS`) and unknown headings passed through uppercased.

3. **`.Fl` supplies exactly one dash — never conditionally.** The long-option
   idiom is `.It Fl a , Fl Fl auto-compress`, which libmandoc collapses into a
   single `Fl` whose argument text is `\-auto-compress`. Decoding gives
   `-auto-compress`; the macro's own dash makes it `--auto-compress`. Prepending
   a dash only when the text has none yet — the obvious-looking guard — turns
   every long option in the corpus into a single-dash spelling nothing matches.

4. **`man(7)` font alternation concatenates its arguments.** `.BR rsyncd.conf (5),`
   is `rsyncd.conf(5),` and `.BR \-\-exclude = PATTERN` is `--exclude=PATTERN`.
   Joining those with spaces costs nearly every `man(7)` cross reference, since
   `man(7)` has no `.Xr` and refs exist only as `name(section)` prose. Fixing
   this alone took see-also edges from 49,054 to 60,248.

### 3.2 Flag/description pairing

`lookup_flag` needs the flag *and* the prose that documents it, which real pages
express four different ways:

- mdoc `Bl -tag` / `It` — head is the term, body the description.
- `man(7)` `.TP` / `.TQ` — likewise.
- pod2man `.IP` — likewise, for the 5,712 `3pm` pages.
- **docbook `term`-then-`.RS`** — git(1) and anything generated from asciidoc.
  Only the *first* term is a bare text sibling of its `.RS` block; every later
  one is wrapped in a `.PP`, so the term is that block's last line and the
  `.RS` is the *parent's* next sibling. Matching only the bare-sibling case
  finds exactly one option per page and silently drops the rest (git(1): 1
  entry instead of 25). `.RS 4` also carries an indent amount in its head,
  which renders as a stray `4` in the prose if not suppressed.

Section 2/3 pages have no flags; their equivalent is `.Dv O_CLOEXEC`,
`.Er EINVAL`, `.Ev PATH`, which are harvested into the same field so
`lookup_flag` answers for them too.

### 3.3 `.so` alias pages

~1,000 pages are a single `.so` line (`umask.1` → `builtin.1`). Policy is
caller-chosen:

- **Trusted tree (default).** The host's own manual pages, resolved the way
  `man(1)` resolves them. Required in practice: Homebrew publishes every page
  as a symlink, and a symlink-refusing policy leaves 11% of the corpus empty.
- **Untrusted tree** (`ManParser::untrusted()`), for a tree from elsewhere — a
  container image, an uploaded tarball. Includes are confined to the page's own
  manual root and may not traverse symlinks out of it.

Either way, an alias that cannot be resolved is recorded as an `alias_target`
edge rather than returned as an empty page.

### 3.4 Measured result

```
27,142 pages in 28.5s (1.0 ms/page, release)
parsed            27,142 (100.0%)
failed                 0 (0.0%)
no chunks            163 (0.6%)   — 154 of them recorded .so aliases
no NAME chunk        710 (2.6%)
flag entries     128,081
flag tokens      170,970
see-also edges    60,248
```

Known gaps, all corpus properties rather than parser defects:

- **12.3% of pages yield no one-line summary.** Sampling shows these are pages
  whose `NAME` genuinely contains only the program name with no summary in the
  source at all (macOS daemon pages: `.Nm coreaudiod` and nothing else). There
  is nothing to extract. `get_see_also`'s `one_line_summary` must therefore be
  optional.
- `tbl` and `eqn` content is indexed as text, not as structure.

## 4. Data model

```rust
Section(String)                  // "1", "8", "3pm", "n"; .group() -> Option<u8>
ManPageId   { name, section, path }
ManRef      { name, section }
FlagEntry   { entry_id, flags, term, body }
ManSectionChunk {
    chunk_id, page_name, section,
    heading, heading_raw,         // canonical, and as the page spelled it
    flags, flag_entries,          // exact-match tokens, and their prose
    body, see_also,
}
ManPage { id, title, summary, os, date, macro_set,
          headings, chunks, see_also, alias_target, diagnostic_count }
```

`chunk_id` is `blake3(name, section, heading, anchor)` truncated to 24 hex
chars, with field separators so concatenations cannot collide. Editing a page's
prose must not change its id; moving a heading must.

Incremental reindexing uses `ManFile { size, mtime }` for the cheap check and
`content_hash()` when mtime moved but bytes may not have.

## 5. Storage (`man-index`, not yet built)

Single local directory, three engines:

1. **`tantivy`** — BM25 full text plus exact token fields (`flags`,
   `page_name`, `section`, `heading`, `body`).
2. **`arroy`** (LMDB-backed) — dense chunk embeddings for intent queries.
3. **SQLite / `libSQL`** — page metadata, `see_also` edges, file size/mtime/hash
   for incremental reindexing, section lookup tables.

Ranking fuses lexical and semantic hits with Reciprocal Rank Fusion. The
embedding model sits behind a `man-embed` trait so it can be swapped without
rebuilding the lexical index or the chunk schema.

## 6. MCP tools

Small, orthogonal, token-frugal. Every response is bounded and says so when
truncated.

| Tool | Input | Output |
| --- | --- | --- |
| `search_man` | `query`, `sections?`, `headings?`, `limit?` (default 6, clamped 1..=20) | ranked compact hits: `page_name`, `section`, `heading`, `flags`, `score`, `chunk_uri`, snippet |
| `get_man_section` | `name`, `section?`, `headings`, `max_chars?` (default 8,000) | requested sections, available headings, `see_also`, explicit truncation flag |
| `lookup_flag` | `name`, `section?`, `flag` | exact matching flag entries, plus near matches when there is no exact hit |
| `get_see_also` | `name`, `section?` | `(target_name, target_section, exists_locally, one_line_summary?)` |
| `reindex_man_pages` | `paths?`, `force?` (default incremental by mtime/hash) | counts indexed/updated/skipped/removed + duration; progress notifications during long rebuilds |

With `headings` empty, `get_man_section` returns `NAME` + `SYNOPSIS` + summary
rather than an unbounded dump.

## 7. MCP resources

- `man://{section}/{name}` — normalized page summary + section index
  (`text/markdown`).
- `man://{section}/{name}/{heading}` — that exact section (`text/markdown`).
  Spaces in headings become underscores: `man://8/mount/EXIT_STATUS`.
- `man://index/stats` — index health, page count per section, embedding model
  id, last update (`application/json`).

## 8. Open questions for `man-index`

1. Chunk granularity for embeddings: whole heading, or per `FlagEntry`?
   `OPTIONS` on tar(1) is 25 KB and 87 entries, far too large for one vector;
   per-entry embedding is ~128,000 vectors corpus-wide.
2. Whether `flags` needs its own exact-match index separate from the BM25 field,
   given 170,970 tokens and the need for `-xzf`-style cluster matching.
3. Whether cluster flags (`-xzf`) should be expanded at index time or match
   time.
4. Embedding backend: Candle vs ONNX, and which model, given 27k pages must
   embed in a tolerable first-run time.
