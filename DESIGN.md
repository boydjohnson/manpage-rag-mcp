# manpage-rag-mcp — design

A local MCP server that gives an agent surgical access to the host's manual
pages: hybrid lexical + semantic search over per-heading chunks, exact flag
lookup, and the `SEE ALSO` cross-reference graph, with every tool response
bounded so a lookup costs tens of tokens rather than tens of thousands.

Target: MCP `2026-07-28` (compatible with `2025-11-25`), built on `rmcp`
(`tokio` + `rmcp-macros` + `schemars`).

## Status

| Crate | State |
| --- | --- |
| `manpage-parser` | **Implemented.** 33,982 files discovered on this host, 16,292 pages after folding the three kinds of duplicate, 0 failures. |
| `manpage-index` | **Implemented.** BM25 + SQLite + rank fusion over both retrievers. |
| `manpage-embed` | **Implemented.** bge-small-en-v1.5 via `burn-onnx`, 224,085 passages in `arroy`. |
| `manpage-mcp-server` | **Implemented.** `rmcp` 3.12 stdio server: eight tools, two resource templates, completions, progress notifications. |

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
| Manual roots on `manpath` | 20 |
| Files discovered | 33,982 |
| Pages after shadowing and alias folding | 20,491, answering to 30,890 names |
| `man(7)` macro package | 22,239 (81.9%) |
| `mdoc(7)` macro package | 4,903 (18.1%) |
| `.so` alias pages | 3,661, of which 75 point outside every manual root (§3.3) |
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

`manpage-parser` delegates roff to [`libmandoc-rs`](https://crates.io/crates/libmandoc-rs),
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
bug if missed. All four are covered by tests in `crates/manpage-parser/tests/parse.rs`.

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
   this alone took see-also edges from 49,054 to 60,248 across the
   unresolved corpus.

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

**A stub is a name, not a page.** Resolving the include is not enough on its
own: it makes `dir(5)` and `dirent(5)` two pages holding the same bytes, which
is §3.4's duplicate problem arriving by another route. 3,665 of this host's
24,077 indexed pages were such stubs — 15% of the corpus, 26,870 chunks and
8,120 flag entries of it a second copy of something already indexed. So
`resolve()` folds a stub into the group of the page it sources, exactly as it
folds a symlink, and the stub contributes a name rather than a page.

Three things decide what counts as a stub, and each of them is a case the
first draft got wrong:

- **One directive and nothing else.** A page that sources another *and* has
  prose of its own is a page, not a name for the target — so the fold needs
  exactly one `.so` in the file, not merely one at the top. The reader gives
  up past 4 KiB, which no real stub approaches.
- **The manual root first, then the page's own directory.** `man(1)` resolves
  `.so man1/ncctl.1` relative to the manual root because that is the directory
  it runs in. Resolving relative to the stub instead finds nothing, and "finds
  nothing" is indistinguishable from a dangling include.
- **A target outside every root is still a target.** 79 pages here point at
  `../../../../System/Library/Filesystems/acfs.fs/...` — real 19–23 KB pages
  that no manual root contains, and they had been indexed as pages with no
  chunks. When no group owns the target, the stub group *becomes* the target:
  it keeps its own names and takes the target's path, size and mtime, so the
  content is indexed once under the name the manual publishes it as.

A stub whose target genuinely does not exist, or that points at itself, keeps
its names and stays a page, which is the pre-existing `alias_target` behaviour
above.

**The fingerprint cannot see this.** A reindex skips a file whose size and
mtime are what was recorded, and a new stub beside an untouched page changes
neither: the page it names is byte-for-byte what it was. The names are written
only when the page is written, so an incremental reindex would have removed the
stub's own row and never added its name anywhere — the alias would vanish
rather than move. So `reindex` compares the recorded names against the group's
as well, and a page whose names moved is reindexed even though its bytes did
not. This was already wrong for symlinks before `.so` existed; a symlink added
beside an unchanged page had the same fate.

### 3.4 Shadowed duplicates resolve like `man(1)`

This host carries eight copies of `node(1)` and three each of `jq(1)`,
`leaks(1)` and `magic(5)` — one per toolchain on the `MANPATH`. 3,065 of the
27,142 discovered files are duplicates of a `(name, section)` some earlier
manual root already supplied.

`resolve()` keeps the first in manpath order, which is exactly the page
`man node` would show. Two reasons it has to happen before indexing:

- **Token cost.** Eight near-identical hits for one question is eight times
  the context for no extra information.
- **Honest ids.** A `chunk_id` is a hash of `(name, section, heading, anchor)`
  with no path in it, so duplicate pages produce *identical* ids. Left to
  collide they silently overwrite each other on insert, and the index ends up
  holding whichever copy happened to be parsed last under an id that looks
  stable. Resolving first is what makes the path's absence from the hash safe.

Shadowed files are reported as a count, not hidden: `ReindexReport.shadowed`.
That count is doing more work than it looks: §10.5 measures what is inside it
and finds two different things — 2,948 files that are a byte-identical copy of
a sibling, which this section is right to discard, and 285 that are a
*different page under the same name*, which it is not. Re-admitting the second
group is what withdraws the guarantee in the bullet above, and the proposal
pays for it by hashing the passage text instead of the name.

#### Three kinds of duplicate, and three folds

Shadowing is only the first of them, and for a long time the other two were
being counted as "the manual is untidy". A duplicate can be:

1. **One file reached by two names** — a symlink. Folded by inode, which
   `resolve()` has always done: Homebrew publishes every page as a symlink.
2. **One file included by another** — a `.so` stub. Folded by include target
   (§3.3): 3,661 pages on this host, 15% of the corpus.
3. **Two files holding the same bytes.** Folded by content hash, and invisible
   to both of the above because the files share neither an inode nor an
   include.

The third is the largest. After §3.3's fold left 20,491 pages, only **15,937
of them hold distinct bytes**: 4,554 pages — 22.2% — were a second copy of
something already indexed.

| | before | after | |
| --- | --- | --- | --- |
| pages | 20,491 | 15,937 | −4,554 (−22.2%) |
| chunks | 143,868 | 112,927 | −21.5% |
| passages (vectors) | 285,875 | 215,410 | −24.6% |
| flag entries | 88,798 | 75,747 | −14.7% |
| SEE ALSO edges | 38,826 | 30,212 | −22.2% |
| names reaching a page | 30,890 | 30,890 | **0** |
| of those, aliases | 10,399 | 14,953 | +4,554 |

The last two rows together are the check: every name still reaches a page, and
exactly the folded pages became aliases instead. The store reports 215,410
vectors against a parse that counts 215,410 passages, so `forget_chunks`
dropped precisely the 70,465 that went away and no more — worth checking
rather than assuming, which is what `examples/store.rs` is for.

Both columns here were measured with shadowing still applied, which is what
makes them a measurement *of the fold*. The corpus is now 16,292 pages,
because §10.5 stopped discarding the 355 pages that share a `(name, section)`
with another and do not share its bytes. Those 355 are the only difference:
`host` still resolves to exactly these 15,937.

It is how several projects document a family of functions — one page, copied
once per member, with no link between the copies:

| pages | folds into | |
| --- | --- | --- |
| 117 | `curs_sp_funcs(3x)` | ncurses' `beep_sp`, `flash_sp`, … in `3x` |
| 64 | `rpc(3n)` | the RPC `auth*` and `clnt*` families |
| 42, 35, 31, 28 | four Tcl/Tk pages | `Tcl_FSAccess`, `Tcl_Close`, `Tk_Attributes`, … |
| 33 | `xdr(3)` | the `xdr_*` family |
| 28 | one XPC page | the `xpc_*` family |

Those names are not invented by the fold: all 117 ncurses files declare
`.TH curs_sp_funcs 3X` and all 64 RPC files declare `.TH RPC 3N`, so the
surviving page is named what `man beep_sp` already shows. Reading `.TH` off
the document rather than off the filename is §3.3's rule, and this is the same
rule applied to a third kind of duplicate.

And it is not only storage. The per-page cap (§5.3) cannot help when the
duplicates *are* different pages, so before this a query matching one of those
families could return six hits carrying one text — six times the context for
no extra information, which is the first bullet above happening in a form that
bullet could not see. Afterwards it returns one page answering to 117 names.

On the labelled set, recall@6 and MRR@6 over the 74 cases:

| | lexical | hybrid |
| --- | --- | --- |
| after §3.3's `.so` fold | 55.4% / 0.441 | 77.0% / 0.594 |
| after this fold | 55.4% / 0.439 | **78.4% / 0.598** |

One case back, and it is the one §3.7.13 had to give up: "which shared
libraries does this binary need", which that section explained as `otool(1)`
and `otool-classic(1)` being two copies with two chances at a top six. The
`.so` fold took one of those chances away and left the case at rank 7; this
fold removes 4,554 competitors and it returns. Nothing was tuned to make that
happen and the labelled set was not consulted until afterwards — which is the
only reason the agreement between the two sections means anything.

Two costs, both small. Discovery now hashes files, which takes it from 1.8s to
4.3s — bounded by hashing only within a size group, because most files have a
length nothing else shares. And the fold crosses sections, so a content
published as both `termcap(3)` and `curs_termcap(3x)` keeps one canonical
section; exactly one content on this host does that, and a `section_group`
filter still matches it because `Section::matches_group(3)` is true of `3x`.

### 3.5 Measured result

Over the resolved corpus, which is the population the index holds:

```
20,491 pages in 15.7s (0.8 ms/page, release)
discovered        33,982 — 3,092 shadowed, 10,399 folded into 3,661 .so stubs
                           and symlinks (§3.3)
parsed            20,491 (100.0%)
failed                 0 (0.0%)
no chunks             13 (0.1%)
no NAME chunk        552 (2.7%)
flag entries      88,798
flag tokens      123,364
see-also edges    38,826
```

The parser's totals and the index's agree exactly, which is the check that
matters: a `chunk_id` or `entry_id` collision shows up as nothing but a
shortfall on one side.

Known gaps, all corpus properties rather than parser defects:

- **12.3% of pages yield no one-line summary.** Sampling shows these are pages
  whose `NAME` genuinely contains only the program name with no summary in the
  source at all (macOS daemon pages: `.Nm coreaudiod` and nothing else). There
  is nothing to extract. `get_see_also`'s `one_line_summary` must therefore be
  optional.
- `tbl` and `eqn` content is indexed as text, not as structure.

### 3.6 Alias names are pages, and dropping them was silent

`discover` returns a file once per `(name, section)` it is published under.
It used to return it once per *file*, deduplicated on the canonicalized real
path, and that was wrong in a way nothing detected for three commits.

The manual has always used links to publish one page under several names:

```
slogin.1   -> ssh.1          tar.1    -> bsdtar.1
ldapadd.1  -> ldapmodify.1   nano.1   -> pico.1
bunzip2.1  -> bzip2.1        nclist.1 -> ./ncctl.1
```

Keyed on the real path, exactly one name per file survived — whichever
`readdir` happened to return first. This host's index therefore held
**`slogin(1)` and no `ssh(1)`**, `ldapadd(1)` and no `ldapmodify(1)`,
`pico(1)` and no `nano(1)`, `bsdtar(1)` and no `tar(1)`, and no member of the
`bzip2` family at all. Fifteen names were missing from `/usr/share/man/man1`
alone, and the two most-asked-about commands in any manual were two of them.

Nothing caught it because nothing looked wrong. `failed` was 0, the parser's
totals and the index's agreed exactly (§3.5), and `man ssh` worked fine on the
host. The only symptom was an answer that was never there — which is the
failure mode this whole crate exists to avoid, and it was sitting in the
corpus the entire time the ranking was being tuned. It surfaced only when the
labelled set (§10) scored a case against `ssh(1)` and the harness reported
the page as absent from the host, which it plainly was not.

Keying on `(name, section, real path)` keeps both jobs straight: the same
bytes under the same name reached through two roots is one page, which is what
Homebrew's Cellar symlinks need; under two names it is two pages, which is
what the manual means. `resolve` (§3.4) then applies manpath precedence as
before, and picks `/usr/share/man/man1/ssh.1` over the Xcode SDK's copy.

Deduplicating on `(name, section, real path)` recovers the names, and that
was the first fix. It was not enough: the corpus grew 28% to 30,890 pages,
almost all of it section 3 and `3ssl`, and the duplication showed up in a
result set:

```
=== "compare two strings ignoring case"
  strcasecmp(3)  strcasecmp_l(3)  strncasecmp(3)  strncasecmp_l(3)
```

Four of six slots are one file under four names. Before, the answer was not
in the corpus; after, it was there four times. Both are wrong, and the worst
case is not `strcasecmp`: OpenSSL publishes one ASN.1 macro page under **441
names**, so a naive fix puts 441 identical pages in the index.

### 3.7 One page, many names

A page is now indexed once, under the name it declares, with its other names
recorded as claims (§10.5) and resolvable.

`resolve` returns a [`PageGroup`](crates/manpage-parser/src/discover.rs) — the one
file to parse, and every `(name, section)` it is published under. The two
notions of sameness stay separate: aliases group *into* a page, shadowed
copies are excluded *between* pages.

**The page settles its own name.** A manual page states what it is called, in
`.Dt` (mdoc) or `.TH` (man), and that is the only authority worth trusting
over `readdir` order:

| File walked | Names | Declares | Canonical |
| --- | --- | --- | --- |
| `ssh.1` | ssh, slogin | `SSH` | `ssh(1)` |
| `bsdtar.1` | bsdtar, tar | `TAR` | `tar(1)` |
| `ldapmodify.1` | ldapmodify, ldapadd | `LDAPMODIFY` | `ldapmodify(1)` |
| `OSSL_ALLOWED_…_free.3ssl` | 441 names | `X509_DUP` | `X509_dup(3ssl)` |

Matching is case-insensitive because the declaration is conventionally upper
case and the filename is not, but the *filename's* case is what is kept, so
`DBI(3pm)` does not become `dbi(3pm)`. A page that declares no title, or one
that is none of its own names, falls back to the first name in manpath order.

The name has to be settled **before lowering**, not corrected afterwards,
because every `chunk_id` and `entry_id` hashes it (§4). Renaming a page after
the fact would mean recomputing ids from anchors the chunks no longer carry.
So `ManParser::parse_group` reads the title off the parsed document and
lowers once, with the right identity: nothing is parsed or lowered twice, and
`bsdtar.1` is parsed as `tar(1)` from the start.

Aliases go into the searchable name fields as well as the table, because
`get_man_section("slogin")` resolving is not enough — an agent that reads
`slogin` in a script and searches for it has to land on ssh(1) too.

### 3.7.1 Measured

| | pages | chunks | cases scored | skipped | recall@6 | MRR@6 |
| --- | --- | --- | --- | --- | --- | --- |
| original, with the bug | 24,077 | 170,192 | 69 | 5 | 47.8% | 0.351 |
| dedupe by name+path | 30,890 | 224,990 | 74 | 0 | 44.6% | 0.324 |
| **alias table** | **24,077** | **170,192** | **74** | **0** | **45.9%** | **0.328** |

The alias table has the name coverage of the second row at the size of the
first: 24,077 pages answering to 30,890 names, 6,813 of them aliases. Every
label in the set is answerable (`skipped` 0, which is the check that the fix
worked), 22% fewer chunks than the naive fix, and one more case found.

Recall is *lower* than the original 47.8% because that number was computed
over 69 cases, not 74 — the five the buggy corpus could not answer have been
added to the denominator, and all five are hard. Comparing the two rates
directly would be comparing different questions, which is the mistake the
`skipped` count exists to prevent.

Lookups behave:

```
ssh, slogin        -> ssh(1)
tar, bsdtar        -> tar(1)
ldapadd            -> ldapmodify(1)
strncasecmp_l      -> strcasecmp(3)
SXNET_free         -> X509_dup(3ssl)      (one of its 441 names)
```

The names live in `claims`, one row per `(environment, name, section)`, which
§10.5 explains; until environments existed they lived in a `page_names` keyed
by `(name, section)` alone. Opening an index written before that table
existed used to backfill each page's own name, because `CREATE TABLE IF NOT
EXISTS` would otherwise leave it empty while every lookup joined through it
and a perfectly good index would answer nothing. That backfill is gone:
content-addressed ids mean an older index is refused outright rather than
adapted, for the reason §10.5 gives.

### 3.7.2 What this did not fix

A bare `tar` does not find `tar(1)`:

```
=== "tar"
  tar(n)  KEYWORDS        <- Tcl
  tar(n)  NAME
  Archive::Tar(3pm)  NAME
  ...                     <- tar(1) is not in the six
```

This is not the alias work: the original index returns exactly the same six,
and `bsdtar` now reaches `tar(1)` at rank 1, so the names are indexed and
matching. It is BM25 field-length normalization again, the same mechanism as
§5.2 — `tar(n)` has one name in its field and a short body, `tar(1)` has two
names and the longest OPTIONS section on the host.

It is the sharpest form of the section-authority problem in §10.3: a corpus
two-thirds section 3 has no notion that `grep(1)` is a likelier answer than
`gh-search-repos(1)`, or that `tar(1)` beats Tcl's `tar(n)`. `page_name_exact`
exists, is populated, and is never queried — an obvious hook for a
constant-score clause on exact name matches, by analogy with the flag
clauses. Obvious is what the labelled set is for, so it is measured next
rather than asserted here.

**Resolved in §3.7.6, and not by either of those.** The section prior of
§3.7.5 did not move `tar` at all, because `tar(1)` was not among the
candidates to reorder: the over-fetch window was too narrow to contain it.
Widening the window put `tar(1)` at rank 1. The `page_name_exact` hook was
measured too (§3.7.5) and lost — it costs MRR, because half the English
language is a page name on this host.

### 3.7.3 The semantic half, and the set's noise floor

The alias corpus rebuilt with embeddings — 24,077 pages, 170,192 chunks,
96,467 flag entries, 7,447s on `metal`, `index/` 343 MB and `vectors/` 1.2 GB,
the same footprint as §9.5.3's build. (That build took 6,573s for the same
page and chunk count; this one shared the machine with other work for part of
the run, so the difference is contention, not the alias table.)

| | scored | found | recall@6 | MRR@6 |
| --- | --- | --- | --- | --- |
| lexical | 74 | 34 | 45.9% | 0.314 |
| **hybrid** | **74** | **44** | **59.5%** | **0.422** |
| delta | | +10 | +13.5pp | +0.108 |

Fusion earns its keep again: 13 cases found only with the semantic half, 3
lost to it, 15 re-ranked. Query cost is 4 ms lexical against 47 ms hybrid.

Against §10.1's pre-alias hybrid — 65.2% and 0.453 — this reads as a
regression, and the denominator is only part of it. Of the five cases the
buggy corpus could not answer, hybrid now finds two (`forward a local port
over ssh`, `compare two strings ignoring case`). So on the 69 cases both
corpora can answer it finds 42 where it found 45: four lost against one
gained.

The four are not a ranking change. `create a pipe between two processes`,
`follow the redirect instead of getting the 301`, `make a file readable by
everyone` and `pick up a download where it left off` each had the right page
sitting at a fused score of 1/(60+1), tied with two to four other
candidates, and the tie moved. Two mechanisms moved it, both bookkeeping:

- 4,896 of 170,192 chunk ids changed (2.9%) — the groups whose canonical
  name is not the first filename walked — and ties in fusion fall to
  whichever chunk id sorts first.
- `page_name` gained 6,813 alias tokens, which changes that field's average
  length and so every page's BM25 name score, `chmod(1)`'s included.

The real finding is the tie itself. In a 170,192-chunk corpus the two lists
barely overlap, so nearly every hit carries 1/(60+rank) from exactly one of
them: `create a pipe between two processes` returns six hits holding four
distinct scores, and `make a file readable by everyone` four hits at 0.0164
or 0.0161. The top six is settled by tie-breaks more than by either
retriever. §3.7.4 took that apart by measuring it directly, and two of the
three sentences above turned out to be wrong: the tie-break is worth ±1 case
of recall, not ±4 — the other three moved cases belong to the `page_name`
field-length shift — and the fix was the fusion weights after all, since
unequal weights are what stop the collision happening. What survives is that
half the returned hits were being ordered by a hash, and that it cost 0.022
of MRR.

### 3.7.4 Breaking the ties: what the sweep said

Ten fusion rules against the labelled set on the same corpus, `--sweep`:

| fusion | found | recall@6 | MRR@6 | tied cases | tied hits |
| --- | --- | --- | --- | --- | --- |
| baseline, equal weights, ties on the id | 44 | 59.5% | 0.422 | 53 | 218 |
| **default: lexical 0.8, semantic 1.0** | **44** | **59.5%** | **0.432** | **0** | **0** |
| equal weights, ties on confidence | 44 | 59.5% | 0.421 | 53 | 218 |
| ties to lexical (semantic 0.999) | 44 | 59.5% | 0.407 | 0 | 0 |
| ties to semantic (lexical 0.999) | 43 | 58.1% | 0.429 | 0 | 0 |
| `k` 10, ties on the id | 44 | 59.5% | 0.424 | 53 | 228 |
| `k` 10, ties to lexical | 44 | 59.5% | 0.408 | 0 | 0 |
| `k` 240, ties to lexical | 44 | 59.5% | 0.405 | 0 | 0 |

Four things, and the first two correct §3.7.3.

**The ties are pervasive.** 53 of the 74 cases came back holding tied hits,
218 of the ~444 returned hits in all: close to half the ranking was being
ordered by a hash of a chunk's identity.

**They are also cheap.** The two rows that differ only in which list wins a
collision — `ties to lexical` and `ties to semantic`, an epsilon of weight
either way, which reorders nothing else — differ by **one case and 1.4 points
of recall**. §3.7.3 read the alias corpus's four moved cases as a tie-break
noise floor of ±4; measured directly it is ±1 on recall, and the other three
belong to that section's second mechanism, the `page_name` average field
length. The tie shows up in MRR instead, where the same two rows differ by
0.022 — which is the expected shape: a tie *inside* the returned six changes
the order of the window, not its membership, and recall@6 only asks about
membership.

**Confidence tie-breaking does nothing.** Rescaling each retriever's own
scores within the query and preferring the more confident candidate moved
MRR by -0.001 and not one case. The reason is in the mechanism: the ties
that arise are mostly between candidates near the top of their own list, and
rescaling puts every list's best at 1.0, so the blind spot is most of the
population. The code is kept because `--sweep` is how this gets re-asked on a
corpus where the lists overlap more, not because it earns its place here.

**`k` is not a lever.** 10, 60 and 240 all score 44 cases. `k` damps the top
of each list, and a cross-list collision is immune to it by construction —
`w/(k+r)` is the same number on both sides whatever `k` is.

So the weights are the only real knob, and `--weights` scans the ratio:

| lexical/semantic | found | recall@6 | MRR@6 | tied hits |
| --- | --- | --- | --- | --- |
| 1.00 / 0.50 | 39 | 52.7% | 0.377 | 0 |
| 1.00 / 0.70 | 39 | 52.7% | 0.384 | 0 |
| 1.00 / 0.90 | 40 | 54.1% | 0.384 | 4 |
| 1.00 / 0.95 | 44 | 59.5% | 0.395 | 0 |
| 1.00 / 1.00 | 44 | 59.5% | 0.422 | 218 |
| 0.95 / 1.00 | 43 | 58.1% | 0.432 | 0 |
| 0.90 / 1.00 | 44 | 59.5% | **0.432** | 0 |
| 0.85 / 1.00 | 44 | 59.5% | **0.432** | 0 |
| **0.80 / 1.00** | **44** | **59.5%** | **0.432** | **0** |
| 0.70 / 1.00 | 44 | 59.5% | **0.432** | 0 |
| 0.50 / 1.00 | 44 | 59.5% | 0.429 | 0 |

The scan is asymmetric, and that is the finding: taking 20% off the *semantic*
list costs five cases, taking 20% off the *lexical* list costs none and gains
0.010 MRR. On these intents the semantic half is simply the better retriever,
which the lexical-versus-hybrid gap (45.9% against 59.5%) already said.

**0.8 / 1.0 is now the default**, chosen for being the middle of a plateau
rather than a peak: 0.70, 0.80, 0.85 and 0.90 all score identically. A single
best row on 74 cases, where one case is 1.4 points, would not have been worth
acting on; five adjacent settings agreeing is.

It demotes the lexical list harder than it looks — `0.8/(60+1)` sits between
`1/(60+16)` and `1/(60+17)`, so the semantic list's first sixteen hits
outrank the lexical list's best. Three things make that survivable: a chunk
both retrievers found still beats either alone, flag queries never build a
semantic list at all (§9.5.2), and the plateau says the ratio is not
balanced on a knife edge.

The honest caveat is composition. The set's one-word cases are all flags, so
it contains no bare-page-name intents, and those are exactly the queries
where the lexical half should dominate. Checked by hand against both
settings: `grep` is unchanged (`grep(1)` first either way), `ssh` improves by
one rank, and `chmod` improves outright —

```
equal weights          0.8 / 1.0
  0.0325 chmod(2)        0.0293 chmod(1)
  0.0325 chmod(1)        0.0292 chmod(2)
```

— because `chmod(1)` and `chmod(2)` were *exactly* tied at equal weights and
the id put the system call ahead of the command. That is the tie problem in
one line, and it is the kind of thing recall@6 cannot see.

### 3.7.5 A prior over pages, and why it is three knobs

Only 3,197 of this host's 20,491 pages — 16% — are section 1. Section 3 is
6,174, and another 9,105 live in sections an ecosystem keeps for itself:
5,712 perl pages in `3pm`, 852 in `3x`, 850 Tcl in `3tcl`, 677 OpenSSL in
`3ssl`, 445 more Tcl in `n`, 375 OCaml in `3o`, 194 OpenGL in `3G`. These
counts are after §3.3's alias folding, which did move them: the `.so` stubs
are concentrated in section 3 — c-ares, OpenSSL, the `ares_*` families — so
section 3 fell from 9,321 to 6,174 and section 1 rose from 14% of the corpus
to 16% without a page being added. The tables below were measured before the
fold and are left as they were measured; §3.7.13 re-runs `--priors` on the
folded corpus and the shipped setting survives it.
Retrieval that knows nothing about sections answers "copy a file and keep its
timestamps" with `File::Copy(3pm)`, because on volume alone that is where the
words are.

"Prefer section 1" is the obvious move and it is wrong. Of the 24 cases still
missed, **10 already had a section 1 page at the top** — `git-replace(1)` for
replacing a process, `more(1)` for searching case-insensitively, `sed(1)` for
`snprintf(3)` — so a global tilt towards commands fixes some cases by
breaking others. The set holds both task-shaped and library-shaped intents
and nothing in a bare query says which it is. So three separable effects,
each measured alone (`--priors`):

| prior | found | recall@6 | MRR@6 |
| --- | --- | --- | --- |
| none | 44 | 59.5% | 0.432 |
| qualified 0.95 | 44 | 59.5% | 0.441 |
| **qualified 0.80** | **45** | **60.8%** | **0.459** |
| qualified 0.50 | 46 | 62.2% | 0.467 |
| qualified 0.25 | 46 | 62.2% | 0.467 |
| command 1.10 | 45 | 60.8% | 0.423 |
| command 1.50 | 43 | 58.1% | 0.406 |
| command 2.00 | 40 | 54.1% | 0.356 |
| exact name 1.5 | 45 | 60.8% | 0.418 |
| exact name 3.0 | 45 | 60.8% | 0.394 |
| qualified .5 + name 1.5 | 47 | 63.5% | 0.460 |

**The command boost is the trap it looked like.** Every value finds a case or
two more and ranks worse — 1.10 already costs MRR, 2.00 costs four cases. It
fixes by breaking, exactly as the miss analysis predicted. Rejected.

**The exact-name boost has the same shape**: +1 case, MRR 0.432 → 0.418. The
mechanism is not mysterious. `make`, `file`, `test`, `read`, `write` and
`time` are all page names on this host and all ordinary English, so "make a
file readable by everyone" boosts `make(1)` and `file(1)` on nothing at all.
That is pinned as a test rather than left as a worry. This is the
`page_name_exact` hook §10.3 had been pointing at since the flag work;
measured, it does not earn its place.

**The qualified penalty works**, and it is the one that takes no side between
commands and library calls. It says only that an ecosystem's private
namespace is not what a question about this host usually means: `3pm` is not
a worse section than `3`, it is a section you reach by already being in perl.

#### Choosing the value, where the set cannot help

The set is **structurally unable** to penalise this knob. Every accepted
answer in all 74 cases is in a plain section — 83 in 1, 20 in 3, 19 in 2, 4
each in 5 and 8, and not one in `3pm`, `3ssl` or `n`. A bigger penalty can
therefore only ever score better, and the table duly says 0.50 beats 0.80.

So the value was chosen against queries the set does not contain:

```
"perl module to copy a file"
  0.80   File::Copy::Recursive(3pm), …, File::Copy(3pm) at 4
  0.50   perlfaq5(1), perlmod(1), … File::Copy(3pm) at 6

"openssl function to free an x509 certificate"
  0.80   openssl-x509(1ssl), …, X509_new(3ssl) at 5
  0.75   openssl-x509(1ssl), … X509_new(3ssl) gone, three gnutls(3) pages
```

0.50 puts perl's FAQ above the module that answers the question, and 0.75
drops OpenSSL's own page out of the six for an OpenSSL question. 0.80 leaves
both intact, so 0.80 it is — chosen from the *top* of its plateau, which is
the opposite of how the fusion weights were chosen in §3.7.4, and for a
stated reason: that knob's downside was visible to the set and this one's is
not.

A property worth having, and pinned: when every candidate is qualified —
`tcl list command` returns nothing but `n` and `3tcl` — the same multiplier
on all of them cancels and the prior changes nothing.

### 3.7.6 The window was the real limit, and `tar` is fixed

The prior re-weights a fused score, so it can only reorder what the
retrievers already fetched. That bound turned out to be the binding one.

`tar` had been the standing example of section authority since §3.7.2, and
the prior did not move it at all. The reason was not ranking:

```
limit 6   (window 24)   tar(n), tar(n), Archive::Tar(3pm) …   no tar(1)
limit 12  (window 48)   tar(5), tar(1) at 2, tar(n), tar(1) …
```

`tar(1)` was never a candidate. With 170,192 chunks competing and `tar(1)`
spreading its words over a long page, 24 chunks is not enough of the lexical
list to contain it — and no prior can promote a page that was never fetched.
So the over-fetch multiplier became a knob too, and since the prior had
already shown that these settings interact, all three were scanned together
(`--grid`) rather than one at a time:

| weights | window | prior | found | recall@6 | MRR@6 | tied cases | ms/query |
| --- | --- | --- | --- | --- | --- | --- | --- |
| equal | ×4 | none | 44 | 59.5% | 0.422 | 53 | 16 |
| equal | ×12 | 0.8 | 52 | 70.3% | 0.480 | 26 | 27 |
| equal | ×16 | 0.8 | 52 | 70.3% | 0.484 | 22 | 31 |
| 0.8/1.0 | ×4 | 0.8 | 45 | 60.8% | 0.459 | 0 | 16 |
| 0.8/1.0 | ×12 | 0.8 | 49 | 66.2% | 0.483 | 0 | 27 |
| **0.8/1.0** | **×16** | **0.8** | **51** | **68.9%** | **0.495** | **0** | **32** |
| 0.8/1.0 | ×24 | 0.8 | 51 | 68.9% | 0.497 | 0 | 38 |

The window is the strongest single lever found so far: ×4 to ×16 is worth six
cases, more than fusion weights and the prior put together. ×24 buys 0.002 of
MRR for another 6 ms, so ×16 is the knee. The dip at ×8 (43 cases, below
×4's 45) is not explained and is within the ±1–2 noise floor; the trend from
×12 up is not.

**The knee was the edge of the scan.** §3.7.11 continued this table past ×24
and found two more cases and 0.031 of MRR at ×32, with or without the
best-rank bonus. The lever is even stronger than this paragraph claims, and
the reason it looked like a knee is that nothing beyond ×24 was measured.

**The grid also revised §3.7.4.** With the prior in place, equal weights find
one *more* case than 0.8/1.0 (52 against 51) — the weight ratio was chosen
before the prior existed, and against a ranking that no longer ships. The
ratio is kept anyway, and not because of the recall: one case is the noise
floor, while 0.495 against 0.484 MRR is not, and equal weights leave 22 of
74 cases with tied hits in the returned six against this ratio's zero. The
part of the ×16 equal-weights row that is real is the part that says ties
cost MRR, which is what §3.7.4 concluded.

Shipped defaults, and what they score:

| | recall@6 | MRR@6 |
| --- | --- | --- |
| lexical only | 51.4% | 0.345 |
| **hybrid** | **68.9%** | **0.495** |

against 45.9%/0.314 and 59.5%/0.422 at the start of this work. Nineteen cases
of 74 still miss, down from 24. And:

```
=== "tar"
  tar(1)  COMPATIBILITY
  tar(5)  DESCRIPTION
  tar(1)  ENVIRONMENT
  tar(n)  SYNOPSIS
  ...
```

### 3.7.7 What the misses are made of, and the manual's own citations

The pass/fail columns cannot say *why* a case failed, so `--depth` asks the
one question that matters: for every miss, re-run the search 50 deep and
report where the right answer actually was. A page at rank 9 is a ranking
problem; a page absent from a 400-candidate search is a retrieval problem;
nothing that fixes one will touch the other.

```
8 ranking (fetched and ordered too low), 15 retrieval (not in 50 hits at all)
```

Two thirds were **retrieval**, which reframed the work. (§3.7.9 later
measured what this column actually counts, and it is not what the name says:
`--depth` reports absence from a fused ranking of 50, not absence from the
candidate pool. Five of the eleven misses left after §3.7.8 are fetched and
lost afterwards.) `grep(1)` for "ignore
case while searching" was not ranked badly — it was not fetched. The page is
indexed, the chunk is there, and the entry reads *"-i, --ignore-case: Perform
case insensitive matching. By default, grep is case sensitive."* — which is
about as close to the query as text gets. It loses because several hundred
pages on this host document an ignore-case flag in nearly identical words,
and nothing in the corpus says `grep` is the one anybody means. Same story
for `tail(1)`, `strings(1)` and `nohup(1)`.

That is a question about a page mattering, and the corpus turns out to
contain an answer to it: **the manual cites itself.** `see_also` holds 49,467
references, 79% of which resolve to a page this host carries, and the
distribution is exactly the missing signal —

```
nohup(1)  89     more(1)   0
ls(1)     36     brew(1)   0
grep(1)   19     typog-grep(1)  0
tail(1)    5     mlpack_range_search(1)  0
```

— the third-party tools that keep winning are cited by nothing at all.

The boost saturates: a page cited `d` times is multiplied by `1 + importance
× d/(d+10)`. Logarithmic was the first instinct and is wrong here, because
`xcb-requests(3)` is cited 2,220 times and `curses(3X)` 829 against
`grep(1)`'s 19 — an unbounded term hands the ranking to whichever library
documents itself most thoroughly, which is the bias §3.7.5 exists to undo.

The two surviving knobs interact, so they were scanned jointly:

| qualified | cited | found | recall@6 | MRR@6 |
| --- | --- | --- | --- | --- |
| 0.80 | — | 51 | 68.9% | 0.495 |
| 0.80 | 0.2 | 52 | 70.3% | 0.527 |
| **0.80** | **0.4** | **53** | **71.6%** | **0.520** |
| 0.80 | 0.6 | 54 | 73.0% | 0.521 |
| 0.65 | 0.2 | 53 | 71.6% | 0.539 |
| 0.50 | 0.2 | 54 | 73.0% | **0.543** |

The set's favourite is `qualified 0.50`, again, and it is again unusable.
Asked `openssl function to free an x509 certificate` it returns **six gnutls
pages and no OpenSSL page at all**; at 0.65 gnutls takes the first two
places. The wider window did not rescue it. This is the second time the set
has preferred a setting that breaks a query it does not contain, which is
worth saying plainly: on this one knob the set is not a weak signal, it is a
*biased* one, and it will keep pointing the same wrong way however much the
rest of the system improves.

So `qualified` stays 0.8 and the citation weight is chosen inside it. The
ridge there is 51, 52, 51, 53, 54, 52, 52 cases across 0.1 → 1.5: no value
in 0.2–0.6 is distinguishable from another at ±1 case, and 0.6 is a
single-point peak with 0.4 and 0.8 below it. 0.4 is the middle of the band,
and the low end is the safe end for the same reason as before — a bigger
boost lets a famous page intrude where it was not wanted, and `ls(1)`
already arrives at rank 4 for "list the entries of a directory from c".

Shipped:

| | recall@6 | MRR@6 |
| --- | --- | --- |
| lexical only | 52.7% | 0.429 |
| **hybrid** | **71.6%** | **0.520** |

against 45.9%/0.314 and 59.5%/0.422 before §3.7.4. Citations lift the
lexical-only half by 0.084 of MRR on their own, which matters for a host
with no model: it is a signal neither retriever can see.

Twenty-one cases of 74 still miss, now 7 ranking and 14 retrieval. The
retrieval fourteen are the real remainder, and they are not a ranking
problem at all: an embedding of "copy a file and keep its timestamps" does
not reach `cp(1)`, because `cp(1)`'s own text never says "timestamps" — it
says `-p` preserves "modification time". That is a vocabulary gap between
the question and the manual, and no re-weighting of a candidate list that
does not contain `cp(1)` can close it.

One oddity recorded rather than explained: `write formatted output without
overflowing the buffer` is found at **rank 1** by the `--depth` probe, which
searches at over-fetch 8, and missed entirely at the shipped over-fetch 16.
(§3.7.11 explains it: the window was too narrow in a way that showed up as
noise. At ×32 the case is a hit.)
That is the same non-monotonicity §3.7.6 noted at ×8 and still has no
account.

### 3.7.8 The two halves were not retrieving the same thing

The fourteen retrieval misses looked like a vocabulary gap, so the first
move was to measure one: `examples/probe.rs` embeds a query against today's
passage text and against a `+summary` variant, and prints the cosine delta,
so a passage-format change can be judged before paying for a rebuild.

It said the gap was not where §3.7.7 put it. `grep(1)`'s passage scores
**0.772** against "ignore case while searching" — the semantics match
fine. Enriching it with the NAME summary helped 6 of 8 real misses by a
mean of +0.0102 and made `grep` *worse* by −0.0330, which is the shape of
a change that is not addressing the defect. So the question became why a
0.772 match is not fetched, and the answer was in the list dumps:

```
semantic, over-fetch 16: 96 hits, 93 distinct pages
lexical:  git-check-ignore(1) at BM25 46, grep(1) absent
```

Hundreds of passages match that query equally well, because hundreds of
pages document an ignore-case flag; 96 candidates sample 93 pages out of
24,077 and `grep` is not among them. On the lexical side the winner was
`git-check-ignore(1)` — a page that is not the answer and is merely *short*,
with the query's rarest word in its name.

That last part is the real defect, and it is structural rather than
statistical. The two retrievers were not indexing the same unit:

| | unit indexed |
| --- | --- |
| semantic | one vector per flag entry |
| lexical | one document per chunk |

So `grep(1)`'s `--ignore-case` entry — three lines that answer the question
almost verbatim — was indexed as part of an 8,906-byte `DESCRIPTION`, and
BM25's field-length normalization read that length as irrelevance. A page
that mentions the words once in four lines outscored the page that documents
the flag. The fusion was then being asked to combine a per-entry ranking
with a per-section one and resolve the mismatch by rank, which it cannot do:
the lexical list never contained the right chunk to rank.

Each flag entry is now its own lexical document, resolving to the chunk that
owns it (`DOCUMENTS_PER_CHUNK = 4`; `search` over-fetches by that factor and
dedupes by chunk id, keeping each chunk's best occurrence). An entry
document deliberately carries no page name, alias or summary: those belong to
the chunk document, and repeating them would add 96,467 copies of every page
name to the name fields' corpus statistics — fixing one length-normalization
bias by introducing another.

The effect in isolation, on the two-page fixture the regression test uses —
one page documenting `--ignore-case` inside a long `DESCRIPTION`, one saying
the same words in passing in four lines:

```
chunk documents only   3.59  vs  1.15   (3.1x against the answer)
one document per entry 2.92  vs  2.92   (level)
```

Measured on the labelled set:

| | recall@6 | MRR@6 |
| --- | --- | --- |
| lexical only, §3.7.7 | 52.7% | 0.429 |
| **lexical only** | **54.1%** | **0.434** |
| hybrid, §3.7.7 | 71.6% | 0.520 |
| **hybrid** | **74.3%** | **0.535** |

Nineteen cases of 74 still miss, now **8 ranking and 11 retrieval** against
7 and 14. Case by case, which is the only honest way to read a two-case
move:

| intent | before | after |
| --- | --- | --- |
| ignore case while searching | rank 19 | **hit** |
| which shared libraries does this binary need | absent | **hit** |
| stop a copy from saturating the network | absent | rank 8 |
| convert a string to an integer and detect failure | absent | rank 19 |
| send an extra header with the request | rank 12 | rank 5 |
| search recursively for a string | rank 8 | rank 2 |
| write formatted output without overflowing the buffer | rank 1 | rank 3 |

Two became hits; three left the retrieval class, two of them only as far as
the ranking class. The ranking count rose from 7 to 8 by losing one case and
gaining two, which is a worse summary of this change than the table is. The
grid was re-run afterwards and the shipped settings survive it: 0.8/1.0,
over-fetch ×16, `qualified` 0.8 at 39 ms a query, against ×24's 0.549 MRR
at 46 ms.

Cost: the lexical corpus grows from 170,192 documents to 266,659, and the
index from 339 MB to 351 MB — 12 MB for 2.7pp of recall.

Operationally this is the cheap kind of change. `chunk_id` hashes
`(name, section, heading, anchor)`, none of which an entry document touches,
so every existing vector stays valid and a **lexical-only rebuild** suffices:
65 seconds against two hours for the embeddings.

`grep(1)` for "ignore case while searching" — the case §3.7.7 built its
whole account of the gap on — is one of the two this fixed, and it arrives
at **rank 6 of 6**. The diagnosis in §3.7.7 was therefore wrong about that
case in a specific way worth recording: the words were never the problem,
the length of the field they sat in was. `more(1)` and `less(1)` still come
first, on a four-line `OPTIONS` entry against grep's `DESCRIPTION`, and one
more page of either kind would push grep back out.

What this does not do is close the gap. Eleven retrieval misses remain and
they are the ones with no shared vocabulary at all: "copy a file and keep
its timestamps" against `cp(1)`'s "preserve modification time", "create a
temporary file safely" against `mkstemp(3)`, "what exit status should my
program return" against `sysexits(3)`. The granularity asymmetry was a real
defect sitting underneath the gap, and fixing it was worth 2.7pp and the one
case that most looked like a vocabulary failure — but the gap itself is
untouched, and the remaining eleven have no length problem hiding inside
them.

### 3.7.9 The gap was mostly not a gap

§3.7.7 split the misses into ranking and retrieval and called the retrieval
half a vocabulary gap. Before paying for the fix that implies — a generation
model at build time and a two-hour re-embed — the diagnosis itself was
measured, and most of it does not hold.

The split was never measuring what its name says. `--depth` re-runs a miss
with `limit = 50` and calls the case *retrieval* when the page is absent from
those 50 results. That is absence from a **final, fused, re-weighted
ranking**, not absence from the candidate pool, and the two are different
questions. Asking the second one needs three numbers the harness did not
have: where the page's best passage actually ranks among all 321,757 vectors,
whether arroy returned it, and what the worst candidate in the window scores.
`examples/probe.rs` now reports all three, and `VectorStore::exact_hits`
answers the first by brute force — two seconds and 494 MB of I/O to score
every vector, which is no one's query path but is the only honest denominator
for an approximate index.

Calibration first, because the bars come from arroy's reported distance and
the passage columns from this process's own encoder: on three queries the two
agree to four decimal places (`delta -0.0000`). arroy's `Cosine` reports
`(1 - cos) / 2`, so a stored score comes back as `1 + 2s`.

The ten prose misses — `-ltrh` excluded, being a bundled flag that never
reaches the embedder at all:

| query | bar | today | exact rank | fetched |
| --- | --- | --- | --- | --- |
| copy a file and keep its timestamps | 0.7077 | 0.7083 | 94 | yes |
| create a temporary file safely | 0.7224 | 0.7224 | 95 | yes |
| find out which program is using a port | 0.6811 | 0.6786 | >96 | yes |
| get the time with nanosecond resolution | 0.6902 | 0.7033 | **32** | yes |
| walk the entries of a directory | 0.7048 | 0.7531 | **5** | yes |
| keep a process running after i log out | 0.6639 | 0.5650 | >96 | no |
| pull the human readable text out of a binary | 0.6785 | 0.6762 | >96 | no |
| read a file as it is being written | 0.6931 | 0.6548 | >96 | no |
| turn a folder into a single file i can email | 0.6504 | 0.6104 | >96 | no |
| what exit status should my program return | 0.7640 | 0.7184 | >96 | no |

**Five of the ten were fetched.** They are candidates, and they lose after
retrieval. (§3.7.10 then measured how, and only one of the five is a ranking
failure: four were fetched at ranks 94, 95, 32 and off the end, the bottom of
the window, where being fetched is not the retriever endorsing the page.)
`directory(3)` is the clearest: its best passage is the **5th nearest of
321,757** to "walk the entries of a directory", and the case still scores as
a miss. Only five of the ten are genuinely out of the window, and one of
those, `strings(1)`, is 0.0023 of cosine short of it.

Two defects came out of looking:

**The labelled set could not match its own answers.** `readdir(3)` is one of
eleven names for the page this host publishes as `directory(3)`, and
`Case::answers` compared the label against the hit's name by string
equality, so a returned page scored as a miss. It was silent because
answerability and matching disagreed: `has_page` resolved the alias and the
match did not, so the case counted as scoreable and then could never be
scored. Ten labels across eight cases name an alias; one case, "walk the
entries of a directory", names nothing else and was unanswerable as written
since §3.7 made a page settle its own name. Accepted labels now come through
`ManIndex::canonical`, the same resolution the index gives any outside name,
and the two questions are asked once instead of twice. MRR@6 goes 0.535 →
**0.542** with recall unchanged, and the case lands at rank 7.

**arroy returns 87% of the window.** Averaged over these ten queries it hands
back 87 of the true best 96 chunks, and as few as 59 for "find out which
program is using a port". `search_k` defaults to `n_trees × count` — 110
trees here — so how much of the corpus gets scored is a property of the tree
shape rather than a decision anybody made. Worth a knob and a number;
`VectorStore::hits_with` takes one now. It is not what is blocking these
cases, though: all five of the fetched ones were fetched in spite of it.

And the ×8 non-monotonicity §3.7.7 recorded as an oddity is neither odd nor
rare. `directory(3)` is rank 7 for its query at `limit = 12`, and absent from
the top 50 at `limit = 50`. A wider window does not merely add candidates, it
admits pages that **both** retrievers found, and under RRF a page in both
lists beats a page in one, however highly the one ranked it. So widening the
window demotes single-retriever answers, which is most of what the semantic
half contributes.

On passage expansion itself, measured against the bar rather than against
today's cosine:

| | clears the bar |
| --- | --- |
| today | 4 of 10 |
| questions written from the passage | 5 of 10 |
| the labelled query appended verbatim | 9 of 10 |

The third row is an oracle and unachievable by construction; it is there to
say that the mechanism *can* work, since a generator that cannot beat it is
the only kind that exists. But all three rows hold the bar still while
improving one passage, and a build-time generator expands **every** passage.
The competitors at the bar are the query's near neighbours — pages already
about the same subject — so their generated questions would match the query
too and the bar would rise with the target. How much is not measurable
without the rebuild, which is the thing the measurement was meant to avoid
committing to.

So the expansion stays unbuilt, and not for the reason §3.7.7 gave. The
vocabulary gap is real but small — five cases of 74, one of them by 0.0023 —
and it sits behind two cheaper things that were found by looking for it: a
ranking that discards a 5th-nearest answer (§3.7.10: fixed, one case and
0.027 MRR), and a window whose width changes the ranking in the wrong
direction (§3.7.11: the same defect, and the window turned out to be simply
too narrow — two more cases at ×32).

### 3.7.10 Paying a page for the one good rank it got

§3.7.9 left the ranking first in the queue, on the strength of
`directory(3)`: the 5th nearest passage of 321,757 to "walk the entries of a
directory", fetched, and not returned. The question is why a ranking
discards that, and the answer is in the arithmetic rather than in any
setting.

Plain RRF scores a page `Σ w_i/(k + r_i)`, and with `k = 60` that function is
nearly flat in `r`: rank 5 pays 0.0154 and rank 40 pays 0.0100. So a page
**both** retrievers ranked 40th scores `0.8/100 + 1.0/100 = 0.0180` and beats
it. Two mediocre agreements beat one strong single-list signal. That is RRF
working exactly as designed — on two lists of comparable quality, agreement
*is* the evidence — and it is wrong here, because the semantic half's whole
contribution is pages the lexical half cannot see at all. For those, the rank
one retriever gave is the only signal the page will ever have, and it is
being treated as the weaker of two.

**The obvious fix is not the fix.** If large `k` flattens the curve, a small
`k` should sharpen it and rescue the single-list answers, and `--sharpness`
says it does not:

| `k` | found | recall@6 | MRR@6 |
| --- | --- | --- | --- |
| 2 | 47 | 63.5% | 0.479 |
| 5 | 51 | 68.9% | 0.513 |
| 10 | 53 | 71.6% | 0.534 |
| 20 | 54 | 73.0% | 0.545 |
| 30 | 55 | 74.3% | 0.558 |
| 60 | 55 | 74.3% | 0.542 |
| 120 | 52 | 70.3% | 0.530 |

Not one of the five watched cases comes back, and small `k` is a
catastrophe. The reasoning was backwards: four of those five were fetched at
ranks 94, 95, 32 and off the end — the *bottom* of the window — and
sharpening `k` punishes a low rank far harder than it rewards a high one.
Being fetched at rank 94 of 96 is not a good answer being discarded, it is
the retriever saying so. Which also corrects §3.7.9's summary: of the five
fetched-and-lost cases, **one** is a ranking failure, and the rest are
fetched at the bottom of the window where fusion is right to discount them.
`k` itself has a plateau from 20 to 60 and the differences across it are
inside the noise floor, so §3.7.4's "no lever" stands.

What `directory(3)` needs is not a steeper curve but a term the sum does not
have. [`Fusion::best_bonus`] adds one:

```
Σ w_i/(k + r_i)  +  b · max_i w_i/(k + r_i)
```

Agreement still wins — the sum is still there, and two retrievers at rank 1
still beat one, which `the_bonus_still_prefers_agreement_at_equal_ranks`
pins — but a page nobody else saw is now paid for the rank it did get. At
`b = 0.8` the example above inverts: 0.0277 for the rank-5 single-list page
against 0.0260 for the two rank-40s.

| `b` at `k` 60, ×16 | found | recall@6 | MRR@6 |
| --- | --- | --- | --- |
| 0.0 | 55 | 74.3% | 0.542 |
| 0.6 | **56** | **75.7%** | 0.561 |
| 0.8 | **56** | **75.7%** | 0.569 |
| 0.9 | **56** | **75.7%** | 0.580 |
| 1.0 | **56** | **75.7%** | 0.570 |
| 1.25 | 55 | 74.3% | 0.560 |

0.6 through 1.0 is a band of four settings at 56 cases, and 0.8 is its
middle. The MRR peak at 0.9 is 0.011 above it, inside the noise floor, and
the low end is the safe end for a reason specific to this knob: what a
larger bonus buys is pages *one* retriever liked, which is also the shape of
a confidently wrong embedding.

Case by case, since one net case is otherwise unreadable: `xargs(1)` for
"construct argument lists from standard input" and `curl(1)` for "send an
extra header with the request" become hits, `plutil(1)` for "convert a
property list between formats" is lost from rank 1 to rank 7, and
`clock_gettime(3)` goes from absent to rank 20. Two gained, one lost.

The bare-name queries are this set's blind spot (§3.7.4), so they were
checked by hand at `b = 0` and `b = 0.8` — identical for `tar` and `chmod`,
and `ssh(1)` *enters* the top three where `ssh-keyscan(1)` had been. The
three standing bare-name complaints (`tar(5)` before `tar(1)`, `chmod(2)`
before `chmod(1)`, `gh-ssh-key(1)` first for `ssh`) are unchanged by the
bonus, which is to say they are the field-length problem of §5.2 and not
this.

Shipped:

| | recall@6 | MRR@6 |
| --- | --- | --- |
| lexical only | 54.1% | 0.434 |
| **hybrid** | **75.7%** | **0.569** |

against 74.3%/0.542 before, and 45.9%/0.314 lexical / 59.5%/0.422 hybrid at
the start of §3.7.4. Eighteen cases of 74 still miss.

`directory(3)` itself is still not returned at ×16, arriving at rank 6 only
at `k = 30`. The other half of §3.7.9 — the window moving the ranking the
wrong way — looked untouched by this, and §3.7.11 then found that it was the
same defect: with a page paid for its best rank, the window is monotone
again, and the right width is larger than anything §3.7.6 measured.

### 3.7.11 The window was not non-monotone, it was too narrow

§3.7.9 recorded a window that moved the ranking the wrong way: `directory(3)`
at rank 7 with a narrow window and absent with a wide one, and §3.7.6's
unexplained dip at ×8. The account was that a wider window admits pages
**both** retrievers found, and RRF prefers those to anything only one
retriever found. True as far as it went, and it was the same defect §3.7.10
fixed from the other side — so the first thing to do after shipping the
best-rank bonus was to re-measure the window, which no longer behaves the
same way.

| window | found | recall@6 | MRR@6 | ms/query |
| --- | --- | --- | --- | --- |
| ×16 | 56 | 75.7% | 0.569 | 37 |
| ×24 | 56 | 75.7% | 0.582 | 45 |
| **×32** | **58** | **78.4%** | **0.600** | **52** |
| ×48 | 58 | 78.4% | 0.610 | 62 |
| ×64 | 57 | 77.0% | 0.608 | 72 |
| ×96 | 56 | 75.7% | 0.613 | 90 |
| ×128 | 58 | 78.4% | 0.628 | 105 |

It is not non-monotone. It was **too narrow**, and §3.7.6 did not find that
because its scan stopped at ×24 — the knee it identified was the edge of the
range it looked at. Two more cases and 0.031 of MRR were sitting one step
past it. The same scan at `b = 0` says the window was too narrow quite apart
from the bonus: 55 cases at ×16 against 59 at ×48, which means §3.7.6's
"strongest single lever" was understated by its own measurement rather than
superseded.

Recall wanders between 56 and 58 from ×32 on — inside the noise floor — while
MRR climbs the whole way to ×128. A wider window therefore does two different
things: it finds a couple more answers, and it keeps re-ordering the ones
already found, because the prior and the per-page cap have more to work with.
Only the first saturates.

×32 is taken. ×48 buys 0.010 of MRR, inside the floor, for 10 ms; the rest of
the ridge is paying linearly in latency for MRR alone. The two cases gained
are `grep(1)` for "search recursively for a string" and `snprintf(3)` for
"write formatted output without overflowing the buffer" — the second being the
case §3.7.7 recorded as an oddity, found at rank 1 by a probe searching at ×8
and missing at the shipped ×16. That oddity is now accounted for: it was this
same shape, and it needed a window two steps wider rather than an
explanation.

Nothing was lost. The weights and the prior were re-checked at the new width,
since §3.7.6 established that the three interact, and the shipped pair still
wins: 0.8/1.0 with `qualified` 0.8 gives 58 cases and 0.600 against equal
weights' 57 and 0.582.

The bare-name queries — this set's blind spot — improve. `tar(1)` now comes
first for a bare `tar`, which §3.7.2 raised and §3.7.6 fixed only as far as
"returns somewhere", and `ssh(1)` moves to rank 2 from rank 3. `chmod(2)`
still precedes `chmod(1)`, which is §5.2's field-length problem and untouched
by any of this.

Shipped:

| | recall@6 | MRR@6 |
| --- | --- | --- |
| lexical only | 54.1% | 0.434 |
| **hybrid** | **78.4%** | **0.600** |

Sixteen cases of 74 still miss, 6 ranking and 10 retrieval.

**A latency note, since every table in this document quotes ms/query from
the evaluation harness.** That figure is a steady-state average over 74
queries. A cold process pays ~540 ms for its first search — the encoder's
weights reaching the GPU, LMDB's mmap, tantivy's segments — and ~50 ms for
every one after. For an MCP server that is the first tool call of a session,
and it is worth knowing before anybody measures the server by timing one
query from a cold start.

### 3.7.12 The approximate index is 85% accurate and it costs nothing

§3.7.9 measured arroy returning 87% of the true candidate window on ten
queries and left the knob alone. Asked properly — all 74 intents, at the
window now shipped, with the exhaustive scan as the denominator — the figure
is worse:

| `search_k` | recall | worst query | lost from top 6 | lost from top 32 | ms/query |
| --- | --- | --- | --- | --- | --- |
| ×1 (default) | 84.9% | 35.9% | 28 | 213 | 62 |
| ×2 | 88.9% | 35.9% | 19 | 157 | 66 |
| ×4 | 92.8% | 38.0% | 9 | 95 | 90 |
| ×8 | 95.9% | 45.3% | 5 | 52 | 128 |
| ×16 | 97.9% | 46.4% | 3 | 31 | 176 |

`search_k` is the node budget a query may inspect, and arroy defaults it to
`n_trees × count` — 110 × 768 here, which nobody chose. The last two columns
are the ones that matter: *where* the lost candidates sat in the true window.
At the default, 28 chunks that belong in a window's first six are not
returned at all, summed over the set, and 213 from the first thirty-two. The
worst single query keeps barely a third of its window.

**And none of it costs an answer.**

| | found | recall@6 | MRR@6 | ms/query | store |
| --- | --- | --- | --- | --- | --- |
| **shipped** | **58** | **78.4%** | **0.600** | **67** | **1.2 GB** |
| oversample ×2 | 58 | 78.4% | 0.600 | 83 | 1.2 GB |
| oversample ×4 | 58 | 78.4% | 0.625 | 107 | 1.2 GB |
| oversample ×8 | 58 | 78.4% | 0.618 | 138 | 1.2 GB |
| 400 trees | 58 | 78.4% | 0.609 | 107 | 2.5 GB |
| 400 trees, budget pinned | 57 | 77.0% | 0.606 | 139 | 2.5 GB |

Recall@6 does not move at all. MRR gains 0.025 at ×4, which is just outside
the noise floor, and then falls again at ×8 — and the case-level diff says
what that is: at ×4 `dyld(1)` becomes a hit, `otool(1)` stops being one, and
the plutil case gets one rank worse. Churn, not improvement.

Recall can also be bought at build time, and that is the cheaper experiment
than it sounds: rebuilding the forest needs no encoder and does not touch a
vector, so 400 trees over the existing 321,757 took **86 seconds** against
two hours for a re-embed. It raises default recall to 94.7% and the worst
query to 58.9%, with only 5 chunks lost from any top six. It is still not
worth it. arroy's default `search_k` is a multiple of the tree count, so
quadrupling the trees quadruples the work per query by itself — 107 ms, the
same as oversampling ×4, for less MRR and 1.3 GB more on disk. Pinning the
budget to the 110-tree default to ask the question honestly makes it *slower*
still, at 139 ms: a query descends every tree before the budget binds, so
more trees cost more however little they are allowed to look.

So nothing changes — *on this corpus*. `with_oversampling`, `with_search_k`
and `with_tree_count` exist, are tested, and are left at their defaults,
which is the same outcome as the `qualified` prior at 0.5 (§3.7.7) and for a
better reason: there the set preferred a setting that was wrong, here the set
is indifferent to a setting that is genuinely better by its own measure. 85%
of the window is a real deficiency of this index. It is not a deficiency of
its answers, because the 15% it loses is the part of the window that was
never going to be returned.

> **Reversed in §10.5**, and the numbers above are no longer the shipped
> configuration: `examples/probe.rs` opens the store at its defaults, which
> now include ×4, so reproducing the 84.9% needs `--oversample 1` to ask for
> arroy's own budget.
> "The 15% it loses was never going to be returned"
> was true of these trees and is not a property of the retriever. Adding
> 8,675 vectors — the duplicate pages §10.5 re-admitted — rebuilt the forest,
> and three labelled answers moved into the 15%. Oversampling ×4 brings them
> back. The default is now ×4, the measurement above stands, and the lesson
> is that a knob the set is *indifferent* to is not a knob that does nothing:
> it was holding 85% of a window whose contents depend on a seed and a corpus
> size, and both changed.

One connection worth recording, since it looked like a lead and was not. The
worst-recall query of all 74 is "convert a property list between formats" at
35.9% — the same case §3.7.10's best-rank bonus cost, falling from rank 1 to
rank 7. Two independent measurements pointing at one case is suggestive, and
raising `search_k` is the obvious test of it: at ×4 the case goes to rank
**8**. Whatever is wrong with `plutil(1)` here, poor approximate recall is
not it.

### 3.7.13 A seventh of the corpus was a second copy of the rest

§3.3 says what a `.so` stub is and how it folds. This is what folding it did
to the index and to the set, because the two numbers point opposite ways and
the honest reading is the smaller one.

The corpus:

| | before | after | |
| --- | --- | --- | --- |
| pages | 24,077 | 20,491 | −3,586 (−14.9%) |
| chunks | 170,192 | 143,868 | −26,324 (−15.5%) |
| flag entries | 96,467 | 88,798 | −7,669 (−7.9%) |
| SEE ALSO edges | 49,467 | 38,826 | −10,641 (−21.5%) |
| names reaching a page | 30,890 | 30,890 | **0** |

The last row is the one that says the fold was a fold and not a deletion. Every
name the manual publishes still reaches a page; 3,586 of them now reach it as
an alias rather than as a page of their own. `dirent(5)` and `dir(5)` held
identical chunks, `errno(2)` held a second copy of `intro(2)`'s seven, and
`otool(1)` a second copy of `otool-classic(1)` — a seventh of everything
indexed was a duplicate of something else indexed, which is §3.4's problem
arriving by a route §3.4 did not cover.

The set:

| | lexical | hybrid |
| --- | --- | --- |
| before | 54.1% / 0.434 | **78.4% / 0.600** |
| after | 55.4% / 0.441 | **77.0% / 0.594** |

Lexical gains a case and hybrid loses one, both inside the ±1 case / 1.4pp /
0.022 MRR floor §10.4 measures. But the interesting part is not the size of
the change, it is which cases moved, because all three are explainable and two
of them are the duplication itself:

- **`plutil(1)` arrives**, at rank 5. "Convert a property list between
  formats" is the case §3.7.10 cost and §3.7.12 could not buy back with any
  amount of `search_k`; it comes back for free once a seventh of its
  competition turns out to have been the same pages twice.
- **"what do the error numbers in errno mean" leaves.** Its labels are
  `errno(2)` and `intro(2)`, which before the fold were *two pages with the
  same bytes*. Two copies are two independent chances of landing in a top
  six, and the case was being credited for a corpus defect.
- **"which shared libraries does this binary need" leaves**, from rank 6
  exactly. `otool(1)` and `otool-classic(1)` were the same pair of copies,
  and rank 6 is the boundary: it had one ticket more than it should have had
  and it was using it.

So the −1 case is not a regression that folding caused, it is a credit the
set was drawing on duplication, now withdrawn. A ranking measured against a
corpus holding every page twice is measured against the wrong corpus, and the
same −1 would appear if the duplicates had been removed any other way. The
number to quote afterwards is 77.0%, and it means more than the 78.4% did.

**The prior was re-asked and did not move.** Folding took 21.5% of the SEE
ALSO edges with it, and `importance` is a weight on in-degree — so the same
0.4 buys less on a graph a fifth smaller, and the obvious suspicion is that
the lost case is a prior that is now mistuned. `--priors` on the folded
corpus says it nearly is:

| qualified | `cited` 0.3 | 0.4 | 0.6 | 0.8 | 1.0 | 1.2 |
| --- | --- | --- | --- | --- | --- | --- |
| **0.80** (shipped) | 57 | **57** | 58 | 56 | 56 | 54 |
| 0.65 | 57 | 58 | 58 | 56 | 56 | 54 |
| 0.50 | 57 | 58 | 58 | 56 | 56 | 54 |

0.6 would hand the case back. It is also a single cell with 57 on one side
and 56 on the other, which is the shape §3.7.4 measured the noise floor
precisely in order to refuse: one case is 1.4pp, the floor is one case, and a
setting chosen off a one-cell peak is a setting chosen off noise. The scan was
extended to 1.25 before reading it, because §3.7.6's "knee" turned out to be
the edge of its own scan and the same mistake was available here — 0.6 is a
real local maximum and not a boundary. The defaults stay at 0.8 and 0.4.

One thing the fold made visible that has nothing to do with `.so`: **the
fingerprint is not the whole question.** A reindex skips a file whose size and
mtime are what was recorded, and the names a page answers to live outside the
file — a new symlink or a new stub beside an untouched page changes the names
and not the bytes. Names are written only when the page is written, so the
incremental path would have dropped the stub's own row and added its name
nowhere: the alias would have disappeared rather than moved. `reindex` now
compares the recorded names against the group's as well. This was already
wrong for symlinks, years before `.so` was considered, and no test had
reached it because every test that cared built its index from empty.

And one bug worth recording because of how it hid. A stub is recognised by
reading its first non-comment line, and the comment test matched `."` where
roff's comment is `.\"` — a control character and an *escaped* quote. The 88
c-ares pages here carry a two-line SPDX header above their `.so`, so every one
of them read as a page with content and stayed in the index as a page with no
chunks. It cost nothing to fix and would have cost nothing to leave, which is
exactly why it would have stayed: 88 empty pages in 20,000 look like the
manual's own untidiness rather than like a predicate that is one backslash
wrong.

### 3.7.14 The index measures its own recall

§3.7.12 measured this index's approximate recall at 84.9% and declined to buy
the rest. §10.5 then grew the corpus by 4%, the trees were rebuilt, and three
labelled answers fell into the missing 15% — the same deficiency, holding
different chunks. Nothing in the index noticed. A labelled set caught it, and
a shipped server does not have one.

So `reindex` now ends by measuring the trees against an exact search and
reporting the result in its report, in `man://index/stats`, and as a
`tracing` warning when it is poor. `examples/store.rs --recall` asks the same
question of an index already built, which costs seconds rather than the hour
a rebuild does.

**The probes are the stored vectors.** Querying with points already in the
index is what makes this need no queries, no encoder and no labelled data,
which is the only way it can run on a corpus nobody has labelled — anyone
else's. The probes are spread evenly through the id space rather than drawn
at random, because a check whose own value moves is no use for noticing that
something else moved, and one pass over every vector serves all 32 at once:
per-probe passes would be 32 × 494 MB, the difference between seconds and
minutes.

It is a ceiling rather than an estimate, and the arithmetic says by how
much. A query drawn from the dataset sits exactly on a leaf the trees were
built around, so it is easier than a real question; at arroy's own budget
this reports **0.872** where §3.7.12's real queries reported 0.849. Optimistic
by 2 points, in the predicted direction, which is about as much agreement as
two different methods owe each other.

What makes it trustworthy is that it moves with the thing it is a proxy for:

| oversampling | probe mean | worst probe | labelled recall@6 | MRR@6 |
| --- | --- | --- | --- | --- |
| ×1 (arroy's own) | 0.872 | **0.300** | 73.0% | 0.556 |
| ×2 | 0.922 | 0.600 | 74.3% | 0.567 |
| ×4 (shipped) | **0.962** | 0.760 | 77.0% | 0.587 |
| ×8 | 0.979 | 0.860 | 77.0% | 0.589 |

> **§49.9.6 reran this grid on the current store and the monotonicity is
> gone.** Recall@6 is 82.4% at ×1, ×2, ×4 and ×8 — the same 61 cases, not
> just the same count — the paraphrase set does not move at all, and MRR
> *falls* as the budget widens, 0.644 → 0.630. The probe mean still rises,
> 0.841 → 0.939, so the proxy moves and the thing it proxies for does not.
> Either it stopped tracking when the corpus reached 16,292 pages, which
> would leave the shipped ×4 unjustified and 46% slower for nothing, or
> recall@6 was always too coarse to see what it sees. **§49.9.7 settles it
> against the proxy:** recall@20 is 89.2% at all four budgets too, and the
> paraphrase set is flat in every cell, so the window was never the problem.
> Across a worst probe spanning 0.180 to 0.840 these 112 questions are
> answered identically. The grid above moved when it was taken; it does not
> move now, and the shipped ×4 rests on nothing currently measured.

Four configurations, monotone in both columns, on a corpus where the labelled
set independently agrees. That is the whole claim: not that 0.962 is good,
but that a drop in it means a drop in answers.

Rebuilding the forest over the same corpus moves the figure by about half a
point — three successive rebuilds here reported 0.960, 0.962 and 0.966, with
the worst probe steady at 0.74 — so the check has its own seed noise and it
is an order of magnitude below the floors. Reading a change of a point as a
regression would be reading the seed.

A fourth rebuild, later, came in at 0.951 and **0.700** (§10.5), which
widens both halves of that: the mean has a span of about 1.5 points and the
worst probe of 6, so the worst probe is the noisier number by roughly five
to one *as well as* the more sensitive one. The labelled set was identical
across the 0.951 and 0.962 forests.

Then a fifth, after a scoped reindex added 2,530 pages to the same corpus,
reported a worst probe of **0.480** — below the 0.50 floor, warning about a
forest with nothing wrong with it. So the healthy worsts measured on this
corpus are 0.760, 0.700 and 0.480 against the failure's 0.300, and a floor
of 0.50 sat inside the healthy range. It is 0.40 now.

That is as tight as this statistic goes. The minimum of 32 probes is noisy
by construction, and the minimum of *more* probes is lower still — so more
probes widens the spread rather than settling it, and there is no number
here that separates 0.480 from 0.300 reliably. If this floor ever has to be
tight, what it needs is a low percentile rather than the minimum. Recorded
rather than done: the check's job is to catch 0.300, and at 0.40 it still
does.

**The worst probe is the signal, not the mean.** The configuration that
silently lost three answers reports a mean of 0.872 — which reads as healthy,
and is why it was never questioned — and a worst probe of **0.300**, which
does not. The failure is not a forest that is uniformly poor; it is one that
indexes most of the space adequately and one region of it badly, and the mean
is the statistic that hides exactly that. §3.7.12 had already seen the same
shape from the other side, a 35.9% worst query against an 84.9% mean, and
read it as a curiosity. So both are reported, and both have a floor: 0.80 on
the mean, below anything either known configuration produces here, and 0.50
on the worst probe, which the configuration that failed would have tripped.

Whether it discriminates at all is the one thing the real corpus cannot show,
since every forest built over it is healthy. A synthetic corpus can be made
unhealthy on purpose, and a single tree is a forest that cannot route:

| trees | oversampling | mean | worst |
| --- | --- | --- | --- |
| 1 | ×1 | 0.356 | 0.100 |
| 1 | ×4 | 0.663 | 0.350 |
| 12 | ×1 | 0.950 | 0.900 |
| 12 | ×4 | 1.000 | 1.000 |

Both knobs move it, which matters because either can be why recall is poor
and the check should answer for the configuration rather than for the trees
alone. The floors fall between the first row and the last, so the warning is
not decoration.

It found a bug immediately, which is the sort of thing a self-check is for.
The per-environment candidate bitmaps (§10.5) were being built before the
commit that flushes buffered vectors, so a page embedded earlier in the same
reindex had no passage ids yet and came out of the bitmap entirely: the
registered environment's semantic half searched nothing. The index went on
answering, because the lexical half has no environment clause to go blind
with — half a retriever doing nothing is not a visible failure. The fix is
that recording an environment flushes first, rather than that the caller
orders the two correctly, and there is a test that fails without it.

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
prose must not change its id; moving a heading must. This holds only because
§3.4 resolves duplicate `(name, section)` pairs away before indexing; §10.5
proposes re-admitting them per environment, which means hashing the passage
text instead — a re-key of the existing vectors rather than a re-embed.

Incremental reindexing uses `ManFile { size, mtime }` for the cheap check and
`content_hash()` when mtime moved but bytes may not have.

## 5. Storage (`manpage-index`)

One local directory, three stores:

1. **`tantivy/`** — BM25 over chunk text, plus untokenized fields for exact
   `flags`, `section`, `section_group` and `heading` matching.
2. **`meta.db`** — SQLite: the prose, flag entries, the `SEE ALSO` graph, file
   fingerprints for incremental reindexing.
3. **`vectors/`** — `arroy` trees over LMDB, written by `manpage-embed` (§9).

### 5.1 SQLite owns the prose

tantivy indexes body text but does not **store** it. Keeping a second copy of
24,000 pages buys nothing, and SQLite has to hold the text anyway to answer
`get_man_section` by exact key. Search therefore returns chunk ids and the
caller fetches text for the handful of hits it will actually show. The cost is
that tantivy's `SnippetGenerator` is unavailable, since it reads a stored
field, so snippets are cut in `snippet.rs` from the text SQLite returns —
centred on the window covering the most distinct query terms. A test asserts
the prose really is absent from the lexical index, because this is the kind of
claim that quietly stops being true.

### 5.2 Flag queries never reach the query parser

Two hazards, one fix. Tantivy's query grammar reads a leading `-` as negation,
so `tar --strip-components` would *exclude* every page that mentions it — the
exact opposite of the request. And flags are not words: tokenizing
`--strip-components` makes it match `strip` and `components` separately.

So `split_query` pulls flag-shaped tokens out of the query and matches each
one exactly against untokenized fields as its own clause. Each flag being its
own clause rather than one set query matters: a page documenting all of `-x`,
`-z` and `-f` has to outscore one documenting only `-f`.

**A flag match scores a constant, not BM25.** `bsdtar(1)`'s `OPTIONS` names 127
flags; `npm-install(1)` mentions `--strip-components` once while explaining
what it does to a tarball. BM25 divides by field length, so it scored the page
that *documents* the flag below the page that name-drops it — and that is
exactly what the first corpus build showed, npm-install ranked first for
`--strip-components`. A `ConstScoreQuery` takes the arithmetic out: the flag
either appears or it does not. The only thing separating two chunks that carry
it is whether they define it, which is a second field (`entry_flags`, from the
parser's `.TP`/`.It` pairing) scoring four times a bare mention. bsdtar now
ranks first.

`lookup_flag` is the other half of this and does not go near the retrievers
at all: an exact match against `entry_flags` for the named page, and when
there is none, the flags on that page that resemble what was asked for.
What "resemble" means was wrong until §11.6 — one-directional containment,
which cannot see a flag with one character too many.

### 5.2.1 The prose half is built by hand too

Nothing in `QueryParser` applies to this tool. Its grammar exists for a human
typing `body:epoll AND -deprecated`; an agent asks "throttle bandwidth during
transfer", where every `-`, `:` and `^` is a literal character that has to be
scrubbed before the parser will accept the string at all. And the parser can
only AND every word or OR every word, which is the problem:

- **AND every word.** "throttle bandwidth during transfer" matches the one
  chunk on this host that contains all four, and nothing the moment one word
  is phrased differently. The first build returned zero hits for it.
- **OR every word.** It matches every chunk containing "transfer" — hundreds,
  ranked by little more than which field was shortest. The first build
  answered a bandwidth question with a curl timeout default.

So each word becomes its own clause across `body`, `page_name` (×4) and
`summary` (×2), and the clauses are combined with
`minimum_number_should_match` at two thirds of the words. Queries of one or
two words are required whole, being precise already. If a pass finds nothing,
`search` retries requiring a single word: one hit beats a confident nothing.

**Function words are dropped from the query, not the index.** The index keeps
them — a man page that says "without" means it. In a query they defeat the
rule above: "during" plus any one other word was enough to satisfy two of
four. Nothing on this host is found by the word "during". With the stopword
list in place the same query returns `curl(1) OPTIONS` — `--limit-rate` — at
rank 2.

Query words are tokenized with the body field's **own** analyzer, fetched from
the index. A query term that went through a different pipeline than the index
did matches nothing, and does so silently.

**A chunk is several documents.** The unit indexed is not the unit returned:
each chunk is one document, and each of its flag entries is another, all
resolving to the same `chunk_id`. A flag entry then competes on its own three
lines rather than on the length of the section around it — BM25's field-length
normalization otherwise charges `grep(1)`'s `--ignore-case` for the 8,906
bytes of `DESCRIPTION` it is buried in (§3.7.8). `search` over-fetches by
`DOCUMENTS_PER_CHUNK` and dedupes on chunk id, keeping each chunk's best
occurrence, so a page documenting twenty flags cannot fill the list with
itself. Entry documents carry no page name, alias or summary: those are the
chunk document's, and duplicating them would put 96,467 copies of the page
names into the name fields' corpus statistics.

**Bundled flags are a query-time fallback.** `-xzf` is three flags written
together and no page documents it under that name. Expanding it into `-x -z
-f` happens only when the literal token found nothing; done eagerly it would
pollute every query mentioning a real multi-letter single-dash flag such as
find(1)'s `-name`.

### 5.3 Fusion is by rank, not score

BM25 scores and cosine similarities have different scales and different
per-query distributions, so there is no honest way to add them. Each retriever
contributes `weight / (k + rank)` with `k = 60`, and the sums are sorted; ties
break on the chunk id so repeated identical queries cannot reshuffle
equal-scoring hits. Each retriever over-fetches 4× the caller's limit, because
fusing only as many hits as were asked for would let a chunk both retrievers
rank seventh lose to one a single retriever ranked sixth.

Two stages follow fusion, both configurable and both chosen by measurement:
each retriever contributes `limit × 32` candidates (§3.7.6 and §3.7.11 — the
strongest single lever found, worth eight cases, and the one whose first scan
stopped short of its own optimum), and a prior over pages re-weights the
fused score before the final ordering, penalising an ecosystem's private
sections at 0.8 and boosting a page by how often the rest of the manual
cites it (§3.7.5, §3.7.7). The prior can only reorder the window, never reach
outside it, which is why the two were measured together.

A page's score is not only the sum. `Σ w_i/(k + r_i)` is nearly flat in `r`
at `k = 60`, so a page both retrievers ranked 40th beat a page one retriever
ranked 5th — and the semantic half's whole contribution is pages the lexical
half cannot see, where the one rank is all the evidence there is. So the
score carries a second term, `b · max_i w_i/(k + r_i)` with `b = 0.8`, which
pays a page for its best single rank without unseating agreement (§3.7.10).

The weights are **not** equal: lexical 0.8 against semantic 1.0, which
§3.7.4 measured and which is also what keeps the two lists from colliding.
At equal weights `weight / (k + rank)` is the same number for rank `r` in
either list, so every candidate only one retriever found tied with whatever
the other put at the same rank, and the chunk id — a hash — decided half the
returned hits.

Fusing a single list is the identity, so the hybrid path is fully exercised
today with [`semantic::NoSemantics`] and nothing has to change when the vector
retriever arrives.

### 5.3.1 At most two chunks of any one page

Fusion ranks chunks, and a verbose page has many. "set file permissions
recursively" returned six hits that were four chunks of
`zip_file_set_comment(3)` — its `NAME`, `SYNOPSIS`, `HISTORY` and `SEE ALSO` —
plus two more of the same shape. Six results should be six chances at an
answer, so one page may contribute two: enough for a page whose answer is
split between `DESCRIPTION` and `OPTIONS`, few enough that one page cannot
spend the whole response budget. The cap is applied after fusion, over the
over-fetched candidates, so capped hits are replaced rather than dropped.

### 5.4 Incremental reindexing

A file is reparsed when its size *or* mtime differs from what was recorded, or
when `force` is set. Changed and deleted pages have their old chunk ids deleted
from tantivy and their `files` row deleted from SQLite, which cascades to
chunks, entries, flags and edges. Writes are batched 500 pages at a time: one
transaction for 24,000 pages would be a single enormous write, and one per page
would pay the commit cost 24,000 times.

Cross-reference edges deliberately survive the disappearance of their target:
`exists_locally` becomes false and the edge still tells an agent the page
*should* exist, which is the useful answer when a package has been removed.

## 6. MCP tools

Small, orthogonal, token-frugal. Every response is bounded and says so when
truncated.

| Tool | Input | Output |
| --- | --- | --- |
| `search_man` | `query`, `sections?`, `headings?`, `limit?` (default 6, clamped 1..=20) | ranked compact hits: `page_name`, `section`, `heading`, `flags`, `score`, `chunk_uri`, snippet |
| `get_man_section` | `name`, `section?`, `headings`, `max_chars?` (default 8,000) | requested sections, available headings, `see_also`, explicit truncation flag |
| `lookup_flag` | `name`, `section?`, `flag` | exact matching flag entries, plus near matches when there is no exact hit |
| `get_see_also` | `name`, `section?` | `(target_name, target_section, exists_locally, one_line_summary?)` |
| `reindex_man_pages` | `paths?`, `force?` (default incremental by mtime/hash), `environment?`, `reports?` (default 100 per phase, clamped 1..=1000) | counts indexed/updated/skipped/folded/removed/dropped/failed + duration + the `reports` applied; phase-named progress notifications during long rebuilds (§37) |
| `list_environments` | — | every manual this index can answer from: name, roots, `extends`, `trusted`, origin |
| `register_environment` | `name`, `roots` | the registered environment; claims nothing until the next reindex |
| `forget_environment` | `name` | whether there was one to forget |

With `headings` empty, `get_man_section` returns `NAME` + `SYNOPSIS` + summary
rather than an unbounded dump.

The last three arrived with §10.5 and are the reason every other tool takes
an `environment`. The three page tools each carry `page_found`: a page this
host does not have is an answer, not a failure, and §11.2 says why that
distinction had to be made uniform.

## 7. MCP resources

- `man://{section}/{name}` — normalized page summary + section index
  (`text/markdown`).
- `man://{section}/{name}/{heading}` — that exact section (`text/markdown`).
  Spaces in headings become underscores: `man://8/mount/EXIT_STATUS`.
- `man://index/stats` — index health, page count per section, embedding model
  id, last update (`application/json`).

A URI names no environment: a read is answered from the host's own manual, in
its own resolution order. A URI is the thing an agent writes down and returns
to, and one whose meaning depends on an argument carried beside it is not
that. Another environment's pages are reached through the tools, which take
the name.

> **§38.12 corrects the example above.** `mount(8)` on this host documents its
> exit status inside `DESCRIPTION`, so `man://8/mount/EXIT_STATUS` is a read
> that answers `-32002`. The underscore convention it illustrates is right and
> the URI is not one this host can serve; `man://1/tar/EXIT_STATUS` is. The
> same example is in `resources.rs` and in the template description a client
> reads.

## 8. Decisions taken on the earlier open questions

1. **Embedding granularity: finer than a chunk, resolved back to a chunk.**
   tar(1)'s `OPTIONS` is 25 KB and names 127 flags, which no single vector can
   represent. So the plan is one vector per `FlagEntry` plus windowed slices of
   chunks that have no entries, each mapped back to its parent chunk id before
   being returned. Fusion therefore compares one id space and a caller never
   has to know which granularity answered. The `SemanticIndex` trait is written
   to return chunk ids for exactly this reason.

   > **§52 qualifies the last sentence.** Fusion still compares one id space
   > and still never has to know. The *caller* now can: a hit carries the
   > entry its winning vector or document was built from, beside the chunk
   > it resolves to.
2. **Flags get an untokenized tantivy field *and* a SQLite table.** The field
   serves exact matching during search; `chunk_flags` serves hits that arrive
   from the semantic retriever and never touched the lexical index, which
   otherwise would come back with no flags attached.
3. **Clusters expand at query time, as a fallback.** See §5.2.

## 9. `manpage-embed`: the semantic half

Lexical search answers what an agent *spelled*. It cannot answer what an agent
*meant*. The measurement that defines the gap: "throttle bandwidth during
transfer" now returns `curl(1) OPTIONS` at rank 2, but only because
`--limit-rate`'s description happens to contain the words "transfer rate".
Nothing lexical connects "throttle" to "limit-rate", or "bandwidth" to a page
that says "speed". No amount of BM25 tuning closes that.

### 9.1 What gets embedded

A chunk is the wrong unit. `tar(1)`'s `OPTIONS` is 25 KB and names 127 flags;
one vector for all of it answers no question well. So the granularity is finer
than a chunk, and every passage records the chunk it resolves to, because that
is the id space fusion compares.

Measured over the 24,077 resolved pages of this host:

| Passage type | Count |
| --- | --- |
| One per flag entry (`term` + its prose, windowed if long) | 96,467 |
| ~900-byte windows over the bodies of chunks with no flags | 225,290 |
| **Total** | **321,757** |

Mean passage 473 bytes, longest 1,134, 471 MiB of `f32` vectors.

Flag entries are embedded individually because they are the unit a question is
*about*: "how do I limit the rate" asks about one flag, not about the section
that happens to contain it. A section that has flag entries does **not** also
get its body windowed — the preamble is mostly scaffolding, and windowing it
as well would embed every entry twice at twice the cost.

Windows exist for the opposite case: `DESCRIPTION` sections, where prose
answers live, and where the body length distribution is extreme (median 147
bytes, p99 11,059). Consecutive windows overlap by 150 bytes, because the one
place a boundary is most likely to fall is between a statement and the
explanation of it.

Every passage is prefixed `name(section) — HEADING: `. A window torn out of a
section has lost the only thing that says what it is about, and putting it
back is most of the context the model gets.

Boilerplate headings — `AUTHORS`, `COPYRIGHT`, `HISTORY`, `SEE ALSO`,
`STANDARDS`, `COLOPHON`, `REPORTING BUGS`, `SUPPORT` — are skipped. Embedding
a copyright notice costs exactly as much as embedding an answer.

#### 9.1.1 Nothing is truncated silently

The passage builder caps what it emits (`MAX_PASSAGE`, 1,400 bytes) and the
encoder's token budget is sized against that cap rather than chosen for
speed. The alternative is the encoder quietly dropping everything past its
limit, which discards the end of an answer and reports nothing.

Two corpus properties forced this, and neither was visible in a synthetic
test:

- **`.TP` terms are not always flags.** `ktrace(1)` and `launchctl(1)` write
  whole command synopses into one, the longest 3 KB. A term is now clamped to
  200 bytes: the subcommand name and its first flags are what make it
  findable, and the rest would crowd out the description that follows.
- **A flag's description is not always a sentence.** `curl(1)` and
  `rclone(1)` write essays under a single `.TP`. Those are windowed like
  prose, with the term repeated on every window so each stays findable by the
  flag it documents.

**Three UTF-8 boundary bugs lived in the windowing code** and every one of
them survived a test that used multi-byte characters. The corpus found them
within a minute of each other, which is the argument for running against
24,000 real pages rather than four reduced fixtures:

1. The lookback window's floor was not checked for a boundary. A `•` at byte
   666 of a page.
2. `rfind(char::is_whitespace)` then `+ 1` — but U+00A0 is whitespace and two
   bytes wide, so "just past the space" was inside it.
3. The forward-progress guard advanced by one *byte* when it should advance
   by one character, and that index is a slice bound.

Each is now pinned by a test that slides the offending character across the
window boundary rather than placing it somewhere and hoping.

### 9.2 Model

`bge-small-en-v1.5`: 384 dimensions, 33M parameters, 12 layers, and stronger
retrieval than `all-MiniLM-L6-v2` at the same width. It pools on `[CLS]`,
which §9.3 explains the hard way. It also wants an instruction prefix
on *queries only* — "Represent this sentence for searching relevant
passages:" — which fits the shape of this problem exactly. A query here is a
statement of intent and a passage is documentation; they are not the same kind
of text and should not be encoded as though they were.

### 9.3 Burn: the spike, and what it found

Facts, as of this writing:

- `burn` 0.22.1 and `burn-onnx` 0.22.0 are current **stable** releases.
- `burn-import` is deprecated. ONNX moved to `burn-onnx`; weight loading
  moved to `burn-store`.
- There is no first-party BERT or sentence-embedding model under `tracel-ai`.

**The spike succeeded, and the risk I expected was not there.** I had written
that burn's ONNX operator coverage was "explicitly partial" and that BERT
might fail at codegen. It does not: `burn-onnx` 0.22 ships node
implementations for every operator this model needs — `gather`, `layer_norm`,
`matmul`, `erf`, `gelu`, `softmax`, `where`, `cast`, `reduce`, `expand` — and
an `attention` fusion besides. `ModelGen` took bge-small's 12-layer graph in
one pass and wrote 185 KiB of readable Burn code:

```rust
pub fn forward(
    &self,
    input_ids: Tensor<2, Int>,
    attention_mask: Tensor<2, Int>,
    token_type_ids: Tensor<2, Int>,
) -> Tensor<3> { /* twelve submodules, one per transformer block */ }
```

So **route 1 wins** and the hand-written encoder of route 2 is not needed.
That saves ~250 lines of the most error-prone code in the project, and the
code we did not write is the code that cannot be subtly wrong.

**What the spike actually caught was a bug of mine, not burn's.** The first
probe ranked `zip_file_set_comment(3)`'s five-word `NAME` above
`chmod(1)`'s `DESCRIPTION` for "set file permissions recursively", and short
passages scored ~0.6 against everything. The cause: bge pools on `[CLS]`, not
on the token mean — its `1_Pooling/config.json` says
`pooling_mode_cls_token: true, pooling_mode_mean_tokens: false` — and I had
written mean pooling, which is right for all-MiniLM and wrong for this family.
It does not fail loudly. It degrades, worst on short text, which on a corpus
that is 28% one-line `NAME` sections is precisely the wrong place to be wrong.
This is the argument for probing behaviour rather than trusting a green build.

Pooling is therefore the model's decision and not ours, and `pool.rs` carries
both reductions with that written down.

**Not yet verified: numerical parity with the reference implementation.** Two
backends agreeing is not a reference — it only shows burn is self-consistent.
Three of four probe queries rank correctly with wide margins, which a badly
loaded model would not manage, and the scores sit in bge's expected 0.45–0.75
band. But "set file permissions recursively" still ranks the zip comment
function above `chmod(1)`, and I cannot yet distinguish "bge-small is a 33M
parameter model" from "something in the pipeline is still subtly off". Closing
that needs `onnxruntime` or `sentence-transformers` to run the same ONNX file
and compare `last_hidden_state` elementwise.

Tokenizer: the `tokenizers` crate, reading the model's own `tokenizer.json`.
Burn has none.

### 9.4 Backends, measured

256 passages the size of real ones, release build, this Mac (M-series):

| Feature | Kind | Shader path | Passages/s | 300,000 passages |
| --- | --- | --- | --- | --- |
| `metal` | wgpu runtime | MSL | 146.8 | **~34 min** |
| `wgpu` | wgpu runtime | WGSL | 40.7 | ~2.1 h |
| `accelerate` | CPU + Apple BLAS | — | 29.4 | ~2.8 h |
| `flex` | portable CPU | — | 16.1 | ~5.2 h |
| `ndarray` | naive CPU | — | 14.4 | ~5.8 h |
| `vulkan` | wgpu runtime | SPIR-V | — | not run here; laplace below |
| `cuda` | native CubeCL | PTX | — | no NVIDIA hardware here |

All five that ran agree closely enough that the choice is purely one of time,
and a backend disagreement would be a bug worth knowing about. This paragraph
said "**identical** scores to four decimal places" until the claim was
measured on laplace and turned out to be false as written; what replaced it,
and why the difference matters less than the wording did, is below.

**Where those five numbers came from, and what they are not.** `--bench N` in
`probe.rs`, added with the encoder in `e136c7a` and removed the next day in
`cd46e4a`, a rewrite of the same file that did not touch the README line
documenting it. So the figures are attributable — §20's actual requirement —
and the flag they were taken with has not existed since 2026-12-03. The first
amd64 Linux build is what surfaced it: the documented command was the first
thing tried there, and `probe.rs` read `--bench` as the index directory and
tried to open `--bench/vectors`. The README no longer offers a throughput
command, because the honest options were to restore a harness that should not
be restored or to stop advertising one.

That harness is the part worth keeping a record of. It built its input by
repeating seven reduced passages `count` times with an index appended, and one
of the seven is `ls(1) — NAME: ls — list directory contents`. Short, uniform,
and nothing like the corpus: §31 measured that 56.6% of the encoder's work on
the real distribution is padding, and token length is what decides batch cost.
So the `Passages/s` column is an upper bound on a synthetic workload, the
`300,000 passages` column inherits that optimism, and neither is a claim about
indexing this host. A replacement harness should walk the real corpus, which
will report a lower number that is **not** comparable to this table — the
right move is a new table, not a new row in this one.

**`metal`, `wgpu` and `vulkan` are the same backend.** In Burn's feature graph
`metal`, `vulkan` and `webgpu` are each supersets of `wgpu`: one wgpu runtime,
with the shader compiler swapped underneath. That is why they differ in speed
rather than in capability, and why the 3.6× between `metal` and `wgpu` here is
MSL against WGSL rather than Metal against something else.

**So yes, there is a portable GPU story.** `wgpu` builds and runs on Linux,
Windows and macOS against any Metal, Vulkan or DX12 device, needs no vendor
SDK, and at 40.7/s is still 1.4× the best CPU backend on a machine where the
CPU has Apple's own BLAS behind it. Each platform then has a faster native
sibling — `metal` here, `vulkan` on Linux and Windows, `cuda` on NVIDIA — and
since the scores agree to within 3.3e-07 (measured; see below), moving between
them is a build flag and nothing else.

**`vulkan` compiles on amd64 Linux, and until #17 nothing had checked.** The
resolver had always said the feature was satisfiable for
`x86_64-unknown-linux-gnu`, which is a different claim from compiling, and the
two had never been separated because CI built the default `flex` and stopped.
They are separated now: `cargo build -p manpage-mcp-server --features vulkan` on
`ubuntu-latest` at Rust 1.95.0, `VULKAN_SDK` unset and no GPU present, 5m27s
cold; `--features wgpu` the same way, 4m19s. Both at `1f5cf2c`, Actions run
47569117101, and the `gpu-backends` job keeps it that way.

That establishes one thing and not another. `ash` loads `libvulkan.so.1` with
`dlopen` and shaders are compiled at run time, so a driverless runner is a
complete test of the build and no test whatsoever of the backend — which is
why the `Passages/s` column above is still `—` for `vulkan`. That number wants
hardware. The machine to get it on is an Intel Arc or Xe under Mesa, and the
thing to check first is `cubecl-wgpu`'s `has_required_features`: the SPIR-V
path wants `vulkanMemoryModel` with device scope, `bufferDeviceAddress`, and
SPIR-V 1.3 or `VK_KHR_storage_buffer_storage_class`. That expectation has
since been measured and held; §9.4.2 replaces it. The failure mode is
mild either way: where a device falls short, cubecl returns `None` and the
WGSL path takes over instead of erroring, so a `vulkan` build that finds
nothing to its liking degrades to `wgpu` speed rather than refusing to run.

`flex` stays the default: it needs no GPU, no SDK and no feature flag, so a
checkout builds and tests anywhere. A first full build should pass the host's
native backend.

Two traps worth writing down, both of which cost me a wrong conclusion:

- **`vulkan` on macOS fails at build time**, in `cubecl-wgpu`'s own
  `build.rs`, asking for the Vulkan SDK and `VULKAN_SDK`. The message is
  clear and actionable, so the feature stays declared rather than hidden.
- **A stale crates.io index looks exactly like an unsatisfiable dependency.**
  `wgpu` appeared to be unbuildable — `cubecl-wgpu` 0.11.4 requires
  `tracel-ash ^0.39.5` and the local index knew only 0.38.0. The version is
  published; the index was old. "Candidate versions found which didn't match"
  is worth one `cargo update` before it is worth a design decision.

### 9.4.1 Storage

300,000 × 384 × `f32` is 440 MiB. `arroy` 0.9 offers `BinaryQuantizedCosine`
(1 bit per dimension, 48 B per vector, ~14 MiB), a 30× saving at some cost in
recall that nobody has measured here.

Start with `f32` `Cosine` and measure. Two reasons not to quantize first:
retrieval quality is the only thing this crate is for, and the fusion stage
already over-fetches 4× and merges by rank, so some of the recall loss would
be absorbed and the rest would be invisible. Quantization is a lever to pull
with numbers in hand.

**Measured: 1.2 GB, against the 440 MiB the arithmetic above predicted.**
321,757 vectors of raw `f32` are 471 MiB; arroy's trees more than doubled
that, which the estimate did not account for at all. Alongside `index/` at
343 MB, a full host costs about 1.5 GB. That is the number the quantization
question is now worth asking against, and it is a stronger argument for
`BinaryQuantizedCosine` than the one above: the trees shrink with the vectors.

Vectors are normalized at embedding time, so the store can use an inner
product and every score lands in a comparable range. A test asserts it.

**The 110 trees that doubled the file are also what the search's accuracy is
a multiple of** (§3.7.12): arroy defaults `search_k` to `n_trees × count`, so
the forest size sets both the storage and the per-query budget. 400 trees
take the store to 2.5 GB and the default query to 107 ms, and win no cases.
That tightens the quantization question rather than loosening it — a smaller
vector means a cheaper forest as well as a cheaper store, and the recall
measurement to judge it by now exists in `VectorStore::exact_hits`.

### 9.4.2 laplace: the same code on an Intel iGPU

The first figures from a machine that is not this Mac, all at `b0dac022e807`:
laplace, Pop!_OS 24.04 on amd64, `Intel(R) Graphics (ARL)` — the integrated
GPU of a Core Ultra 7 255H — Mesa 26.1.6, Vulkan API 1.4.354.

| Feature | Device | Cold passages/s | Warm passages/s |
| --- | --- | --- | --- |
| `vulkan` | Intel ARL iGPU | 27.2 / 33.1 / 34.1 | 39.1 / 38.4 / 39.1 |
| `wgpu` | Intel ARL iGPU | 27.2 / 34.8 / 32.6 | 37.9 / 38.1 / 37.7 |
| `flex` | CPU | 9.6 / 9.5 / 9.6 | 9.7 / 9.7 / 9.3 |

Three independent runs each, and a separate table rather than rows beside the
Mac's because the harness is not the same: 256 passages walked from laplace's
own corpus through `manpage_embed::passages`, mean 305 characters against a corpus
mean of 354 and a longest of 1126. A natural length spread, which is the whole
difference from the deleted `--bench` and its seven repeated strings. The
token-length spread was not measured — characters were — so §31's padding
figure has no counterpart here.

Cold pays shader compilation and is noisy; warm is stable. The deleted
`--bench` timed a single cold pass, so **cold is the column methodologically
comparable to the Mac table** and warm has no Mac counterpart at all.

**`vulkan` ≈ `wgpu` here, and that is not a fallback.** The obvious reading of
two near-identical columns is that `has_required_features` failed and cubecl
quietly took the WGSL path. It did not, and the reason the figures converge is
more interesting: on Linux `wgpu` also uses the Vulkan backend, and naga
lowers WGSL to SPIR-V, so both builds end as SPIR-V on ANV. cubecl's SPIR-V
and naga's perform about the same on this part. The corollary is worth stating
because it would otherwise read as a regression: the Mac's 3.6× `metal`-over-
`wgpu` gap should **not** be expected to reproduce as `vulkan`-over-`wgpu` on
Linux.

**The capability question §9.4 left open is answered, and measured.** ANV on
this part reports `vulkanMemoryModel` true, `vulkanMemoryModelDeviceScope`
true, `bufferDeviceAddress` true, and `VK_KHR_storage_buffer_storage_class`
present, with `VK_KHR_spirv_1_4` and `VK_KHR_cooperative_matrix` among its 197
device extensions. Taken with an `ash` probe through the same
`dlopen("libvulkan.so.1")` path cubecl uses, because `vulkaninfo` is in
`vulkan-tools` and that was not installed. One gap, left as a gap: **the
maximum SPIR-V version was not queried.** "SPIR-V 1.3" is implied by the API
version rather than observed, and the observed facts are the 1.4.354 API
version and the extension's presence.

**Two traps from that measurement, both worth more than the numbers.**

- **llvmpipe satisfies every one of those requirements too**, and enumerates
  as device 1 with `device_type` CPU. So "the SPIR-V path initialized" does
  not imply anything ran on a GPU, and a capability check alone cannot tell
  the two apart.
- **The mapped library is not the discriminator; the file descriptor is.**
  `libvulkan_lvp.so` is mapped in *both* GPU runs, because the loader
  `dlopen`s every ICD to enumerate them. What separates the cases is an open
  `/dev/dri/renderD128` — present for `vulkan` and `wgpu`, absent for `flex`,
  sampled from `/proc/<pid>` while each run was working. llvmpipe never opens
  a DRM render node.

What is *not* established: no adapter string was ever obtained from cubecl
itself. `RUST_LOG=debug` produced nothing, because the examples install no
log subscriber. The claim that the SPIR-V path was taken rests on the
capability measurement plus linkage — `cubecl-spirv` 0.11.4 is compiled into
the `vulkan` binary and absent from the `wgpu` one, 36,603 SPIR-V strings
against 258 — and **not** on a runtime trace of the compiler being invoked.

**The index run, end to end, on `vulkan`.** 7,458 pages indexed with **zero
failures**, 142,175 passages (75,238 from flags, 66,937 from windows), 56,826
chunks, 1,782 shadowed, in 3414.29s. Semantic recall 95.7% mean and 82.0%
worst over 32 probes at 50. Store: 165 MiB of index against 827 MiB of
vectors. The derived 41.6 passages/s is *above* the 256-passage warm figure,
which is what §32's length-grouped batching should do given a larger buffer to
group over. The per-page rate falls as it runs — 2,000 pages at 697s, 4,000 at
1713s, 6,000 at 2657s, 7,458 at 3367s. `--count` alone walks the corpus in
3.92s. Note this run predates #20, which changed when a chunk's old vectors
are deleted, so the storage figures should not be compared against a tree that
has it without re-measuring.

**Every manual page on that host is gzipped — all 7,536 of them**, not
"nearly every", and all 7,458 pages parsed without a single failure.
§3.6's bet that libmandoc decodes the compression suffixes itself, with no
Rust-side decompression anywhere, is correct on the platform where it actually
matters. The corpus is a third of this Mac's 321,757 passages for the ordinary
reason: no Xcode, no Homebrew, and one node rather than eight.

**Cross-backend agreement, measured properly, and §9.4's phrasing does not
survive it.** All 98,304 components — 256 vectors × 384 dimensions — compared
per backend pair on identical inputs:

| Pair | max abs diff | components differing at 4dp | at 5dp |
| --- | --- | --- | --- |
| `flex` vs `vulkan` | 3.3e-07 | 46 | 370 |
| `flex` vs `wgpu` | 3.0e-07 | 41 | 355 |
| `vulkan` vs `wgpu` | 2.1e-07 | 35 | 245 |

The backends agree to within **3.3e-07 absolute**, roughly 300× tighter than
1e-4. And yet "identical scores to four decimal places" is false as written:
46 components of 98,304 (0.047%) round to different 4dp strings, because a
value sitting on a rounding boundary crosses it on a 3e-07 difference. So the
claim that was in this file, the README and two manifests has been replaced
everywhere by **"agree to within 3.3e-07 absolute"**, which is both true and
stronger. The practical conclusion is unchanged — a backend is a build flag,
not a different answer — but the sentence asserting it was not something
anyone had checked at that resolution. The check that preceded it was a
checksum and the first four components of one vector, which is exactly the
kind of evidence §20 is about: enough to feel settled, not enough to be.

Each backend is deterministic run to run: repeating a run on the same backend
moved no component at all, 0.000000 drift on all three.

### 9.5 How the two halves are wired

`manpage-embed` depends on `manpage-index`, not the other way around. The vector
store implements `manpage_index::semantic::SemanticIndex`, so the lexical crate
never mentions an embedding model and never compiles one: `manpage-index`'s 27
tests still run in 15 seconds with no GPU and no weights on disk.

**The write path is part of the trait**, not a second interface.
`ManIndex::reindex` already owns the hard parts — deciding what changed,
batching, reporting progress — and a second traversal of 24,000 pages to feed
a vector store would be a second place for the two indexes to disagree about
what they contain. So `reindex` calls `forget_chunks` with exactly the chunk
ids the lexical index deletes, `index_pages` after each batch's metadata is
committed, and `commit` once at the end. Every one of them defaults to doing
nothing, so a lexical-only index pays nothing for the possibility of a vector
one.

`commit` is separate from `index_pages` because that is where an approximate
index's cost actually is: arroy builds its trees over every vector at once,
and doing it per batch would rebuild them hundreds of times.

#### 9.5.1 The store

`vectors/` is one LMDB environment with four databases: arroy's own, a
passage id to the chunk it resolves to, a chunk id to its passage ids (needed
only to delete them when a page changes), and a couple of scalars. Passage
ids are `u32` because arroy's are.

Search over-fetches 4× and collapses passages to their parent chunk, keeping
each chunk's best rank. Without that, a page documenting twenty flags fills
the result list with itself.

Trees are built from a fixed seed. An approximate index that is also
irreproducible is untestable.

**A store written by one model will not open with another.** Vectors from two
models share a coordinate space only by coincidence, so searching one
model's index with another's query vector returns plausible nonsense — the
single worst failure mode available here, because nothing downstream can
detect it. The model id is recorded on first write and checked on every open.

#### 9.5.2 A flag query is not a sentence

`search` sends the query to the embedder only when it contains prose.
`split_query` already separates flag tokens from words, so a query that is
nothing but flags gets an empty semantic list.

This was not foresight. Wiring the halves together *regressed* the query the
lexical side had been carefully fixed to answer: `--strip-components` came
back with `glTexImage2D(3G) DESCRIPTION` at rank 1 and `bsdtar(1) OPTIONS`
demoted to 2, where lexical-only had returned bsdtar first out of two hits.
The embedder was handed `--strip-components`, represented it as the words
"strip components", and found texture *components* — three `glTexImage*(3G)`
pages in the top six.

The failure is not that the semantic list was weak. It was **confident and
unrelated**, and RRF cannot tell those apart: each list's rank 1 contributes
exactly `1/(60+1)`, so the two tied and the tie fell to whichever chunk id
sorted first. OpenGL won a question about tar on a string comparison.

bge's own query prefix gives the rule away — "Represent this sentence for
searching relevant passages" — and `--strip-components` is not a sentence.
There is nothing for the model to be right about, so it is not asked. The
query also got 20× faster, since it now skips an embedding and an ANN search.

The gate is tested with a semantic retriever that is wrong on purpose
(`a_flag_query_is_never_handed_to_the_embedder`). The fixture corpus has no
OpenGL in it to be wrong about, so a fixture test would have passed before
the fix as easily as after — and did: `defining_a_flag_outranks_mentioning_it`
was green throughout the regression. A retriever that returns junk for every
query gates the behaviour at six pages and at a million.

#### 9.5.3 The first full build

24,077 pages, 170,192 chunks, 321,757 passages, in **6,573s — 110 minutes**:

| Stage | Time |
| --- | --- |
| Page 1 to page 24,077 | 6,535s |
| **arroy tree build over all 321,757 vectors** | **38s** |

The 38s is the number worth keeping. Tree construction was the cost I expected
to make incremental reindexing painful, because `commit` rebuilds trees over
every vector rather than the changed ones (§9.5.1). At 38s it does not matter:
re-embedding one changed page costs milliseconds and the rebuild costs less
than a minute, so there is no case for incremental tree maintenance.

Two caveats, both mine:

- **The backend flag for this run was not recorded**, and the binary has since
  been rebuilt, so §9.4's projections cannot be checked against it. 321,757
  passages in 110 minutes is 49/s end-to-end, which is not comparable to
  §9.4's figures in any case — those time embedding alone, while this includes
  parsing, chunking, SQLite, tantivy and LMDB.
- **Embedding was never separately instrumented**, so what share of the 110
  minutes was the model is unknown. Parsing alone was ~23s for this corpus, so
  the answer is "most of it", but that is inference, not measurement. Worth a
  timer before anyone optimizes against it.

A note on wall clocks: this build ran with the lid shut. Rust's `Instant` on
macOS wraps `mach_absolute_time`, which does not tick while the machine is
asleep, so 6,573s is *awake* time and the clock on the wall said longer. I
spent a while thinking the build had stalled before realizing I was comparing
two different clocks.

#### 9.5.4 What the full corpus says about ranking

Where both retrievers agree, fusion works and the scores show it — agreement
lands a chunk near `0.03`, roughly `1/61 + 1/63`:

| Query | Rank 1 |
| --- | --- |
| watch a file for changes | `typst-watch(1)`, then `watch(1) EXAMPLES` |
| throttle bandwidth during transfer | `sftp(1)`, `curl(1) OPTIONS` at 4 |
| what does exit status 2 mean | `_exit(2) SYNOPSIS` |

Where neither agrees, every score is `1/61` or `1/62` and the result is two
disjoint lists interleaved by chunk id. `set file permissions recursively`
returns six hits with **no overlap between the halves**: `gchmod(1) OPTIONS`
is the right answer and sits at 3, below `zip_file_set_comment(3) HISTORY`.
`extract archive strip leading directories` does not surface bsdtar at all.

So the honest summary is that the semantic half helps where it agrees and
adds noise where it does not, and RRF's rank-only arithmetic is what flattens
the difference. Fixing that means weighting the lists, or letting score
margin inform confidence — neither of which should be tuned against the seven
queries in `examples/index.rs`. It needs a labelled set first. See §9.6.

### 9.6 Open questions

1. **Numerical parity against the reference.** The one unverified claim in the
   whole encoder. Needs `onnxruntime` or `sentence-transformers` to run the
   same `model.onnx` and compare `last_hidden_state` elementwise. Until that
   is done, "the rankings look right" is the strongest thing anyone can say.
2. **Where the weights come from at runtime.** Bundled in the binary (~130 MiB
   for bge-small), downloaded into a cache directory on first `reindex`
   (needs network, needs a checksum), or a user-supplied path with a clear
   error when it is absent. A local MCP server arguably should not reach the
   network at all without being told to.
3. **Lazy or blocking first build.** Lexical search is useful alone, which
   argues for serving lexical-only while vectors build in the background, with
   `index/stats` reporting which half is ready.
4. **Parsing is single-threaded today** (~23s for the corpus), and so is
   embedding. Together they are the whole 110 minutes.
5. **A labelled retrieval set.** Built; see §10.

## 10. The labelled retrieval set

`crates/manpage-index/cases.txt`, 74 cases, scored by `manpage_index::eval`.

Every ranking decision before this one was argued from queries typed at a
terminal: the per-page cap, the constant-score flag clauses, the query-side
stopwords, and the discovery that fusing a semantic list into a flag query
made that query worse (§9.5.2). Each argument was right. None was measured,
and two of the four problems were noticed by accident.

A case is an intent and the pages that genuinely answer it. Any accepted page
counts, because most of these questions have more than one answer: "limit the
transfer rate" is answered by curl's `--limit-rate` and by rsync's
`--bwlimit`, and a retriever finding either has done its job.

**Every target was checked against the host's own manual** — `man -w` for the
file, then grep for the thing the intent asks about — and never against the
output of this index, which would measure only agreement with itself. The
check moved four labels whose wording I had misremembered and caught one
outright error: `clock_gettime` is section 3 on macOS, not 2, and would have
scored as a permanent miss. It then caught §3.6.

Cases whose pages this host does not carry are **skipped and counted**, not
failed, so the score means the same thing on a Mac and a GNU host.

### 10.1 Baseline

Against the first full build (24,077 pages, before §3.6), `recall@6` and
`MRR@6` over the 69 cases this host could answer:

| | scored | found | recall@6 | MRR@6 |
| --- | --- | --- | --- | --- |
| lexical only | 69 | 33 | 47.8% | 0.351 |
| hybrid | 69 | 45 | **65.2%** | **0.453** |

**The semantic half is worth considerably more than the seven sample queries
suggested.** 14 cases went from absent to found, 2 were lost, 13 re-ranked
(8 up, 5 down). §9.5.4 called it "helps where it agrees and adds noise where
it does not" on the strength of those seven queries; that reading was too
pessimistic, and this is the first statement about ranking in this document
that is not an impression.

The two it cost — "why is my binary not finding its dylib" and "start a
thread" — were at ranks 5 and 6, the places a marginal hit lives, so the
trade is 14 real answers for 2 near-misses.

Cost: 8 ms a query lexical, 82 ms hybrid, a 10× ratio that is an embedding
plus an ANN search.

This row is history now: §3.7.6 has the shipped configuration at 68.9%
recall@6 and 0.495 MRR@6 over all 74 cases, with the lexical-only half at
51.4%. What makes the baseline worth keeping is that it is the number every
later decision was argued against.

### 10.2 What it found immediately

Within minutes of first running, the set reported five cases as unanswerable
on a host that plainly answered them, which is how §3.6 was found: the index
had no `ssh(1)`, no `tar(1)`, and no `bzip2` family at all. That is a bigger
defect than anything the ranking was being tuned for, and nothing but a
labelled set was going to surface it — every other signal said the corpus was
fine.

With the alias table (§3.7) the skipped count is **0**: every label is
answerable, which is itself the check that the fix worked. The lexical column
reads 34 of 74 (45.9%, MRR 0.328) against the same 33 of 69 before, so the
rate is lower only because five hard cases joined the denominator. §3.7.1 has
the three-way comparison.

Worth saying plainly: recall@6 of 65% means a third of these questions do not
get the right page in six hits. The set's job is to make that number move in
a direction someone can defend, not to flatter it.

The 22 cases both halves miss point at one thing more than any other:
**section authority.** The top hit is routinely a plausible page from the
wrong ecosystem — `gh-search-repos(1)` for "search recursively for a string",
`File::Copy(3pm)` for "copy a file and keep its timestamps", `inplace(3am)`
for an in-place substitution, `DSA_generate_key(3ssl)` for "generate an ssh
key pair". Section 3 and its qualified relatives are two thirds of the
corpus, so they win on volume. Nothing in the ranking yet knows that `grep(1)`
is a more likely answer than `gh-search-repos(1)`.

### 10.3 Next, in order

1. **~~Section authority~~** — done, §3.7.5 and §3.7.6. A penalty of 0.8 on
   an ecosystem's own sections, no command boost and no exact-name boost:
   both of those were measured and both cost MRR while adding a case. The
   `page_name_exact` hook this list had been pointing at since the flag work
   is therefore settled and still unqueried, now for a measured reason
   rather than a suspected one. `tar` turned out not to be a section problem
   at all; widening the over-fetch window fixed it, which is the item below.
2. **~~Fusion weights, `k` and the window~~** — done, §3.7.4 and §3.7.6. Weights 0.8/1.0, `k`
   unchanged at 60 because it measured as no lever at all, and the rank
   collisions that were ordering half the returned hits by chunk id are gone
   as a side effect. The over-fetch multiplier went from a constant to a
   knob and then from ×4 to ×16, worth six cases on its own — more than the
   weights and the prior together. `--sweep`, `--weights`, `--priors` and
   `--grid` re-ask all of it on another corpus; `--grid` exists because
   these three settings were shown to interact, so one-at-a-time scans
   stopped being trustworthy.
3. **The vocabulary gap**, which is what the remaining misses mostly are,
   and still open. `--depth` splits them: 8 of 19 are ranking, 11 are
   retrieval — the right page is not in a 400-candidate window, because the
   question and the page do not share the words. "copy a file and keep its
   timestamps" cannot reach `cp(1)`, whose text says `-p` preserves
   "modification time". Two things found underneath this item are done: the
   manual's own SEE ALSO citations as a page-importance signal (§3.7.7, two
   cases and 0.025 MRR), and the granularity asymmetry between the two
   retrievers (§3.7.8, 2.7pp of hybrid recall) — the lexical half was
   indexing whole sections while the semantic half indexed flag entries, so
   BM25 charged a buried `--ignore-case` for the length of the `DESCRIPTION`
   around it — which turned out to fix `grep(1)` for "ignore case while
   searching", the case §3.7.7 had used to define the gap, at rank 6 of 6
   and for the length of grep's `DESCRIPTION` rather than for its words.
   The eleven that remain were measured one by one in §3.7.9, and only
   five share no vocabulary with the manual: of the rest, one is a bundled
   flag the embedder never sees, one was the labelled set failing to match
   its own answer through an alias, and four are fetched and lost after
   retrieval. Passage expansion was measured against the bar the window
   actually sets and stays unbuilt, because every passage would be expanded
   and the bar rises with the target. §3.7.8 measured one form of that — the NAME summary appended
   to each passage — and it helped 6 of 8 misses by +0.0102 mean cosine while
   making `grep` worse by −0.0330, so it was not pursued; whatever comes next
   is judged by `examples/probe.rs` before paying for a rebuild. Two things
   ahead of it now, both found while measuring it: a ranking that discards a
   page whose passage is the 5th nearest of 321,757, and a candidate window
   whose width moves the ranking the wrong way — `directory(3)` is rank 7 at
   `limit = 12` and absent at `limit = 50`, because a wider window admits
   pages both retrievers found and RRF prefers those to anything only one
   retriever found.
6. **~~The window's direction~~** — done, §3.7.11, and it was not a
   direction problem. Once a strong single rank is paid for (§3.7.10), the
   window is monotone again, and continuing §3.7.6's scan past the ×24 it
   stopped at found two more cases and 0.031 of MRR at ×32. The ×8 oddity
   §3.7.7 recorded is the same shape and is now a hit. What remains of this
   item is the honest version of it: recall saturates at ×32 while MRR keeps
   climbing to ×128, so a wider window is still buying rank quality at a
   linear cost in latency, and where to stop is a judgment rather than a
   measurement.
7. **~~Approximate-search recall~~** — measured and declined in §3.7.12,
   then **reversed in §10.5**. The default returns 84.9% of the true window
   and 35.9% on its worst query, losing 28 chunks that belong in a window's
   first six, and buying it back won no cases *on that corpus* — so the
   knobs were left at their defaults. Adding 8,675 vectors rebuilt the trees
   and moved three labelled answers into the lost 15%, which is the same
   deficiency finally costing something. Oversampling is now ×4 by default:
   three cases and 0.031 of MRR for 26 ms a query, flat from ×4 to ×16. The
   thing this made visible is **done**, §3.7.14: `reindex` measures the
   trees against an exact search and reports it, so an index that degrades
   this way says so instead of waiting for a labelled set a shipped server
   does not have. It probes with its own stored vectors, which is what lets
   it run on a corpus nobody has labelled, and it agrees monotonically with
   the labelled set across four configurations. The worst probe turned out
   to be the signal rather than the mean: the configuration that silently
   lost the three answers reports 0.872 mean and 0.300 worst.
4. **Quantization** (§9.4.1), a recall question that now has a recall number
   to be judged against.
5. **~~The `.so` alias mechanism~~** — done, §3.3 and §3.7.13. It was not
   79 pages, it was 3,586: a seventh of everything indexed was a second copy
   of something else indexed, and the 79 that pointed outside every manual
   root were only the ones visible as empty. Folding them cost hybrid one
   case and gained lexical one, and both of the cases it cost had been
   drawing credit from the duplication — two copies of `intro(2)` and two of
   `otool-classic(1)`, each with two chances at a top six. Two things found
   underneath it: `reindex` was skipping pages on a fingerprint that cannot
   see a name being added, which was already wrong for symlinks, and the
   stub test was matching `."` where roff writes `.\"`.
8. **~~Environments~~** — built, §10.5. Shadowing had been discarding 2,948
   files that are a byte-identical copy of a sibling, which is free, and 285
   that are a different page wearing the same name, which was 1.4% of the
   corpus no query could reach — Apple's `git` against Homebrew's, and six of
   this host's seven `node(1)`s. `resolve()` now discards nothing and reports
   shadowing per environment instead; `claims(env_id, name, section)` replaced
   `page_names`, with inheritance materialized rather than walked, because
   membership in an `extends` chain is not visibility. The id change it was
   blocked on was collected first, in §3.4. Two things it did not need turned
   out to matter more than the two it did: the `contents`/`claims` split the
   proposal called for is unnecessary, because the content fold already
   guarantees one page per distinct content; and the first version shipped a
   post-filter on `claims` rather than retriever-level filters, to keep
   environment membership out of the documents and so out of the re-embed.
   Both retrievers now filter themselves anyway — per-environment candidate
   bitmaps inside arroy, and a zero-scored required clause on a multi-valued
   `environments` field in tantivy — so nothing is thinned after ranking and
   the over-fetch scaling and its ×8 cap are gone, along with the wrong
   answers that cap bounded. The vector store got a bitmap and the lexical
   index got a field for the same reason: a tantivy document is cheap to
   rewrite and carries no embedding. The clause's three hazards were none of
   them about environments — a tantivy index carries its own schema so the
   field cannot be added in place, a required clause excludes every
   unlabelled document so it may only be switched on by a pass that wrote
   the whole corpus, and a bare `TermSetQuery` scores 1.0 rather than
   nothing — and §10.5 records each. The bitmaps recovered nothing on
   `host`, where there is nothing to confine, and the three cases that *did*
   go missing turned out to be §3.7.12's approximate loss reshuffled by a
   bigger corpus — now bought back by defaulting oversampling to ×4. Two
   wrong explanations are recorded in §10.5 with the right one, because both
   were plausible and each implied a different fix. `reindex_man_pages` now
   takes an environment too, which turned out to be a question about §3.4's
   content fold rather than about environments: a pass confined to one
   environment cannot see the byte-identical page it would have folded into,
   so `pages` gained a unique `content` and a scoped pass asks the database
   what the fold answers in memory. A registered tree costs 17 seconds
   instead of 931 — but measuring *why* showed that the saving was almost
   entirely a full pass re-embedding 2,509 pages whose claims moved and
   whose bytes did not, not the walking a scope skips. So a full pass now
   replaces claims instead of rewriting such a page, which closes §3.7's
   open item and brings it to 21 seconds; scoping's own worth is the four
   seconds between the two, and grows with the part of the corpus a pass
   need not look at. The window that left, that a scoped pass could take a
   page away from an environment whose own copy of it was untouched, is
   closed in §10.6 by keying `pages` on content instead of on a path and
   letting every file that holds a page say so — which also retired the
   orphan pass, the fold's eligibility check and `CannotScope` rather than
   fixing them, and brought a second identical manual tree down to eight
   seconds and no new pages at all.

### 10.4 What the set cannot do

These labels are hand-written: one person's judgment of what answers a
question, not a sample of anything. Nobody has collected the questions agents
really ask of a manual. 74 cases over a 30,000-page corpus also means a single
case is 1.4 points of recall, so small differences are noise. §3.7.4 put a
measured figure on that by running two fusion rules that differ only in which
list wins a tie: one case of recall, and 0.022 of MRR. That is the floor, and
it is why the weight ratio was chosen off a plateau of five settings rather
than off the single best row.

So the set can catch a regression and settle an argument between two
rankings. It cannot say the system is good, and a number from it should never
be quoted without the denominator.

### 10.5 Environments: one corpus, many resolutions

Everything above indexed *a* manual: whichever page won a `manpath` race on
the machine that ran the indexer. §3.4 made that deliberate — `resolve()` kept
the first of eight `node(1)`s because that is the page `man node` would show —
and the argument held as long as the only alternative was eight near-identical
hits for one question.

So the host's `manpath` is no longer the corpus; it is one *environment*
among several. An environment is a name, an ordered list of roots (n → m),
and optionally another environment it extends — `system` (`/usr/share/man`)
for a toolchain on this machine, nothing at all for a tree copied from
another host. A query is answered inside one. Environments are discovered
from `manpath` and registerable over MCP, which is the case that decided most
of the shape and is taken up at the end of this section.

This is built. `resolve()` no longer discards anything: it returns a
`Resolution` carrying every page *and* every claim on it — `(name, section,
root, page)` — and `resolve_for(search_path)` applies first-root-wins for one
environment's roots. Shadowing became a question you ask rather than a thing
that happened to the corpus, and `shadowed_in(roots)` is what the reindex
report now prints.

#### What shadowing is actually throwing away

The case for this is not architectural taste, it is 2,948 + 285 files. Over
all 34,765 files on the 20 roots this host publishes, resolving every symlink
and every `.so` to the bytes it ends at:

| | |
| --- | --- |
| distinct `(name, section)` pairs | 31,457 |
| …with exactly one distinct content | 31,102 (98.9%) |
| …with more than one | 355 (1.1%) — 354 with two, `node(1)` with **seven** |
| files that are a byte-identical copy of a sibling | 2,948 |
| genuinely divergent pages shadowing discards | 360, of which 75 are unresolvable `.so` stubs carrying no content — so **285** |

So the duplicate problem splits cleanly in two, and §3.4 had been treating
both halves as one. 2,948 files are the *same page reached twice* and
discarding them is free. 285 are *different pages wearing one name*, and
discarding them is information loss: 1.4% of the corpus that no query can
reach however it is phrased.

What those 285 are, by the environment that owns them:

| environment | invisible pages | what they are |
| --- | --- | --- |
| Xcode `Developer/usr` | 193 | Apple's `git` against Homebrew's — `git-am(1)` is 13,528 bytes indexed and 15,774 invisible |
| Homebrew | 87 | mostly `npm`'s pages, against the ones nvm ships |
| nvm, 5 versions | 5 | `node(1)` itself: 22 KB at v18, 24 KB at v20, 105 KB at v26.13 |

The `node(1)` row is the whole argument in one line. Seven versions are on
this host's `manpath`; the index holds v20.18.0's because nvm's current link
happened to sit fourth. An agent working in a repo pinned to node 26 asks
about `node(1)` and is answered from a manual three major versions old, with
nothing in the response to say so.

And the race is not even stable. `manpath` run from this session's zsh gives
19 roots; run from a subprocess that inherits a PATH with pyenv's shims on it,
20 — the extra one being `~/.pyenv/versions/3.13.0/share/man`. The corpus is
a function of the environment that started the indexer, which is a strange
property for the thing every measurement in this document is computed over.

#### The crux: `chunk_id` cannot keep hashing a name

§3.4 is explicit that resolving duplicates *first* is what makes the path's
absence from `chunk_id` safe: two copies of a page produce identical ids, and
left to collide they silently overwrite each other on insert. Environments
deliberately re-admit duplicate `(name, section)` pairs, so that guarantee is
withdrawn and seven `node(1)`s become seven writes to one id.

So `chunk_id = blake3(name, section, heading, anchor)` has to become
content-derived. The better of the two options is to hash the **passage text**
rather than the content's identity, because it then does two jobs at once:
identical passages collapse wherever they occur — across environments, across
pages, across reindexes — and genuinely different versions stay apart. The
vector store becomes content-addressed, and a passage is embedded once, ever.
The 2,948 byte-identical copies then cost nothing without `resolve()` having
to notice them.

And content addressing turns out to pay for itself without environments at
all — so much so that the cheap half of it has been done, in §3.4, before any
of this. Of the 20,491 pages the index held *after* §3.3's alias folding there
were only **15,937 distinct contents**: 4,554 pages — 22.2% — holding bytes
identical to another indexed page, and neither a symlink nor a `.so`
explaining any of them. They are separate files with the same bytes, which is how several
projects document a family of functions:

| pages | what |
| --- | --- |
| 117 | ncurses' `*_sp` pages in `3x` — `baudrate_sp`, `beep_sp`, … |
| 64 | the RPC `auth*` pages in `3` |
| 42, 35, 31, 28 | four Tcl/Tk families in `3tcl` |
| 33 | the `xdr*` pages in `3` |
| 28 | the `xpc_*` pages in `3` |

That is larger than the `.so` fold (3,586 pages), and it was invisible to both
existing mechanisms: `resolve()` folded by inode and by include, and these
families share neither.

Folding them needed no new id scheme at all, which is the useful discovery
here. §3.4 now folds by content hash too, and that *restores* the guarantee in
§3.4's "Honest ids" bullet rather than withdrawing it: two indexed pages can
no longer hold one content, so hashing the name is safe again. 70,465
passages — 24.6% — left the vector store. **A content-addressed `chunk_id` is
therefore not needed until two environments are indexed side by side**, which
is the only case that re-admits a duplicate `(name, section)` on purpose. It
remains the crux of this proposal; it is no longer the price of the dedup.

The migration is the part worth stating precisely, because it sounds more
expensive than it is: **it is a re-key, not a re-embed.** An embedding depends
only on the passage text, the text is already in SQLite (`chunks.body` and the
entry rows), so the new id of every existing passage can be computed without
the model and the 285,875 vectors copied under their new keys. Minutes, not
the 110 of §9.4's full build.

#### Filtering: a post-filter first, then both retrievers

Both retrievers *can* take a filter, and the first version gave neither one.
What shipped was a post-filter: the two lists were fused as before, and the
environment applied where fused chunk ids become rows — a chunk whose page
no claim in this environment reaches has no row, and so never becomes a hit.
One `EXISTS` against `claims(env_id, page_id)`, an indexed probe per
candidate.

The reason to start there rather than at the retrievers is that it keeps
environment membership out of the documents. Writing an environment field
into each chunk's tantivy document and each vector's metadata would mean
*reindexing a page because an environment was registered* — re-embedding
passages whose text did not change, which is the expensive half of a build
(§3.7). A claim row is a row.

That hazard turned out to be real and already present, in the SQLite half
rather than the retrievers: a page whose claim digest moved was rewritten
and re-embedded even though no field about environments had been added to
anything. It cost 910 of a full pass's 931 seconds and is fixed below; the
reasoning here was sound about the cost and wrong about where it lived.

What that cost was over-fetch. A retriever that ranks over every chunk in
the index and knows nothing of the environment has to be asked for
proportionally more before the filter thins it, so the over-fetch was scaled
by the inverse of the environment's share of the indexed pages and capped at
×8. The cap was a wrong answer bounded by a constant: an environment
narrower than an eighth of the corpus could return fewer than `limit` hits
though it held more. Preferable to unbounded latency in a tool an agent
calls in a loop, and not something to keep if it can be removed.

It can be, and both retrievers now filter themselves:

- **arroy** takes `candidates(&RoaringBitmap)` on the query builder, and it
  is a filter inside the search rather than on its result — the descent
  continues until `search_k` *candidates* have been collected, not
  `search_k` nodes. Below 50% of the items it abandons the trees entirely
  and sorts the candidate set by hand, so a small environment gets **exact**
  search, better than the 84.9% §3.7.12 measured rather than worse. The
  bitmaps are per-environment sets of passage ids, built at the end of every
  reindex and stored beside the vectors in LMDB: the store already kept
  `chunk_id → [passage ids]`, and the metadata store is the only half that
  knows what a claim is, so the set crosses the boundary as a list of chunk
  ids (`SemanticIndex::set_environment`). A store with no environments
  recorded searches all of it, because filtering an index that predates
  environments would answer nothing for every query — the same silent
  catastrophe the `page_names` backfill was written against (§3.7). A store
  that *has* environments and not the one asked for answers nothing, which
  is true.
- **tantivy** takes a required clause on a multi-valued `environments`
  field, one untokenized value per environment whose resolution reaches the
  page, written on the chunk document and on each flag-entry document alike
  (both are retrievable, so either can be the one that has to be excluded).
  This does put membership back into the document — acceptable here, because
  a tantivy document is cheap to rewrite and carries no embedding, which is
  the whole reason the vector store got a bitmap instead. IDF stays global,
  which is the right choice rather than a concession: how rare a term is, is
  a property of the manual, not of the subset being asked about, and a
  global statistic is computed over more text.

With both halves confined, nothing is thinned after ranking and there is
nothing left for the over-fetch scaling to compensate for. **It is gone, cap
and all.** A retriever asked for `limit × over_fetch` hits inside an
environment now returns that many whenever the environment holds them, at
any width — which is the first thing in this section that is simply better
rather than a trade.

#### Three things the lexical clause had to get right

None of them is about environments, and each would have been a silent
failure.

**A tantivy index carries its own schema, so the field cannot be added to
one.** `Index::open` reads the schema from the directory and `fields_of`
resolves every field by name with `?`, so a build that requires an
`environments` field refuses to open every index written before it existed —
over a filter that index does not need, which is the worse failure by some
distance. The handle is `Option<Field>`: resolved with `.ok()`, written only
when present, filtered only when present. An old index opens, confines
nothing, and the claims post-filter keeps its answers right. Rebuilding is
what turns the clause on, and that is honest rather than a limitation —
§10.5's own id-scheme change already made a rebuild the price of entry.

**The field existing is not enough to filter on.** A required clause over a
field excludes every document carrying no value, and no query can tell a
document that was left unlabelled from one that genuinely belongs to no
environment. A *partially* labelled index — a fresh tantivy directory beside
a populated `meta.db`, where the fingerprint check skips most pages — would
therefore answer a confined query with a fraction of its corpus, plausibly
and silently. So the gate is not "does the field exist" but "did one reindex
write the whole corpus": `index_meta` gains `lexical_scheme = env-v1`, set
only by a pass with `skipped == 0`, read back at open. Once set it stays,
because every later write labels too.

**A `TermSetQuery` is not a filter.** It combines its matches with
tantivy's `DoNothingCombiner` and scores a constant 1.0, so each one used as
a required clause adds 1.0 to every surviving score. This turned out not to
be a ranking bug and is still worth fixing, which is the interesting part.
It reorders nothing: an affine shift survives RRF, because `rrf` min-max
rescales each list (`RankedList::confidence`) before it compares anything,
and both `score - worst` and the span are unchanged by a constant. The
reason to make it zero anyway is that the number does not stay inside the
ranking — it is what `lexical_search` reports, and that is the diagnostic
§3.7 keeps reaching for to decide whether a page matched badly or was
crowded out. A BM25 score inflated by however many filters the request
happened to carry is a diagnostic that lies about the retriever it exists to
explain.

So all three filters — section, heading, environment — now go through one
`filter()` helper that wraps the term set in a `ConstScoreQuery` at 0.0. The
section and heading filters had been shifting scores since §3.2; finding
that was a side effect of having to reason about the third one, and it is
the honest account of why they changed in this commit.

#### Shape

The proposal above had `pages` splitting into `contents` (bytes, chunked
once) and `claims` (which environment calls it what). The split turned out to
be unnecessary, and finding that out is most of what this section bought: the
content fold in §3.4 already guarantees one page per distinct content, so
`pages` *is* the contents table, keyed by the path of the one file that
survived the fold. What was actually added is two tables and a column:

```
environments(env_id, name UNIQUE, roots JSON, extends, trusted, origin)
claims(env_id, name, section, page_id, canonical)   -- PK (env_id, name, section)
pages(..., claim_digest)
```

`page_names(name, section, page_id, canonical)` is gone, and its primary key
is the whole change: `(name, section)` used to identify a page, and now only
`(env_id, name, section)` does. `roots` is denormalized into a JSON array on
purpose — an environment's roots are read and written as one list and never
queried across, so `env_roots` would have bought a join and nothing else.

**Inheritance is materialized, not walked.** Each environment's claims are
stored after `extends` has been resolved, which is three times the rows a
chain walk would need and is nonetheless the right answer, because
*membership in the chain is not visibility*: a page `system` claims is not
reachable from `node-v20.18.0` if that environment has its own `node(1)`, so
a query that walked the chain would have to re-derive the child's shadowing on
every lookup. Materialized, both the name lookup and the visibility filter
are a single indexed probe.

**`claim_digest` is what makes the skip safe.** Incremental reindexing skips
a file whose size and mtime are unchanged, and a page's bytes can be
identical while the set of names reaching it moves underneath — a new symlink
beside it, a `.so` stub that now folds into it (§3.3), or an environment
registered that sees it. None of those touches the file. The digest hashes
the page's whole claim set under its environments' *names* (not ids, so
renumbering is not a corpus-wide change) and is compared against the stored
one, which subsumes the name-set comparison that preceded it.

#### Every chunk id in the index changed, so the index is refused rather than migrated

Content-addressed `chunk_id` (§3.4) invalidates every id ever written. That
is not a migration: the lexical and semantic stores are keyed by chunk id and
are told what to forget *by this database*, so an index whose rows were
dropped or rewritten in place would leave orphaned tantivy documents and
arroy vectors that nothing will ever name again — a failure that is silent,
permanent, and worse than the twenty minutes a rebuild costs. `index_meta`
gained an `id_scheme` key, `MetaStore::open` refuses anything but
`content-v1`, and the error says to remove the directory. A fresh database is
stamped; one with files indexed but no key predates content addressing and is
reported as what it is.

#### Environments are registered over MCP, not only discovered

Discovery from `manpath` is the default and not the whole story. The case that
settles the shape is a second machine: copy a host's manual tree to
`/tmp/that-host/man` over `ssh`, register it, and ask questions about *that*
host's tools. Nothing about that tree is on this machine's `manpath`, and no
heuristic will ever find it.

So the environment set is persisted state the client can change, and §6 gains:

| tool | | status |
| --- | --- | --- |
| `list_environments` | the names, their roots, page counts, and which is the default | `ManIndex::environments` |
| `register_environment` | a name and an ordered list of roots | `ManIndex::register_environment` |
| `forget_environment` | drops the claims; pages shared with another environment stay | `ManIndex::forget_environment` |
| `reindex_man_pages` | gains an optional `environment` — index just the new one | `ReindexRequest::in_environment` |

and `search_man`, `get_man_section`, `lookup_flag` and `get_see_also` gain an
optional `environment` — `SearchRequest`, `SectionRequest` and `FlagRequest`
each carry one. Omitted, it is `host`: every root on the manpath, resolved in
manpath order, which is exactly the behaviour that preceded environments.
There is no server yet to expose any of it (§10.1), so these are the index
API the server will call, not shipped tools.

Registering an environment does not index it. The environment exists
immediately and claims nothing, because its roots have not been walked;
`reindex` walks them — it discovers over the manpath *and* every registered
environment's roots — and that is when its pages become findable. A reindex
is what the registration costs, and saying so is better than pretending a
registration is cheap.

Which is why `reindex_man_pages` takes an environment: a registration whose
only way to become searchable is an hour spent proving that nothing on this
host's twenty roots moved is a mechanism nobody will use twice. "Scoping a
reindex" is taken up below, because it turned out to be a question about
§3.4's content fold rather than about environments.

Two corrections to what is written above, both forced by that case:

- **"Every environment extends `system`" is wrong as a rule.** It is right for
  a toolchain on this machine — Homebrew's pages plus the system's is what a
  shell with Homebrew on its PATH actually sees. It is exactly wrong for
  another host, where inheriting this machine's `/usr/share/man` would answer
  questions about that host's `bash(1)` out of this host's manual, silently
  and plausibly. So `extends` is a per-environment field, defaulting to
  `system` for a discovered environment and to nothing for a registered one.
- **A registered tree is an untrusted tree.** §3.3 already has the policy and
  the reason: `ManParser::untrusted()` confines includes to the page's own
  manual root and refuses to traverse symlinks out of it. A tree that arrived
  over `scp` from somewhere else is precisely the case that was written for,
  so trust follows provenance — discovered roots are the host's own, anything
  registered is not, unless the caller says otherwise.

One thing to decide before this ships rather than after: `register_environment`
takes a path and the server then reads and indexes what is there, so the index
will hold searchable excerpts of whatever it was pointed at. The parser only
chunks man-shaped files, which bounds the damage but does not bound the
reading. Requiring the directory to contain at least one `manN` subdirectory,
and recording every registration with its roots, is the cheap version of
making that legible.

#### What it came to

Rebuilt from scratch, since every id changed:

| | shadowing applied | claims | |
| --- | --- | --- | --- |
| pages | 15,937 | **16,292** | +355 |
| chunks | 112,927 | 114,814 | +1,887 |
| flag entries | 75,747 | 79,996 | +4,249 |
| passages (vectors) | 215,410 | 224,085 | +8,675 |
| environments | — | 16 | |
| claim rows | — | 101,341 | |

The +355 is the number §10.5 was written for, and it is exactly the count of
`(name, section)` pairs with more than one distinct content from the table
above: nothing else was admitted. The claim rows came to a third of the
half-million the materialization argument had braced for, because `system` on
this host is small — 2,539 pages — so the inherited base every toolchain
environment copies is small too.

What the per-environment resolution looks like, and the row that matters most:

| environment | extends | pages | claims |
| --- | --- | --- | --- |
| `host` | — | **15,937** | **30,890** |
| `homebrew` | `system` | 9,213 | 18,127 |
| `xcode` | `system` | 8,689 | 14,932 |
| `opam` | `system` | 2,926 | 3,196 |
| `texlive-2026` | `system` | 2,830 | 3,157 |
| `node-v20.18.0` | `system` | 2,627 | 2,896 |
| `usr-local` | `system` | 2,587 | 2,854 |
| `java-25.0.5.0-8-tem` | `system` | 2,568 | 2,835 |
| `node-v18.13.0` … `node-v26.13.0` (6 more) | `system` | 2,540 | 2,807 |
| `system` | — | 2,539 | 2,806 |
| `local` | `system` | 2,539 | 2,806 |

`host` holds 15,937 pages and 30,890 names, which are the two numbers the
index held before environments existed, to the page and to the name. That is
not a coincidence to be pleased about, it is the only acceptable result:
`host` is every root in manpath order, so it *is* the old resolution, and a
discrepancy there would have meant the claims had changed what they were
supposed to be describing. The six extra `node` environments differing from
`system` by exactly one page is the same check from the other end — each
holds its own `node(1)` and nothing else of its own.

The seven `node(1)`s are now seven answers rather than six discarded ones,
and `system` at 15.6% of the corpus is the environment that showed what the
post-filter cost: a ×32 over-fetch became ×205 before anything was thinned.
Both retrievers confine themselves now, and "What the clause came to" below
is what that was worth.

#### What it cost, and the two wrong explanations

The labelled set has no environment dimension: all 74 cases mean "whatever
this host resolves to". So the set cannot say whether environments are a good
idea. What it *can* do is check that the default environment did not get
worse, and the first draft of this section asserted that recall@6 was
unchanged "by construction", because `host` resolves the same 15,937 pages.

That was wrong, and the set caught it:

| | recall@6 | MRR@6 | ms/query |
| --- | --- | --- | --- |
| shadowing applied, 15,937 pages (§3.4) | **78.4%** | **0.598** | — |
| claims, 16,292 pages, filter after fusion | 74.3% | 0.562 | 74 |
| …filter before fusion instead | 73.0% | 0.563 | 70 |
| …plus arroy candidate bitmaps | 73.0% | 0.556 | 70 |
| …plus oversampling ×4 | **77.0%** | **0.587** | 96 |

`host` resolving the same pages is necessary and not sufficient. Three cases
and 0.036 of MRR went missing, against a floor of one case and 0.022
(§10.4), and it took three hypotheses to find out why — the first two are
recorded because both were plausible, both suggested a different fix, and
both were wrong.

**Wrong once: the filter drops a wanted hit.** It does not. `host` claims
97.8% of the index, and the misses are not pages it fails to claim.

**Wrong twice: the re-admitted pages are crowding the window.** This was the
good hypothesis. The 355 pages are near-duplicates *of the pages being
searched for* — Apple's `git` beside Homebrew's, two `errno(2)`s, seven
`node(1)`s — so they land on the queries rather than across the index, and
the misses looked exactly like that: `errno(2)`/`intro(2)` at rank 17,
`git-rebase(1)` at 8, `grep(1)` at 17. Two copies of a page sit at nearly
the same distance from a query, so they should fill a retriever's top-N
together.

It predicted two fixes, and neither worked. Filtering each list *before*
fusion, so no unreachable chunk holds a rank RRF scores, recovered nothing.
Nor did the candidate bitmaps, which confine the search inside arroy rather
than after it — arroy keeps descending until it has `search_k` *candidates*,
so the filter is real and not a post-filter, and it still changed no case.

**Right: arroy's trees were rebuilt over a bigger corpus.** §3.7.12 measured
this index as returning 84.9% of the true candidate window and declined to
buy the rest, because the 15% it lost contained no labelled answer. That was
a fact about one forest. The 355 pages brought 8,675 vectors, the trees were
rebuilt, and three answers moved into the 15% — for no reason to do with
duplicates, claims or filters. Oversampling ×4 recovers them, the scan is
flat from ×4 to ×16, and ×4 is now the default (`store::OVERSAMPLING`).

At ×4 the whole change costs one case and 0.011 of MRR against the
pre-environment index, both inside the floor, for 26 ms a query. That is
parity, and the honest way to describe how it was reached is that the set
could not tell the difference between a regression and a reshuffle, and
neither could the first two explanations of it.

#### The bitmaps are still right, for a reason the set cannot show

They recovered nothing on `host` and they are kept, which needs saying
plainly rather than quietly. `host` is 97.8% of the index: there is almost
nothing there to confine, so there was never much for a filter to win.
Where they matter is the other fifteen environments, and the mechanism is
arroy's own — below 50% of the items it abandons tree descent and sorts the
candidates by hand, so `system` at 15.6% gets **exact** search rather than
85% of a window. The approximate loss that cost `host` three cases does not
exist for a narrow environment at all.

That is a measurement nobody can take with this labelled set, because every
case in it means `host`. It is the second thing §10.5 cannot be scored
against, and it is why the bitmap is justified by what arroy does rather
than by a number.

#### What the clause came to

Rebuilt from scratch, because a tantivy index cannot be labelled in place.
The corpus is identical to the row above it, to the page, the chunk, the
flag entry and the claim — 16,292 / 114,814 / 79,996 / 101,341 over 16
environments, 3,092 shadowed, 0 failed — which is the first thing to check
and the least interesting: a filter that changed what was indexed would be a
bug.

On the labelled set, at `host`:

| | recall@6 | MRR@6 |
| --- | --- | --- |
| claims + bitmaps + oversampling ×4 | 77.0% | 0.587 |
| …plus the lexical clause, over-fetch scaling removed | **77.0%** | **0.588** |

Nothing, and nothing is the right answer. `host` claims 97.8% of the index,
the post-filter was already applying the same predicate to the same
candidates, and the clause only moves *when* that happens. The 0.001 of MRR
is the over-fetch going from ×33 to ×32 — the scaling's own contribution at
`host`, now visible as what it always was, a rounding artefact.

Where it shows is latency in a narrow environment, which is the thing
§10.5's filtering argument was about and the thing the labelled set has no
case for. Warm mean over 12 queries, same six questions, both indexes:

| environment | post-filter, scaled over-fetch | both halves confining |
| --- | --- | --- |
| `system` (15.6% of the corpus) | 67 ms | **40 ms** |
| `host` (97.8%) | 93 ms | 76 ms |

Read the ratio rather than the columns. `host` moved too, and `host` is the
one environment where the clause can only *add* work, so between two
separate builds there is segment layout and page cache in these numbers as
well as the change. What survives that is `system` going from 72% of the
host's cost to 53% of it: a narrow environment is now cheaper than a wide
one in proportion to how narrow it is, which is what asking the retriever
for `limit × 32` instead of `limit × 205` is supposed to buy.

And the cap it removed never bit on this host. The narrowest environment
here is `system` at 15.6%, which scaled by ×6.4 against a cap of ×8. So the
removal is not a recovered measurement, it is a class of wrong answer that
can no longer happen — an environment under an eighth of the corpus
returning fewer hits than it holds — plus the latency above. Saying that
plainly is better than finding a number to dress it in.

One thing the rebuild did measure, unasked. The post-reindex recall check
came back at **0.951 mean, 0.700 worst**, against 0.962 and 0.760 from the
previous build of the same vectors at the same seed and tree count. Same
corpus, same configuration, 1.1 points of mean and 6 of worst probe apart —
wider than the 0.960/0.962/0.966 spread §3.7.14 recorded across seeds, and
the worst probe is the noisier half of the pair by a factor of five. The
labelled set did not move at all between those two forests. That is the
check's resolution, stated from the only angle that can state it: it
separates a forest that split badly (0.872 / **0.300**, §10.5) from one that
did not, and it cannot be read to a point either way.

#### Scoping a reindex, and the fold it re-opened

`reindex_man_pages` takes an environment. A scoped pass walks that
environment's **search path** — its own roots plus what it extends,
transitively — rather than only its own roots, because `resolve_for` applies
first-root-wins over the claims the pass discovered, and a root nobody looked
at contributes no claim to be shadowed by. Scope `homebrew` without walking
the `system` it extends and `homebrew` resolves to its own copies of pages
`system` should have been shadowing.

For the same reason the scope is not "the environment named" but **every
environment whose search path this pass covers**: `homebrew` and the `system`
it extends, and for a full pass all sixteen. Taking the extra ones is free —
their roots were walked either way — and leaving them out would strand
claims the pass was in a position to get right.

Three things a scoped pass must not do, each of which is the same mistake
from a different angle: *treating what it did not look at as information.*

- **Remove what it never looked for.** The removal pass asks which indexed
  paths were absent from this walk; absence from a pass that did not look is
  not evidence that a file is gone. Confined to the roots walked.
- **Drop another environment's claims on a page it rewrites.** Re-inserting a
  page cascades every claim on it away, which is correct when the pass
  recomputed them all and catastrophic when it recomputed one environment's.
  `replace_claims` deletes only the scope's own rows.
- **Rewrite a lexical document with only its own labels and names.** A
  tantivy document cannot be added to in place, so a page's documents are
  deleted and rebuilt — and rebuilt from this pass's group, which knows this
  pass's aliases and this pass's environments. The page's `host` label going
  missing means the clause now excludes it from `host`; an alias only the
  other tree supplies going missing means a name quietly stops matching.
  Both come back from `claims_outside`, which is the one extra query a
  scoped pass runs per page.

#### A scoped pass cannot fold against pages it did not discover

§3.4's content fold is why `pages` never needed splitting into contents and
claims (above): it looks at the whole corpus at once and guarantees one
indexed page per distinct content. A pass confined to one environment looks
at a slice, and the slice is exactly where the duplicates are — a manual tree
copied off a similar machine is mostly pages this host already has, byte for
byte.

Two pages holding one content is not a duplicate, it is a theft. Every
`chunk_id` hashes the content, `chunks` is keyed by `chunk_id`, and the
insert is `INSERT OR REPLACE` — so the second page's chunks are the first
page's chunks, re-pointed, and the first page is left with none.

So `pages` gained `content`, with a `UNIQUE` index, and a scoped pass asks
the database the question the fold answers in memory: is this content already
indexed somewhere I did not walk? If it is, record the environment's claims
against the page that is there and index no second copy — no new page row, no
new chunks, nothing re-embedded. That is what makes a copied tree nearly
free, and `ReindexReport.folded` counts it. Only for what is *outside* the
walk: inside it the in-memory fold is authoritative, and a page the database
returns from a walked root is one this pass is already deciding about.

`folded` later grew to cover a second shape, and the growth is why the full
pass stopped being slow (below): a page whose file this pass *did* walk,
whose bytes are unchanged, and whose claims are not. There is nothing to
parse and nothing to embed — only a claim set to replace — so it takes the
same outcome rather than a rewrite, whether the claims moved because a tree
was registered, forgotten, or folded into this page from elsewhere.

The constraint then caught a bug in this very change, which is the better
argument for writing an invariant down than for trusting it — and the whole
of what follows came out of one line.

A scoped pass has to leave a fingerprint for the copy it folded away, or the
next pass reads and hashes that file again to reach the same conclusion. The
removal pass decides what to delete from what is no longer *live*, and
"live" had meant "is some group's representative file" — which a folded copy
is not. So liveness was widened to mean "the walk returned it", and both
halves of that turned out to be wrong in opposite directions.

**Too wide.** Two copies of a page are one group, and *which* copy
represents it is decided by root order, so searching the same roots in a
different order moves the page to the other copy's path. Under the old
meaning the row at the old path was not live and was removed; under the new
one the file is still on disk, so nothing removed it and the page was
indexed twice. The existing test for this asserts only that one copy was
shadowed, so it would have passed — the unique index is what turned it into
a failure, and the removal pass now asks two questions rather than one: a
file gone from disk loses its fingerprint, and a file still on disk whose
page moved loses its page.

**Too narrow.** A `.so` stub may point out of its own root, which makes the
*target* the group's representative: `/usr/share/man/man1/cvcp.1` on this
host is one line of `.so` pointing into
`/System/Library/Filesystems/acfs.fs`, a directory no manual root contains
and no walk will ever return. Judged by the walk alone those pages are not
live, so a reindex that changed nothing deleted them and the pass after
re-indexed them: **75 pages on this host, oscillating**, reported as removed
by a no-op pass. So liveness is the union — every path the walk returned,
and every group's representative — because those are two different sets in
two different directions and the removal pass needs both.

The skip check moved for the same reason, from the file's path to the page's
content. A folded file has a fingerprint and no page of its own, so asking
for its claim digest by path finds nothing and the file never skips.

An index written before the column cannot answer any of this, and guessing
would mean the second page row. A scoped pass refused it by name
(`Error::CannotScope`, quoting how many pages were unhashed) and said to
reindex every root once first, which was a thing you were going to do anyway
to get a labelled lexical index (above). That guard is gone in §10.6, along
with the state it guarded against: content became the page's key, so an
indexed page whose content the index does not know is no longer a thing that
can exist. A full pass remains the only one
that may turn the environment clause on, for the same reason it always was:
it is the only one that wrote everything.

#### What it came to, and the window it leaves open

This host's own index, 16,292 pages, with its `/usr/share/man` copied
elsewhere as if it had arrived from another machine — 2,983 files, 25 of
them altered — then registered and indexed. The same job three times, from
the same starting index: scoped, unscoped as the full pass was first
written, and unscoped once it reclaims.

| | indexed | updated | folded | skipped | time |
| --- | --- | --- | --- | --- | --- |
| scoped to `host-b` | 21 | 0 | **2,509** | 0 | **17 s** |
| a full pass, as first written | 21 | **2,509** | 0 | 13,783 | **931 s** |
| a full pass, reclaiming | 21 | 0 | **2,509** | 13,783 | **21 s** |

All three end at the same index, to the row: 16,313 pages, 114,918 chunks,
80,179 flag entries, 104,137 claims. And a full pass run over the scoped
result afterwards reports nothing to do — 0 indexed, 0 updated, 0 removed,
16,313 skipped in 9 s — which is the assurance that matters more than any
ratio: the scoped pass did not leave the corpus in a state only a scoped
pass can read.

The third row is the interesting one, and it was not the plan. Scoping was
built to make the first row possible, and the 17 s against 931 s looked like
its vindication. It was not. Almost none of that gap was the walking the
scope skips; it was the `updated: 2,509` in the middle row. A full pass
folds globally, so the copied tree's 2,509 byte-identical pages merge into
the host's existing groups — whose claim sets now include `host-b`, so the
claim digest moved, so the page was rewritten, so it was **re-embedded**.
2,509 pages whose bytes nobody touched, through the model again, to compute
vectors identical to the ones being discarded.

So a page whose content hash is unchanged now has its claims replaced rather
than its row re-inserted, in a full pass exactly as in a scoped one — the
machinery the scoped pass already needed, `touch_file` plus
`replace_claims`, reached by the same decision. A full pass costs 21 s
instead of 931. That is §3.7's recorded open item closed, not narrowed: a
page whose claims change is no longer re-embedded, whatever the pass.

Which leaves scoping's own contribution measurable, and it is the four
seconds between the first row and the third. That is what 13,783 digest and
fingerprint comparisons cost on this corpus, and it is the honest size of
the feature: scoping is what lets a pass *not look* at the rest of the
corpus, worth more the larger the untouched part grows and the slower the
filesystem under it, but it was never the fifty-three times. The re-embed
was. A measurement that attributes a saving to the change you happened to
be making is the easiest kind to get wrong, and this one only came apart
because the obvious follow-up was cheap enough to build and measure.

Three notes from building it. `folded` became an outcome of its own rather
than a subset of `indexed` — the scoped pass used to report `indexed 2,530`
for 21 pages it wrote and 2,509 it did not, which hid exactly the number
this section is about. And `force` deliberately does not take the reclaim
path: `force` is "read it all again and mean it", so it re-parses and
re-embeds, because the one thing it exists for is the case where you no
longer trust what is on disk to describe what is in the index.

A third, which is the same trap twice. `touch_file` was an `INSERT OR
REPLACE`, and the reclaim path made that fatal: `pages.path` references
`files` and cascades on delete, `REPLACE` is a delete, so touching the file
deleted the page row the next statement was about to claim against. Two
tests failed on a foreign key. `put_environment` hit the identical cascade
earlier in this project (above), which is the argument for the upsert being
the default shape in this codebase rather than the thing you reach for after
a failure — `INSERT OR REPLACE` on any row another table points at is a
delete waiting to be discovered.

The limitation was worth stating exactly, because it was narrower than it
sounded, and §10.6 closes it. Two *scoped* passes could disagree. A pass
scoped to `host` that rewrote a page a `host-b` pass had folded into
replaced the page row, and `host-b`'s claim on it cascaded away — so
`host-b` lost that page until its own next pass. It healed rather than
rotted, and a full pass never opened the window at all.

What closes it is re-keying `pages` by content and letting several files
point at one page — the `contents`/`claims` split the proposal above called
for and this section called unnecessary. It was unnecessary *because the
full pass folds globally*; a scoped pass is precisely the case that makes it
necessary again.

#### What this cannot be scored against

Tuning any of it needs cases that name an environment, and writing those
means deciding what a right answer is when two `node` versions both document
the flag that was asked about. Nothing in §10.4's method covers that yet.


### 10.6 Pages keyed by content

§10.5 left one window open and named the fix. A page row belonged to a
*path*, and `claims` cascaded off the row, so a pass that rewrote what one
path held deleted the page and took every environment's claim on it along —
including claims of environments whose own copy of those bytes was untouched
and still on disk. Two scoped passes over overlapping content could
therefore disagree, and the fix named was to re-key `pages` by content and
let several files point at one page.

That is what this is. `pages.content` becomes `NOT NULL UNIQUE` and
`pages.path` goes away; `files` gains a `content` naming the page that file
holds. The two directions of one relation: a page is a distinct piece of
text the index holds once, and the files holding it are a fact about the
disk rather than about the page.

#### A page is live while some file names it

The whole of removal is now one predicate — a page is live exactly while
some `files` row names its content — and that is correct for a scoped pass
without the pass having to know anything about scope, because a scoped pass
deletes only the file rows under the roots it walked. Every other
environment's files stay, and so do the pages they hold.

Three things disappeared rather than being fixed, which is the better
outcome and the sign the old key was wrong rather than merely awkward.

The *orphan* pass is gone. It existed because which copy of a duplicated
page represented it was decided by root order, so searching the same roots
in a different order moved the page to the other copy's path and the row
under the old path had to be hunted down and dropped. A page keyed by
content does not move when the walk reaches a different copy first; the
question is not answered, it is unaskable. §10.5 records the double-indexing
bug and the silent-shadowing bug that this question produced, both of them
mine, both introduced while widening what counted as live.

The fold's *eligibility check* is gone. A fold had to confirm it was not
claiming against a page row the same pass was in the middle of removing, a
row identified by a path the pass might be deleting. The page a fold lands
on is now identified by the content just hashed off disk, and a row keyed by
content is not something this pass can be in the middle of taking away.

`Error::CannotScope` is gone, with the guard and the measured migration that
existed to make the guard pass. It refused a scoped pass on an index whose
pages had no content recorded, because such an index could not answer what
the fold needed. There is no longer any such thing as an indexed page whose
content the index does not know: the column is the key.

#### A group knows which files hold it

Keying by content is not enough on its own, and the gap is worth recording
because the first version had it. The page's liveness is answered from
`files`, so every file that holds a page has to say so — not just the copy
that represented it. Under the old scheme the other copies got a fingerprint
and nothing else, so after a full pass had folded two roots' copies into one
page, the copy that lost the coin toss named nothing, protected nothing, and
a scoped pass rewriting the winner would still have dropped the page.

So `PageGroup` gained `duplicates`: the other files whose bytes are this
page, from the content fold. Symlinks are not among them — one inode, folded
before a group exists, contributing a name rather than a file. Nor are `.so`
stubs, and that one is a judgment rather than a detail: a stub's own bytes
are a single include line, so it holds a *reference* to the page and not the
page, and counting it as a holder would keep a page alive after the text it
pointed at was gone.

#### The writes that had to change shape

`insert_page` became `write_page`, an upsert on content. `force` is what
forced it: force deliberately skips the fold, so it arrives at a page the
index already has and asks for its chunks and vectors to be rebuilt — and
re-inserting the row would cascade other environments' claims away, which is
the fault this keying exists to fix. Force is no more entitled to it than
any other pass. The ids a re-parse produces are the ids already there, since
they hash the same bytes and the same headings, so the writes land on the
same rows. One test caught this immediately, which is the argument for
having had it.

`touch_file` stays an upsert for the reason §10.5 records, though the
particular cascade that taught the lesson is gone with `pages.path`:
`INSERT OR REPLACE` on a row anything may come to reference is a delete
waiting to be rediscovered.

`ReindexReport` gained `dropped`. `removed` counts files whose fingerprints
went and was the only removal number there was, because a page died with its
path. The two now differ in both directions: deleting one copy of a
duplicated page removes a file and drops no page, and rewriting a page only
one root supplies drops a page and removes no file. A pass that quietly
dropped twenty-one pages while reporting `removed 0` is how this came up.

#### The one thing the new keying broke

A page that outlives the path a pass took it off keeps its text and its
rows — another root holds those bytes — but its *lexical documents* were
written with a label for every environment that claimed it, and the pass has
just released its own. Under the old keying the page was deleted outright,
so the question never arose; keeping it correctly is what created it.

Nothing answers wrongly, because claims decide what becomes a hit, so the
page is retrieved under a scope that cannot materialize it and the hit is
dropped. But it spends a retrieval slot on every query until whichever
environment does supply the page happens to be reindexed, and a probe
confirmed it rather than inferred it: confined to one host, the clause
offered two copies of a page where one of them was no longer that host's.

So a displaced survivor is relabelled, rebuilt from the database rather than
from the pass's resolution — which never looked at the roots that still hold
the page. The claims that are left are the answer: they say which
environments reach it and under what names. It costs a re-parse of a file
outside the scope, which is a deliberate exception to what scoping is for,
bounded by the number of pages a pass displaced.

#### The migration

`pages` is rebuilt rather than altered, because SQLite will not drop a
column a constraint mentions nor add `NOT NULL UNIQUE` to one that exists:
copy into a table of the right shape, swap the names, check the foreign
keys. `page_id` carries across unchanged, which is what lets `chunks`,
`see_also` and `claims` keep pointing at the rows they already point at —
nothing below a page is rewritten and no vector is recomputed. Foreign keys
are off for the swap, since dropping the old table while `chunks` still
references it would otherwise cascade the index away, and
`foreign_key_check` is asked to confirm the result rather than assumed to be
fine.

`files.content` is backfilled from two sources, and the second is the point:
the old schema recorded the link only for the copy that represented the
page, so every other holder has to have its bytes read and hashed. A copy
that names nothing protects nothing, which is the whole reason the column
exists. A `.so` stub hashes to its own include line and matches no page,
which is correct by the rule above.

#### What it came to

This host's index, migrated in place, then a second manual tree registered
twice over: once with 25 of its 2,983 files altered, once byte-identical.
Then 25 of the pages the altered tree *shares* with this host rewritten, and
only that environment reindexed — the pass that used to take the page away
from everyone else.

| | indexed | updated | folded | skipped | dropped | time |
| --- | --- | --- | --- | --- | --- | --- |
| open the migrated index, full pass | 0 | 0 | 0 | 16,313 | 0 | 14 s |
| register `host-b`, 25 files altered, scoped | 25 | 0 | 2,506 | 0 | 0 | 20 s |
| register `host-c`, the same tree unaltered, scoped | 0 | 0 | 2,529 | 0 | 0 | **8 s** |
| rewrite 25 of `host-b`'s shared pages, scoped | 0 | 25 | 2 | 2,511 | **0** | 20 s |
| a full pass over the result | 0 | 0 | 18 | 16,324 | 0 | 9 s |
| and again | 0 | 0 | 0 | 16,342 | 0 | 7 s |

The migration is a no-op to the row: 16,313 pages, 114,918 chunks, 80,179
flag entries and 104,137 claims before and after, with every file given a
content and no page left unheld. Nothing was re-embedded, because `page_id`
survives the rebuild and the chunk ids hash text the migration never
touched.

The third row is what keying by content buys when it is not fixing
anything: a whole second manual tree, 2,983 files, in eight seconds and
**zero new pages** — every one of them folded onto a page already here.

The fourth row is the window, closed and measured. Twenty-five pages shared
with two other environments rewritten under one of them, and `dropped 0`:
nothing was taken from anybody. The claim counts say it plainly — `host`
30,890 before and 30,890 after, `host-c` 2,796 and 2,796, while `host-b`
went 2,796 to 2,787 as its own pages changed and nine aliases stopped
reaching them. Under the old keying this same pass took the page from every
environment that shared it; the unit test for it fails on the old code with
exactly that complaint, which is the only proof worth having.

The last two rows are the residue, and it is worth naming rather than
rounding off. A full pass over what a scoped pass left is not immediately a
no-op: eighteen of 16,342 pages have a claim digest a full pass computes
differently, so it rewrites their claims — no parse, no embedding, no page
added or dropped — and every pass after that is a complete no-op. A scoped
pass leaves a state a full pass agrees with after one reconciliation of a
tenth of a percent of the corpus, which is a convergence rather than a
disagreement, but it is not nothing and the mechanism is not understood.

The sweep was also checked against the index it replaced, on a pass that
dropped 21 pages: every one of them was a page no file on disk held, and
nothing a file still held was touched.

The labelled set does not move, which is the expected answer and the reason
to run it: 55.4% recall and 0.426 MRR lexical, 77.0% and 0.588 hybrid,
identical to §10.5. None of this is about retrieval. It is about what the
index is allowed to forget.

## 11. The server

`manpage-mcp-server` is the last crate and the thinnest: five modules, 1,500
lines of which 309 are comment, over a `manpage-index` that already answered
every question the tools ask. Most of it is the translation — declared
inputs and outputs, parsing a section string a model can produce into the
`SectionFilter` the index wants — and none of that is interesting. What
follows is the part that was not mechanical.

### 11.1 One mutex, and the blocking pool, and why both

`ManIndex` is `Send` and deliberately not `Sync` — a rusqlite `Connection`
holds a `RefCell` — so it lives behind an `Arc<Mutex<_>>`. That much is
forced. What is not forced, and is the load-bearing half, is that every call
touching it runs on `tokio::task::spawn_blocking`.

Nothing the index does is asynchronous. SQLite reads, tantivy searches and
the embedding model are all blocking work and the model is the slow one, so
an `async fn` that called them directly would hold a runtime worker for the
whole query; `reindex` would hold one for minutes. The stdio transport shares
that runtime. A server that cannot read its own input while answering cannot
be pinged, cancelled, or told to stop — and from the client's side a server
that has stopped answering pings is a server to kill.

One mutex rather than a pool of connections means queries serialize, which
is a deliberate ceiling rather than an oversight: this server answers one
agent on one machine, a reindex has to be exclusive anyway, and a second
connection would buy concurrency the caller has no way to use while costing
a second page cache and a second set of locks against the same files.

The lock is taken *inside* the blocking closure and dropped at its end, so no
guard is ever held across an await. A poisoned mutex is reported as what it
is — a previous call panicked while holding the index, restart the server —
rather than panicking again: the process is still serving, and the caller
deserves an error it can read.

### 11.2 What the tests caught, which was the server and not the tests

The tests are an in-process client over a `tokio::io::duplex` pipe, speaking
the real protocol to the real handler over a real index built from real man
pages. Nothing reaches into the server's own types, and that is the point: a
test calling `ManServer::search_man` directly would pass while the schema
the server publishes, the JSON it serialises and the errors it reports were
all wrong, and those are the only things a caller ever sees. Six of the
first seventeen failed, and all six were the server and not the test.

**A bound advertised and not applied.** `get_man_section` clamped `max_chars`
to `1..=40_000` and said so in its schema, while `manpage-index` clamps it to
`200..=64_000` underneath. A caller asking for 40 characters got 200 and no
indication of it. The fix is a `SECTION_CHARS_MIN` the server states in the
same place it states the others; the floor itself is right, because below a
couple of hundred characters a clipped body is not an answer, only evidence
that one exists. A bound a layer does not enforce is a bound it should not
advertise.

**A missing page was an error on one tool and an answer on two.**
`lookup_flag` and `get_see_also` both carry `page_found: bool`.
`get_man_section` returned `invalid_params`. But a page this host does not
have is not a malformed request — the question was well formed and the answer
is that it is not installed, which is something a caller needs to act on,
and reporting it as a failure invites a retry. All three page tools now say
it the same way. `rmcp` sharpens this: a tool's `Err(ErrorData)` becomes a
JSON-RPC error rather than a result with `isError` set, so the choice is
between an answer and a transport-level failure, with nothing in between.

**`Json<Vec<T>>` is not structured output.** `list_environments` returned a
bare array and therefore reached the client with no `outputSchema` and no
`structuredContent` at all, as a text block — MCP's structured content is an
object, and `rmcp` says so in `Json`'s own documentation. One wrapper field
(`EnvironmentsOut { environments }`) is the price of being machine-readable.
The test that caught it asserts every tool publishes an output schema, which
is the general form of the bug.

Two more came out of the same pass without a test failing first. The search
hit's `chunk_uri` is built by `manpage-index` and parsed by `resources::read`,
which agree by construction and have no reason to keep agreeing; a test now
reads every hit's own URI as a resource. And `register_environment` sat on
`put_environment`, which upserts: a name already taken was silently
*overwritten*. For a tree registered earlier that is the useful behaviour —
it is how you correct its roots — but for one of the host's own it is silent
damage, replacing the manual's roots and flipping `trusted` to false, which
is what decides whether a `.so` include may leave the tree (§3.3). A
discovered environment is no longer writable through the tool.

### 11.3 The deadlock was in the harness, and it is worth naming

The first test run hung with no output for ten minutes. `serve()` completes
the initialize handshake, so a server awaited before its client exists is
waiting for a request nothing will ever send:

```rust
let server = ManServer::new(index).serve(server_io).await?;  // never returns
let client = ().serve(client_io).await?;                     // never reached
```

Both halves have to be in flight at once — the server spawned, then the
client. This is not a quirk of the test: it is the same reason the real
binary opens the index *before* serving. A broken index becomes an exit code
and a line on stderr rather than a server that accepts `initialize` and then
fails every call it is given.

### 11.4 Progress, throttled by time and not by count

§6 asked for progress notifications during long rebuilds, and they are the
one place the threading rule has to be worked around rather than just obeyed.
`ManIndex::reindex` calls back `(done, total)` from the blocking pool;
`notify_progress` is async. So the ticks travel over an unbounded channel
whose `send` does not block — the property that matters, because the walk
must never wait on a client that has stopped reading — and a task on the
runtime forwards them.

They are throttled to one every 500 ms, by the clock and not by a stride in
files. A stride fires constantly through a run of cached pages and goes quiet
through the slow ones, which is backwards: what a caller wants to know is
that the server is still alive, at a rate that does not depend on what it
happens to be doing. The last tick always goes out whatever the clock says,
so a caller's final reading is the real total rather than whatever the
throttle let through. And nothing is sent at all unless the request carried a
`progressToken`, which is both what the protocol requires and the only thing
there would be to address a notification to.

Two sentences above are now wrong, and §37 is what makes them wrong: the
callback carries a phase-named tick rather than `(done, total)`, and the last
tick of each *phase* goes out rather than one last tick of the pass. The
argument in this subsection was right and the code did not implement it —
only the consumer was throttled by the clock, while the producer strode by a
count of files. §37.1 is the measurement.

### 11.5 Completions, which exist for the two arguments a model guesses

Page names and headings both look guessable and neither is. A model asked for
a heading will write `FLAGS` or `EXIT CODE`; the page has `OPTIONS` and `EXIT
STATUS`. So `completion/complete` answers from the index: `name` by prefix
over the claims table, `heading` and `flag` for a *named* page, `environment`
and `section` from what exists. Headings are refused without a page rather
than offered generically, because `DESCRIPTION` appears on sixteen thousand
pages and a list of every heading in the manual is noise.

Dispatch is on the argument's name, not on the reference it belongs to. The
reference can only be one of the two URI templates — this server publishes no
prompts — and the names those templates bind are the same names the tools
take, so the reference adds nothing to decide with. An argument the server
has nothing to say about gets an empty list, which is the protocol's own way
of saying there are no suggestions.

The `LIKE` prefix is escaped, which is not pedantry: a page name can contain
`_`, which SQLite's `LIKE` reads as "any character", so completing `ssh_`
would have offered `sshd`.

### 11.6 Driven against the real index, and the one thing that was broken

The tests run against a two-page fixture. The host's index is 16,292 pages,
114,814 chunks, 79,996 flag entries, 31,720 `SEE ALSO` edges and 101,341
claims across sixteen environments, and driving the release binary against it
by hand over stdio is what found the only real defect left.

| | |
| --- | --- |
| the whole tool list, as JSON | 14,643 bytes |
| `search_man`, prose, first call | 1,976 ms |
| `search_man`, prose, warm | 25 ms |
| `lookup_flag`, exact | 2 ms |
| `get_man_section`, one heading of ssh(1) | 3 ms, 8,807 bytes |
| `get_see_also` on mount(8) | 2 ms, 1,811 bytes, 14 references, 13 installed |
| `completion/complete`, `ssh-` → 9 names | under 1 ms |

The two-second first search is the embedding model loading and its first
inference; everything after it is warm. The tool list is the one number worth
staring at: 14.6 KB of schema, something like 3,700 tokens, is what this
server costs a caller before it has answered anything. It buys eight tools
whose descriptions say when to reach for each, and the alternative — fewer,
vaguer tools — moves that cost into the calls instead. But it is not free and
it is not small.

**The defect.** `lookup_flag` on rsync(1) for `--bwlimits` returned
`page_found: true`, no exact match, and an empty near list. The flag is
`--bwlimit`. A near-miss list that is empty exactly when the caller typed one
character too many is worse than no near-miss list at all, because that is
the commonest way to get a flag wrong, and it is the case the whole feature
exists for.

The cause was that `near_flags` was a single SQL `LIKE '%query%'`: it finds a
stored flag that *contains* the query and cannot see a stored flag that the
query contains. So `--strip-component` found `--strip-components`, which is
why the behaviour looked right, and `--bwlimits` found nothing. The fix adds
edit distance over the page's own flags, computed in Rust rather than in SQL
because the candidate set is one page.

How large that set can be was worth checking rather than assuming. §5.2 says
bsdtar's `OPTIONS` names 127 flags and it is easy to take that for the
ceiling; the real one on this host is `g++-16` at **3,099**, then
`libcurl-symbols` at 1,115 and `perltoc` at 1,062. So the worst case is
three thousand short-string Levenshteins, not a hundred — and it measures at
**7.7 ms** for a mistyped flag on `g++-16`, 2.4 ms on `libcurl-symbols`, 0.3
ms on tar(1). It only runs when nothing matched exactly, so the common path
never reaches it at all.

Both rules needed a floor, and the floors are the measured part. Edit
distance gets a quarter of the query's length, capped at three: a fixed
budget is wrong at both ends, since one edit in `-x` reaches every other
single-letter flag while three in `--strip-components` is still obviously the
same flag. And containment needs three characters of agreement — the first
version had none, which made the reverse direction match almost everything,
because `--bwlimits` contains `b` and so rsync's `-b` was a containment hit.
Containments sort ahead of edits, so eight single letters filled the list and
crowded out the answer. The probe showed exactly that: `--bwlimits` offered
`--bwlimit` first and then five single-letter flags, and `--stripcomponents`
offered six single letters and not the flag it meant at all.

With both floors, against the real index:

| asked for | offered |
| --- | --- |
| `rsync --bwlimits` | `--bwlimit limit` |
| `tar --strip-component` | `--strip-components count` |
| `tar --stripcomponents` | `--strip-components count` |
| `git --no-pagr` | `-P, --no-pager` |
| `ls -lah` | — |
| `g++-16 --fno-exceptons` | `-Wno-exceptions` |

One offer each, the flag meant, and nothing else — the near list stopped
being a list. `-lah` returning nothing is right rather than a regression: a
group of short flags is not a flag, and the three it decomposes into were
only ever reachable by the same rule that made `-b` a match for
`--bwlimits`. The last row looks like a miss and is not: `-fno-exceptions`
is not an entry on gcc's page at all — the page explains it inside
`-fexceptions`'s prose and never pairs it — so `-Wno-exceptions` at two
edits is the closest thing the page actually documents.

This is `manpage-index`'s code and not the server's, and it had been wrong since
§5.2. Nothing found it because nothing had asked it a question a person would
actually mistype. The server's own test for near misses passed throughout,
because the flag it happened to use was `--strip-component` — a prefix, the
one direction that worked. A test that proves a feature with its easiest case
is a test that will keep passing while the feature rots.

The labelled set does not move, which is the expected answer and the reason
to run it: 74 cases, 55.4% recall and 0.426 MRR lexical, 77.0% and 0.588
hybrid, to the case identical to §10.5 and §10.6. `lookup_flag` is not on
the retrieval path at all — it is an exact match against `entry_flags` and
then this fallback — so a change to it cannot move recall, and the run is
there to show that it did not.

## 12. Why a paraphrase misses, decomposed

§11.6's caller reported that prose search never reached `flock(2)`. §10.4
already says the labelled set cannot answer this: every one of its 74 cases
was written alongside the system, so each shares vocabulary with its target.
A query that shares none is a different question, and the set contains no
such query.

`crates/manpage-embed/examples/why.rs` asks it. `probe` decomposes the set's own
misses; `why` takes a page and a list of queries on the command line and
reports the target's best rank in each place it could be lost: `exact` (an
exhaustive cosine scan of all 88,661 vectors), `ann` (what arroy returns for
the same window), `lex` (the same query through a lexical-only index),
`fused`, and `final`. It also reports the target's rank and cosine over the
whole corpus — not just the window — and which of its chunks answered,
because "absent" cannot tell a near miss from a model that never had the
passage anywhere near the question.

Ten queries against `flock(2)`, two of which work:

| query | exact | ann | lex | final | cosine | ceiling |
| --- | --- | --- | --- | --- | --- | --- |
| apply or remove an exclusive advisory lock on an open file | 1 | 1 | 2 | 2 | 0.835 | 0.835 |
| take an exclusive lock on a file | 3 | 3 | 9 | 1 | 0.786 | 0.815 |
| claim a file for yourself | 5620 | – | – | – | 0.571 | 0.683 |
| claim a file for yourself so no other process can touch it… | 477 | – | – | – | 0.611 | 0.675 |
| stop two programs writing the same file at once | 76 | 76 | – | – | 0.673 | 0.739 |
| make sure only one process touches a file at a time | 78 | 78 | – | – | 0.687 | 0.751 |
| ensure only one process at a time may modify a file… | 65 | 64 | – | – | 0.675 | 0.729 |
| prevent simultaneous writes from clobbering each other | 69 | 69 | – | – | 0.668 | 0.739 |

### 12.1 It is not the trees, and it is not the embedding

`exact` and `ann` agree to within one rank on every query measured: 76/76,
78/78, 65/64, 69/69. The forest is not losing the answer, which is what the
reindex-time recall check (0.939 mean, 0.64 worst) already said and this
confirms per query.

Nor is the embedding blind to the relationship. The control scores 0.835
against `flock(2)`'s `NAME` line. The failing paraphrases score `flock(2)`
between 0.668 and 0.687 against a corpus ceiling between 0.729 and 0.751 —
a gap of **0.06**. The model does put the paraphrase near the answer. It
puts 65 to 78 other chunks very slightly nearer, and at 0.0008 of cosine per
rank that is a dense band rather than a judgment.

On three of the four concurrency paraphrases the chunk that answered was
`NOTES`, not `NAME` or `DESCRIPTION` — "Processes blocked awaiting a lock may
be awakened by signals" is the sentence closest to "while others wait their
turn". The page's actual thesis, `flock applies or removes an advisory lock`,
is the one the paraphrase cannot reach, because `advisory` is the word the
caller did not know to use. That is the vocabulary gap, in one line.

One correction worth recording, because it cost half an hour: `VectorStore`
reports scores the way arroy does, `-(1 - cos) / 2`, so that the exact and
approximate lists can be compared without knowing which produced which. Read
raw, a healthy 0.835 looks like a broken -0.083, and the whole corpus looks
like it spans 0.13 of a negative band. `why` prints `1 + 2·score` and names
it a cosine for exactly this reason.

### 12.2 It is a ranking margin, and no fusion knob reaches it

At the shipped rule — `k = 60`, lexical 0.8, semantic 1.0, `best_bonus` 0.8 —
a semantic-only hit at rank 76 scores `1.8 × 1/136 = 0.0132`. A lexical-only
hit at rank 1 scores `1.8 × 0.8/61 = 0.0236`. `flock(2)` loses by 1.8×.

For a semantic rank-76 hit to beat a lexical rank-1 hit the lexical weight
would have to fall below **0.449**; the weights sweep's lowest row is 0.5.
§3.7.4 already names the consequence — the lexical list's "rank 1 lands
between the semantic list's ranks 16 and 17" — and calls it less alarming
than it sounds. It is: 16 is generous. It is also about sixty ranks short of
where this answer sits, and no setting of `k`, the weights or the bonus
closes a gap that large without destroying the queries the lexical half
exists to answer.

### 12.3 The half that knows nothing outranks the half that knows something

`lex` is absent for every failing paraphrase: BM25 never had `flock(2)` at
any depth it was asked for. What it had instead was `file(1)` — on the word
"file" — then `zshexpn(1)` and `snfs_config(5)`. Those enter fusion as rank
1 and win, and there is no no-match signal anywhere to stop them. A lexical
list whose every hit is noise is indistinguishable, to a rank-only rule,
from one that nailed the answer.

The information that would separate them is computed and discarded. `search`
builds `lexical_scores` and `semantic_scores` and attaches both with
`RankedList::with_scores`, but `confidence()` is only consulted under
`TieBreak::Confidence`, and `Fusion::default()` is `TieBreak::Id`. So on
every shipped search the scores are gathered, passed into fusion, and never
read. `flock(2)` at 0.687 against a 0.751 ceiling is a 9% deficit; fusion
sees a 78-rank one.

### 12.4 The discriminator is the section, and the filter does not work

Every one of the top 20 semantic hits for "make sure only one process touches
a file at a time" is in section 1 — `gpaste(1)`, `dash(1)`, `zshmisc(1)`,
`perlipc(1)`, and at rank 18 `lockf(1)`, which is arguably a correct answer.
`flock(2)` is in section 2. The section is the whole discriminator, and the
page prior exists to apply it — but §3.7.6 is explicit that the prior
reorders the fused window and nothing outside it.

So the caller's own lever is the `sections` filter, and **it does not
confine the search**. `request.sections` and `request.headings` are read in
exactly one place each, `lexical.rs:338` and `:341`, inside the lexical
retriever. The semantic retriever is called with the environment and nothing
else, and nothing filters the fused output. Measured:

| call | result |
| --- | --- |
| `sections: ["2","3"]`, "make sure only one process touches a file…" | **6 of 6** returned hits outside those sections; top hit `zshmisc(1)` |
| `sections: ["2","3"]`, "ensure only one process at a time may modify a file…" | 5 of 6 outside |
| `headings: ["OPTIONS"]`, "how do I limit the transfer rate" | 2 of 6 outside, one of them a `DESCRIPTION` |

§2 and `SearchParams` both call these confinement — "Sections to confine the
search to". They confine one retriever of two, and it is the retriever that
decides a prose answer which goes unconfined. Narrowing the sections on a
prose query therefore makes it *worse*: it shrinks the only list the filter
reaches, while the list that produces the answer is untouched. §11.6's
caller asked for `["2","3"]` and got section 1 back, which is why it
concluded the search had never heard of `flock(2)`.

This was a bug, not a tuning question, and §13 is the fix: the filter is
passed into `SemanticIndex::search` the way `environment` already was,
confined inside arroy rather than applied afterwards, for the reason §10.5
gives — an approximate retriever returns its own top-N, so a chunk the
caller cannot see consumes a slot before anything downstream exists to
remove it.

### 12.5 `SKIP` matches headings exactly, and manuals do not

`passage::SKIP` skips 25,373 chunks of the 114,814. It misses about 2,700
more, because it compares whole headings and the corpus does not agree on
them: `COPYRIGHT AND LICENSE` (791), `AVAILABILITY` (552), `LICENSE` (264),
`ACKNOWLEDGEMENTS` (190), `MAINTAINERS` (185), `COPYRIGHT AND LICENCE` (104),
`CONTRIBUTORS` (83), `AUTHOR(S)` (67), `DISCLAIMER OF WARRANTIES` (63),
`TO DO` (54), `LICENSE AND COPYRIGHT` (44), `TODO` (39),
`COPYRIGHT AND DISCLAIMERS` (36), and a long tail of spellings.

They surface: seven of the top twelve for "claim a file for yourself" were
copyright or TODO chunks, five of them consecutive near-identical
`IO::Pager` notices. Thousands of nearly identical vectors are an attractor
for any query with no strong signal.

It is still not the cause of §12.2. Removing every one of them would not
promote a chunk from rank 5,620, and the failing concurrency queries have no
boilerplate in their top 20 at all. Worth fixing for the embedding cost and
the noise floor; not worth hoping it fixes recall.

### 12.6 What this leaves

Ranked by evidence rather than by appeal:

1. `sections` and `headings` confine the lexical half only (§12.4). A bug,
   measured, with a known fix. **Fixed in §13.**
2. Fusion discards the scores it is handed (§12.3). The margin that would
   distinguish a 0.687-against-0.751 near miss from a 78-rank miss exists at
   fusion time and is unused. **Measured in §14, and it cannot be used: the
   boundary that makes the retrievers interchangeable is what makes their
   scores incomparable.**
3. `SKIP` leaks ~2,700 boilerplate chunks (§12.5).
4. Pure-synonym paraphrase is a model limit at the margin, not a wiring
   fault (§12.1). Closing a 0.06 cosine gap across 70 ranks is a reranker's
   job, or query expansion's, and neither is a knob this design already has.

And one thing the set cannot tell us, which §10.4 should have: whether the
77% hybrid recall understates the truth. `open(2)` on `O_EXLOCK` outranking
`flock(2)`, and `lockf(1)` at semantic rank 18, are both arguably right. A
labelled set with one correct page per case cannot say so.

## 13. Confinement reaches both halves

§12.4's bug: `sections` and `headings` were read in one place each,
`lexical.rs:338` and `:341`, inside the lexical retriever. The semantic half
was asked for its own global best and nothing downstream checked, so
`sections: ["2","3"]` on "make sure only one process touches a file at a
time" returned six hits, all of them in section 1.

### 13.1 The shape of the fix

Three pieces, and the first is the one that matters.

**`semantic::Confinement` is what a query may see.** One struct carrying the
environment, the sections and the headings, passed by reference into
`SemanticIndex::search`, which lost its `environment: Option<&str>`
parameter to it. A struct rather than three arguments so that adding an axis
is a change every retriever has to look at; a changed signature rather than a
second optional method, because the bug was precisely a filter that a
retriever could ignore by not implementing anything. `Confinement::is_faceted`
exists for a retriever that cannot honour an axis and must say so rather than
quietly answer a wider question.

**The vector store confines inside arroy.** A sixth LMDB database, `facets`,
holds one roaring bitmap per section and per heading, keyed `s:<section>` and
`h:<heading>` — 25 and 6,693 of them on this host. Separate from the
`candidates` database that environments already use, rather than sharing its
keyspace under a prefix: an environment name is an arbitrary string the user
chooses, so an environment called `2` and the section `2` would collide, and
the collision would present as a query confined to the wrong thing rather
than as an error. The three axes intersect, each `None` when it narrows
nothing, so a query with no filter reaches arroy with no candidate list and
pays nothing.

They are written by `set_facets`, called at the end of a reindex in the same
place and for the same reason as `set_environment`: a retriever that buffers
has assigned its passages nothing to be named by until it flushes. Written
whole and cleared first, because a section that no longer has chunks must
stop confining to the ones it used to have. Unconditional, so a store
written before facets existed gains them on the next reindex — and since
`commit` rebuilds no trees when nothing changed, that reindex re-embeds
nothing. On this host it took 99 seconds and reported `indexed 0 updated 0
removed 0 skipped 16292`.

**A guard behind both.** After fusion resolves its candidate rows, anything
still outside the request's filters is dropped. Confinement is what makes
the answer good; the guard is what makes it correct, for any retriever —
including `NoSemantics`, which cannot confine, and one written later that
forgets to.

The guard reads the *caller's* filter, not the expansion handed to the
retriever, and that distinction is load-bearing. A section group is expanded
against the sections this index actually holds, so `sections: ["9"]` on a
host with no section 9 expands to nothing — and an empty list means "every
section" to a retriever. A guard reading the expansion would have turned a
filter naming an absent section into no filter at all, which is the loudest
possible version of the bug being fixed. `a_section_this_host_lacks_returns_nothing_rather_than_everything`
is that test.

### 13.2 What it moved

The same ten queries as §12, now with `sections: ["2","3"]`:

| query | `ann` before | `ann` after | `final` after | top hit after |
| --- | --- | --- | --- | --- |
| make sure only one process touches a file at a time | 78 | **3** | **1** | `flock(2)` |
| stop two programs from writing to the same file…, one at a time only | 46 | **8** | **2** | `pcre2api(3)` |
| ensure only one process at a time may modify a file… | 64 | **1** | **3** | `getiopolicy_np(3)` |
| prevent simultaneous writes from clobbering each other | 69 | **19** | 18 | `write(2)` |
| claim a file for yourself so no other process can touch it… | – | **29** | – | `fcntl(2)` |

Three of §11.6's caller's own failing queries now answer, `flock(2)` at
ranks 1, 2 and 3. The mechanism is visible in the `ann` column: confinement
does not improve the embedding, it removes the 60-odd section-1 chunks that
were sitting between the query and the answer. The cosines in §12.1 are
unchanged — 0.687 against a 0.751 ceiling — because nothing about the model
changed. What changed is that the ceiling is now the best chunk *in sections
2 and 3*.

The two that still miss are instructive rather than annoying. "claim a file
for yourself" is §12.1's vocabulary gap and is still 477th of 88,661
unconfined; what it returns now is `fcntl(2)`, which is a correct answer to
the question asked. "prevent simultaneous writes" returns `write(2)` and has
`flock(2)` at fused 18. Neither is the old failure, where the top hit was
`zshmisc(1)`.

And the contract holds where it did not: `0 of 6` hits outside the asked-for
sections on every query above, against 6 of 6 before. `headings: ["OPTIONS"]`
on "how do I limit the transfer rate" returns six `OPTIONS` chunks, against
two of six outside before, one of them a `DESCRIPTION`.

### 13.3 What it did not move

Unfiltered search is untouched, by construction — no filter, no candidate
list, the same arroy call as before. Measured rather than assumed: "take an
exclusive lock on a file" still reports `3 3 9 1 1` and "make sure only one
process touches a file at a time" still reports `78 78 – – –`, both
identical to §12's table.

The labelled set is unmoved at 74 cases, 55.4% / 0.426 lexical and 77.0% /
0.588 hybrid — the same figures as §10.5 and §10.6. It has to be: a case is
`intent = page(section) ...` and carries no filter, so not one of the 74
exercises the path that changed. That is worth stating plainly rather than
reporting as a result. The set cannot score this fix at all, and §10.4's
limitation now has a second edge: a labelled set with no filtered queries
cannot see a filter that does nothing.

What tests it instead:

- `a_section_confines_the_search_rather_than_filtering_its_result` is the
  §12.4 argument as an assertion. It does not check that results are in the
  right section — a filter applied after the fact passes that and returns
  nothing useful. It checks that confinement reaches a chunk the unconfined
  window never held, having first asserted that the unconfined window
  indeed does not hold it. The fake 8-dimensional encoder hashes whole
  passages, so similarity there is uncorrelated with what the text says and
  that premise is a coin flip; the query is therefore *chosen* — the first
  of 200 whose unconfined window is all section 1 — rather than hoped for.
- `the_confinement_axes_intersect` pins the one wiring mistake that would
  silently widen a narrow question: axes that union instead of intersecting.
- `a_filter_holds_against_a_retriever_that_ignores_it` reuses the `Hostile`
  retriever from §9.5.2, which now records the confinement it is handed and
  then ignores it. It asserts both halves of the fix at once: that the index
  told the retriever, in the expanded spelling, and that the guard held
  anyway.

## 14. Reading the scores, and why it does not help

§12.3: `search` builds `lexical_scores` and `semantic_scores`, attaches both
with `RankedList::with_scores`, and fusion never reads them —
`confidence()` is consulted only under `TieBreak::Confidence` and the shipped
rule is `TieBreak::Id`. `flock(2)` at cosine 0.687 against a 0.751 ceiling is
a 9% deficit; fusion sees a 78-rank one. The obvious inference is that using
the scores would close the gap.

It would not, and the reason is structural rather than a matter of tuning.

### 14.1 The knob

`Fusion::score_weight`, a convex combination:

```text
contribution = w · [ (1 - c)/(k + r)  +  c · conf/(k + 1) ]
```

At `c = 0` the arithmetic is unchanged — bit for bit, which is asserted
rather than assumed, because every figure recorded above was measured by
this function and a float that drifts in the last bit makes a tie fall the
other way. At `c = 1` rank is gone and a list's own normalized score
decides, scaled so a perfect score is worth what rank 1 was worth. A list
carrying no scores keeps its rank term whole: treating "cannot score itself"
as confidence zero would silently demote such a retriever rather than
measure it.

### 14.2 What the set says

`eval --scores`, 74 cases at 6:

| `score_weight` | found | recall | MRR | tie-break |
| --- | --- | --- | --- | --- |
| 0.00 | 57 | 77.0% | 0.588 | either |
| 0.10 | 57 | 77.0% | 0.595 | either |
| 0.25 | 56 | 75.7% | 0.579 | either |
| 0.50 | 56 | 75.7% | 0.577 | either |
| 0.75 | 55 | 74.3% | 0.559 | either |
| 1.00 | 55 | 74.3% | 0.562 | either |

Monotonically worse past 0.1, and at full weight it loses two cases and
0.026 MRR. The one row that looks like a gain, `c = 0.10` at +0.007 MRR on
identical recall, is a third of the noise floor (§10: one case is 1.4 points
and MRR differences run to hundredths). It is not a result. **`score_weight`
ships at 0.0.**

The knob stays rather than being deleted, for the reason `plain_rrf` stays:
it is the row to beat, and a later reader who has the same idea should find
the measurement rather than repeat it.

### 14.3 `TieBreak::Confidence` is inert, measured

Every row above is identical between `TieBreak::Id` and
`TieBreak::Confidence` — same cases found, same recall, same MRR, to three
decimals, at all six weights. §3.7.4 claimed as much from the other
direction, that the unequal shipped weights leave no cross-list collisions
and 53 of 74 cases came back holding tied hits at equal weights where none
do here. This is that claim measured directly: at the shipped weights the
tie-break has nothing to arbitrate, so the branch is dead and the scores it
reads are gathered for nothing. The `tied` column confirms it from the
inside — zero tied hits at every weight below 1.0, and seven at `c = 1.00`,
where the score term's own quantization makes new collisions.

### 14.4 Why no weighting could have worked

`confidence()` is min-max within a list. Whatever a list's best hit is, its
confidence is 1.0. So:

- the junk lexical rank 1 for "make sure only one process touches a file at
  a time" — `file(1)`, on the word *file* — normalizes to 1.0 by
  construction, and at weight 0.8 contributes 0.8;
- `flock(2)` at semantic rank 76, cosine 0.687 against a 0.751 ceiling and a
  floor near 0.60 across the 640-deep window, normalizes to about 0.58, and
  at weight 1.0 contributes 0.58.

0.58 does not pass 0.8 at any `c`. `the_score_term_cannot_promote_a_deep_hit_past_another_lists_first`
asserts this across five weights on a reconstruction of that list shape, so
the arithmetic is checked and not merely argued.

The fix that suggests itself — divide by the best instead of min-maxing, so
0.687/0.751 = 0.915 beats 0.8 — cannot be applied here, and the reason is
the boundary's own design. §9's contract says a `SemanticHit`'s score is
"higher-is-better on whatever scale the retriever uses — a negated vector
distance is as good as a similarity — because fusion only ever compares it
with the other scores from the *same* retriever on the *same* query, after
rescaling." That is what lets a retriever be swapped without touching
fusion, and it is exactly what makes `score/best` meaningless: the semantic
score as passed is `-(1 - cos)/2`, which lives in `[-1, 0]`, while BM25 is
positive and unbounded. Dividing a negative by a negative inverts the
ordering. **Min-max is the only transform the boundary permits, and min-max
is the one that destroys the information the fix would need.**

So the generalization is not "scores are useless" but something narrower and
more useful: *a rank-fusion rule cannot tell a confident list from a
confidently wrong one, and no within-list rescaling can, because every
list's own best is its own 1.0.* §9.5.2 made the same point about a flag
query handed to the embedder and solved it by not building the list at all.
The same shape of answer worked in §13: not reweighting the lists but
shrinking the candidate pool, so the answer's *rank* improved rather than
its score's influence.

### 14.5 What would be needed

A calibrated score contract, which is a design change and not a knob: both
retrievers reporting on a common, zero-anchored scale, so that "my best hit
is poor" is expressible at all. The semantic half could — a cosine is
already absolute, and `VectorStore` can report `1 + 2·score`. The lexical
half is the hard one: BM25 is unbounded and query-dependent, so it would
need a reference, and the natural candidate is the share of the query's own
IDF mass that a hit actually matched, which is computable and lands in
`[0, 1]`.

That is worth doing only with something to measure it against, and §12 and
§13 have now twice shown the labelled set cannot be that thing: all 74 cases
share vocabulary with their targets, none carries a filter, and none is a
paraphrase of the kind that fails. A paraphrase set is the prerequisite for
the next change here, not an optional extra. **§15 builds it, and re-runs
this sweep against it: one case gained there against one lost here, which is
the noise floor in both.**

One unrelated thing this turned up, recorded because it was measured and
falsified rather than because it worked. The lexical half runs three passes,
each looser than the last, and the level that produced the hits is an
*absolute* quality signal where BM25 scores are not: "I had to drop to a
single word" is comparable across queries in a way a score is not. It is now
reported — `lexical::Found` carries `relaxed`, and `ManIndex::lexical_relaxation`
exposes it — and on the §12 queries it says nothing. All five failing
paraphrases were answered by `Relax::Nothing`, the strict pass. The reason
is `min_terms`: two thirds of a query's words, which for "make sure only one
process touches a file at a time" is five of eight after function words go,
and a long man page chunk carries five common English words without knowing
anything about the question. The strict pass is not strict for a long prose
query. The signal is kept for the diagnostics; it is not a lever.

## 15. The paraphrase set

§10.4 said the labelled set is "one person's judgment" and cannot say the
system is good. It understated the problem. The set was written alongside
this system, so its intents share their targets' vocabulary, and three
changes in a row have now been invisible to it: §12's paraphrase misses,
§13's filter that confined nothing, §14's scores that were never read.

`crates/manpage-index/paraphrases.txt` is the other instrument: 38 intents
phrased the way somebody who does *not* know the answer would phrase them,
in the words of the problem rather than the words of the manual. Same
format, same parser, same scorer, loaded by `eval::paraphrases()` and
selected with `eval --paraphrases`, which applies to the scoring run and to
every sweep.

### 15.1 The property is audited, not asserted

A set claiming its queries avoid their targets' words is worthless until
"share a word" means something checkable. `eval --audit` reports, per case,
how many of the intent's content words appear anywhere in the target page's
text — using `ManIndex::content_words`, which is `split_query` plus the body
field's own analyzer plus the same stopword list `text_query` uses, so a
word means here what it means to the retriever. Overlap is measured against
whichever accepted page shares the *most* words, so the figure is the
highest a retriever could exploit rather than an average that hides it.

The first version of that audit was wrong, and the way it was wrong is the
useful part. Counting shared words equally, it reported 54% mean overlap and
flagged 30 of 38 cases, ranking genuine paraphrases above borrowed ones —
because "file" counted the same as "screenful". So the verdict is now the
**rarest** shared word and the share of the corpus carrying it, and that
exposed a second mistake: at a 2% threshold it still flagged 30 of 38,
because a manual is terse technical prose and *ordinary English is rare in
it*. "thing" is in 0.46% of these pages, "stop" 0.58%, "child" 0.49%.
Corpus rarity cannot by itself tell a page's own term from everyday wording
the page happens to use.

0.2% — about 33 of 16,292 pages — separates them here. Below it the audit
found `screenful` shared with less(1), `occurrence` with sed(1), `incoming`
with netstat(1), `packets` with traceroute(8), `pick` with curl(1): words
somebody writing the question *from the page* would reach for. Five intents
were reworded, two of their replacements were caught in turn (`swap` with
sed(1), `carry` with wget(1)) and reworded again, and the set now has none.

> **§49.9.4 reran this and the set has one.** Not because a case changed:
> the 2026-12-04 addition of `screen(1)` to "keep something running after
> the terminal that started it closes" widened that case's key, the audit
> scores overlap against whichever accepted page shares the most words, and
> `screen(1)` carries "closes" at 0.12%. "The set now has none" has been
> false since that label fix landed. The audit is a report nobody is
> required to run, which is the finding.

The threshold flags cases for a person to reread. It is not a filter the set
is built by, and nothing was reworded to make a retriever look better: a
case BM25 already ranks is marked `LEX` in the audit and **kept**, because
dropping it would tilt the set toward flattering the semantic half.

### 15.2 What the two sets look like side by side

> **None of the four moving columns reproduces; §49.9.4 is the rerun.**
> 53% → 56%, 0 → 1, 3 → 10, 36 → 38. The two top-six columns moved with the
> corpus, which is expected. The zero did not.

| | cases | mean word overlap | sharing a word in <0.2% of pages | in BM25's own top 6 |
| --- | --- | --- | --- | --- |
| `cases.txt` | 74 | 77% | 18 | 36 |
| `paraphrases.txt` | 38 | 53% | **0** | **3** |

That is §10.4's self-criticism as a measurement. Eighteen of the labelled
set's intents share a distinctive word with the page that answers them —
"terminal multiplexer" with tmux(1), "make a disk image mountable" with
hdiutil(1), "get the time with nanosecond resolution" with
clock_gettime(3) — and BM25's own ranking answers 36 of the 74 before
fusion or the prior touch it.

One honest footnote on that last column: 3 of 38 is BM25's raw order, while
scoring the lexical half *as a configuration* answers 6 of 38. The prior
finds the other three. The audit asks about BM25's ranking, which is what a
vocabulary question wants; it is not a claim about what a lexical-only
server would return.

### 15.3 The number

| set | lexical | hybrid |
| --- | --- | --- |
| labelled, 74 cases | 55.4% / 0.426 | 77.0% / 0.588 |
| paraphrase, 38 cases | 15.8% / 0.090 | **26.3% / 0.170** |

Nothing is skipped on this host in either set. So when an agent asks in its
own words rather than the manual's, this system finds an accepted page about
a quarter of the time, against three quarters when the wording is shared.
That is the number §10.4 said the set could not produce, and it is the one
to quote about the system as a caller meets it.

The shape of the hybrid gain is the same in both: +10.5 points and +0.080
MRR here against +21.6 and +0.162 there, with 7 of the 38 found only by
hybrid. The semantic half is doing proportionally *more* of the work on
paraphrase queries — which is what it is for — and the absolute result is
still poor.

### 15.4 Two sweeps re-run against it

**`score_weight` (§14).** On the paraphrase set it gains one case, 10 to 11,
flat across `c` from 0.10 to 0.75, with MRR peaking at 0.182 against 0.170.
On the labelled set the same settings lose one or two. One case is 2.6
points on 38 and 1.4 on 74 — the noise floor in both — so the honest reading
is that it trades a case each way and earns nothing. It stays at 0.0. §14
could only say "no gain on the set that cannot see it"; this says no gain on
the set that can.

**The weight ratio (§3.7.4).** This was the sweep most likely to find
something, because lexical 0.8 against semantic 1.0 was chosen on the set
that over-rewards the lexical half, and §12.3 found the lexical half
contributing nothing but noise on exactly these queries. It does not
deliver. Across the ratio at the plain-RRF base the paraphrase set gives 11,
11, 12, 13, 13, 12, 11, 11 cases from 1.00/1.00 down to 0.50/1.00 — a
plateau at 0.85–0.90 that is two cases above the ends, with the extremes in
both directions worse. Demoting the lexical half *further* than 0.8 does not
help, so §12.3's framing needs a correction: the trouble is less that the
lexical half wins wrongly than that the semantic half's answer is deep, and
reweighting cannot reach a rank of 76. §13 is still the only change that
moved those queries, and it moved them by shrinking the pool.

`TieBreak::Confidence` is bit-identical to `TieBreak::Id` on all twelve rows
of the paraphrase sweep too, which is §14.3 confirmed on a second set.

### 15.5 What this set cannot do either

It is 38 cases, so one case is 2.6 points and nothing smaller than about
three cases is worth discussing.

I wrote 32 of them, knowing the corpus — the audit constrains the wording
but cannot constrain which *questions* I thought to ask, and a question I
would not think to ask is exactly the kind this set should contain. Six are
not mine: three come verbatim from the model that drove the server in §11.6
before reading any of this, and they are the only cases here authored by
somebody who did not know the implementation. Provenance is marked per case
in the file, `[caller]`, `[probe]` or `[new]`, so the weight each deserves
is visible.

No case carries a section or heading filter, because the format has none.
That means this set cannot see §13's fix any more than the labelled one can,
and adding filters to the format is the obvious next extension. §16 does
that, and the gap closes: §13 turns out to be the largest single retrieval
gain this project has measured on paraphrase queries.

And the targets are still my judgment of what answers a question. §12.6's
open question stands and this set does not settle it: `open(2)` on
`O_EXLOCK` outranking `flock(2)`, or `lockf(1)` at semantic rank 18, may
well be better answers than the label allows.

## 16. Filters in cases, and §13 measured

§15 ended by naming its own gap: no case could express a section filter, so
neither labelled set could see §13's confinement, and §13 was argued from
five queries typed at a terminal. That is the exact situation §10's opening
paragraph says a labelled set exists to end — and it had quietly recurred,
because the set could not ask the question the feature answers.

### 16.1 The format, extended by one clause

A case may now carry the filters a caller would send:

```
intent = page(section) page(section) ... | sections 2,3 headings OPTIONS
```

A trailing `|` on the same line, rather than a second line or a nested
table, for the reason §10.2 gives for the format at all: the file exists to
be read and argued with in a diff, and a case plus the filters it asks under
is one thing to argue with. `|` cannot occur in a `name(section)` target or
in an intent anybody would write, and it is looked for only *after* the `=`,
so `send stdout | to another program = pipe(2)` still parses as an intent
that contains a pipe.

Inside the clause a keyword takes everything up to the next keyword, and the
commas within it separate the values. That is more parser than splitting on
whitespace, and it buys one thing: `headings EXIT STATUS,OPTIONS` is two
headings, where whitespace-splitting would have made `EXIT` and `STATUS`
into two wrong ones. A repeated keyword is an error rather than an append,
because `sections 2 sections 3` is somebody reaching for `sections 2,3` and
succeeding either way would hide the slip.

`Case` grew `sections` and `headings`; `Case::request` builds the request a
case asks, `Case::unfiltered` strips the clause, and `eval::score` asks each
case its own question. The filters live on the case rather than on the run
because they are part of the *question*: "which syscall locks a file", asked
by an agent that knows it wants a syscall, is a different query from the
same words asked blind, and a set that could only ask the blind version
cannot measure a feature built for the other one.

### 16.2 What the filters are allowed to be

The paraphrase set now carries a filter on every case; `cases.txt` carries
none, so its numbers stay comparable with every earlier section here.

A case's filter is **the set of section groups its accepted pages occupy**,
and that rule is mechanical on purpose. It stands for the one thing a caller
really knows before searching — whether they want a shell command, a system
call or a library function — and nothing more. It never names a page, and it
is not tuned case by case, so it cannot be quietly adjusted until a
retriever looks good.

Two consequences follow, both deliberate:

- **A filter never excludes an accepted page**, and a test asserts it. The
  filtered and blind runs are therefore scored against exactly the same
  answer key, so any difference between them is the filter's effect on
  *ranking* alone. A filter that narrowed the key would credit itself with
  cases it had removed.
- **Where the answers span several groups the filter is weak.** "ask a
  program to stop politely before forcing it" accepts `kill(1)`, `kill(2)`
  and `signal(3)`, so its filter admits three groups and narrows almost
  nothing. That is reported rather than hidden: it is what a caller who does
  not know the shape of the answer actually gets.

Of the 38 cases, 16 ask a single group, 18 ask two, and 4 ask three — so
the median case is narrowed to two sections of the 25 this host carries,
and the weakest to three.

This measures a filter that is always *right*. A caller who asks for section
1 when the answer is in section 2 is a real case, a different experiment,
and not in this file — see §16.6.

No case carries a heading filter. The heading axis of §13 is real and
tested, but none of these questions is about a heading: nobody asking "why
did my command fail" thinks in terms of `EXIT STATUS` until they have seen a
man page, and inventing heading filters to exercise an axis would be writing
the question from the implementation, which is the one thing §15 exists not
to do. The heading confinement stays covered by the integration tests.

### 16.3 The contract, as a number

`Report` gained `outside`: returned hits that fell outside their case's
filter, summed over the set. It is not a ranking measure and it must be
zero — a non-zero value means the index answered a narrower question with a
wider answer, which is precisely the bug §12.4 found by hand.

`eval --filters` reports it alongside the recall pair. On the shipped
configuration it is 0, over 38 filtered questions in each of the lexical and
hybrid configurations.

### 16.4 §13, measured

`eval --filters --paraphrases` scores the same 38 cases twice, once as
written and once with `eval::unfiltered` stripping the clause. Then, to say
what §13 itself bought rather than what filtering buys, the semantic
confinement was temporarily removed from `ManIndex::search` and the run
repeated — twice, once with §13's downstream guard still in place and once
without it, which is the state §12.4 found.

| configuration | found | recall@6 | MRR@6 | outside |
|---|---|---|---|---|
| hybrid, no filter sent | 10 | 26.3% | 0.170 | — |
| §12.4: semantic unconfined, no guard | 11 | 28.9% | 0.174 | **66** |
| guard only: filter honoured after the fact | 15 | 39.5% | 0.246 | 0 |
| §13: confinement reaches both halves | **18** | **47.4%** | **0.298** | 0 |

Read the second row first, because it is §12.4 restated as a measurement
instead of an anecdote. Sending a filter bought **one case out of 38** and
four thousandths of MRR, and 66 returned hits, of the 228 that 38 questions
at six hits can hold, were outside the filter the caller sent. §12.4 observed this as "six for six in
section 1" on one query; over 38 cases it is the same fault at the same
scale. Narrowing a prose query did essentially nothing except return the
wrong thing confidently.

The third row is the fix that was *not* taken: honour the filter by
discarding hits after fusion. It restores the contract, and it is worth four
cases. The fourth row is §13 as shipped, and it is worth three more on top,
with the same contract. So confinement is not a tidier spelling of
filtering — it finds answers that filtering cannot reach, which is the
argument the `SemanticIndex::search` doc comment makes from arithmetic
(`flock(2)` at semantic rank 76 is not in any window a caller is served) now
carried by a number.

+8 cases against a blind run, on a set where one case is 2.6 points, with
nothing lost: no case that was found blind was lost by sending the filter.
That makes §13 the largest single retrieval gain measured in this project —
larger than the whole semantic half's +4 on this set, and larger than any
fusion change in §9 or §14.

The lexical half gains +3 from the same filters (15.8% → 23.7%), which it
always could: it was never the half that went unconfined.

### 16.5 The default moved, and the sweeps with it

A set is asked as written, so `eval --paraphrases` now reports 47.4%/0.298
where §15 reported 26.3%/0.170. Both numbers are right and they are
different questions. Three things keep that from becoming a silent
rewriting of the record:

- every table this program prints names its question set in the header —
  `38 paraphrase, 38 filtered cases` against `38 paraphrase, blind cases`;
- `--blind` strips the filters, and reproduces §15's figures exactly;
- the weight sweep was re-run on the filtered set rather than left to be
  compared across question sets.

That sweep is worth recording, because it revises §15.4. Blind, the shipped
`lexical_weight` of 0.80 sat one case below a plateau at 0.85–0.90. Filtered,
0.80 is the top row (19 of 38) with 0.85 and 0.90 one below it. Both gaps are
one case and this set's floor is 2.6 points, so the claim is not that 0.80
is now proven optimal; it is that confinement removes the (already weak)
pressure to reweight, which is what §12.3 and §15.4 were both circling. The
sweep's absolute counts sit one to two cases above the scoring run's, as
they did in §15.4 — the two are internally comparable and not comparable
with each other.

### 16.6 What this still cannot see

The filters here are always correct, because they are derived from the answer
key. The interesting failure is the other one: a caller who confines to
section 1 when the answer is a syscall now gets a *confined* wrong answer,
and confinement makes that failure worse than filtering did — the semantic
half's whole window is spent inside the wrong section. §13 bought +8 on
right filters; nothing here says what it costs on wrong ones, and a set of
deliberately mistaken filters is the measurement that would.

Related, and not addressed: nothing warns a caller that their filter is
probably wrong, though the index is in a position to notice — the same query
run unconfined would put its best answers in a section the caller excluded.
§17 measures both, and the warning turns out to be the harder half.

## 17. What a wrong filter costs

§16.6 named the gap: §16's filters all come from the answer key, so they are
always right, and nothing said what confinement does to a caller who
misjudges the shape of the answer. There are two ways to get a section
filter wrong and they are not the same mistake, so `eval --misdirect`
derives both from the cases rather than asking me to write 76 wrong filters
by hand — which would have meant choosing which wrong answers to measure.

- **narrow**: the caller names a real part of the answer and excludes the
  rest. `eval::narrowed` keeps the lowest group a case's answers occupy, so
  "ask a program to stop politely" — `kill(1)`, `kill(2)`, `signal(3)` —
  becomes `sections 1`, answerable by `kill(1)` alone. Recall is not settled
  by construction here, which is what makes it worth scoring. 22 of 38 cases
  can be narrowed; the other 16 already name one group.
- **misdirected**: the caller has the *kind* of answer wrong, so no accepted
  page is inside the window. `eval::misdirected` makes the command/API
  confusion, because it is the one a caller actually makes: answers all in
  section 1 are asked in section 2, and answers with nothing in section 1
  are asked in section 1. A case straddling section 1 and something else has
  no coherent single mistake of this kind, so the variant declines rather
  than inventing one, and the harness reports how much of the set it speaks
  for: 24 of 38.

Each comparison is drawn over the cases it applies to. Putting a question
asked three ways in one row with a question asked two would make the
denominators lie.

### 17.1 Narrowing is close to free

Over the 22 narrowable cases:

| filter sent | found | recall@6 | MRR@6 | outside |
|---|---|---|---|---|
| none | 3 | 13.6% | 0.057 | 0 |
| right (§16) | 9 | 40.9% | 0.220 | 0 |
| narrow: one real group | 8 | 36.4% | 0.223 | 0 |

One case of 22, and MRR does not move at all — 0.220 against 0.223, which is
a tenth of this set's floor. Case by case it is not a wash but a trade: four
answers moved *up*, two of them to rank 1; one was found that the correct
filter missed; two moved down and two were lost outright.

The two losses are worth decomposing, because they are not the same loss and
the second one is a property of confinement that is easy to get wrong:

- "make a big empty file without writing all the bytes" was answered by
  `mkfile(8)` at rank 3. `sections 1` excludes it, and the section-1 answer
  that survives, `truncate(1)`, was never in reach at all — semantic rank
  292 of 88,661. The narrowing removed the only answer the index could find.
- "get a scratch filename nothing else will pick at the same moment" was
  answered by `mkstemp(3)` at rank 2, which `sections 1` also excludes. But
  `mktemp(1)` survives the narrowing, and it was at rank 6 under the correct
  filter — inside the window. Narrowing pushed it *out*, to fused rank 8.

That second one says something the first does not. Confinement is not
deletion: it does not remove candidates from a fixed window, it hands the
retriever a smaller corpus and gets a full window back. So tightening a
filter refills the window with pages that were previously too deep to
appear, and a surviving answer can be outranked by them. The repayment a
tighter window offers is real in aggregate — four answers moved up here —
but it is not owed to any particular case.

So a caller who over-narrows pays for the answers they excluded and is
repaid, on average, by a tighter window over the ones they kept. On this set
the two effects very nearly cancel. The practical reading is that
confinement is forgiving of a filter that is merely too tight, which is the
common mistake, and that such a caller is still far better off than asking
blind — 36.4% against 13.6%.

### 17.2 Misdirection is total

Over the 24 misdirectable cases:

| filter sent | found | recall@6 | MRR@6 | outside |
|---|---|---|---|---|
| none | 8 | 33.3% | 0.227 | 0 |
| right (§16) | 16 | 66.7% | 0.438 | 0 |
| wrong: no real group | **0** | **0.0%** | 0.000 | 0 |

Zero found and zero outside: the wrong filter is honoured exactly. The
caller got precisely what they asked for, which was nothing.

Recall here is a contract check and not a quality measure — no accepted page
is inside the window, so anything above zero would mean the confinement
leaks. What the table does say is the size of the mistake: eight of these
questions are answered when no filter is sent at all, and all eight are lost
by sending the wrong one.

And the index does not fail quietly. Every misdirected query returned a full
window of six confident-looking hits: "stop two programs from writing to the
same file at the same time" confined to section 1 answers with `file(1)`;
"collapse repeated lines down to one each" confined to section 2 answers
with `shutdown(2)`. There is no emptiness for a caller to notice.

### 17.3 The ledger, with §12.4 priced on the same cases

§16.4 measured the pre-§13 state under correct filters. Running the same
temporarily-unconfined build against these 24 gives the other column, and
the two together are the whole trade:

| | right filter | wrong filter |
|---|---|---|
| blind, no filter sent | 8 of 24 | 8 of 24 |
| §12.4: unconfined, no guard | 9 of 24, 55 outside | 8 of 24, **77 outside** |
| §13: confinement in both halves | **16 of 24**, 0 outside | **0 of 24**, 0 outside |

Read the §12.4 row across. A wrong filter cost that build *nothing* — same
eight answers as blind — for the simple reason that it was immune to the
filter altogether, right or wrong. That immunity is what §16.4 priced at +1
case when the filter was right. It is the same bug seen from the other side,
and it bought safety only by not working.

It was not even free as safety. Under a wrong filter the leaky build found
the same eight answers but ranked them worse than asking blind did: MRR
0.137 against 0.227. The confined lexical half still filled the top of the
list with pages from the wrong section, so the answers the unconfined
semantic half rescued arrived buried underneath them.

So §13 turns +1/−0 into +8/−8, and the −8 is bounded: it is exactly the
answers a blind query would have found, never more, because a filter can
only remove candidates. The upper bound on what the old leak could have
rescued is 5 of those 24 — that is how many of these questions the
unconfined semantic half reaches in its own top 6, and it is an upper bound
rather than the figure because fusion then had to rank them into a top 6
shared with a confined lexical list, which §12.4's own MRR shows it often
did not.

Re-breaking confinement to soften a wrong filter would therefore trade eight
sure cases for at most five, and give up the contract to do it. That is not
the fix.

### 17.4 The index could notice, but not well enough to say so

The fix that would be worth having is a warning, and §16.6 said where the
evidence is: the index knows where its own best *unconfined* answers are, so
a filter excluding all of them is suspect. That is cheap to measure, so it
was measured rather than proposed — on both filter kinds, because a signal
that fires as often on a right filter as a wrong one is not a signal.

| the unconfined window, judged by | mean share outside the filter | all of it outside |
|---|---|---|
| right (§16) | 53.5% | 5 of 24 |
| wrong: no real group | 70.1% | 12 of 24 |

It separates, and not nearly enough. The sharp form — every hit in the
unconfined window outside the caller's filter — catches half the wrong
filters and fires on a fifth of the correct ones. A warning with those
numbers would cry wolf on one correct query in five while missing half the
mistakes, which is worse than silence: a caller who learns to dismiss it
loses the half it gets right.

The reason it cannot do better is §14.5's open question, arriving again from
a new direction. What would actually distinguish these two cases is not
*where* the unconfined answers are but *how good* the confined ones are —
"the best match inside section 1 is poor" is the true statement about a
misdirected query, and the index cannot make it. `confidence()` is min-max
within a list, so the top hit of every list normalizes to 1.0 and absolute
match quality is not representable anywhere in the system. The retriever
scores an answer against its own list and never against a standard.

So: a wrong filter costs a caller everything that a blind query would have
found, the mitigation that looks obvious does not work, and the mitigation
that would work is blocked on the same missing calibration that §14 ran into
from the fusion side. That is the strongest argument yet for taking §14.5
on, and it is recorded here rather than acted on.

### 17.5 What this still cannot see

The misdirected variant speaks for 24 of 38 cases, and the 14 it declines
are exactly the ones whose answers straddle the command/API line — which is
to say the questions where a caller is *most* likely to be unsure of the
kind of answer, and so most likely to filter wrongly. The measurement
covers the clean mistake and skips the ambiguous one.

Nor does any of this touch heading filters, for the reason §16.2 gives: none
of these questions is about a heading. A heading filter is plausibly more
dangerous than a section one — `headings OPTIONS` on a question answered in
`DESCRIPTION` excludes the answer while looking entirely reasonable — and
nothing here measures it.

## 18. A caller's report, decomposed

A second session drove the installed server as an ordinary MCP caller, with no
sight of this document, and sent back a frozen set of 14 paraphrase queries
with recorded ranks and scores. It is the first evidence here that did not
come from an instrument written by the same person who wrote the retriever,
and it is worth the section because two of its three headline conclusions do
not survive decomposition — while the observation underneath them is sound
and points somewhere this document had not looked.

Its claims, in its own order: that prose search misses a commonplace target
systematically; that retrieval "behaves as essentially lexical", succeeding
only where the caller's everyday words already appear in the page and so
usually in EXAMPLES; and that fused scores invert, two total misses
outscoring both correct hits, so no absolute confidence gate is available.

All 15 queries (14 plus a control) were re-run through the same installed
binary over stdio, against the same index, and then decomposed against the
raw retrievers with `why`.

### 18.1 Two cases were scored wrong, and the reason generalizes

`flock(2)/DESCRIPTION` comes back at **rank 3** on the one filtered query in
the set, recorded there as absent. That was the only query exercising §13,
which makes it the one row whose error mattered most.

The second is not an error but a difference in criterion, and it is the
source of an apparent disagreement that cost both sessions a round. Case 3,
"claim a file for yourself so no other process can touch it until you release
it", returns `fcntl(2)/DESCRIPTION` at rank 4. `fcntl` with `F_SETLK` answers
that question; §15's case for the identical query accepts `flock(2)`,
`fcntl(2)` and `lockf(3)`, any of which counts. The caller scored one target
per case and recorded a miss.

Both criteria are defensible and they are not comparable. Single-target
scoring is what a caller with one page in mind actually experiences, and it
reads systematically lower than §10's any-accepted-page rule on every case
with co-answers — which, among locking, signalling and linking questions, is
most of them. Neither number is wrong; quoting one against the other is.

### 18.2 "Essentially lexical" is the opposite of what is happening

`exact` is the target's true rank over all 88,661 vectors; `lex` is its rank
in BM25's own list, before fusion or the prior:

| target | semantic rank | lexical | final |
|---|---|---|---|
| grep(1) | 2 | — | 1 |
| sleep(1) | 12 | — | 6 |
| du(1) | 13 | — | — (fused 11) |
| chmod(1) | 45 | **1** | 1 |
| diff(1) | 100 | — | — |
| kill(1) | 112 | — | — |
| ps(1) | 195 | — | — |
| stat(1) | 207 | — | — |
| ln(1) | 2854 | — | — |
| tee(1) | 3825 | — | — |
| nohup(1) | 10642 | — | — |

The lexical half finds **one of eleven** targets. Every other correct answer
that reached the caller came from the embedding with no lexical contribution
at all: grep(1) from semantic rank 2, sleep(1) from 12.

So the inference "if the embedding were contributing at ranking time, kill(1)
could not lose to a music-typesetting tool's version flag" is exactly
inverted. The embedding is the only retriever reaching these pages. It loses
because it ranks kill(1) 112th, and §3.7.4's weights put a lexical rank-1 hit
at 0.8/61 — between semantic ranks 16 and 17 — so anything the embedding
ranks deeper than about 16 loses to *any* lexical rank-1 hit, boilerplate
included. That is §12.3's arithmetic arriving from the caller's side, and the
caller's three artifacts — "quit" inside `--version ... and quit`, `-p Pause`,
the perlNNNdelta pages — are all the lexical half supplying confident noise
rather than the lexical half doing the reachable work.

The EXAMPLES correlation splits in two under the same decomposition: chmod's
rank 1 is lexical, on near-verbatim overlap, and grep's is semantic. Two
cases, two mechanisms, no pattern. But a real version of the observation
survives: for grep, du and stat the query's nearest chunk *inside the target
page* was EXAMPLES. EXAMPLES is the plain-language surface of a man page. It
is simply not what decides whether the page is found.

### 18.3 The score contains no signal, by construction

The shipped fusion is `k: 60`, `lexical_weight: 0.8`, `semantic_weight: 1.0`,
`best_bonus: 0.8`, **`score_weight: 0.0`**. That last value means no
similarity is ever read into a fused score: it is a sum of `weight/(60+rank)`
terms, plus a best-rank bonus, times the page prior. Rank-derived throughout.

So the caller's inversion is not an overlap of two noisy distributions. The
number provably carries no information about match quality, and comparing it
between two different queries is meaningless. A caller looking for a
confidence gate in it is reading a quantity that was never a confidence.

§14 is the record of trying to fix exactly this and failing: with
`score_weight > 0` the labelled set got monotonically worse, because
`confidence()` is min-max within a list, so every list's top hit normalizes to
1.0 and a confidently wrong list cannot be discounted. §17.4 hit the same wall
from the filter side — the best available wrong-filter warning caught 12 of 24
mistakes while firing on 5 of 24 correct filters. This is the third
independent arrival at the same missing primitive, and the first from outside.
§14.5 stops being a nice-to-have at this point: a calibrated absolute score is
the blocker for a no-match signal, a rerank, and a wrong-filter warning
alike.

### 18.4 The headroom, which decides which fix is worth building

Cosine of the best-matching chunk inside the target page against the
best-matching chunk anywhere, same query:

| target | semantic rank | target | best | gap |
|---|---|---|---|---|
| grep(1) | 2 | 0.695 | 0.710 | 0.015 |
| du(1) | 13 | 0.631 | 0.646 | 0.015 |
| diff(1) | 100 | 0.699 | 0.750 | 0.051 |
| kill(1) | 112 | 0.644 | 0.701 | 0.057 |
| stat(1) | 207 | 0.665 | 0.736 | 0.071 |
| ps(1) | 195 | 0.606 | 0.685 | 0.079 |
| ln(1) | 2854 | 0.615 | 0.723 | 0.108 |
| tee(1) | 3825 | 0.598 | 0.734 | 0.136 |
| nohup(1) | 10642 | 0.534 | 0.715 | 0.181 |

About 0.0008 of cosine per rank, which is §12.2's figure unchanged on a
different set of queries. Two consequences, and they bound two different
fixes:

- **A rerank of the fetched window** — `over_fetch: 32`, so roughly 192 deep
  — can reach kill(1) at 112, diff(1) at 100 and ps(1) at 195 on the edge. It
  cannot touch ln(1), tee(1) or nohup(1). Ceiling about 3 of 9. It would need
  a cross-encoder, which also produces the absolute score §18.3 says is
  missing, so the two open items are one piece of work.
- **Only changing what is indexed** can move nohup(1) from 10,642. No
  reranking, reweighting or filtering reaches it.

The caller proposed a per-chunk plain-language gloss and reasoned that the
lexical index already does the reachable work, so a gloss would give BM25
plain words to match. The table above says the reasoning should be flipped
while the proposal is kept: the lexical half is not finding these pages under
any phrasing a caller used, so a gloss would earn its cost by giving the
**embedding** a plain-language passage to sit near. Same change, different
mechanism, and the difference decides how to build and measure it.

### 18.5 Two incidental findings, one real

The caller reported resource reads as completely unbounded. They are not:
`RESOURCE_CHARS` is 20,000 with truncation appended. The substance of the
complaint survives the correction, though — 20,000 is 2.5× the tool's own
default, the resource path accepts no caller-settable budget, truncation
arrives as a prose note rather than a field a caller can branch on, and
`INSTRUCTIONS` calls that path "the cheapest way to follow up a hit" while it
carries the loosest bound in the server. The wording oversells it.

The roff and rst debris is real and now counted: 1,737 chunks carry `NNNu
NNNu` indent units, 1,489 of them exactly `204u 120u`, and 1,900 carry a
`• 2` bullet marker. 1.5% of 114,814 chunks, concentrated on rst-generated
pages.

### 18.6 What the exercise says about the instruments

Every number in §18.1 to §18.4 came from `why` and from the installed binary,
not from anything new. The caller could see that prose search failed and could
not see why; this side could decompose a failure and had not thought to ask
whether the response was usable. Neither view was sufficient and neither was
wrong about what it could see.

The one methodological lesson is cheaper than the rest and applies to both
sets: a query's scoring criterion has to be stated with the query. Two
sessions measured the same index on overlapping questions and reached numbers
that looked like a disagreement about retrieval, when the difference was
single-target against any-accepted-page in one case and page vocabulary in the
other. §15's audit exists for the second of those. Nothing yet catches the
first.

## 19. The filter that was never sent

The caller-side session followed §18 with a sharper claim: that `sections`
and `headings` are silently ignored on the MCP tool-call path, so §13's
confinement is "correct in the library and simply unreachable from a tool
call", and the §17.4 warning work was guarding a parameter callers cannot
use. It recommended fixing the marshalling before spending anything more on
the warning.

That would have been the right priority if it were true. It is not, and the
matrix that settles it also found a real defect of a different shape.

### 19.1 The tool path honours filters

Every row below is one `tools/call` to the installed binary, with the
section of each returned hit printed rather than inferred:

| arguments | result |
|---|---|
| `sections: ["2","3"]` | sections `3,2,2,3,2,2` — honoured |
| `headings: ["EXAMPLES"]` | all six hits `EXAMPLES` — honoured |
| `sections: [2,3]` | refused: `invalid type: integer 2` |
| `sections: "2,3"` | refused: `invalid type: string "2,3"` |
| `section: ["2","3"]` | **accepted, byte-identical to no filter** |
| `Sections: ["2","3"]` | **accepted, byte-identical to no filter** |
| no filter | `zshexpn(1)/PROCESS SUBSTITUTION`, 0.03664 |

So the claim is wrong about the parameter and wrong about the type, and
right about one thing nobody had stated: a *misspelled parameter name* was
accepted and discarded.

### 19.2 Why a name was silently dropped, and the fix

`SearchParams::sections` and `::headings` carry `#[serde(default)]`, because
a caller that sends no filter must get an unconfined search rather than an
error. Without `deny_unknown_fields`, serde then treats `section: ["2"]` as
two separate facts — an unknown field, ignored, and a missing `sections`,
defaulted to empty — and the request becomes a corpus-wide search that
succeeds.

That is §12.4's failure arriving through the front door. §12.4 was a filter
that confined one retriever of two; this is a filter that confined neither,
and in both cases the answer silently widens past what the caller asked for
and nothing in the response says so. The whole argument of §13 is that a
filter which cannot be trusted is worse than no filter, because a caller
builds on it.

Every tool parameter struct now carries `#[serde(deny_unknown_fields)]`.
The cost is that a call carrying a field this server does not know is
refused rather than partly honoured, which is the right trade for
parameters that confine a search: a refusal is a bug report the caller can
act on in one round trip — serde names the field and lists the spellings it
accepts — and an acceptance is a wrong answer it cannot detect.

A wrong *type* was always refused, so the two failure modes are now
distinguishable and a test asserts both.

### 19.3 What the caller actually observed

Their reported output matches neither the filtered nor the unfiltered result
from here: they report `getiopolicy_np(3)/NOTES` at rank 1 with 0.03477,
where filtering gives it rank 1 at 0.04322 and not filtering gives
`zshexpn(1)` at 0.03664 with `getiopolicy_np` at rank 4 on 0.03477 — their
exact score, at the wrong rank. So their request was neither, and what
differs is on the far side of a boundary this session cannot see. The
misspelling fixed in §19.2 is a plausible cause and is not established as
*the* cause.

Recording that distinction matters more than resolving it. §18.1 cost both
sessions a round because two measurements were compared without their
criteria; this is the same error in a new place — comparing two outputs
without establishing that the same request produced them. The fix is to
quote the literal arguments, not the tool name.

### 19.4 The audit of an outside set

`eval --audit --cases PATH` now runs §15's vocabulary audit over any case
file, which is what a set written elsewhere needs: the point of §18 is that
such a set is the only evidence here not produced by an instrument written
by the retriever's author, and judging it must not require a code change.

Run over the caller's 15 queries, mean word overlap is **47%** — cleaner
than this project's own paraphrase set at 53%, and far cleaner than
`cases.txt` at 77%. Their wording discipline held better than mine. Three
cases are flagged for sharing a word in under 0.2% of pages:

| case | rarest shared word | share | in BM25's top 6 | found |
|---|---|---|---|---|
| control, `flock(2)` | `advisory` | 0.03% | yes | yes |
| `chmod(1)` | `everyone` | 0.04% | yes | yes |
| `kill(1)` | `quit` | 0.20% | no | no |

And the two cases that succeeded without being flagged:

| case | rarest shared word | share | found by |
|---|---|---|---|
| `grep(1)` | `word` | 0.83% | the embedding, semantic rank 2 |
| `sleep(1)` | `seconds` | 0.82% | the embedding, semantic rank 12 |

This is the cleanest statement of the system's behaviour that either session
has produced, and it comes from their set rather than mine: **the two
lexical successes are exactly the two vocabulary-borrowers, and the two
semantic successes borrow nothing.** Their hypothesis in §18.2 — that
retrieval succeeds where the caller's everyday words already appear in the
page — is true of the lexical half and false of the system, and the audit
separates the two cases without needing the decomposition.

Two consequences for their baseline, which is theirs to edit:

- The **control is a lexical test**, not a regression guard on retrieval.
  It shares all seven content words with `flock(2)` — `advisory` alone is in
  0.03% of pages — and BM25's own top six already holds the answer. It will
  keep passing through any change to the semantic half, including a change
  that breaks it.
- The `kill(1)` query is flagged for the opposite reason to the others, and
  it explains the musixtex result mechanically. `quit` is in 0.20% of pages
  — about 33 of 16,292 — so BM25 weights it heavily, and the handful of
  pages carrying it are `--version ... and quit` boilerplate on music
  typesetting tools. Corpus rarity made an ordinary English word look
  distinctive, which is §15's own recorded mistake arriving on somebody
  else's set. `kill(1)` contains `quit` too and BM25 still ranked it
  nowhere, which is an unexplained residue and the one place the caller's
  length-normalization lead may yet be right.

## 20. The build a caller is holding

§19 closed with an open question: the caller's output matched neither the
filtered nor the unfiltered result from here, and the cause was past a
boundary this session could not see. They found it, and it is not something
either of us had considered.

Their server process started at 11:11:45. The binary on disk was replaced at
15:21:36. **A stdio MCP server is spawned once and keeps the build it was
spawned with for the client's whole session.** The two sessions had never
been running the same code. Tests here spawn a fresh process per run and so
always hit current HEAD; a client holds one process for hours.

Their 11:11 build sits after `c3d2cfd`, which made the lexical half confine
itself, and before `e074e88`, which is §13. So it was running §12.4's exact
defect: one retriever confined, the other not. `sections: ["2","3"]` gave
them a section-3 hit at rank 1 with five section-1 pages beneath it, which
is the signature §12.4 is named for, and their score at my rank — 0.03477 at
rank 1 where unconfined gives the same chunk 0.03477 at rank 4 — was the
half-confinement, not a coincidence and not the misspelling.

One correction to their reading, because it inverts the fix: the half that
leaked was the **semantic** one. `c3d2cfd` had already given the lexical
retriever its filter, so BM25 could not have returned those section-1 pages;
they are semantic hits, asked for a global best and fused in whole. §12.4's
sentence is "the filter shrank the only list it reached while the list that
decided the answer went unconfined", and the list it reached was the lexical
one.

### 20.1 The cost, which is the whole baseline

Every number in their rev 1 and rev 2 — all 14 cases, every score, and the
three-round argument they fed — came from that process. It is attributable
to no commit. It cannot be diffed against anything built here.

And they could not have caught it, because **no response from this server
carried any identifier of the code that produced it.** A caller could not
name the build it was holding, which means a caller's measurements could not
be contradicted by a build id and could not be confirmed by one either.
Caller-side measurement was unfalsifiable, and in this exchange it was
wrong twice in a row without either side being able to tell.

They rated fixing that above the gloss and the rerank. That is right, and it
is right for a reason worth stating plainly: the gloss and the rerank are
improvements to retrieval, and this is a precondition for knowing whether
any improvement happened.

### 20.2 What the build id is, and where it is

`build.rs` stamps `MANPAGE_RAG_BUILD` with the commit — `git rev-parse
--short=12 HEAD`, plus `-dirty` when the tree carried uncommitted changes,
and `unknown` where there was no git to ask. The commit leads because the
commit is what a number has to be diffed against. Cargo decides when to
re-run a build script, so the `-dirty` marker can go stale where `HEAD` has
not moved; the commit is pinned by the `rerun-if-changed` paths the script
declares, which is why the id is built around it.

Those paths were spelled `../../.git/HEAD` and `../../.git/index` until a
worktree falsified the sentence above. In a linked worktree `.git` is a
*file* naming the real git directory elsewhere, so both literal paths were
missing, the script's own `exists()` guard skipped them, and it declared no
dependency at all — cargo had no reason to re-run it, and the commit could
go stale exactly as the `-dirty` marker can. The claim was never wrong in a
primary checkout and never right outside one, which is the shape §20.3 is
about: a property asserted from the only arrangement it was ever tried in.
They now come from `git rev-parse --git-path`, which resolves a worktree, a
submodule and `GIT_DIR` alike, plus the ref `HEAD` names, since a commit on
a branch moves that file and leaves `HEAD` alone.

The index is watched too, and that one is a trade rather than a fix. `git
status` and `git diff` rewrite the index whenever they refresh its stat
cache, and the build script's own `git status --porcelain` is one of them,
so the first build after any edit re-runs the script and relinks the crate
once. Measured, not assumed: three consecutive builds after that settle at
0.46s with no re-run. What the line buys is freshness for `-dirty` only —
`HEAD` and the ref carry the commit — so it spends that one relink on the
half of the id this section already calls unreliable.

It surfaces in three places, and the choice of three is the substance:

- **`serverInfo.version`**, as semver build metadata — `0.1.0+f8f5d50…`.
  Protocol-correct, and the least useful of the three: `initialize` is
  answered to the *client*, and a model driving that client never sees it.
  That is exactly why the caller's complaint was right even though MCP
  already has a version field.
- **`man://index/stats`**, as `server_build`. This is where a caller
  freezing a baseline already looks, because it is where the corpus counts
  are — their rev 1 quotes "16,292 pages / 114,814 chunks" from it. Had the
  build been there, this would have been caught at rev 1 instead of rev 3.
- **Every `search_man` response**, as `build`. About a dozen characters per
  response, and it is the same trade `semantic` already makes in that
  struct: a fact about *which server answered* belongs with the answer,
  because a response that has been written into somebody's notes cannot be
  asked a follow-up question. The two preceding bullets both require the
  caller to have known in advance that provenance would matter. This one
  does not, and the whole failure was not knowing in advance.

`INSTRUCTIONS` now tells a caller recording results to record `build` with
them.

### 20.3 The same lesson for the third time

§18.1 was two scoring criteria compared as if they were one. §19.3 was two
outputs compared without establishing that the same request produced them.
This is two builds compared as if they were one commit. Each cost a round,
and each is the same check: establish provenance before comparing numbers.

What makes this one different is that the check was *impossible* from the
caller's side rather than merely skipped, and both sessions had been
reasoning about retrieval for three rounds on numbers that no version of the
code would reproduce. The lesson is not that the caller should have been
more careful. It is that a server which cannot tell a caller what it is
makes careful measurement unavailable, and a measurement nobody can falsify
is not evidence.

### 20.4 Also corrected here

`INSTRUCTIONS` claimed a resource read "costs no tool call, so it is the
cheapest way to follow up a hit", which §18.5 found oversold and this
corrects: a resource read is bounded at 20,000 characters against
`get_man_section`'s default 8,000 and takes no budget argument, so on a long
`OPTIONS` section it returns more than a caller usually wants. The
recommendation now distinguishes the two — `get_man_section` with
`max_chars` when the budget matters, the URI when the exact section does.

That claim was written from the server's side of the boundary, where "no
extra tool call" is the only cost visible. The caller's context window is
where the other cost lands, and it took a caller to see it.

The corrected wording is itself superseded by §24: the read path now takes
`?max_chars=` and defaults to the tool's 8,000, so the distinction this
paragraph drew — the tool when the budget matters, the URI when the section
does — no longer has a budget to hang on.

## 21. Verified from the other side

The caller cycled its server process and re-measured all 15 against
`f8f5d50`. This is the first measurement either session has that is
attributable to a commit, and it is the first independent confirmation that
§13, §19 and §20's fixes do what this document claims.

| check | before | after |
|---|---|---|
| case 2, `sections: ["2","3"]` | target absent, 5 section-1 leaks | rank 3, hits `3,2,2,3,2,2` |
| control, `sections: ["2"]` | `cat(1)` leak at rank 6 | all six in section 2 |
| `sections: ["2"]` guard | 4 of 6 outside | 0 of 6 |
| `headings: ["EXAMPLES"]` guard | 4 of 6 outside | 0 of 6 |
| misspelled `section:` | silently accepted | refused, names the field |

Their scores now agree with this side to the last digit — 0.0432225801050663
against 0.04322, 0.03298701345920653 against 0.03299 — which is the thing
that was never true in rounds one to three.

The result worth more than the fixes: **all twelve unfiltered cases are
byte-identical across the two builds.** That bounds the blast radius exactly
where the commits said it should be. Revisions 1 to 3 were wrong about the
two filtered rows and right about everything else, so the paraphrase
result — eight misses over six distinct targets, and §18.2's decomposition
of them — survives the stale-build error intact. The one retrieval gain
between the builds is case 2, and confinement won it rather than ranking.

### 21.1 The incommensurability is two-layered

The caller took §18.3 further than this document had, and the extension is
theirs:

> it's a filtered query over a smaller pool, so its rank-derived score isn't
> even commensurable with the unfiltered rows. Comparing them is doubly
> meaningless.

§18.3 established that a fused score carries no similarity term, so
comparing it across queries says nothing about match quality. This adds that
a *filtered* query's ranks are computed over a different candidate pool
again, so even the rank arithmetic is not the same arithmetic. Case 2 is the
demonstration: a correct answer at rank 3 scoring 0.03299, below every miss
in the set, including two that top out at 0.05205 and 0.05069.

That is a better illustration of §14.5's absence than anything measured from
this side, and it came from a query this document had recorded as a success.

### 21.2 Their guards, and why the old one was retired

The control query is retired on the reasoning in §19.4: seven shared content
words with `flock(2)`, `advisory` in 0.03% of pages, and BM25's own top six
already holding the answer, so it would survive any break in the semantic
half. Cases 10 and 11 — `grep(1)` and `sleep(1)` — are the guards now. Both
have `lex` empty and are found by the embedding alone, at semantic ranks 2
and 12, so either one regresses the moment the semantic side does.

This is the first regression guard in the project that was chosen by
measuring what it is sensitive to rather than by picking a query that works.

### 21.3 Errors, both sides, four rounds

Their revision keeps a list of its own four: "essentially lexical",
"resource reads unbounded", "filters silently ignored", and the assumption
that their numbers were attributable to a commit at all.

Two of those four are this side's. The server carried no provenance, which
made the fourth unavoidable rather than careless — any caller would have
kept making it. And the resource-read overclaim was in `INSTRUCTIONS`,
written from the side of the boundary where "no extra tool call" is the only
cost that is visible.

The matching list from here: §19 read their case 2 as a scoring
disagreement and said so confidently when it was a stale build; §20 had to
correct `INSTRUCTIONS` on a claim written long before either session; and
the first reply to their rev-3 output inverted which half was leaking, which
they then adopted before it was caught.

Three errors on one side, four on the other, across four rounds — and every
single one was found by the other session rather than by the one that made
it. Neither session was careless and neither could see its own blind spot.
That is the argument for the arrangement, and it belongs in the record
rather than being left implicit in numbers that now agree.

## 22. The cheap calibration does not work

Four findings now ask for the same missing thing: §14.5's calibrated score,
§17.4's wrong-filter warning, §18.3's fused score that carries no
match-quality information, §21.1's doubly-incommensurable ranks. Before
reaching for a cross-encoder, the cheap answer deserved a measurement,
because it looked almost free.

The argument for it: the semantic half already computes an absolute
quantity and throws it away. arroy reports `-(1 - cos)/2`, so the cosine is
recoverable exactly; `confidence()` min-maxes it within a list, which is
what destroys the scale; and `SemanticIndex::search`'s contract says
"whatever scale the retriever uses", which is what forces the min-max. Fix
the contract, carry the cosine through, and a no-match gate falls out —
"the best thing in the corpus is 0.59 away from your question, so there is
no answer here."

`eval --calibrate` tests that, by printing the top cosine of the semantic
list beside whether the whole system answered the case.

| set | group | n | top cosine | mean | rank-1-to-n margin | mean |
|---|---|---|---|---|---|---|
| paraphrase | answered | 10 | 0.666–0.769 | **0.718** | 0.006–0.094 | 0.027 |
| paraphrase | not answered | 28 | 0.638–0.801 | **0.720** | 0.007–0.066 | 0.029 |
| labelled | answered | 57 | 0.681–0.919 | 0.787 | 0.008–0.174 | 0.053 |
| labelled | not answered | 17 | 0.670–0.835 | 0.773 | 0.012–0.066 | 0.036 |

**It does not separate.** On the paraphrase set the answered cases average
0.718 and the unanswered 0.720 — the wrong way round, and by a twentieth of
the spread. The worst answered case sits below 24 of the 28 unanswered ones.
On the labelled set there is a hair of signal in the means, 0.787 against
0.773, and the ranges still overlap across almost their whole width: the
worst answered case is below 16 of 17 unanswered ones.

The caller's suggested alternative basis fails too. A rank-1-to-rank-n
margin is 0.027 against 0.029 on the paraphrase set and 0.053 against 0.036
on the labelled one, and in both the worst answered case sits below *every*
unanswered case. No threshold exists on either quantity.

### 22.1 Why, and what it rules out

A bi-encoder's top cosine answers "how close is the nearest thing in the
corpus to this sentence". On 88,661 passages of technical English there is
always something at about 0.72 from any English question, whether or not it
is the answer. The number measures the density of the corpus around the
query, not the relevance of what it found. `nohup` at 0.534 and a wrong
page at 0.801 are both unsurprising, and neither is evidence about the other.

So the absolute scale is real and it is not a relevance judgment. That kills
the cheap version of §14.5 outright: carrying the cosine through the
contract would buy cross-query comparability of a quantity that does not
answer the question anyone is asking it.

That is worth having for other reasons — §21.1's complaint that a filtered
query's ranks are not commensurable with an unfiltered one's is real, and a
calibrated similarity would fix the reporting even where it cannot gate —
but it is not the no-match signal, and nothing should be built as though it
were.

### 22.2 What it leaves

A cross-encoder is now the only remaining candidate, and the reason is the
one §22.1 gives rather than the one §18.4 gave. §18.4 recommended it for the
recall headroom, bounded at about 3 of 9 on the paraphrase misses, which is
a thin reason to add a model. The real reason is that a cross-encoder scores
`(query, passage)` **jointly**, so its output is a relevance judgment and
not a nearest-neighbour distance — it is a different kind of quantity, and
the only one in reach that could carry an absolute threshold.

Whether it does carry one is, of course, the next measurement rather than
the next assumption. The honest statement of what is known today: the
quantity the system already has provably does not separate, so the question
is open, not solved.

A note on where this leaves the diagnostic's own code. `eval --calibrate`
has to convert arroy's score to a cosine itself, with a copy of the same
helper that `why.rs` carries, because the boundary does not pass the
quantity through. Two diagnostics now re-derive a retriever-specific
convention from knowledge of which retriever answered. That duplication is
§14.5 showing up as a maintenance fact rather than a measurement, and it is
the part of the cheap fix worth doing regardless of whether a gate ever
comes out of it.

## 23. The reranker boundary, before the model

§22 ended with the cross-encoder as the only remaining candidate for an
absolute match-quality signal, and with the note that whether it carries one
is the next measurement rather than the next assumption. The weights are
87 MiB that have to be fetched. The boundary they will arrive behind does
not, and writing it first is the same bargain `semantic.rs` was written
under: the shape of the contract is a design question, the model is a
measurement, and conflating them is how a knob nobody measured gets
installed.

So `crates/manpage-index/src/rerank.rs` exists with no model behind it, four
properties of the wiring gated by tests, and the download still unmade.

### 23.1 The contract is stronger than the embedder's, deliberately

`SemanticHit::score` promises "whatever scale the retriever uses". That
weakness is not a small untidiness — it is the direct cause of three
findings. It forced `confidence()` to min-max within a list, which §14
measured as making fusion *worse*; it meant the shipped configuration reads
no similarity value at all (`score_weight: 0.0`); and §22 found that the one
quantity the pipeline could have calibrated on does not separate answered
cases from unanswered ones.

`Judgment::relevance` therefore promises the opposite: bounded to
`0.0..=1.0`, higher better, **comparable across queries**. A reranker that
cannot answer on an absolute scale should not implement the trait, and
saying so in the contract is cheaper than discovering it in a sweep.

Bounded rather than a raw logit for two reasons, and the second is not
obvious. A caller comparing two queries' answers needs the same scale under
both, which is the whole point. But the relevance is also multiplied by the
page prior downstream, and a quantity that could go negative would make a
*preferred* page rank below a disliked one on the same evidence — the prior
would inverted itself silently on exactly the hits it was meant to promote.

### 23.2 Two tiers, because the two scores are not the same quantity

The rerank step sits in `search` immediately after `chunks_by_id` and before
the `limit` is taken. Earlier is impossible — it needs the passage text,
which nothing has fetched until then. Later is pointless — deciding which
candidates survive the cut is what it is for.

What it does *not* do is produce one number to sort everything by. A
relevance from a cross-encoder and a fused RRF score are not commensurable;
§22 is precisely the finding that this system has no scale both can be read
on. Mixing them in a single sort would be arithmetic on two different units,
and it would look like it worked.

So the ranking carries a tier. Judged candidates rank above unjudged ones,
and within each tier the existing order stands — relevance inside the
window, fused score outside it. The cost is explicit: a reranker that judges
every candidate irrelevant still puts them above the fused tail, because the
tier says "this was judged", not "this is good". That is the right failure
while `relevance` has no measured threshold, and the moment §22's open
question is answered the threshold goes here, not into the sort.

It also makes a window shorter than the fused list a meaningful thing to
configure rather than a silent truncation.

### 23.3 The window belongs to the reranker

`Reranker::window()` is the reranker's own declaration of how many
candidates it is worth handing, and zero means "do not call me" — which is
what makes `NoReranking` free rather than merely cheap. A no-op that still
walked the window and copied passage text would make a checkout without
weights pay for a feature it does not have, and the early return on a
zero window is where that is enforced.

Being precise about what the tests show: `without_a_reranker_search_is_
untouched` gates that the *answer* is byte-identical without a reranker,
which is the property a caller can observe. It does not observe that no
passage was copied — nothing from outside can see that — and the unit test
asserting `NoReranking::window() == 0` is the whole of the evidence for the
cost claim. A reranker that reported a window and then did nothing would
pass the first test and fail the intent of the second.

On the live corpus the change is score-neutral, which is the claim that
actually matters: 74 labelled cases, 77.0% recall at 6 and 0.587 MRR, the
same figures §3.7.4's table records for the shipped configuration. The
tier sort reduces to the old sort when every tier is zero, and the index
agrees.

The number lives with the reranker because the cost is the reranker's. A
cross-encoder pays per pair, and §18.4's recoverable cases sit as deep as
semantic rank 207 inside a fetched window of 192 — so the depth that buys
recall and the depth that costs latency are the same number, which is
exactly the kind of number that has to be measured rather than chosen.

Passages are clipped at `PASSAGE_CHARS = 2_000` and lead with the heading.
The clip does not bound what the model sees — a cross-encoder truncates at a
few hundred tokens of its own accord — it bounds *this* side, where
`tar(1)`'s 25 KB `OPTIONS` would otherwise be copied once per candidate and
thrown away. The heading goes first because it is a strong and almost free
relevance cue: §18.2 found the plain-language query's nearest chunk inside a
page was usually its `EXAMPLES`, and `EXAMPLES` against `OPTIONS` against
`BUGS` decides a great deal about whether a chunk answers a question.

### 23.4 What is gated without weights

Four properties, all of them this side of the boundary, all gated with a
test reranker that has no opinions beyond the ones the test gives it — the
same bargain `Hostile` strikes for the embedder.

  * A judged candidate leads, and the unjudged ones keep their fused order
    among themselves.
  * **Declining costs nothing.** A reranker may return fewer judgments than
    it was given passages; the caller matches on `chunk_id` and leaves an
    unjudged candidate where it was. This is not politeness. It is what lets
    a reranker refuse a passage it cannot encode — §18.5's chunk that is
    entirely a table of indent units — without silently dropping it from the
    answer.
  * The window bounds what is offered, and a candidate outside it cannot be
    promoted. Gated in both directions, because a reranker that quietly
    judged the whole fused list would make `window()` a lie and the latency
    curve unmeasurable.
  * A judgment for a passage that was never offered is dropped rather than
    trusted. A fabricated id reaching `ranked` would be looked up in `rows`,
    miss, and silently *shorten* the answer — a wrong result that looks like
    a thin corpus.

The last two are the ones worth having before the model rather than after.
Both failure modes are invisible in a mean: one produces a slightly worse
ranking, the other a slightly shorter list, and neither throws.

### 23.5 What is published, and what is still unknown

`man://index/stats` gains `rerank_model`, absent when no reranker is
attached. §20 is the reason: a caller comparing two sessions' scores has no
other way to tell whether the numbers came from the same stage of the
pipeline, and "the fused order was the final order" is a fact about the run
that nothing else reports. It is filled per process and never written to
disk, because a reranker is attached per process.

What is not known is everything the model decides.
`cross-encoder/ms-marco-MiniLM-L-6-v2` is 91,011,230 bytes of ONNX plus a
0.7 MiB tokenizer, and nothing has been fetched. Until it has:

  * whether `relevance` separates answered from unanswered cases, which is
    §22's open question and the reason any of this exists;
  * what `window()` should be, which §18.4 bounds at about 3 of 9 recoverable
    and says nothing about per-pair cost on this machine;
  * whether burn-onnx can take the graph at all, which is a codegen question
    and not a retrieval one.

The boundary is written so that each of those is a measurement against
something that already compiles and is already tested, rather than a change
to the search path made while also debugging a model.

## 24. Three things the resource path said and did not do

§18.5 recorded a caller's complaint that resource reads are unbounded,
corrected it — `RESOURCE_CHARS` was 20,000 with truncation appended — and
then conceded that the substance survived the correction: 20,000 is 2.5×
the tool's own default, the path accepts no budget, and truncation arrives
as a parenthesis rather than a field. Nothing was done about it for six
sections, because it was filed as wording.

It was not wording. Reading the server's published surface back from a
client turned up a third defect of the same family, and the three together
are one shape: this path states things about itself that it does not then
do.

> **§38.3 is a fourth, and it is §24.2's own.** The budget this section asked
> for arrived; §26.4 then found it governed the bodies and not the lists, and
> §30.5 fixed that — on the tool. A resource read still bounds bodies alone,
> so `man://1/zshall?max_chars=200` returns 9,881 characters and its `_meta`
> says `truncated: false, omitted_chars: 0`. This path's shape, "states
> things about itself that it does not then do", survived the section named
> for it, and §24.3's `_meta` is now the machine-readable form of the false
> statement.

### 24.1 A type advertised and not applied

`resources/list` declares `man://index/stats` as `application/json` and both
URI templates as `text/markdown`. Every read delivered `text/plain`, for
three resources out of three, because `ResourceContents::text` fills that
field in and nothing overrode it:

```rust
pub fn text(text: impl Into<String>, uri: impl Into<String>) -> Self {
    Self::TextResourceContents {
        mime_type: Some("text/plain".into()),   // rmcp 3.12.1
```

This is §11.2's bound advertised and not applied, wearing a type. The
failure mode is the same and so is the fix: the mime types are now two
constants that the declaration and the read both name, so the two cannot
disagree without someone editing one line and not the other. A test reads
every listed resource and compares what arrived against what was published,
which is the general form rather than the three instances.

Worth being plain about why this went unnoticed for as long as it did. The
server's own tests assert on bodies, and a body is correct whatever the
header says. No test had ever compared the catalogue to the thing the
catalogue describes, which is exactly the class of bug §11.2 was written
about: the schema, the serialization and the errors are the only things a
caller sees, and a test that reaches past them passes while they are wrong.

### 24.2 A budget that could not be asked for

`resources/read` carries one parameter, `uri`, so "no caller-settable
budget" was read here as a protocol limitation. It is not. A query string is
*in* the URI, and §7's argument against carrying `environment` beside a URI
does not reach it:

  * `environment` decides **which** page a path resolves to, so the same
    string would name different things in different calls — which is what
    makes a URI worth writing down and what §7 refuses to give up.
  * `max_chars` decides **how much** of the named thing comes back. Two
    reads of one path at two budgets are still reads of one resource, and
    the string still reads back the same tomorrow.

So the budget is now `man://1/tar/OPTIONS?max_chars=20000`, clamped to the
same `200..=40_000` the tool publishes, from the same constants. The default
drops from 20,000 to `SECTION_CHARS_DEFAULT`, 8,000. That is the half of
§18.5 that was about the number: one body reachable through two doors had
two budgets, and the only way to learn the difference was to diff two
responses. A caller who wants the old generosity now asks for it and can go
further than before — 40,000 against 20,000 — which is the half that was
about having no say.

### 24.3 Truncation as a fact rather than a sentence

A cut read appended `*(truncated: N more characters)*` to the markdown. A
model reads that; a program cannot branch on it without parsing prose it
was never promised. There is no field for it in `ReadResourceResult` —
contents are a uri, a type and a body — so it goes in `_meta`, which is
where the protocol puts facts about a result that the result's own shape has
no room for:

```json
"_meta": {
  "manpage-rag/max_chars": 8000,
  "manpage-rag/truncated": true,
  "manpage-rag/omitted_chars": 9173
}
```

The prose note stays. §18.5 asked for a field *as well as* it, and the note
is legible in the one place that matters — where the text stops. The keys
are prefixed because an unprefixed `_meta` key belongs to the protocol, and
a server squatting on one breaks on a spec revision it had no part in.

`max_chars` is in there even when nothing was cut, and that is the §11.2
habit rather than a convenience: a response that applied a bound should say
which bound it applied, because the alternative is a caller inferring it
from the length of what came back.

### 24.4 What this says about where defects hide

Three defects, one file, all three of the form "says one thing, does
another", and all three sat through the four rounds of §18 to §21 — which
were a sustained, two-sided audit of this exact server — without being
found. The reason they survived is that every instrument pointed at the
answer: the labelled sets measure retrieval, the tool tests assert on
structured content, and the caller-side sessions were reading bodies. The
catalogue, the parameter grammar and the metadata are the parts a caller
reads *before* it ever sees a body, and nothing was looking at them.

§21.3's argument was that neither session could see its own blind spot and
each found the other's. This is a third kind: a blind spot both sessions
shared, because both were looking at the same half of the response. It took
reading the surface back from a client — not the source, the surface — to
see it, which is the cheapest audit in this document so far and the only one
that found three things at once.

### 24.5 What is still true and unfixed

`build` is on `SearchOut` and `server_build` is in `man://index/stats`, and
nowhere else. A caller that records `lookup_flag` or `get_man_section`
output has no way to attribute it to a commit, which is §20's failure
exactly, surviving on the three page tools because §20 was written while
looking at search. It is a dozen characters per response, the trade is the
one already made twice, and the only reason it is not in this change is that
it is a different file.

## 25. The reranker loses

§23 built the boundary before the model, on the argument that a contract
written while the answer is unknown is the only one not written to flatter
it. The model is now behind that boundary, both labelled sets are measured,
and the answer is that reranking makes retrieval **worse** — on both sets, at
every window, and more so the deeper it reaches.

This section records that, the gate that came with it, two tails that each
turned out to be a different thing from what they looked like, one
hypothesis of mine that a measurement refuted, and a defect in the answer
key that had to be fixed before any of the magnitudes meant anything.

### 25.1 The key was wrong in sixteen places, so every old number moved

The audit came first, because it changes the baseline every comparison below
is against. Fourteen cases across the two files were missing a page that
answers them: eight cases in `cases.txt` gained nine pages, six in
`paraphrases.txt` gained seven. Both files now carry the procedure in their
own headers; #5, merged as e5f36e2, is the change.

It is cited by pull request and merge commit rather than by the commit that
made it, because that commit no longer exists. The first draft of this
paragraph said "the answer-key commit alongside this section", on the
reasoning that a hash would not survive a squash merge — which was right
about the hash and wrong about the phrasing, because the squash collapsed
all three commits into one and there is no longer a separate answer-key
commit to point at. Three references in this section have now been
invalidated: two by a rebase before it was pushed, and this one by the
merge that published it. A merge commit and a pull request number are the
only identifiers here that survive their own history, which is §20's
problem turning up inside the document that records §20's lesson.

The clearest one is `symlink(7)` on "difference between a hard link and a
symlink". The key held `ln(1)`, `link(2)` and `symlink(2)` — the tool and
the two syscalls — for a question that is conceptual, and `symlink(7)` opens
by explaining exactly that difference. The key was demanding the
implementation of an answer it had asked for in prose.

Two pages went in on a flag quoted from the installed page rather than on a
reading of the whole: `install(1) -p` is "Preserve the access and
modification times", `cp(1) -s` is "Create symbolic links to regular files
in a hierarchy instead of copying". One candidate was declined on the same
test: `rclone(1)` surfaced for "throttle bandwidth during transfer", and
`lookup_flag(rclone, --bwlimit)` returns an empty `exact`, so the page this
index holds does not document the flag the case turns on.

The effect on the shipped configuration, labelled set, recall and MRR at 6:

| key | found | recall | MRR |
|---|---|---|---|
| as it was through §18–§23 | 57 of 74 | 77.0% | 0.587 |
| corrected | 61 of 74 | 82.4% | 0.629 |

Nothing in the retriever moved. **Every magnitude in §18 through §23 was
measured against the old key**, and the honest reading of the 5.4 points is
that the system was always answering four more cases than the measurement
gave it credit for. The paraphrase set moves the same way, 39.5% to 47.4%,
and the §22 table's group sizes with it — its labelled "answered 57 /
not answered 17" rows are now 61 and 13.

### 25.2 The audit's own bias, caught by a peer

The first version of the audit pooled candidates from one arm: the shipped
configuration's top ten. A peer session pointed out that this gets the
asymmetry backwards, and the mechanism is worth keeping because it is not
obvious. Both arms draw from the same fused window, so the reranker can
surface nothing the baseline could not reach; what it does is lift a page
from fused rank 40 into the top six, where a baseline top-ten pool never
looks. Auditing one arm therefore labels *that arm's*
correct-but-unlabelled hits and leaves the other's unlabelled — and the
credit lands inside the very comparison the audit exists to make fair.

The fix was to pool the union of the baseline and the reranked top ten at
windows 8 and 32, with the arm that produced a candidate hidden. **The
measured size of the bias was zero**: over both files the pooled version
surfaced no additional page beyond what one arm had already shown. The
reranker's distinctive contribution to the pool was Perl modules, OCaml's
`Unix(3o)` and MPI routines, which is itself a finding and appears again in
§25.5.

The conclusion the correction licenses is narrow, and worth stating as
such: the bias was real in mechanism and absent in magnitude *on these
queries against this corpus*. Having measured it rather than argued about
it is the only reason that sentence can be written either way.

### 25.3 The measurement

`eval --rerank` scores the shipped configuration and five windows in one
pass, on one build, so the rows are comparable to each other. Labelled set,
74 cases, recall and MRR at 6, corrected key:

| window | found | recall | MRR | vs none |
|---|---|---|---|---|
| none | 61 | 82.4% | 0.629 | — |
| 8 | 57 | 77.0% | 0.574 | −4 cases, −5.4pp, −0.055 |
| 16 | 56 | 75.7% | 0.575 | −5 cases, −6.8pp, −0.054 |
| 32 | 52 | 70.3% | 0.564 | −9 cases, −12.2pp, −0.066 |
| 64 | 55 | 74.3% | 0.566 | −6 cases, −8.1pp, −0.063 |
| 192 | 51 | 68.9% | 0.548 | −10 cases, −13.5pp, −0.082 |

Paraphrase set, 38 cases, same build, same pass:

| window | found | recall | MRR | vs none |
|---|---|---|---|---|
| none | 18 | 47.4% | 0.264 | — |
| 8 | 16 | 42.1% | 0.243 | −2 cases, −5.3pp, −0.021 |
| 16 | 16 | 42.1% | 0.277 | −2 cases, −5.3pp, **+0.013** |
| 32 | 16 | 42.1% | 0.255 | −2 cases, −5.3pp, −0.009 |
| 64 | 14 | 36.8% | 0.211 | −4 cases, −10.5pp, −0.054 |
| 192 | 14 | 36.8% | 0.213 | −4 cases, −10.5pp, −0.051 |

Twelve rows across two sets and exactly one cell is positive: paraphrase
MRR at window 16, by 0.013. It finds two fewer cases and ranks what it does
find marginally higher. That is the single piece of evidence in favour of
reranking anywhere in this measurement, it is under half a case of recall
in the other direction, and it is reported here because leaving it out
would make the table tidier than the truth.

One case is 1.4 points on the labelled set and 2.6 on the paraphrase set,
so the labelled losses — four to ten cases depending on the window — are
four to ten times the noise floor and not a reading error. The non-monotonicity at 64 is one
case either way and should not be read as a bend in the curve; the trend
across the whole range is what the numbers support.

The cost of being wrong is not free. Window 32 adds about 36 seconds across
74 queries on Metal — roughly half a second per query, about 15 ms per
`(query, passage)` pair, once the first call for each tensor shape has paid
its ~200 ms of shader compilation. So the shipped configuration would be
paying half a second a query to lose nine cases.

**The reranker is not enabled.** `NoReranking` remains the default, the
boundary §23 built stays, and the model lives behind `have_rerank_model`
for the next person who wants to re-ask the question with a different model
or a different passage shape.

### 25.4 The gate: a real gap, and two sets that disagree about it

The second reason for a cross-encoder was §22.2's, and it was the better
one: a cross-encoder scores `(query, passage)` jointly, so its output is a
relevance judgment rather than a nearest-neighbour distance, and it is the
only quantity in reach that could carry an absolute threshold. That is the
claim this measurement can finally test.

It is a genuinely better quantity than the one §22 rejected. Labelled set,
best value among the six hits returned:

| quantity | answered | not answered | gap |
|---|---|---|---|
| §22's top cosine | 0.787 | 0.773 | 0.014 |
| cross-encoder relevance | 0.709 | 0.493 | **0.216** |

Fifteen times the separation in the means. And it does not gate, for the
same reason the cosine did not: the ranges overlap completely. The worst
answered case scores 0.000066, below all thirteen unanswered cases; the
best unanswered scores 0.999773. The best single threshold keeps 61 of 61
answered and refuses 0 of 13 unanswered — which is to say the best
threshold is no threshold.

The paraphrase set is where this gets more interesting, and where a
flatter reading of it would have been wrong. Same quantity, 38 cases:

| group | n | range | mean |
|---|---|---|---|
| answered | 18 | 0.000038–0.940539 | 0.200 |
| not answered | 20 | 0.000084–0.765133 | 0.063 |

The ranges still overlap completely, but here the best single threshold is
not vacuous: **0.051 refuses 18 of the 20 unanswered cases while keeping 9
of the 18 answered**. Ninety per cent of the no-answer cases correctly
refused is the first time anything in this project has looked like a gate.
It costs half the true answers, which is not a trade this server can make —
but "it does not separate" is too flat a description of it, and the two
sets disagree about the shape of the failure rather than agreeing on it.

Which matters, because they cannot both describe one shipped gate. On the
74-case set the best threshold is no threshold; on the 38-case set a
threshold refuses nine of ten misses and half the hits. A single constant
chosen on either set is wrong on the other, and the set that looks
promising is the smaller one, where a case is worth 2.6 points. The honest
conclusion is the one that survives both: there is no threshold on this
quantity that is defensible across the queries this server actually gets.

One correction to record, because it was my own and it ran the other way.
Measured against the **old** key this set inverted — answered averaged
0.064 and unanswered 0.169 — and I reported that inversion as a finding.
It was an artefact. The three cases the audit fixed in this file are, by
relevance, the top three answered cases in the corrected run: "work out
what somebody changed between two versions of a file" at 0.941, "make a
second name for a file that points at the original" at 0.929, and "keep
something running after the terminal that started it closes" at 0.767.
Moving those three from the unanswered column to the answered one is the
whole of the flip. A broken key did not merely understate recall; it
reversed the sign of a diagnostic.

That the cross-encoder scores those three additions so highly is
consistent with the audit having been right about them, and it is not
independent evidence for it: the same pooled audit put the reranker's
candidates in front of the judge. They were accepted by reading the
installed page, which is the claim that stands on its own.

A mean gap with total range overlap is exactly the shape that would let a
careless reading ship a gate: the summary statistic improved by more than
an order of magnitude and the decision it was supposed to support is no
more available than before. §22's conclusion survives its own replacement.

### 25.5 The low tail is flag queries, and that is a design consequence

The two tails were worth chasing because each looked like an answer-key
defect and neither was.

Every case at the bottom of the answered distribution is a bare flag:

| query | relevance | answered |
|---|---|---|
| `--exclude-dir` | 0.000066 | yes |
| `--strip-components` | 0.000078 | yes |
| `--limit-rate` | 0.000096 | yes |

A bare flag token is not a question, and the model is right to abstain: it
is being asked to judge the relevance of a passage to a string that makes no
claim and asks nothing. The lexical half answers these correctly and the
case is scored as answered, so the system is working and the reranker's
contribution is noise with a confident-looking floor.

This is the one actionable consequence in the section, and the system
already has the machinery. `split_query` exists and already decides which
queries are flag-shaped, because §12 needed that distinction to keep the
embedder away from them. The same predicate should keep the reranker and
any future gate away: a flag query should get neither. That is not a
speculative fix — it is the existing gate on the existing predicate,
extended one step.

### 25.6 The high tail is confident lexical matching on the wrong sense

The other end is more interesting, and it is the reason a threshold cannot
be rescued by cleaning the key.

"what exit status should my program return" scores **0.999773** on
`dtrace(1)`'s `EXIT STATUS` section — which documents dtrace's own exit
statuses and says nothing whatever about what yours should be — while
`exit(3)`'s `SYNOPSIS` sits at 0.009422. The page matched the question's
words exactly and its sense not at all.

"convert a property list between formats" scores 0.995486 on `plist(5)` and
0.991552 on `pltotf(1)`, the TeX property-list-to-font-metric converter.
Both pages are about a "property list"; they are about two unrelated things
called that. The model has no way to know this corpus contains both senses.

So the high tail is not a key that forgot these pages. It is the model
being confidently right about surface and wrong about sense, which is the
failure mode a relevance threshold is least able to survive — a
false positive at 0.9998 is indistinguishable from a true one, and there
are more wrong senses in a manual corpus than a question-answering corpus
would lead anyone to expect. This is the same observation as §25.2's Perl
and MPI pages, from the other side.

### 25.7 A hypothesis of mine, and the measurement that refuted it

§23.3 decided to lead each passage with its heading, so that
`PASSAGE_CHARS` buys the section's name as well as its prose. Reading
§25.6's scores, I suspected the heading was the cause: `dtrace(1)/EXIT
STATUS` scoring 0.9998 on a question about exit statuses looked like a
title match being mistaken for an answer.

Stripping the heading and rescoring says otherwise. The spurious scores
stayed the same or went **up**:

| passage | with heading | without |
|---|---|---|
| `pltotf(1)` | 0.991552 | 0.996591 |
| `opl2ofm(1)` | 0.603294 | 0.818130 |
| `libtmpfile(3)` | 0.922796 | 0.971052 |

The heading mildly *dampens* the false matches — presumably by giving the
model one more chance to notice the passage is about something else. §23.3's
choice is upheld for a reason it did not claim, and the hypothesis that
motivated the check was wrong. The probe that produced this table was a
throwaway and is not in the tree; it answered one question and `eval
--rerank`'s gate measurement covers the rest.

### 25.8 What §18.4 got wrong, and it was not the estimate

§18.4 bounded a rerank of the fetched window at "about 3 of 9" recoverable
paraphrase misses, on the reasoning that reranking can reach a page at
fused rank 112 or 195 but not one at 2854 or 10642. §22.2 already demoted
that argument in favour of a better one. This measurement contradicts it
outright, and the interesting part is which half was wrong.

The arithmetic was fine. Reranking *can* reach rank 112. What the argument
assumed without saying so is that a model which reaches a page will put it
in the right place — that the ceiling on recall gained is also an estimate
of recall gained. It is not: every window here reaches pages the baseline
ranked below 6, judges some of them better than the pages that belonged
there, and loses more cases than it gains. The error was in treating
reachability as the binding constraint when the binding constraint is
judgment quality.

Following the project's practice — §21 corrected §19 and §20 by addition
rather than by rewriting them — §18.4 stands as written, with this as the
measured refutation of its reasoning and not merely of its number. The
estimate "about 3 of 9" was never tested, because the thing it estimated
turned out to be the wrong quantity to estimate.

### 25.9 A cfg nobody tests

One finding of a different kind, because it arrived with the same work and
cost the project a red build.

`crates/manpage-embed/build.rs` emits `have_onnx_model` only when the 127 MiB
encoder is on disk, so every developer on this project satisfies that cfg
and nothing here had ever compiled the other case. Four defects were
sitting in it: `eval.rs`'s ungated `main` over gated helpers (mine, in
8524880, thirteen E0425s), `store.rs` never gated at all, `index.rs`'s
weightless stub of `build` left at one parameter after the real one grew a
second, and — only visible once the first three were fixed — seven stub
helpers in `eval.rs` whose single caller was the `main` that had just been
gated, which `clippy -D warnings` then reported as dead along with four
other items. #4, merged as 4ef3487, fixes all four.

A fifth was introduced by the commit that added this section's own
measurement, and caught by the check the first four created. `eval
--rerank`'s weightless stub was gated `not(all(have_onnx_model,
have_rerank_model))`, which is satisfied in the configuration where there
is no `main` left to call it. The correct gate is the narrower
`all(have_onnx_model, not(have_rerank_model))`: the stub exists for the
machine that has the encoder and not the reranker, and for no other
machine. Writing a section about a cfg nobody tests did not stop me
breaking the build with an untested cfg in the same change, which is worth
recording as the stronger form of the finding — knowing the failure mode is
not the same as having an instrument for it.

That is three configurations rather than two: both models, neither, and the
encoder alone. Only the first had ever been built before this change. All
three are now checked, and the third is the one the stub above exists for.

Nothing in this document's instruments could have found them. The labelled
sets measure retrieval, the tool tests assert on structured content, and
every one of them needs the weights to run at all. It took a CI job on a
runner with no weights, which a third session added, and the generalisation
is worth the line: **a cfg that every developer satisfies is a cfg that
nobody tests.** §24.4 called the resource-path defects a blind spot both
sessions shared because both were looking at the same half of the response.
This is a third kind again — a blind spot every *machine* shared, because
every machine was configured the same way.

### 25.10 What is still true and unfixed

* The reranker's one actionable consequence, §25.5's `split_query` gate on
  flag queries, is not implemented. It is a few lines and it is not in this
  change because this change's job was to answer whether reranking helps.
* The no-match gate that §14.5, §17.4, §18.3 and §21.1 all ask for remains
  unavailable. Two quantities have now been measured and rejected: the
  bi-encoder's cosine (§22) and a cross-encoder's relevance (§25.4). The
  honest state is that the system cannot tell a caller "there is no answer
  here", and nothing in reach has been shown to let it.
* `rerank_model` is published in `IndexStats` and is `None` in every
  shipped process, which is correct and will stay correct until somebody
  attaches a reranker. It is there so that a measurement taken with one
  attached can be attributed, which is §20's lesson applied in advance for
  once.
* The response-shape defects from §18 are still open and still deferred:
  the dead `flags` array, snippets not centred on the semantic hit,
  `may_have_more` always true, and `page_found: true` on a page that is not
  the one answered from.

## 26. The surface, read back from a client again

§24 found three defects by reading the published surface back from a client
instead of reading its source, and called it the cheapest audit in this
document. This section is that method applied to the whole tool surface
rather than the resource path, by a session with the server's source in front
of it but under instruction to believe nothing it had not driven. Every claim
below is a response recorded from a real process over stdio.

The build is `5f2b721afa92`, the live index (16,292 pages, 114,814 chunks,
88,661 vectors), and **`semantic: false`** — this worktree has no ONNX
weights, so the lexical half answered everything. Nothing here is a claim
about ranking, which is the only thing the missing model changes. Two of the
findings are *about* that flag.

A note on the known list first, because one item on it is slightly wrong.
`may_have_more` is not always `true`: it is `hits.len() == limit`, so it is
`false` on any short or empty result. It is uninformative when the list is
full, which is the case that matters and the case the complaint was about,
but "always true" overstates it.

### 26.1 `forget_environment` will forget one of the host's own manuals

`register_environment` refuses to overwrite a discovered environment, with a
bespoke error and a code comment calling the alternative "silent damage",
because `trusted` decides whether a `.so` include may leave its tree (§3.3).
`forget_environment` takes the same name with no guard at all. Its
description says "Forget a **registered** manual tree."

On a two-page scratch index whose discovered environment is `host`:

```
register_environment{name: "host", roots: [...]}
  -> ERR -32602: host is one of this host's own manuals, discovered from
     the manpath, and cannot be replaced by a registered tree.
forget_environment{name: "host"}
  -> {"forgotten": true,
      "note": "forgotten; its pages stay indexed until the next reindex"}
```

What that one call costs, measured immediately afterwards — note that none of
these requests names an environment:

```
search_man{query: "tar"}                  -> ERR -32602: no environment named host
get_man_section{name: "tar"}              -> ERR -32602: no environment named host
lookup_flag{name: "tar", flag: "-z"}      -> ERR -32602: no environment named host
get_see_also{name: "tar"}                 -> ERR -32602: no environment named host
resources/read man://1/tar                -> ERR         no environment named host
resources/read man://index/stats          -> ok
```

Four tools, the page resource path, and the default resolution order. The
error is `invalid_params`, which `index.rs` reserves for "things the caller
can fix by sending something else" — and there is nothing to send: the
parameter being complained about was never supplied. `man://index/stats` goes
on reporting the page count while every query fails, which is the same
"advertises a corpus it cannot serve" shape as §26.8 below.

The note it returns is wrong in both halves. The pages do not "stay indexed
until the next reindex": they are unreachable at once. And the next reindex
does not restore them, because an incremental pass skips the files on their
fingerprint and never re-asserts the environment's claims:

```
reindex_man_pages{paths: [root]}          -> {"skipped": 1, "indexed": 0, ...}
search_man{query: "tar"}                  -> ok, 0 hits
reindex_man_pages{paths: [root], force: true} -> {"updated": 2}
search_man{query: "tar"}                  -> ok, 2 hits
```

Only `force` brings it back. On this host that is the expensive pass — §10.5
says an hour — so the real cost of one call to a tool whose description
promises it operates on registered trees is the manual, for an hour.

The fix is the guard that already exists, moved: refuse a `Discovered`
origin in `forget_environment` the way `register_environment` does, and say
so in the same words. The description should also stop saying "registered"
while the parameter accepts anything in `list_environments` — whose own
description is "Every other tool takes one of these names."

This is the worst thing on the surface and it is in the part of it the fewest
callers touch, which is not a coincidence. The environment tools have four
tests between them and three of those are about `register_environment`.

### 26.2 A `chunk_uri` from a registered environment reads the host's page

The instructions make two promises one paragraph apart:

> Every search hit carries a `chunk_uri`. Reading it as a resource returns
> that exact section, and the URI is worth keeping in your notes because it
> stays valid.

> ...a manual tree copied from another machine can be registered as one, so
> `node(1)` from a container is never confused with `node(1)` here.

They contradict each other, and the resource path breaks the second. A URI
carries no environment — `resources.rs` passes `environment: None`
unconditionally, and its module comment argues at length that this is right,
because a URI whose meaning depends on an argument beside it is not worth
writing down. The argument is sound. What is missing is the consequence:
`search_man` with `environment` set still hands back a URI with no
environment in it, and the schema still calls it "Resource URI for the chunk
this hit came from, readable directly."

Two scratch trees, each with a `tar.1`, one registered as `container`:

```
get_man_section{name: "tar", environment: "host"}
  -> summary: "manipulate tape archives"
get_man_section{name: "tar", environment: "container"}
  -> summary: "FOREIGN tar from a container"

search_man{query: "CONTAINER-ONLY", environment: "container"}
  -> hits: [ {page_name: "tar", heading: "OPTIONS",
              chunk_uri: "man://1/tar/OPTIONS"} ]
```

`CONTAINER-ONLY` appears in exactly one page in the index, so the hit is
unambiguously the container's. Reading the URI it handed back:

```
resources/read man://1/tar/NAME        -> "tar - manipulate tape archives"
resources/read man://1/tar/DESCRIPTION -> "The host's own tar."
```

No error. A plausible body. The wrong machine's manual. This is the only
finding here that produces a confidently wrong answer rather than a missing
or expensive one, and it defeats the single feature the environments
mechanism exists to provide.

The small fix is to stop promising the round trip: carry `environment` on the
hit and leave `chunk_uri` null when the search was confined to a non-default
environment. The better one is §24.2's own argument applied a second time —
an environment in the *path* (`man://container/1/tar/OPTIONS`) still reads
back the same string tomorrow, which is the property §7 refused to give up,
and §24.2 already established that being *in* the URI is what distinguishes a
legitimate parameter from one that belongs beside it. §7 refused `environment`
as an argument; it did not consider it as a path segment.

### 26.3 `lookup_flag` is the only unbounded tool, and the instructions call it the cheap one

`tools.rs` opens with "Every response is bounded, and every bound says when
it bit." The instructions say "When you know the page and the flag,
`lookup_flag` is exact and cheaper than either."

`FlagOut` has no budget parameter, no truncation field, and no cap on
`exact`. `near` is capped at 8. The server bounds the speculative half of the
answer and not the authoritative one. Measured against the live index:

| call | `exact` | response |
|---|---|---|
| `tar --strip-components` | 1 | 382 chars |
| `git -C` | 1 | 795 |
| `find -exec` | 4 | 1,593 |
| `diskutil APFS` | 1 | 29,032 |
| `perlfunc LIST` | 42 | 53,218 |
| `tmux -t` | 72 | 53,967 |
| `java -XX` | **186** | **72,408** |

72,408 characters is about 18,000 tokens, from the tool a caller was told to
prefer because it is cheap, with nothing in the response saying it was large
and no parameter available to have asked for less. `tmux -t` at 13,500 tokens
is the one to worry about: it is an ordinary question an agent would ask.

For scale, the two tools this one is advertised as cheaper than cannot do
this. `get_man_section` stops at 40,000 characters of body and defaults to
8,000; `search_man` stops at 20 snippets. The cheapest fix is the one the
other page tool already has: take `max_chars`, clamp it to the same
constants, and report it.

### 26.4 The budget governs a minority of the bytes, and the truncation fields describe only that minority

§24.3 argued that a response which applied a bound should say which bound it
applied. The resource path now does. What neither path says is that the bound
covers section bodies only — `available_headings`, `other_sections` and
`see_also` are unbudgeted — so the fields are accurate about a small part of
what arrives and silent about the rest. Reads at the smallest budget the
server will accept:

```
man://1/perltoc?max_chars=200   ->    566 chars  meta{max_chars:200, truncated:false, omitted:0}
man://1/tar?max_chars=200       ->  2,422 chars  meta{max_chars:200, truncated:false, omitted:0}
man://1/zshall?max_chars=200    ->  9,797 chars  meta{max_chars:200, truncated:false, omitted:0}
man://1/git?max_chars=200       -> 17,619 chars  meta{max_chars:200, truncated:true,  omitted:221}
```

`man://1/git` is the one to read twice. A caller asked for 200 characters,
was told the bound applied and that 221 characters were omitted, and received
17,619 — eighty-eight times its budget, with a truncation note accounting for
1.3% of the overage. The same through the tool:

```
get_man_section{name: "zshall", max_chars: 200}
  -> 10,525 chars of response; 34 chars of body; 170 available_headings;
     60 see_also; truncated: false
```

`SectionParams.headings` says that returning the summary and the heading list
"is what makes this tool safe to call on a page you have not seen." On
`zshall(1)` that call costs 10,525 characters whatever `max_chars` is set to,
and the knob that looks like it would bound it does not reach 99.7% of them.
Either the budget should cover the whole response or the heading and see-also
lists need their own bound; a caller cannot currently tell a bound from an
absence here because the bound is real and governs almost nothing.

### 26.5 The tool path does not say which budget it applied

> **§38.4 records this defect on a parameter added afterwards.**
> `reindex_man_pages.reports` publishes `{"minimum": 0}` with no maximum while
> its real range is 1..=1,000 — this subsection's sentence about `limit`, word
> for word. `limit` and both `max_chars` now carry the range in their schemas;
> the parameter §37 added does not, and `reports: 0` is rewritten to 1.


Separately from the above: `SectionOut` has no field naming the `max_chars`
that was used, while the resource path puts `manpage-rag/max_chars` in `_meta`
precisely because §24.3 argued it should. `search_man` echoes `limit` "after
the default and the ceiling". `get_man_section` echoes nothing, and both ends
of its clamp are silent:

```
max_chars: 0           -> body 194,    truncated: true,  omitted: 25,592
max_chars: 200         -> body 194,    truncated: true,  omitted: 25,592
max_chars: 40,000      -> body 25,786, truncated: false
max_chars: 1,000,000,000 -> body 25,786, truncated: false
```

So §24 fixed the secondary door and left the primary one looser than it found
the secondary — which is the inversion of §24.2's own complaint, that one
body reachable through two doors had two budgets and the only way to learn
the difference was to diff two responses. It still does, in the other
direction. A caller that asks for 400,000 characters and gets `truncated:
true` cannot tell whether its own budget or the server's ceiling did the
cutting.

The published schema makes this worse rather than better. `max_chars` is
declared `{"minimum": 0}` with no maximum, and `limit` likewise; the real
range is 200..=40,000 and 1..=20, and both ends are silently rewritten. The
numbers are in the prose descriptions and absent from the machine-readable
part, so a caller that validates against the schema sends legal values the
server does not honour. §11.2's lesson is a bound advertised and not applied;
this is a bound applied and not advertised, in the one place a program would
look.

### 26.6 §19 closed the parameter name and left the parameter value

§19 added `deny_unknown_fields` so a misspelled parameter *name* could not be
silently dropped, on the argument that "a rejected call is a bug report, and
an ignored one is a wrong answer." It works, and the error is a good one:

```
search_man{query: "x", section: ["1"]}
  -> isError: failed to deserialize parameters: unknown field `section`,
     expected one of `query`, `sections`, `headings`, `limit`, `environment`
```

A misspelled parameter *value* is still ignored, in all three places one can
be sent:

```
search_man{query: "...", sections: ["banana"]}   -> hits: [], no error
search_man{query: "...", headings: ["NOSUCHHEADING"]} -> hits: [], no error
search_man{query: "zzzzqqqxnothing"}             -> hits: [], no error
get_man_section{name: "tar", headings: ["NOSUCHHEADING"]}
  -> {page_found: true, sections: [], available_headings: [13 real ones]}
get_man_section{name: "tar", headings: ["EXIT STATUS", "NOSUCHHEADING"]}
  -> sections: [EXIT STATUS]        (no mention that the second went nowhere)
get_man_section{name: "tar", section: "banana"}  -> page_found: false
```

Three distinct causes — a filter that excludes the answer, a filter that
matches nothing anywhere, and a query with no match — produce byte-identical
responses. `"banana"` parses as a `SectionFilter`, so the careful error
message in `parse_sections` ("is not a section or section group") is close to
unreachable; and a mistyped section turns into `page_found: false`, which
`SectionOut` documents as meaning "the page is not installed here". A caller
is told `tar` is not installed because it misspelled a section.

§17 measured what a wrong filter costs and §17.4 concluded the index could
notice but could not say so well enough to be worth it — but that was about
*semantic* misdirection, needing the calibrated score §25 has now also
failed to find. This needs no score. Whether `NOSUCHHEADING` occurs in the
index at all is a lookup against 6,693 distinct headings, and whether
`banana` is a section is a lookup against the 25 in `per_section`, which
`man://index/stats` already publishes. "Your filter matched nothing in this
index" and "your words matched nothing" are cheaply separable and currently
are not separated. For the heading case the fix is smaller still: return the
headings that were asked for and not found, which the response already has
the data to compute.

### 26.7 A mistyped path in a reindex empties the index, successfully

`register_environment` validates its roots and refuses a path that is not a
directory, with a good message (`/etc/hosts is not a directory`).
`reindex_man_pages` validates `paths` not at all, and a path that is not
there is read as "everything previously claimed here is gone". On a fresh
index:

```
reindex_man_pages{paths: [root]}         -> {"indexed": 1}
  stats.pages = 1   search_man{query:"tar"} = 2 hits

reindex_man_pages{paths: ["/no/such/dir"]}
  -> {"dropped": 1, "removed": 1, "indexed": 0, "failed": 0}
  stats.pages = 0   search_man{query:"tar"} = 0 hits
```

No error, `isError` unset, `failed: 0`. The description says "Re-walk the
manual and update the index. Incremental by default: unchanged files are
skipped on their fingerprint"; nothing in it suggests that naming a path
which does not exist deletes what was indexed under it. This one is
recoverable by re-running with the right path — on the real host, at the cost
of the walk — which is why it ranks below §26.1. The fix is the validation
`register_environment` already performs on the same kind of argument.

### 26.8 Three things that do not say which manual, or which process, answered

Taken together these are one shape: the response does not name the thing that
produced it. §20 made this argument for `build` and §24.5 records it as still
open on the three page tools. The same argument reaches two more facts, and
for `environment` it is stronger than it was for `build`, because two
environments genuinely hold different text for the same `(name, section)`.

**No response names the environment.** Top-level keys, recorded:

```
search_man       build, hits, limit, may_have_more, semantic
get_man_section  page_found, page_name, section, summary, sections,
                 available_headings, other_sections, see_also, truncated
lookup_flag      page_found, exact, near
get_see_also     page_found, refs
```

A response from `environment: "container"` is indistinguishable in shape and
in content-free fields from a host response: `page_name: "tar"`, `section:
"1"`, and nothing else. A caller holding a recorded answer cannot say which
manual it came from, which is §20's complaint about builds with the variable
that actually changes the text.

**A registered environment that has not been walked answers `page_found:
false`.** The documented meaning of that field is "this manual has no such
page... the page is not installed here, which a caller needs to be able to
act on." Immediately after a successful registration, before any reindex:

```
register_environment{name: "container", roots: [tree containing tar.1]} -> ok
search_man{query: "tar compress", environment: "container"}  -> hits: []
get_man_section{name: "tar", environment: "container"}       -> page_found: false
lookup_flag{name: "tar", flag: "-z", environment: "container"} -> page_found: false
```

The page is installed there. §10.5 is explicit that "registering an
environment does not index it" and the tool description says "It claims
nothing until the next reindex" — so the fact is documented and the response
asserts its opposite. Nothing distinguishes it: `list_environments` returns
`name`, `roots`, `extends`, `trusted`, `origin` and no page count, and
`man://index/stats` has no per-environment breakdown, so an environment that
was never walked and one that was walked and has no such page are the same
answer through every door. A page count per environment in
`list_environments` would settle it in one field.

**`man://index/stats` reports an embedding model and a recall this process
cannot reproduce.** The listed description promises "the embedding model,
measured semantic recall". From the same process, in the same minute:

```
search_man{...}.semantic  -> false
man://index/stats         -> "embedding_model": "bge-small-en-v1.5",
                             "semantic_recall": {"mean": 0.9387, "worst": 0.64,
                                                 "probes": 32, "window": 50},
                             "server_build": "5f2b721afa92"
```

Both stored values are read verbatim from `index_meta`, written whenever the
index was last built. They are true statements about the stored vectors and
misleading statements about the server answering. `search_man.semantic` is
the only place a caller learns this process cannot embed, and the stats
resource — the one §24.3 and §20 nominate as where a caller freezes a
baseline — reports a 0.939 recall beside a `server_build` that did not
measure it and, in this process, could not. A caller reading stats to decide
whether to trust prose search is told to. `rerank_model` is published for
exactly this reason, "so that a measurement taken with one attached can be
attributed"; `semantic_recall` is the measurement, and it carries no
attribution at all.

### 26.9 The server emits URIs it refuses to read

The `_`-for-space encoding has no escape, and the decoder replaces every `_`
with a space unconditionally, so any heading containing a literal underscore
encodes to a URI that decodes to a different heading. `?` is worse: it is
consumed as the start of the query string before the heading is read.

Reading the page resource for `NetAddr::IP::Lite(3pm)` — which prints a
`## Headings` list of URIs for a caller to follow — and then following them:

```
man://3pm/NetAddr::IP::Lite/SEE_ALSO  -> ok (real heading is "SEE ALSO")
man://3pm/NetAddr::IP::Lite/EXPORT_OK -> ERR -32002: no such manual resource
```

And through `search_man`, which is the path the instructions advertise:

```
search_man{query: "further questions mailing list",
           headings: ["FURTHER QUESTIONS?"]}
  -> chunk_uri: "man://3pm/DBIx::Class::Manual::FAQ/FURTHER_QUESTIONS?"
resources/read that uri
  -> ERR -32002: no such manual resource: man://3pm/.../FURTHER_QUESTIONS?
```

The server constructed that URI and then refused it. Counted against the live
index: 961 chunks have a heading containing a literal `_` and 189 contain
`?`, so about 1,150 of 114,814 chunks — 1.0% — carry a `chunk_uri` that is
unreadable or resolves to a heading that does not exist. The two paths also
disagree about what a heading is called, which is the part a caller trips
over: `get_man_section{headings: ["EXPORT_OK"]}` returns the section and
`headings: ["EXPORT OK"]` returns nothing, while the URI requires the
opposite.

The error is `resource_not_found`, and §11.2's reasoning against that choice
applies with force here: it invites the caller to go looking for the page,
and there is nothing for it to find or fix, because the URI was the server's
own. Percent-encoding the heading would fix both at the cost of the
readability the comment in `resources.rs` is protecting; encoding only the
characters that collide (`_` and `?`) keeps that and costs one line.

### 26.10 Two dead fields, one of them the field that burned a caller

**`score` has no description.** The published `outputSchema` for `search_man`
documents `build` in 705 characters, `may_have_more` in 201 and `semantic` in
193. `score` is `{"format": "float", "type": "number"}`. §18.3 established
that `score_weight` is `0.0`, that the number is rank-derived throughout,
that comparing it between queries is meaningless, and that a caller had
already tried to use it as a confidence gate and been misled. That caller's
mistake is still available to the next one, in the one field with nothing
said about it, in a schema whose longest entry explains a past incident with
build attribution. One sentence — "rank-derived; not a confidence, and not
comparable between queries (§18.3)" — costs less than what `build` already
spends.

**Completions' `total` cannot do the job its comment assigns it.** `lib.rs`
says the limit exists because "the protocol allows a `total` beside the
values, so a caller can tell a truncated list from an exhaustive one", and
then sets `total = offered.len()`. Measured:

```
complete name=""      -> values: 50, total: 50, hasMore: true
complete name="git"   -> values: 50, total: 50, hasMore: true
complete name="qqqzzz"-> values:  0, total:  0, hasMore: false
```

`total` is always the number returned, so a caller reading it concludes there
are exactly 50 page names in a 16,292-page manual. `hasMore` carries the
whole signal. The code already fetches `COMPLETION_LIMIT + 1` to know whether
more exist, so it has the information to make `total` either honest or absent
— and absent is better than a number that is always the length of the list
beside it. This is the same shape as `may_have_more` on the known list, and
the same shape as §24's family: stated in the comment, not done in the code.

### 26.11 Every payload crosses the wire twice

`rmcp`'s `Json<T>` serialises the result into both `content` (as a text block)
and `structuredContent`. Recorded lengths, and the text block parsed and
compared to the structured object:

```
search_man        text 873   structured 893   identical: true
get_man_section   text 3,562 structured 3,562 identical: true
lookup_flag       text 382   structured 382   identical: true
get_see_also      text 3,126 structured 3,126 identical: true
list_environments text 3,473 structured 3,473 identical: true
```

So `lookup_flag{name: "java", flag: "-XX"}` from §26.3 is about 145,000
characters on the wire, not 72,000.

I ranked this first when I found it and I was wrong, and the correction is
worth recording because it is the kind of mistake this document asks for.
Whether a caller pays *tokens* twice depends entirely on its client, and the
one I had to hand does not: the same server registered as a connector in this
session surfaces the text block alone. So this is a doubling of bytes on a
local pipe, which costs nothing anybody will notice, and not a doubling of
context. Ranked last for that reason.

It does leave one observation standing. `EnvironmentsOut` exists — a wrapper
struct around a `Vec` — because "`Json<Vec<T>>` publishes no output schema
and reaches the caller as a text block instead of `structuredContent`. One
field is the price of being machine-readable." The client I measured ignores
`structuredContent` entirely and reads the text block, and never shows the
`outputSchema` to the model at all: 8,730 of the 14,907 characters of
`tools/list`, 59%, are output schemas that at least one real caller does not
put in front of the thing making the decision. The field is still worth its
price for a client that does read it. It is worth knowing that the careful
machine-readable half of every response may be the half nobody reads.

### 26.12 What was checked and found sound

Stated because a critique that lists only defects misrepresents the surface,
and because these were the places I most expected to find something.

> **§38 qualifies two of these.** The clean refusal for an unknown
> environment is also what a *cold* index answers for a request that named no
> environment at all — `-32602 no environment named host`, on five of the
> seven doors a caller has (§38.2) — so the code is right about the parameter
> and wrong about whose fault it is. And §19's failure mode does recur, on the
> one tool with no parameter struct for `deny_unknown_fields` to attach to:
> `list_environments{environment: "node-v20.18.0"}` returns all sixteen
> (§38.5). The `deny_unknown_fields` message is as good as this says, and
> §38.10 adds where it is delivered — as `isError: true` with no error code,
> rather than as the protocol error an invalid argument is.

* **An unknown environment is a clean refusal, everywhere.** `search_man`,
  `get_man_section`, `lookup_flag`, `get_see_also` and `reindex_man_pages`
  all return `-32602 no environment named no-such-env`. §19's failure mode
  does not recur here.
* **`deny_unknown_fields` works and the error names the alternatives**, which
  is better than most of this surface's prose.
* **`register_environment`'s validation is good**: an empty `roots`, a
  missing directory and a file where a directory was expected are three
  distinct, specific refusals.
* **The resource path keeps `invalid_params` and `resource_not_found`
  apart**, exactly as §11.2 and the `bad_query` comment intend:
  `?maxchars=99` and `?max_chars=abc` name the offending parameter and the
  one that is taken, `man://index/stats?x=1` says it takes none, and
  `http://example.invalid/tar` is a resource that does not exist rather than
  a parameter spelled wrong.
* **`search_man` echoes the `limit` it applied**, so the ceiling is
  discoverable from one response. It is the only bound on the surface that
  is.
* **An empty or whitespace query is refused** with "the query has no
  searchable terms".

### 26.13 Suspected and not verified

> **§38 settles three of these.** `lookup_flag{flag: ""}` is confirmed as
> behaviour, and §38.9 adds the case that makes it matter: `near` is empty by
> construction for any flag of two bare characters or fewer, so `-f` on a page
> documenting 3,099 flags gives the same answer. The dangling `extends` does
> not reproduce on a real host — sixteen environments on the live index, all
> resolving — and reproduces at once on a scratch index, which is the
> manpath-reading cause guessed at here, so it can close (§38.14). The
> `chunk_uri` round trip is checked as a property in §38.14: 300 hits' URIs
> and 649 URIs printed by page resources, all readable.


* **The cost of `force`.** `ReindexParams.force` tells a caller "on this host
  a forced pass is a quarter of an hour against seconds". §10.5 puts the full
  walk at an hour. Both numbers are this project's; they disagree by about
  4×, and the caller-facing one is the smaller. I did not time either — a
  forced pass over the live index is the thing I was told not to run — so
  this is a documented inconsistency rather than a measurement, and which
  number is right is open.
* **`#` in a heading.** Three chunks have one (`COMPATIBILITY WITH PKCS#7
  FORMAT`). The server does not split on `#`, so it should pass through, but
  a client that normalises URIs would strip it as a fragment before the
  server saw it. I could not produce a search hit on that heading to test the
  round trip, and I did not test a URI-normalising client.
* **`chunk_uri` is per heading, not per chunk.** 159 `(page, heading)` pairs
  hold more than one chunk, 358 chunks in all — `zshall(1) DESCRIPTION` has
  11, all sharing `man://1/zshall/DESCRIPTION`. The field name and its
  description ("the chunk this hit came from") are wrong for 0.3% of chunks,
  and §5.3.1 caps a page at two chunks per response so a collision within one
  response is rarer still. I never observed one. Noted, not ranked.
* **`lookup_flag{flag: ""}`** returns `page_found: true, exact: [], near: []`
  rather than refusing. It should be `invalid_params`, but I could not
  construct a case where a caller reaches it by accident rather than by
  probing.
* **A dangling `extends`.** On my scratch index, `list_environments` returned
  an environment with `extends: "system"` while no environment named `system`
  was in the list it had just returned. This came out of manpath discovery
  reading my shell environment, so I cannot say whether it occurs on a real
  host, and I did not check the live index's 16 environments for it.

### 26.14 What this says about where the defects were

§24.4 concluded that the three resource defects survived four rounds of audit
because every instrument pointed at the answer and nothing was looking at the
catalogue, the parameter grammar or the metadata. That holds here, with one
addition: the defects cluster where the *tests* are, inversely.

`tests/server.rs` has 24 tests and they are good ones — they caught §11.2's
whole family and they assert on the published surface rather than on the
server's own types. Four of the 24 touch the environment tools, and three of
those four are about `register_environment`, the one environment tool with a
real guard. `forget_environment` has two assertions, both on a registered
tree: `forgotten: true`, then `false` when it is forgotten again. §26.1 is
directly behind them, in the case nobody wrote down.

The same inversion holds for the bounds, and one test shows the mechanism
precisely. `a_section_body_is_bounded_and_says_so` checks the floor, checks
that truncation is reported, checks the cut lands on a word, and then checks
that five headings do not buy five budgets — by summing
`section["body"].chars().count()` across the response. That is the right
assertion for the claim it is making, and it is the reason §26.4 went unseen:
the test measures the bytes the budget governs, which is the half the budget
is honest about. `available_headings` and `see_also` sit in the same response
object and no test has ever measured them. `lookup_flag`, which has no bound
at all, has no bound test either.

And §26.9 sits in the one place nothing could have caught it from inside: the
server generates a URI and the server consumes a URI, and no test ever fed
the output of the first to the second on a heading that was not `EXIT
STATUS`.

That last one is the cheap generalisation available here, and it is the same
shape as §24's: a round trip the server advertises should be tested as a
round trip. Take the `chunk_uri` of every hit a labelled-set query produces
and read it; take every URI a page resource prints in its `## Headings` list
and read it. That is a property, not three instances, and it is one loop over
material the project already has.

## 27. The round trip that could not be kept

§26.2 found the server making two promises that cannot both hold. One
paragraph of its own instructions says a search hit's `chunk_uri` "stays
valid" and reads back "that exact section". Another says a registered tree
means `node(1)` from a container "is never confused with `node(1)` here". A
URI carries no environment, so a hit from a registered tree handed back a URI
that read the host's page — no error, a plausible body, the wrong machine's
manual.

This is the fix, and the interesting part is the fix that was recommended and
could not be made.

### 27.1 The defect, reproduced in the suite

The new test builds a second tree whose `DESCRIPTION` holds a string in no
other fixture, registers it as `container`, and searches that environment for
it. Run against the unfixed server, the response is:

```
search_man{query: "CONTAINERONLYMARKER", environment: "container"}
  -> hits: [ { page_name: "tar", heading: "DESCRIPTION",
               chunk_uri: "man://1/tar/DESCRIPTION",
               snippet: "CONTAINERONLYMARKER lives only in this tree." } ]
```

The snippet is the container's; `CONTAINERONLYMARKER` exists nowhere else.
The URI is the host's. There is nothing in the response that distinguishes
the two, which is §26.2 exactly, now captured as a failing assertion rather
than a paragraph.

### 27.2 What was done

`chunk_uri` is now `Option<String>` and is **null whenever `environment` was
sent**, and `SearchOut` carries an `environment` field echoing what was
asked. The round trip is no longer offered where it cannot be kept.

The rule is deliberately blunter than it could be. A caller naming an
environment that the default resolution order would have reached anyway gets
no URI either, which loses a URI that would in fact have been correct. The
alternative is to compare the named environment against whatever `None`
resolves to and offer the URI when they agree — but then the field's presence
depends on a coincidence between an argument and the host's configuration,
and a contract that holds by coincidence is not one. §26.2's own phrasing is
the test: a URI that is right by accident is not a promise.

The echoed `environment` is §26.8's argument for the one tool this change
touches. §26.8 is about `build`'s argument reaching a variable that actually
changes the text: two environments hold different prose for the same
`(name, section)`, so a recorded answer that does not say which manual
produced it cannot be checked later. It is echoed rather than resolved — the
caller's argument back, not a claim about which of the host's own trees
answered when the argument was absent, which the retrievers do not report.
The other three tools still say nothing, and that half of §26.8 is open.

The server's own instructions said "Every search hit carries a
`chunk_uri`", which is now false, and recommended keeping the URI without
saying when it is safe to. §26.2's defect was found *in that paragraph*, by
reading it against the one three paragraphs below about `node(1)` from a
container, so leaving it unchanged while changing the code would have left
the contradiction in the only place a client actually reads. It now says a
hit carries a URI when the search named no environment, and that a confined
search gets none rather than one that reads the host's page.

### 27.3 The better fix is not available, and the grammar says why

§26.2 recommended a second, better fix: put the environment in the *path*,
`man://container/1/tar/OPTIONS`, on §24.2's argument that being *in* the URI
is what separates a legitimate parameter from one that belongs beside it.
§7 refused `environment` as an argument and never considered it as a segment.
The reasoning is sound and the conclusion does not survive contact with the
parser.

The grammar is `man://{section}/{name}` and `man://{section}/{name}/{heading}`,
read with `splitn(3, '/')`. An environment-first form would be
`man://{env}/{section}/{name}` — also three segments. Deciding between them
means asking whether the first segment is a section, and `SectionFilter`'s
`FromStr` cannot be asked:

```rust
if !trimmed.is_empty() && trimmed.chars().all(|c| c.is_ascii_digit()) {
    return Ok(Self::Group(trimmed.parse()?));
}
Ok(Self::Exact(Section::new(trimmed)))
```

It never fails. Every string is a section — `3pm` and `n` are real ones, so it
has to be permissive. `man://container/1/tar` therefore parses today as
section `container`, page `1`, heading `tar`, and parses *successfully*. The
two forms are not ambiguous in the sense of being hard to tell apart; they are
indistinguishable.

Any disambiguation would have to come from outside the string — try it as a
section, and if the index holds no such section try it as an environment —
which makes the meaning of a written-down URI depend on what is registered at
the moment it is read. That is the one property §7 refused to give up, so the
better fix is not a small change to the grammar; it is a different grammar,
and it would change every URI already written down. Worth doing on purpose if
it is ever done, and not as a side effect of this.

### 27.4 What this leaves

* §26.8's other half: `get_man_section`, `lookup_flag` and `get_see_also`
  still do not say which manual or which build answered.
* A caller that wants a durable reference *into* a registered tree still has
  none. The tools take the name, so the pages are reachable; nothing is
  writable-down. Whether that matters depends on whether anyone keeps notes
  about a container's manual, which nothing here measures.
* The test is a single pair of trees. It proves the promise is withdrawn and
  that the default path still keeps it, including a real read of the URI it
  returns, because a fix that quietly stopped offering URIs at all would pass
  the first half alone. It does not prove anything about three or more
  environments, which nothing in the suite exercises.

Verifying this across the three build configurations turned up something
unrelated and worth writing down. ~~The suite runs 277 tests with both models
present and **277 with the reranker absent** — the two numbers are equal, so
no test in the workspace exercises the cross-encoder.~~ **The counts in that
sentence were wrong: it is 277 with the reranker absent and 278 with it
present.** The error was arithmetic — fifteen `test result` lines summed by
eye, with the last one, `1 passed`, dropped. That one test is
`minilm::tests::the_squash_is_bounded_monotonic_and_centred`, the only test
behind `have_rerank_model`, so the number left out of the sum was the only
evidence against the inference the sum was used to draw. §29.6 records the
correction and the method failure, which is that the other two figures came
from `awk` and this one from my head, and a table of three numbers that look
alike invites equal trust in all three.

The conclusion survives in sharper form, which is why the paragraph stays.
That test asserts `sigmoid` is bounded, monotonic and centred over 401 steps;
it loads no weights, builds no model and touches nothing in the forward pass,
and `MiniLmCrossEncoder` is constructed only in `eval.rs`, `keyaudit.rs` and
the factory in `manpage-embed/src/lib.rs`, never in a test. So **no test
exercises the cross-encoder's inference**, which is what §25's twelve rows
rest on. That is defensible while `NoReranking` is the default (§25) and the
code is behind `have_rerank_model`: it is not shipped, so it is not shipping
untested. It does mean the §25 numbers rest entirely on a measurement harness
with nothing checking the harness, which is the shape of error the answer-key
audit already caught once.

## 28. Two numbers the project had been asserting and not measuring

§26.13 listed the cost of `force` as suspected and not verified, because
timing it meant a pass over the live index. §26.1 established that
`forget_environment`'s note and description are both wrong for a *discovered*
manual and declined to rewrite them, because the case the tool now accepts —
a registered tree — had never been measured either. Both are measured here.

Everything below is build `b3165162a284` (`b316516`, main's tip), release,
`--no-default-features --features manpage-embed/metal`, on a checkout with no ONNX
weights, so `cfg(have_onnx_model)` is off and nothing is embedded:
`man://index/stats` reports `embedding_model: null` and `semantic_recall:
null` throughout. **Every figure in §28.1 therefore excludes embedding.** A
build with weights embeds every chunk it writes and is slower by whatever that
costs; §3.7.8 and §3.7.12 both put a re-embed of this corpus at two hours, and
that term would dominate every number below. The live index was neither
written to nor reindexed; all three passes went into a scratch directory under
`/tmp`.

### 28.1 The methodological error first, because it nearly went in as the answer

The first run built 8,679 pages in 27.4 seconds, and I had it half-written up
as the host's cold build before the page count stopped me: the live index has
16,292. `MANPATH` is exported in the shell that spawned the server — set to
four Xcode roots and nothing else — and `manpage_parser::discover` prefers
`$MANPATH` over the `manpath` command, `discover.rs:48` before `discover.rs:50`.
So the server walked 3 roots and built half a corpus, and `list_environments`
showed 2 environments where the real host has 16. Nothing about the response
said so. `duration_ms` was honest about the pass it had actually run.

What caught it was comparing a count against a count I already had, which is
the only reason to carry the corpus totals around in the first place. What did
*not* catch it was reading the code: I had read `discover.rs` earlier in the
same session, for a different question, and the precedence was right there.

Redone with `MANPATH` set verbatim to the output of `env -u MANPATH manpath`
— 19 roots, written to the result file with the timings so the scope of the
measurement is recorded next to it. §10.5 says "this host's twenty roots";
it is nineteen today.

That run reproduces the live corpus exactly: **16,292 pages, 114,814 chunks,
79,996 flag entries, 101,341 claims, 31,720 see-also edges, 16 environments**,
the same counts the live index carries. Same host, same roots, the same
numbers out — so what follows is the live index's own cost with the embedding
term removed, not an analogue of it.

### 28.2 What a forced reindex actually costs: about a minute

One server process, one index directory, four `reindex_man_pages` calls in
order. `duration_ms` is the server's own measurement; the wall column is the
client's, around the whole call.

| pass | report | wall | `duration_ms` |
| --- | --- | --- | --- |
| cold, into an empty directory | `indexed: 16292` | 56.8 s | 56,757 |
| incremental, same roots, nothing changed | `skipped: 16292` | 4.8 s | 4,821 |
| forced | `updated: 16292` | 61.5 s | 61,482 |
| forced again | `updated: 16292` | 121.5 s | 121,472 |
| forced a third time (sampled, §28.3) | `updated: 16292` | 91.8 s | 91,755 |
| incremental, after all of that | `skipped: 16292` | 7.3 s | 7,267 |

`pages`, `chunks`, `flag_entries`, `claims` and `see_also_edges` are identical
after every one of those passes. A forced pass is idempotent in what it
produces and not in what it costs.

**Neither documented number is right, and the project already held the right
one.** `ReindexParams.force` says "on this host a forced pass is a quarter of
an hour against seconds". The "seconds" half is right — 4.8 s on a fresh
index, 7.3 s on a grown one. The quarter of an hour is 15× the first forced
pass and still 7× the slowest of the three. §10.5's "an hour" is 63× the
cold build. And §3.7.8, at `DESIGN.md:992`, records a **lexical-only rebuild
at "65 seconds against two hours for the embeddings"** — which is the
measurement, recorded long before either caller-facing sentence was written
and never carried forward into it.

The agreement with that 65 seconds is in order of magnitude rather than exact,
and the reason is worth stating: §3.7.8's lexical corpus was 266,659
documents, where this one is 114,814 chunks plus 79,996 entry documents —
§3.7.13 removed a seventh of the corpus as a second copy of the rest after
§3.7.8 was written. Two different corpora, one minute each.

So the two wrong sentences were both written against the *embedding* figure
rather than the lexical one, in opposite directions and with different
arithmetic errors. The honest conclusion is that **one number cannot be right
for both builds**, which is §20's lesson in a new place: the cost a caller is
told depends on what the process it is talking to was built with, and the
process knows. `man://index/stats` already reports `embedding_model`, so the
server can tell which it is; the doc string cannot.

What the doc string should say, in the register of the one it replaces:

```text
/// Re-read and re-embed everything, rather than skipping files whose
/// fingerprint and claims are unchanged. Slow by design, and how slow
/// depends on this build: without the embedding model a forced pass over
/// this host's 16,292 pages is about a minute against five seconds
/// (DESIGN.md §28.2), and with it the re-embed dominates — §3.7.12 puts
/// that at two hours. `man://index/stats` says which build this is.
```

And the comment inside `forget_environment` that cites the hour — "only a
forced pass rebuilds them, which §10.5 puts at an hour on this host" — should
cite §28.2's minute instead. For a *registered* tree that sentence is wrong
twice over, for the reason §28.4 gives: no forced pass rebuilds anything
there.

Two further things the table says and the prose did not:

- **A repeated forced pass is not free and not constant.** 61.5 s, then
  121.5 s, then 91.8 s. Three points, non-monotone, so there is no trend here
  to claim — but the first forced pass on a fresh index was the cheapest of
  the three by a factor of two, and nothing in the corpus changed between
  them. I did not find the cause and am not going to guess at one.
- **The index grows on a forced pass.** Measured only across the third one:
  390,676 KB before, 502,660 KB after, 505,112 KB after the incremental that
  followed. 112 MB — 29% — added by a pass that changed no page, no chunk and
  no claim. Whether the earlier two passes grew it the same way I did not
  measure, so the single observation is all this is.

### 28.3 Where the minute goes: the lexical index, then sqlite, then parsing

`/usr/bin/sample`, 45 seconds at 10 ms, over the third forced pass (91.8 s),
attributing each sample's self time to the nearest owning subsystem on its
stack. 5,693 busy samples — about 56.9 thread-seconds inside a 45-second wall
window, so the pass runs at roughly 1.3 cores.

| | share of busy samples |
| --- | --- |
| tantivy, the lexical index | 45.0% |
| sqlite, the prose store | 32.0% |
| parsing — `manpage_parser` / `libmandoc` | 22.3% |
| blake3, the content hash | 0.4% |
| `manpage_index`'s own glue | 0.3% |

The shape matters as much as the split. The pass is one orchestrating thread —
the blocking task holding `ManIndex::reindex` — which was non-idle in 3,324 of
its 3,327 samples, and *on that thread* the division is sqlite 55% against
parsing 44%, with tantivy at 0.3%. tantivy's work is elsewhere: eight
`thrd-tantivy-indexing` threads and a `merge_thread_0` running concurrently,
2,563 samples between them.

So **the answer to "parsing or the lexical index" is neither, taken alone.**
The lexical index is the largest single share of CPU but it is off the
critical path, done by threads the call does not wait on one at a time.
sqlite is the smaller share and it *is* the critical path: it is the majority
of the one thread that has to finish before the call returns. Parsing is the
smallest of the three at 22%, which refutes the assumption I started with —
that a pass over 16,292 roff files would be parse-bound.

Two limits on that, stated rather than smoothed: a 45-second window over a
92-second pass sees the middle and not the commit-heavy tail, so sqlite's
share is if anything understated; and `sample`'s attribution is by nearest
owning frame, which charges a blocking `pwrite` inside sqlite to sqlite rather
than to the disk. It is a profile and not an accounting.

### 28.4 Forgetting a registered tree: the two halves of the sentence are swapped

A scratch index of my own, built by the released binary over stdio.
`MANPATH` points at a one-page host tree (`gzip.1`); a second one-page tree
holding only `widgetctl.1` is registered as `container`. The guest page's
words — "frobnicate", "widgets", "appliance" — appear nowhere in the host
tree, so a hit on them cannot be the host's manual answering by accident. The
build reports `indexed: 2`; stats reports 2 pages, 7 chunks, 3 environments.

Five questions, asked identically at every stage, and the responses as
recorded:

| | before forget | after forget | after incremental | after forced |
| --- | --- | --- | --- | --- |
| `search_man{frobnicate widgets appliance}` | ok, **0 hits** | ok, 0 hits | ok, 0 hits | ok, 0 hits |
| same, `environment: "container"` | ok, **2 hits**, both `widgetctl` | **`-32602 no environment named container`** | `-32602` | `-32602` |
| `get_man_section{widgetctl}` | `page_found: false` | `page_found: false` | `page_found: false` | `page_found: false` |
| same, `environment: "container"` | `page_found: true` | `-32602` | `-32602` | `-32602` |
| `lookup_flag{widgetctl, --frobnicate}` | `page_found: false` | `page_found: false` | `page_found: false` | `page_found: false` |
| `man://index/stats` | 2 pages, 7 chunks, 3 envs | **2 pages, 7 chunks**, 2 envs | **1 page, 3 chunks**, 2 envs | 1 page, 3 chunks, 2 envs |

The reindex reports along that row: incremental `{skipped: 1, removed: 1,
dropped: 1, indexed: 0, updated: 0}`, then forced `{updated: 1, dropped: 0,
removed: 0}`.

Read the first column first, because it is the thing neither sentence accounts
for. **Before the forget, a registered tree's pages were reachable only by
naming the environment.** A default search does not see them, `get_man_section`
with no `environment` does not resolve them, and `lookup_flag` does not either.
That is the design working — a registered tree `extends` nothing (§10.5), so
`host` never claims its pages — but it means the environment name is the whole
of their reachability, and the tool is about to delete the name.

So:

- **"Its pages stay indexed until the next reindex" is true.** `man://index/stats`
  reports 2 pages and 7 chunks immediately after the forget, unchanged.
- **"…which is when they stop being reachable" is false.** They stop being
  reachable at the moment of the call. Every route to them named the
  environment, and the environment is gone: `-32602 no environment named
  container`, on the same requests that returned two hits a moment earlier.
- **And the reindex does the other thing.** The next incremental pass is when
  they stop being *indexed*: `dropped: 1`, stats down to 1 page and 3 chunks.
  The sentence has reachability and indexedness the wrong way round.

The mechanism, for the record. `MetaStore::forget_environment` deletes the
`environments` row and nothing else (`meta.rs:652`); claims, pages and chunks
survive it, which is why stats does not move. A reindex then walks the
discovered manpath plus every **registered** environment's roots
(`lib.rs:507`), so the forgotten tree's roots are not in scope; its `files`
rows are taken as gone, the page is left held by no file, and
`sweep_unheld_pages` deletes it (`meta.rs:847`). That also explains the one
field in the report that is mislabelled: `ReindexOut.removed` is documented as
"Files that are no longer on disk", and this file is on disk — it was merely
out of scope. One pass, one page, so the mislabel is visible here in a way it
would not be on the host.

**`force` has no restorative role here**, which is the sharpest difference
from §26.1. In the discovered case a forced pass was the only way back, and
that is what made the missing guard cost an hour. In the registered case the
forced pass found nothing left to do — `dropped: 0, removed: 0` — because the
incremental pass had already dropped the page. What *does* bring it back:
re-register the same roots and run an ordinary incremental pass. Measured as a
control, `register_environment` then `reindex_man_pages{}` → `{indexed: 1,
skipped: 1}`, stats back to 2 pages and 7 chunks, and both the search and the
section resolve again under `environment: "container"`. 973 ms on this
two-page index; on the real host that is §28.2's 4.8-second incremental, not a
minute and certainly not an hour.

One more probe, in a separate run, because it bears on §26.2 from the other
side: the page resource and both `chunk_uri`s the hits carried
(`man://1/widgetctl/NAME`, `man://1/widgetctl/OPTIONS`) returned `-32002 no
such manual resource` **before** the forget as well as after. The resource
path is host-only, so a registered tree's pages were never reachable by URI at
all. The forget changes nothing there, and §26.2's finding — that a
`chunk_uri` from a registered environment reads the host's page — has this as
its other half: when the host has no such page, it reads nothing.

That probe is not reproducible on today's main, and the reason is the fix.
§27 landed while this was being written: `chunk_uri` is now `Option<String>`
and null whenever `environment` was sent, so a confined search hands back no
URI for the probe to read. The observation above was made on build
`b3165162a284`, which predates it. What it adds to §27 is a second argument
for the same decision from a case §27 does not use: §26.2's complaint was that
such a URI reads the *wrong* page, and this is the other outcome — the host
has no page of that name, so the URI reads nothing and says `-32002`. Two
different wrong answers from one missing field, which is what withdrawing the
URI disposes of.

### 28.5 The two sentences, to be pasted

The note the tool returns on success. Current:
`"forgotten; its pages stay indexed until the next reindex"`. It should be:

```text
forgotten; nothing resolves that name any more, so its pages are already
unreachable, and the next reindex is when they leave the index
```

The tool's description. Current: "Forget a registered manual tree. Its pages
stay indexed until the next reindex, which is when they stop being
reachable." It should be:

```text
Forget a registered manual tree. The name stops resolving at once, and
naming the environment was the only way to reach its pages, so they are
unreachable from this call onwards; the next reindex is when they leave the
index. Re-registering the same roots and reindexing brings them back.
```

The doc comment on `ForgetOut.note` carries the same error a third time —
"Pages the forgotten environment claimed stay indexed until the next reindex,
which is what this says" — and should say what the note now says: unreachable
at once, out of the index at the next reindex (§28.4).

No source file is touched on this branch; those three edits, the `force` doc
string in §28.2 and the hour citation in `forget_environment`'s comment are
left to be made where the source is being changed.

### 28.6 Left standing, deliberately

Three places in DESIGN.md now read wrong and are not rewritten here, because
this document records corrections forward rather than editing its own history:

- **`DESIGN.md:1480`**, §3.7.14: "costs seconds rather than the hour a
  rebuild does". The seconds are right; the hour is a minute (§28.2).
- **`DESIGN.md:2734`**, §10.5: "an hour spent proving that nothing on this
  host's twenty roots moved". A minute, and nineteen roots. The *argument* —
  that `reindex_man_pages` needs an `environment` because a registration
  should not cost a full walk — survives the correction intact; a minute is
  still a minute a caller did not ask for.
- **§26.1**, `DESIGN.md:5761`: "On this host that is the expensive pass —
  §10.5 says an hour — so the real cost of one call … is the manual, for an
  hour." The finding stands and the price does not: a minute, and only for a
  discovered manual, since §28.4 shows `force` restores nothing registered.

### 28.7 What this did not settle

- **The cost with weights on disk.** Every number in §28.2 and §28.3 excludes
  embedding, and the one measurement the project has for that term is §3.7.8's
  and §3.7.12's two hours, made on a different corpus before §3.7.13 removed a
  seventh of it. Nobody has timed a forced pass on a build that embeds, and
  that is the pass a shipped server actually runs. Until someone does, the
  honest caller-facing sentence has to name both cases, which is what §28.2
  proposes.
- **Why the second forced pass took twice the first.** Three samples,
  non-monotone, cause unknown.
- **Whether the 112 MB a forced pass added is recovered.** I measured the
  index directory across one forced pass and one incremental, and never
  checked whether it settles, compacts, or grows without bound under repeated
  forcing.
- **The registered-tree measurement is a two-page index.** The reachability
  findings in §28.4 are structural and do not depend on size, but
  `removed: 1`, `dropped: 1` and the 973 ms are a two-page index's numbers and
  nothing else. A registered tree with thousands of pages shares a content
  fold with the host (§3.4), and I did not test a page the host *also* has,
  where `forget_environment`'s own table entry in §10.5 — "pages shared with
  another environment stay" — is the claim that would be under test.

## 29. The URI that was readable and not injective

§7 says a resource URI is "the thing an agent writes down and comes back
to", and the server's own instructions say a search hit's `chunk_uri` reads
back "that exact section" and "stays valid". §26.9 found that the server was
emitting URIs it then refused to read, which is the narrowest possible
failure of that promise: not a URI that resolves to the wrong thing, a URI
that resolves to nothing, built by the same process that would not take it.

### 29.1 Re-measured, and §26.9's number is right by accident

§26.9 counted 961 chunks with a literal `_` in the heading and 189 with a
`?`, "so about 1,150 of 114,814 chunks — 1.0%". The totals hold — 114,814
chunks, and 961 and 189 exactly — but the arithmetic that produced 1,150 is
an addition, and three chunks carry both characters, so the union of those
two sets is 1,147. The figure 1,150 is nevertheless the right one, because
two more characters collide and §26.9 did not count them. `#` is the URI
fragment delimiter, and three chunks carry one: `pcre2pattern(3)`'s `UTS#18
EXTENDED CHARACTER CLASSES`, and `PKCS#5 V1.5 AND PKCS#12 ALGORITHMS` and
`COMPATIBILITY WITH PKCS#7 FORMAT` in the `1ssl` pages. `%` is the escape
character any fix has to spend, and one chunk carries one —
`NetAddr::IP::InetBase(3pm)`'s `%EXPORT_TAGS`, which is also in the `_` set.
1,147 plus the three `#` headings is 1,150, or 1,016 of 6,693 distinct
headings. An overcount of three cancelled against an undercount of three.
Worth saying out loud, because the number was right and the reasoning behind
it was not, and the two are not the same thing to trust next time.

And a fifth character, which I counted as harmless and was wrong about. `/`
is in 309 chunks' headings — `EXAMPLES/USAGE`, and `zshmodules(1)`'s
`THE ZSH/STAT MODULE` and its 36 siblings — and it does round-trip untouched,
because the parser reads the path with `splitn(3, '/')` and everything after
the page name is the heading however many slashes it holds. I left it raw on
exactly that argument, wrote the argument down, and §29.4 records what took
it apart, which was this change's own instrument about a minute after it
first ran on a real tree.
With `/` escaped the colliding set is **1,446 chunks of 114,814 — 1.26%** —
and 1,142 of 6,693 distinct headings.

Nothing else needs care. `headings::squash` collapses whitespace runs, trims
the ends and strips trailing `:.,;`, so no stored heading has a double space,
an edge space or a trailing punctuation mark for the encoding to be careful
with.

One refinement of what the defect could do. §26.9 says a heading with a
literal underscore "encodes to a URI that decodes to a different heading",
and it does — but the different heading is never a *real* one. For a URI to
come back as the wrong existing section, one page would have to carry two
headings differing only in `_` against a space, `EXPORT_OK` beside
`EXPORT OK`, and **no page in the index does**: of 16,292 pages, zero carry
a pair the old scheme conflates. So the failure was always a refusal and
never a plausible-looking answer, which is much the better of the two and is
not something §26.9 could have known without checking. §29.4's run against
the unfixed server says the same from the other side: 1,670 refusals and
zero wrong sections.

And one collision in a segment nobody was looking at. Of 15,746 distinct page
names, **11 carry a space** — `Keychain Circle Notification(8)`, `Script
Menu(8)`, and nine Metal Performance Shaders protocol pages called things
like `MPSCNNConvolutionDataSource -p(3)`. The server emitted
`man://8/Keychain Circle Notification/DESCRIPTION`, which this server reads
back perfectly, because its parser splits on `/` and never looks at the rest,
and which is not a URI. That is why the round trip §26.14 asked for would not
have found it on its own, and it is the reason the instrument below asserts
two separate things about every URI the server emits: that it reads back, and
that it is a URI.

### 29.2 The fix is one codec, and the readable scheme can be injective

§26.9 proposed encoding only the characters that collide — `_` and `?` —
rather than percent-encoding the whole heading, to keep the readability the
comment in `resources.rs` was protecting, and said it "costs one line". The
proposal is right and the costing is not, in a way that matters: escaping
`_` and `?` alone is still not injective. If `_` becomes `%5F` and `%` is
left to stand for itself, then the heading `A_B` and the heading `A%5FB` both
encode to the segment `A%5FB`, and nothing can tell the decoder which it is
holding. The escape character has to be escaped too, which is the third rule
and not the second, and a heading carrying a `%` is what makes it concrete
rather than theoretical: `NetAddr::IP::InetBase(3pm)`'s `%EXPORT_TAGS`.

So the scheme is the one §26.9 wanted, with the missing third rule and two
more for the characters that delimit something — space to `_`, and `_`, `%`,
`?`, `#`, `/` percent-escaped. `EXIT_STATUS` still reads as it always did,
`EXPORT_OK` is `EXPORT%5FOK`, `FURTHER QUESTIONS?` is
`FURTHER_QUESTIONS%3F`, and `EXAMPLES/USAGE` is `EXAMPLES%2FUSAGE`. The
readability §26.9 was defending is worth defending: 30,816 chunks have a
space in the heading and every one of them stays legible, where percent-
encoding the whole segment would have spent `%20` on all of them to solve a
problem 1,446 of them have.

The name segment is encoded by a different rule, and the reason is a
measurement rather than a taste. 6,497 distinct page names carry a literal
`_` and 11 carry a space. Reading `_` as a space in a name would therefore
escape 6,497 names to buy readability in 11, which is the trade backwards.
So in a name a space is `%20`, a `_` stands for itself, and the eleven names
that need escaping are the ones that get it.

The more important half of the fix is not the scheme at all. The encoding had
**three** independent spellings, not the two §26.9 named: `manpage-index` built
`chunk_uri`, `manpage-mcp-server` printed the `## Headings` list and parsed the
URI back, and `manpage_parser::ManSectionChunk::uri` — the method whose doc
comment calls itself "canonical" — spelled a third copy that only an example
ever called. A scheme with three authors has no authority. Every site that
writes a URI segment or reads one now calls `manpage_parser::uri` and spells
nothing itself; it is in `manpage-parser` because that is the crate the other two
depend on, and because the method already calling itself canonical lives
there. This is the same fix §11.2 made for a bound a layer advertised
and did not enforce, and the same one `resources.rs`'s own mime constants
made for a type declared in one place and delivered from another: the thing
that has to agree gets named once.

### 29.3 The error keeps its code and loses its silence

§26.9's other complaint was the error: `resource_not_found` for a URI the
server had itself emitted, which invites the caller to go looking for a page
that is not the problem, and §11.2 argued against exactly that elsewhere.

The code is kept. §26.9's objection is about where the URI came from, and the
answer to that is to stop emitting URIs that do not resolve, which the codec
does; once no such URI exists, the code is simply correct — the resource
named does not exist. A distinct code for "a URI I could not have meant"
would be a way of apologising for the defect instead of fixing it, and it
would have to be reported to callers that never saw one.

What was actually missing is the only thing §11.2 ever asked an error for,
which is that it say which half is wrong. One message served both "this host
has no such page" and "this page has no such section", so a caller could not
tell a manual it had not installed from a heading it had misspelled. They are
two messages now, and the second lists the sections the page does have, in
their encoded form, because the caller is holding a URI and the encoded form
is the thing it can paste:

```
resources/read man://1/awkward/EXPORT_OK
  -> ERR -32002: man://1/awkward/EXPORT_OK: awkward(1) has no such section;
     it has NAME, DESCRIPTION, EXPORT%5FOK, FURTHER_QUESTIONS%3F,
     UTS%2318_EXTENDED_CHARACTER_CLASSES, %25EXPORT%5FTAGS, EXAMPLES/USAGE,
     100%25_COMPLETE
```

The list is capped at sixteen and says how many it left out, because a page
can have a hundred headings and this is an error message, not a catalogue.

That is also the whole migration path, and it is needed, because this change
breaks URIs. A URI written down under the old scheme for any of the 1,016
distinct headings carrying a `_`, `?`, `#` or `%` now decodes to a heading
that does not exist, and nothing in this protocol versions a URI. The 139
that carry a `/` are the exception and keep working, because the decoder
leaves a raw `/` alone and `splitn(3, '/')` hands it the whole tail; the
server simply stops *emitting* that spelling.

The alternative was a decoder that falls
back to the raw segment when the decoded heading misses, which would have
kept `.../EXPORT_OK` working. It is rejected on §27.3's own ground: the
meaning of a written-down URI would then depend on what the index happened to
hold when it was read, and that is the single property §7 refused to give up
and that §27.3 refused a better fix in order to keep. A URI that is right by
coincidence is not a promise, and one whose meaning is decided by the corpus
is worse than one that fails and says what to write.

### 29.4 §26.14's instrument, and the half of it that cannot be a test

§26.14 proposed the cheap generalisation: a round trip the server advertises
should be tested as a round trip, over material the project already has —
every labelled-set hit's `chunk_uri` read back, and every URI a page resource
prints read back. "That is a property, not three instances."

It is now in two places: two loops at the end of `tests/server.rs`, which run
hermetically on every `cargo test`, and `examples/roundtrip.rs`, which runs
the same two loops over a real manual tree when somebody asks it to. The test
first.

The fixture is a page carrying one section per collision class — each heading
taken from the live index rather than invented, each body marked with a string
that occurs nowhere else — plus a second page whose *name* carries a space.
One loop searches for each marker and reads the hit's own `chunk_uri`; the
other reads the page resource and reads every URI it printed. Both assert two
things about each URI: that it comes back as the section it names, and that it
contains no character the grammar spends elsewhere. The second assertion is
what the spaced page name needed, and it is the general form of the lesson — a
URI that reads back through the server that wrote it has only proved that the
two halves agree, not that either is right.

The test does **not** use the codec to work out what it expects. §26.9 exists
because the only thing that had ever checked the two ends against each other
was that the same hand wrote both, and a test that encoded the fixture's
headings with the server's own encoder would reproduce that exactly: it would
agree with the server however wrong both were. The headings and their markers
are written out literally, from the fixture.

The labelled-set half of §26.14's proposal cannot be a test, and is an
example instead. `tests/server.rs` says in its first paragraph why its index
is a two-page fixture: a test that needed a real corpus would pass on this
machine and fail on a clean one, which is the same argument that keeps the
embedding model out. The labelled set is answered by whatever manual the host
carries, so it belongs where `eval` belongs. `manpage-mcp-server`'s new
`examples/roundtrip.rs` takes manual roots, builds a scratch index, serves it
over the real protocol and reads back every URI the server emits. Its probe
queries come from an independent `manpage-parser` pass over the same files rather
than from the index, and the page URIs it reads are hit URIs with the last
segment removed, so the example spells no part of the encoding anywhere — a
round trip checked against the encoder that wrote it proves only that two
halves agree, which is how §26.9 survived four audits.

Run over `/usr/share/man` it parses 2,796 pages, finds 893 headings carrying
a character the grammar spends elsewhere, indexes 2,529 pages, then asks 112
labelled and paraphrase intents as written and one
`search_man{query: H, headings: [H]}` per colliding heading — which is the
exact shape §26.9 used to reproduce the defect. 1,005 searches, 1,567 hit
URIs read, and the page resource of each of the 328 pages touched plus all
4,999 URIs those pages print:

| | unfixed | this change |
| --- | --- | --- |
| not a URI | 13 | 0 |
| more segments than the template has | 235 | 0 |
| the server will not read what it wrote | 1,670 | 0 |
| reads, and returns another section | 0 | 0 |
| **total** | **1,918** | **0** |

The ratio of refusals to URIs read is a property of the probe and not of
ordinary traffic — the probes are aimed at exactly the colliding headings;
§29.1's 1.26% is the figure for a caller that is not hunting. What the probe
buys is reproduction at a scale a fixture cannot reach: most of the refusals
are `postconf(5)`'s, whose headings are parameter names with their defaults
in them (`MULTI_INSTANCE_DIRECTORIES_(DEFAULT:_EMPTY)`), and nobody would
have invented that shape.

**And the middle row is why the instrument was worth building.** It is not
§26.9. §29.1 records that I measured `/`, judged it harmless because
`splitn(3, '/')` reads it correctly, wrote the reasoning into the codec, and
moved on. The first real-tree run came back with ten failures that looked
like the server refusing its own page URIs — `man://1/zshall/THE_ZSH`,
`man://5/vpnd//SERVERS/<SERVER%5FID>/L2TP` — and they were not the server.
They were *the example*, which derived a page URI by dropping the last
segment of a hit URI and so mis-split every heading containing a `/`. The
bug was mine and the lesson was not: any consumer that reads one of these
URIs by segment gets a page name and a heading that are not the ones in it,
and a URI with four path segments does not match the three-segment template
this server publishes. The server splitting it correctly proved only, once
again, that the two halves agreed.

So `/` is escaped, the example counts segments as well as characters, and
`tests/server.rs` asserts the same arithmetic — a `man://` URI has at most
four slashes. Escaping it costs nothing on the way in, which is the detail
that settles it: a URI written down with a raw `/` still reads, because
`splitn(3, '/')` hands the decoder the whole tail and the decoder leaves a
raw `/` alone. 235 of the URIs this server emitted were the wrong shape, 296
chunks' worth of them carry no other colliding character, and no part of the
argument for leaving them survived contact with a corpus.

The codec was also run once over the whole live index, below the server: all
6,693 distinct headings and all 15,746 distinct page names encode to a valid
URI segment, decode back to themselves, and collide with nothing — and 950 of
those headings are ones the pair this replaces lost.

Neither of those two runs is a guard: one is an example somebody has to
invoke, the other was a one-off. What stands guard on every `cargo test` is
an exhaustive property one layer down, in `manpage_parser::uri`. Every string of
one, two and three characters over
`{' ', '_', '%', '?', '#', '/', 'A', '2', 'F'}` — 819 of them — round-trips,
and no two encode alike. The pair this replaces loses 235 of those 819. That
is the assertion §26.9's defect would have failed, available without a corpus
and without a server, and it is the one worth keeping, because the next
character somebody puts in a heading is not in the live index yet.

### 29.5 What this leaves

> **§38.7 confirms the finding and corrects the instance.** `EXIT STATUS` can
> be pasted into the URI it completes: `decode_heading` maps `_` to a space
> and leaves a literal space alone, so `man://1/tar/EXIT STATUS` reads. What
> breaks is a heading carrying a literal `_` — `EXPORT_OK` is offered where
> `EXPORT%5FOK` is required. Both reasons given here for leaving it have since
> expired: `lib.rs` is nobody's branch, and the codec is on main and called
> three times in `resources.rs`, once to list a page's headings *encoded* in
> the error a caller gets for pasting an unencoded one. §38.7 adds a second
> defect in the same handler: the `{heading}` completer ignores an
> already-resolved `{section}`, so three of the sixteen values offered for
> `man://1/tar/{heading}` are `tar(n)`'s and unreadable.


* **The completions still disagree, and the file is not this branch's.**
  `complete` in `manpage-mcp-server/src/lib.rs` serves the resource template's
  `{heading}` argument and `get_man_section`'s `headings` argument from the
  same list, so completing `man://{section}/{name}/{heading}` offers
  `EXIT STATUS`, with a space in it, which cannot be pasted into the URI the
  completion is for. `{name}` has it too, and offers `Script Menu`. It is a
  fourth site that disagrees about the encoding — by applying none of it —
  and it is §26.9 in the one path a client walks *before* it holds a URI to
  read. It is not fixed here because another branch owns that file; the fix
  is small now that there is a codec to call.
* **Old URIs break** for 1,016 of the 1,142 colliding headings, as §29.3
  says, and the only thing softening it is an error message. Nothing measures
  how many URIs are written down anywhere, so there is no way to say what
  that costs.
* **The round trip is still only checked one way round.** The test and the
  example both read back strings the server wrote. Neither builds a URI from
  the *published template* the way a client with a URI-template library
  would, which is the consumer the segment-count assertion stands in for.
  The stand-in is three lines of arithmetic and it caught something real; it
  is not the same as the thing.
* **Non-ASCII is handled and not needed.** The codec escapes per UTF-8 byte
  and a unit test checks that a multi-byte character reassembles. No live
  heading or page name requires it, so that line of code is exercised only
  by the test that was written for it — which is the §25.9 shape, at a size
  where it is a note rather than a risk.
* **The codec is below the cfg line**, which the three configurations
  confirm: 274 tests pass with neither model, 287 with the encoder alone and
  288 with both, against main's 264, 277 and 278. All ten added tests are
  present in all three; clippy is 0 in all three.

### 29.6 A number in §27.4, and two ways to get a configuration wrong

§27.4 reports "277 tests with both models present and **277 with the reranker
absent** — the two numbers are equal, so no test in the workspace exercises
the cross-encoder". The two numbers cannot be equal. `mod minilm` is behind
`#[cfg(have_rerank_model)]` and carries one test,
`the_squash_is_bounded_monotonic_and_centred`, which landed in #5, three
commits before §27 was written. `manpage-embed` is untouched by this change — a
zero-line diff against `3af5534` — so its lib-test count is the same on both:
20 with the encoder alone and 21 with both. Subtracting this change's ten
from §29.5's measurements, main is 277 with the encoder alone and **278** with
both.

I first attributed that to the cargo trap below, which I had just hit myself,
and the attribution was wrong. §27's author says what happened and it is
simpler. Two of the three figures were summed by `awk` over the `^test
result` lines; the third was summed by eye, and the line dropped was the last
one, `1 passed`. That line is the one test behind `have_rerank_model`. The
number left out of the sum was therefore the only piece of evidence against
the inference the sum was being used to draw.

The method failure is not arithmetic, and it is worth more than the number.
A per-configuration total is a derived figure, and two of these were derived
by a tool and one by a person, and then all three were published in a row
looking alike. A table flattens the difference between a measured value and a
remembered one, and invites equal trust in both. That is the same shape as
§29.4's `/`: measured correctly, reasoned about correctly, and still wrong
until something ran it. Two sessions, two days apart, in one document.

And §27.4's conclusion survives in a sharper and less comfortable form than
either of us first wrote. `the_squash_is_bounded_monotonic_and_centred`
asserts that `sigmoid` is bounded, monotonic and centred, over 401 steps. It
loads no weights, builds no model, and calls nothing in the forward pass;
`MiniLmCrossEncoder` itself is constructed only by `eval` and `keyaudit`,
both examples. So **no test exercises the cross-encoder's inference**, which
is what §25's twelve rows rest on. "No test exercises the cross-encoder" was
false as a statement about the test count and true as a statement about
coverage, which is the least comfortable way to be wrong: the conclusion was
right, the evidence offered for it was not, and correcting the evidence does
not relieve anybody of the conclusion.

§27 is left as written. §27.4 will be corrected in place on main once #10,
#11 and #12 have landed, so the paragraph costs one commit rather than three
rebases; it cites this subsection and this subsection cites it.

Separately, and *not* the cause of the above, the three-configuration check
turned up a trap of its own. **Symlinking a model directory into the
weightless worktree does not make `build.rs` rerun.**
`cargo::rerun-if-changed=models/…/model.onnx` names a path that does not
exist yet, so there is no fingerprint to compare against; cargo keeps the
build script fresh, replays its cached "is absent" warning, and the cfg stays
off. Nothing fails. The run looks exactly like the one you meant to do,
warning included, and that replayed warning is the only thing that says
otherwise — which is how I caught it, having run the both-models
configuration and got the encoder-only number. `cargo clean -p manpage-embed`
between configurations is the fix; the thing to check afterwards is whether
`Compiling manpage-embed` appears at all and which "is absent" warnings survive.
It belongs here for §25.9's reason: six defects have shipped from code behind
a cfg that everybody compiled and nobody tested, and this is a way to check
all three configurations while testing two of them twice.

## 30. One sentence's worth of promise, and eleven structs

§26 read the tool surface back from a client and produced fourteen findings.
Two were guards and landed in #8. §26.2 landed as §27. This is the larger of
the two tracks the rest were split into: §26.10, §26.8's attribution half
with §24.5, the bounds family §26.3 to §26.6, and the five sentences §28
measured and left to be edited where the source is.

### 30.1 One sentence at the top of the file, three structs below it

§24 is about claims the code makes in comments and does not keep in
behaviour, and most of what is fixed here is that shape. But the
concentration is sharper than "a comment and a field disagree", and it is
worth naming before the findings.

`tools.rs` opens with eleven lines of argument about why the tool types are
declared here rather than borrowed from `manpage-index`, and ends:

> Every response is bounded, and every bound says when it bit.

Three of the findings below are that one sentence. `lookup_flag` was not
bounded at all (§26.3). `get_man_section` was bounded over a minority of its
bytes (§26.4). Neither said which bound it applied (§26.5, and the resource
path had already been fixed for exactly this in §24.3). The sentence is
eleven lines above the first struct that breaks it, in the same file, and it
survived §18 to §21 and §24 — four rounds of audit — because a module header
reads as orientation rather than as a contract, and nobody was checking it.

§24.4 concluded that the resource defects survived because every instrument
pointed at the answer and nothing was looking at the catalogue, the
parameter grammar or the metadata. §26.14 added the inverse-coverage
observation: the defects cluster where the tests are not. This adds a third
and cheaper one. A file's own header is a list of claims, and it is a list
nothing tests. `a_section_body_is_bounded_and_says_so` asserts the header's
sentence about the half of the response the budget governed, which is why
§26.4 went unseen; nothing asserted it about `lookup_flag`, which had no
budget to assert about.

### 30.2 Two dead fields (§26.10)

**`score`.** One sentence. §18.3 established that `score_weight` is `0.0`,
that the number is rank-derived throughout, that comparing it between
queries is meaningless, and that a caller had already read it as a
confidence gate and been misled. It was the one field in `search_man`'s
published `outputSchema` with no description at all, beside a `build` that
spends 705 characters explaining a past incident. It now says it is
rank-derived, not a confidence, and not comparable between queries.

Nothing is tested here and nothing should be: the defect is an absent
sentence, and a test asserting that a doc comment is non-empty would pass on
any sentence at all.

**Completions' `total`.** `lib.rs` said the limit exists because "the
protocol allows a `total` beside the values, so a caller can tell a
truncated list from an exhaustive one", and then set `total =
offered.len()`. §26.10 measured `name: ""` returning `values: 50, total: 50,
hasMore: true`, from which a caller concludes a 16,292-page manual holds
fifty page names.

§26.10 argued absent beats a number that is always the length of the list
beside it, and the decision is narrower than that: **absent when the list
was cut short, present when it was not.** The protocol defines `total` as
the count of every option, so an omitted one means unknown and a present one
is a claim. The retrievers are asked for `COMPLETION_LIMIT + 1` and never
learn the size of what they did not return, so on a truncated list there is
no honest number — but on an exhaustive one the count *is* known, and
sending it is the only thing that makes an absent one mean anything. Always
absent would have left `total` as dead as it was, in the other direction.

The test builds sixty page names behind one prefix and asserts both halves.
Against the unfixed server it fails on `Some(50)`, with the two assertions
before it — fifty values, `hasMore: true` — already passing, so it is not
passing later for the wrong reason.

`total` was the whole of what this change touched in `complete`, and one
other thing there is left standing deliberately: §29.5's finding that
`complete` dispatches on the argument name alone, so `"heading" |
"headings"` serves both `get_man_section`'s argument and the resource
template's `{heading}` — and the completions a client walks before it holds
a URI therefore offer `EXIT STATUS` and `Script Menu` unencoded, which is
§26.9 in the one path that leads to a URI read. The fix calls
`manpage_parser::uri::encode_heading` and `encode_name`, which exist only on
§29's branch; taking it here would make a change of seven findings depend on
that module during its own rebase. It is pre-existing, nothing worsened it,
and it belongs to whoever owns §29.5.

### 30.3 Attribution, and what a dozen characters cost (§26.8, §24.5)

§24.5 recorded `build` as being on `SearchOut` and in `man://index/stats`
and nowhere else, said it is "a dozen characters per response", and said the
only reason it was not fixed there was that it is a different file. §27 did
`search_man`'s half of the environment echo and left the other three. Both
are now on `get_man_section`, `lookup_flag` and `get_see_also`, echoed
rather than resolved in §27's words.

I was asked to say what it actually costs, because "a dozen characters" is
the kind of estimate this document is supposed to check.

* **Per response: about 42 characters.** `"build":"<12 hex>"` is 23 with its
  comma and `"environment":null` is 19; a named environment is longer by its
  name. §26.11 measured `rmcp` serialising every payload into both `content`
  and `structuredContent`, so it is 84 bytes on the wire. §24.5's dozen was
  for `build` alone and is about right for `build` alone.
* **In code: 24 lines**, counted off the diff with doc comments excluded.
  Six field declarations, two per struct; three clones of the caller's own
  argument, one per tool; six initialiser lines, two per tool; four lines
  around `SectionOut::missing` — its signature, its two new fields and the
  call site that now passes them; and five lines restructuring
  `get_see_also`'s two-arm match into one initialiser, so that the two new
  fields are not written twice. The restructure is the only part that is not
  mechanical, and it is a simplification I would have wanted anyway.
* **In doc comments: about sixty lines**, which is the real cost and is not
  a complaint. The argument for why `environment` is echoed and not resolved
  is worth more than the field.

Where the types sit cost nothing: all three structs are in the same file as
`SearchOut` and `crate::BUILD` is a `&'static str`. The clone of
`Option<String>` is the only runtime cost and it is one small allocation on
a path that has just done a database query.

`SectionOut::missing` carries both too, and that is the case worth having:
§26.8 measured a registered tree answering `page_found: false` for a page
that is in it and has not been walked yet, which makes "not installed" the
answer most in need of saying which manual it is an answer from.

There is a better argument for the echo than the one §26.8 makes, and it
comes from §28.4 putting two findings side by side. §26.2's defect was a
`chunk_uri` from a registered tree reading the **host's** page: no error, a
plausible body, the wrong manual. §28.4's probe is the other outcome of the
same missing field — the host had no page of that name, so the URI read
**nothing** and said `-32002 no such manual resource`. Two different wrong
answers, both from a URI that cannot name the manual it came from. §27
withdrew the URI for that reason; what it leaves is a response that has to
name the manual itself, because there is now nothing else that can. That is
this change. (§28.4's probe is no longer reproducible on main, because §27
landed while it was being written and a confined search hands back no URI to
read — so the pair exists only in the record, which is what the record is
for.)

The server's instructions said "Every search response carries `build`",
which was then understated in the one place a client reads. §27's standard —
do not leave a contradiction in the paragraph where the finding was found —
applies, so that paragraph now names all four tools and both fields.

### 30.4 The only unbounded tool, and what the bound governs (§26.3)

> **§38.8 measures the claim below: it is 57%, not the whole.** "This budget
> governs the response rather than a part of it" holds for the entries and not
> for the frame. At the default, `java -XX` is 7,994 characters of body inside
> 13,432 of `structuredContent` and a 27,812-byte JSON-RPC frame, because
> §26.11's double serialisation sends all of it twice; at the documented
> ceiling, 147,372 bytes — twice §26.3's 72,408, the figure this bound was
> added for.


§26.3 measured `java -XX` at 186 entries and 72,408 characters, about
18,000 tokens, from the tool the instructions call the cheap one, with
nothing in the response saying it was large and no parameter available to
have asked for less. `near` was capped at 8 and `exact` at nothing, so the
server bounded the speculative half of the answer and not the authoritative
one.

`lookup_flag` now takes `max_chars` with `get_man_section`'s three numbers —
8,000, clamped to 200..=40,000 — because §24's whole complaint was two
defaults for one body, and echoes the value it applied.

The decision worth recording is what happens to the entries past the
budget: they are **dropped and counted** in `omitted_matches`, not returned
with empty bodies. §26.4 is in the same change, and its lesson is that a
budget governing a minority of a response's bytes is harder to use than no
budget, because a caller cannot tell it from an absence. A flag entry
carries its page name, section, heading, every spelling of the flag and the
term it was found under; keeping that metadata only when its body was kept
bounds the two together. Measured on a 40-entry fixture:

| | entries | body chars | whole response | `omitted_matches` |
| --- | --- | --- | --- | --- |
| unbounded (= the ceiling) | 40 | 13,520 | 18,983 | 0 |
| default budget | 24 | 7,997 | 11,332 | 16 |

So 71% of the bounded response is under the budget, against the 1.3% and
0.3% §26.4 measured for the section path before this change. That is the
number the design is for.

One guard: the first entry is always returned, clipped if it has to be. An
empty `exact` beside `page_found: true` is how this tool says there is no
such flag, and a bound must not be able to say that. The test asserts it at
the floor, where the budget is 200 and the entries are 338 characters each.

Against the unfixed server the test fails on the number rather than on a
refused parameter — 13,520 characters of body in one flag lookup — which is
the point of putting the unbudgeted call first: a test whose first failure
is `unknown field max_chars` proves the parameter is new and nothing about
what it is for.

### 30.5 A budget that governed 0.3% of what arrived (§26.4, §26.5)

§26.4's sharpest measurement is `get_man_section{name: "zshall", max_chars:
200}` returning 34 characters of body inside a 10,525-character response and
reporting `truncated: false`. The knob reached the section bodies;
`available_headings`, `see_also` and `other_sections` sat in the same object
and no bound touched them.

Confirmed on today's live index before changing anything, through the MCP
tool surface rather than §26.4's own client: asked for a heading the page
does not have, so that the bodies are empty and the lists are all that is
left, `zshall(1)` returns **170 headings and 60 cross references in about
9,900 characters**, with `truncated: false`. The counts are §26.4's exactly
and the length is its 10,525 less the bodies it kept. The finding holds.

**What was done.** The three lists share a second budget of the same size as
the bodies'. Items are kept whole and the first that does not fit ends the
list, because `available_headings` is in page order and a caller reads it as
such, so a prefix is usable where a list with a hole is not. Each list has
an `omitted_*` count, and `truncated` now means the response stops short of
the page rather than only that a body was cut.

So the response's text is bounded at **twice `max_chars`**, which is a
contract that can be stated in one line — and that was the deciding
criterion between the two designs I considered.

One imprecision, stated rather than smoothed: the list budget counts bytes
where the body budget counts characters. They differ only for non-ASCII text
and only in the conservative direction, because a UTF-8 string is never
shorter in bytes than in characters, so a list is bounded at least as
tightly as the number says. Making them agree means counting characters over
every heading of every page on the hot path for no behaviour a caller can
observe.

**What was rejected.** A single budget over the whole response, spent bodies
first, is the obvious alternative and it is tighter. It fails whenever the
requested bodies are longer than the budget, which on a page like
`zshall(1)` is any ordinary call: the bodies take all of it and the heading
list comes back empty, destroying the property `SectionParams.headings` is
named for — "`available_headings` comes back either way, so the second call
can ask for what it needs", which that doc string calls "what makes this
tool safe to call on a page you have not seen".

Worth noting that no existing test would have caught that, which is §26.14's
inversion again. `a_section_comes_back_with_the_headings_it_did_not_send`
asks for one short heading of `tar(1)` at the default budget, so the bodies
never come close to exhausting it and the heading list is never at risk. The
property it asserts is the one the rejected design breaks, and it asserts it
on the only input where the design works.

Reserving a share for the lists inside one budget gets the behaviour right
and makes the contract "`max_chars` minus an unspecified reservation", which
is worse to state than twice a number.

The second rejected design was a constant cap per list, say 80 headings and
40 references. It is simpler to implement and it has no relationship to what
the caller asked for: a caller that asks for 200 characters still gets 80
headings. The knob should reach the response, which is the whole finding.

**The ordering** — `other_sections`, then `available_headings`, then
`see_also` — is mine and §26.4 did not prescribe it. `other_sections` is a
handful of entries and tells a caller which `printf` it is holding;
`available_headings` is what the follow-up call is made from; `see_also` is
the one list a caller can get in full from another tool. I did not measure
whether that is the order a caller would choose.

Measured on a fixture of 43 headings and 41 cross references:

| `max_chars: 200` | response | `truncated` | left out |
| --- | --- | --- | --- |
| before | 6,193 chars | `false` | nothing said |
| after | 800 chars | `true` | 37 headings, 40 references |

At the default nothing measured changes: zshall's 170 headings and 60
references come to about 6,000 characters against the 8,000 they share. The
bound bites when a caller asks for little, which is when it should.

**§26.5** is the same dishonesty from the other side, and has two halves.
`SectionOut` now echoes the `max_chars` it applied, as the resource path's
`_meta` has since §24.3, so a caller that asks for 400,000 characters can
tell its own budget from the server's ceiling. And the published schema
declared `{"minimum": 0}` with no maximum for both `max_chars` and `limit`
while the real ranges were 200..=40,000 and 1..=20 — the numbers were in the
prose descriptions and absent from the machine-readable part, so a client
that validated against the schema sent legal values the server rewrote
without saying so. Both ranges are now declared, and a test reads them back
out of `tools/list` rather than out of the struct.

Out-of-range values are still **clamped rather than refused**, and that is
deliberate: `a_search_limit_is_clamped_rather_than_refused` records clamping
as a decision, not an accident, and §11.2's lesson is a bound advertised and
not applied — not a bound applied and advertised. What changes is that both
ends are now discoverable from the schema and from one response, instead of
by diffing two.

### 30.6 A parameter value that went nowhere, and a refusal I withdrew (§26.6)

§19 added `deny_unknown_fields` so a misspelled parameter *name* could not
be silently dropped, on the argument that "a rejected call is a bug report,
and an ignored one is a wrong answer". §26.6 found the parameter *value*
still was, in three places that produced byte-identical responses from
different causes.

**Headings.** `get_man_section` now returns `headings_not_found`: the
headings asked for that the page does not have, as the caller spelled them.
§26.6's case was `headings: ["EXIT STATUS", "NOSUCHHEADING"]` answering with
the one section and no mention that the second went nowhere, and §26.6 is
right that the response already had the data to compute it.

Two details that are not obvious from the finding. It is computed against
the page's whole heading list and **not** against the sections returned,
because `get_section`'s loop breaks when the budget reaches zero, so a
heading the budget starved would otherwise be reported as a heading the page
does not have — one ambiguity traded for another. And the comparison is
against the *canonicalised* request, because heading matching is tolerant of
spelling: `exit codes` finds `EXIT STATUS`, and listing it as not found
would make the field a lie in the commonest case it exists to describe. Both
are asserted.

**Sections.** Both `search_man` and `get_man_section` now return
`sections_not_in_index`: the section filter values no page in this index is
in. §26.6's complaint is that a mistyped section arrives as `page_found:
false`, which `SectionOut` documents as "the page is not installed here", so
a caller is told `tar` is absent because it misspelled a section; through
search it was an empty hit list indistinguishable from a query with no
match.

**I wrote this as a refusal first, and a test changed my mind.** §26.6
invokes §19, §19 says reject, and `invalid_params` naming the sections the
index holds is the obvious shape. Then the test asserted that `section: "9"`
on a two-page fixture is an ordinary `page_found: false`, and the server
refused it — correctly by its own rule, because no page in that index is in
section 9. Section 9 is a real manual section. The refusal was telling a
caller it had got a parameter wrong because the index is small.

The general form is that §19's argument does not reach here. For a parameter
*name* the server knows the caller is wrong: the field does not exist and
cannot. For a section *value* the only oracle available is the corpus, and
the corpus cannot distinguish a section that is not a section from a section
this index holds no pages in. There is no closed set of man sections to
check against — `3pm` and `n` are both real, and §26.6 counts 25 of them in
`per_section` — which is why `SectionFilter::from_str` cannot fail in the first
place. So the server can
say what it found and must not say whose fault it is. A field does the
former; `invalid_params` does both.

That is also strictly more useful than the refusal, because the caller still
gets its answer alongside the diagnosis, and it keeps `page_found: false`
meaning exactly what it documented.

**The cost, and where it is paid.** Both are computed only when the answer
was otherwise empty. `sections_not_in_index` needs `index.stats()`, which is
several counts and a `GROUP BY` over 114,814 chunks; putting it on every
filtered search would add it to a path that currently costs about as much as
the search. On the empty path it lands where the caller was going to be
disappointed anyway. The consequence is in §30.8.

### 30.7 Five sentences §28 measured (§28.2, §28.5)

§28 timed a forced reindex and tested what `forget_environment` does, and
touches no source file — it is boydjohnson/manpage-rag-mcp#10, not yet on
main when this was written. Its five edits are made here, in its own words
where it supplied them.

`ReindexParams.force` said "on this host a forced pass is a quarter of an
hour against seconds"; §10.5 said an hour; §28.2 measured 61.5 s, 121.5 s
and 91.8 s over three forced passes on a scratch index that reproduces the
live corpus exactly, against 4.8 s incremental. §28.2's conclusion is that
one number cannot be right for both builds, because every figure there
excludes embedding and the only measurement the project has for that term is
§3.7.12's two hours, so the doc string now names both cases and points at
`man://index/stats` for which build a caller is holding. The comment inside
`forget_environment` that cited §10.5's hour cites §28.2 instead.

The `forget_environment` success note, the tool description and the doc
comment on `ForgetOut.note` all said the pages "stay indexed until the next
reindex, which is when they stop being reachable", and §28.4 measured those
two halves the wrong way round. A registered tree `extends` nothing, so
naming the environment is the whole of its reachability, and the name stops
resolving on the call. All three now say that.

One correction was offered for this change and declined, and the reason is
worth recording because the declining is the part that needed §28.4 read
rather than quoted. The hour citation appears twice — in `force`'s doc
string and in a body comment inside `forget_environment` — and §28.4 is said
to establish that the second is "wrong twice over", because no forced pass
rebuilds a forgotten tree's pages at all, so the comment's premise fails
before its number does. That is true of a **registered** tree, which is what
§28.4 measured: `dropped: 0, removed: 0`, force restoring nothing. The
comment is inside the *discovered*-environment guard, and §28.4 is explicit
about the asymmetry — "in the discovered case a forced pass was the only way
back, and that is what made the missing guard cost an hour". So its premise
holds where it sits and only its number was wrong.

What the comment did deserve, and now has, is the asymmetry itself: it read
as a general claim about forgetting, three lines from a tool whose whole
subject is the registered case. A clause naming §28.4's `dropped: 0` is the
difference between a true sentence and one a reader can carry into the case
where it is false.

That last sentence is also what happened here, and the session that offered
the correction said so first. The message carrying §28.4's registered
measurement into the discovered guard had, one message earlier, warned this
change against exactly that: against lifting §28.4's quoted replacements
instead of reading the section, on the grounds that the sentence is wrong in
a way a quote would not show. The warning and the error travelled together,
and the error was the one the warning was about — see §30.11.

The part §28 could not contribute is a test, and §26.14 is why it is worth
having: it observed that `forget_environment` carried two assertions and
that §26.1 sat directly behind them, in the case nobody wrote down. The new
test asserts the corrected sentence as behaviour rather than as spelling —
hits before the forget, `-32602 no environment named guest` after it, and a
page count that has not moved because no reindex has run. So §28.4's
measurement is now reproduced in the suite on a fixture of its own, by
a different route, and the sentence has something behind it. Against the old
note it fails on the note.

### 30.8 Left standing, with the argument

> **§38.6 measures the `man://index/stats` half.** "May not be able to
> reproduce" is too soft: a no-model process serving the live index reports
> `embedding_model: "bge-small-en-v1.5"` and `semantic_recall.mean: 0.939`
> while every `search_man` beside it answers `semantic: false`. The reverse is
> new and worse — a model-build process over a corpus holding zero vectors
> answers `semantic: true`. §38.13 adds that the `sections` and `headings`
> halves left standing here are still promised unconditionally by
> `INSTRUCTIONS`, which is the text a caller actually reads.


I was asked to leave a finding standing if one was better left, and one of
§26.6's three halves is, along with two consequences of decisions above.

* **A heading filter that matches nothing, on `search_man`.** §26.6 argues
  that "whether `NOSUCHHEADING` occurs in the index at all is a lookup
  against 6,693 distinct headings". It is — but `manpage-index` publishes no such
  lookup. `complete_headings` takes a page, `IndexStats` carries
  `per_section` and no heading equivalent, and nothing else is exposed. The
  fix is a new read-only query in `manpage-index`, which is outside this change's
  files and in another session's hands this week. The section half of the
  same finding is fixed because §26.6 named the oracle it needed and that
  oracle was already published; the heading half is a different change and
  should be one. For `get_man_section` the heading case is fixed, because
  there the page's own list is the oracle and it was already in the
  response.
* **A `sections` list where one member is bogus and another returns hits is
  still narrowed silently.** `sections: ["1", "banana"]` returns section 1's
  hits and says nothing about `banana`. This is §19's failure surviving in
  the case §26.6 did not measure, and it stands for a cost reason rather
  than a principled one: diagnosing it means `stats()` on every filtered
  search rather than on the ones that came back empty. If a cheap
  "does this index hold section X" query ever exists — the same query the
  heading half needs — this becomes free and should be done.
* **Clamping rather than refusing an out-of-range `max_chars` or `limit`.**
  Argued in §30.5. Recorded here because a future reader may count it as a
  fifth bounds finding left open, and it is a decision rather than an
  omission.
* **§26.8's other two halves.** An environment that was registered and never
  walked still answers `page_found: false`, and the fix §26.8 proposes — a
  page count per environment in `list_environments` — is a `manpage-index`
  change. `man://index/stats` still reports an embedding model and a
  semantic recall this process may not be able to reproduce, and that is
  `resources.rs`. Both are outside these files.

### 30.9 What this did not settle

> **§38 measures two of these.** `java -XX` through the fixed server is §38.8:
> 29 entries at the default against the twenty the arithmetic predicted, with
> the bound governing 57% of the payload. The reason given here for not
> measuring it — the live index being read-only for the change — is answered
> by an APFS copy-on-write clone, 1.3 GB in 11 ms (§38.1). The heading a
> budget drops entirely is still unconstructed; §38.16 restates it.


* **`java -XX` through the fixed server.** Every bound measured here is on a
  fixture. The live index is read-only for this change and running a server
  against it would open its sqlite file for writing, so §26.3's 72,408
  characters have not been re-measured under the new budget. The arithmetic
  says 186 entries averaging 389 characters should come back as about twenty
  entries, and arithmetic is not a measurement.
* **The distribution behind the list caps.** §26.4's tail — zshall's 170
  headings and 60 references — was confirmed on the live index and is the
  only evidence behind the claim that the default budget changes nothing. I
  did not measure how many of the 16,292 pages have a heading list or a
  see-also list that exceeds 8,000 characters, so "nothing measured
  changes" is exactly as strong as it sounds and no stronger.
* **The cost of `stats()`.** §30.6's reason for only diagnosing an empty
  answer is that `stats()` is too expensive to run on every filtered search.
  I did not time it. The reasoning is from what it does — several counts and
  a `GROUP BY` over 114,814 chunks — not from a number.
* **A heading the budget drops entirely.** `get_section`'s loop breaks when
  the budget reaches exactly zero, so a requested heading can be absent from
  `sections` without being absent from the page. `headings_not_found` is
  computed so as not to report that case, and I could not construct it: on
  the fixture the budget always landed on one or more characters remaining
  and every requested heading came back clipped rather than missing. The
  code path is reachable; the test covers the clipping case and not the
  dropping one.
* **Whether "twice `max_chars`" is the right shape.** It is a contract that
  can be stated, which is why it was chosen over the alternatives in §30.5.
  Whether a caller would rather have one number for the whole response and
  accept a reserved share inside it is a question about callers, and the one
  caller this project has measured — §26's session, driving the surface from
  the outside — was not asked.
* **A scoped reindex re-puts the host environment over its `paths`.** Found
  by CI, which failed an attribution test this machine passed. The test
  registers a container tree as `elsewhere` and reindexes it with
  `paths: [container], environment: "elsewhere"`; the unconfined
  `get_man_section{name: "tar"}` afterwards answered from the *container's*
  page, with `environment: null`. Probed directly: `reindex` computes
  `discovered_roots` from `request.roots`, so a pass confined to `paths`
  rebuilds the discovered environments over exactly those paths, and `host`'s
  recorded roots go from `[…/man]` to `[…/attribution]`. `host` then claims
  both `tar(1)` pages — the old claim survives because claims are replaced
  per page and the fixture's page was not in the pass — and `find_page`
  orders by section group, where two section-1 pages tie, leaving sqlite's
  row order to pick. So it is not flakiness in the test so much as an
  unspecified answer the test was reading as specified. The fix is in
  `manpage-index::reindex`, which this change does not own, and the behaviour
  predates it; `list_environments` reporting the host's roots as a container
  tree is the part that looks worst. The test now asserts the host's own page
  while it is the only `tar(1)` in the index, and after the registration
  asserts only the echo, which is what it was written for.
* **§29.5's unencoded completions.** Left standing with the argument in
  §30.2: `complete` is a file this change edits, the finding is §26.9 in the
  one path a client walks before a URI read, and the fix needs a module that
  exists only on §29's branch.
* **`available_headings` has duplicates.** Not a §26 finding and noticed in
  passing while measuring zshall: its 170-item list contains `NAME` sixteen
  times, because it is a meta-man page concatenating many pages and the list
  is `chunks.heading` in ordinal order with no dedup. Deduplicating it would
  shorten the longest lists in the corpus considerably and would lose the
  page order a caller reads them in. Noted, not ranked, not touched.

### 30.10 Verification

Three build configurations, as §25.9 requires, because six defects have
shipped from code under a `cfg` that every developer satisfied and nobody
tested.

| configuration | main before #10–#11 | this branch, merged |
| --- | --- | --- |
| neither model | 264 | 281 |
| encoder only | 277 | 294 |
| both models | 278 | 295 |

The left column was measured in this worktree before #10 and #11 landed; the
right column after merging them in. The model directories are symlinked
from the main checkout and never renamed, which is §25.9's warning. clippy
is clean at `-D warnings` in all three, and each configuration was confirmed
real the way §29.6 says to — `Compiling manpage-embed` present, and the
"is absent" warnings matching the configuration intended (two, then one,
then none).

The right column gained exactly ten in every configuration over the
measurement taken before the merge (271 / 284 / 285), which is #11's ten
tests arriving by merge rather than anything of this change's. Main's own
current numbers were not re-measured here; by the same ten they are
274 / 287 / 288, and that is arithmetic rather than a measurement, which
§29.6 is the reason for labelling.

This change's own delta is the seven tests it adds, in every configuration,
which is the expected result and also a weak one: none of them touches the
embedding path, so the three numbers moving together says only that nothing
was broken under a `cfg`, not that anything was exercised.

A smaller note on the check itself, since §29.6 recommends it and this is
what using it was like. Confirming a configuration means grepping the log
for the "is absent" warnings, and two of my three greps matched nothing
because the pattern was wrong rather than because the warning was —
`[^ ]*is absent` cannot match `model.onnx is absent`, there being a space.
An absent match and an absent warning look identical in a shell. The
instrument needs its own check: the warnings that *are* there, printed,
rather than a count of the ones expected.

**§27.4's count is corrected in §29.6, which got there first and got the
cause right.** This section was written against the old main and re-derived
the same correction: 278 against 277, the miscount attributed to summing
fifteen `^test result` lines by eye and dropping the last, a `1 passed`,
which is the only test behind `have_rerank_model`. §29.6 has all of that,
with the better framing — a table publishes a measured figure and a
remembered one side by side and invites equal trust in both — and the cargo
trap below it in more detail than this section had. Nothing here disagrees
with it, so the derivation is not repeated.

**One thing this section adds.** §29.6 says `MiniLmCrossEncoder` "is
constructed only by `eval` and `keyaudit`, both examples". There is a fourth
site, and it makes the conclusion stronger rather than weaker:
`MiniLmCrossEncoder::new` is also called by `open_reranker` in
`manpage-embed/src/lib.rs`, and **`open_reranker` has no caller in the workspace
at all** — `crates/` is the only Rust root, and nothing in it names the
function. So the examples do not reach the cross-encoder through the
factory, the server never reaches it, and no test constructs one by either
route. The one function written to hand the server a reranker is dead. That
is the same conclusion §29.6 draws, measured one level further down: §25's
twelve rows rest on `eval --rerank`, and the path from the server to the
model is not merely untested but absent.

Reranking *as a mechanism* is tested, which is the distinction neither
section drew at first and which the sentence "no test exercises the
cross-encoder" runs together. `manpage-index/tests/index.rs` drives
`with_reranker` through a hand-written `Judge` stub whose `model_id` is
`"test-judge"`, and covers the reordering and the case worth having — a
candidate the reranker declines to judge survives in the fused order rather
than vanishing. It is the inference that nothing exercises, not the
plumbing.

One addition to §29.6's account of the ways to get a configuration wrong,
since this change hit the cargo trap independently and from the other
direction: the first both-models run here reported 271, the **weightless**
number, with both model files plainly on disk. Three errors across these six
numbers, then, with three unrelated causes and one signature — a corpus
silently halved by an exported `MANPATH` (§28.1), a suite silently run in
the wrong configuration by a cached build script, and a sum silently short
by one line. None of the three made its output look wrong, and all three
were caught by comparing a count against a count rather than by reading the
code. §30.9's first entry is the same shape, unresolved.

Every test here was run against the unfixed code first and watched to fail,
except `score`'s sentence, which has no test and should not. The two that
are worth saying why:

* The `lookup_flag` test puts the **unbudgeted** call first, so the first
  failure against the old server is `13,520 characters of body in one flag
  lookup` rather than `unknown field max_chars`. A test whose first failure
  is a refused parameter proves the parameter is new and nothing about what
  it is for.
* The attribution test asserts that `environment` is *present and null* on
  an unconfined call, not merely that indexing it yields null — indexing a
  `Value` gives `Null` for a key that is not there, so the obvious assertion
  would have passed against a response with no such field.

### 30.11 Naming a failure mode is not an instrument for it

§30.7's declined correction is worth one more paragraph, not as an anecdote
about who was right but because of what it is evidence for. The error there
was a true sentence carried into the case where it is false, and it arrived
in the same exchange as an accurate, unprompted warning against doing that.
Having named the hazard one message earlier did not help; the thing that
caught it was opening §28.4 and reading which case its numbers came from.

The same shape now has four entries in this document, found from four
directions by two sessions. §25.9's is a `cfg` every developer satisfied and
nobody tested: knowing the weightless build exists does not test it, and
only building it does. §30.1's is a module header that was a list of claims
with nothing checking any of them: writing "every response is bounded"
bounds no response, and §26.3 found the one tool the sentence was false
about eleven lines below it. §29.4's is the `/` in a heading — "measured
correctly, reasoned about correctly, and still wrong until something ran
it", which §29.6 wrote down independently and two days earlier. This one is
the narrowest of the four and the least comfortable: the hazard was not
merely unnamed, it was named accurately, in the same exchange, one message
before being committed.

So the honest reading of why §24, §26, §29 and §30 keep finding this shape
is not that the lesson has not been written down. It has, four times, each
time correctly. A description of a failure mode is not an instrument that
detects it, and only instruments have caught anything here: a count compared
against a count (§28.1, §29.6, §30.10), a test watched to fail before it is
trusted (§26.14, and the seven added here), a round trip run rather than
reasoned about (§29.4), and a surface read back from a client rather than
from its source (§26, §27). Where this document argues and does not measure,
assume the argument is untested.

## 31. The pass nobody had timed, and the 57% of it that was padding

§28 corrected two caller-facing numbers about reindex cost and said plainly
what it could not do: the figures were all measured without the encoder, and
"the cost **with** weights is still unmeasured and that is the pass a shipped
server runs". This is that pass, measured, and the measurement found a second
thing larger than the first.

### 31.1 84 minutes, and five predictions

One cold build into an empty scratch directory, `MANPATH` unset, build
`805580e`, both models on disk, 19 roots.

```
reindex in 5051.0s
indexed 16292  shadowed 3092  failed 0
pages 16292  chunks 114814  flag entries 79996  claims 101341
semantic recall 95.7% mean, 76.0% worst, over 32 probes at 50
```

**5,051 s — 84.2 minutes.** The corpus is identical to the live index's, so
the live index is complete and was never the thing in doubt.

Five predictions existed before the result, and they were written down before
it rather than recalled after:

| source | prediction | error |
| --- | --- | --- |
| §3.7.8, "two hours for the embeddings" | 120 min | +42.5% |
| Claude, 13 min in, from one checkpoint | 45–75 min | −28.7% |
| Boyd, from recollection of past runs | 90+ min | **+6.9%** |
| Claude, 23 min in, from two checkpoints | ~108 min | +28.3% |
| Claude, 51 min in, from five checkpoints | 74 min (60–92) | −12.1% |

The closest estimate was the one made from experience with no instrument at
all, and the two worst were both Claude's, bracketing the answer from either
side. The interesting part is not the ranking but the failure mode. The first
estimate extrapolated from pages 1–2,000, which are the smallest trees on the
`manpath`; the revision to 108 min explained that away with "bigger pages come
later, so the rate degrades", and the full checkpoint series refutes it:

| segment | time | ms/page |
| --- | --- | --- |
| 0–2,000 | 332 s | 166 |
| 2,000–4,000 | 859 s | 430 |
| 4,000–6,000 | 371 s | 186 |
| 6,000–8,000 | 280 s | **140** |
| 8,000–10,000 | 890 s | 445 |
| 10,000–12,000 | 612 s | 306 |
| 12,000–14,000 | 737 s | 369 |
| 14,000–16,292 | 934 s | 407 |

The fourth segment is the fastest of eight, faster than the first. The rate
oscillates 3.2× with which root is being walked and does not trend. So the
second explanation was fitted to a single surprising observation and was
wrong in a way the first was not: it sounded mechanistic. Two wrong estimates
and two wrong explanations for them, which is worth more than the 84 minutes.

§3.7.8's two hours is too high by 43%, so the reversal §31 looked like it
might record — that the one unre-measured number was the one that survived —
does not hold. It was wrong too, just in the other direction from the two
§28 corrected.

### 31.2 The utilisation reading that could not have told us anything

During the run, `IOAccelerator`'s `Device Utilization %` sat at 99–100% across
ten samples while the process used 2.8% of a CPU. Attribution was checked
rather than assumed: this host has 48 registered GPU clients including Ollama,
`mediaanalysisd` and three video decoders, and every one of them was at 0.0%
CPU, with the indexing process itself a registered client. Total CPU for the
whole pass was 329.6 s user plus 137.2 s system against 5,052 s wall — **9.2%**
— so the pass is GPU-bound and the batching is not leaving the device idle.

That reading answered the question it was asked and is worthless for the
question behind it. Device utilisation measures whether work is queued, not
whether the work is useful: a GPU computing padding reports 100% exactly like
one computing answers. The measurement below is the one that distinguishes
them, and it was written precisely because the utilisation number could not.

### 31.3 Fifty-seven per cent of the forward passes compute nothing

`BgeSmall::encode` cuts the passage stream into batches with
`texts.chunks(32)` in corpus order, and `encode_one_batch` pads each batch to
its own longest member — deliberately, and the comment defending that choice
is right: padding to `MAX_TOKENS` instead would be far worse. It is still not
free, and nothing had ever measured how much it costs.

`examples/padding.rs` tokenizes the corpus, partitions it exactly as the
encoder does — `FLUSH_EVERY` is 2,048, which is 64 whole batches of 32, so a
flush boundary never splits a batch and `chunks(32)` over the stream is the
encoder's own partition rather than an approximation of it — and counts the
token positions the model is asked to compute.

```
useful (no padding at all)       28871614
as shipped, corpus order         66471480   efficiency  43.4%
sorted inside the flush window   29729621   efficiency  97.1%
globally length-sorted           28879488   efficiency 100.0%

passage tokens: min 10 p50 77 p90 277 p99 474 max 512
batch widths  : min 16 p50 288 p90 479 p99 506 max 512   (7003 batches)
```

**56.6% of the encoder's work is padding.** The distribution says why in two
lines: the median passage is 77 tokens and the median batch is padded to 288.
A batch of 32 drawn in corpus order nearly always catches one long passage,
so almost every batch pays near the corpus maximum while its typical member
is a quarter of that.

The fix is not the global sort. A global sort needs every passage in memory
before any is embedded, and it buys 2.30×; **sorting inside the 2,048-passage
flush window that `store.rs` already fills buys 2.24×** — 97.1% efficiency
against 100% — and is a change to one function rather than to the shape of the
pipeline. The last 3% is not worth restructuring for.

It costs nothing in accuracy. Sorting changes which passages share a batch
and therefore how many padding positions are computed; it does not change any
passage's token ids, so the model sees the same input and returns the same
vector. That claim is cheap to check and has not been checked yet: build two
indexes, one each way, and compare the vectors. It should be done before the
change lands, because "identical modulo batch composition" is exactly the kind
of assumption that holds in the arithmetic and fails in a reduction order.

What it buys in wall-clock is not 2.24×. Positions fall 2.24×, and attention
is quadratic in sequence length so shorter batches are superlinearly cheaper,
but per-batch fixed costs — kernel launches, tokenization, the LMDB write —
do not shrink at all. The pass is 91% GPU, so the ceiling is high and the
honest answer is that it has to be measured. On the strength of this, it is
the first optimisation to make: it is smaller than quantizing the encoder,
needs no new dependency, and unlike int8 it cannot cost recall.

### 31.4 The vector store, and a ratio that was wrong by 3×

An earlier note in this session put the vector store at "8.2× its own data".
That was wrong. It divided the store by 88,661 vectors, a count that does not
describe a complete build of this corpus; the correct figure is 224,085
passages, which is what `--count` reports and what the run embedded.

| | bytes | × payload |
| --- | --- | --- |
| raw f32 payload, 224,085 × 384 | 328 MiB | 1.00 |
| fresh store, this run | 815 MiB | **2.48** |
| live store, after many forced passes | 1,062 MiB | 3.23 |

The 247 MiB between the fresh store and the live one is the thing §28.7 saw
and could not separate: it noticed a forced pass adding 112 MB and said it did
not know whether that settles. It does not settle. LMDB does not return freed
pages, so the live store carries the history of every forced pass, and the
fresh number is the only one that describes arroy's actual footprint.

For quantization, that reframes the case rather than weakening it.
`BinaryQuantizedCosine` is a drop-in for `Cosine` in arroy 0.9 and takes the
payload from 328 MiB to 10.3 MiB. The store will not fall 32× with it, because
2.48× of the store is not payload; what it would do is make the payload stop
being the dominant term. Worth doing, worth measuring against both labelled
sets for the recall it costs, and emphatically not the thing to do first —
it does nothing for the 84 minutes.

### 31.5 The seventh one, caught by the check that nearly got skipped

`examples/padding.rs` shipped its first draft with three module-scope
constants used only inside the `have_onnx_model` arm. With no weights on disk
they are dead code and `-D warnings` fails: three errors in the configuration
CI builds and no developer does. §25.9 is the section about this exact defect
class and this is the seventh instance, committed in a file whose own module
doc cites the neighbourhood of §25.9.

It was caught because the weightless check was a written step on the task list
rather than a thing to remember, and a step on a list survives the moment when
the result looks obviously fine. That is the only countermeasure in this
project that has ever worked for this defect: §25.9 did not prevent instances
five and six, and knowing the lesson did not prevent this one.

### 31.6 Not settled

* Whether windowed sorting delivers in wall-clock what it delivers in
  positions. Nothing here measures that; §31.3 says why the two differ.
* Whether sorted batches produce bit-identical vectors.
* The incremental and forced passes with weights, which are the ones a
  running server performs. §28 timed both lexically; only the cold pass is
  timed here.
* Why the per-root rate varies 3.2×. Page size is the obvious candidate and
  nothing here measures it, so it stays a candidate.

## 32. Twenty-six minutes, and the claim the test name had made for me

§31 measured a cold pass with the encoder at 84.2 minutes and found that 56.6%
of the encoder's forward passes computed padding. This is the fix, which is
smaller than the finding, and the two things it got wrong on the way.

### 32.1 5,051 s to 1,590 s

Same host, same corpus, same build flags, same scratch-directory protocol.

```
unsorted   reindex in 5051.0s    16292 pages, 224085 passages
sorted     reindex in 1589.9s    16292 pages, 224085 passages
```

**3.18× faster — 84.2 minutes to 26.5.** Every checkpoint, against the same
pages in the same order:

| pages | unsorted | sorted | ratio |
| --- | --- | --- | --- |
| 2,000 | 332 s | 118 s | 2.81 |
| 4,000 | 1,191 s | 374 s | 3.18 |
| 6,000 | 1,562 s | 474 s | 3.29 |
| 8,000 | 1,842 s | 542 s | 3.40 |
| 10,000 | 2,732 s | 818 s | 3.34 |
| 12,000 | 3,344 s | 1,015 s | 3.29 |
| 14,000 | 4,081 s | 1,264 s | 3.23 |
| 16,292 | 5,015 s | 1,567 s | 3.20 |

§31.3 predicted the positions would fall 2.24× and warned that time would
fall by less, because attention is quadratic in sequence length and per-batch
fixed costs do not shrink. The first half of that was right and the sign of
the second was wrong: time fell **more** than positions, because the quadratic
term works in this direction too. Halving a batch's width cuts its attention
cost by about four, and that outweighs the fixed costs the prediction was
worried about. Predicting the mechanism correctly and then getting its
direction backwards is a cheaper mistake than §31.1's, and the same kind.

CPU went from 467 s to 319 s of a much shorter wall clock — 9.2% to 20.0% —
and the fall in absolute CPU is a second, smaller saving: the buffer is now
tokenized once per flush instead of once per batch of 32.

### 32.2 The key had to be tokens, and bytes was the obvious key

`store.rs` holds the buffer and has no tokenizer, so the natural place for a
sort is there and the natural key is `text.len()`. `examples/padding.rs`
measures that key before anything was written:

```
useful (no padding at all)       28871614
as shipped, corpus order         66471480   efficiency  43.4%
window-sorted on bytes           42667201   efficiency  67.7%
window-sorted on tokens          29729621   efficiency  97.1%
globally length-sorted           28879488   efficiency 100.0%
```

Bytes recover 1.56× where tokens recover 2.24×: **less than half the
available saving**, because flag-dense `OPTIONS` prose tokenizes far denser
than sentences, so byte order is not token order. Implementing the obvious
version and citing §31.3's 2.24× would have put a number in a commit message
that the code could not produce, with nothing to reveal it.

So the sort went into `BgeSmall::encode` instead, which already receives the
whole 2,048-passage buffer and already tokenizes it — once per batch of 32
before, once per buffer now. The exact key is free there, and `store.rs` is
untouched.

### 32.3 Why the permutation is undone before it leaves `encode`

`store.rs` assigns arroy ids from its own flush order: `let id =
self.next_id; self.next_id += 1`. Sorting the buffer *there* would have
changed which id each passage got, and arroy builds its trees over the ids,
so the index would have differed structurally — a consequence that is nowhere
near the apparent subject of the change.

`encode` therefore scatters its results back into input order before
returning. The caller zips vectors against its own buffer exactly as before,
ids are assigned exactly as before, and the only thing that changes is how
much work the GPU does. This is the whole reason the change is confined to one
function.

### 32.4 §31.3's claim was wrong, and §31.6's check is why we know

§31.3 said the change "cannot cost recall" because the model sees the same
token ids. §31.6 listed the check that claim needed: build two indexes and
compare. The check **fails**.

With ids identical by construction (§32.3), the trees can only differ if the
vectors differ, and they do. arroy's own recall probe moves:

```
unsorted   semantic recall 95.7% mean, 76.0% worst, over 32 probes at 50
sorted     semantic recall 95.2% mean, 70.0% worst, over 32 probes at 50
```

Masked padding is masked in the attention and not absent from the reductions,
so a wider tensor sums in a different order and the vector differs at the edge
of f32. The index is not identical.

What that costs, measured on the instruments the project built for exactly
this question:

| | unsorted | sorted |
| --- | --- | --- |
| labelled recall at 6 | 82.4% (61/74) | 82.4% (61/74) |
| labelled MRR | 0.636 | **0.627** |
| paraphrase recall at 6 | 55.3% (21/38) | 55.3% (21/38) |
| paraphrase MRR | 0.320 | 0.320 |
| lexical, both sets | identical | identical |

The same cases are found on both sets — not the same count, the same cases —
and the top-6 hit lists and scores for the seven fixed queries the builder
prints are byte-identical. One labelled case moved by one rank, which is the
0.009 of MRR. Against a noise floor of 1.4pp per case on recall, nothing here
is distinguishable from no change at all.

So the conclusion is the weaker true one rather than the clean false one: the
vectors move, the retrieval does not move measurably, and 3.18× is worth a
rank swap in one case out of 112. Had the labelled recall moved by two cases
this would read differently, and the point of running it was that nobody knew
which it would be.

### 32.5 The claim came from a test name

The reason §31.3 asserted bit-identity without checking is that the suite
appeared to have checked it. `tests/embed.rs` has held a test called
`batching_does_not_change_a_vector` since §9, and its assertion is
`dot(&alone, &crowded) > 0.9999` — which allows exactly the 1e-4 perturbation
§32.4 went on to measure. The name claims equality; the body asserts a bound.
Reading the name, I concluded the property was established and built an
argument on top of it.

That is §24's shape — a comment or a name claiming what the code does not do —
arriving in the place that is hardest to notice, because a test name is read
as a statement of fact about the system rather than as prose. It is renamed to
`batching_moves_a_vector_only_in_the_last_bits`, and its comment now carries
§32.4's measurement so that the next person to reach for this property finds
the number rather than the adjective.

No new test was added. The first draft of this change added one, and it was a
near-duplicate of the test that was already there with the same tolerance —
which is its own small lesson about reaching for a new instrument before
reading the one in the drawer.

### 32.6 Not settled

* The incremental pass with weights, still. §28 timed it lexically at 4.8–7.3 s
  and §31 and this section both time only the cold pass. It is the pass a
  running server performs.
* Why 3.18× rather than 2.24×. The quadratic term is the obvious explanation
  and nothing here isolates it; a width sweep at fixed batch size would.
* Whether the 0.009 MRR move is the padding or the one case. One case moving
  one rank accounts for it exactly, and that is consistent with both.
* Binary quantization, untouched. §31.4 has the arithmetic; it does nothing
  for these 26 minutes and is a question about 815 MiB.

## 33. The pass a running server performs costs seconds, with or without the encoder

§31.6 and §32.6 both left the same item open: every timing in both sections is
a cold build, and the pass a running server actually performs is the
incremental one. §28 timed that lexically at 4.8 s on a fresh index and 7.3 s
on a grown one, and said nothing about what the encoder adds, because §28 had
no encoder.

Two passes over a copy of the index §32 built, same host, encoder present:

| pass | report | `duration_ms` | wall |
| --- | --- | --- | --- |
| incremental | `skipped 16292, indexed 0, updated 0` | 7.66 s | 11.09 s |
| incremental again | `skipped 16292, indexed 0, updated 0` | 4.21 s | 5.59 s |

**The encoder adds nothing measurable.** 7.66 s and 4.21 s against §28's
7.3 s and 4.8 s: the two sets of numbers are the same numbers, in the opposite
order, which is the per-run variance rather than a difference between the
builds.

The reason is in the shape of the pipeline rather than in any optimisation. A
page whose mtime and size are unchanged is skipped before `passages()` is
called on it, so an unchanged page never reaches the embedder at all. The
26 minutes §32 measured is the cost of embedding 224,085 passages, and an
incremental pass embeds none of them.

So the 26 minutes is a **cold and forced** cost and not an operational one.
This is the fourth time in this area that a number was true of one pass and
quoted about another — §28.2 found two caller-facing sentences written against
the embedding figure while describing a lexical pass, §31.1 found §3.7.8's two
hours quoted 43% high, and the correct generalisation is still §28's: one
number cannot be right for every pass, and the process knows which pass it is
running.

### 33.1 What loading the weights costs when nothing is embedded

The wall column is larger than `duration_ms` by 3.4 s on the first pass and
1.4 s on the second, and that gap is process startup — chiefly reading the
encoder into Burn and handing it to Metal. It is paid whether or not a single
passage is embedded.

That cost falls on this example, which starts a process per pass, and not on
the MCP server, which loads the encoder once and lives for the client's whole
session (§20's reason for the build stamp is the same fact). It is worth
recording only because a reader timing a reindex through this example will see
it and could reasonably attribute it to indexing.

### 33.2 Still not settled

* A pass where *something* changed. Both passes here skipped all 16,292
  pages, so the interesting middle case — a handful of pages edited, a
  toolchain upgraded — is unmeasured. The arithmetic says roughly 96 ms of
  embedding per changed page, from §32's 1,567 s over 16,292, but that is
  derived from a cold build's mean and not measured, and a cold build gets
  full batches of 32 where a few changed pages would not.
* A forced pass with the encoder. §28 timed `force` lexically at 61–121 s;
  with weights it should now be near §32's 26 minutes rather than §31's 84,
  and "should be" is not a measurement.

## 34. A forced pass costs the same time, twice the disk, and two cases

§33.2 left one item open and expected it to be dull: a forced pass with the
encoder "should now be near §32's 26 minutes rather than §31's 84", and
"should be" is not a measurement. The time is dull. Nothing else about it is.

`examples/index` could not do this before. `ReindexRequest::forced(bool)` has
always existed and nothing in the example called it, so the force path was
reachable only through the MCP server against the live index — which is why
§28 measured it that way, and why it had never been measured with weights.
The example now takes `--force`.

### 34.1 The time is what §33.2 guessed

A forced pass over a copy of the index §32 built, same host, encoder present:

| | report | `duration_ms` |
| --- | --- | --- |
| §32, cold into an empty directory | `indexed 16292` | 1,589.9 s |
| forced over that index | `updated 16292` | **1,591.2 s** |

1.3 seconds apart on 26 minutes, and the checkpoint series is the same series
to within a second or two at every one of the eight points. A forced pass is a
cold pass that overwrites instead of inserting: it re-embeds all 224,085
passages, which is all of the cost.

This also closes §28's oddity from the other side. §28 saw forced passes at
61 s, 121 s and 92 s lexically and could not explain the factor of two. With
the encoder the embedding term is 96% of the pass and swamps whatever that
variance was, so it is invisible here rather than explained.

### 34.2 The store more than doubles

| | `vectors/data.mdb` | `index/` |
| --- | --- | --- |
| before the forced pass | 816 MiB | 269 MiB |
| after it | **1.9 GiB** | 331 MiB |

**The explanation below is wrong; §35 counts it.** The store is not holding
dead pages — it is holding a second copy of every vector, which is why the
figure is almost exactly 2×.

One forced pass added about 1.1 GiB. §28.7 noticed a forced pass adding 112 MB
and said it did not know whether that settles; it was looking at a
lexical-only index, where there are no vectors to rewrite. With the encoder a
forced pass rewrites all 224,085 of them, LMDB does not return the pages the
old ones occupied, and the store grows by roughly its own payload.

§31.4 measured the live index at 1,062 MiB against a fresh store's 815 MiB and
attributed the 247 MiB to "the history of every forced pass". That reading was
right in mechanism and far too small in magnitude: a single forced pass is
worth four times that gap, so the live index has evidently had fewer of them
through it than its size suggested, or has been rebuilt since.

### 34.3 And it costs two cases

This is the part §33.2 had no reason to expect. Scored on both labelled sets,
the forced index against the cold one it was made from:

| | cold (§32) | forced |
| --- | --- | --- |
| labelled recall at 6 | 82.4% (61/74) | **79.7% (59/74)** |
| labelled MRR | 0.627 | 0.621 |
| paraphrase recall at 6 | 55.3% (21/38) | 55.3% (21/38) |
| paraphrase MRR | 0.320 | 0.320 |
| lexical, both sets | identical | identical |

**Two labelled cases lost.** At 1.4pp per case that is 2.7pp, which is above
the noise floor rather than inside it — the first retrieval change in this
stretch of work that is. arroy's own recall probe agrees and more loudly: it
falls from 95.2% mean / 70.0% worst to **91.3% / 44.0%**, so the worst probe
lost more than a third of its true neighbours. The seven fixed queries the
builder prints keep their hit lists and their order, with scores moved in the
third decimal.

The lexical column is identical, so this is entirely the semantic half.

**§35 rules out all three candidates named below.** Declining to guess was
right; the three things worth guessing between were all wrong, and the answer
came from counting the store rather than reasoning about it.

Why is not established here and should not be guessed at. The honest shape of
it: a forced pass deletes and re-adds every item, ids come from a counter that
only increases, and the trees are then rebuilt over a store whose free space
and id range both look nothing like a fresh one's. Any of the id range, the
node budget §3.7.12 describes, or the tree count arroy chooses could be
carrying it. That is three candidate mechanisms and no evidence between them.

### 34.4 What to do with `force`, pending that

**Prefer deleting the index directory to forcing it.** A cold build of the same
corpus costs the same 26 minutes, produces a store 2.3× smaller, and answers
two more labelled cases. There is no measured respect in which forcing is
better, and there are three in which it is worse.

That is a sharper version of §28.4, which established that forcing restores
nothing a forgotten environment lost. It does not merely fail to help; on this
evidence it damages the index it rewrites. `ReindexParams.force`'s doc string
says what a forced pass costs in time and should say what it costs in recall,
and the three figures a caller now has — seconds incremental, 26 minutes
either way, two cases — are the first set complete enough to write it from.

### 34.5 Not settled

* The mechanism in §34.3, which is the whole question. A tree count and an id
  range read from both stores would separate the three candidates, and
  `store.rs` has `tree_count()` already, unexposed.
* Whether the loss compounds. One forced pass costs two cases; nothing here
  says whether a second costs two more or none.
* Whether a cold build into a *non-empty* directory behaves like the cold
  build or like the forced one. §34.4's advice assumes deleting the directory,
  and that assumption is untested.

## 35. A forced pass does not replace a vector, it adds a second one

§34 got the time, the disk and the recall right and the reason for two of them
wrong. §34.2 attributed a store going 816 MiB → 1.9 GiB to LMDB keeping the
pages the overwritten vectors used to occupy. §34.3 offered three candidate
mechanisms for two lost labelled cases — the id range, the node budget, the
tree count — and declined to pick between them, which was the right instinct
about the wrong three things.

Both stores were still on disk. Counting them answers it in seconds, and the
answer is not any of the four.

### 35.1 Every count is exactly double

`VectorStore::audit` counts the four quantities that have to agree, and
`examples/store --audit` prints them:

| | cold (§32) | forced (§34) |
| --- | --- | --- |
| arroy items | 224,085 | **448,170** |
| rows in the id→chunk map | 224,085 | **448,170** |
| chunks with passages | 88,661 | 88,661 |
| passage ids the chunks claim | 224,085 | **448,170** |
| `next_id` | 224,085 | **448,170** |
| trees | 110 | 91 |
| widest chunk | 3,943 passages | 7,886 |
| ids repeating another id's vector | 3,844, in 134 chunks | **227,929, in 88,661 chunks** |
| claimed ids with no vector | 0 | 0 |

The chunk count is unchanged and every other count doubles. Nothing dangles,
so this is not a half-finished write: the second copy is fully indexed, fully
named by the owner map, and fully claimed by its chunk.

The repeat figure closes the argument arithmetically. The cold store holds
224,085 ids across 220,241 distinct vector values. Double every one of those
groups and the number of ids that repeat a sibling's vector becomes
448,170 − 220,241 = **227,929**, which is the measured figure — exactly, not
approximately. Every chunk in the corpus is in the affected set and none is
missed.

### 35.2 Where it happens

`flush` appends a chunk's new passage ids to the ids it already had:

```rust
let mut all = read_ids(self.passages.get(&wtxn, chunk_id)?);
all.extend(ids);
```

Nothing on that path deletes anything, and `add_item` under a fresh id does
not displace the old one — arroy keys items by id and the counter only
increases. The store's one deletion path is `forget_chunks`, which `reindex`
calls with the chunks of pages the sweep found no file on disk holds.

A forced pass holds every page it started with, and chunk ids are derived from
content, so a forced pass orphans nothing, so nothing is deleted. The two
facts that make `force` safe to re-run — it re-reads everything, and the ids
are stable — are exactly the two that make it duplicate.

In principle this is not specific to `force`: any path that re-embeds a chunk
which already has passages duplicates it. In practice `force` is the only path
that reaches it, because every other one either skips unchanged content (§28,
§33) or folds it, and a page whose content changed gets new chunk ids while its
old ones go through the sweep.

### 35.3 What that does to a search

What is established: the semantic half now spends half its budget on stale
twins, and its budget shrank at the same time. `search_k` defaults to
`n_trees × count`, and the tree count fell 110 → 91 while the items doubled.
On top of that `hits_with` over-fetches `limit × 4` and then collapses hits by
chunk, so a raw window that used to yield up to `4 × limit` distinct chunks now
yields about half as many. Both effects push the same way, and arroy's own
probe falling from 95.2%/70.0% to 91.3%/44.0% is the same thing seen from
inside.

What is not established: that this fully accounts for the two cases. The
measurement that would settle it is the fix — delete a chunk's existing
passages before adding its new ones, force again, and score it. Until then the
size of the effect is attributed and not measured, which is the distinction
§34.3 was right to insist on.

### 35.4 Two tests claim this property and neither checks it

`crates/manpage-index/tests/index.rs` says, in a comment:

> `force` reparses regardless, without duplicating anything.

The assertions under that comment are `forced.updated == 6` and
`stats()?.pages == 6`: the report, and the page count. The fixture is built by
`ManIndex::open` with no `with_semantic`, so there is no vector store there for
anything to be duplicated in. The comment describes the property the test was
written to establish and the test establishes the two numbers that were easy
to reach.

`crates/manpage-embed/tests/store.rs` does attach a real store, and its
`editing_a_page_replaces_its_vectors` claims the property in its *name*. It
asserts that the new text is searchable. It never asserts that the old vectors
are gone, and it never counts the store.

This is §32's defect a second and third time. There,
`batching_does_not_change_a_vector` asserted `dot > 0.9999`, and §31.3 then
cited the name as though the name were the assertion. Here a name says
"replaces" and a comment says "without duplicating", and the property neither
of them checks is the one that broke. A name is not a check and a comment is
not a check — which is easy to agree with and was not enough, three times, to
make anyone write the assertion.

### 35.5 What §34 should have said

§34.4's advice survives and hardens. **Prefer deleting the index directory to
forcing it** was offered as the better of two sound options; it is in fact the
way to avoid a defect. The 2.3× disk is honest — it is two corpora — and the
two lost cases are the visible part of a store half of whose contents answer
for text that was re-read, re-embedded and written again beside them.

§34.5 asked whether the loss compounds. It does, linearly and without bound: a
second forced pass adds a third copy, a third adds a fourth. The 4 GiB
`MAP_SIZE` is about two more forced passes away.

One earlier reading is now wrong in a new way. §31.4 measured the live index at
1,062 MiB against a fresh store's 815 and attributed the 247 MiB to "the
history of every forced pass"; §34.2 called that right in mechanism and four
times too small. Both are wrong. A single forced pass takes a store to 2.3×,
and 1,062/815 is 1.30×, so the live index has had **no** forced pass over it
and the 247 MiB is still unexplained.

### 35.6 Not settled

* The fix, and whether the two cases come back with it. **§36 measures it:
  they do, exactly, and the pass costs sixteen minutes more.**
* §31.4's 247 MiB, which no longer has an explanation.
* The 3,844 ids in the *cold* store that repeat another id's vector within
  their own chunk, across 134 chunks. That is 1.7% of the corpus duplicated
  before any forced pass, and it predates this measurement; identical
  boilerplate repeated inside one section would do it, and so would a
  windowing bug.
* One chunk claims 3,943 passages against a corpus mean of 2.5, which is 1.8%
  of every passage on this host inside a single chunk. Whatever that chunk is,
  nothing has ever looked at it.

## 36. The fix returns the two cases exactly, and costs sixteen minutes

§35.6 asked whether the two labelled cases come back once a chunk's old
vectors are deleted before its new ones are written. They do. Two other
numbers moved that §35 gave no reason to expect, and one of them is the
argument against ever using `force` getting stronger rather than weaker.

A forced pass with the fix, over a fresh copy of the same cold index §32 built
and §34 forced:

| | cold (§32) | forced, unfixed (§34) | forced, fixed |
| --- | --- | --- | --- |
| duration | 1,589.9 s | 1,591.2 s | **2,528 s** |
| `vectors/data.mdb` | 816 MiB | 1.9 GiB | **1.2 GiB** |
| arroy items | 224,085 | 448,170 | 224,085 |
| trees | 110 | 91 | 103 |
| `next_id` | 224,085 | 448,170 | 448,170 |
| repeated vectors | 3,844 / 134 chunks | 227,929 / 88,661 | 3,844 / 134 |
| arroy probe | 95.2% / 70.0% | 91.3% / 44.0% | 94.5% / 64.0% |
| labelled recall at 6 | 82.4% (61/74) | 79.7% (59/74) | **82.4% (61/74)** |
| labelled MRR | 0.627 | 0.621 | **0.627** |
| paraphrase | 55.3%, 0.320 | 55.3%, 0.320 | 55.3%, 0.320 |

> **§49.9.5 reruns the first and third columns' surviving configuration and
> gets the recalls exactly and the MRRs as 0.630 and 0.321.** Both recall
> figures reproduce to the case; neither MRR does, and an outside tester
> read 0.630 and 0.321 too. The discrepancy is not the label edit of
> §49.9.3, which is neutral in all eight cells. **§49.9.6
> resolves it:** the store these columns were measured on no longer exists —
> it was a `cp -Rc` clone, and the live index matches none of the three on
> trees, `next_id` or repeat count — and MRR at three decimals is a property
> of the forest, which the ANN budget alone moves by 0.014 while recall@6
> holds at 61/74.

### 36.1 The two cases come back exactly

Not approximately: 61 of 74 again, and an MRR of 0.627 against 0.627 to three
decimals. The duplication was the whole of what the labelled set could see, so
§35.3's attribution holds — and §34.3's refusal to name a mechanism was worth
the delay, because the mechanism it would have named was not among the three
it was choosing between.

The repeat count is the other equality worth noting. It comes back to 3,844
ids across 134 chunks, which is the cold store's figure exactly. That is the
pre-existing duplication §35.6 flagged, untouched by this: the fix removes the
copies a pass makes and does not touch whatever makes those 134 chunks hold a
repeated vector of their own.

### 36.2 What did not come back

The probe. 94.5% mean against the cold store's 95.2%, and 64.0% worst against
70.0%. Better than the unfixed 91.3%/44.0% and not equal to cold, so something
survives the fix.

The two counts that differ from cold say what it probably is. The tree count
is 103 rather than 110, and `next_id` is 448,170 rather than 224,085 — the
counter advanced through the pass and ids are never reused, so the fixed store
holds its 224,085 vectors in the id range 224,085..448,170 rather than
0..224,085. `search_k` defaults to `n_trees × count`, so 103 trees is a 6%
smaller node budget, and a 0.7pp mean probe difference is about the size that
buys.

Which makes §34.3's first and third candidates — the id range and the tree
count — real after all, as second-order effects that the duplication was
swamping by a factor of five. They were the wrong answer to "where did two
cases go" and they are not nothing. The labelled set cannot see them: at
1.4pp per case a 0.7pp difference has nowhere to show, and the worst-probe gap
of 6pp costs no case either.

### 36.3 Deleting is not free, and force is now slower than cold

1,589.9 s cold, 1,591.2 s forced-and-duplicating, **2,528 s** forced and
correct. The fix costs 937 seconds — fifteen and a half minutes on a
twenty-six minute pass, a 59% increase.

That it costs anything at all is obvious in hindsight and was not predicted
here: §35 treated the missing deletion purely as a correctness defect and said
nothing about what doing it would cost. Deleting 224,085 items one
`del_item` at a time is the obvious candidate for the 937 s, and this
measurement does not separate it from rebuilding trees over a store whose free
pages are now scattered through it. Naming the candidate is not measuring the
split.

So §34.4's advice survives its own correction and gets stronger. The choice is
no longer 26 minutes either way with force costing disk and recall; it is:

* delete the directory and build cold — 26 minutes, 816 MiB, 61 cases
* force — 42 minutes, 1.2 GiB, 61 cases

Force now matches a cold build on everything a caller can observe through the
tools and loses on both of the things it can observe through the filesystem.
**Prefer deleting the index directory to forcing it** has survived being wrong
about why (§34.4), being right for a better reason (§35.5), and the defect
being fixed.

### 36.4 §34.2's mechanism, at its real size

816 MiB → 1.2 GiB. The store still grows by 400 MiB over a pass that ends
holding exactly the vectors it started with, and that growth is §34.2's
explanation — LMDB does not return the pages the deleted vectors occupied —
operating at its true magnitude. §34.2 was not wrong that the mechanism
exists. It was wrong that the mechanism explained the figure: 400 MiB of free
pages, not 1.1 GiB of them, and the other 700 MiB was a second corpus.

A `MAP_SIZE` of 4 GiB is now about seven forced passes away rather than two.

### 36.5 Not settled

* The 937 seconds, split between deleting items and rebuilding trees over a
  fragmented store. A pass over an index with the deletions done and nothing
  to add would separate them.
* Whether a cold build into a directory that already holds an index behaves
  like the cold build or like this, which §34.5 asked and nothing has
  answered. It now matters more: it is the operation §36.3 recommends.
* The 6pp worst-probe gap, which is a tree-shape question and not a recall
  question until some case moves.
* The 3,844 pre-existing repeated vectors in 134 chunks, and the one chunk
  holding 3,943 passages. Both predate every pass measured here.

## 37. §11.4 described a property the code did not have

§11.4 is titled "Progress, throttled by time and not by count" and argues the
case well: a stride in files "fires constantly through a run of cached pages
and goes quiet through the slow ones, which is backwards". That was never
implemented. The *consumer* was throttled by time, in `Progress::tick`; the
*producer* handed it ticks on `done % 100`, a stride in files. A throttle can
only ever remove ticks, so the one that was there could not supply the ones
the producer never sent.

This came out of driving the server over stdio rather than from an open item
in §34.5 or §36.5, the same way §26 found its dead fields: a response read
back against what it claims to be, rather than against a test's expectations.

> **§38.4 is this section's `reports` parameter, read as a schema.** The
> mechanism built here is sound and §38.14 says so after watching 28
> phase-named notifications over 122.9 s. What came with it is §26.5
> republished: `reports` publishes `{"minimum": 0}` with no maximum while its
> real range is 1..=1,000, so `reports: 0` is silently rewritten to 1.

### 37.1 One notification in 124.6 seconds, and it arrived first

A scoped pass with a `progressToken`, counting what reached the client:

| | report | `duration_ms` | notifications |
| --- | --- | --- | --- |
| `/usr/share/man/man7` | `indexed 32`, 203 chunks | 124.6 s | **1** |

The duration is this host on one run and varies widely; see §37.6. What is
not variance is the count.

The one notification said `32 of 32`, about a second in. Two causes, and the
second is the one worth having found:

* **The stride was a count.** 32 pages crosses no multiple of 100, so the
  parse loop reported nothing at all. The host's 16,292 pages reported 162
  times; anything shorter than 100 files reported zero. §11.4's own argument
  applies to this unchanged.
* **The final tick preceded the work.** `progress(total, total)` fired at the
  end of the parse loop. The embedding happens after it — for a pass this
  size entirely inside `semantic.commit()`, which flushes before it builds
  trees. So the pass announced itself finished and then worked for two more
  minutes.

The second is worse than silence. §11.4 says "the last tick always goes out
whatever the clock says, so a caller's final reading is the real total", and
it did: the real total of the phase that costs under 1% of the pass. A caller
watching that cannot distinguish a slow pass from a hung one, which is the
single failure the whole mechanism exists to prevent.

### 37.2 One number cannot carry three phases

A pass is three kinds of work costing two orders of magnitude apart per page:
parsing roff, embedding passages, and the one arroy tree build. `(done,
total)` can describe any one of them and no two, which is why the slow two
were not described.

So a tick now names its phase and counts in that phase's unit — `Parse` in
pages, `Embed` in passages, `Build` the single step — and `Strider` derives
the stride from a target count rather than fixing it, so a pass reports about
as often whatever its size. `commit()` is split: `flush_pending` embeds the
tail and is reported, `commit` builds the trees. It still flushes, so
`commit()` alone remains sufficient and a caller that skips `flush_pending`
loses the reporting and nothing else.

The reporter goes all the way into `bge::encode`'s batch loop. That is the
finest honest granularity — inside `encode_one_batch` the batch is one
forward pass with nothing to subdivide — and the depth is load-bearing rather
than thorough: 567 passages is a single `flush`, so a reporter at the flush
edge would have changed the measured case from one notification to two.

### 37.3 The total had to be asked for, because it cannot be known

`index_pages` reports `(finished, still_to_go)` rather than a running total.
The delta is so the pass owns the striding and an implementation never has to
know how often a caller wants to hear from it. The remainder is the
interesting half: a page's passages are produced from the page, so the
passage count of a pass is not known until its last page is parsed, and the
pass is reporting long before that.

The first attempt extrapolated it — passages so far scaled by the pages left
— and measured as nonsense:

```text
embedding: 32 of 32 passages
embedding: 64 of 64 passages
embedding: 96 of 96 passages
```

Every tick reads as the end of the phase. In a single-batch pass the parse is
already complete when embedding starts, so `pages_parsed == pages_total` and
the extrapolation degenerates to `done`. The retriever holding the buffer
knows the answer exactly and nothing above it does, so it reports it: the
estimator is gone, and with it the question of how wrong it was.

### 37.4 The protocol wants one sequence, and a test said so

MCP requires `progress` to increase for the life of a token. Per-phase
counters restart, so the first version sent `[(1,2), (2,2), (0,1), (1,1)]` and
`tests/server.rs` failed with `progress went backwards` — a test written
before any of this existed, asserting the one property the new shape broke.

The phases are therefore laid end to end at the protocol boundary and nowhere
else: each offset by what the phases before it reached, with the phase and
its own counts in `message`, where a reader wants them anyway. `Tick` stays
per-phase for a Rust caller. Two consequences worth stating, because both are
visible on the wire:

* **`total` grows at a flush boundary** — `2051 of 2051`, then `2115 of
  4133` — because the later pages are not parsed yet. It briefly reads as
  complete. This is the extrapolation's problem in a smaller place, and the
  trade is deliberate: `progress` never moves backwards, and §37.3's
  alternative measured worse.
* **A phase that has begun without finishing anything sends half a unit**,
  clamped so `progress` cannot pass its own total. Announcing the tree build
  is the point — it is the longest step of a cold pass — and it has nothing
  to count.

### 37.5 What a caller gets now

| | pages | wall clock | notifications | of them embed |
| --- | --- | --- | --- | --- |
| `/usr/share/man/man7` | 32 | 105.8 s | 22 | 18 |
| `/usr/share/man/man5` | 191 | 721.0 s | **105** | **100** |

man7 gets 18 rather than 100 because **the batch is the floor**: the stride
is 599/100 = 6 passages, the encoder finishes 32 at a time, so every batch
reports and 567 passages is 17.7 batches. The target is an upper bound, not a
promise.

man5's 100 is not the arithmetic it looks like, and the wire shows why. The
stride is recomputed from the total known at the time, and that total grows
with each flush (§37.4), so it is coarser later in the pass:

| flush | `total` then | stride | reported | increments seen |
| --- | --- | --- | --- | --- |
| first | 2,051 | 21 | **65** | `+32`, then a `+3` remainder |
| second | 4,133 then 4,236 | 42 | **35** | `+64`, with `+34`/`+39` at the edges |

65 and 35 is exactly 100, but not by the arithmetic the target suggests: it
is two differently-strided flushes, each ending on a short tick where its
buffer ran out. The increments are the giveaway — every batch through the
first flush, every other one through the second, because the stride doubled
when the total did. Hitting the target on the nose here is luck, and a third
flush would have overshot it.

The parse phase shows 2 to 3 reports in both, because it is fast enough that
§11.4's 500 ms throttle collapses it — that throttle finally doing the job it
was written for.

`reindex_man_pages` takes `reports`, clamped to `1..=1000` and echoed, the
bargain `max_chars` already strikes (§26.5, §30.5):

| asked | echoed | embed notifications |
| --- | --- | --- |
| 5 | 5 | 6 |
| omitted | 100 | 18 |
| 100000 | **1000** | 18 |

The last row is the one to read. The clamp is in the response rather than
inferred from the silence, and the batch floor accounts for the rest: a
caller who asks for a hundred thousand reports is told the server will send
at most a thousand, and receives eighteen.

### 37.6 Not settled

* **None of the wall clocks here is a baseline.** The same 32-page pass
  measured 124.6 s, then 105.2 s and 105.8 s, then 80 s three times in a
  row, on one host and one backend across a change that only added
  reporting. The spread is a third of the figure and the change cannot
  account for any of it, so these numbers are good for counting
  notifications and worthless for comparing passes. §32's checkpoint series
  is the instrument that would settle it; §37.1's 124.6 s should be read as
  "two minutes", not as a measurement.
* Whether `total` growing at a flush boundary is worth avoiding. Counting
  passages for the whole pass up front would cost a second parse of every
  page, to make a progress bar monotonic in its total as well as in its
  count. Probably not worth it, but the parse has never been timed apart
  from the pass that contains it, so it has not been priced at all.
* The embed floor is `BATCH` in `bge.rs`, which is 32 and chosen for the
  encoder rather than for reporting. Nothing has asked whether the two want
  the same number.
* `reports` is per phase, so a caller asking for 100 can receive 300. The
  alternative is a budget split across phases by cost, which needs a cost
  model the pass does not have until it is over.

## 38. A cold index blames the caller, a page read is bounded at 0.34% of itself, and a third of the tool schema is this file

§26 read the surface back from a client. This section reads it back as the
*model* reads it: the text that arrives at `initialize`, the schemas a model
plans a call from, the first call it makes, and what each response lets it
conclude. That is a different instrument from §26's, and it found a different
class of thing — not dead fields but true sentences in the wrong place, and
fixed defects that never reached the door beside the one they were fixed in.

Three of the twelve findings below are earlier findings of this project,
unrepaired in a sibling path or republished by the change that fixed
something else. §26.4's bound did not reach the resource that shares its text
(§38.3). §26.5's unpublished range came back on the parameter §37 added
(§38.4). §19's accepted-and-discarded parameter survives on the one tool with
no parameter struct to deny with (§38.5). §24.4 concluded that defects hide
where the instruments are not pointed; this is the same conclusion with the
word *sibling* in it, and §38.15 argues it is cheaply mechanisable.

### 38.1 What was driven, and in which configuration

Two release binaries, both built from `062b573`, the commit
`search_man.build` echoes. §25.9's rule is three configurations; two are
enough here because nothing below is behind `cfg(have_rerank_model)`.

| binary | `cfg(have_onnx_model)` | how |
| --- | --- | --- |
| `manpage-mcp-server-nomodel` | unset | a fresh worktree's `models/` holds only `README.md` |
| `manpage-mcp-server-model` | set | the encoder symlinked in from the main checkout for the run, then removed |

Four indexes, so that nothing wrote to the live one:

| index | contents | built by |
| --- | --- | --- |
| clone of the live index | 16,292 pages, 114,814 chunks, 16 environments | the host's own history |
| 34-page fixture | `/usr/share/man/man7` + `tar.1`, `ls.1`, `cp.1` | `manpage-mcp-server-model` |
| the same corpus again | 34 pages, 227 chunks, **0 vectors** | `manpage-mcp-server-nomodel` |
| empty directory | nothing | nothing |

The live index was cloned with `cp -Rc` — APFS copy-on-write, so 1.3 GB in
11 ms — which is the cheap answer to §30.9's "the live index is read-only for
this change and running a server against it would open its sqlite file for
writing". It is read-only no longer; it is copied, and §26.3's `java -XX` is
measurable again (§38.8).

Host throughout: `arm64` macOS, the machine whose manual §26 and §37 measured
— the same 16,292 pages and 16 environments, which is what identifies it here;
neither of those sections names its hardware and this one cannot name it for
them.

### 38.2 The first call a model makes on a cold index blames the caller

> **§41.6 settles this, and not by choosing a code.** §38.10 draws the
> distinction this subsection needed: a cold index is a tool that ran and
> failed, which is the case `isError: true` is reserved for, and the
> resource door keeps `-32002`. The three candidate codes §38.16 weighs
> were answers to the wrong question. Nothing is built yet.

An index that has never been reindexed:

| call | answer |
| --- | --- |
| `search_man{query:"tar"}` | `-32602 no environment named host` |
| `get_man_section{name:"tar"}` | `-32602 no environment named host` |
| `lookup_flag{name:"tar", flag:"-x"}` | `-32602 no environment named host` |
| `get_see_also{name:"tar"}` | `-32602 no environment named host` |
| `resources/read man://1/tar` | `-32602 no environment named host` |
| `list_environments{}` | `{"environments": []}` |
| `resources/read man://index/stats` | `pages: 0, chunks: 0, environments: 0` |

Five of the seven doors a model has are shut, and the error names
`environment` — an argument none of those five calls sent. `invalid_params`
is the protocol's way of saying the caller got a parameter wrong, and §19's
whole argument for preferring it is that *the server knows the caller is
wrong*. Here it does not: the caller is correct and the server is empty.

The two honest answers are the two a model is least likely to ask for first.
`list_environments` returning an empty array is unambiguous and nothing
points a caller at it; `man://index/stats` says `pages: 0` and the
`INSTRUCTIONS` mention it only as the place the build is carried.

Nothing tells a caller the index has to be built. `INSTRUCTIONS` never says
so, and `reindex_man_pages`'s description — "Re-walk the manual and **update**
the index. Incremental by default" — reads as maintenance to a reader who has
no index to update. So the recovery is available, costs one call, and is
described in the vocabulary of a thing that has already happened.

This is the worst finding in the section because it is the only one that
costs a caller the whole server rather than one answer, and because the
failure teaches the wrong lesson: a model told `invalid_params` about an
argument it did not send will try other arguments.

### 38.3 §26.4's bound did not reach the door beside it

> **§39.2 fixes this.** The budget is named once, in `fit_lists`, and both
> doors call it: `man://1/zshall?max_chars=200` returns 756 characters rather
> than 9,881, and the `_meta` says `truncated: true` with the 154 headings and
> 60 cross references it dropped. The *default* read is unchanged at 9,881,
> because at 8,000 characters the lists fit — the defect was that a small
> budget did nothing, not that the default was large.

`get_man_section` and `man://{section}/{name}` return the same text through
two doors. §26.4 found that the budget governed the bodies and not the lists,
§30.5 fixed it, and the fix went to the tool.

Live index clone, `manpage-mcp-server-nomodel`, one run:

| read | chars of text | `_meta` / fields |
| --- | --- | --- |
| `man://1/zshall` | 9,881 | `max_chars: 8000, truncated: false, omitted_chars: 0` |
| `man://1/zshall?max_chars=200` | **9,881** | `max_chars: 200, truncated: false, omitted_chars: 0` |
| `get_man_section{name:"zshall", max_chars:200}` | 707 | `truncated: true, omitted_headings: 154, omitted_see_also: 60` |
| `man://1/tar?max_chars=50` | 1,651 | `max_chars: 200, truncated: false` |
| `man://1/tar?max_chars=999999` | **1,651** | `max_chars: 40000, truncated: false` |

`SectionRequest.max_chars` reaches the bodies, which for zshall is 34
characters, and `render_page` then prints the 170-entry `## Headings` list,
the `## Also in` list and the 60-entry `## See also` list with no budget at
all. 34 of 9,881 is 0.34% — §26.4's own figure for the defect it was named
for, in the sibling path, to the second decimal.

Two things make this worse than §26.4 was. The `_meta` says
`truncated: false, omitted_chars: 0`, so the response positively asserts that
nothing was left out, which §26.4's `truncated: false` also did — but §24.3
put that `_meta` there specifically so a program could branch on truncation
instead of reading a parenthesis, and it is now a machine-readable false
statement rather than a prose one. And the clamp echo works perfectly:
`?max_chars=50` reports `200` and `?max_chars=999999` reports `40000`, so
§26.5's fix is present and honest about a number that governs 2% of what
arrived.

`INSTRUCTIONS` states the equivalence outright: "A read is bounded the way
`get_man_section` is — 8,000 characters of body by default". The clause "of
body" is exactly accurate and the clause before it is false, which is the
most expensive way to be half right: a caller reading the sentence takes the
equivalence and the qualifier reads as a restatement of it.

### 38.4 §26.5's unpublished range came back on the parameter §37 added

> **§39.3 fixes this,** and the repair turned up the reason nobody caught it:
> the test asserting §26.5's property enumerated exactly the three parameters
> §26.5 had fixed.

`reports` arrived with §37 and #22. Its schema, read out of `tools/list`:

| parameter | published schema | real range |
| --- | --- | --- |
| `search_man.limit` | `{"minimum": 1, "maximum": 20}` | 1..=20 |
| `get_man_section.max_chars` | `{"minimum": 200, "maximum": 40000}` | 200..=40,000 |
| `lookup_flag.max_chars` | `{"minimum": 200, "maximum": 40000}` | 200..=40,000 |
| `reindex_man_pages.reports` | **`{"minimum": 0}`** | **1..=1,000** |

Measured against the fixture: `reports: 0` is echoed back as `1`,
`reports: 5000` as `1000`. §26.5's own words for the three rows above it,
before they were fixed, apply to the fourth unchanged: "The numbers are in
the prose descriptions and absent from the machine-readable part, so a caller
that validates against the schema sends legal values the server does not
honour." It called that "a bound applied and not advertised, in the one place
a program would look."

The range is stated in `reports`'s own description, which is 716 characters
long and argues carefully for why the bound is per phase. §26.5's lesson was
not that the bound should be documented; it was that prose is not where a
validating client looks. The repair is one `#[schemars(range(min = 1, max =
1000))]`, and the three parameters it would be copied from sit in the same
file — which is the part worth recording. This is not a defect that needed
finding twice.

### 38.5 §19's discarded parameter survives where there is no struct to deny with

> **§39.4 fixes this.** `list_environments` now takes an empty
> `deny_unknown_fields` struct and refuses the argument it cannot honour. It
> did not gain an `environment` filter; §39.4 says why not.

| call | result |
| --- | --- |
| `list_environments{}` | 16 environments |
| `list_environments{environment:"node-v20.18.0"}` | **16 environments**, `isError: false` |
| `list_environments{nonsense:1, environment:"xxx"}` | **16 environments**, `isError: false` |
| `forget_environment{name:"x", nonsense:1}` | refused: unknown field `nonsense`, expected `name` |
| `register_environment{name:"x", roots:["/usr"], nonsense:1}` | refused: unknown field `nonsense`, expected `name` or `roots` |
| `get_see_also{name:"tar", nonsense:1}` | refused: unknown field `nonsense`, expected one of `name`, `section`, `environment` |

`list_environments` is the one tool that takes no `Parameters<T>`, so
`deny_unknown_fields` — which §19 added to every parameter struct and §26.12
confirmed works — has nothing to attach to. rmcp drops the arguments and the
tool runs.

The reason this is a finding and not a curiosity is which argument it drops.
`INSTRUCTIONS` says "Every tool takes an optional `environment`". Three of
the eight do not (§38.13), and on this one the claim is worse than false: the
argument is accepted, discarded, and the answer silently widens from one
environment to sixteen. That is §19's failure mode — "a rejected call is a
bug report, and an ignored one is a wrong answer" — reached by following the
server's own instructions.

### 38.6 Two resources of one process disagree about whether the semantic half exists

> **§41 settles this.** `semantic` is replaced by a `retrieval` mode
> derived once in `Index` and read by both doors, so the disagreement this
> subsection is named for cannot be constructed. §41.5 answers the closing
> sentence here — where `vectors` is unreadable, the answer does not depend
> on it. Nothing is built yet.

`SearchOut.semantic` and `man://index/stats` both speak to whether a prose
question can be answered semantically. They contradict each other in both
directions.

| index | process | `man://index/stats` | `search_man.semantic` |
| --- | --- | --- | --- |
| live clone, fully embedded | no-model | `embedding_model: "bge-small-en-v1.5"`, `semantic_recall.mean: 0.939`, `worst: 0.64`, `vectors: null` | **`false`** |
| 34-page corpus, **0 vectors** | model | `embedding_model: "bge-small-en-v1.5"`, `chunks: 227`, `vectors: 0` | **`true`** |

Row one is §30.8's open item, which filed it as "`man://index/stats` still
reports an embedding model and a semantic recall this process may not be able
to reproduce, and that is `resources.rs`. Both are outside these files." It
is measured now, and "may not be able to reproduce" is too soft: the process
reporting 93.9% recall over a 50-deep window cannot perform a single
semantic retrieval, and says so in the next response.

Row two is new and it is the one that misleads. `semantic`'s description
reads "False when this build has no embedding model, so only the lexical half
answered", from which a caller takes `true` to mean both halves answered. The
field is `Index::has_semantic()`, which is `manpage_embed::open_semantic()`
returning `Some`, which happens whenever `cfg(have_onnx_model)` is set —
`VectorStore::open` is called and its contents are never consulted. So
`semantic: true` means *this process could embed a query*, not *anything
answered*. The configuration that separates the two is this project's own CI
shape: a corpus indexed by a checkout with no weights, served by one with
them.

`vectors` is the field that would settle it, and it is `null` in the process
that needs the answer and a number in the process that does not — because
counting the store needs the store open, which needs the model. The honest
field is unreadable exactly where it matters.

### 38.7 A completion for `{heading}` ignores `{section}`, and §29.5's blocker has expired

`complete` dispatches on the argument's name, with a documented argument for
why: "the names those templates bind — `section`, `name`, `heading` — are the
same names the tools take, so the reference adds nothing to decide with."
That is sound for choosing *which* completer runs. The completer it chooses
then ignores a resolved argument that is available and load-bearing.

Completing `man://{section}/{name}/{heading}`, live clone:

| `context.arguments` | values |
| --- | --- |
| `{name:"tar"}` | `BUGS`, `BUGS, IDEAS, FEEDBACK`, `CATEGORY`, `COMPATIBILITY`, `DESCRIPTION`, `ENVIRONMENT`, `EXAMPLES`, `EXIT STATUS`, `HISTORY`, `KEYWORDS`, `NAME`, `OPTIONS`, `SECURITY`, `SEE ALSO`, `STANDARDS`, `SYNOPSIS` |
| `{name:"tar", section:"1"}` | identical |
| `{name:"tar", section:"n"}` | identical |

Reading each back as `man://1/tar/<value>`: **three of sixteen fail.**
`CATEGORY`, `KEYWORDS` and `BUGS, IDEAS, FEEDBACK` are headings of `tar(n)`,
the Tcl page. `complete_headings` takes `name` and `environment` out of
`context.arguments` and never `section`, so a client that has already filled
in `{section}` — which is the only way it reaches the `{heading}` argument of
this template — is offered values that cannot complete the URI it is building.
Per-environment completion was argued for on exactly this ground: "`node(1)`
means a different page in each toolchain, and offering every environment's
names at once would be a list nothing can act on." The same sentence holds
for sections of one name, and `section` is in the same map the code already
reads twice.

§29.5 is the other half, and it needs a correction. It says completing
`{heading}` "offers `EXIT STATUS`, with a space in it, which cannot be pasted
into the URI the completion is for". It can:

| URI | read |
| --- | --- |
| `man://1/tar/EXIT STATUS` | **OK** |
| `man://1/tar/SEE ALSO` | **OK** |
| `man://3pm/NetAddr::IP::Lite/EXPORT_OK` | `-32002 … it has … EXPORT%5FOK` |
| `man://3pm/NetAddr::IP::Lite/EXPORT%5FOK` | OK |

`decode_heading` maps `_` to a space and leaves a literal space alone, so the
unencoded completion for a space round-trips by accident. The case that
actually breaks is a heading carrying a literal `_`, `%` or `?` — §29.3's
1,142 colliding headings — and §29.5 named the one example that works. The
finding stands and its instance was wrong, which is §30.11's shape: naming a
failure mode is not an instrument for it.

What has changed since §29.5 is its reason for standing: "it is not fixed
here because another branch owns that file; the fix is small now that there is
a codec to call." Both clauses have expired. `lib.rs` is nobody's branch now,
and `manpage_parser::uri::encode_heading` is on main and called three times in
`resources.rs` — including by `no_such_section`, which lists a page's
headings *encoded* in the error a caller gets for pasting an unencoded one.
The server corrects the mistake in the error message and makes it in the
completion.

### 38.8 §30.9's arithmetic, measured: the budget governs 57% of the payload

§30.9 left `java -XX` unmeasured and said so plainly: "the arithmetic says
186 entries averaging 389 characters should come back as about twenty
entries, and arithmetic is not a measurement." Live clone,
`manpage-mcp-server-nomodel`, one run:

| `max_chars` | entries | body chars | `structuredContent` | whole JSON-RPC frame | `truncated` | `omitted_matches` |
| --- | --- | --- | --- | --- | --- | --- |
| 200 | 2 | 198 | 686 | 1,556 | `true` | 184 |
| default 8,000 | 29 | 7,994 | 13,432 | **27,812** | `true` | 157 |
| 40,000 | 168 | 39,992 | 71,266 | **147,372** | `true` | 18 |

The arithmetic was close on the count — 29 rather than twenty — and the bound
reports itself correctly at every budget. What it does not do is what §30.4
claimed for it: "Keeping an entry's metadata only when its body was kept
bounds the two together, so this budget governs the response rather than a
part of it." Metadata is 5,438 of 13,432 characters at the default, so the
budget governs 57% of the structured payload — better than §26.4's 0.3% by
two orders of magnitude, and not the whole.

The wire is the part worth recording. §26.11 found that every payload crosses
twice — rmcp sends the same JSON as a `content` text block *and* as
`structuredContent` — and that doubling is what turns a 40,000-character
budget into a 147,372-byte frame. §26.3's reported defect, the one that made
this tool take a budget at all, was 72,408 characters. A caller that reads
the schema, sees `maximum: 40000`, and asks for the documented ceiling now
receives twice the thing that was filed as the defect.

The same shape, smaller, on the tool §30.5 fixed: `get_man_section{name:
"zshall"}` at the default is 34 characters of body, 4,721 of lists, 10,704 of
`structuredContent` and a 22,729-byte frame. Every bound in it reports
honestly; the response is 669× its own body.

### 38.9 `near` is empty by construction for the flags callers mistype most

> **§43 fixes this, and keeps both floors.** The queries the floors exclude
> got a prefix rule of their own and the response got the two fields this
> subsection says it lacked: `near_found` and `near_by_prefix`. `-f` on
> `g++-16` now answers `near_found: 828`, which is what separates it from a
> page with nothing to offer. The closing suspicion about `flag: ""`
> survives, narrowed from one answer in five to one in two (§43.7).

| call | answer |
| --- | --- |
| `lookup_flag{name:"g++-16", flag:"-f"}` | `page_found: true, exact: [], near: [], omitted_matches: 0, truncated: false` |
| `lookup_flag{name:"g++-16", flag:"-fno-rtti"}` | `exact: 1` |
| `lookup_flag{name:"rsync", flag:"--bwlimits"}` | `near: 1` |
| `lookup_flag{name:"rsync", flag:"--"}` | `page_found: true, exact: [], near: []` |
| `lookup_flag{name:"tar", flag:""}` | `page_found: true, exact: [], near: []` |

The first row is the finding. §26.13 counts `g++-16` at 3,099 documented
flags, hundreds of them beginning `-f`, and the response is
indistinguishable from the fourth and fifth rows — from a page with nothing
to offer, and from a query that is not a flag.

The mechanism is read rather than run, and it is arithmetic on two constants
in `meta.rs`. `CONTAINMENT_FLOOR` is 3 and the test is
`min(len(bare), len(other)) >= 3`, so containment cannot fire for a query of
one or two bare characters whatever is stored. `edit_budget(n)` is
`min(n/4, 3)`, which is 0 for n ≤ 3, so only distance 0 survives — and
distance 0 is the exact match that already failed before `near_flags` was
called. Therefore: **for any flag of two bare characters or fewer with no
exact match, `near` is provably empty.** `-f`, `-x`, `-l`, `-v`: the kind of
flag a manual documents most and a caller asks for most.

Both floors were measured and §11.6 records the measurement, and both are
right for what they were measured against — an unfloored containment makes
every single-letter flag a hit for any query containing that letter. The
defect is not the floors; it is that `lookup_flag`'s description promises
"when there is no such flag it offers the flags on that page that resemble
it" for a case where it structurally cannot, and that the response has no
field to say so. `exact: []` beside `page_found: true` is documented as "how
this tool says there is no such flag" and `fit_flags` is careful that a bound
can never produce it; the near-miss floors can, and nothing guards that.

§26.13 suspected `flag: ""` should be `invalid_params` and could not
construct a caller reaching it by accident. It is confirmed as behaviour here
and the suspicion is still a suspicion: a caller reaching `-f` by accident is
easy, and the two share one indistinguishable answer.

### 38.10 A caller's mistake arrives on two channels, and `-32602` means three things

> **§41.6 takes the second half of this.** Row seven — "this server has no
> index" on `-32602` — moves to the `isError` channel this subsection
> identifies. The first three rows, the argument mistakes arriving with no
> code, are rmcp's own behaviour and stay open.

| call | channel |
| --- | --- |
| `search_man{query:"tar", limit:"6"}` | `result{content:[text], isError: true}`, **no code** |
| `search_man{}` (missing `query`) | `result{content:[text], isError: true}`, **no code** |
| `search_man{query:"tar", Sections:["1"]}` | `result{content:[text], isError: true}`, **no code** |
| `tools/call "no_such_tool"` | `-32602 tool not found` |
| `search_man{query:"tar", environment:"nope"}` | `-32602 no environment named nope` |
| `search_man{query:""}` | `-32602 the query has no searchable terms` |
| `search_man{query:"tar"}` on an empty index | `-32602 no environment named host` |
| `resources/read man://1/nosuchpage` | `-32002` |
| `resources/read man://1/tar?foo=1` | `-32602` |

The first three are the three commonest mistakes a model makes — a wrong
type, a missing required field, a misspelled field name — and they are the
three that do not arrive as protocol errors. 2025-11-25 keeps invalid tool
arguments on the JSON-RPC error channel and reserves `isError: true` for a
tool that ran and failed; these ran nothing and report no code at all. §26.12
recorded that "`deny_unknown_fields` works and the error names the
alternatives, which is better than most of this surface's prose" — the
message is as good as that says and it is delivered on the channel for
something else, which §26 had no reason to look at because it was reading
message text.

The other direction is the same defect mirrored. `-32602` carries "your value
is wrong" (rows 5 and 6), "that tool does not exist" (row 4, which is rmcp's
choice and should be `-32601`), and "this server has no index" (row 7, §38.2).
A caller cannot branch on it, so the question §19 settled for parameter
*names* is open for parameter *kinds*: the code says a caller is at fault and
is wrong about that one time in three.

The resource path does keep its codes apart, and §26.12 was right to say so;
rows 8 and 9 are `resource_not_found` and `invalid_params` exactly as §11.2
intends.

### 38.11 Thirty-two kilobytes of prose before the first answer

> **§45 splits it,** and the split is `///` into `//` rather than either form
> proposed below: the rustdoc *is* the published description, so there is no
> second text to drift. 8,947 characters of provenance and five unresolvable
> links to none, `tools/list` 30,319 bytes to 25,385, every field keeping a
> description. §39.7's objection to the attribute form was sound and
> inapplicable.

The doc comments on the parameter and output structs are published verbatim
as JSON Schema `description`. They are therefore the most-read text in the
project after `INSTRUCTIONS`, and they are written for a reader of this file.

| | chars |
| --- | --- |
| `instructions` at `initialize` | 3,673 (596 words) |
| `tools/list`, compact JSON | 28,881 |
| — of which `inputSchema` | 7,399 |
| — of which `outputSchema` | 19,030 |
| — paragraphs citing a DESIGN § or a rustdoc link | **8,417 (31.8% of schema bytes)** |
| unresolvable rustdoc links (`[`SectionOut::build`]` and kin) | 7 |

Longest single field descriptions:

| field | chars |
| --- | --- |
| `get_man_section.outputSchema.environment` | 1,076 |
| `search_man.outputSchema.hits[].chunk_uri` | 1,064 |
| `get_man_section.inputSchema.max_chars` | 969 |
| `search_man.outputSchema.sections_not_in_index` | 718 |
| `reindex_man_pages.inputSchema.reports` | 716 |
| `search_man.outputSchema.build` | 705 |

The last row is §26.10's: it named "a `build` that spends 705 characters
explaining a past incident" as the contrast case for a `score` with no
description at all. `score` was given its description, the 705 characters
were left, and §30.3's attribution work then put `build` on three more tools
— by reference, which is the cheap form, but the references are
`[`SectionOut::build`]` and a model cannot resolve one. `get_see_also.build`
reads, in full: "The commit this server was built from. See
[SectionOut::build]."

Every number here is a cost a caller pays once per session and cannot decline,
and §6's claim for the surface is "small, orthogonal, token-frugal". The
responses are frugal. The catalogue is 32.5 KB, about 8,000 tokens, a third
of it the history of its own repairs.

The repair is not "write less". §26.6's two sentences about
`sections_not_in_index` are what make the field usable and they belong in the
schema. What does not is the paragraph after them explaining which section
measured the defect and which decision reversed it — the *provenance*, which
is this file's job. A `#[doc(hidden)]`-style split, or a `schemars` attribute
carrying a short description beside the long rustdoc one, would cut the 8,417
characters without losing a sentence a caller uses.

### 38.12 Five smaller things, measured

> **§39.6 fixes two of these five.** The worked example is now
> `man://1/tar/EXIT_STATUS`, which reads, and `search_man`'s description no
> longer promises a URI for every hit. `man://banana/tar`, `ReindexOut`'s
> missing `build` and `register_environment`'s relative path stand, as do the
> three §1 claims and the header's protocol version. The `mount(8)` example in
> §7 is left as it was written; this note is the correction.

* **The published template's own worked example does not exist on this host.**
  `man://8/mount/EXIT_STATUS` appears in `resources.rs`, in the
  `resources/templates/list` description a client reads, and in §7. Reading
  it: `-32002 mount(8) has no such section; it has NAME, SYNOPSIS,
  DESCRIPTION, SEE_ALSO, BUGS, HISTORY`. macOS's `mount(8)` documents its
  exit status inside `DESCRIPTION`. The example is doing the one job an
  example has — showing the underscore convention — and a model that follows
  it gets a not-found on its first read.
* **`man://banana/tar` says the page does not exist.** The answer is
  `-32002`, "this host's manual has no page named `tar`" — and `tar` is
  installed. This is §26.6's confusion — "a caller is told `tar` is absent
  because it misspelled a section" — in the resource path, where §30.6's
  `sections_not_in_index` cannot reach because a read has no field to put it
  in. The error text is the place: it could say which half is wrong, which is
  what §11.2 asks of an error and what `no_such_section` already does.
* **`ReindexOut` carries neither `build` nor `environment`,** and six of its
  ten fields — `indexed`, `updated`, `skipped`, `failed`, `scope`,
  `duration_ms` — have no description at all. §30.3's argument for putting
  `build` on the page tools was that "a caller that recorded a
  `get_man_section` answer could not attribute it to a commit". §31 through
  §36 are six sections of recorded reindex numbers; this is the one response
  whose entire purpose is to be written down and compared later, and it is
  the one that cannot be attributed. A caller also cannot learn from the
  schema what distinguishes `indexed` from `updated`, or that `scope` is the
  environment name — `null` when `paths` were given, `"probe"` when
  `environment` was.
* **`search_man`'s description still promises the URI §27 withdrew.** It
  reads "Returns ranked chunks with a snippet and a readable URI for each";
  with `environment` set, every `chunk_uri` is `null`. §27 withdrew the
  promise from the field, where it is now explained in 1,064 careful
  characters, and left it in the 194-character sentence a model reads before
  deciding whether to call the tool at all.
* **`register_environment` stores and echoes the caller's relative path.**
  `register_environment{name:"probe", roots:["./corpus"]}` answers
  `roots: ["./corpus"]`, and `list_environments` then prints it beside
  discovered environments reporting absolute roots. The validation §26.12
  praised is `root.is_dir()`, resolved against a working directory the server
  never names in any response.

Two things in §1 that the built server does not do, both found by asking it:

* `logging/setLevel` is `-32601` and no `logging` capability is declared;
  `notify_log_message` appears nowhere in the workspace. §1's first bullet
  offers "`stderr` **or** MCP logging notifications" as the two routes for
  diagnostics. There is one.
* The `rmcp` dependency is `features = ["server", "transport-io"]`. There is
  no Streamable HTTP transport compiled in, so §1's second bullet — optional,
  `127.0.0.1`, DNS-rebinding validation on — describes a configuration that
  cannot be selected. "Optional" may be doing the work of "planned"; it does
  not read that way beside three bullets describing what is there.

And one in the header: it targets MCP `2026-07-28`. Asked for a version it
does not know, the server answers `2025-11-25`; asked for `2024-11-05`, it
echoes it back. `2025-11-25` is the highest version this binary will name, so
the target names an intention and the table under it does not say so.

### 38.13 Every claim in `INSTRUCTIONS`, checked

> **§39.5 rewrites all four claims.** It cost 1,128 characters of the
> most-read text in the project — 3,673 to 4,801 — which is §38.11's
> complaint about volume pulling directly against this subsection's about
> truth.

Nothing tests this text and it is the most-read in the project, so it was
checked clause by clause. Four claims are false or overstated.

| claim | status |
| --- | --- |
| "A read is bounded the way `get_man_section` is" | **false** — §38.3 |
| "Every tool takes an optional `environment`" | **false** — `list_environments`, `register_environment` and `forget_environment` do not, and on the first the argument is taken and discarded (§38.5) |
| "Heading matching is tolerant of spelling, so `exit codes` finds `EXIT STATUS`" | **the example holds, the generalisation does not** |
| "An empty answer says whether your filter or your words were the reason" | **true for one case of three** |

The heading claim is the one a model acts on. Matching is
`manpage_parser::headings::alias`, a twenty-entry table of synonyms, and nothing
in it is spelling tolerance:

| `headings` asked for | result |
| --- | --- |
| `["exit codes"]` | `EXIT STATUS` returned — the documented example |
| `["OPTIONSS"]` | `headings_not_found`, `sections: []` |
| `["flags"]` | `headings_not_found`, `sections: []` |
| `["command line flags"]` | `headings_not_found`, `sections: []` |

`COMMAND LINE OPTIONS` is in the table and `COMMAND LINE FLAGS` is not, so
the behaviour is sharply discontinuous across spellings a model treats as
synonyms. Each miss costs a 4.8 KB response of `see_also` and
`available_headings` the caller did not ask for, which is §38.8's shape
again. The phrase "tolerant of spelling" should be "folds the commonest
synonyms", and `headings_not_found` — which works, and is §26.6's good fix —
is what makes the miss recoverable in one more call.

The empty-answer claim is stated unconditionally and holds only for a lone
bogus section value:

| call | hits | `sections_not_in_index` |
| --- | --- | --- |
| `{sections:["banana"]}` | 0 | `["banana"]` |
| `{sections:["banana","1"]}` | 6 | `[]` |
| `{headings:["NOSUCHHEADING"]}` | 0 | `[]` |
| `{headings:["NOSUCHHEADING","NAME"]}` | 6 | `[]` |
| `{query:"qwertyuiopasdfgh"}` | 0 | `[]` |

Rows two to four are §30.8, which left both halves standing with a cost
argument this section does not dispute. What §30.8 did not do is weaken the
sentence in `INSTRUCTIONS` that promises the unimplemented half. Rows three
and five are byte-identical, which is the state §26.6 described and set out
to end.

The rest of the text checks out, including the parts that were hardest to get
right: the `chunk_uri`-only-without-`environment` rule, the `?max_chars=`
grammar and its 200..=40,000 clamp, `_meta` truncation reporting on a read,
both budget echoes, the three-phase progress description, and `build` and
`environment` on the four page tools.

### 38.14 What was checked and found sound

§26.12's reason for having this subsection holds: a critique that lists only
defects misrepresents the surface.

* **§37's progress mechanism is right and I could not fault it.** A 34-page
  forced-equivalent pass on the fixture, `manpage-mcp-server-model`, with a
  `progressToken`: 122.9 s, **28 notifications**, every one naming its phase
  and counting in that phase's own unit, `progress` monotonic throughout,
  `total` growing at the phase boundaries exactly as §37.3 says it would
  (34 → 787 → 788), and the half-step for a phase that has begun without
  finishing anything visible on the wire as `787.5`. The 12-second gaps late
  in the embed phase are `BATCH`, which the `reports` description names as
  the real floor. §37.1's single notification is comprehensively gone.
* **§26.14's two proposed round-trip properties hold on the live corpus.**
  "Take the `chunk_uri` of every hit a labelled-set query produces and read
  it; take every URI a page resource prints in its `## Headings` list and
  read it." Fifteen prose queries at `limit: 20` produced 300 non-null
  `chunk_uri` values and all 300 read back; 60 pages sampled from those hits
  printed 649 URIs across `## Headings`, `## Also in` and `## See also`, and
  all 649 read back. §29.5 said the round trip was "still only checked one
  way round"; it is checked both ways here and it passes.
* **§26.13's dangling `extends` does not reproduce on a real host.** Sixteen
  environments on the live clone and every `extends` resolves. It reproduces
  immediately on a scratch index — `s-716889084728` claiming
  `extends: "system"` with no `system` in the list — which is manpath
  discovery reading the shell environment, exactly as §26.13 guessed. The
  item can close as a scratch-index artifact.
* **The resource path's error taxonomy is the best thing on the surface.**
  `-32002` for a resource that does not exist, `-32602` for a parameter
  carried with one that does, `man://index/stats` refusing parameters rather
  than ignoring them, and `no_such_section` listing the page's headings
  *encoded* so a caller can paste one. §11.2 asked that an error say which
  half is wrong and what would be right instead, and this is the one place
  that does both.
* **The §26.6 and §26.5 fixes work as published.** `sections_not_in_index`
  separates a bogus section from a missed query, `headings_not_found` names a
  heading the page does not have, both `max_chars` echoes make a clamp
  visible from one response, `limit` echoes the applied value, and §26.7's
  path validation refuses `/no/such/dir` and a file where a directory was
  expected with the reason stated.
* **The discovered-environment guards hold on both tools** (§26.1), with
  errors that say what to do instead, and `forget_environment` on a name that
  was never there is `forgotten: false` with a note, not an error.
* **A search hit's `heading` feeds `get_man_section`'s `headings` unchanged.**
  This is the two-call path `INSTRUCTIONS` recommends and it was worth
  checking rather than assuming; three hits, three single-section responses,
  `headings_not_found` empty each time.

### 38.15 Taste, and what this does not call a defect

> **§43.6 removes the fourth bullet's duplication.** `NEAR_MATCHES_MAX` is
> gone; `near_flags` caps the list once and publishes what it found before
> capping, which a second cap would have made ambiguous.

Not ranked above because a caller is not misled by any of them:

* `register_environment` upserts with nothing in the response saying whether
  it created or replaced. The code comment argues correctly that replacing is
  how a caller corrects a tree's roots; `forget_environment` has `forgotten`
  and this has no `replaced`.
* `complete_sections` is a case-sensitive `starts_with` — `"3g"` offers
  nothing, `"3G"` offers `3G` — while `complete_environments` lowercases both
  sides and answers `"HOST"` with `host`. Two completers, two rules.
* `completion/complete` answers for `ref/prompt` (the server publishes none
  and `prompts/list` is `-32601`) and for `ref/resource` URIs it never
  published: `http://example.invalid/{name}` returns 50 page names. The
  premise "the reference can only be one of the two URI templates" is true of
  a well-behaved client and is never checked.
* `NEAR_MATCHES_MAX = 8` in `tools.rs` duplicates `NEAR_FLAGS = 8` in
  `manpage-index/src/meta.rs`, and the `take(8)` is therefore a no-op. The rule
  this file applies to the mime constants and to `SECTION_CHARS_*` — the
  thing that must agree is named once — would fold them.
* `limit: 0` is clamped to 1 and answered with `may_have_more: true`. §30.8
  settled clamping over refusing and this is the consequence, not a new
  finding; it is listed because "does anything match" is a reasonable thing
  to mean by 0 and one hit is a surprising answer to it.
* Progress `progress`/`total` are in the laid-end-to-end scale (787 of 788)
  while the `message` beside them is in phase units (`753 of 753 passages`).
  §37.4 chose this deliberately and the choice is right; a progress bar and
  its label still show two different numbers at the same instant.
* `resources/list` and `tools/list` accept a `cursor` and ignore it. Neither
  returns a `nextCursor`, so no client loops, but it is an
  accepted-and-discarded parameter one subsection after §38.5.

Deliberate and documented elsewhere, not re-reported: `rerank_model: null`
with no caller for `open_reranker` (§25.10, §30.10); the weights absent from the
repository (§25.9); `available_headings` carrying `NAME` sixteen times on
zshall (§30.9); clamping rather than refusing an out-of-range budget (§30.5,
§30.8); and the mixed-`sections` and `headings` halves of §26.6 (§30.8) —
except where `INSTRUCTIONS` states the fixed version without the caveat,
which is §38.13.

### 38.16 Not settled

> **§39.1 adds both tests** the first bullet asks for. The range one found the
> hole §39.3 describes on its first run, which is the bullet's own argument
> arriving faster than expected.

* **The sibling-path generalisation is not mechanised, and it is the cheap
  thing here.** Three of twelve findings are an earlier fix that reached one
  of two doors (§38.3), a published range that reached three of four
  parameters (§38.4), and a `deny_unknown_fields` that reached seven of eight
  tools (§38.5). §24.4 and §26.14 both concluded that defects hide where the
  instruments are not pointed; the sharper version is that they hide in the
  *second* of two things that must agree. §26.9's fix named that pattern and
  solved it for one codec. A test that asserts the tool and the resource
  return the same number of characters for the same `max_chars`, and one that
  walks `tools/list` asserting every integer parameter publishes the range its
  description states, are each a few lines and would have caught two of the
  three. Neither is written here.
* **Whether `semantic` should be per query.** §38.6 establishes that it
  reports a build property. The honest per-query field is "did the semantic
  retriever return candidates", which the retrievers do know and
  `SearchRequest` does not carry back. Whether a caller wants that or wants
  `vectors` in `search_man`'s response is a question about callers, and
  §30.9's complaint applies — the one caller this project has measured was
  not asked.
* **`-32602` for a cold index is wrong and the right code is not obvious.**
  §38.2 argues it should not be `invalid_params`. `internal_error` is not
  right either: the server is working. A `page_found`-shaped answer —
  `hits: []` with a field saying the index is empty — fits this surface's own
  precedent for "the question was well formed and the answer is nothing", but
  it means `search_man` answering successfully on a server that can answer
  nothing, which §19 would read as a silently widened answer. Not settled.
* **The 8,417 characters of provenance are measured and the split is not
  designed.** §38.11 proposes a short `schemars` description beside the long
  rustdoc one. Nobody has checked whether `schemars` 1.2.3 supports that
  cleanly, or whether the result is two descriptions that drift — which is
  the defect this file has fixed four times under four names.
* **None of the wall clocks here is a baseline**, for §37.6's reason
  restated: 122.9 s for the fixture pass is one run on one host, and the
  §38.8 and §38.11 character counts are the durable numbers. The
  `cp -Rc` clone is the instrument worth keeping; it makes the live index
  measurable at 11 ms a copy and removes the reason §30.9 gave for leaving
  `java -XX` unmeasured.
* **`get_man_section` dropping a heading entirely is still unconstructed.**
  §30.9 could not build the case where the budget breaks the loop at exactly
  zero and a requested heading is absent from `sections` without being
  absent from the page. Nor could this section; every starved heading came
  back clipped. The path is still reachable by reading and still has no test.

## 39. One budget, named once, reaches both doors, and the test for §26.5's property was a list of the three parameters §26.5 had fixed

§38 read the surface as a model reads it and reported twelve findings. Seven
of them needed no decision to repair: an attribute that was missing, a bound
that reached one of two call sites, a parameter struct that did not exist,
four false sentences, and two published examples that no longer described
this host. This section is that pass. The five findings that need a decision
are untouched and restated in §39.7.

The pass is worth a section for something it turned up rather than for what
it fixed. `crates/manpage-mcp-server/tests/server.rs` already contained a test
called `the_published_schema_states_the_range_a_bound_is_clamped_to`, added
when §26.5 was fixed. It asserted the property on a hand-written list of
three parameters: the three §26.5 had just fixed. §37 then added a fourth
with the exact defect the test is named for, and the suite stayed green.
§26.14's sentence for this is "the defects cluster where the tests are,
inversely"; §39.3 is that sentence with a line number.

### 39.1 What was changed, and how each fix was checked

| §38 finding | the change | file |
| --- | --- | --- |
| §38.3 — the budget reached the tool and not the resource | `fit_lists` names the list budget once; both doors call it; three `_meta` keys count what it dropped | `tools.rs`, `resources.rs` |
| §38.4 — `reports` published no range | one `#[schemars(range(min = 1, max = 1000))]` | `tools.rs` |
| §38.5 — `list_environments` accepted and discarded `environment` | an empty `NoParams` struct with `deny_unknown_fields` | `tools.rs` |
| §38.13 — four false or overstated claims in `INSTRUCTIONS` | all four rewritten; two widened rather than deleted | `lib.rs` |
| §38.12 — `search_man` promised a URI §27 withdrew | the sentence is conditional now | `tools.rs` |
| §38.12 — the worked example did not exist on this host | `man://8/mount/EXIT_STATUS` becomes `man://1/tar/EXIT_STATUS` | `resources.rs` |
| §38.16 — both tests the first bullet asks for | the two-doors test and the published-examples test; the range test now enumerates the schema | `tests/server.rs` |

Two configurations, for §38.1's reason — nothing here is behind
`cfg(have_rerank_model)`, so §25.9's third is not informative:

| binary | `cfg(have_onnx_model)` | tests | probe |
| --- | --- | --- | --- |
| no-model release build | unset | 39 passed | 25/25 |
| model release build | set | 39 passed | 25/25 |

The test count was 37 before this pass. The probe is 25 assertions over a
server driven on stdio — the schema it publishes, the reads it answers, the
argument it now refuses, the text at `initialize` — against the `cp -Rc`
clone of the live index §38.1 describes: 16,292 pages, 114,814 chunks, 16
environments, `arm64` macOS. Every number below is from that probe unless
stated otherwise. §38's own numbers were measured on `062b573`, this
section's on the branch; the corpus is the same clone.

### 39.2 One budget, named once, spent by both doors

§30.5 gave the heading and cross-reference lists a budget and put it inside
`get_man_section`. §38.3 measured the other door onto the same text and found
the lists unbounded there. The repair is the shape §26.9 used for a codec and
§11.2 for a bound: `fit_lists` is one function in `tools.rs`, it spends the
budget in §30.5's order — `other_sections`, then `available_headings`, then
`see_also` — and both `get_man_section` and `resources::read` call it.

Live index clone, model build, one run each:

| read | before | after |
| --- | --- | --- |
| `man://1/zshall` (default 8,000) | 9,881 chars, truncated false | 9,881 chars, truncated false |
| `man://1/zshall?max_chars=200` | 9,881 chars, truncated false | **756 chars**, truncated true, 154 headings and 60 cross references omitted |
| `man://1/zshall?max_chars=40000` | 9,881 chars | 9,881 chars, nothing omitted |
| `man://1/tar?max_chars=50` | 2,422 chars | **708 chars**, truncated true, 24 cross references omitted |
| `man://1/tar?max_chars=999999` | 2,422 chars | 2,422 chars |

Three things in that table are worth saying out loud rather than leaving to
be read off it.

The default read is unchanged. At 8,000 characters zshall's 170 headings and
60 cross references fit, so nothing is dropped and `truncated` is honestly
`false`. §38.3's headline — 34 characters of body inside 9,881 characters of
response — is not what this fixed. What it fixed is that a caller asking for
a small page could not get one: `?max_chars=200` and `?max_chars=999999` were
byte-identical, and now differ by an order of magnitude.

The 200-character budget returns 756 characters. The budget bounds what is
selected, not what is rendered: it counts the heading strings, and the
response prints each as a `man://` URI bullet with a header above it. That is
the same property the tool has had since §30.5 — its JSON is larger than its
budget too — and it is why the test §39.1 added asserts a ratio between two
reads rather than an absolute size. A caller that needs a hard byte ceiling
is not served by either door, and this pass did not change that.

`manpage-rag/truncated` has changed meaning. It meant the body was cut; it now
means the body or a list was cut, which is exactly what `SectionOut::truncated`
has meant since §30.5, and the two doors agreeing is the point. The three new
keys — `manpage-rag/omitted_headings`, `manpage-rag/omitted_other_sections`,
`manpage-rag/omitted_see_also` — are what makes the change visible rather than
silent, and `manpage-rag/omitted_chars` still counts body characters only. A
client that branched on `truncated` to mean "the body is incomplete" will now
see it set on a read whose body is whole. That is a behaviour change in a
machine-readable field and this is the record of it; §24.3's reason for
putting the field there is better served by it being true.

The two doors are checked against each other rather than against a number:
at `max_chars=200` the tool keeps 16 headings and the read prints 16 URI
bullets; on `tar` at the same budget the tool keeps 13 headings and 2 other
sections and the read prints 15 bullets. The test asserts that equality, so
either door growing its own copy of the budget fails here.

### 39.3 The test for §26.5's property was a list of the three parameters §26.5 had fixed

`reports` needed one attribute. The schema now reads
`{"minimum": 1, "maximum": 1000, "type": ["integer", "null"]}`, which is
§38.4's whole repair and not interesting.

What is interesting is in the test file. The test added alongside §26.5's fix
looped over a literal:

| the test's list | added by |
| --- | --- |
| `get_man_section.max_chars` | §26.5 |
| `lookup_flag.max_chars` | §26.5 |
| `search_man.limit` | §26.5 |

§37 added `reindex_man_pages.reports` with `{"minimum": 0}` against a real
range of 1..=1,000 — §26.5's defect, on a parameter added after §26.5 — and
every test passed, because the list was written by hand and nobody extended
it. The test named for the property could not see the parameter that
violated it.

It enumerates `tools/list` now: every property whose type includes `integer`
must publish both bounds, with `assert!(checked >= 4)` so that a loop
matching nothing cannot pass, and the four named ranges pinned underneath so
a ceiling that moves still fails here and not only in a caller. The probe
reports four integer parameters on the surface and all four publishing both
bounds.

§24.4 concluded that defects hide where the instruments are not pointed, and
§38.16 sharpened it to the second of two things that must agree. This is a
third form, and the narrowest: a test that enumerates the instances it was
written for is an instrument pointed at the past. The fix is to enumerate
the surface instead, which is available here precisely because the surface
is machine-readable — the same property §26.5 was about.

### 39.4 `list_environments` has a struct to deny with

`list_environments` was the one tool with no `Parameters<T>`, so §19's
`deny_unknown_fields` had nothing to attach to and rmcp dropped the
arguments. It now takes an empty struct:

| call | before | after |
| --- | --- | --- |
| `list_environments{}` | 16 environments | 16 environments |
| `list_environments{environment:"nonsense"}` | 16 environments, `isError: false` | refused: unknown field `environment`, there are no fields |

The published schema is `{"type": "object", "additionalProperties": false}`,
so a client can see the refusal coming rather than discovering it.

It did not gain an `environment` filter, which was the other way to make the
claim true. The argument against is that this is the tool whose job is to say
what the environment names *are*; a caller that needs one name out of sixteen
has the list in front of it, and a filter would mean a caller must know a
name to ask what the names are. §38.13's repair goes the other way instead:
`INSTRUCTIONS` now names the five tools that take `environment` and the three
that do not.

### 39.5 Four claims rewritten, two of them widened rather than deleted

§38.13 found four claims in `INSTRUCTIONS` false or overstated. All four are
rewritten:

| claim | what it says now |
| --- | --- |
| "A read is bounded the way `get_man_section` is" | bounded the same way "in both halves", with all five `_meta` keys named |
| "Every tool takes an optional `environment`" | the five that do, by name; the three that do not, by name, with what they take instead |
| "An empty answer says whether your filter or your words were the reason" | the same, plus "Two cases this does not cover" and both of them |
| "Heading matching is tolerant of spelling" | "folds the common synonyms rather than tolerating misspellings", with `flags` and `OPTIONSS` as counter-examples |

Two of those are widenings, not corrections, and the distinction matters.
The read-bound claim and the `environment` claim were false and are now
true. The other two describe behaviour §30.8 settled and left half-built: a
mixed `sections` list is still narrowed silently, `headings` on `search_man`
is still not reported, and `COMMAND LINE FLAGS` still finds nothing while
`COMMAND LINE OPTIONS` works. The text now says so instead of promising the
version that was not built, and adds the advice that follows from it — take
a heading's spelling from `available_headings` or from a hit's `heading`,
both of which are exact.

The cost is on the record: `INSTRUCTIONS` went from 3,673 to 4,801
characters, a 31% increase in the most-read text in the project, to make
four sentences true. §38.11 measured 32 KB of prose arriving before the first
answer and called the volume a defect in its own right. These two findings
pull against each other, and this pass resolved it in favour of truth
without claiming that is the general answer. Nothing still tests this text;
the probe checks seven phrases in it, which is a fixture for this pass and
not a test of the claims.

### 39.6 Two published promises withdrawn, and an example that reads

`search_man`'s description promised "a readable URI for each" hit while
`chunk_uri` is `null` whenever the search named an environment — the promise
§27 withdrew from the field and left in the sentence. It is conditional now:
"a readable resource URI for each hit when the search named no environment",
245 characters against the old 194.

The heading template's worked example was `man://8/mount/EXIT_STATUS`, which
answers `-32002` on this host because macOS's `mount(8)` documents its exit
status inside `DESCRIPTION`. It is `man://1/tar/EXIT_STATUS` now, which reads
and returns 80 characters. The example's job is to show the underscore
convention and `tar(1)` has a real `.Sh EXIT STATUS`, so the convention is
still what the example demonstrates.

The second half of that fix is the test, because an example in a published
description is a claim about this index and nothing checked it. The new test
extracts every `man://` URI from every published template description, skips
any whose page the fixture does not hold, and asserts the rest read. Against
the live clone the probe checks three: `man://1/tar`,
`man://1/tar/EXIT_STATUS` and `man://3pm/NetAddr::IP::Lite/EXPORT%5FOK` —
the percent-escaping example §38.7 established is the correct spelling. In
the test suite the third is skipped by the page-absent rule rather than by
name, and `assert!(checked >= 2)` keeps the skip from swallowing the test.

Both template descriptions also state the clamp now — 200..=40,000, 8,000 by
default — and the page template says the budget bounds the body and the lists
separately. That is §26.5's lesson applied to the resource door's prose,
where there is no schema to put it in.

### 39.7 What this pass did not touch

> **Three of these five are settled:** the fifth by §40, which needed a
> measurement rather than a decision, and §38.2 and §38.6 by §41. Two still
> need one.

Five of §38's findings need a decision and have none:

* §38.2, the cold-index `-32602`. §38.16 argues all three candidate codes are
  wrong in different ways. **Settled by §41.6:** all three are, and the
  question was which channel rather than which code.
* §38.6, `semantic` reporting a build property while `man://index/stats`
  reports a corpus one. The honest per-query field does not exist in
  `SearchRequest`. **Settled by §41**, which publishes the composite a
  caller actually branches on and leaves the per-query field open.
* §38.9, `near` empty by construction for short flags. Changing
  `CONTAINMENT_FLOOR` or `edit_budget` is a retrieval decision, not a
  mechanical one. **Settled by §43,** which changed neither: the floors are
  right and the queries below them needed a different rule, not a lower
  floor.
* §38.11, the 8,417 characters of provenance in the tool schema. The proposed
  split — a short `schemars` description beside the long rustdoc one — is
  unverified against `schemars` 1.2.3 and risks two descriptions that drift.
  **Done by §45,** which needed neither: `///` becomes `//` and the risk of
  drift does not arise, because the rustdoc was never a copy of the
  published description.
* The clamp constants are still written twice: once in `#[schemars(range(...))]`
  as literals and once where the clamp is applied. §38.4's fix added a fourth
  instance of that duplication rather than removing it, and folding it needs
  a const-expression or a macro that nobody has tried here. **Folded by §40:**
  `schemars` 1.2.3 interpolates whatever expression `min` and `max` are given,
  so a const path works where a literal does and no macro was needed. §40.6
  folds the prose that restated the same numbers too — deleted where the
  schema publishes them beside the sentence, derived where the door has no
  schema.

§38.12's three remaining smaller things, §38.15's seven matters of taste and
the `logging`/HTTP-transport claims in §1 are also untouched.

### 39.8 Not settled

* **`manpage-rag/truncated` changed meaning without a version to hang it on.**
  §39.2 argues the new meaning is the right one and that the two doors
  agreeing matters more than the old field's stability. A client that read
  `truncated` as "the body is cut" is now wrong in a way nothing announces.
  There is no protocol affordance here that this project has identified —
  `_meta` keys are not versioned — and adding `manpage-rag/truncated_body`
  beside it would mean three fields saying two things, which is the shape
  this file has fixed four times. Recorded rather than resolved.
* **A hard byte ceiling is still not available through either door.** The
  budget bounds selection: `man://1/zshall?max_chars=200` renders 756
  characters, 3.8x its budget, and the same read at 40,000 renders 9,881, a
  quarter of it — above the point where everything fits the budget stops
  governing anything, so the overhead is not a constant to correct for.
  Whether a caller wants a selection budget or a payload budget is
  §30.9's complaint again: the one caller this project has measured was not
  asked.
* **Nothing tests `INSTRUCTIONS`.** §39.5 rewrote four claims in it and the
  only check on the result is seven substring assertions in a scratchpad
  probe. The claims are about behaviour the suite already exercises
  elsewhere, so a test that reads the text and asserts the behaviour it
  describes is constructible for some of them and not for the prose that
  gives advice. Which half is worth testing is not settled.
* **The enumerate-the-surface move in §39.3 generalises and was applied
  once.** The same shape would assert that every tool with a `name`
  parameter refuses an unknown field, that every description's `man://`
  example reads (done, §39.6), and that every response field named in
  `INSTRUCTIONS` exists. §38.16 called this cheaply mechanisable; two of the
  three tests it asked for exist now, and the generalisation is still a
  suggestion rather than a pattern in the suite.
* **None of this pass's wall clocks is a baseline,** and it took none worth
  quoting: the character counts and the before/after read sizes are the
  durable numbers, measured once each on the clone described in §38.1.

## 40. `schemars` 1.2.3 takes a const where it takes a literal, so each clamped range is one number, and the prose that restated it is derived or gone

§39.7's five open findings were open because each needs a decision. The fifth
was not like the others: it needed a measurement. The clamp ranges were
written twice — once as literals inside `#[schemars(range(min = ..., max =
...))]` and once where `clamp` is applied — and §38.4's repair added a fourth
instance of that pair rather than removing it. Whether it could be folded
turned on one unverified fact, which §39.7 stated as "folding it needs a
const-expression or a macro that nobody has tried here".

It takes a const path. Nothing else was needed: no macro, no `const_format`,
no new dependency, and — for the fold itself — no change to the published
schema. §40.6 is a second pass on the same branch that does the same thing to
the prose restatements §40.5 left standing, and that one does change the
published schema, on purpose and in the direction §38.11 wants. The four ranges are
declared once each now, and the project's own rule — the thing which must
agree is named once, applied to the mime constants, to `SECTION_CHARS_*` and
in §39.2 to `fit_lists` — reaches the one place in this file that had been
recorded as out of its reach.

### 40.1 What the derive does with `min` and `max`, which is almost nothing

`schemars_derive` 1.2.3 parses the nested `min`/`max` items with
`parse_name_value_expr_handle_lit_str` (`src/attr/parse_meta.rs:108`,
`:301`), which yields a `syn::Expr` and special-cases only a string literal.
`add_length_or_range` (`src/attr/validation.rs:114`) then interpolates that
expression verbatim:

```rust
schemars::_private::insert_validation_property(schema, "number", "minimum", #min);
```

and that function takes `value: impl Into<Value>`
(`schemars-1.2.3/src/_private/mod.rs:338`). So the constraint is not
"literal": it is "any expression in scope whose type implements
`Into<serde_json::Value>`". `usize` does, so the constants this crate already
had are admissible as they are, and a const *expression* would be too. The
reason nobody knew that is that the attribute's documentation shows literals
and the project never tried anything else, which is §38.4's own shape: there
too the thing needed was in the same file as three copies of itself.

| parameter | before | after |
| --- | --- | --- |
| `search_man.limit` | `range(min = 1, max = 20)` | `range(min = SEARCH_LIMIT_MIN, max = SEARCH_LIMIT_MAX)` |
| `get_man_section.max_chars` | `range(min = 200, max = 40_000)` | `range(min = SECTION_CHARS_MIN, max = SECTION_CHARS_MAX)` |
| `lookup_flag.max_chars` | `range(min = 200, max = 40_000)` | `range(min = SECTION_CHARS_MIN, max = SECTION_CHARS_MAX)` |
| `reindex_man_pages.reports` | `range(min = 1, max = 1000)` | `range(min = REINDEX_REPORTS_MIN, max = REINDEX_REPORTS_MAX)` |

`SECTION_CHARS_MIN` and `SECTION_CHARS_MAX` already existed and already
bounded both clamps; the two attributes were simply not reading them.
`SEARCH_LIMIT_MAX` and `REINDEX_REPORTS_MAX` existed too. The only new
constants are the two floors, `SEARCH_LIMIT_MIN` and `REINDEX_REPORTS_MIN`,
both `1`, which were bare literals at the `clamp` call sites. Neither number
was ever in doubt; they are named so that two places can read one of them.

### 40.2 The published schema is byte-identical, in both configurations

> **§40.6 changes it deliberately,** in a second pass on the same branch:
> four `default` keys added, 683 characters of prose removed. This
> subsection is the measurement for the constant fold alone, which is what
> "identical" means here.
>
> The frame sizes below are **bytes**, not characters — `awk` counted them
> in a C locale and the descriptions are full of em-dashes and `§`. The same
> frame is 29,290 characters. §40.6 quotes both units.

The check that matters here is not that the suite passes but that no caller
sees a difference. `tools/list` was read off a built binary over stdio —
`initialize`, `notifications/initialized`, `tools/list`, against an empty
index directory — before and after, and the response frame compared as
bytes.

Host `lebesgue`, Apple M1 Pro, macOS 27.2.1, `arm64`, release profile,
baseline `9b2189f`:

| binary | `cfg(have_onnx_model)` | `tools/list` frame | diff vs `9b2189f` | tests |
| --- | --- | --- | --- | --- |
| pre-change (debug) | unset | 29,379 bytes | — (baseline) | 39, per §39.1 |
| no-model release build | unset | 29,379 bytes | **identical** | 40 passed |
| model release build | set | 29,379 bytes | **identical** | 40 passed |

Eight tools, four integer parameters, and all four publish the same
`{"minimum": …, "maximum": …, "format": "uint", "type": ["integer","null"]}`
they published before. The profile is not a variable the derive can see, so
the debug baseline is a fair comparand for the release dumps; it is quoted
as the baseline because it was taken before the change, which is the property
being tested. Its test count is §39.1's rather than this pass's: the suite
was not run on `9b2189f` here, only probed.

The branch was then rebased onto `35a60dc`, which carries §41 and #25, and
the probe re-run: 29,379 bytes again, byte-identical to the `9b2189f`
dump. So neither of those two passes touched `tools/list` either, and the
baseline above is still the right comparand.

One operational note, because it cost a confused reading of a build log.
§38.1's model configuration is reached in a fresh worktree by symlinking
`crates/manpage-embed/models/` at the weights, and `cargo` does not notice: the
build script's `rerun-if-changed` on a path that was absent did not fire when
the symlinks appeared, and `cargo clean -p manpage-embed` did not clear the
cached run either, so both "is absent, building without …" warnings replayed
and the cfg stayed unset. `touch crates/manpage-embed/build.rs` forces it. A
build log read without checking for the *absence* of those two warnings will
claim a configuration it did not have.

### 40.3 Moving one constant moves both sites, and the test that notices is still the one with numbers in it

The fold is only worth anything if the two sites now move together. Measured
by moving one, as a throwaway reverted immediately: `SEARCH_LIMIT_MAX` from
20 to 25.

| what | before | after the perturbation |
| --- | --- | --- |
| published `search_man.limit.maximum` | 20 | **25** |
| `limit: 1000` echoed back as | 20 | **25** |
| `the_published_schema_states_the_range_a_bound_is_clamped_to` | passes | **fails** |
| `a_search_limit_is_clamped_rather_than_refused` | passes | **fails** |
| `a_value_outside_a_published_range_is_clamped_to_it_rather_than_refused` | passes | **passes** |

The first two rows are the point: one edit, both doors. The last row is the
part worth saying out loud rather than leaving to be read off the table. The
new test of §40.4 passed under a perturbation that changed a published
bound, because it reads the bound out of `tools/list` and asserts the clamp
agrees with it — and after the fold they agree by construction. It cannot
see a bound that moves. What saw this one is the two tests that write the
number 20 down: the schema pin added when §26.5 was fixed, and
`a_search_limit_is_clamped_rather_than_refused`'s `assert_eq!(huge["limit"],
json!(20))`. §40.4 tables the three equivalents for the other parameters.

So the suite now has two kinds of assertion about these four ranges and needs
both. The agreement tests are the ones that survive a new parameter — §39.3's
whole lesson — and the numeric pins are the ones that notice a ceiling
changing. A fold that let someone delete the pins because "the constant is
the single source of truth" would leave nothing checking that the source of
truth is the number this project decided on. The pins are not duplication to
be folded; after the fold they are the only statements of the four numbers
that do not read the constants, which is why §40.5's census counts the test
copies apart from the prose ones.

### 40.4 The other half of the property was tested four times and never against the schema

The first draft of this section claimed that three of the four parameters
had no test for what the clamp does, and that was wrong. Counted properly,
the suite already asserted it:

| parameter | below the floor | above the ceiling | in |
| --- | --- | --- | --- |
| `search_man.limit` | `0` → `1` | `1000` → `20` | `a_search_limit_is_clamped_rather_than_refused` |
| `get_man_section.max_chars` | `1` → `200` | `1_000_000_000` → `40,000` | `a_section_budget_reaches_the_lists_beside_the_bodies` |
| `lookup_flag.max_chars` | `1` → `200` | **nothing** | `a_flag_lookup_is_bounded_and_says_what_it_left_out` |
| `reindex_man_pages.reports` | `0` → `1` | `100_000` → `1,000` | `the_progress_granularity_is_the_callers_to_set_and_is_echoed` |

So §30.5's decision — clamp rather than refuse — was covered at seven of its
eight ends, and the gap was `lookup_flag` above 40,000, which asked for the
ceiling exactly and never past it. That is a thin finding and it is the whole
of what was missing from the behaviour.

What was missing from the *property* is not thin. Every one of those four
tests states its expected value as a literal, and none of them reads the
schema. The schema pin, `the_published_schema_states_the_range_a_bound_is_clamped_to`,
reads the schema and never calls the tool. Between them the two halves of
§26.5's property — the range is published, and the published range is what a
caller gets — were asserted against the same four numbers written twice more,
in two files, by two different tests, with nothing anywhere comparing one to
the other. Four parameters publishing `maximum: 40000` while clamping at
4,000 would have passed everything in the suite that mentions the schema.

`a_value_outside_a_published_range_is_clamped_to_it_rather_than_refused`
closes that: it enumerates `tools/list`, reads each integer parameter's
published floor and ceiling, and sends a value outside each.

| tool | parameter | sent | echoed field | expected |
| --- | --- | --- | --- | --- |
| `search_man` | `limit` | 0, then 1,001 | `limit` | the published 1, then 20 |
| `get_man_section` | `max_chars` | 0, then 2,000,001 | `max_chars` | the published 200, then 40,000 |
| `lookup_flag` | `max_chars` | 0, then 2,000,001 | `max_chars` | the published 200, then 40,000 |
| `reindex_man_pages` | `reports` | 0, then 50,001 | `reports` | the published 1, then 1,000 |

Nothing in it is a number: the over-the-ceiling value is `maximum * 50 + 1`,
computed from the published bound, and the expected result is the published
bound itself. It is §39.3's move — enumerate the surface rather than the
instances — applied to the pair of claims instead of to one of them. It found
no defect; all four already agree. What it adds is that they cannot stop
agreeing silently, which is precisely the guarantee the fold in §40.1 needs,
because after the fold the clamp and the attribute read one constant and a
reader has to take on trust that the constant is what reaches the wire.

Forty tests pass, in both configurations. The count was 39 after §39.

### 40.5 Two literals folded, eight prose copies left

> **§40.6 folds all eight,** and corrects two claims below. The guess that a
> prose fold "needs `const_format` or a proc macro" is false — `format!` in
> `extend("description" = …)` is enough and needs no dependency — and the
> count of eight was two short.

What the fold removed, counted in `crates/manpage-mcp-server/src/` where the
duplication §39.7 named lived:

| number | declarations before | declarations after |
| --- | --- | --- |
| 20, the `limit` ceiling | `SEARCH_LIMIT_MAX`, and `max = 20` in the attribute | `SEARCH_LIMIT_MAX` |
| 1, the `limit` floor | `min = 1` in the attribute, and `clamp(1, …)` | `SEARCH_LIMIT_MIN` |
| 40,000 | `SECTION_CHARS_MAX`, and `max = 40_000` in two attributes | `SECTION_CHARS_MAX` |
| 200 | `SECTION_CHARS_MIN`, and `min = 200` in two attributes | `SECTION_CHARS_MIN` |
| 1,000 | `REINDEX_REPORTS_MAX`, and `max = 1000` in the attribute | `REINDEX_REPORTS_MAX` |
| 1, the `reports` floor | `min = 1` in the attribute, and `clamp(1, …)` | `REINDEX_REPORTS_MIN` |

Eight literals gone, two constants added, every range one declaration. What
is left are two other kinds of copy, and they are not the same kind of
problem.

The prose copies are the ones that could go stale unnoticed. Eight of them,
in three files: `tools.rs:28` and `:361` for `limit`, `tools.rs:492`, `:646`,
`lib.rs`'s `INSTRUCTIONS` and `resources.rs:113` and `:131` for `max_chars`,
`tools.rs:751` for `reports`. (`tools.rs:365` also says `1..=20`, in a
sentence recording what §26.5 found, which is a statement about the past and
correctly frozen.) §26.5's finding was specifically that prose is not where a
validating client looks, so a prose copy is a lesser defect than the
attribute copies were — but a model reads nothing else, and the §40.3
perturbation moved the published ceiling to 25 while `tools.rs:361` went on
saying "clamped to 20" with no test noticing. That is the same failure one
layer out: the published description and the published schema are two things
that must agree, and only one of them is now derived. Folding it needs the
numbers interpolated into a doc comment, which Rust cannot do without
`const_format` or a proc macro, and §38.11 is an open finding about those
same descriptions that proposes rewriting them rather than generating them.
Both are decisions; neither is this pass's.

The test copies are deliberate, and §40.3 is why: after the fold they are
the only statements of the four numbers in the tree that are independent of
the constants. `tests/server.rs` names them in several roles — the schema
pins at `tests/server.rs:2356`–`:2359`, the four clamp assertions tabled in §40.4, and a
dozen places that ask for 40,000 or 200 to exercise a bound rather than to
assert one. The pins are the two that notice a constant moving, and they
have `20` and `1_000` written where a later reader will see duplication.

### 40.6 The prose copies, folded two ways, and the one mechanism that silently publishes an identifier

§40.5 counted eight prose restatements of the four ranges and left them,
on the argument that folding them needed either `const_format` or a macro.
That was wrong about the mechanism and wrong about the shape. Measured, four
mechanisms exist, two of them in `std`:

| mechanism | published description | verdict |
| --- | --- | --- |
| `#[doc = concat!("…", stringify!(SECTION_CHARS_MAX))]` | `At most CEILING characters.` | **compiles and publishes the identifier's name.** No error, no warning |
| `macro_rules!` round the field, `$max:literal`, `stringify!($max)` | `At most 40_000 characters.` | works; spells the literal's token, so `40,000` becomes `40_000`, and the field's 700 characters of prose move inside a macro invocation |
| `#[schemars(extend("description" = CONST))]` | the const's value | works, and *replaces* the rustdoc description rather than extending it |
| `#[schemars(extend("description" = format!(…)))]` | `At most 40,000 characters, derived.` | works: `JsonSchema::json_schema` is an ordinary runtime function, so the value can be any `String` expression |

The first row is the finding worth keeping. `stringify!` does not expand a
path to its value, and nothing objects: a careless fold publishes the word
`CEILING` to every client. §40.5's guess that `const_format` was needed was
also wrong — the fourth row needs no dependency at all.

But the right fix was not to derive the tool descriptions. Two different
doors needed two different answers.

**The tool descriptions had the number published beside them already.** A
`description` sits in the same `inputSchema` property object as `minimum`
and `maximum`, and a JSON Schema keyword needs no prose to introduce it. So
the restatement is deleted, not derived. What the sentence used to say is
now in a `//` comment beside the field — `//` and not `///` deliberately,
because rustdoc here *is* the published description and §38.11's complaint
is that 8,417 characters of provenance cross the wire. The first draft of
this fold wrote the provenance as `///` and grew `tools/list` by 749
characters, which is the opposite of what §38.11 asks for; the measurement
caught it.

**The defaults had nowhere else to live, so they are published.** "Default
6" and "8,000 by default" were the *only* statement of those numbers
anywhere a program could read: `schemars` publishes no `default` for an
`Option<usize>`, and §26.5's lesson applies to a default exactly as it
applies to a bound. All four parameters now carry
`extend("default" = …)` reading the same constant the code applies:

| parameter | `default` | description before | after | |
| --- | --- | --- | --- | --- |
| `get_man_section.max_chars` | 8,000 | 969 | 918 | −51 |
| `lookup_flag.max_chars` | 8,000 | 708 | 648 | −60 |
| `reindex_man_pages.reports` | 100 | 1,217 | 882 | −335 |
| `search_man.limit` | 6 | 495 | 218 | −277 |

`reports`'s default is `manpage_index::progress::DEFAULT_REPORTS`, which this
server reads and had never published; 100 is now in the schema rather than
only in that crate.

**The resource door had no schema, so there the prose *is* the
machine-readable part.** A `ResourceTemplate` publishes a description and
nothing else, so deleting the numbers from `templates()` or from
`INSTRUCTIONS` would have removed the only statement of the budget a caller
of that door can read — §26.5's finding, inverted. Those three strings are
derived instead. `with_description` and `with_instructions` both take
`impl Into<String>`, so `format!` is enough and no mechanism from the table
above is needed: `INSTRUCTIONS` became `instructions()`, and the two
templates interpolate `SECTION_CHARS_MIN`, `SECTION_CHARS_MAX` and
`SECTION_CHARS_DEFAULT`.

The numbers had to keep their typography to make the fold checkable, so
`crate::thousands` renders `40_000` as `40,000`. That is the whole reason it
exists: with `{}` the sentences would have read `200..=40000`, and a
published-text change would have hidden inside a refactor.

| what a caller reads | before | after |
| --- | --- | --- |
| `tools/list` frame | 29,290 chars / 29,379 bytes | **28,607 / 28,686** |
| the four descriptions, together | 3,389 chars | **2,666** |
| `instructions` at `initialize` | 4,801 chars / 4,819 bytes | **byte-identical** |
| `resources/templates/list` frame | 797 chars | **byte-identical** |

So the published surface lost 683 characters of prose, gained four `default`
keys, and the two derived doors are byte-for-byte what they were.

Probed off a built binary over stdio against an empty index directory, host
`lebesgue`, release profile, in both of §38.1's configurations. The two
agree with each other and with the debug probe to the byte, which is what
should happen — none of this is behind a `cfg` — and is worth stating because
§25.9's lesson is that a `cfg` nobody tests is a `cfg` nobody can speak for:

| binary | `cfg(have_onnx_model)` | `tools/list` | templates | `instructions` | tests |
| --- | --- | --- | --- | --- | --- |
| no-model release build | unset | 28,607 chars | 797, identical | 4,801, identical | 41 passed |
| model release build | set | 28,607 chars | 797, identical | 4,801, identical | 41 passed |

Forty-one tests, up from 40 after the constant fold and 39 after §39.
`cargo clippy -p manpage-mcp-server --all-targets` is clean in both.

### 40.7 What now notices, and what is left

`the_prose_doors_state_the_bounds_the_schema_publishes` reads the section
budget's `default`, `minimum` and `maximum` out of `get_man_section`'s
schema, renders them with the separators the prose uses, and asserts both
resource templates and `INSTRUCTIONS` contain them — the tool door's
machine-readable statement against the resource door's prose one, which is
§39.2's two-doors shape applied to a sentence instead of a budget. It also
asserts every integer parameter publishes a `default`, with the same
`>= 4` floor §39.3 used, so a fifth parameter arriving without one fails
here.

Both halves were checked by perturbation, each reverted:

| perturbation | result |
| --- | --- |
| `thousands` stops inserting separators | **fails:** "the manual page template does not state the budget's range as 200..=40,000: … clamped to 200..=40000" |
| `reports` loses its `extend("default" = …)` | **fails:** "reindex_man_pages.reports publishes no default, so the value it uses when omitted is nowhere a program can read it" |

The test states `200..=40,000` by reading the numbers from the schema and
the separators from its own copy of the renderer, for §40.3's reason: a test
that imports the formatter it is checking asserts only that the code agrees
with itself.

What remains in `crates/manpage-mcp-server/src/` after this, counted the same
way §40.5 counted:

| what | where | why it stays |
| --- | --- | --- |
| `"Default 6, clamped to 20"`, quoted | `tools.rs:362`, a `//` comment | the sentence this fold deleted, quoted as what was there. Frozen like `tools.rs:365`'s `1..=20` |
| `40_000` → `40,000` | `thousands`'s own doc comment | an example of what the function does, not a claim about the budget |
| `20,000` and `8,000`-era numbers | `resources.rs`, `tools.rs` §26.3/§26.4 narratives | measurements and history, true whatever the constants become |
| `20`, `200`, `40_000`, `1_000`, `8_000`, `6` | the six constants | the declarations |
| the same six numbers | `tests/server.rs` | §40.3's pins, deliberately independent |

No sentence the server publishes now states a bound or a default as digits.
Two sentences that did and were not in §40.5's count of eight —
`tools.rs:515`'s "under the 8,000 they share" and `resources.rs:230`'s
"where the tool stops at 8,000" — are rewritten to name the default rather
than its value; the first of those was published, the second is internal.
That the census missed both is the §40.4 lesson again: count before
claiming a count.

### 40.8 The floor is written once more, in `manpage-index`, and that one is not folded

`SECTION_CHARS_MIN`'s doc comment says it is "`manpage-index`'s own floor
(`SectionRequest::effective_max_chars`)". It is, and that crate writes it as
a literal: `crates/manpage-index/src/query.rs:166` is
`.clamp(200, 64_000)`, with a unit test asserting `200` beside it. So the
floor 200 is stated twice across the workspace, in two crates, and the fold
in §40.1 did not reach it.

It is the same shape and a different decision. Folding it means exporting a
const from `manpage-index` for one caller, which is the widening `clip`'s own
comment in `tools.rs` argues against for the same reason, and the two numbers
are not the same claim: `manpage-index`'s is what its own API will honour and the
server's is what its tool schema promises, which happen to coincide at the
floor and deliberately do not at the ceiling (40,000 against 64,000). A
single constant would assert a relationship that does not hold. Recorded
rather than repaired, and the server's floor silently drifting below
`manpage-index`'s is a thing nothing would catch.

### 40.9 Not settled

* **Which half of §38.11 §40.6 has taken.** *(§45 takes the rest: the same
  `//` move applied to all 27 that carried any, 8,096 characters of
  provenance to none.)* §40.6 shortened the four bounded parameters' descriptions by 723
  characters and moved the new provenance into `//` comments, which is a
  step in the direction §38.11 argues for without being its fix: the other four tools' descriptions are
  untouched, and whether provenance belongs in a published description at
  all is still the open question. §38.11 proposed a split — a short
  `schemars` description beside the long rustdoc one — and §40.6's fourth
  row shows that split is mechanically available
  (`extend("description" = …)` replaces the rustdoc text outright). That it
  is available makes it a decision rather than a possibility, and nobody has
  taken it.
* **The two numeric pins are load-bearing and look like duplication.**
  §40.3 argues they must stay, because after the fold nothing else in the
  tree states the four numbers independently. That argument is in this file
  and not in the tests; a future pass that reads `assert_eq!(…, json!(20))`
  beside a constant named `SEARCH_LIMIT_MAX` will see a copy to remove. The
  tests' own doc comments now say so, which is the weakest form of the fix.
* **Nothing checks that the server's floor and `manpage-index`'s agree.** §40.8
  decided against one constant for a reason, and left no assertion in its
  place. A test that calls `get_man_section` with `max_chars: 0` and
  compares the body it gets against `manpage-index`'s own floor would be
  constructible; whether the two floors are meant to track each other at all
  is the question §40.6 could not answer.
* **`range` accepting an arbitrary expression was verified by compiling four
  shapes, all of them for `description` rather than for `range`.** Const paths of type `usize`, four of them, work. A const
  expression, an associated const, and a path from another crate were all
  read out of the derive's source as admissible and none was compiled. If
  §40.8 is ever revisited, that is the thing to try first and it is one
  build.
* **No wall clock here is a baseline.** The durable numbers are the
  `tools/list` frame sizes — 29,379 bytes before, 28,686 after — the four
  description lengths, and the test count; the builds were incremental on a
  machine running other work.

## 41. One boolean carried three facts and published the least useful of them, and the cold index was never an error-code question

> **§42 builds this**, and the sentence below that says it builds nothing
> is true only of this section. Every row of §41.5's table is measured in
> §42.2, §41.8's worry about rmcp was unfounded (§42.4), and the honest
> field this section proposed to derive turned out to exist already on
> `SemanticIndex`, published by nothing (§42.5).

§39.7 left five findings open. Two of them are one finding, and this section
settles both. It decides and builds nothing: every change named below is a
decision with a shape, and §41.8 says what has not been checked.

This is §41 and not §40 because a pass on §39.7's fifth bullet — the clamp
constants written twice — was in flight when this was written and is
numbered before it. The number holds whichever of the two lands first.

The two findings are §38.6, where `search_man.semantic` and
`man://index/stats` contradict each other in both directions, and §38.2,
where the first call a model makes on an unbuilt index answers
`-32602 no environment named host` about an argument the caller did not
send. They look unrelated. They are the same mistake: a fact about the
server's own state, encoded as something else — a capability flag read as an
answer, and a parameter error read as a verdict on the caller.

### 41.1 `semantic` is honestly derived and documents itself correctly

Worth establishing first, because it is not a bug in the usual sense. The
field is `Index::has_semantic()`, set in one place:

| step | file |
| --- | --- |
| `manpage_embed::open_semantic(dir)` returns `None` under `cfg(not(have_onnx_model))` | `manpage-embed/src/lib.rs:148` |
| otherwise it loads the tokenizer and calls `VectorStore::open(dir/vectors)` | `manpage-embed/src/lib.rs:153` |
| `Index::new` records `semantic.is_some()` beside the store it attached | `manpage-mcp-server/src/index.rs:59` |

`index.rs`'s own comment says why it is done there: "The store is attached
and the flag recorded in the same place, so the two cannot come to disagree
about whether this server has a semantic half." That is §39.2's rule — the
thing that must agree is named once — applied correctly here before §39.2
gave the rule a name. And the field's description says "False when this build has
no embedding model", which is exactly what it means.

So nothing here is wrong except the choice of fact. `VectorStore::open`
succeeds on a store with nothing in it, which is how §38.6 measured
`semantic: true` beside `vectors: 0`: a corpus indexed by a checkout with no
weights, served by one with them. The flag answers *could this process embed
a query*. A caller reading it off a search response takes it to mean
*did both halves answer this*, and the two differ in precisely the
configuration this project's CI produces.

### 41.2 Three facts, one field

The reason this has no obvious home is that there are three facts and one
boolean, and the boolean holds the one a caller needs least:

| fact | changes when | published where |
| --- | --- | --- |
| this build can embed a query at all | never, within a process | `SearchOut.semantic` |
| this index holds vectors to search | every reindex | `man://index/stats.vectors` |
| the semantic retriever contributed to *this* answer | every query | nowhere |

"Sometimes this server is lexical and sometimes it is hybrid" is the first
two conjoined, and the conjunction is what nothing reports. `semantic: true`
with `vectors: 0` is the exact state where fact one says hybrid and the
server is lexical. §38.6's row one is the mirror: a process reporting 93.9%
semantic recall that cannot perform a single semantic retrieval, because
`semantic_recall` and `embedding_model` describe *the index as it was built*
and are read as *what this server can do*.

### 41.3 Where it belongs was settled when `build` was put on the answer

`SearchOut::build` carries the argument in its own description, put there
for §20's reason, and it is the argument here too:

> a fact about *which server answered* belongs with the answer, because a
> response that has been written down somewhere cannot be asked about later.

That rules out the two places this would otherwise go. `initialize` is
wrong: a client reads the capability text once and caches it for the
session, and a `reindex_man_pages` call in the middle of that session
changes the answer underneath it — the field would be stale in exactly the
case §38.2 is about, where the recovery is a reindex. `man://index/stats`
alone is wrong for §30.3's reason, restated by `build` above: a caller that
recorded a search answer cannot go back and ask what retrieved it.

So it goes on the search response, next to `build`, and `man://index/stats`
keeps it too — not instead.

### 41.4 `retrieval`, derived once and read by both resources

> **§42.6 is the part of this not built.** The `retrieval` fields and the
> single derivation are in; `embedding_model` and `semantic_recall` were
> not moved under a qualified name, because they are `manpage-index`'s fields
> and the resource description now says what they describe.

Replace `semantic: bool` with a named mode:

| field | value |
| --- | --- |
| `retrieval` | `"hybrid"`, `"lexical"`, or `"none"` |
| `retrieval_reason` | `null` for `"hybrid"`; otherwise one fixed sentence naming the cause |

`"none"` is reachable through one door only, and §41.6 is why: a search
against an index with no pages does not return an answer carrying
`retrieval: "none"`, it fails. `man://index/stats` does answer on a cold
index — it is one of the two doors §38.2 found still open — so that is where
the value appears. §41.8 records that an enum with a value unreachable
through one of its two doors is not a clean shape.

A named mode rather than two booleans, and the reason is §38.6 itself. A
caller branches once, on "can I trust a prose query against this server".
Publishing `semantic` and `vectors` side by side asks the caller to compute
the conjunction, which is to relocate this defect into the caller rather
than fix it — and the caller has less to go on, since §38.6 established that
`vectors` is `null` in the process where the question is live.

Derived once, in `Index`, beside the flag it replaces, and read by both
`search_man` and `man://index/stats`. That is the shape §39.2 used for the
list budget and §26.9 for a codec: two doors onto one fact, one function
behind them. §38.6 is titled "two resources of one process disagree"; this
is the construction under which they cannot.

`man://index/stats` also needs its two index-provenance fields qualified, or
row one of §38.6 survives the fix: `embedding_model` and `semantic_recall`
are facts about the index as last built, and belong under a name that says
so rather than beside a `retrieval` describing the process. That is prose
and a field name, not a behaviour change.

### 41.5 The derivation needs nothing the process cannot read

§38.6's closing sentence is "The honest field is unreadable exactly where it
matters" — `vectors` is `null` in the no-model process, because counting the
store needs the store open, which needs the model. That is the obstacle to
publishing `vectors` as the answer, and it is not an obstacle to this one:

| this build has an encoder | `vectors` | `retrieval` | `retrieval_reason` |
| --- | --- | --- | --- |
| no | unreadable | `"lexical"` | this build has no embedding model |
| yes | `0` | `"lexical"` | this index holds no vectors |
| yes | `> 0` | `"hybrid"` | `null` |
| either | — | `"none"` | this index holds no pages; call `reindex_man_pages` |

Row one is the case where the count cannot be taken, and it is the case
where the answer does not depend on it: a build with no encoder is lexical
whatever is on disk. Where the count is needed the store is open and the
count is available. The composite is total, and every branch reads only what
the process actually holds.

### 41.6 §38.2 was a channel question, and §38.10 had already answered it

§38.16 left the cold index open as a choice between three error codes:
`invalid_params` blames a caller who is correct, `internal_error` claims a
server that is working, and a `hits: []`-shaped answer "means `search_man`
answering successfully on a server that can answer nothing, which §19 would
read as a silently widened answer".

All three are answers to the wrong question. §38.10, one subsection later,
established the distinction the 2025-11-25 spec actually draws: the protocol
"keeps invalid tool arguments on the JSON-RPC error channel and reserves
`isError: true` for a tool that ran and failed". A cold index is a tool that
ran and failed. It is the case `isError` exists for.

§38.10 found this server using each channel for the other's traffic — a
missing required field arriving as `isError: true` with no code, and "this
server has no index" arriving as `-32602`. Those are one defect mirrored,
and §38.2 is the second half of it. Neither subsection looked at the other,
which is §38.16's own sibling-path argument, inside one section.

So:

| door | now | decided |
| --- | --- | --- |
| the four page and search tools | `-32602 no environment named host` | `isError: true`, text naming the empty index and `reindex_man_pages` |
| `resources/read man://1/tar` | `-32602 no environment named host` | `-32002`, which is what §11.2 and §26.12 already have the resource path doing |

This also disposes of §19's objection without arguing with it. §19 is about
answers that widen silently; a tool result carrying `isError: true` and a
sentence naming the cause and the recovery is not silent and is not an
answer. And it fixes what §38.2 called the worst part — "a model told
`invalid_params` about an argument it did not send will try other
arguments" — because the text it gets back names a call instead.

This is why `retrieval: "none"` belongs to `man://index/stats` and not to a
search response: once the cold index fails on the `isError` channel, a
search answer reporting `"none"` is a state the server no longer reaches.
Both still read the one derivation, so the resource and the failure text
cannot come to disagree about why.

### 41.7 What this costs, and what it replaces

`semantic` is removed, not added to. `retrieval` plus a reason is about
thirty characters more per search response than the boolean it replaces,
which is §38.11's volume complaint and is close to a wash; §39.5 spent 1,128
characters on `INSTRUCTIONS` for less.

It is a breaking change to a machine-readable field, and §39.8 set this
project's precedent for that: record the change and what the old meaning
was, rather than versioning a `_meta` key or carrying two fields that say
two things. A client reading `semantic` gets a missing field, which is the
loud failure; a client reading it as "both halves answered" is wrong today
and silently.

`INSTRUCTIONS` has to say the new thing, and §38.13 is the standing warning
about what happens when it does not.

### 41.8 Not settled

> **§42.4 answers the second bullet:** rmcp 3.12.1 needs only an error
> type that implements `IntoCallToolResult`, sets `isError` itself, and
> leaves the success type and its output schema alone. §42.7 carries the
> rest of this list forward, measured.

* **The per-query fact is still not published, and this section does not
  publish it.** §38.16 named it correctly: the honest per-query field is
  "did the semantic retriever return candidates", the retrievers know it,
  and `SearchRequest` does not carry it back. `retrieval` as decided here is
  a fact about the server's state, not about the answer — a caller asking
  "can I trust a prose query" is asking the former, which is why this is the
  field worth having first. Threading the latter back through
  `SearchRequest` stays open, and §30.9's complaint applies: the one caller
  this project has measured was not asked which it wanted.
* **Whether rmcp 3.12.1 will return `isError: true` cheaply is unverified.**
  The tools return `Result<Json<T>, ErrorData>` and an `Err` becomes a
  protocol error, so §41.6 means returning a `CallToolResult` with
  `is_error` set from four tools whose signatures currently cannot express
  it. §38.10's other half — the argument mistakes arriving on the wrong
  channel — is rmcp's own behaviour and is not in scope here at all. Neither
  was tried. A pass that finds the first is expensive should say so and stop,
  the way §39.7's fifth bullet is written to allow.
* **`retrieval` has three values and one of them is reachable through a
  single door.** §41.4 explains it and §41.6 forces it: the tools fail
  before they could report `"none"`, so only `man://index/stats` ever says
  it. Either the enum is two-valued with the empty index living wholly on
  the failure channel, or `"none"` is honest about being a property of the
  index rather than of a retrieval. Both readings fit the measured
  behaviour and the second is a worse name.
* **`retrieval: "none"` and an empty environment list are the same state
  reported twice.** §38.2 notes `list_environments` already answers `[]`
  unambiguously and that nothing points a caller at it. Three places now say
  the index is empty — that array, `man://index/stats.pages`, and this —
  which is better than the nothing a model currently finds and is not
  obviously the right number of places.
* **None of this is measured.** §38.6's two rows are the evidence that the
  present field misleads, and they were measured on `062b573`. Everything
  else here is a decision read off the code, and the code was read and not
  run. The configuration that would demonstrate the fix is §38.6's own: a
  corpus built with no weights, served by a build that has them.

## 42. §41 built: three facts became one field both doors read, and the cold index now names the call that fixes it

§41 decided and built nothing. This is the build, with every row of §41.5's
table measured rather than argued, and it answers the two questions §41.8
left open about whether any of it was cheap enough to do.

The short version: §38.6's two contradicting rows now agree, and they agree
by construction rather than by having been fixed twice. §38.2's five shut
doors now say what is wrong and which call fixes it, on the channel §38.10
identified. §41.8's worry about rmcp was unfounded — §42.4 — and the honest
field §41 proposed to add turned out to have existed on the
`SemanticIndex` trait all along, published by nothing, which is §42.5 and
the one finding in this section.

### 42.1 What was driven, and in which configuration

Two release binaries from the same working tree, which this section
attributes by branch rather than by stamp — and the reason is #25, merged
into this work after the measurements were taken.

`search_man.build` read `2eb825d2021b-dirty` for every number below.
`2eb825d` is §41's merge and was this branch's base, so the stamp was in
fact correct. It was not *evidence* that it was correct: #25 found that
`build.rs` watched `../../.git/HEAD`, which is the right spelling only in a
primary checkout, so in a linked worktree — which is where this was driven —
the script declared no `rerun-if-changed` at all and the stamped commit
could outlive `HEAD`. §20.2 promised the `-dirty` marker could go stale and
the commit could not; in this arrangement neither half held, which is why
this paragraph names the branch instead. A rebuild after merging #25 reports
`406eef31d1eb`, tracks `HEAD`, and answers §42.2's first row identically.

| binary | `cfg(have_onnx_model)` | size |
| --- | --- | --- |
| no-model | unset | 13,381,200 bytes |
| model | set | 19,315,168 bytes |

Three indexes, none of them written to: the `cp -Rc` clone of the live index
§38.1 describes (16,292 pages, 224,085 vectors), the 34-page fixture built by
a no-model binary and so holding **0 vectors**, and an index directory with
nothing in it at all. The second is §38.6's own counter-example and the third
is §38.2's state.

§25.9 asks for three configurations and this is two, for §38.1's reason:
nothing here is behind `cfg(have_rerank_model)`.

### 42.2 §41.5's table, measured

| build has an encoder | `vectors` | `retrieval` | `retrieval_reason` | the two doors |
| --- | --- | --- | --- | --- |
| no | `null` | `lexical` | this build has no embedding model | agree |
| yes | `0` | `lexical` | this index holds no vectors | agree |
| yes | `224085` | `hybrid` | `null` | agree |

Row one is §38.6's row one and row two is its row two. Both used to be
wrong, in opposite directions: the first reported `semantic: false` beside an
`embedding_model` and a 93.9% recall, the second reported `semantic: true`
beside `vectors: 0`. Both now name the same mode through `search_man` and
through `man://index/stats`, with the reason that distinguishes them — and
the reason is the part a boolean could not carry at all.

The construction is what makes this durable rather than fixed. One function,
`derive_retrieval(has_model, semantic_ready, pages)` in
`manpage-mcp-server/src/index.rs`, is called by `search_man` and by
`read_stats`, which is the shape §39.2 used for the list budget and §26.9 for
a codec. §38.6 is titled "two resources of one process disagree"; after this
there is no second derivation for them to disagree from.

`semantic` is gone from both responses rather than kept beside its
replacement. A client reading it gets a missing field, which is the loud
failure; §39.8 set this project's precedent for preferring that to two
fields saying two things.

One measured detail §41.4 predicted and §41.5 depends on: in row one
`vectors` is `null`, because counting the store needs the store open, which
needs the model. That is the case where the count cannot be taken, and it is
the case where the answer does not depend on it.

### 42.3 §38.2, measured

An index directory with nothing in it, no-model binary:

| door | §38 (`062b573`) | now |
| --- | --- | --- |
| `search_man` | `-32602 no environment named host` | `isError: true`, text names `reindex_man_pages` |
| `get_man_section` | `-32602 no environment named host` | `isError: true`, text names `reindex_man_pages` |
| `lookup_flag` | `-32602 no environment named host` | `isError: true`, text names `reindex_man_pages` |
| `get_see_also` | `-32602 no environment named host` | `isError: true`, text names `reindex_man_pages` |
| `resources/read man://1/tar` | `-32602 no environment named host` | `-32002`, same text |
| `resources/read man://index/stats` | `pages: 0` | `pages: 0`, `retrieval: "none"` |
| `list_environments{}` | `[]` | `[]` |

None of the five failure texts contains the word `environment`, which is the
assertion the new test makes rather than a nicety: §38.2's charge was that "a
model told `invalid_params` about an argument it did not send will try other
arguments", and the word was the thing that sent it.

Telling this case apart from a caller's mistake needed no new error variant.
Both arrive from `manpage_index` as `NoSuchEnvironment`, and what separates them
is not in the error at all — it is whether the caller named the environment
or the server defaulted to `host`. So the four tools ask one question on the
already-failing path: did the caller name a manual, and is this index empty.
§38.10's row five is the control, and it is unchanged:

| call | answer |
| --- | --- |
| `search_man{query:"tar", environment:"nope"}` on a cold index | `-32602 no environment named nope` |

The resource door needed no question asked. Every read there sends
`environment: None`, so a failure to resolve one can never be the caller's,
and `resource_not_found` is what §11.2 and §26.12 already have that path
using — the one path §38.10 praised for keeping its codes apart.

### 42.4 What rmcp 3.12.1 actually allows, which §41.8 left open

§41.8's second bullet expected this to be the expensive half: the four tools
return `Result<Json<T>, ErrorData>`, an `Err` becomes a protocol error, and
returning `isError: true` looked like it meant replacing `Json<T>` with
`CallToolResult` and losing the output schema that `Json<T>` generates.

It does not. rmcp's blanket impl is
`impl<T: IntoCallToolResult, E: IntoCallToolResult> IntoCallToolResult for Result<T, E>`,
and in the `Err` arm it does this:

```rust
Ok(CallToolResponse::Complete(mut result)) => {
    result.is_error = Some(true);
    Ok(result.into())
}
```

So the error type alone decides the channel, and `T` is untouched. The change
is one enum in `index.rs`:

| variant | `into_call_tool_result` | arrives as |
| --- | --- | --- |
| `Failure::Protocol(ErrorData)` | `Err(error)` | a JSON-RPC error, unchanged |
| `Failure::Ran(String)` | `Ok(CallToolResult::success(text))` | a result rmcp then marks `isError: true` |

with `impl From<ErrorData> for Failure` so every existing `?` in those four
bodies compiles unchanged. The output schemas are byte-identical because
`Json<SearchOut>` is still the success type, and the whole of §42.3 is four
changed call sites plus that enum.

Worth recording for the next time this question comes up: rmcp's own
documentation on `CallToolResult::error` draws the line in nearly the words
§38.10 used — "the right one to use depends on **whose problem it is**", and
a protocol error is rendered opaquely so "the caller does **not** see your
message". §38.10 worked that out from the spec; the library it was already
using says the same thing in a doc comment.

### 42.5 The honest field existed on the trait, and nothing published it

`SemanticIndex::is_ready` has been on the trait since it existed, documented
as "whether this retriever can answer. A built index with no embeddings yet
is a normal state, not an error" — which is precisely the fact §38.6 spent a
subsection establishing that no response carried. `VectorStore` implements
it as `!self.dirty && self.reader_count().is_ok_and(|count| count > 0)`.

So §38.6's defect was not that the fact was unavailable. It was that
`search_man` published a different fact from the same area — the store
having *opened* — and that nothing connected the two. `ManIndex` had no
accessor for `is_ready`, so the server could not have reached it without the
one-line method this section adds.

This is §24.4's conclusion in its cheapest form yet. The instrument was
built, correct, documented, and pointed at nothing: `is_ready` is called by
the retriever's own search path and by no response, and a reader of
`search_man`'s output had no way to learn it existed.

### 42.6 What this does not fix

§38.6's row one is mitigated and not repaired. `man://index/stats` still
reports `embedding_model: "bge-small-en-v1.5"` and a `semantic_recall` with
a 93.9% mean from a process that cannot perform a single semantic
retrieval — measured again in §42.2's row one. What changed is that the same
response now carries `retrieval: "lexical"` with the reason, so the
contradiction is visible in one read instead of across two, and the
resource's own description now says those two fields describe the index as
last built rather than what this process can do.

§41.4 asked for them to sit "under a name that says so". They do not. Both
are fields of `manpage_index::IndexStats`, which is `manpage-index`'s type and not
this server's, and renaming them is a breaking change to the stats resource
for a gain the description already delivers in prose. Recorded as a decision
rather than done quietly.

`INSTRUCTIONS` grew again: 4,801 characters to 5,859, for the cold-index
paragraph §38.2 asked for and the `retrieval` sentences. That is §38.11's
complaint for the second section running, and §39.5's trade made twice is
worth naming as a trend rather than a one-off.

### 42.7 Not settled

* **The per-query fact is still unpublished**, exactly as §41.8 left it.
  `retrieval` says what this server can search with; it does not say whether
  the semantic half returned anything for *this* query. The retrievers know
  and `SearchRequest` does not carry it back. Nothing here changed that, and
  §30.9's complaint still applies — the one caller this project has measured
  was not asked which it wanted.
* **`retrieval: "none"` is still reachable through one door only**, as §41.8
  predicted and §42.3's table shows: `man://index/stats` reports it and the
  four tools fail before they could. Measured now rather than argued, and
  still not a clean shape. The alternative — a two-valued enum, with the
  empty index living wholly on the failure channel — would mean the one
  resource that answers on a cold index having no field for the state it is
  in.
* **Three places now say the index is empty**: `list_environments` with
  `[]`, `man://index/stats` with `pages: 0` and `retrieval: "none"`, and the
  failure text of every other tool. §38.2's complaint was that nothing
  pointed a caller at the first two; the fix added a third rather than
  pointing at them, which is better for a model and is not obviously the
  right number of places.
* **§38.10's first three rows are untouched** and are not this server's to
  fix: a missing required field, a wrong type and a misspelled field name
  all arrive as `isError: true` with no code, which is rmcp deserializing
  parameters before the tool is reached. §42.4 establishes that the library
  draws the channel distinction correctly in its own documentation, which
  makes its behaviour here harder to read as deliberate.
* **The `retrieval` field is untested in two of its three states.** The suite
  is lexical-only by construction — `Index::new(.., None)` — so
  `one_derivation_answers_both_doors` pins the "no encoder" row and the
  two-door agreement, and the `0 vectors` and `hybrid` rows are measured by
  hand in §42.2 and asserted nowhere. This is §25.9's configuration problem
  arriving in the test suite: the two interesting rows need weights on disk,
  and CI has none.

## 43. A flag too short to compare for resemblance gets a rule of its own, and the count is the part that could not have been a rule

§38.9 proved that `near` is empty for any flag of two bare characters or
fewer with no exact match, and it proved it by arithmetic on two constants
rather than by measuring anything. It also said what the defect was not: both
floors are right for what §11.6 measured them against, and "the defect is not
the floors; it is that `lookup_flag`'s description promises … for a case where
it structurally cannot, and that the response has no field to say so."

This section takes that at its word. Neither floor moved. The queries the
floors exclude got a rule of their own, the response got the two fields it was
missing, and the description stopped promising what it could not do. The part
worth reading is §43.3, where the obvious version of the new rule turned out
to be wrong and the measurement is what said so.

### 43.1 What was driven

One tree, `search_man.build` reporting `d0277ecc16a6` — no `-dirty`, and
tracking `HEAD`, which it does because #25 landed between §42 and this
section. §42.1 had to attribute its measurements by branch for exactly that
reason; this one can name the stamp.

Both configurations, because §25.9 asks: the suite passes in each (44 tests,
41 before) and both release binaries were driven over stdio against the
`cp -Rc` clone of the live index. Every row of §43.5 is **identical** in the
two, which is the expected answer and worth one line rather than a table:
`near_flags` is in `manpage-index`'s lexical half and nothing in it is behind
`cfg(have_onnx_model)`.

### 43.2 The floors are not the defect, and this does not move them

`CONTAINMENT_FLOOR` is still 3 and `edit_budget` is still `min(n/4, 3)`.
§39.7 called changing them "a retrieval decision, not a mechanical one", and
§38.9 had already argued the decision should be no: an unfloored containment
makes every single-letter flag a hit for any query containing that letter,
and a fixed edit budget is wrong at both ends. §11.6 measured both.

What those two rules have in common is that they answer *what did you mean
instead*. Below three characters there is nothing for them to work with, and
the honest reading is not that the floors are too high but that a
one-character query is a different question: `-f` is not a misspelling of
anything, it is a prefix. So the rule for those queries is prefix matching,
ranked shortest first, on the ground that the shortest flag beginning with
`f` is the likeliest thing a caller typing `-f` meant.

### 43.3 A sample of 828 is not a correction

The first implementation offered eight prefix matches, capped by the same
`NEAR_FLAGS` the resemblance list uses. Driven against `g++-16` — §38.9's own
example, and §11.6's worst case at 3,099 documented flags — it offered these:

```
file.F03 4   file.F90 4   file.F95 4   file.FTN 4
-fpu 4       file.FOR 4   file.FPP 4   file.F08 4
```

Seven of the eight are not flags. `g++-16` documents file suffixes in the
same tagged list as its options, so they are entries with terms like
`file.F03`, and `f` prefixes them as surely as it prefixes `-fno-rtti`. The
list is noise wearing the shape of an answer, and a caller acting on it would
be worse off than with the empty list §38.9 complained about: an empty list
is at least not a suggestion.

So a prefix family is offered **whole or not at all**. At or below eight it is
a menu a caller can read; above eight the count is the answer:

| page | flag | `near` | `near_found` | what a caller learns |
| --- | --- | --- | --- | --- |
| `g++-16` | `-f` | 0 entries | **828** | 828 flags here begin with `f`; narrow it or read `OPTIONS` |
| `libcurl-symbols` | `-c` | 0 entries | **1115** | the same, for every flag on the page |
| `tar` | `-xf` | 0 entries | **0** | nothing here begins with `xf` at all |

The three rows used to be one row. §38.9's complaint was that `-f` on a page
with hundreds of `-f` flags answered identically to a page with nothing to
offer; the count is what separates them, and no change to a matching rule
could have done it. That is the part of this that is not a retrieval decision.

### 43.4 The rescue the prefix rule nearly dropped

`g++-16` with `-W` returns `exact: []` and one near match. It has always done
so, and nothing documented why: `near_flags` lowercases both sides and the
exact lookup does not, so the page's `-w` arrives as a distance-0 near miss.
A case-insensitive correction, delivered by accident, and the measurement in
§43.3 is what showed it existed.

The prefix rule would have destroyed it. `W` is a family of 498 on that page,
498 is past the point where a family is offered, and the one entry worth
offering would have gone with the rest. So a flag that *is* the query but for
case is treated as a correction rather than a menu item and is always
offered:

| call | `near` | `near_found` | `near_by_prefix` |
| --- | --- | --- | --- |
| `lookup_flag{name:"g++-16", flag:"-W"}` | `-w` | 498 | `true` |

This is the second time in four sections that reading the code found a
behaviour nobody had written down — §42.5 was `is_ready` — and both times the
existing behaviour was right and unpublished rather than wrong.

### 43.5 What the response says now

Live index clone, both binaries, identical in each:

| page | flag | `exact` | `near` | `near_found` | `near_by_prefix` |
| --- | --- | --- | --- | --- | --- |
| `g++-16` | `-f` | 0 | 0 | 828 | `true` |
| `libcurl-symbols` | `-c` | 0 | 0 | 1115 | `true` |
| `g++-16` | `-W` | 0 | 1 | 498 | `true` |
| `tar` | `-xf` | 0 | 0 | 0 | `true` |
| `tar` | `-x` | 1 | 0 | 0 | `false` |
| `rsync` | `--bwlimits` | 0 | 1 | 1 | `false` |
| `tar` | `--strip-component` | 0 | 1 | 1 | `false` |
| `g++-16` | `-fno-rtt` | 0 | 1 | 1 | `false` |

Rows six and seven are §11.6's original defect and the case it was fixed for;
both are unchanged, which is what the second new test asserts. Timing is
unchanged too and §11.6's figures still stand: 2 ms on `tar`, 10–26 ms warm
on `g++-16`, and a cold first call on `g++-16` at 293 ms, which is page cache
rather than work.

### 43.6 The second cap that was a no-op, removed

§38.15 listed `NEAR_MATCHES_MAX = 8` in `tools.rs` as duplicating
`NEAR_FLAGS = 8` in `meta.rs`, with the `take(8)` built on it therefore doing
nothing. It is deleted, and the reason it could not stay is `near_found`: two
caps of eight behind one published count would make the count mean two
different things depending on which of them bit. A field that reports what a
bound left out cannot sit downstream of a bound nobody names.

### 43.7 Not settled

* **`flag: ""` is still not refused, and is now one of two things rather than
  one of five.** §26.13 suspected it should be `invalid_params` and could not
  construct a caller reaching it; §38.9 confirmed the behaviour and left the
  suspicion standing. Measured here: `flag: ""` and `flag: "--"` answer
  `near_found: 0, near_by_prefix: false` — and so does `flag: "--zzzzzz"`, a
  long flag nothing resembles. So the collision §38.9 named is narrowed and
  not gone, and the remaining pair is the one a caller is least likely to hit
  by accident. Whether an empty flag should be refused outright is still a
  question about callers.
* **Eight is where a menu stops being a menu, and nothing measured that.**
  §43.3 justifies offering a family whole or not at all, and the threshold it
  uses is `NEAR_FLAGS`, which was chosen for the resemblance list. A family
  of nine is not meaningfully less readable than one of eight. The number is
  inherited rather than derived, which is the same objection §11.6 answered
  for the two floors by measuring them, and this one is unmeasured.
* **Shortest-first is a guess about intent.** A caller typing `-f` is offered
  the shortest flags beginning with `f`, on the argument that a short query
  suggests a short answer. Nothing tests that against what callers actually
  want next, and §30.9's complaint applies as it has every time: the one
  caller this project has measured was not asked. An alternative worth
  nothing until someone wants it is ranking a prefix family by whether the
  entry is a flag at all, which §43.3's eight rows show would have been the
  better ranking for the list this section decided not to offer.
* **`near_found` counts candidates, not flags.** It counts rows that passed
  the rule, which on `g++-16` includes the file-suffix entries §43.3 found.
  828 is therefore an honest count of a slightly wrong population, and the
  fix is in the parser's notion of what a flag entry is, not here. §5.2 and
  §26.13 are where that question lives.

## 44. The tokenizer was read from the build directory, and the comment describing that risk had already dismissed it

§20 is about a server that keeps its build for a whole session, and the
failure there is a server answering from old code. This is the adjacent
fault with a worse ending: a server that cannot answer at all. It was found
the same way — by installing one and starting it — and the fix is #29,
merged as `1b09586`.

The short version: the weights are compiled into the binary and
`tokenizer.json` was read at startup from a path fixed at compile time, so
the binary was whole and depended on the directory it had been built in
still existing. `cargo install` is enough to break that. The doc comment on
the function that did it had already named the hazard and dismissed it in
the same sentence, which is the shape §20.3 is about, and that comment was
additionally attached to the wrong item. The tokenizer is now carried in the
binary. §44.5 is the finding, and it is about the verification rather than
the code: the evidence that the fix worked was gathered and *then* made
false, by me, in the cleanup step.

### 44.1 What it looked like

A release binary built from a temporary checkout, installed over
`~/.cargo/bin/manpage-mcp-server`, and started by the client:

```
Error: tokenizing failed: No such file or directory (os error 2)
```

Exit 1, zero bytes on stdout, no frame served — so the client reports the
connection closed rather than a tool error, and nothing in the message names
a path or says which file. The binary was 62.14 MiB with `Metal.framework`
linked and both models compiled in. Nothing was wrong with it. The file it
wanted had never been in it.

The temporary checkout had been removed after the install, which is the
proximate cause and the least interesting part. The durable version of the
same fault was already in place and had been for some time: the server this
project had been running all along resolved its tokenizer into
`.claude/worktrees/man-rag-mcp-query-tools-62db48/crates/manpage-embed`, a
disposable worktree. It would have failed identically the first time that
directory was reaped, with nobody having rebuilt anything and nothing to
point at.

### 44.2 The weights are in the binary and the tokenizer was not

Two mechanisms sat next to each other in `manpage-embed`, and only one of them
survives the build:

- the ONNX graphs, through `include!(concat!(env!("OUT_DIR"), …))` — 126.93
  MiB of encoder and 86.80 MiB of reranker, resolved at compile time and
  linked in;
- `tokenizer.json`, through
  `std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join(…)` — 694.72 KiB,
  resolved at compile time and *read at run time*.

`env!` in both, so both look alike in the source. The first bakes in
contents and the second bakes in a filename, and a filename is only as good
as the machine and directory it was written on. 694.72 KiB out of 213.72 MiB
of model data decided whether the process could start.

That asymmetry is also why the failure is late and total rather than
degraded. §10.1 measures a server that loses its semantic half and keeps
answering — 47.8% recall@6 against hybrid's 65.2% — and `retrieval:
"lexical"` (§41.4) is how it says so. None of that machinery was reachable:
`open_semantic` returns `Result`, the missing file is an `Err`, and the
error propagates out of startup. The graceful path existed for a model that
was never compiled in, not for one compiled in whose tokenizer went missing.

### 44.3 The comment had it, and dismissed it in the same sentence

The paragraph that was there:

> The tokenizer is read from the source tree, which is where this project
> is run from. A binary moved away from its checkout would need the path
> passed in; nothing does that yet, so nothing takes it.

Both sentences are true as stated and the conclusion is wrong, because
"moved away from its checkout" is a description of `cargo install`, which is
how this server reaches a client at all: a stdio binary on `PATH`, started
by the client, running from nowhere in particular. The hazard was understood
well enough to write down, then measured against the only arrangement it had
ever been tried in — the same shape as §20.2's `../../.git/HEAD`, and the
lesson §20.3 exists to record.

That deployment step is itself undocumented, which is the small reason this
survived review: `cargo install` appears nowhere in `README.md`, and before
this section it appeared nowhere in this file either. The sentence above was
reasoning about how the project is run from the only description of that
available, which was the source tree.

The same `///` block held a second defect, found while editing it rather
than by looking: it was one unbroken comment spanning two headlines, so
`open_semantic`'s summary and this paragraph were both attached to
`open_reranker`, and `open_semantic` — the function the server actually
calls — was undocumented. Rustdoc had been publishing the semantic half's
summary on the reranker for as long as the two functions had been in that
order. Nothing reads rustdoc for this crate, which is why it survived; it is
recorded because a comment on the wrong item is worse than no comment, and
this one was load-bearing for the decision above.

### 44.4 Carried rather than read, and what that costs

`BgeSmall::from_bytes` and `MiniLmCrossEncoder::from_bytes` take the file's
bytes; both openers `include_bytes!` the `tokenizer.json` beside the weights
they already link. `new(&Path)` stays, because the tests, examples and
sweeps genuinely do run from a checkout and should keep pointing at one —
and because they are the callers for which a path is the honest interface.

The cost is 2 × 694.72 KiB in a 62.14 MiB binary, and the property bought is
that there is no runtime path left to be wrong. A build in a throwaway
directory is now harmless, which it was not, and that is the whole point:
this is not a fix for a mistake in the build procedure, it is the removal of
a build procedure that could be mistaken.

The test is `the_carried_tokenizer_encodes_as_the_one_beside_the_weights`:
`from_bytes` on the compiled-in copy and `new` on the file produce
bit-identical vectors for four passages. Exactly equal, not within a
tolerance — one model, one process, one input, so the same kernels run in
the same order and agreement is bit for bit or the inputs differ. A
tolerance would pass a tokenizer that merely resembled the file, which is
the failure worth catching. It inherits §25.9's problem and does not fix it:
the test is behind `cfg(have_onnx_model)`, so CI never runs it.

### 44.5 The evidence was valid, and then I made it false

The first build of this change was verified before it was installed and
after: stamp, `Metal` linkage, a full `tools/list` and `resources/list` dump
diffed against the previous build, byte-identical surfaces. All of it true
when gathered. Then the temporary worktree was deleted as cleanup, and every
one of those checks became a statement about a binary that no longer worked.
The report that went out said installed and verified, and the next thing
that happened was the client failing to connect.

The order was the error, and it is not the same error as §20.3's. §20.3 is
about establishing provenance before comparing numbers — knowing *which*
build a number came from. This is about a check's lifetime: the evidence
named the right build and was gathered in the right order, and a later
action in the same session invalidated it. A verification is a claim about a
system at a time, and cleanup is a change to the system.

So the fix was verified in the order that can fail: build, install, **delete
the build directory**, and only then start the server. Exit 0, handshake
served, `0.1.0+7abbf7a37421`. Then a prose query with the build directory
still gone — "how do I stop a transfer from using all my bandwidth", sharing
no words with the page — returning `curl(1) OPTIONS` at 0.04450339078903198
and `CURLOPT_MAX_RECV_SPEED_LARGE(3)` second, with `retrieval: "hybrid"`.
Startup alone would not have been enough: it proves the file parsed, not
that the encoder it configures still works.

`strings` over the installed binary matches no `models/bge-small…` or
`models/ms-marco…` path, which is the direct statement of the property and
the cheapest thing to check. It is checked by hand here and asserted
nowhere.

### 44.6 What this does not fix

- **`open_reranker` has no callers.** The only call site of either opener is
  `manpage_embed::open_semantic` at `crates/manpage-mcp-server/src/index.rs:47`;
  `open_reranker` is referenced by nothing outside its own definition and
  the doc links to it. That is §25 working as decided — reranking measured
  worse on both sets, at every window — and it means the `include_bytes!`
  added to `open_reranker` is correct and unreachable, and that
  `rerank_model: null` in `man://index/stats` is the honest report rather
  than a symptom. The server nonetheless links 86.80 MiB of reranker
  whenever the weights are on disk, which §25.10 already covers. §30.10
  states the no-caller fact itself, and more plainly than this bullet first
  did — "the one function written to hand the server a reranker is dead" —
  so that is the citation to follow. This section rediscovered it from the
  outside, by asking why `man://index/stats` reported no model, which is
  worth noting only because the answer was already written down.
- **The two `tokenizer.json` files are byte-identical** — both
  `653b717dc3bce8f7eaf587008bf1f150`, 711,396 bytes each, because
  bge-small-en-v1.5 and ms-marco-MiniLM-L-6-v2 are both BERT WordPiece over
  the same vocabulary. So the binary now carries 1.36 MiB to hold 694.72 KiB
  of distinct data. Deduplicating it means one `include_bytes!` shared
  between two models that are not otherwise related, and asserting a
  coincidence of two upstream exports; at this size that trade is not worth
  making, but the duplication is a fact and not an oversight.
- **A cross-reference was wrong in the comment this section is about.**
  The paragraph reattached to `open_semantic` in #29 cited "§10.5's numbers"
  for the lexical column of the labelled set; §10.5 is *Environments: one
  corpus, many resolutions* and the numbers are §10.1's. It was carried over
  verbatim while fixing the attachment, which is how a stale citation
  survives an edit of its own paragraph — corrected to §10.1 here.

  This bullet then guessed that `.github/workflows/ci.yml:44`, which cites
  the same §10.5 for "the measurements that need weights", was the same
  renumbering artifact, and left it for a sweep. The sweep is #33, and the
  guess was wrong twice over. That line entered in `30f66eb` (#2), and
  §10.5 was already *Environments: one corpus, many resolutions* at that
  commit, so no reference moved under anyone. And §10.5 does hold numbers:
  it runs 722 lines and carries measurement tables of its own — recall@6
  and MRR@6 with the arroy candidate-bitmap rows — so "(§9.x, §10.5)" reads
  as "the measurement sections" and is defensible as written. What #29 got
  wrong was citing §10.5 for the *lexical* column in particular. The
  correction stands; the reason given for it here was too broad, which is
  what comes of explaining one wrong citation by a theory about the file
  instead of by the sentence it sat in.

  #33's own correction is elsewhere, and is the sharper find: §38.15 cited
  `§25.5` and `§29.7` for the `open_reranker` fact, and `§29.7` resolves to
  nothing at all — §29 ends at §29.6. Written in backticks here because a
  broken citation cannot be discussed without spelling it, and a sweep
  reading this file should see a literal rather than a pointer to follow.
- **Nothing prevents the pattern returning.** `env!("CARGO_MANIFEST_DIR")`
  joined to a path is still the right thing in tests, examples and sweeps,
  and there is no check that distinguishes those from library code on a
  serving path. A reviewer is the only guard.
- **`~/.cargo/.crates.toml` records an install source that no longer
  exists**, since the builds for this were done in temporary worktrees.
  Cosmetic, and the measure of the fix is exactly that it is now cosmetic:
  before this change, a dangling recorded path and a dead server were the
  same fact.

### 44.7 Not settled

- Whether the reranker's weights should be compiled in at all. §25 settled
  that the server does not rerank and §25.10 records what remains; what is
  not settled is why a build the server runs links 86.80 MiB it cannot
  reach, when the sweeps that do use it build their own binaries anyway.
- Whether path-independence can be asserted rather than inspected. The
  honest test is an installed binary started with its build directory gone,
  which is a shell script and a release build, not a `#[test]` — and CI has
  no weights (§25.9), so the interesting configuration is the one it cannot
  construct.
- Whether a section number can be claimed at all. This was written as §43
  after checking that §43 was free on `main` and on every remote branch;
  #31 merged its own §43 from a branch that did not exist at the time of
  that check, and this section is §44 because of it. Nothing reserves a
  number, the check is a snapshot, and two branches racing for one is a
  merge conflict in the one file that records why the code is the way it
  is. Noted rather than solved — the fix is a convention, and conventions
  for this file belong to whoever maintains it.
- Whether `open_semantic` should degrade instead of failing when the
  tokenizer cannot be loaded. It cannot happen now, which is an argument
  that the question is moot and also the argument that was made last time.

## 45. The rustdoc on these structs *is* the published description, so §38.11's split is one character per paragraph

§38.11 counted 8,417 characters of provenance in the tool schema — 31.8% of
its bytes — and proposed "a `#[doc(hidden)]`-style split, or a `schemars`
attribute carrying a short description beside the long rustdoc one". §39.7
left it open on the grounds that the second form "risks two descriptions
that drift".

Neither form was needed, and the objection dissolves rather than being
answered. The doc comment on a published field is not a *copy* of the
description a caller reads; it is that description. So the split is between
`///` and `//`: the sentences a caller acts on stay doc comments, the
history becomes an ordinary comment two lines below them, and there is never
a second text for the first to drift from. The repair §38.11 asked for is one
slash per paragraph.

### 45.1 Which doc comments are payload, which is not discoverable from the source

The reason 8,417 characters accumulated is that nothing in the source says
which rustdoc crosses the wire. Measured on this surface:

| doc comment on | published as | costs bytes |
| --- | --- | --- |
| a field of a parameter or output struct | that property's `description` | **yes** |
| a variant of an enum | that variant's `description` in `oneOf` | **yes** |
| **an enum itself** | `$defs.<Name>.description` | **yes** |
| **a struct itself** | nothing — `inputSchema.description` is absent | no |
| a `fn`, a `const`, a module | nothing | no |

The two bold rows are the trap. `SearchParams` carries sixteen lines about
§19 and `deny_unknown_fields`, and `NoParams` carries twenty-two about §38.5;
both are free. `Retrieval`, an enum four lines long, carries eight lines
about §41 and §38.6 and they cost 408 characters on every `tools/list`. A
contributor writing the second cannot tell it from the first, and §42 — the
pass immediately before this one — wrote exactly that, in good faith, three
sections after §38.11 measured the problem.

That is §26.14's sentence in its sharpest form yet. The defect did not
survive because nobody had named it; it was named, quantified and left
open, and the surface grew while it was open:

| | `inputSchema` | `outputSchema` | provenance | % of schema | unresolvable links |
| --- | --- | --- | --- | --- | --- |
| §38.11, on `062b573` | 7,399 | 19,030 | 8,417 | 31.8% | 7 |
| `1b09586`, this section's base | 8,028 | 20,084 | **8,947** | **31.8%** | 5 |

The proportion is identical to the figure §38.11 published and the absolute
is 530 characters larger. Nothing was watching it, so it held its share of a
growing schema.

> **A third instance, and the first one an instrument caught.** This section
> was written on `1b09586` and rebased twice while open: onto §43 (#31,
> `8df30bd`) and then onto §44 (#32, `1270204`). It was numbered 43 when it
> was written, 44 after the first rebase and 45 after the second — both
> landed sections had taken the number already. Every reference to it moved
> twice, in DESIGN.md and in five code comments.
>
> The rebase onto §43 is the part worth recording. §43 added `near_found` and
> `near_by_prefix` to `FlagOut` and rewrote `near`'s description, and all
> three carried their provenance in the published text: `DESIGN.md §43 added
> it because…`, `§38.9 proved that…`, and `(§43.3)` / `(§43.4)` inline. 223
> characters, written in good faith while this branch was removing 8,947 of
> exactly that — the third pass in a row to do it, after §42 and this one's
> own base.
>
> §45.4's test was checked against that text rather than assumed to cover it:
> §43's `FlagOut` block was restored verbatim and the test run alone.
>
> ```
> provenance a caller cannot resolve is published in 4 place(s) (§38.11, §45);
> lookup_flag.outputSchema.max_chars: …§26.5's reason, which this tool has the chance to get right …
> lookup_flag.outputSchema.near: …§43.3), so above eight the count is the answer and this list…
> lookup_flag.outputSchema.near_by_prefix: …§38.9 proved that neither resemblance rule can fire there — …
> lookup_flag.outputSchema.near_found: …§43 added it because `near` alone cannot say how much it is…
> ```
>
> Four, not three: restoring §43's block also restores the `max_chars`
> description it inherited unchanged from `1b09586` and this section had
> already split, so the test reports §43's three new or rewritten
> descriptions and one older one in the same breath — which is the right
> behaviour, since it checks the published surface and not a commit range.
> §43 did not touch `max_chars`; that conflict was adjacency, two fields
> inserted above it.
>
> That is the argument for §45.4 being a test rather than a convention, and a
> rebase made it rather than this section's prose. Three passes noticed
> nothing by reading; the fourth was told, in the words of the fields
> themselves, with the path to each one. The split was then applied to §43's
> three descriptions: its caller-facing sentences are kept verbatim, because
> they are good, and only the attributions moved two lines down.

### 45.2 What was moved, and the one rule that decided each case

§38.11's own constraint is the hard part: "The repair is not 'write less'.
§26.6's two sentences about `sections_not_in_index` are what make the field
usable and they belong in the schema. What does not is the paragraph after
them explaining which section measured the defect and which decision
reversed it."

So the rule applied to all 27 descriptions that carried provenance — 25
struct fields, an enum and two of its variants — was: **a sentence stays if
a caller can act on it; it moves if acting on it would mean reading this
file.** A §
number, an incident, a count of what some earlier version returned, and the
reason a field exists at all are provenance. What the field means, when it is
null, what to do when it is set, and the one measurement a caller needs to
choose an argument are not.

Three kinds of case came up, and the third is the one §38.11 named directly:

**A citation inside a sentence a caller uses.** `reindex_man_pages.force`
reads, in part, "without the embedding model a forced pass over this host's
16,292 pages is about a minute against five seconds (DESIGN.md §28.2), and
with it the re-embed dominates — §3.7.12 puts that at two hours." Every
number there is what a caller needs to decide whether to send `force: true`.
Only the two citations left; the sentence kept all three numbers. Same for
`Retrieval::Lexical`'s "(DESIGN.md §10)" and `reindex_man_pages.environment`'s
"(DESIGN.md §10.5)".

**A paragraph of history after a usable one.** The common case, 18 of the 27;
the inline-citation case above is the other 9.
`SectionOut::truncated` keeps "True when this response stops short of the
page — a body cut, or a list cut, or both" and "Each section's
`omitted_chars` and the three `omitted_*` counts say where"; the paragraph
about what the field used to mean and the 10,525-character `zshall` response
is now a `//` comment.

**A rustdoc link standing in for content.** Seven of these, which is
§38.11's count exactly, in two forms: five `` [`Type::field`] `` and two bare
`` [`sections_not_in_index`] ``. §38.11 quoted the worst — `get_see_also.build`
read, in full, "The commit this server was built from. See
[`SectionOut::build`]." A model cannot resolve that, so the field had a
description that said nothing. These were not shortened; they were
*written*. `get_see_also.build` and `lookup_flag.build` now carry the
sentence itself, and the three `environment` echoes say what they are and
when they are null.

One of the seven pointed at itself. `SectionOut::sections_not_in_index`
ended "See [`sections_not_in_index`] for why this is a field and not a
refusal", on the field of that name; the reason lives on `SearchOut`'s field
of the same name, which is what the link meant to say. The other bare one,
on `SearchOut`'s own field, pointed at itself for the same reason. Two of
the seven were therefore unresolvable *and* circular, which is the form a
cross-reference takes when it is written from inside the file it cites.

### 45.3 The measurement

**§46.5 could not reproduce two rows of the table below.** The two schema
rows are identical when `1b09586` is probed again; the `tools/list` frame
and the description counts are not. The figures stand as what was measured
here and are not a baseline anything later subtracts from.

Host `lebesgue`, Apple M1 Pro, macOS 27.2.1, `arm64`, debug profile, probed
off a built binary over stdio against an empty index directory — `initialize`,
`notifications/initialized`, `tools/list`, `resources/templates/list`.
Baseline `1b09586`, which carries §42:

| | base `1b09586` | after §40, before this | **after §45** |
| --- | --- | --- | --- |
| `tools/list` frame | 30,319 | 29,636 | **25,385** |
| `inputSchema`, compact | 8,028 | 7,315 | **6,325** |
| `outputSchema`, compact | 20,084 | 20,084 | **16,628** |
| all `description`s | 17,399 | 16,676 | **12,610** |
| provenance paragraphs | 8,947 | 8,096 | **0** |
| — as a share of schema bytes | 31.8% | 29.5% | **0.0%** |
| unresolvable rustdoc links | 5 | 5 | **0** |
| strings carrying a description | 71 | 71 | 71 |

§45's own contribution is the last column against the middle one: 4,251
characters off the frame, 4,066 off the descriptions, and the 8,096 that were
provenance down to none. The middle column is §40 and §40.6, which took 683
characters by a different route and are measured in §40.6's own table.

The count of described strings is unchanged, which is the check that this
was a split and not a deletion: every field, variant and enum that had a
description still has one. (The table counts `description` strings at every
depth, the three on `Retrieval` and its variants included; §38.11's own
count of "fields" did not reach into `oneOf`.) The three
longest are now `reindex_man_pages.reports` at 854, `chunk_uri` at 679 and
`SearchOut::sections_not_in_index` at 609, against 1,217, 1,064 and 718; the
1,076-character `get_man_section.environment` is 477.

44 tests pass, in both of §38.1's configurations; `cargo clippy --workspace
--all-targets -- -D warnings` is clean in both.

### 45.4 The half that keeps it gone

The provenance was not deleted. It is four lines lower, behind one fewer
slash, which means putting it back costs one character — and §26.10 to
§38.11 is the measured record of that happening across four passes without
anyone noticing.

`no_published_description_carries_this_files_provenance` walks every string
a caller reads — each tool's own description, every `description` at any
depth of both schemas including `$defs`, array items and enum variants, both
resource templates, and `INSTRUCTIONS` — and fails on three markers: a `§`,
the literal `DESIGN.md`, and a `` [`Type::field`] `` rustdoc link. It
examines 82 strings — 8 tool descriptions, 71 schema descriptions, 2
templates and `INSTRUCTIONS` — and asserts more than 50 were found, the
`>= 4` guard of §39.3 at this surface's scale.

Perturbation, reverted: adding "(§26.5). See [`SearchParams::limit`]." to
`SearchOut::limit` fails it with

```
search_man.outputSchema.limit: …§26.5). See [`SearchParams::limit`].…
```

which names the field and quotes the offending text, because a test that
only says "provenance is published somewhere" would send the next reader
through 68 descriptions by hand.

This is the fourth instrument of §39.3's shape in the suite — enumerate the
surface rather than the instances — and the first that asserts a *negative*
over it. The other three check that something published is correct; this one
checks that nothing published is this file's business. The asymmetry noted in
§45.1 is why it has to be mechanical: no reviewer can see from a diff whether
a new doc comment is payload.

### 45.5 Not settled

* **Where the provenance should actually live.** §38.11 says it "is this
  file's job", and this section moved it into `//` comments beside the code
  instead of into `DESIGN.md`. That is strictly better than publishing it
  and strictly worse than §38.11's sentence: the same history is now in two
  places, this file and the source, and nothing checks that they agree. The
  argument for keeping it beside the field is that a contributor about to
  widen a description reads the comment and not §26.4; the argument against
  is that it is the duplication §40 spent two passes removing, in prose
  rather than in numbers.
* **`cargo doc` lost it.** A `//` comment does not render, so the provenance
  that used to appear on `docs.rs`-style output for these structs no longer
  does. This crate is a binary with a thin library and nobody has published
  its docs, so the cost is hypothetical; if that changes, the `#[doc(hidden)]`
  half of §38.11's proposal — or `#[cfg_attr]` on the doc attribute — is
  where to look, and neither was tried.
* **The three markers are a heuristic.** The link marker requires a `::`,
  so the two bare `` [`sections_not_in_index`] `` links §45.2 describes would
  pass it; they are gone, and a reader who adds one back is not stopped. A
  paragraph of provenance that cites no section and links to nothing passes
  it too — "It used to mean a cut body alone" would have, before this pass
  moved it. The test catches the form this project's provenance has always
  taken, which is why it caught seven links and 25 citations, and it cannot
  catch history written without one. Widening it to "no description may
  exceed N characters" is the obvious next turn of the screw and would need
  a number nobody has argued for.
* **Nothing bounds a description's length.** §38.11's complaint was partly
  about size, and the largest remaining description is 854 characters for one
  parameter. Whether `reindex_man_pages.reports` needs 854 characters is a
  judgment this pass did not make: it removed what was provenance and left
  what was argument, and the argument about per-phase counting is long.
* **The numbers here are one run each,** on a debug binary, and the schema is
  not a wall clock: the derive produces it deterministically, the two
  configurations agree to the byte, and the figures are reproducible by the
  probe described in §45.3 rather than being timings.
* **The test runs after the fact, and a section number is not checked at
  all.** §45.4 fails a pass that has already written the provenance into a
  published description, which is what happened on the rebase recorded in
  §45.1 — the author's feedback is a red suite, not a warning where the doc
  comment is typed. A `clippy` lint, or a `#[deny]`-style attribute on the
  published structs, would say it at the point of writing, and neither was
  attempted. Separately, nothing noticed that this section and two landed
  ones had all claimed their number: 43 and then 44 were taken while this was
  open, found both times by reading a rebase conflict. A check of
  `origin/main`'s highest `## N` costs two lines and would have found it
  before any of the three were written.

## 46. A published tool is paid for by every session that connects, and three of the eight are not needed to ask a question

The caller this server was built for asks what a flag does. Three of its
eight tools register a manual tree, forget one, and rebuild the index; an
agent answering a question calls none of them and pays for all three in its
context window on every connect, because `tools/list` and the `initialize`
instructions arrive before it has asked anything. `--read-only` withholds
those three. On this host the two frames together fall from 33,351
characters to 26,782.

The part worth reading is §46.3, where the second surface — the prose in
`initialize`, not the schema — is the one that broke twice, and §46.6, where
the other half of this branch turns out to have been done better by someone
else and is measured rather than described.

### 46.1 What was driven

Host `lebesgue`, Apple M1 Pro, macOS 27.2.1, `arm64`, debug profile, probed
off a built binary over stdio against an empty index directory —
`initialize`, `notifications/initialized`, `tools/list` — which is §45.3's
probe with a second run that passes `--read-only`.

The branch's figures come from `514ca607c919` — `search_man.build`, no
`-dirty`, tracking `HEAD`. The commit that carries this section is not that
one and cannot be: it differs from `514ca60` only in `DESIGN.md` — this
paragraph, and the two rows of §46.5 that the clean stamp changed. An
earlier run against an uncommitted tree read `7e899d3ecb88-dirty`; CLAUDE.md's
rule about the suffix is why it does not appear below.

That is not pedantry, because the stamp is part of `serverInfo.version` and
so part of what the `initialize` result weighs. All three columns in §46.5
carry a clean twelve-character id, which is the only reason that row is
comparable: the `-dirty` run read six characters longer for a reason no
caller would care about. §46.7 has the general version of this.

Both of §25.9's configurations, `cfg(have_onnx_model)` set and unset, the
second by moving the two model symlinks aside for the run and putting them
back. Every figure in §46.5 is **identical** in the two, to the byte, in
both modes, which is the expected answer and worth one line rather than a
table: the router and the instructions are built the same way with or
without an encoder. The `server.rs` suite is 48 tests in each, 47 of them
`7e899d3`'s; `cargo clippy --workspace --all-targets -- -D warnings` is
clean in both and `cargo fmt --all --check` is silent.

### 46.2 Removed from the router, not disabled in it

`rmcp`'s `ToolRouter` offers both. `disable_route` keeps the route in the
map, hidden from `list_all` and refused by `call`; `remove_route` takes it
out. Both pass the test in §46.3, which names each withheld tool and
asserts an error, so the test is not the reason to prefer one. The reason is
what the caller is told: after removal a caller that names
`reindex_man_pages` hears that there is no such tool, which is true of this
server, instead of being accepted by a router that refuses it afterwards.
A refusal invites a retry; "no such tool" does not.

The three names live in one `pub const MUTATING_TOOLS` rather than at the
call site, because the constructor, the instructions and the test all have
to agree about which three they are, and §41's lesson was that three places
holding the same fact is how they come to disagree.

### 46.3 The instructions are the second surface, and they are the one that broke twice

The schema is not the only thing a server sends before being asked
anything. `initialize` carries 5,859 characters of prose describing the
tools, and three of its paragraphs were about the three that write. A
server that withholds a tool and then tells the caller to run it has not
made the surface smaller; it has made it lying.

None of the three could be fixed by deleting a sentence:

* §42.3 made every tool fail the same way on a cold index, with text asking
  for a `reindex_man_pages`. A read-only server has to say something else
  entirely — that the index is empty, that nothing it publishes will fix
  it, and to stop rather than retry — so the paragraph is a different
  paragraph, not a shorter one.
* §39.5 replaced "Every tool takes an optional `environment`", which §38.13
  had found false, with the five tools that take one and the three that do
  not. Withhold the three and the count is four, and the sentence about the
  three that are *about* the environments collapses to a sentence about
  `list_environments` alone.
* The `reports` clause sat beside `max_chars` in the bounded-response
  paragraph. `max_chars` belongs to tools that are still published and
  `reports` does not, so that one is a split rather than a swap — §46.4.

So `instructions()` takes a `bool` and chooses between pairs, and this is
the assertion that matters: the read-only instructions name none of
`MUTATING_TOOLS`, and the default instructions name all three. It has
caught a regression twice, on rebases onto #24 and onto #28. Both times a
section landing on main had added a paragraph that mentions a tool that
writes — §39.5's eight-tool sentence, then §42.3's cold-index paragraph —
and both times the paragraph was correct for the server it was written for.
No reviewer reading either diff would have seen it: it is a new paragraph in
a string constant, and the mode it breaks is not in the diff.

### 46.4 What the default server pays, and why it pays anything

181 characters, and nothing else: `instructions` goes 5,859 → 6,040 and the
schema is byte-identical. The whole of that is the `reports` clause leaving
the bounded-response paragraph for one of its own, which then had room to
say what `register_environment` and `forget_environment` are for and that
none of the three is needed to ask a question.

That paragraph could have been written as a clause inside the existing one,
saving the 181 characters in the default mode and costing a conditional
inside a sentence. It was not, because a paragraph can be appended or not
and a clause has to be rewritten, and §46.3's two regressions were both
somebody editing prose that was right in one mode. A whole paragraph is the
unit the test can check.

### 46.5 The measurement

Baseline `092117a`, this branch's parent, which carries §40 and §45. The
probe was run against `7e899d3`: #33 is the only commit between them and it
changes one line of `DESIGN.md`, so the frames are the same bytes and both
build ids are twelve characters long.

| | base `7e899d3` | branch, default | branch, `--read-only` |
| --- | --- | --- | --- |
| tools published | 8 | 8 | **5** |
| `tools/list` frame | 27,244 | 27,244 | **21,148** |
| `inputSchema`, compact | 6,325 | 6,325 | **3,801** |
| `outputSchema`, compact | 18,071 | 18,071 | **15,433** |
| all `description`s | 16,390 | 16,390 | **12,835** |
| strings carrying one | 81 | 81 | **63** |
| `initialize` instructions | 5,859 | 6,040 | **5,391** |
| `initialize` result | 6,107 | 6,290 | **5,634** |
| both frames | 33,351 | 33,534 | **26,782** |

The three withheld tools cost 6,093 characters of the default listing —
`reindex_man_pages` 3,489, `register_environment` 1,342,
`forget_environment` 1,262 — and the frame falls by 6,096, the extra three
being the commas that held them. The 18 `description` strings that leave are
theirs and only theirs, which is the §45.3 check run the other way round:
there the count had to stay the same because a split is not a deletion, and
here it has to fall by exactly the three tools' own eighteen because a
withholding is not a trim.

**§45.3's figures are not used as a baseline here, and do not reproduce.**
Driven against `1b09586`, the commit that table calls its base, with the
probe it describes: `inputSchema` is 8,028 and `outputSchema` 20,084, both
identical to that table, while the `tools/list` frame reads 30,615 against
its 30,319 and the descriptions 19,714 across 79 strings against its 17,399
across 71. The two rows that are straight serialisations of the schema agree
to the byte; the two that a hand-written walker counts do not. Which walker
is right is not settled, and until it is, the only sound way to use any of
these numbers is the way §46.6 does — one probe, one run, every column of a
comparison taken from the same instrument.

### 46.6 The half of this branch that was dropped, and what it cost to find out

This branch carried a second change through four rebases: the split §38.16
called undesigned, publishing a field's first paragraph and demoting the
rationale below it to a `//` comment. #27 answered the same complaint,
landed first as `7e899d3`, and answered it better. Both changes have the
same parent, `1270204`, so one probe settles it:

| | base `1270204` | §45, as merged | this branch's dropped half |
| --- | --- | --- | --- |
| commit | `1270204` | `7e899d3` | `92c9960` |
| `tools/list` frame | 32,658 | 27,244 | **22,320** |
| all `description`s | 21,513 | 16,390 | **11,693** |
| strings carrying one | 81 | 81 | **81** |

Both kept every described string, so by §45.3's own check both were splits
and not deletions. The difference is the 4,697 characters this branch cut
and §45 did not, and reading them is what settled it:
`sections_not_in_index`'s three causes — which §38.11 names as text that has
to stay — `chunk_uri`'s note that the pages it points at are reachable
through the tools, `truncated`'s pointer to the `omitted_*` fields,
`headings_not_found`'s distinction from `truncated`, `score`'s "use the
order", and the `environment` fields' "echoed rather than resolved". That is
operational guidance, not provenance. A caller acts on all of it, which is
the test §38.11 proposed and this branch's version of the split failed.

The branch was reset to `7e899d3` and the old tip kept as the tag
`superseded-trim-tool-surface`, so the third column above stays checkable.

What it cost was four rebases, one published subtraction that compared two
different populations — §38.11's count of citing *paragraphs* against this
branch's count of whole *descriptions* that cite, subtracted from each
other as though they were the same thing — and a
section that had claimed §39, §42, §43, §44 and §45 in turn. Nothing in this
project tells an open branch that someone else is fixing the same numbered
finding, and §38.16 is a numbered, public complaint that two changes
answered independently. §45.5 already asks for a check of `origin/main`'s
highest `## N`; the cheaper and more useful check is of which `§` a landed
section says it answers.

### 46.7 Not settled

* **The caller cannot ask for the flag, and cannot tell it was used.** It is
  a command-line flag, so whoever writes the MCP client config decides, and
  an agent that discovers mid-session that it needs to register an
  environment can only see that there is no tool for it. Nothing in the
  instructions says a fuller server exists, because a sentence saying so
  would be false on a server that was never meant to have one. Whether the
  read-only instructions should name the flag — so a caller can tell its
  operator what to change — is a question about who reads them, and §30.9's
  complaint applies: the one caller this project has measured was not asked.
* **The 19.7% is arithmetic on characters, not a measured saving.**
  33,351 → 26,782 is two JSON frames, and characters are not tokens. No
  agent was run with and without the flag to see whether it answers the same
  questions more cheaply, or at all — §38.11 priced the schema in characters
  too, and the whole chain of sections since has never closed that gap.
* **One list, and nothing makes a new tool join it.** `MUTATING_TOOLS` is
  three strings. A ninth tool that writes would be published by a read-only
  server unless its author adds it, and the only thing that would stop them
  is §46.3's assertion that the listings are exactly eight and exactly five,
  which fails on *any* new tool and tells the author nothing about which way
  to decide. A marker on the tool attribute itself — the router has one for
  `#[tool]` already — would put the fact where the tool is defined, and that
  was not attempted.
* **It is not a security boundary and the name invites reading it as one.**
  `Index::open` is the same call in both modes and opens the sqlite file for
  writing either way, so `--read-only` is a statement about what this server
  *publishes*, not about what the process can do to the index. §38.1 had to
  clone the live index with `cp -Rc` for exactly that reason, and this flag
  does not help with it. A server that also opened the index read-only would
  be a different and more useful thing, and would have to answer what
  `man://index/stats` does when the file cannot be opened at all.
* **Resources have no mode.** `man://index/stats` and the chunk URIs stay
  published, which is right — both read — but `list_resources` and
  `read_resource` do not consult `read_only` at all, so the flag's promise is
  carried entirely by the tool router. There are no writing resources today;
  there is also nothing that would notice one.
* **Three paragraphs are now written twice.** `COLD_INDEX` and
  `COLD_INDEX_READ_ONLY` say related things in different words, and
  `ENVIRONMENTS` and `ENVIRONMENTS_READ_ONLY` describe the same four tools
  with one sentence's difference. Nothing checks that an edit to one reaches
  the other; §46.3's test only checks which *names* appear. This is §40's
  duplication objection in prose rather than in numbers, and §45.5 raised
  the identical one about provenance living in two places. The honest reading
  is that the project keeps choosing duplication over derivation for text and
  derivation over duplication for numbers, and has not said why.
* **A build stamp cannot name the commit that records it.** §20's rule is
  that a number nobody can attribute is worthless, and §43.1 attributes by
  stamp. But writing the stamp into `DESIGN.md` changes the tree and so
  changes the stamp, so the best any section can do is name the commit it
  measured and say how the recording commit differs — which is what §46.1
  does and §43.1 does not. Whether that is worth a convention
  (measure, commit, amend the stamp, accept that the stamped commit is the
  parent) or worth dropping the stamp for a content hash of the schema
  itself is unanswered. A hash of the two frames would be attributable and
  would not move when prose moves.
* **The figures are one run each,** on a debug binary, and the schema is not
  a wall clock: the derive produces it deterministically, the two
  configurations agree to the byte, and §46.1's probe reproduces them.

## 47. §44 fixed the tokenizer and left 213 MiB of weights on the same path

### 47.1 What was driven

A rebuild, not a review. `819ebb7` was installed with `--target-dir` pointing
at a scratch directory, the build directory was deleted, and only then was the
server handshaked — the order §44.5 argues for, because the previous round of
this had been verified in a directory that was afterwards removed, which
invalidated every check that had passed. The handshake never completed:

```
thread 'main' panicked at .../out/model/model.rs:4470:17:
Failed to load burnpack file .../target819ebb7/release/build/manpage-embed/
0629d00a7b226f49/out/model/model.bpk: I/O error: cannot open ...:
No such file or directory (os error 2)
```

### 47.2 The generated default is a path, not a payload

`burn-onnx` writes a `Model::default` that is `Model::from_file` with the
absolute `OUT_DIR` of the build that produced it baked in as a string
literal:

```rust
Self::from_file(
    "/private/tmp/.../out/model/model.bpk",
    &Default::default(),
)
```

`bge.rs:60` and `minilm.rs:84` both called it. So the binary read 126.75 MiB
of encoder weights, and 86.67 MiB of reranker weights, out of its build
directory on every start, and panicked before serving a frame once that
directory was gone. The generated file also offers `Model::from_bytes`,
documented as "Load model weights from in-memory bytes" — the remedy was
sitting beside the defect the whole time.

### 47.3 Why §44 stopped at the tokenizer

§44 found `tokenizer.json` being read through `CARGO_MANIFEST_DIR` at
runtime, fixed it with `include_bytes!`, and wrote this into the doc comment
on `open_semantic`:

> the weights are already linked in, so the binary is whole and exits on its
> first startup with `tokenizing failed: No such file or directory`

The first clause was false. It is the reason the section stopped: having
asserted the weights were in the binary, the tokenizer became the only thing
left to be read at runtime, and the 711 KiB file got the fix while the
213.42 MiB on the identical path two lines away did not. Nothing checked the
assertion, because an assertion in a doc comment is prose.

§44.6 then listed "nothing prevents the pattern returning" as what it did
not fix. The pattern had not left.

One more thing §44.6 got half right. It called the dangling install source
in `~/.cargo/.crates.toml` cosmetic, and for the *source* path it was: the
binary does not read its checkout. The path that mattered was the **target**
directory, which `.crates.toml` does not record and §44.6 never mentions.
Four installs passed through this undetected because each happened to leave
its target directory in place, or to reuse one — `0629d00a7b226f49` is the
same fingerprint across builds, so a binary could find a `model.bpk` that a
*different* build had written and work perfectly.

### 47.4 The fix, and why the dead reranker gets it too

Both models load with `Model::from_bytes` over `include_bytes!` of the
burnpack file beside the generated code. `Bytes::from_bytes_vec` takes a
`Vec<u8>`, so the slice is copied once at startup rather than mapped;
`Bytes::from_shared` would avoid the copy but is behind a `shared-bytes`
feature and wants the `bytes` crate, and the alignment `from_bytes_vec`
enforces is why it exists.

The reranker gets the same treatment although §30.10 established it has no
callers. Fixing only the encoder would leave `open_reranker` panicking on a
path nothing walks, which is how this defect survived §44 in the first
place: an unreachable wrong thing is still wrong, and is harder to find.

It costs nothing to ship, which was not the expectation. See §47.5.

### 47.5 The measurement

| | bytes | |
| --- | --- | --- |
| encoder burnpack | 132,904,704 | 126.75 MiB |
| reranker burnpack | 90,883,844 | 86.67 MiB |
| binary at `819ebb7`, weights on disk | 65,154,544 | 62.14 MiB |
| binary with the weights embedded | 199,099,520 | 189.88 MiB |

The binary grew by 133,944,976 bytes — 127.74 MiB, against the encoder's
126.75 MiB burnpack and about 1 MiB of everything else. The reranker's
86.67 MiB is **not in it**: `strings` finds no occurrence of
`rerank_generated`, `MiniLmCrossEncoder`, `ms-marco` or `sbert`, where
`bge-small` and the query prefix are both present. Nothing calls
`open_reranker` (§30.10), so the release linker drops the function and
everything it reaches, the embedded `include_bytes!` included. Dead code
turns out to cost dead bytes only in a build that keeps it.

This contradicts the reading §44.6 invites — "the server nonetheless links
86.80 MiB of reranker whenever the weights are on disk". A release binary
built with both models present links none of it. What §44.6's 86.80 MiB
actually measured is not established here and should not be guessed at; it
is listed in §47.8.

Verified the way §47.1 describes: install to a root of its own, delete the
source worktree *and* the target directory, then handshake. The server came
up, published eight tools and one resource, and answered
`search_man{query:"set the clock from a time server"}` with
`man://3/clock/SYNOPSIS` at `0.04040800407528877` — the same score, to every
digit, as `c8ef839` and `819ebb7` returned for that query while reading the
same weights from a file. The embedding is bit-identical in effect, and this
is the first binary this project has produced that survives the deletion of
the directory it was built in.

### 47.6 The guard a machine can hold

No runtime assertion can catch this. During a test `OUT_DIR` is present, so a
model loaded the wrong way loads perfectly — which is why the whole test
suite was green across every build that had this defect. What distinguishes
the two loads is in the source, so `tests/weights.rs` reads the source:
neither module may call `Model::default()` or `Model::from_file(`, and both
must carry their weights with `include_bytes!`.

Its first run failed, on the doc comment above `WEIGHTS` that names
`Model::from_file` in order to explain the rule. It now strips comment lines
before reading the source. A check that reads prose as code fails the moment
someone documents the rule it enforces, and the documentation is not the part
to give up.

This is the part of §44.6's "a reviewer is the only guard" that a machine can
hold. It does not hold the rest: a third model, or a new call site in a file
`SOURCES` does not list, goes unnoticed.

### 47.7 What this decides about §9.6's second question

`models/README.md` ended "Where weights should come from in a shipped server
is still open — see DESIGN.md §9.6", and the second of §9.6's open
questions offered three answers:
bundled in the binary, downloaded into a cache on first `reindex`, or a
user-supplied path. This section is the first of those, and it is now the
decision: **bundled, and distributed as a self-contained binary through
GitHub release assets.**

What that rules out, with the arithmetic: a Python wheel cannot carry this.
PyPI's documented default is 100 MB per file, raised only by request through
`pypi/support`, and requests that exist to bundle data files are exactly the
ones maintainers push back on. The binary is 189.88 MiB, and §47.5 already
spent the obvious saving: the reranker is not in it. What is left is the
encoder, so the only way under 100 MB is to make the encoder smaller — f16
would reach about 125 MiB and still not fit, int8 about 94 MiB and would —
and that buys the fit by changing retrieval quality, which §10 measures and
this project does not trade blind. Release assets cap at 2 GiB, so the size
that closes every registry door is a non-event there.

That question's own aside is the other half of the argument: a local MCP server
arguably should not reach the network at all without being told to. A binary
that fetches weights on first use is a server that does, and the failure
mode it replaces this one with — a cache directory that is missing, stale, or
half-written — is not obviously better than one that cannot happen.

### 47.8 Not settled

* **No release pipeline exists.** `.github/workflows/` has only `ci.yml`,
  and the decision above describes an artifact nothing builds yet.
* **A release built on a CI runner has no weights.** The models are not in
  the repository by design, and `ci.yml` builds a checkout without them on
  purpose — `have_onnx_model` unset, lexical only, which §10.1 measures as
  the worse half. A release workflow therefore has to fetch 213 MiB from
  Hugging Face at pinned revisions and verify them, or be built by a human
  on a machine that has them, and the second is how every binary described
  in this file was produced.
* **Redistribution was not checked.** Embedding the weights means shipping
  them. Both models' licences permit that as far as anyone here knows, which
  is not far enough to put in a release, and neither the archive nor this
  section carries the attribution that permission would come with.
* **One backend per platform is unsettled.** Every binary measured in this
  file was built `--features metal`, which is macOS. What a Linux release
  enables is open, and `claude/record-linux-vulkan-result` suggests somebody
  started asking.
* **The copy at startup is unmeasured.** `from_bytes_vec` copies 126.75 MiB
  and may align-copy it again. No figure here separates that from the
  handshake it sits inside; what can be said is that the verified handshake
  answered `initialize` in 0.1s and the whole four-call probe in under two
  seconds, which is not distinguishable from the builds that read the file.
* **What §44.6's 86.80 MiB measured.** §47.5 shows a release binary links no
  reranker at all, so that figure is about something else — a debug build, the
  burnpack on disk, or an arithmetic slip. It was written two sections ago by
  the same hand and is still unexplained, which is the more interesting half.
* **Whether the reranker should be built at all.** Its bytes are free, so
  §25's measured result is the only argument left, and it is about retrieval
  quality rather than size. What it does cost is build time and a second
  213 MiB download for anyone who follows `models/README.md`.
* **`1_Pooling/config.json` is still not where two documents say it is.**
  CLAUDE.md says to keep it beside the weights and `models/README.md` fetches
  it there. On this host the 190-byte pooling config is beside the weights as
  `pooling_config.json` instead, so the content is kept and the path both
  documents name does not exist.

## 48. The weights were the one input with no provenance, and a release is the first thing that makes that matter

### 48.1 What was driven

§47 decided that the weights are compiled in and the binary is what ships,
and §47.8 listed five things that decision needed and did not have. This
section closes four of them and measures the fifth.

The starting point was a question with an obvious answer that turned out to
be wrong twice over: what revision are the weights we have? `models/README.md`
fetched them from `resolve/main`, so the honest answer was "whatever Hugging
Face served on the morning somebody ran that loop", and nothing anywhere
recorded which morning that was. Every number in this file — §9.4's 3.3e-07
agreement across backends, §10's recall@6 and MRR@6, §31.3's padding ratio —
was measured against bytes with no identity.

### 48.2 The pins, and what they are pinned to

| | encoder | reranker |
| --- | --- | --- |
| repository | `BAAI/bge-small-en-v1.5` | `cross-encoder/ms-marco-MiniLM-L6-v2` |
| revision | `5c38ec7c405ec4b44b94cc5a9bb96e735b38267a` | `233902d25c440f23af6f7d6e94d2946bac0bee0a` |
| licence | MIT | Apache-2.0 |
| last modified upstream | 2024-02-22 | 2026-08-09 |

Two things fell out of resolving those.

**The reranker's repository has been renamed.** It is
`cross-encoder/ms-marco-MiniLM-L6-v2` now — no hyphen before the 6 — and the
name in `models/README.md` has been redirecting rather than resolving. The
API returns `307` for the old one, `curl -fL` follows it, and so nobody saw
it. `build.rs` still names the local directory with the hyphen, so the two
spellings now differ deliberately and the script says so.

**Neither repository ships a LICENSE file.** Both declare a licence in the
model card's metadata and nowhere else, so the attribution a release carries
has to quote the declaration rather than include a file. `scripts/release-notice.txt` does
that, names the revision, and gives the digest of the weights actually
embedded.

### 48.3 Every byte checked against the bytes the measurements used

The pin is worth nothing if it does not name what is already on disk. For the
four files Hugging Face stores in git, the API's `oid` is the git blob id and
`git hash-object` computes the same thing locally; for the two LFS files it is
`lfs.oid`, a sha256, which `shasum` matches. All seven agreed:

| file | | |
| --- | --- | --- |
| bge `model.onnx` | 133,093,490 | sha256 `828e1496…cf35` |
| bge `tokenizer.json` | 711,396 | sha256 `d241a60d…5c66` |
| bge `config.json` | 743 | blob `3992bf89…` |
| bge `1_Pooling/config.json` | 190 | blob `1da070f0…` |
| reranker `model.onnx` | 91,011,230 | sha256 `5d3e70fd…4d4a` |
| reranker `tokenizer.json` | 711,396 | sha256 `d241a60d…5c66` |
| reranker `config.json` | 794 | blob `88bc4f74…` |

So the weights on this host are the pinned weights, and every measurement in
this file retroactively acquires a revision it was made against. That was the
cheap outcome and the one worth having.

It also corroborates §44.6 from upstream rather than from a local copy: the
two `tokenizer.json` files have the same sha256, `d241a60d…5c66`. §44.6
inferred they were identical from an md5 of two files on one machine and
reasoned that both models are BERT WordPiece over the same vocabulary. They
are identical in the repositories they come from.

### 48.4 The script is the single copy

`scripts/fetch-models.sh` holds the revisions and the digests, verifies what
it downloads, re-downloads nothing already correct, and takes `--check` to
verify without fetching. `models/README.md` now invokes it instead of
carrying its own `curl` loop, and `release.yml` invokes the same script.

That is deliberate against §46.7's complaint that this project "keeps
choosing duplication over derivation for text and derivation over duplication
for numbers, and has not said why". These *are* numbers — seven digests and
two revisions — and a second copy of them in a README is a second copy that
can go stale silently. The README used to be that copy, and it had two
defects in it: the `basename` collision §47's predecessor documented, and the
unpinned `resolve/main` nobody had noticed at all.

The first `--check` run found a sixth defect, and it is the one this project
had been told about twice. CLAUDE.md says to keep `1_Pooling/config.json`
beside the model weights even though no code reads it, and `models/README.md`
fetches it there and explains why it matters — it is the file that says this
model pools on `[CLS]` and not on the token mean. On this host it was beside
the weights as `pooling_config.json`: the content kept, the path both
documents name absent. Two documents asserted it and nothing checked it;
`--check` now does, and reported `MISSING` on its first run.

### 48.5 What a release builds, and the backend question §47.8 left open

Four targets, two of each kind, and the backend choice is settled by §9.4
making it a question about speed rather than correctness — every backend
agrees to within 3.3e-07:

| target | runner | backend |
| --- | --- | --- |
| `aarch64-apple-darwin` | `macos-14` | `metal` |
| `x86_64-apple-darwin` | `macos-13` | `metal` |
| `x86_64-unknown-linux-gnu` | `ubuntu-24.04` | `flex` |
| `aarch64-unknown-linux-gnu` | `ubuntu-24.04-arm` | `flex` |

macOS gets `metal` because it is native and because every binary measured in
this file used it. Linux gets `flex`, the portable CPU backend, and does not
get a GPU one — not because CPU is better but because `manpage-embed/Cargo.toml`
says of `wgpu` and `vulkan` that they "are not known to initialize on any
device", and CI proves only that they compile and link there. Shipping a
backend on that evidence would be shipping a server that might not start. A
Linux GPU asset is waiting on a device, not on this file.

The archive carries the binary, the model `config.json` and
`1_Pooling/config.json`, `models/README.md`, and the `NOTICE`. The weights
are inside the binary, so this archive is the only "beside the weights" a
user ever sees, which is where CLAUDE.md's rule now lives for anyone who did
not clone the repository.

Measured on the `16422c3` binary: 199,099,520 bytes of binary become a
97,155,214-byte `tar.gz` — 92.7 MiB, 48.8% of what it compresses, because
f32 weights are high-entropy and gzip cannot do much with them.

### 48.6 It fetches the model, and `ci.yml` says that is deliberately not done

`ci.yml`'s header is explicit: "The measurements that need weights (DESIGN.md
§9.x, §10.5) are a human's job on a machine that has them; a 127 MiB download
per run would not make them any more trustworthy. There is deliberately no
job that fetches the model."

That stays true of CI and does not transfer, and the difference is what the
download is for. CI's refusal is about measurement. A release is not a
measurement: the weights are compiled into the artifact, so a release built
without them is not a slower or less precise release — it is a different and
worse program, the lexical-only half §10.1 measures. The choice is between
this job and releases built by hand on one person's laptop, and §20 is the
argument against the laptop. `release.yml`'s header says this where somebody
changing it will read it, rather than leaving the two files looking like they
disagree.

### 48.7 Not settled

* **Nothing has run.** No tag has been pushed, so every line of
  `release.yml` is unexecuted. The parts checked locally are the script
  (both modes, against real files), the archive assembly and digest (run
  by hand on the `16422c3` binary, which is where §48.5's numbers come
  from), and the YAML parsing. The matrix, the cache, the attestation and
  the publish job have been read and not run.
* **`ubuntu-24.04-arm` is an assumption.** It is the hosted arm64 Linux
  runner label and this repository has never requested one.
* **`--locked` is new here.** `Cargo.lock` is tracked, so release builds
  now pin dependencies where no other job in this repository does. That is
  right for an artifact and means a release can fail on a lock file CI was
  happy with.
* **The attestation is unverified.** `attest-build-provenance` is wired for
  the archive, and nobody has checked that `gh attestation verify` accepts
  what it produces.
* **No install path is documented.** The decision was release assets, and
  `cargo binstall` reads them, but neither the README nor this file tells
  anybody how to install the server or what to put in an MCP client's
  config.
* **The pins will go stale and nothing says so.** A new upstream revision
  is invisible here; the digests only prove that what was fetched is what
  was pinned, never that the pin is current. Whether that wants a periodic
  check or is simply the point of pinning is unanswered.

## 49. Two reviews from outside, of which the top-ranked half had already landed and four findings are work nobody here had written down

Two testers drove the built server without sight of this document —
`CRITIQUE.md` and `critique2.md` — and between them ranked seven things
highest. Four of those seven are answered by sections that landed in the
days between their runs and this one, which is the first thing to establish,
because a finding against a commit that no longer exists is not work. The
other three are, and a fourth that neither tester ranked at all is the most
expensive thing in here.

The part worth reading is §49.4, where both retrievers turn out to discard
the thing that matched at the same line for the same reason, and §49.9.1,
where a reviewer's query differs from a case in `cases.txt` by one word, the
word turns out to be the whole of the difference, and the filter that was
never sent recovers it.

### 49.1 What each tester could see, which decides what each finding is worth

| | `CRITIQUE.md` | `critique2.md` |
| --- | --- | --- |
| commit | `cffbd75` | `127020487cad` (§44, `1270204`) |
| build | lexical-only, third attempt | installed `arm64`, full hybrid |
| encoder | **never initialized** | loaded |
| reranker | never initialized | loaded |
| index | copy, 16,292 pages | live, 16,292 pages, 1.3 GB |
| retrieval mode in effect | `lexical` | `hybrid` |

That table is the whole of why the two reviews disagree about search
quality, and it is not a fact either tester could read off the server it was
driving: `cffbd75` predates `derive_retrieval` — §42 landed it in `2b3dd48`,
the next day — so `CRITIQUE.md`'s server had no `retrieval` field to
report. Its §5 complaint that `man://index/stats` named the BGE model and a
semantic recall while nothing semantic was running is therefore exactly
right about `cffbd75` and exactly the defect §38.6 filed and §41 and §42
built the fix for. It wants no work; it wants a rerun.

`critique2.md` had that fix, and had neither §45 nor §46: its §2, the
schemas carrying "§26.5" and the history of prior defects, is what §45
split and §46 withheld three tools' worth of, both landing after
`1270204`. So of the seven top-ranked findings, four — the administrative
tool surface, the historical-versus-active models, the provenance narrative
in the published descriptions, and `--read-only` as a four- or five-tool
server — are answered, and one of them was answered twice (§46.6).

### 49.2 The reproduction nobody asked for, and the third instrument

`critique2.md` ran the bundled evaluator and reported 82.4% recall@6 with
MRR 0.630 on the curated set and 55.3% with 0.321 on the paraphrase set.
§32.4 and §36 record 82.4% (61/74) at 0.627 and 55.3% (21/38) at 0.320. To
the case and to two decimals, from outside, on a tree this document did not
prepare. §10.4 and §15 both say in so many words that the sets cannot
establish the system is good; what they had never had is somebody else
getting the same number out of them, and that is now on record.

> **§49.9.5 ran it here, and the outside reading was the accurate one.** Both
> recalls reproduce to the case. Both MRRs come back as `critique2.md`'s
> 0.630 and 0.321, not as §36's 0.627 and 0.320, with and without §49.9.3's
> label edit. So this paragraph has it backwards: the agreement is to three
> decimals, and it is `DESIGN.md` that disagrees. §49.9.6 says why: both the
> reviewer and this run read the live store, and §36 read a clone that has
> since been deleted.

The schema figures do the opposite, and usefully. Three readings of the two
frames a client is handed before it asks anything:

| | `initialize` instructions | `tools/list` |
| --- | --- | --- |
| §46.6, base `1270204` | — | 32,658 |
| §46.5, base `7e899d3` | 5,859 | 27,244 |
| `critique2.md`, `1270204` | **5,859** | **32,302** |
| `CRITIQUE.md`, `cffbd75` | 3,354 | ~27,600 |

The instructions agree to the character across two instruments and two
commits. The listing does not: 32,302 against 32,658 on the same commit,
356 apart. §46.5 had already found two of this project's own walkers
disagreeing about that frame and declined to settle which was right; a third
instrument, written by somebody else, lands between them and makes the
question harder to keep deferring. The work is one probe that serializes the
frame rmcp actually writes and counts *that*, with every other reading
retired rather than reconciled.

### 49.3 A reindex holds the lock for hours, and the token that would stop it is already in the argument list

`Index::with` and `Index::with_progress` both take the one mutex inside the
blocking closure and hold it until the closure returns
(`crates/manpage-mcp-server/src/index.rs`). For a search that is microseconds of
contention and the deliberate ceiling the module doc defends. For
`reindex_man_pages` it is the whole pass: §3.7.3 measured 7,447s building
this corpus with embeddings and §9.5.3's build took 6,573s, so a forced
rebuild is a two-hour window in which every `search_man`, every
`lookup_flag` and every read of `man://index/stats` blocks on a lock it
cannot see and was never told about. `critique2.md` ranked this first and is
right to.

Three things are true and none of them helps:

* The walk is on `spawn_blocking`, so the server keeps reading stdin and
  answering pings — which the module doc correctly claims and which is why
  this is not a hang.
* `Progress::tick` is called per unit of work, so there is already a
  callback threaded through parsing, chunking and embedding at the right
  granularity for a cooperative check.
* `reindex_man_pages` takes `context: RequestContext<RoleServer>` and reads
  `context.meta` and `context.peer` from it. `context.ct` is a
  `CancellationToken` that rmcp cancels on `notifications/cancelled`
  (`rmcp` 3.12.1, `src/service.rs:1278`). Nothing in this server reads it,
  anywhere.

So the mechanism is in hand and unused, and the smallest honest change is
`ManIndex::reindex`'s reporter returning `ControlFlow` instead of `()`, with
the check in front of the 500 ms throttle rather than behind it — a tick
that is throttled away must still be allowed to stop the pass. What that
buys is a cancelled reindex, not a concurrent one: a client that drops the
request gets its lock back in one unit of work instead of two hours. The
larger change `critique2.md` also proposes — build a replacement index
beside the live one and swap — is a different and much bigger thing, and
§38.1's `cp -Rc` of the live index is the reason to think it is the right
one eventually.

### 49.4 Both retrievers know which passage matched and both throw it away, one line apart

`CRITIQUE.md`'s §4 reports the workflow that fails: `search_man` finds
`tar(1)` `OPTIONS`, the snippet is about absolute pathnames rather than
about stripping path components, and `resources/read` on the `chunk_uri`
returns the opening of a ~25,800-character section. It proposes returning
the matching passage as a first-class, independently addressable result.
That is new work, and reading the code makes it sharper than the review
could: **the passage is known, and it is discarded on purpose.**

* Semantic. `crates/manpage-embed/src/store.rs`, in the query loop:
  `self.owner.get(&rtxn, &item)?` maps the arroy item — the passage, a
  `u32` — to its chunk id, pushes a `SemanticHit { chunk_id, score }`, and
  drops `item`. `SemanticHit` has two fields and neither is the passage
  (`crates/manpage-index/src/semantic.rs:26`).
* Lexical. `crates/manpage-index/src/lexical.rs`: a chunk is one document plus
  one per flag entry, and the collapse is "keep each chunk's best-scoring
  document and drop the rest". When a flag entry is what scored, the hit
  returned is its chunk.

One reason, stated in both places: the chunk is the id space fusion
compares. `passage.rs`'s own header says a chunk is the wrong unit to embed
and gives `tar(1)`'s `OPTIONS` — 25 KB, 127 flags — as the example, so the
finer granularity exists, at a 900-character window with 150 of overlap.
It exists for the embedder and has never been visible to a caller.

Making it visible is a store change, not a response change, and that is the
part to cost before starting: the `owner` database maps passage id to chunk
id and nothing records *where in the chunk* the passage begins. No offset is
stored anywhere. So the work is an offset beside the owner entry, a passage
id carried through `SemanticHit` and fusion, a snippet cut from the passage
that actually scored instead of from the chunk body around the lexical
terms, and a URI that addresses it — which is a fourth thing §27 and §29
will both have an opinion about, since §29 is the section about a URI that
was readable and not injective. A reindex is required either way; §34 and
§35 are what a format change to this store costs.

The lexical half of this is cheaper and separable: the flag-entry document
that scored is already in hand at the collapse, and `lookup_flag` already
formats exactly that unit well. `CRITIQUE.md`'s other suggestion — detect a
command-plus-flag query in `search_man` and route or boost it — is the same
finding seen from the front, and worth doing only after the collapse stops
discarding the entry, because until then there is nothing better to promote.

### 49.5 §44's lesson has two more instances, and the worse one cannot return an error

§44.2 wrote the general form of this and closed one case: "The graceful
path existed for a model that was never compiled in, not for one compiled
in whose tokenizer went missing." `open_semantic` has two remaining `?`s,
and `CRITIQUE.md` hit both, independently, in its §1 and §2, without
knowing §44 existed.

* `VectorStore::open(&dir.join("vectors"), embedder)?` — the LMDB open. A
  permission error on the environment is an `Err` out of `Index::open` and
  out of `main`, so the process exits before serving a frame, on an index
  whose lexical half is intact and whose 16,292 pages `CRITIQUE.md` went on
  to search once it had built a binary with no weights at all.
* `BgeSmall::from_bytes` → `with_tokenizer`, where the device is acquired
  by `Device::default()` for its value, with nowhere to put an `Err`
  (`crates/manpage-embed/src/bge.rs:70`). A wgpu adapter that cannot be
  acquired does not produce an error for anyone to degrade on; it panics
  behind a call whose signature cannot say so. `CRITIQUE.md`'s Metal build
  failed here. The two embedders differ in signature without differing in
  exposure: bge's `with_tokenizer` returns `Self` outright, minilm's
  returns `Result<Self>` — but only for the truncation parameters it sets,
  and it then calls the same infallible `Device::default()`
  (`minilm.rs:88`), so the fallible signature buys nothing here.

§47 changed the body of the second of these and left the hazard in it.
`Model::default()` — the `from_file` with an absolute `OUT_DIR` baked in as
a string — is now `Model::from_bytes` over weights `include_bytes!` put in
the binary, so the failure §47.1 caught cannot recur. The generated
`from_bytes` is still `-> Self` with a `panic!` inside it, and
`Device::default()` is still called for its value one line above it. What
§47 removed was the input that could go missing; what is left is the
device, which embedding nothing makes acquirable.

So the two instances are not one piece of work. The LMDB one is the shape
§44 already fixed — turn a startup `Err` into `Ok(None)`, let §41.4's
`retrieval: "lexical"` say so, and let §10.1's 47.8% against 65.2% be the
cost — and it is small. The device one requires `with_tokenizer` to become
fallible and `Device::default()` behind it to be replaced by something that
reports, which `burn` may or may not offer; failing that the only honest
options are a `catch_unwind` at the one call site, which this project has
nowhere else and should not acquire lightly, or a probe that acquires a
device before the model is built. Neither is designed, and the review's
framing is the right one to design against: an MCP server that vanishes
from a client is worse than one that answers less well and says so.

### 49.6 The default index path is macOS-only, in a project that compiles for Linux in CI

`crates/manpage-mcp-server/src/main.rs`, `index_dir`: `--index`, then
`MANPAGE_RAG_INDEX` (and the old `MAN_RAG_INDEX`, §56.3), then
`$HOME/Library/Application Support/man-rag`. The third is written out as a
literal. CI's `gpu-backends` job compiles the `vulkan` backend on amd64
Linux (§9.4), §2 reads `MANPATH` and `manpath(1)` rather than assuming
`/usr/share/man` precisely so the corpus is not Mac-shaped, and the
fallback that decides where the index lands is the one place that still is.
On Linux it produces a path under `$HOME` that nothing else on the machine
uses.

Work: an OS-aware data directory. `$XDG_DATA_HOME` then
`$HOME/.local/share` on Linux, the existing path on macOS, and the known-good
answer on Windows — which is `directories` or `etcetera` rather than three
branches written here. One migration question comes with it and is the only
interesting part: an existing Mac index sits at the current path, so the
resolver has to keep returning it, which means the macOS answer is frozen by
compatibility rather than chosen.

### 49.7 Recorded and rejected: the `-32700` silence is rmcp's, deliberate, and has its own test

`critique2.md`'s §5 reports that invalid JSON followed by a valid
`initialize` produced no `-32700`, and worries a client waiting on the
malformed request could hang. Both halves check out and the conclusion does
not.

`rmcp` 3.12.1's stdio receive loop
(`src/transport/async_rw.rs`) classifies the deserialization error.
`Category::Syntax` and `Category::Eof` are logged at debug and skipped, with
the reason in the source: there is no message id to correlate a response to,
replying to invalid data can start an error storm if the peer echoes it
back, and the other official MCP SDKs do the same
(`modelcontextprotocol/rust-sdk#938`). `Category::Data` — well-formed JSON
of the wrong shape — *does* queue an Invalid Request response. There is an
upstream test named `receive_ignores_parse_error` asserting the skip.

The hang cannot happen for the case as described: bytes that do not parse
carry no id, so a client has nothing outstanding to wait on. A client that
sent well-formed JSON-RPC with an id and a bad shape gets an answer today.
Nothing in this repository is the place to change this, and a custom
transport to disagree with four SDKs and the spec's own reading is not
work this server wants. Left standing, deliberately, in §28.6's sense.

### 49.8 `README.md:18` says the server is not started

```
manpage-mcp-server/  rmcp server binary (stdio + optional HTTP)          [not started]
```

Eight tools, two resource templates, completions, progress notifications,
48 tests in `server.rs` alone, and a `Status` table at the top of this file
that has said **Implemented** for some time. The README also offers
"optional HTTP", for which there is no code at all: `grep -rn
"streamable_http\|StreamableHttp\|127.0.0.1" crates/` is empty, and §1 lists
it as a design intention. And the file has a `## manpage-parser` section with a
`### Try it`, a `## manpage-index` section with a `### Try it`, and nothing for
the server — no install line, no MCP client configuration, no mention of
`--read-only` or `MANPAGE_RAG_INDEX`.

Both reviews raised this and `CRITIQUE.md` scored distribution readiness
5/10, which is the only score in either review that is about something
outside the code. The work is small and the ordering matters: a README that
describes installation will be read by someone running `cargo install`,
which is the arrangement §44 found broken, so it is worth writing after
§49.5 rather than before.

### 49.9 Twelve queries, of which five land beside a case the set already holds, and one differs from one by a single word

Between them the reviews offer twelve black-box queries as candidate
regression cases. Four are `critique2.md`'s, run against the full hybrid
index; eight are `CRITIQUE.md`'s, run lexically. The lexical eight say
nothing new by themselves — §15.3 records the lexical half at 55.4% on the
labelled set and 15.8% on the paraphrase set, so poor answers there are the
measured expectation and not a finding — but they are still queries, and
where one lands next to an existing case the comparison is worth having.

> **§49.9.2 corrects the second row below.** `cases.txt:78` is a rank-2 hit
> on current `main`; §3.7.9's table is the 24,077-page alias corpus of
> §3.7.3 and does not describe this build. The row stood on a citation
> rather than on a run, which is the thing §20 exists to forbid.

| review query | nearest existing case | already recorded as |
| --- | --- | --- |
| show which process is listening on tcp port | `cases.txt:70` find out which program is using a port | **a miss** (§3.7.9, and still) |
| recursively copy a directory preserving permissions | `cases.txt:78` copy a file and keep its timestamps | ~~a miss (§3.7.9)~~ — a hit, §49.9.2 |
| replace text in place | `cases.txt:100` edit a file in place with a substitution | not recorded |
| Resolve domain name to IP address | `cases.txt:135` resolve a hostname to an ip address | not recorded |
| Prevent concurrent scripts using an advisory file lock | `paraphrases.txt:109`–`116`, six of them | not recorded |

Two of `critique2.md`'s four looked, before they were run, like cases this
document had already published as misses by name in §3.7.9's table of the
ten prose misses, with the cosine bars and the exact ranks. One of the two
is: row 70 is a recorded miss and still misses. The other is not, and
§49.9.2 is where that came apart.

Whatever is added goes through CLAUDE.md's rule — `man -w` for every target
first, against this host's own manual, not against this index — and §15.1's
audit afterwards, since a query lifted from a reviewer's prose has not been
checked for sharing its target's distinctive words.

#### 49.9.1 The fourth row, run: the word is `hostname`, and nothing else in the sentence

`cases.txt:135` is "resolve a hostname to an ip address" with four accepted
pages, and `CRITIQUE.md` asked "Resolve domain name to IP address" — one
noun changed — and got `git-send-email(1)`. That was a lexical-only run on
`cffbd75`, so it was not evidence against the hybrid configuration. It is
now, because the experiment §49.9 asked for has been run.

`man -w` first, as the rule requires: all four targets are installed —
`getaddrinfo(3)` and `gethostbyname(3)` in the Xcode SDK tree, `host(1)` and
`dig(1)` under `/usr/share/man`. The case is scored on this host, not
skipped, and it has four chances to hit.

Driven through the installed stdio server against the live index.
`man://index/stats` reports `server_build: 819ebb7ca5bc` — `819ebb7`,
current `main`, no `-dirty` — `retrieval: "hybrid"`, `rerank_model: null`,
16,292 pages, 114,814 chunks, 224,085 vectors, arroy probe mean 93.9%. So
this is the hybrid configuration without the cross-encoder, which is §25's
conclusion as it ships. Four spellings, blind, and a fifth with the filter:

| query | accepted page in the top 6 | rank |
| --- | --- | --- |
| `resolve a hostname to an ip address` — the case, verbatim | `gethostbyname(3)` | 5 |
| `Resolve hostname to IP address` | `gethostbyname(3)` | 6 |
| `resolve a domain name to an ip address` | none | **miss** |
| `Resolve domain name to IP address` — `CRITIQUE.md`'s | none | **miss** |
| `Resolve domain name to IP address`, `sections: ["1","3"]` | `getaddrinfo(3)` | 6 |

**One word decides it.** Both spellings carrying "hostname" find an accepted
page; both carrying "domain name" find none. Capitalization and the articles
move the rank by one place and decide nothing — which is the control this
needed, because `CRITIQUE.md`'s query changed three things at once and only
one of them mattered. §12 therefore has its second instance, measured under
hybrid rather than inferred from a lexical run.

Three things temper it, and all three belong in the record:

* **The case was never robust.** Rank 5 of 6 at its best. This is a
  marginal hit falling one place off the end of the window, not a confident
  answer collapsing, and §14's whole argument — that the scores cannot tell
  you which is which — is why nothing in the response said so. The top hit
  is `CURLOPT_RESOLVE(3)` in all five runs at a byte-identical 0.0516.
* **`host(1)` and `dig(1)` never appear at all,** in any of the five runs,
  though both are installed. The two commands somebody with this question
  would actually reach for are absent, and the case only ever scores through
  a C library function. That is a label-quality finding as much as a
  retrieval one: four accepted pages, and in practice the case tests one.
* **The filter rescues it,** at rank 6, with a *different* accepted page.
  `sections: ["1","3"]` displaces the Postfix noise that the blind query
  ranked third, fourth and fifth — `resolve_null_domain`,
  `resolve_numeric_domain`, `trivial-rewrite(8)` — and `getaddrinfo(3)`
  arrives. §16 and §17 said a filter is worth more than its cost and §19
  found the one that was never sent; this is that result again, on a case
  the blind query loses outright.

The failure mode is legible in the misses themselves and is not a semantic
failure. "domain" is a literal term in Postfix's configuration knobs, so the
lexical half returns `resolve_null_domain (no)` and `resolve_numeric_domain
(no)` on a strong two-word match, and the semantic half does not outvote
them. The word "hostname" appears in `gethostbyname(3)`'s own DESCRIPTION
("should point to a NUL-terminated hostname") and in `hostname(7)`, which is
exactly the shared-distinctive-word dependency §15.1's audit exists to
flag and §15.2 counts at 18 of the 74 labelled cases. Whether `cases.txt:135`
is one of those 18 is not established here — that needs `eval --audit`, which
was not run — but the measurement above is what it would look like if it is.

`cases.txt:135` keeps its wording either way: §15.1's rule is that a case
BM25 already ranks is kept rather than reworded, because dropping it would
tilt the set toward flattering the semantic half. Whether the reviewer's
wording should be *added* to `paraphrases.txt` is settled in §49.9.3, and
the answer is no.

#### 49.9.2 The other four rows, run: two more single-reword collapses, one case that misses either way, and one the reranker was not needed for

Same instrument as §49.9.1 — installed stdio server, live index,
`server_build: 819ebb7ca5bc`, `retrieval: "hybrid"`, `rerank_model: null`.
Each row asked twice, blind: once in the existing case's own words, once in
the reviewer's.

| row | asked as | accepted page in the top 6 | rank |
| --- | --- | --- | --- |
| `cases.txt:70` | `find out which program is using a port` | none | **miss** |
| | `show which process is listening on tcp port` | none | **miss** |
| `cases.txt:78` | `copy a file and keep its timestamps` | `install(1)` | 2 |
| | `recursively copy a directory preserving permissions` | none | **miss** |
| `cases.txt:100` | `edit a file in place with a substitution` | `sed(1)` | 2 |
| | `replace text in place` | none | **miss** |
| `paraphrases.txt:109`–`116` | `Prevent concurrent scripts using an advisory file lock` | `flock(2)`, `fcntl(2)` at 5 | **1** |

**Two more instances of §12, and both are sharper than §49.9.1's.** Rows 78
and 100 hit at rank 2 in the set's own words and miss the window entirely in
the reviewer's. §49.9.1's domain-name case went from rank 5 to a miss, which
could be read as a marginal hit jittering off the end; a rank-2 hit becoming
a miss cannot. So the §12 effect is now measured three times on current
`main`, under hybrid, on three unrelated questions.

**Row 70 misses both ways, so it is not a vocabulary finding at all.**
`lsof(8)` and `netstat(1)` are absent from the top six for the case's wording
and the reviewer's alike, and adding `sections: ["1","8"]` does not recover
them — the filtered run returns `zshmodules(1)`, `createdb(1)`, `zshall(1)`,
`snmpd(8)` and two more Postgres option lists. This is §3.7.9's recorded
miss, still missing, and §49.9's table was right to call it a reproduction.
It is also the one row where §49.9.1's filter result does **not** generalise:
one filter rescued one case, and nothing about that was general.

**Row 4 needed neither a reword nor a filter.** `CRITIQUE.md` scored
"Prevent concurrent scripts using an advisory file lock" as Partial; under
hybrid it is `flock(2)` `DESCRIPTION` at rank 1, with `fcntl(2)` at 5 and
`flock(2)` `NAME` at 6. That assessment was a lexical-only artifact, and
§15.3's 15.8%-against-26.3% split is the reason to have expected it. The
six existing `paraphrases.txt` entries for this question already cover it
and want nothing.

**One correction to §49.9's own table.** It called `cases.txt:78` "a miss
(§3.7.9)". That citation is to the 24,077-page alias corpus of §3.7.3, two
corpora and many sections ago, and on current `main` the case hits at rank 2.
§3.7.9's ten-prose-misses table is a record of that build and not of this
one, and §49.9 should not have carried a row forward from it without
re-running — which is §20's rule about attribution applied to this document's
own numbers rather than to somebody else's.

#### 49.9.3 Why none of the three reviewer queries can join `paraphrases.txt`, and the label defect found while trying

§49.9 said the file "has five entries to gain". Reading the file's own rules
rather than its cases, it has none, and that is the useful result of trying.

Three independent gates, and the queries fail two of them:

* **The five-word test.** `eval.rs`'s
  `the_bundled_paraphrases_parse_and_are_not_in_the_other_set` asserts
  `intent.split_whitespace().count() >= 5`, with the comment that anything
  shorter "is a `cases.txt` entry that landed in the wrong file". "replace
  text in place" is four words. Inadmissible as written, by a test, not by
  an opinion.
* **The vocabulary rule, which is the real one.** The file's header: every
  intent is "phrased the way somebody who does *not* know the answer would
  phrase it — in the words of the problem rather than the words of the
  manual", and "a case that shares the page's distinctive vocabulary belongs
  in `cases.txt` instead". The set already holds all three of these
  questions, phrased to that standard, and the comment above each one names
  the words it is avoiding:
  * `turn a machine's name into the number the network uses` — "Does not say
    resolve, DNS, lookup or hostname."
  * `put one word in place of another everywhere in a file` — "Does not say
    substitute, replace, sed or in-place."

  "resolve a domain name to an ip address" says *resolve*. "replace text in
  place" says *replace* and *in place*. "recursively copy a directory
  preserving permissions" says *recursively*, *copy* and *preserving*, and
  `cp(1)`'s own flags are documented as `-R` recursive and `-p` preserve.
  All three are the manual's words. Adding them would not extend the
  paraphrase instrument; it would contaminate it, and §15.2's "mean word
  overlap 53%, zero cases sharing a distinctive word" is the number that
  would stop being true.
* **`cases.txt` is not available either.** It is the unfiltered baseline —
  `a_bundled_filter_never_excludes_an_accepted_page` asserts every case in it
  carries no filter, "so its numbers stay comparable with every earlier
  section of DESIGN.md" — and its 74 is the denominator in §10, §15, §16,
  §32, §34, §36 and §49.2. Three additions would silently restate every one
  of those tables.

So what these three queries are is a **third category this project has no
file for**: wording that borrows the target page's own vocabulary and misses
anyway. That is not what either set measures. `paraphrases.txt` measures
disjoint vocabulary, `cases.txt` measures shared vocabulary and is frozen,
and the interesting case — shared vocabulary that fails — currently has
nowhere to live. §49.10 carries that as the open question it is.

**The label defect.** Checking the candidates' targets turned up something
that needs no new file. `cases.txt:78` is `copy a file and keep its
timestamps = cp(1) rsync(1) install(1)`, and `gcp(1)` — Homebrew's GNU `cp`,
`man -w` at `/opt/homebrew/share/man/man1/gcp.1`, documenting `-R, -r,
--recursive` and `-p  same as --preserve=mode,ownership,timestamps` — is not
in the key. The set's convention is to accept the GNU twin wherever it is
installed, in five other places: `gchmod(1)` at `cases.txt:66` and `:67`,
`gtimeout(1)` at `:75`, `grm(1)` at `:77`, `grealpath(1)` at `:145`, and
`gdu(1)` at `paraphrases.txt:145`. So the omission is an inconsistency with
the file's own rule, which is the same class of defect the 2026-12-04
pooled-arm note describes: "A key that contradicts itself across two files
is a defect whichever side is right."

It also bites exactly here. `gcp(1)` is rank 3 for "recursively copy a
directory preserving permissions" blind and rank 3 under `sections: ["1"]`,
so the reviewer's query is a miss against the key as written and a hit at
rank 3 against the key the convention implies. The fix is score-neutral for
the published figures and can be reasoned rather than re-run: adding a page
to an accepted set can only turn a miss into a hit, `cases.txt:78` already
hits, and it hits at rank 2 via `install(1)` while `gcp(1)` is outside the
window for that wording — so recall and MRR are both unchanged. §49.9.5
measures that and finds it exact in all eight cells, and also finds that the
MRR being held unchanged is 0.630 rather than the 0.627 this sentence
originally named off §36.

A second, smaller one, left alone: `ed(1)` is accepted for substitution at
`paraphrases.txt:180` and not at `cases.txt:100`, so "replace text in place"
— which returns `ed(1)` at rank 3 — is a miss or a hit depending on which
file's key is used for a question both files ask. That is the 2026-12-04
note's defect again, and unlike `gcp(1)` it is not obvious which side is
right, so it is reported rather than fixed.

#### 49.9.4 The audit run: §15.2's row does not reproduce, a label fix three weeks ago broke the property, and so did mine an hour ago

§15.1 built `eval --audit` to stop the paraphrase set's defining claim from
being an assertion. Run now, against the §49.9.1 clone, with the encoder
built in — `cargo build --release -p manpage-embed --example eval
--no-default-features --features metal`, 3m 58s:

| | cases | mean word overlap | sharing a word in <0.2% of pages | in BM25's own top 6 |
| --- | --- | --- | --- | --- |
| `paraphrases.txt`, §15.2 | 38 | 53% | **0** | 3 |
| `paraphrases.txt`, now | 38 | **56%** | **1** | **10** |
| `cases.txt`, §15.2 | 74 | 77% | 18 | 36 |
| `cases.txt`, now | 74 | **78%** | 18 | **38** |

**Not one of §15.2's four moving columns reproduces.** Two of them are
corpus growth and are uninteresting: BM25's own top six goes 3 → 10 and
36 → 38 because the index is 16,292 pages now and was smaller then, and a
lexical ranking changes when the population does. The one that matters is
the zero.

§15 says of the paraphrase set, in its own words, that the audit "exposed"
borrowed wording, five intents were reworded, two replacements were caught
and reworded again, "and the set now has none". It has one:

```
BORROWS LEX rarest "closes" in 0.12% of pages, 7/7 words shared  -> screen(1)
        keep something running after the terminal that started it closes
```

That case did not change. Its *key* did. The 2026-12-04 pooled-arm note in
`paraphrases.txt`'s own header records adding `screen(1)` and `tmux(1)` to
it, for a reason this document still thinks is right — the labelled set
already accepted both, so the same question had two different answer keys
depending on which file it was asked from. But the audit measures overlap
"against whichever accepted page shares the *most* words", so **widening a
key can only raise measured overlap**, and `screen(1)`'s page carries
"closes" where the previously-best target did not. A correct label fix
falsified the audited property of the set, and §15's sentence has been wrong
since the day it landed.

**And then I did it again, in the commit before this paragraph.** The
bundled run above reports 18 for `cases.txt` because `eval` compiles the
sets in with `include_str!` and that binary predates §49.9.3's edit. Auditing
two copies of the file with `--cases` isolates the change exactly:

| `cases.txt` audited | mean overlap | sharing a word in <0.2% |
| --- | --- | --- |
| without `gcp(1)` | 78% | 18 |
| with `gcp(1)`, as committed | 78% | **19** |

```
BORROWS     rarest "timestamps" in 0.15% of pages, 3/4 words shared  -> gcp(1)
        copy a file and keep its timestamps
```

`gcp(1)` carries the literal string "timestamps" twice — `-p  same as
--preserve=mode,ownership,timestamps` — and `cp(1)` carries it zero times,
documenting the same behaviour as "modification time". The word is in 0.15%
of pages, under the threshold. So `cases.txt:78` was a case whose intent
shared no distinctive word with any accepted page, and adding the GNU twin
the set's own convention requires made it one that does. One word, in one
page, added for a reason that has nothing to do with vocabulary.

The fix stays. The 2026-12-04 note's rule is the governing one — a key that
contradicts itself across two files is a defect whichever side is right —
and §15.1 is explicit that the threshold "flags cases for a person to reread.
It is not a filter the set is built by". `cases.txt:78` is now flagged, which
is the audit working. What is recorded here is the cost, because the previous
instance of this was not recorded at all.

**The structural finding is that the audited property has no test, and the
obvious test cannot be written.** §15.1 describes a procedure a person runs
and reads. Two in-convention label fixes, three weeks apart, have each
silently moved its headline number, and in both cases the mechanism was
identical and invisible in the diff: the diff shows a page *name* being
added to a key, and the property it breaks is computed from that page's
*text*, which is not in the diff and not in the repository. Nothing fails.

The first draft of this subsection said an assertion on each set's borrowing
count would have caught both "and would have cost one line". That is wrong,
and checking it is how the useful version of the finding arrived.
`eval::audit` takes a `&ManIndex` and needs it three times — `content_words`
for the intent, `page_words` for each accepted page, and the share of the
corpus carrying a word, which is the verdict itself. So the borrowing count
is a joint function of the case files **and the corpus**, and the repository
holds only the first. Three consequences, none of them one line:

* It cannot live beside the five-word test. `manpage-index`'s own fixtures are
  hand-built tempdir indexes of a few pages, and on a corpus that size the
  0.2% threshold is unreachable in principle: a word in one of three pages
  is 33%, and 0.2% needs at least five hundred. Asserting the real number
  needs the real index, which no CI here builds — §9.4's `gpu-backends` job
  compiles and does not run.
* A hard-coded N fails on corpus growth rather than on a mistake.
  "timestamps" at 0.15% is a fact about this host's 16,292 pages; a case can
  cross the threshold in either direction with no edit to any file. §15.2's
  other three columns moved exactly that way, 3 → 10 and 36 → 38, which this
  subsection calls uninteresting two paragraphs above — and a test that
  cries on the uninteresting movement is a test that gets deleted.
* So what belongs under review is not an assertion but **the audit's output,
  committed**: a table beside the sets giving, per case, the target measured
  against, the rarest shared word and its share, stamped with the corpus
  that produced it. That turns both breakages into lines in a diff, which is
  the exact gap — the property moved and was not in the diff because it was
  not in the repository. It is §49.2's prescription arriving in a second
  place: one instrument, its output recorded, every other reading retired.

§15.1's own argument was that a set claiming its queries avoid their
targets' words "is worthless until 'share a word' means something
checkable". It was made checkable, by a program, and then left to be checked
by whoever remembered to run it.

**On §49.9.3's own argument, the audit agrees, and by a margin.** The two
reviewer candidates, scored as an external set beside two established
`paraphrases.txt` entries as controls:

| intent | rarest shared word | share of pages | words shared |
| --- | --- | --- | --- |
| `recursively copy a directory preserving permissions` | "recursively" | 0.24% | 4/5 → `gcp(1)` |
| `resolve a domain name to an ip address` | "resolve" | 0.34% | **5/5** → `host(1)` |
| `turn a machine's name into the number the network uses` — control | "machine" | 0.70% | 6/7 → `dig(1)` |
| `put one word in place of another everywhere in a file` — control | "word" | 0.83% | 5/7 → `sed(1)` |

Mean word overlap for the two candidates together is 84%, against the
paraphrase set's 56% and close to `cases.txt`'s 78%. Their rarest shared
words are two and three times rarer than the controls', and "resolve a
domain name to an ip address" shares **every one of its content words** with
`host(1)`. Neither trips the 0.2% flag, so this is not the threshold
speaking; it is the two columns §15.1 says to read. §49.9.3's conclusion was
reached from the file's header and is now measured: these are
vocabulary-sharing queries, and `paraphrases.txt` is the wrong file for
them.

#### 49.9.5 The evaluator run: both recalls hold, `gcp(1)` is neutral in all eight cells, and §36's two MRRs are not what this tree produces

§49.9.3 argued from one case that widening a key cannot unhit a case that
already hits, and §49.10 carried that as reasoned rather than run. Run now.

**The rebuild nearly made this measurement worthless, which is the first
thing to record.** `eval` compiles both case files in with `include_str!`.
The 3m 58s build of §49.9.4 was started before §49.9.3's edit and finished
after it — binary at 10:38 against a `cases.txt` of 10:26 in the first
attempt — so `cargo` compared mtimes, found the artifact newer than the
source, and would have printed `Finished` without recompiling. The figures
would have been the old key's, reported as the new one's, with nothing on
screen saying so. `touch` on both set files forced it, and the check that
the force worked is the audit count: 18 before, **19** after, which is
§49.9.4's own isolated number. No figure below was read until that agreed.
This is §44.3's lesson in a second place — a mechanism verified only in the
arrangement it had always been tried in — and it is why §49.9.4 wants the
audit's output in the repository rather than in somebody's terminal.

Host and corpus as §49.9.1: the cloned live index, 16,292 pages, 114,814
chunks, `model Some("bge-small-en-v1.5")`, no reranker.

| | recorded | this run | `critique2.md` |
| --- | --- | --- | --- |
| labelled, hybrid, recall@6 | 82.4% (61/74) §32.4, §36 | **82.4% (61/74)** | 82.4% |
| labelled, hybrid, MRR@6 | 0.627 §36 | **0.630** | **0.630** |
| paraphrase as written, hybrid, recall@6 | 55.3% (21/38) §36 | **55.3% (21/38)** | 55.3% |
| paraphrase as written, hybrid, MRR@6 | 0.320 §36 | **0.321** | **0.321** |
| labelled, lexical | 55.4% / 0.426 §15.3 | 56.8% / 0.437 | — |
| paraphrase blind, hybrid | 26.3% / 0.170 §15.3 | 31.6% / 0.188 | — |

**`gcp(1)` is exactly score-neutral.** Scoring two copies of `cases.txt`
through `--cases`, one with the page and one without, same binary and same
index: 56.8% / 0.437 lexical and 82.4% / 0.630 hybrid, identical in all
eight cells. §49.9.3's claim was right and is now measured rather than
argued, which matters because the audit result in §49.9.4 shows that
reasoning about what a label edit cannot touch is exactly where this project
has twice been wrong.

**The two MRRs are the finding.** §49.2 congratulated an outside tester for
agreeing with this document "to the case and to two decimals". The third
decimal is where it gets interesting: `critique2.md` read 0.630 and 0.321,
this run reads 0.630 and 0.321, and §36 records 0.627 and 0.320. The
reviewer was right and §36 is the outlier. It is not §49.9.3's edit — the
column above is identical with and without it — and it is not nondeterminism,
since the figures reproduce across two case files and repeated runs. So
either §36 measured a state this tree can no longer produce, or one of the
two is an average over a different set of scored cases. §49.10 carries it
unresolved, because guessing which would be the fourth time in this section
that a plausible mechanism was named before being checked.

**Two things the per-case output confirms independently.** The three ranks
§49.9.1 and §49.9.2 read off `search_man` come back from the evaluator
unchanged — `resolve a hostname to an ip address` at 5, `copy a file and
keep its timestamps` at 2, `edit a file in place with a substitution` at 2 —
and all three are in the "found only by hybrid" list, so the single-reword
collapses of §49.9.2 are collapses of a hit the semantic half is supplying.
And the fusion cost §10 describes is visible in the same output: two cases
are **lost** by adding the semantic half, `stop a copy from saturating the
network` from rank 4 and `what do the error numbers in errno mean` from rank
1. That is 21 gained against 2 lost, and the 2 are not hypothetical.

#### 49.9.6 Why §36's MRRs are 0.627 and 0.320: the store is gone, and MRR at three decimals is a property of the forest

§49.9.5 left this open and declined to name a mechanism. Three experiments
name it.

**The code is not the cause, decisively.** §36 landed in `5796080`. Built
there in a detached worktree with the same backend and run against the same
cloned index, its own evaluator reports **82.4% (61/74) at 0.630** and
**55.3% (21/38) at 0.321** — and 56.8% / 0.437 and 28.9% / 0.208 for the
lexical halves. Identical to current `main` in all eight cells. `git log`
also shows no commit touching `cases.txt` or `paraphrases.txt` between
§36 and `819ebb7`, and the files in that worktree are byte-identical to
pre-§49.9.3 `main`. So neither the retrieval code nor the sets moved.

**The store is the cause, and it is a fourth store.** `examples/store
--audit` on the live index against §36's own three columns:

| | §36 cold | §36 forced | §36 fixed | **live index** |
| --- | --- | --- | --- | --- |
| arroy items | 224,085 | 448,170 | 224,085 | 224,085 |
| trees | 110 | 91 | 103 | **104** |
| `next_id` | 224,085 | 448,170 | 448,170 | **226,297** |
| repeated vectors | 3,844 / 134 chunks | 227,929 / 88,661 | 3,844 / 134 | **3,608 / 130** |
| probe mean / worst | 95.2% / 70.0% | 91.3% / 44.0% | 94.5% / 64.0% | **93.9% / 64.0%** |

It matches none of them. `updated_at` is 2026-12-04 12:10 and §36's commit
is 2026-12-05 17:05, so the store every figure in §49.9.5 was read from
predates the section whose numbers it fails to reproduce — and §38.1's
`cp -Rc` discipline is why: §34, §35 and §36 ran their forced passes on
clones, so the store they measured was never the live one and no longer
exists anywhere. §20's rule is that a number nobody can attribute is
worthless; §36's two MRRs are numbers nobody can reproduce, because the
forest they were computed over was thrown away.

**And three decimals of MRR is well inside what the forest decides.**
Varying only arroy's `search_k` multiplier on this one store, same code,
same cases:

| oversampling | probe mean | worst probe | labelled recall@6 | labelled MRR | paraphrase |
| --- | --- | --- | --- | --- | --- |
| ×1 | 0.841 | 0.180 | 82.4% (61/74) | **0.644** | 55.3% / 0.321 |
| ×2 | — | — | 82.4% (61/74) | **0.636** | 55.3% / 0.321 |
| ×4, shipped | 0.939 | 0.640 | 82.4% (61/74) | **0.630** | 55.3% / 0.321 |
| ×8 | — | — | 82.4% (61/74) | **0.630** | 55.3% / 0.321 |

Recall@6 does not move — the same 61 cases, not merely the same count. MRR
spans 0.014, which is more than four times the 0.003 this subsection set out
to explain, and 0.636 and 0.630 are both in that span alongside §32.4's
"unsorted" 0.636 and §36's 0.627. **So the answer is that MRR at this
precision is a property of the approximate layer and the forest, not of the
retrieval design, and publishing it to three decimals asserts a
reproducibility the store cannot deliver.** Recall@6, which is what every
comparison in §10, §15, §16, §25, §32, §34 and §36 actually turns on,
reproduces exactly across two stores, two commits and four ANN budgets.

**The experiment also contradicts §9, which is a bigger problem than the
thing it was run to settle.** §9 justifies the shipped ×4 with a four-row
grid monotone in both columns — ×1 at 73.0% / 0.556 rising to ×4 at 77.0% /
0.587 — and states the claim plainly: "not that 0.962 is good, but that a
drop in it means a drop in answers." On this store a drop in it is not a
drop in answers. The probe mean falls 0.939 → 0.841 and the worst probe
0.640 → 0.180, which is a large drop in the proxy; recall@6 stays at exactly
61/74, the paraphrase set does not move in either column at any setting, and
MRR gets **better**. The shipped ×4 costs 46% more hybrid query time across
the 74 cases — 6.23s against 4.26s — for no measured gain on this corpus.

Two readings, and this subsection does not choose. Either the proxy stopped
tracking when the corpus grew to 16,292 pages, in which case §9's argument
for ×4 has expired and the default is unjustified; or recall@6 at a window
of six is simply too coarse to see what the proxy sees, in which case §9's
grid was reading seed noise as signal in the first place and the agreement
it rests on was luck. Settling it needs the labelled set scored at a wider
window — recall@20, say — where a change of order has somewhere to show up.

> **§49.9.7 ran it and the first reading is right.** recall@20 is 89.2% at
> every budget, the paraphrase set is flat in all four of its cells, and the
> same cases are found throughout. The window was not the problem, so the
> proxy has expired rather than the sets being too coarse.

#### 49.9.7 recall@20, run: the window was not the problem, and §9's proxy has stopped tracking

§49.9.6 left two readings of the same fact — the arroy probe mean moving ten
points while recall@6 did not move at all — and said the way to choose
between them was to score the labelled set at a wider window, where a change
of *order* has somewhere to show up. Every call site in `eval` had
`DEFAULT_SEARCH_LIMIT` written into it, so this adds `--at N`, clamped to
`MAX_SEARCH_LIMIT` because `SearchRequest::with_limit` clamps there anyway,
and announced in the header of every table it prints for the reason §15's
`--paraphrases` label is: a recall figure whose window is not stated will be
compared with the wrong thing.

One store, one binary, one set of cases; only arroy's `search_k` multiplier
varies.

| | probe mean | worst probe | labelled @6 | labelled @20 | paraphrase @6 | paraphrase @20 |
| --- | --- | --- | --- | --- | --- | --- |
| ×1 | 0.841 | 0.180 | 82.4% / 0.644 | 89.2% / 0.634 | 55.3% / 0.321 | 65.8% / 0.331 |
| ×2 | 0.894 | 0.360 | 82.4% / 0.636 | 89.2% / 0.634 | 55.3% / 0.321 | 65.8% / 0.331 |
| ×4, shipped | 0.939 | 0.640 | 82.4% / 0.630 | **89.2% / 0.634** | 55.3% / 0.321 | 65.8% / 0.331 |
| ×8 | 0.977 | 0.840 | 82.4% / 0.630 | 89.2% / 0.627 | 55.3% / 0.321 | 65.8% / 0.331 |

**The window was not the problem.** recall@20 is 89.2% at every budget, as
flat as recall@6's 82.4%, and the paraphrase set is flat in all four of its
cells. Across a grid where the proxy's mean spans 13.6 points and its worst
probe spans **66** — 0.180 to 0.840 — eight of the ten answer-quality cells
are constant to the decimal, and the same cases are found in each. So the
second reading is refuted: recall@6 was not too coarse, because recall@20 is
exactly as blind. §9's proxy has stopped tracking what it is a proxy for.

**What that does and does not say.** It does not say §9 was wrong. Its grid
moved when it was taken — 73.0% to 77.0% recall@6 from ×1 to ×4 — on a
smaller corpus and a different forest, and the claim it made, "a drop in it
means a drop in answers", was supported by what was in front of it. The
finding has expired. The corpus is now 16,292 pages and 224,085 vectors, and
on this store an approximate retriever that returns 18% of the true window
at its worst probe answers these 112 questions exactly as well as one that
returns 84%. Either the labelled sets do not probe the part of the corpus
where the trees are weak, or the vectors the trees miss are vectors no case
needs. Nothing here distinguishes those, and both of them mean the same
thing for the default: **the shipped ×4 now rests on nothing this project
measures.** It costs 46% more hybrid query time than ×1 — 6.23s against
4.26s over the 74 cases — and ×1 is the better configuration on the one cell
that moves at all, labelled MRR@6, at 0.644 against 0.630.

That is an argument for re-deriving the default, not for changing it here.
74 and 38 cases cannot license a change to a retrieval parameter when the
instrument that justified it has been shown blind; what they license is
distrusting both the parameter and the instrument until something better
than either has been built. §10.3's open items are where that belongs, and
§25's reranker conclusion is the precedent for how this project decides a
configuration question it has measured both ways.

**One methodological note, because it looks like a contradiction and is
not.** MRR@20 at ×1 is 0.634, *below* its own MRR@6 of 0.644, which is
impossible if the two are nested — widening a window can only add found
cases, and a found case only adds to the numerator. They are not nested. The
candidate pool scales with the requested limit on both sides —
`request.effective_limit().saturating_mul(over_fetch)` in `lexical.rs` and
`limit * over_fetch` in `lib.rs` — so asking for 20 hits fetches a larger
pool, fuses a different population, and reorders cases that were already
found at 6. Recall is monotone across the two windows and MRR is not
comparable across them at all. Every MRR in this document should be read as
carrying its window, and §49.9.6's point about three decimals applies twice
over here.

### 49.10 Not settled

* **Neither review's headline finding is the most expensive one in here, and
  both reviews imply it.** §26.11 measured that one real client ignores
  `structuredContent` entirely and never shows `outputSchema` to the model —
  59% of `tools/list`, at the time — and `CRITIQUE.md` independently asks
  for exactly that measurement before the benchmark run. §46.7 admits the
  33,351 → 26,782 saving is arithmetic on characters with no agent run
  either side of it. Put together: the whole chain from §38.11 through §45
  to §46 has been trimming a frame that at least one client may not put in
  front of the model at all, and nothing in this document knows which half
  of it is paid for. That is one afternoon's measurement against a real
  client and it gates the value of five sections.
* **The four-arm experiment is the right design and this document has not
  mentioned it once.** `CRITIQUE.md` proposes Terminal Bench with no MCP,
  exact lookup plus section retrieval, lexical search, and full hybrid with
  reranking — four arms that would say which component earns its keep rather
  than whether the whole thing helps. §25 concluded the reranker loses on
  this project's own sets; an arm-by-arm run is the only thing that could
  overturn or confirm that from the caller's side, and §30.9's complaint —
  the one caller this project has measured was never asked — is what it
  answers. It is also by far the most expensive item in this section.
* **Two of the four new work items want a reindex and nothing coordinates
  them.** §49.4's passage offsets and §49.5's LMDB degradation both touch
  the vector store, and §49.4 changes its format. Doing them in the wrong
  order means two rebuilds at §3.7.3's 7,447s.
* **`CRITIQUE.md` scored seven dimensions and this section verifies none of
  the scores.** Lexical retrieval relevance 5/10 and context efficiency
  6/10 are the two low ones, and both are read off a configuration — no
  encoder, pre-§45, pre-§46 — that cannot be driven again. The scores are
  recorded here as a reviewer's judgment and are not treated as
  measurements; §20's rule about a number nobody can attribute applies to
  somebody else's numbers too.
* **The audited property has no test, and it cannot have the cheap one.**
  §49.9.4 is the correction: `eval::audit` needs the index, so the borrowing
  count is a joint function of the case files and the corpus, and only the
  files are in the repository. A hard-coded count would fail on corpus
  growth instead of on a mistake, and no CI here builds an index to assert
  it against. The shape that would work is designed — commit the audit's
  per-case output, stamped with the corpus, so a label edit moves a line in
  a diff — and what is not designed is where that table lives, what
  regenerates it, and whether a stale one is worse than none. **`cases.txt`'s
  count is 19 and stays there:** `gcp(1)` was kept on the 2026-12-04 rule,
  which is a decision taken and not a measurement, and it is written down
  here because the identical decision in December was written down nowhere.
* **The interesting category has no file.** `paraphrases.txt` measures
  disjoint vocabulary and `cases.txt` measures shared vocabulary and is
  frozen as the unfiltered baseline. §49.9.3's three reviewer queries are
  neither: they borrow the target page's own words — *resolve*, *replace*,
  *recursively*, *preserving* — and miss anyway, three times at rank 2 or
  better in the set's own phrasing. §15.1 says a vocabulary-sharing case
  "belongs in `cases.txt`", and `cases.txt` cannot take one without
  restating the denominator in §10, §15, §16, §32, §34, §36 and §49.2. So
  the finding §49.9.2 measured three times has nowhere to be recorded as a
  case, only as this prose. A third file — shared vocabulary, filtered,
  its own denominator — is the obvious answer and is not designed; the
  question it would have to settle first is what it is a baseline *for*.
* **The shipped oversampling rests on nothing currently measured, and this
  is not enough to change it.** §49.9.6 found §9's proxy no longer tracking;
  §49.9.7 ran the experiment that could have excused it and the excuse does
  not hold — recall@20 is 89.2% at ×1, ×2, ×4 and ×8, the paraphrase set is
  flat in every cell, and the same cases are found across a worst probe
  spanning 0.180 to 0.840. So an approximate retriever returning 18% of the
  true window at its worst answers these 112 questions exactly as well as
  one returning 84%, and the shipped ×4 buys 46% more query time for nothing
  either set can see. What is *not* established is that ×1 is safe: either
  the sets do not probe where the trees are weak, or the vectors the trees
  miss are vectors no case needs, and 112 cases cannot tell those apart.
  Re-deriving the default needs an instrument that is not the thing just
  shown blind. §25 is the precedent for deciding a configuration question
  measured both ways.
* **MRR is not comparable across windows, and this document compares it.**
  §49.9.7's note: the candidate pool scales with the requested limit, so
  MRR@20 and MRR@6 fuse different populations and reorder cases found at
  both — which is why ×1 reads 0.644 at six and 0.634 at twenty. Recall is
  monotone across windows; MRR is not. Every MRR in this document is a
  figure about one window and none of them says which in its own cell.
* **No tester was asked to run again.** Four of seven top findings are
  answered by commits that landed after both runs, which is the best
  possible outcome and also means the reviews cannot be used to check the
  fixes. A rerun of `critique2.md`'s probe against `819ebb7` would cost one
  invocation and settle §49.2's third column; nothing has requested it.

## 50. Three dry runs of `release.yml`: the risk was not where §48.7 put it, and two of the three failures were not where I looked first

### 50.1 What was driven

`release.yml` dispatched manually against `main` at `2ca279f`, run
`47674133939`, which is the first time any of it executed. §48.7 listed six
unverified things and ranked `ubuntu-24.04-arm` being a real runner label as
the headline risk. That label was fine. Two things nobody had listed broke
instead, and the leg expected to be least interesting passed end to end.

| leg | verdict |
| --- | --- |
| `x86_64-unknown-linux-gnu` | success, artifact verified |
| `aarch64-unknown-linux-gnu` | failure, in `Build` |
| `aarch64-apple-darwin` | cancelled in the same second, no runner |
| `x86_64-apple-darwin` | never started; cancelled by hand after 20 minutes queued |

### 50.2 `macos-14` is not a configuration this repository can run

The arm64 macOS job was cancelled at `16:37:08`, having started at
`16:37:08`, with no runner assigned and no steps. The reason is not in the
job log — there is none — but in the check run's annotation:

> failure: The configuration 'macos-14-arm64-us-default' is not supported

So the label was wrong, and wrong in a way that produces no log, no error in
the run view, and a conclusion of `cancelled` rather than `failure`. The
repository is public, so this is not a minutes or billing limit.

`macos-13` behaved differently and no better: queued for twenty minutes with
no runner and no annotation at all, until it was cancelled by hand. Nothing
distinguishes "this label will never be scheduled" from "the queue is busy"
from the outside, which is worth knowing before anybody waits on one again.

Both macOS targets now build on `macos-latest`, the only label GitHub
guarantees resolves to something, with the x86_64 one cross-compiling. That
is a guess with better odds, not a verified fix; §50.6.

### 50.3 Linux arm64 cannot compile `gemm-f16`, and no backend avoids it

Eleven instances of `error: instruction requires: fullfp16`, ending
`error: could not compile gemm-f16 (lib) due to 11 previous errors`. The
baselines explain it exactly:

| target | baseline features |
| --- | --- |
| `aarch64-apple-darwin` | `fp16`, `neon`, `v8.1a`, `v8.2a`, `v8.3a`, `v8.4a` |
| `aarch64-unknown-linux-gnu` | `neon` |

Apple Silicon has FP16 in its baseline and generic ARM64 Linux does not, so
the same crate that compiles silently on every machine this project has been
developed on cannot compile for the other ARM64 target.

The tempting fix was a different backend, and it does not exist.
`gemm-f16` arrives as `gemm` → `burn-flex` → `burn-dispatch`, and
`burn-dispatch` depends on `burn-flex` unconditionally: `cargo tree -i
burn-flex` with `--no-default-features --features ndarray` shows it anyway.
Every backend this project can select pulls the crate that cannot build.

`-C target-feature=+fp16` does compile it, and raises the floor to
ARMv8.2-A. That is satisfied by Graviton2 and later, by Ampere Altra, and by
anything that calls itself cloud ARM; it is not satisfied by a Cortex-A72,
which is a Raspberry Pi 4, where the binary would die of `SIGILL` on its
first matrix multiply. Shipping an artifact whose entire claim is
self-containment and which crashes on a plausible machine is worse than not
shipping it, so **there is no Linux arm64 asset.** The decision is recorded
rather than hidden behind a target list, because the next person to add that
target will hit the same eleven errors.

### 50.4 What the one green leg actually proved

More than the matrix did. `x86_64-unknown-linux-gnu` ran every step — cache
miss, fetch at the pinned revision, `--check` over what it fetched, build,
archive, digest, upload — and the artifact holds up to inspection:

* 82.0 MiB `tar.gz` from a 148.79 MiB ELF. Smaller than the 92.7 MiB and
  189.88 MiB of §48.5's macOS figures, which is the backend: no Metal
  shaders.
* The digest the runner wrote is the digest recomputed locally after
  download: `02a837e5…810e`.
* `models/bge-small-en-v1.5/1_Pooling/config.json` is in the tree, so
  CLAUDE.md's rule holds in the artifact a user receives and not only in a
  checkout.
* `NOTICE` substituted both placeholders: "man-mcp-server main, built from
  2ca279f35c8475b5c582da84dbe1e4bf2713be46". `main` because `GITHUB_REF_NAME`
  on a dispatch is the branch; a tag would put the tag there, which is the
  case nobody has run. The binary carries the pre-rename name because that is
  what the artifact says: the template at that commit reads `man-mcp-server
  @VERSION@, built from @COMMIT@.`, and §56's pass briefly rewrote this
  quotation of it (§56.6).
* The binary names no `model.bpk` path and contains no `ms-marco` string.

That last point is §47.5 reproduced on a different operating system, a
different backend and a different linker, by a machine that has never seen
this checkout. The dead-strip was not an artifact of one toolchain.

The pinned fetch working on a cold runner is the part §48 most needed and
could not test: §48.3 only ever proved that the pins matched files already on
this host.

### 50.5 The action pins were a year stale

The run warned that `actions/checkout@v4`, `actions/cache@v4` and
`actions/upload-artifact@v4` target Node 20 and were being forced onto
Node 24. Current majors are `checkout` v7, `cache` v6, `upload-artifact` v7,
`download-artifact` v8, `attest-build-provenance` v4 and
`action-gh-release` v3 — so the file was written against versions old enough
to be deprecated at birth. `ci.yml` was already on `checkout@v5`, which is
the version this file now uses too; the rest move to current majors.

This is the kind of thing a dry run is for and a review is not: every one of
those pins reads as plausible.

### 50.6 The second run: `macos-latest` schedules, and the road to the test had a pothole

Run `47675105731`, the same workflow with §50.2's and §50.3's fixes, on the
branch carrying them.

`macos-latest` resolves. Both macOS legs were assigned runners within four
seconds, and both went on to build and archive, which also puts the pinned
fetch and its `--check` on a macOS runner for the first time. So §50.2's
guess was right, and the earlier failure was the label and nothing deeper.

The leg that had passed then failed, and not for any reason in §50.5's pin
bump, which was the first guess and the wrong one. `GITHUB_REF_NAME` is the
tag on a release and the *branch* on a dispatch, and this branch is
`claude/release-dry-run-fixes`. The slash went into the archive name, so

```
tar -czf "dist/$name.tar.gz"
```

wrote `dist/manpage-mcp-server-claude/release-dry-run-fixes-….tar.gz` — one
directory down, created without complaint by the `mkdir -p` above it. The
step reported success with the archive on disk, and `upload-artifact` failed
on a glob that matched nothing. An artifact *name* cannot contain a slash
either, so the next step would have failed too.

`v0.1.0` has no slash. A tagged release would never have hit this, which
makes it a defect that exists only on the road driven to test the road — and
the reason it is worth a subsection is that the first run's green leg had
hidden it: run on `main`, which is also slash-free.

The fix flattens the ref for the file name and leaves `NOTICE` quoting the
real one.

### 50.7 The third run: three artifacts, and one of them runs here

Run `47677109451`, the ref-name fix on the same branch. Every leg green,
`publish` skipped as designed, and three archives on disk for the first time:

| asset | archive | binary |
| --- | --- | --- |
| `aarch64-apple-darwin` | 93.41 MiB | 183.33 MiB |
| `x86_64-apple-darwin` | 93.56 MiB | 186.24 MiB |
| `x86_64-unknown-linux-gnu` | 82.00 MiB | 148.79 MiB |

Each archive's recorded `.sha256` matches what `shasum` computes here, each
holds the same five entries — the binary, `NOTICE`, `models/README.md`,
`models/bge-small-en-v1.5/config.json` and
`models/bge-small-en-v1.5/1_Pooling/config.json` — and each `NOTICE` has its
`@VERSION@` and `@COMMIT@` substituted. `lipo -archs` confirms `arm64` and
`x86_64` respectively, so **the cross-compile works**: that bullet leaves
"Not settled".

The arm64 archive was extracted on this machine, outside any build tree, and
handshaken. It answered `initialize` in 1.7 s, listed its eight tools, and
returned

```
"page_name":"clock","score":0.04040800407528877
```

— the same seventeen digits every local build has returned since §47. Nothing
on `stderr`. This is the first time a release artifact has been *executed*
rather than inspected, and it is the one thing §47's whole investigation was
for: a binary built on a machine that no longer exists, run from a directory
that was never its `OUT_DIR`, loading its weights anyway. The score matching
is a second fact, since this binary was built with `metal` and the local ones
with `flex`; where that arithmetic actually ran was not determined.

Two strings in the binary look like the defect and are not, which is worth
recording because the next person to grep will find them:

* `…/target/aarch64-apple-darwin/release/build/manpage-embed-…/out/model/model.rs`
  is a panic location — the `file!()` of the generated source, baked in by
  every `expect` in it. There is no `.bpk` string anywhere in the binary at
  all, which is the check that matters.
* `rerank_model` is a serde field name in the index metadata, next to
  `embedding_model` and `updated_at`. It is the index format, not weights.

### 50.8 Not settled

* **Neither macOS binary has run on an x86_64 Mac.** The arm64 one runs
  here (§50.7); the cross-compiled one is the right architecture and that is
  all that is known about it. There is no Intel Mac in reach to settle it.
* **A macOS binary is 34.5 MiB larger than the Linux one** and nothing here
  explains the difference. `metal` against default features is the obvious
  suspect and was not measured, so it stays a suspect.
* **The attestation and the publish job remain unrun.** Both are gated on
  `github.event_name == 'push'`, so only a tag reaches them, and
  `gh attestation verify` has still never been pointed at anything.
* **A cancelled job that never started looks like a configuration error only
  in the annotations API.** Neither `gh run view` nor the run's own log says
  anything. Worth remembering, not worth automating yet.
* **No install path is documented** — unchanged from §48.7, and now there
  are three verified artifacts to document one for. This is the largest
  thing left: the pipeline produces assets nobody is told how to use.
* **The Linux asset walks straight into §49.6.** `index_dir` falls back to
  `$HOME/Library/Application Support/man-rag`, a literal, so the Linux
  binary this pipeline now ships will put its index somewhere no Linux
  machine keeps data. §49.6 found that by reading; shipping a Linux asset is
  what turns it from untidy into user-facing, and the install path above
  cannot honestly be written before it is fixed.

## 51. The token was in the argument list the whole time, and reading it turned three counts into claims about intent

§49.3 named this and did not fix it: "a reindex holds the lock for hours,
and the token that would stop it is already in the argument list". Both
outside reviews put it first — `critique2.md` as its one High, `CRITIQUE.md`
in its §1 — and they are the only two findings in §49 that a user can hit
without reading any of this file. This is the fix, and the interesting part
is not the cancellation.

### 51.1 What was driven

`cargo test -p manpage-index --test index`, 56 cases, on `fbedb88` plus this
change. No wall clock here is a measurement: the suite's fixtures are 12 and
40 generated pages, and the figure that matters — §3.7.3's 7,447 seconds for
the host's own manual — is the one this section is about and the one it did
not re-run. What was checked is behaviour, in the four tests §51.6 lists.

### 51.2 The shape, and why it is not rmcp's token

rmcp puts a `CancellationToken` on `RequestContext`, cancels it on
`notifications/cancelled` and on a dropped connection, and
`reindex_man_pages` has taken a `RequestContext` since it was written. One
`grep` for `.ct` over `crates/manpage-mcp-server/src/` returned nothing.

The token does not reach `manpage-index`, and should not: the same `reindex` is
called by three examples and a test suite with no async runtime between
them, and dragging tokio into the lexical crate to ask one question would be
the shape §47.5 complains about from the other direction. So the boundary is
the one `semantic::SemanticIndex` already establishes — this crate names what
it needs, somebody else implements it:

```rust
pub struct Cancel<'a> {
    asked: Option<&'a (dyn Fn() -> bool + Send + Sync)>,
}
```

`Cancel::none()` for every caller with nobody to ask, which is all of them
but one, and the server adapts its token in a line:

```rust
let withdrawn = || token.is_cancelled();
index.reindex(&request, report, &Cancel::when(&withdrawn))
```

It is a required third argument rather than an `Option`, for the reason
`Confinement`'s own doc comment gives for being one struct rather than three
arguments: "adding an axis is a change every retriever has to look at". That
cost twenty call sites, which is the price of the property.

### 51.3 Where it is asked, and the floor that is left

Three places, all of which the pass already stopped at to report:

| Point | Granularity | What is lost |
|---|---|---|
| Each page, after its writes are in the transaction | 1 page | nothing |
| Each batch, after the commit and the embed flush | 500 pages | nothing |
| Inside the embed reporter | one flush | nothing |

Stopping is not aborting. The pass stops *taking new work* and then runs the
completion it always runs — commit the lexical writer, embed what is
buffered, build the trees, sweep what it removed, rebuild the facets — so
what landed is committed and searchable, and every page it never reached has
no fingerprint written. That state is not a new one to reason about: it is an
incremental pass that did less, which is what every pass after the first one
is. §51.6's second test is that property.

The floor is one embed flush. `SemanticIndex::index_pages` takes a reporter
and not a predicate, so a flush cannot be interrupted part-done; widening
that reaches every implementation of the trait, and §51.7 leaves it open.
What this buys against 7,447 seconds is a stop inside one batch of 500
pages rather than at the end of the pass, which is the difference the two
reviews asked for.

### 51.4 The three counts were about intent, and a stopped pass made that visible

The defect this section is actually worth recording. `report.indexed`,
`report.updated` and `report.folded` are incremented in the *decision*
phase, before a single page is parsed — they count what the pass resolved to
do. On a complete pass intent and outcome are the same thing and nobody had
any reason to notice. The first test of cancellation printed this:

```
ReindexReport { indexed: 40, updated: 0, ..., cancelled: true }
```

against a `stats()?.pages` of 4. A report claiming forty indexed pages for
four written ones is the worst available kind of wrong: §20's rule is that a
number nobody can attribute is worthless, and this is a number that looks
attributable and is not. It is narrowed now, from the set of pages the loop
reached, and guarded on `stopped` so a complete pass takes a path no
arithmetic touches and every figure in §10 through §36 stays the figure that
was measured.

Two more of the same shape, each of which would have been a silent wrong
answer rather than a wrong number:

* **`displaced` released claims from pages the pass never rewrote.** The
  list is built in the decision phase for every page whose bytes are about
  to move, and releasing a claim is only correct once they have. A pass
  stopped at page 4 of 40 would have unclaimed 36 pages that are still
  correctly indexed, and `sweep_unheld_pages` would then have dropped them.
  It is keyed by page now and filtered to what the loop reached.
* **The lexical environment scheme flag would have been set by a cancelled
  first pass.** `!scoped && report.skipped == 0` is the guard, and both hold
  on a first pass that stopped after four pages — nothing scoped, nothing
  skipped. The flag means "every live page carries its environments, so the
  clause can be required", and requiring it against 36 unwritten documents
  is §12.4's defect with the filter on the other side. `!stopped` is in the
  conjunction.

And one that is a number rather than an answer: `semantic_recall` is read as
a property of the corpus — §9's proxy was trusted for twenty sections on
exactly that reading, until §49.9.6 — so a withdrawn pass records none.

### 51.5 What is published

`cancelled: bool` on `ReindexReport` and on `reindex_man_pages`'s output,
rather than an `Err`. An error would throw away counts that are now correct,
and §19's rule about silently widened answers cuts the other way here: a
pass that did less and says so is the honest shape. The caller that
cancelled has by definition withdrawn the request it would arrive in, which
is the argument for not spending a protocol error on it; the caller that
cancelled on a timeout and then reads `man://index/stats` is the one this
field is for.

### 51.6 The tests

Four, in `crates/manpage-index/tests/index.rs`, over a generated tree so the
corpus is the subject rather than a fixture's prose:

* `a_withdrawn_pass_stops_early_and_says_so` — `cancelled` true, and fewer
  than 40 pages written. This is the test that found §51.4.
* `a_withdrawn_pass_leaves_an_index_the_next_pass_finishes` — `stats().pages`
  equals what the report claims, then an ordinary incremental pass brings
  the corpus to 40 and skips on their fingerprints exactly the pages the
  first pass wrote. The resumability property, asserted rather than argued.
* `a_withdrawn_pass_records_no_recall_check`.
* `an_uncancelled_pass_is_unchanged` — the regression guard for every number
  in this file.

Plus two unit tests on `Cancel` itself, of which the second is the one worth
having: `the_answer_is_read_every_time_rather_than_once`, because a `Cancel`
that cached its first answer would run the pass to the end and pass every
other test here.

### 51.7 Not settled

* **A flush cannot be interrupted.** §51.3's floor. `index_pages` takes a
  reporter, not a predicate, and the honest fix changes
  `semantic::SemanticIndex` for every implementation. Whether a 500-page
  batch is a short enough stop is unmeasured on the real corpus, which is
  the one measurement this section most obviously owes.
* **The lock is still held for the whole pass.** This is the half of
  `critique2.md`'s finding that is not fixed: a *running* reindex still
  blocks every query, and cancellation only gives the caller a way out. The
  review's other suggestion — build a replacement index and swap it in
  atomically — is the fix for that and is a much larger change; §49.10's
  note about §49.4 and §49.5 both wanting a reindex is the coordination
  problem it would land in.
* **Nothing tests that rmcp cancels the token.** The four tests above drive
  `Cancel` directly. That `notifications/cancelled` reaches
  `context.ct` is rmcp's documented behaviour and is read, not run — the
  same standing §41.8's second bullet had before §42.4 measured it, and the
  configuration that would demonstrate it is a client that cancels mid-pass.
* **A pass cancelled during the tree build runs to completion.** `arroy`
  builds over every vector at once and offers no way to observe it
  part-done, which §progress already records for progress and which applies
  here for the same reason. On a first index that is the longest step in the
  function, so the worst case for stopping is a pass withdrawn one page
  before the build starts.
* **`indexed` and `updated` still count a page that failed to parse.** Found
  while narrowing them and left alone: the increment happens in the decision
  phase and `report.failed` is incremented later, so a complete pass over a
  tree with a broken page reports it in both. Pre-existing, unrelated to
  cancellation, and a one-line change nobody has priced against the figures
  in §10 and §36 that were measured with it.
* **The section number was checked, twice, and still collided.** This is the
  fifth instance of what §44.7 recorded and §45.5 specified a two-line fix
  for, and the first where both branches ran a check and both were right
  when they ran it. The check here was wider than §45.5 asked for — every
  remote ref, not just `main` — and found 49 on three of them, including an
  unmerged `## 49` on `claude/release-dry-run-fixes`. So this section was
  written as 50. That branch then renumbered itself to 50 and merged, and
  this section became 51 after the fact.

  What that settles is that §45.5's fix is not sufficient and never was.
  A snapshot cannot see a sibling's unmerged section, and widening it to
  every remote ref does not help when the sibling merges in between — which
  is the case that actually happened, twice, in one afternoon. The number is
  a claim on shared state with no reservation and no verification, and the
  thing that would work is a CI check on the pull request that fails when
  the branch's highest `## N` is not greater than `main`'s. That is still
  not written, and it is now the only item in this file whose cost is
  measured in sections renumbered: §44, §45, §49, and this one twice.
## 52. §49.4's cheap half: the flag entry that won is carried, the passage it came from is not

### 52.1 What was driven

A question about the data model: does the vector for `cp(1)`'s `-r` point at
`-r`, or at all of `cp(1)`'s options? The answer was already yes — §8.1 chose
one vector per `FlagEntry` and §3.7.8 gave each entry its own lexical
document, 96,467 of them against 225,290 prose windows — and both halves
then threw the answer away at their boundary.

That is §49.4, which read the same two lines out of an outside review and
wrote the finding better than this did: *the passage is known, and it is
discarded on purpose.* It costed four things — an offset beside the owner
entry, a passage id carried through `SemanticHit` and fusion, a snippet cut
from the passage that scored, and a URI that addresses it — and said which
of them is separable: "the flag-entry document that scored is already in
hand at the collapse, and `lookup_flag` already formats exactly that unit
well." This section is that sentence done, in both halves, and nothing
else of the four. A `SemanticHit` was a chunk id
and a score; the lexical half dropped every document of a chunk but its
best and reported the chunk id; `search_man` returned `cp(1) DESCRIPTION`
with a snippet cut from the whole of it. The granularity was real, measured,
and invisible to the caller.

`cp` is the example because of where its flags live. This host's `cp(1)` has
no `OPTIONS` heading at all — `-R` is documented inside a 5,707-character
`DESCRIPTION`, the same BSD shape §3.7.8 found on `grep(1)` — so the chunk a
hit resolves to is the least specific thing the page has, and the entry
inside it is the answer.

§8.1's sentence for this was "a caller never has to know which granularity
answered", and that is still true of *fusion*, which is what it was written
about. It is the wrong promise to make to the caller: not having to know is
useful, not being able to find out is not.

### 52.2 The id travels beside the chunk, never in place of it

| | carries | means |
| --- | --- | --- |
| `Passage` / `semantic::SemanticHit` | `entry_id: Option<String>` | which vector of the chunk won |
| `lexical::Scored` | `entry_id: Option<String>` | which document of the chunk won |
| `query::SearchHit` | `matched_entry: Option<MatchedEntry>` | the entry, with its term and every spelling |
| `search_man` | `matched_flag` | the term and the spellings, published |

Fusion is untouched: it compares chunk ids, one id space, exactly as before.
The attribution is picked back up *after* it, out of the two lists as they
came in, which is the only place both granularities still exist. `None` is a
real answer throughout — a `DESCRIPTION` window belongs to no entry, and
naming the nearest one would be a guess dressed as an attribution.

The entry id is deliberately not published. It is an id in no URI and no
other tool's argument, so a caller could do nothing with it but quote it
back; the spellings are the handle, and `lookup_flag` is what takes them.

### 52.3 The obvious case was the one that did not work

The first version attributed nothing to a flag query, which is the query the
feature exists for. `--strip-components` ranked tar(1)'s `OPTIONS` first and
named no flag.

Flag clauses are constant-scored — `FLAG_MENTION` on `flags`,
`FLAG_DEFINITION` on `entry_flags` — and a chunk's own document
carries every flag its entries do. So the chunk document and the one
matching entry document score *exactly* alike, and tantivy returns the
chunk document first, it being the one written first. The dedupe kept it,
and "the best-scoring document of this chunk" turned out to be a sentence
with two documents in it.

So the dedupe now reads a tie: a later document of a chunk already taken
cannot raise its score, but where it ties that score and names an entry, it
says what the winning document could not. Only a tie — a document the
chunk's own outscored is not what the chunk matched on. The scan continues
past `wanted` documents only while some hit is still unattributed at the
current score, which bounds the extra reads at one run of equal scores.

### 52.4 Two lists, one attribution

When both halves attribute the same chunk to *different* entries, the one
that ranked better in its own list wins, and a tie goes to the lexical half
because it matched the query's literal words. Rank is the only quantity the
two lists can be compared on — it is RRF's whole premise, and §22 is the
finding that their scores are not comparable — so this reuses it rather than
inventing a second rule.

### 52.5 What it cost, and what it did not cost

**No migration, in either index.** The vector store's `owner` value is the
chunk id alone where there is no entry, which is byte for byte what every
store written before this holds, so an old store reads as entries it cannot
attribute rather than as a parse failure. The tantivy field is resolved with
`get_field(..).ok()`, the way `environments` is (§10.5), so an index whose
schema predates it opens, answers, and reports `null`. Neither needed a
model-version bump and neither refuses to open.

**One SQLite read per hit, after the per-page cap.** The term and spellings
come from the `entries` and `entry_flags` tables, batched over the hits that
survived the cap — so the query count is bounded by `limit`, not by the
corpus, and the hits that lost the cap are not paid for.

### 52.6 What this does not fix, and what of §49.4 is left

The snippet is still cut from the chunk's body, centred on the query's own
words (`snippet::extract`). A hit can therefore name `-R` and show prose
from somewhere else in the section — and for a semantic hit on a
paraphrase, where no query word appears in the text at all, the snippet
falls back to the opening of the chunk, which is the preamble. The
attribution now says which entry answered; the prose beside it does not
have to agree. Cutting the snippet from the attributed entry's own body is
the obvious next thing and is not done here: it changes what every flag
query returns, and that is a measurement, not a patch.

Three of §49.4's four items are untouched, and the entry id is not a
substitute for any of them:

| §49.4 asked for | here |
| --- | --- |
| a passage id carried through `SemanticHit` and fusion | an *entry* id, which is coarser: every window of one long entry shares it, and a prose window has none |
| an offset beside the owner entry | not stored, so nothing can say where in the chunk a passage began |
| a snippet cut from the passage that scored | no: still the chunk body around the lexical terms |
| a URI that addresses the passage | no, and §49.4 is right that §27 and §29 both have an opinion about it |

Nor is this the reindex §49.4 says the work needs. Both index formats
degrade rather than break (§52.5), so an index built before this answers
`null` and keeps answering — but it answers `null` until it is rebuilt, and
a store with no entry ids in it is indistinguishable from a corpus of
nothing but prose. The attribution arrives with the next full pass, not
with the binary.

> **§55 corrects that last sentence.** It is true of the vector store and
> false of the lexical index. A tantivy directory holds its own schema, so
> a forced pass over an index that predates `entry_id` rewrites all 16,292
> pages *without* the field; the directory has to be deleted and rebuilt.
> §55 is the run that found it, on this host's live index, and the identical
> claim about `environments` had been standing since §10.5.

## 53. Two test files had never run in CI once, and the job that runs them became affordable only because §50 happened

### 53.1 What was driven

One job added to `ci.yml`, `with-weights`, and run on `claude/ci-weights-job`
as `47684177209`. Nothing else in the workspace changed; the only edits
outside the new job are the file header's paragraph about fetching weights
and a cross-reference in the existing guard step.

The item came from the session working on §51, which ranked it the highest
value-per-line thing in this document before knowing §50's dry runs existed.
Its pitch was that the job would unblock §42.7's two unasserted `retrieval`
rows for about three lines of YAML. Both halves of that were wrong, in
opposite directions, and the corrections are what made it worth doing.

### 53.2 The state nobody covered, and how the existing job made it visible

`crates/manpage-embed/tests/embed.rs:10` and `tests/store.rs:5` are whole-file
`#![cfg(have_onnx_model)]`. The `test` job builds a checkout with no weights
on purpose — that is the entire argument of `ci.yml`'s header, with the
`cargo test` ok / `cargo build --all-targets` exit 101 pair on one tree as
the evidence — so both files compile to nothing there, and `ci.yml:170`
asserts out loud that they do.

That assertion is why the gap was findable rather than merely true. It names
the two files and the state they are in, so the question "and who runs them
in the other state?" is one step away. The answer was nobody: **the property
"these tests pass" depended on who happened to have the weights on their
machine.** Seven tests and nine tests, passing for whoever ran them locally
and asserted by no automation at all.

So the job is not "unblock §42.7's two rows". It runs two test files that had
never run in CI once, needs no new assertions written first, and §42.7's rows
remain exactly as unasserted afterwards — they need tests in
`manpage-mcp-server` that still do not exist. The weaker pitch undersold the part
that was already there and oversold the part that isn't.

### 53.3 The header's sentence had stopped being true, and is rewritten rather than deleted

`ci.yml`'s header ended with "There is deliberately no job that fetches the
model." §48.6 recorded that this was a claim about *measurement* — §9.x and
§10.5 are a human's job on hardware, and a download would not make them more
trustworthy — and that it did not transfer to a release. It also reads, in
the file, as a flat prohibition, and the reason it gives is quantitative:
"a 127 MiB download per run".

That reason has stopped applying, and §50 is why. `release.yml` fetches the
encoder at a pinned revision and verifies every byte against a sha256 in
`scripts/fetch-models.sh`; three dry runs established that this works on a
cold runner (§50.4, §50.7). A cache keyed on that script's hash makes it one
download per change to the pins.

The sentence is replaced by both halves — what was meant, and why the stated
reason expired — because it was load-bearing for two sections of this
document and deleting it would leave them citing something that had quietly
vanished. §44.7's lesson, applied to a comment rather than a number.

### 53.4 The guard is the job; the `cargo test` is incidental

An empty test suite and a passing test suite are indistinguishable in a green
check. A fetch that half-worked, a cache that restored nothing, a `build.rs`
cfg that did not fire: each produces zero tests, no complaint, and a green
tick. Without a guard this job would be a decoration that cannot fail for the
one reason it exists.

This is §47's lesson in a new place. There, a model loaded from a build-time
path worked perfectly in every test, because during a test that directory
still exists; the defect was invisible to the suite by construction. Here the
analogous invisibility is a suite that runs nothing. In both cases the thing
worth asserting is not the result but that the code ran at all.

The step is the mirror of `ci.yml:170`, read off the same command, with
`-eq 0` where that one has `-ne 0`. Not `-ne 7` and `-ne 9`: §49.9.4 reached
exactly this conclusion about pinning a count — a hard-coded expectation
fails on growth instead of on a mistake — and zero catches every failure
listed above while staying true when somebody adds a tenth store test.

### 53.5 What the first run measured, including the number the comment guessed wrong

Green on the first attempt, 7m22s end to end:

| step | time |
| --- | --- |
| Cache the weights | 1 s |
| Fetch the encoder | 0 s |
| Verify every byte | 1 s |
| Install Rust 1.95.0 | 8 s |
| `cargo test -p manpage-embed --tests` | 6m30s |
| Confirm the suites are not empty | 24 s |

The guard saw `embed.rs: 7 tests` and `store.rs: 9 tests`. Totals, against
the same command on an M-series laptop with the weights already present:

| suite | CI (amd64 Linux) | laptop |
| --- | --- | --- |
| lib | 20 passed | 21 passed |
| `embed.rs` | 7 passed, 71.87 s | 7 passed, 32.97 s |
| `store.rs` | 9 passed, 138.72 s | 9 passed, 100.22 s |
| `trees.rs` | 8 passed, 6.12 s | 8 passed |
| `weights.rs` | 2 passed | 2 passed |

Those are `47684177209`'s figures, and two of them were stale within the
hour. Merging #40 for the §52 collision brought three more lib tests and one
more in `trees.rs`, so the run on the merged branch — `47686527334`, also
green, 7m33s, also a cache hit with `0 fetched` — reports lib 23 and
`trees.rs` 9 while `embed.rs` and `store.rs` stay at 7 and 9.

That is §49.9.4's argument happening rather than being made. Had the guard
pinned the counts it asserts, it would have gone red on somebody else's
merge within an hour of being written, and the failure would have named the
wrong thing. `-eq 0` asked the only question that stays answerable: did the
suites run at all.

Two things in that table are worth saying out loud. The runner is roughly
twice as slow on the encoder work, which is the cost of this job and is now
known rather than assumed. And the lib count differs by one — §53.6.

**The fetch cost nothing, and not because of luck.** The log says
`Cache hit for: models-encoder-8c8d0282…` and the script reports `4
verified, 0 fetched, 0 failed`: zero bytes from Hugging Face. The cache API
says that entry was created at `16:42:41` by `release.yml`'s *first* dry run
on `main` and last read at `18:16:07.999`, which is the second this job's
cache step ran. The two workflows shared one entry on the first opportunity
they had, and the entry is 74 MiB because the cache compresses. So §53.3's
argument is a measurement now, and a better one than the argument: not "one
download per change to the pins" but, in this instance, no download at all.

`timeout-minutes` was first written as 60, reasoning from laptop timings plus
an unknown. The measurement says 7m22s, so it is now 30, matching the `test`
job, with room for a cold cache. Recorded because a timeout nobody has
measured is a number that looks like a decision.

### 53.6 The twenty-first test, and a gate coarser than the thing it gates

CI runs 20 of `manpage-embed`'s 21 lib tests. The missing one is
`minilm::tests::the_squash_is_bounded_monotonic_and_centred`, and it is
missing because the whole `minilm` module is `#[cfg(have_rerank_model)]`, so
a checkout without 86 MiB of reranker on disk does not compile it.

The test is arithmetic. It asserts that a squash function is bounded,
monotonic and centred, and it needs no weights whatsoever — it is gated on a
*file* because the module it lives in is. So the cheap fix is not fetching
the reranker in CI; it is moving the function, or the test, out from behind a
cfg that is about linking a model. The job's comment says so rather than
reaching for `fetch-models.sh all`.

There is also a trap in doing it the other way, and it is worth naming
because the cache key is shared. `models-encoder-…` encodes the fetch *set*.
If this job were changed to fetch `all` under that same key, `release.yml`
would restore a models directory containing the reranker, `build.rs` would
set `have_rerank_model`, and a release binary would link a model its own
`NOTICE` says is not in it (§47.5, and the NOTICE text verified in §50.7).
A different set needs a different key. The comment carries this where
somebody editing that line will read it.

### 53.7 Not settled

* **The examples with weights are still compiled by nobody.** `--tests`
  walks past them, so `examples/eval.rs`, `store.rs` and `index.rs` are
  covered in their weightless state by the `test` job's `--all-targets` and
  in their with-weights state not at all. That asymmetry is now the gap this
  job's existence makes visible, exactly as §53.2's guard made the previous
  one visible.
* **§42.7's two `retrieval` rows are no closer.** `0 vectors` and `hybrid`
  need assertions in `manpage-mcp-server`, whose suite is lexical-only by
  construction (`Index::new(.., None)`). This job makes writing them
  possible and is not a substitute for writing them.
* **The twenty-first test still runs nowhere but a dev machine** — §53.6,
  which also says what to do about it and why it is not a fetch.
* **The guard cannot tell a compile failure from an empty suite.** Both
  reach it as a count of zero, and the message it prints names the cfg. The
  `cargo test` step above it fails first in the compile case, so the
  misleading text is never the only signal, but it is misleading text.
* **Nothing measures the cold-cache path.** Every figure in §53.5 was taken
  on a cache hit. The first run after `scripts/fetch-models.sh` changes will
  pay the 127 MiB fetch, and what that costs here is still a laptop-derived
  guess.

## 54. The redistribution check §47.8 asked for: both licences permit it, the condition neither met was MIT's own, and the copyright notice was in a third repository

§47.8 recorded it as the one thing in the release that was not merely
unmeasured: "Redistribution was not checked. Embedding the weights means
shipping them. Both models' licences permit that as far as anyone here
knows, which is not far enough to put in a release, and neither the archive
nor this section carries the attribution that permission would come with."

Half of that was already stale when it was written — §48 added
`scripts/release-notice.txt`, so the archive did carry an attribution. What
it did not carry is the thing MIT actually asks for, and the reason is more
interesting than an oversight.

### 54.1 What was driven

Four queries against Hugging Face's API and two raw file reads, at the
revisions `scripts/fetch-models.sh` pins rather than at either repository's
`main`, because a licence read off `main` is a licence for bytes this
project does not ship. One GitHub API query to pin a third file. No wall
clock, no corpus: the whole of this section is public metadata and the
contents of this repository, and every digest below is reproducible with
`curl` and `shasum`.

This section is not legal advice and does not pretend to be. What it
establishes is what each upstream *says*, where it says it, and whether this
repository carries what those words ask to be carried. §54.6 lists the
questions that reading cannot settle.

### 54.2 Both declarations hold at the pinned revisions, and neither repository has a licence file

| | encoder | reranker |
|---|---|---|
| Repository | `BAAI/bge-small-en-v1.5` | `cross-encoder/ms-marco-MiniLM-L6-v2` |
| Pinned revision | `5c38ec7c` | `233902d2` |
| `cardData.license` | `mit` | `apache-2.0` |
| Files at that revision | 14 | 23 |
| Licence file among them | **none** | **none** |
| A License section in the card | yes | **none** |

The declaration is card metadata in both cases, which is what
`release-notice.txt` already said. What it got wrong is the conclusion it
drew from it: "The repository ships no LICENSE file, so the declaration is
the `license: mit` field of its card metadata and this paragraph is the
attribution." That is true of the *model* repository and it is not the end
of the trail.

### 54.3 MIT names a condition, and the notice it names exists somewhere else

The encoder's card has a License section, and it does not say "MIT" and stop:

> FlagEmbedding is licensed under the MIT License. The released models can be
> used for commercial purposes free of charge.

The first sentence links to `LICENSE` in `FlagOpen/FlagEmbedding` — a
different repository, the code one rather than the weights one. That file is
twenty-one lines, opens `Copyright (c) 2022 staoxiao`, and contains the
sentence that is the whole of MIT's condition: the copyright notice and the
permission notice shall be included in all copies or substantial portions.

So the position before this section was that the archive asserted a licence
and carried neither of the two things that licence requires be carried —
not because the notice was missing, but because nobody had followed the link
to the repository holding it. The second sentence is worth having too: an
explicit commercial grant, which is the question anybody shipping a binary
asks first and which no metadata field can answer.

Pinned rather than read: `c086741f5e117b7b8ce1745ea00b6c262f281a01`, the last
commit to touch that file (2023-08-03), sha256
`587a673933425dbc36ec61268d3b954051b2d3ef3c9b322ede357976055ffdd5`, byte-
identical to the copy at `master` on the day of this check — so the pin
records a fact rather than hiding a drift.

The reranker has no such trail. Its card declares `apache-2.0` and has no
License section at all, and its repository has no licence file, so there is
no upstream copy of the text to pin. The canonical one from apache.org is
what `third-party/licenses/` carries instead, at sha256
`cfc7749b96f63bd31c3c42b5c471bf756814053e847c10f3eb003417bc523d30`. That is
a weaker provenance than the encoder's and it is labelled as such in the
file.

### 54.4 What is carried now, and the part a machine holds

`third-party/licenses/` holds both texts, each under a header naming the
model, its pinned revision, where the text came from and its digest. The
release archive gains a `licenses/` directory; `scripts/release-notice.txt`
points at it and no longer draws §54.2's wrong conclusion.

The texts being in the repository does nothing for somebody holding a
`tar.gz`, which is §47.6's argument in a new place, so the guard is four
tests in `crates/manpage-embed/tests/licences.rs`:

* `the_encoder_licence_carries_what_mit_asks_to_be_carried` — the copyright
  line and the permission sentence, by their own words, plus the body's exact
  1,065 bytes. A reflowed licence is not the licence that was granted.
* `the_reranker_licence_is_the_real_apache_2_0` — the version line, section
  4, the appendix, and 11,358 bytes. A truncated Apache text is a common
  thing to find and is not the licence.
* `the_release_archive_packs_the_licences` — the one that catches the
  regression this is for. It reads `release.yml` and fails if the pack step
  stops copying the directory. §50.4 inspected an artifact by hand and found
  the pooling config in it; that was a person looking once.
* `the_notice_names_the_same_revisions_the_licences_do` — the NOTICE, the two
  licence headers and `fetch-models.sh` are four places naming two revisions.
  This is the duplication §46.7 complains the project keeps choosing for
  prose, kept because the NOTICE is what a reader opens first, and pinned so
  the copies cannot disagree about which bytes were shipped.
* `the_project_ships_the_licences_it_declares` — §54.5's half: the manifest's
  declaration and the files on disk are two places saying one thing, and this
  is the assertion that they agree.
* `the_two_mit_texts_differ_only_in_who_holds_the_copyright` — also §54.5,
  and the one worth reading for its construction rather than its subject.

Two defects the tests found immediately, which is the argument for having
written them rather than checking by eye:

* **The NOTICE never named the reranker's revision.** It gave the encoder's
  and then said the reranker's licence was "declared the same way", so the
  one thing a reader would need to verify the claim was the thing missing.
* **The pack step would have failed on both macOS legs.** The first version
  of the copy was `cp third-party/licenses/. "$dest" -R`, with the option
  after the operands. GNU `cp` permutes that and BSD `cp` does not, and two
  of the four release targets are macOS — the same class of defect as
  §50.6's ref-name slash, found the same way, by running the thing.

### 54.5 The same defect, one directory up, in this project's own licence

Found while looking for a copyright holder to attribute to: `Cargo.toml`
declares `license = "MIT OR Apache-2.0"`, and the repository contained the
text of neither, no `authors` field, and no `LICENSE` at any path. It had
been that way since `01a80b9`, the first commit, four days and fifty-three
sections earlier. So a release would have shipped a binary under a dual
licence it names and does not include — the identical defect this section
had just fixed for somebody else's work, one directory up, discovered only
because fixing theirs required asking who holds this.

The holder was the one part that could not be looked up. §20's rule
generalises: a notice nobody can attribute is worse than worthless, because
unlike a number it makes a claim. So it was asked rather than guessed, and
the answer is Boyd Johnson, 2026 — every commit in the repository is from
December 2026, so the year is a fact and not a range anybody has to maintain.

`LICENSE-MIT` and `LICENSE-APACHE` are at the root and in the archive.
`LICENSE-MIT` is *derived* from the upstream copy in `third-party/licenses/`
rather than retyped, with one line replaced, so the permission wording of the
licence this project grants cannot drift from the wording of the one it
passes on. `the_two_mit_texts_differ_only_in_who_holds_the_copyright`
asserts exactly that, and it is the cheapest true statement available about
a licence text: not that it is correct, which no test can know, but that it
is the same text as the one next to it apart from the line that is supposed
to differ.

`LICENSE-APACHE` is apache.org's canonical text byte for byte — the same
`cfc7749b` digest as the reranker's copy, which is what a dual-licensed Rust
project normally ships. Its appendix keeps the `Copyright [yyyy] [name]`
template unfilled, which is the convention and also the honest option: the
alternative is editing a licence text, and §54.3's whole finding is that the
text is the thing that travels.

### 54.6 Not settled

* **Whether MS MARCO's own terms reach the reranker's weights.** Its card
  says the model was trained on the MS Marco Passage Ranking task. The
  publisher declares Apache-2.0 for the model; the dataset carries its own
  terms, which are not Apache-2.0 and which this check did not read. Whether
  a dataset's terms travel into a model trained on it is a live question in
  general and is not one this file can answer by reading a card. It costs
  nothing today, because nothing links the reranker — and it is the reason
  §47.8's bullet about whether to build it at all is worth more than its
  byte count suggests.
* **Nobody has looked at the 312 other things in the binary.** The weights
  were the redistribution question somebody thought to ask. `cargo tree
  -p manpage-mcp-server --edges normal` is 312 crates, the lock holds 817
  packages, and a release statically links their code as surely as it links
  the encoder. There is no `deny.toml` and no `about.toml`, so no licence in
  that tree has ever been enumerated, let alone carried. `cargo about` would
  generate the file this section wrote by hand for two models; that it was
  never run is the larger half of the question §47.8 asked, and §47.8 did
  not ask it either.
* **The encoder's citation request is a courtesy and is recorded as one.**
  The card asks that users "consider giving a star and citation". That is
  not a condition of the MIT grant and is not treated as one; it is noted
  here so that a later reader does not mistake its absence for an oversight.
* **No release has been built with this in it.** §50.8's first bullet
  applies unchanged — the publish job and the attestation are gated on a
  tag, nothing has been tagged, and the `licenses/` copy has been dry-run
  locally under BSD `cp` and not on a runner.
* **Three branches held `## 53` at once, and this section is 54 because of
  it.** The sixth instance of §44.7's defect, and the first with three
  claimants rather than two. `claude/ci-weights-job` opened #41 with a
  `## 53` at 18:27, this branch opened #42 with one at 18:36, and
  `claude/schema-fields-are-not-added-in-place` opened #43 with one at
  18:45 — each after a check that was correct when it ran, and the three
  checks ran before any of the three merged. #41 merged at 18:47 and took
  the number; this section renumbered to 54 when that merge arrived here,
  and #43 renumbered to 55 after being told that 54 was taken. Both are
  still open, so `main` may well receive 55 before 54 — the numbers record
  the order the sections were written, not the order they land, which is
  what they have always recorded and is the reason a reservation is the
  thing missing rather than a sort.

  §51.7 already concluded that §45.5's check is insufficient and named the
  fix — a CI check that fails when the branch's highest `## N` is not
  greater than `main`'s. What this instance adds is the cost of not having
  written it: the first-merged branch pays nothing, and every later branch
  pays a renumber of its headings, its cross-references, and every `§N`
  in code and workflows outside the file. That was 7 headings and 16
  references here: 5 in this file and 11 across six others — a test,
  `release.yml`, the release notice and three READMEs. It is the second
  time this branch has paid it. Still not written.

* **A squash merge can drop a commit that landed seconds before it, and
  did.** Reported by the session that owns #41 and verified here rather
  than taken on its word: #41 squashed at 18:47:03 against the head GitHub
  had recorded, `868ef5e`, while the branch ref was already at `becb734`.
  `git merge-base --is-ancestor becb734 origin/main` still answers no, and
  at `a4dea4e` the twelve lines that commit added to §53.5 were absent from
  `main` — `grep -c 47686527334` over main's `DESIGN.md` was 0. No warning,
  no conflict, green checks. #44 re-landed the text five minutes later as
  `e3aeb40`, so the lines are on `main` now while the commit that first
  wrote them is still not an ancestor of anything.

  This is not §44.7's defect and does not share its fix. It is a stale
  read of a remote's state, the same shape as the section-number check and
  the same shape as §51.2's token — a value sampled once and acted on
  later. The cheap habit is `gh pr view N --json headRefOid` against
  `git rev-parse origin/<branch>` before merging, and nobody has written
  that down anywhere a merge would read it. Recorded here because it is
  the second thing today that a sibling's timing silently changed under
  somebody's feet, and the first one at least announced itself as a
  conflict.

* **The digests pin bytes, not permission.** Every check here is that the
  text in this repository is the text upstream published at a revision. If
  an upstream relicenses, or if a declaration was wrong when it was made,
  nothing here notices — the same limit §50.8 records for the weight pins,
  and the same answer: a pin proves what was fetched, never that the pin is
  current.


## 55. A field is added to a new directory, not to an index, and two comments had said otherwise

### 55.1 What was driven

§52 shipped and the obvious next step was to see it work on this host: install
the server, pass the index, ask for `--strip-components`. The pass reported
`updated 16292 skipped 0` in 112.7 s and the answer came back

```
tar(1)/OPTIONS   matched_flag null
```

which is the one outcome §52.5 had ruled out. The field was in the schema the
binary builds, every document had just been rewritten, and the hit carried
nothing.

### 55.2 The schema is a property of the directory

`tantivy/meta.json`, read straight off the live index after that pass:

```
chunk_id page_name page_name_exact section section_group heading
flags entry_flags body summary environments
```

`entry_id` is not there, and no pass could have put it there. `Index::open`
uses the schema it finds in the directory; `schema::fields_of` resolves the
field to `None`; `entry_document` skips a field it does not have; the search
reads `None` back. Every step of that is the graceful degradation §52.5
designed, working exactly as intended and adding up to a feature that cannot
be switched on.

Deleting `tantivy/` and running the same forced pass again rebuilt it with
the current schema in 61.9 s — `updated 16292`, `entry_id` present — and the
same query then answered:

```
tar(1)/OPTIONS        matched_flag {"flags":["--strip-components"],
                                   "term":"--strip-components count"}
npm-install(1)/NAME   matched_flag null
```

The second line is §5.2's mention-versus-definition distinction arriving in
the response: `npm-install(1)` names `--strip-components` once while
explaining what it does to a tarball, which is why it is a hit at all, and
it documents no such flag — so it is attributed to nothing.

### 55.3 The two stores do not degrade alike

| | old data readable | a forced pass fixes it |
| --- | --- | --- |
| vector store (`owner`) | yes — a bare chunk id is the no-entry encoding | **yes**, it rewrites every value |
| lexical index (tantivy) | yes — the field resolves to `None` | **no**, the schema is fixed at creation |

Both halves of §52.5's "no migration" claim are true. Only one half of the
*recovery* claim is, and §52.6 asserted the wrong one for the lexical index.

### 55.4 The same sentence had been standing for `environments`

`Fields::environments` carries the identical promise — "the next full reindex
writes the field and turns the clause on" — and §52 copied its shape
deliberately, as the precedent for a field that may be absent. The promise is
false there too, and worse: `can_confine` is `environments.is_some()` and
`set_confining` is gated on it, so an index created before that field
confines post-hoc *forever*, however many full passes run over it. §12.4 is
the measurement of what an unconfined retriever does to a narrowed query —
`sections: ["2","3"]` coming back six-for-six in section 1 — and nothing
anywhere said the only way out of the path that replaced it is a new
directory.

Both comments now say so, and name the measurement rather than the intention.

> **Correction.** They named the wrong one. Both comments cited "§53", the
> number this section carried while it was written, and neither was updated
> when the collision in §55.6 moved it to §55: every cross-reference in this
> file was renumbered and the two in Rust were not. So from #43's merge until
> this commit — across #45's rename, which carried both lines into
> `manpage-index/src/schema.rs` untouched — the comments whose whole purpose
> is to point at a measurement pointed at §53, the CI-weights section, which
> says nothing about either field. The claim above was true about content and
> false about provenance. Nothing was positioned to catch it: §45.4's guard
> compares the *published* MCP descriptions against this file, and these are
> rustdoc on a schema field, published to `cargo doc` and invisible to that
> test.

### 55.5 Two operational notes from the same run

**The server's index root is not the directory it indexes.** `ManServer::open`
does `ManIndex::open(dir.join("index"))` with the vector store at
`dir/vectors`, so the lexical half of this host's index lives at
`~/Library/Application Support/man-rag/index` and a pass aimed at the parent
quietly builds a second, parallel index beside the live one. `lsof` on the
running server is what says which directory is the live one; mine built 211 MB
of index nobody was reading.

**`manpage-index`'s example could not force a pass.** §34 added `--force` to
`manpage-embed`'s example and left its sibling without one, and the sibling
is the only tool in the workspace that can rewrite the lexical half *without*
an encoder beside it — which is the whole of the 113-second path above,
against a full re-embed's 26 minutes (§34.1). It takes `--force` now.

### 55.6 Three branches held `## 53` at once, and two numbers crossed in the post

This section was written as §53, which main took while it was open. It is
the sixth instance of §44.7, and the first with three claimants:

| branch | PR | opened | number |
| --- | --- | --- | --- |
| `claude/ci-weights-job` | #41 | 18:27 | merged 18:47, holds §53 |
| `claude/model-redistribution` | #42 | 18:36 | merged 19:01, holds §54 |
| `claude/schema-fields-are-not-added-in-place` | #43 | 18:45 | §55, this one |

Each branch checked the highest `## N` on main and each check was right when
it ran. The first to merge keeps its number; for the rest the only tie-break
left is the order the pull requests were opened, which is what settled §54
and §55 — agreed between the two sessions holding them rather than derived
from anything in the repository. #44 is a fourth concurrent branch editing
this file and claims no number at all, which is why it is not in the table.
§54 was absent from this branch until #42 merged, which it did at 19:01,
before this section landed; §54 now sits directly above §55 here because of
that merge and not because of anything this branch did. The gap is a
property of the scheme, not a mistake, and it closes when the
earlier-opened branch merges.

§51.7 concluded that §45.5's snapshot check cannot catch this and named the
fix: a CI check that fails when the branch's highest `## N` is not greater
than main's. It is still unwritten, and this is the sixth section to say so.

Merging main also left two sentences stale rather than wrong, recorded here
because the alternative is editing another section's measurement:

* §52 says the semantic round trip is tested in `trees.rs` "because
  `tests/store.rs` is gated on `have_onnx_model` and runs neither here nor
  in CI". The second half stopped being true nine minutes before this
  branch opened: §53's fourth job fetches the pinned encoder and runs both
  gated suites. The reason for putting the round trip in `trees.rs` stands
  on its own — it needs no weights, so it runs in the job that has none.
* §53.5's counts went stale within the hour of being written, and §53.5
  says so itself: the paragraph re-landed as #44 reports lib 23 and
  `trees.rs` 9 on the merged branch, against the 20 and 8 of the run
  before it, because §52 added three lib tests and a ninth to `trees.rs`.
  So the number this section was going to correct corrects itself
  upstream, and the §49.9.4 argument it makes — that a guard pinning its
  counts would have gone red on somebody else's merge — is this collision
  seen from the CI side.

Run locally against §52's changes with the weights symlinked in, the two
suites §53 added to CI agree with it: `embed.rs` 7, `store.rs` 9, the
latter exercising `encode_owner` through a real LMDB store rather than a
unit test. §53.5 reports the same two numbers from two runners, and the
session that wrote that job measured them a third time. §53's fourth job
has since run on this branch as well, on the push before the rebase that
wrote this paragraph, and reports 7 and 9 again beside 23 in the
`manpage-embed` lib, so four independent measurements agree and none of this
rests on the local run alone.

## 56. The rename: what a mechanical change still had four decisions in it

### 56.1 What was driven

`man-*` → `manpage-*` across the workspace, asked for before a `v0.1.0` tag
exists. Four crate directories moved with `git mv`; 741 substitutions in 56
files; `man://` at 241 occurrences before the pass and 241 after. (`git grep`
counts 243 now: this subsection mentions the scheme twice. A number nobody can
reproduce is what §20 is about, so the two figures are the tree the pass ran
over, not the file you are reading.) A script does it, kept at
`scripts/rename-to-manpage.py` for one release so the other branches in flight
can run it instead of resolving it by hand.

The mechanical part is not interesting and is not what this section is about.
Four things in it were decisions, and three of them are visible to somebody
outside this repository.

### 56.2 What is deliberately not renamed

* **`man://` URIs.** 241 of them. A man page is a man page; the scheme names
  the subject, not the project.
* **The `Man*` types** — `ManPage`, `ManIndex`, `ManSectionChunk`,
  `ManServer`. Same reason.
* **The index directory.** `man-rag` stays, in all seven places, protected by
  name in the script. §56.4.
* **`man-rag-mcp-query-tools-62db48`**, a worktree path quoted in §44. The
  path is a fact about a machine at a time; rewriting it would falsify the
  quote, and the crate segment inside it is left at `man-embed` for the same
  reason.

The last two are why the script carries a `PROTECT` list that is swapped out
before substitution and back afterwards, rather than a cleverer regex. A
blanket `man-rag` → `manpage-rag` is the right rule for 61 of 68 occurrences;
the remaining seven are not a pattern, they are a list.

### 56.3 Input keeps working, output does not

The two user-facing environment variables are read under both names.
`MANPAGE_RAG_INDEX` and `MANPAGE_RAG_LOG` are primary; `MAN_RAG_INDEX` and
`MAN_RAG_LOG` are still honoured and print one line on stderr saying they are
the old names. `MANPAGE_RAG_BUILD`, `_DEEP` and `_LENS` are renamed outright,
being build-time or dev-only.

None of that uppercase renaming was the script's work. Its rules covered the
hyphenated and snake_case spellings only, so every `MAN_RAG_*` occurrence was
renamed by hand. The three in code were safe without anyone being careful:
`env!` and `try_from_env` fail loudly when a name moves on one side only. The
three in prose had nothing checking them and went through the pass untouched
— §20.2 still said `build.rs` stamps `MAN_RAG_BUILD`, and §49.6 and §49.8
still named `MAN_RAG_INDEX` beside crate paths the script *had* rewritten in
the same sentence. On `origin/main` all three sentences are correct — the
code there reads those names — so this is not a pre-existing defect but one
the pass introduced by omission.

Two of the three were stale rather than false. `MANPAGE_RAG_INDEX` has the
runtime fallback above, so prose naming the old spelling still described a
name the server reads. §20.2's was in a third class: `MANPAGE_RAG_BUILD` is
`cargo::rustc-env` and `env!`, compile-time, where a fallback is not a thing
that can exist — so after the rename nothing anywhere read `MAN_RAG_BUILD`
and the sentence named a variable that was gone. Only the first class is a
deprecation note worth leaving for later; the second was wrong the moment the
rename landed. They were caught by re-grepping while merging §55, not by the
rename, and a tenth rule covering `MAN_RAG_` now exists so a second
checkout does not inherit the omission. The gap is the inverse of the one-shot
problem in §56.6 — there a rule was too broad for the prose quoting the old
names, here the table was too narrow for the prose describing them — and both
times the compiler covered the code while nothing covered the document.

The tenth rule does not escape that problem so much as extend it to the
uppercase names. Those are the two spellings the server still *reads*, and
prose that discusses the transition has to quote them as the old names to say
anything true about it, so a second pass would now corrupt those quotations
the way the first pass corrupted §56.2's. Adding them to `PROTECT` is not the
answer and is worth saying why: `PROTECT` swaps exact strings, and the bare
`MAN_RAG_INDEX` is also every occurrence the rule exists to rewrite on an
un-renamed checkout, so protecting it would defeat the rule rather than
narrow it. Run-once-on-an-unrenamed-checkout stays the whole guarantee, and
the tenth rule is one more reason it has to hold.

The `_meta` key prefix is not treated that way: `man-rag/max_chars` and its
five siblings become `manpage-rag/…` with no transition. Six keys, 15
assertions, and the server's own `INSTRUCTIONS` text moves with them.

The asymmetry is deliberate and the argument is the direction of the data.
An environment variable is *input*, already written down somewhere this
project does not control, so reading only the new name would mean a
configured value is silently ignored and the server opens a different
directory — a start that looks fine and did the wrong thing, which is the
shape §53.4 is about. `_meta` is *output*, chosen fresh on every response.
Nothing is released, so the only client is one reading `INSTRUCTIONS` from
the same binary, and those two move together or not at all.

Dual-emitting both prefixes for a release was proposed and costed at six
inserts and no schema change, which is correct and cheap. It was declined
because the cost is not the six inserts: it is a doubled `_meta` object on
every truncated response until somebody remembers to remove it, and a
project with no released binary has no one to be compatible with. Taking the
break before `v0.1.0` is the reason to rename now rather than later.

### 56.4 The index directory moves later, with the thing that makes it safe

`index_dir` falls back to a literal `$HOME/Library/Application Support/man-rag`
— §49.6's finding, and the reason this branch exists at all. Renaming that
directory here would strand an existing index: the server opens the index
before it serves, so a directory that moved is an exit code at startup, not a
degraded mode. §53.4's property does not help, because there is nothing to
degrade *to* when the data is simply elsewhere.

So the directory moves in the commit that adds the OS-aware resolver and the
migration that finds the old location, and not before. "Nothing happens to
your index yet, on purpose" is a better answer than a migration bolted onto
a rename.

### 56.5 The cold cache cost two seconds, which retires the sentence this rename rewrote

`MODELS_DIR` moved, so `hashFiles('scripts/fetch-models.sh')` moved, so the
weights cache key moved. That made this branch's own CI run the cold-cache
path §53.6 listed as unmeasured, and run `47690073977` is the measurement:

```
Cache not found for input keys: models-encoder-ef9fa1dc…
0 verified, 4 fetched, 0 failed
```

A real fetch of all four files from Hugging Face, and the step ran from
`19:13:15` to `19:13:17`. **Two seconds.** `--check` then re-read them in
under one, the entry was saved under the new key, and the guard saw 7 and 9
with the renamed paths.

That number is worth more than the tidiness of closing an item. `ci.yml`'s
header rested its refusal on "a 127 MiB download per run", and §53.3
retired that sentence by arguing the cache made the download rare. The
argument was sound and the premise was wrong in the other direction too: on
a GitHub runner the download is not expensive even when it happens. Datacentre
bandwidth, not cleverness. §53.3 is right for a reason weaker than the one
available.

Two incidental facts from the same run. The job took 4m31s against 7m22s
warm, which is the wrong way round and is the `rust-cache` restore-key
hitting differently, not the weights — worth not reading as a speedup from a
cold fetch. And both cache entries now exist, 74 MiB each, the old key on
`main` and the new one on `refs/pull/45/merge`, so the first run on `main`
after this merges pays the two seconds once more.

### 56.6 Not settled

* **`manpage-rag/omitted_other_sections` has no assertion behind it.** The
  other five keys have between 2 and 5 in `server.rs`; this one has none —
  `server.rs:2115` covers the response *field* of that name, not the `_meta`
  key. Pre-existing, found while counting what the rename touched, and left
  out of the rename so the diff stays mechanical. It is the one key a future
  substitution could drop with a green suite, which is the argument for
  fixing it rather than noting it. **Settled by §57**, which gave the key two
  assertions in `server.rs` and the function behind it its first direct
  tests — so the argument was taken, by the session that found the gap rather
  than the one that catalogued it.
* **A client configured against `man-mcp-server` breaks.** The binary,
  `serverInfo.name` and the release asset names all move. Nothing in the repo
  can fix a config outside it; the README install section is where this has
  to be said, and that is the next commit.
* **The script is one-shot, and found that out the hard way.** Run twice it
  rewrites the prose that quotes the old names on purpose — it ate four
  sentences of §56.2 and §56.3 and one of this list, turning "a blanket
  `man-rag` → `manpage-rag`" into a rule mapping a string to itself. It now
  skips its own source, but the general case is not fixable by a skip list: a
  substitution tool cannot tell a name from a name being discussed. It is
  documented as run-once-on-an-unrenamed-checkout and that is the whole
  guarantee.

  That accounting was short by two, both found after #45 merged. The doc
  comment on `index_from_env` read "The project was `manpage-rag` until §56
  renamed it", which is backwards; and §52's verification list quoted a
  release artifact's `NOTICE` as "manpage-mcp-server main, built from
  2ca279f…" when the template at that commit reads `man-mcp-server
  @VERSION@, built from @COMMIT@.` — a false quotation of a file that exists
  and can be checked. The comment is the more instructive, because a
  corrupted comment is invisible three ways at once: it compiles, it reads as
  a fluent sentence about the right subject, and a grep for old names cannot
  flag it, since the new name is exactly what is wrong there. Five casualties
  sat in prose that discusses the rename, where one thinks to look; the sixth
  was in code and the seventh was a quotation of generated output, and
  neither was found by looking for them.
* **A 741-substitution rename across 56 files adds no test, and that is
  correct rather than a gap.** The existing suite *is* the test for a rename:
  if a name moved on one side only, `cargo test --workspace --all-targets`
  and the two weights-gated suites fail to compile, which is why §53's job
  matters more here than anywhere else. But it means the only evidence this
  change is sound is that nothing broke — and "nothing broke" was equally
  true of the pass that left three `MAN_RAG_` sentences wrong. The compiler
  covered the code, nothing covered the document, and a green suite says
  nothing about either. §56.3's finding is the env-var instance; the limit is
  the whole rename's.
* **Two verification greps in this section's own work were silently wrong,
  and the second is worse than a zero.** `git grep -E` is POSIX ERE: neither
  `\b` nor `\s` is in it. `'\bMAN_RAG_'` matched nothing and made an env-var
  check vacuous. `'^\s*#\[test\]'` is the instructive one, because `\s`
  degrades to a literal `s`, `*` makes that optional, and the pattern
  silently becomes **anchored at column 0** — it finds every unindented test
  attribute and no indented one. Measured at `3ec7a45`:

  | pattern | matches |
  | --- | --- |
  | `^\s*#\[(tokio::)?test\]` | 157 |
  | `^s*#\[(tokio::)?test\]` (literal `s`) | 157 |
  | `^#\[(tokio::)?test\]` (column 0 only) | 157 |
  | `^\s+#\[(tokio::)?test\]` | 0 |
  | `^[[:space:]]+#\[(tokio::)?test\]` (indented) | 188 |
  | `^[[:space:]]*#\[(tokio::)?test\]` | **345** |

  157 + 188 = 345, and 345 is also what `cargo test --workspace
  --all-targets` reports passing, so the last row has an independent control
  and the others do not.

  What makes this dangerous is not the quantifier but the *scope*. The same
  `\s*` command returned 0 against `crates/manpage-embed/src`, where every
  test sits inside a `mod tests` and nothing is at column 0, and 157 against
  the repository, where 157 unindented attributes exist. One command, one
  quantifier, loud in one subtree and quiet in another: the zero got noticed
  because a zero is implausible, and 157 — 46% of the truth — would have
  been published. A plausible wrong number is the failure mode; an
  implausible one is a lucky escape.

  Three engines, same four characters: `git grep -E` gives 157, `git grep -P`
  gives 345, and this machine's `grep` gives 345 because it is a `ugrep`
  wrapper that implements `\s`. Nothing in the command says which engine it
  reaches, so every `\s` count taken through a shell pipeline today was right
  by luck rather than by method. The rule that survives is therefore not
  about zeros: **a counting pattern that has not been run against a
  known-positive input has not been tested, whatever number it returned.**
  Use POSIX classes in `git grep`, and check the count against something that
  knows the answer — a diff adding exactly two tests, or a suite total.
* **One figure was attributed to the wrong cause, which is §20's failure
  exactly.** A run here showed `manpage-embed`'s lib at 24 and this branch
  reported it as one more than before §55. §55 adds no test and neither does
  the rename; the lib went 21 → 24 at #40 and has been 24 at every commit
  since. The count was right and the attribution was invented, caught by the
  session that had measured the diffs rather than a run. The habit it argues
  for is naming which crate's lib and which commit a comparison is against,
  because "lib" has meant four different crates in one afternoon.
* **The section number was taken on a guess, and the guess held.** 53, 54 and
  55 were claimed within one hour by three branches. This is 56 because 55
  was pushed on a branch that had not merged; it has since merged as §55 and
  this section needed no renumbering, the first pair today that cost neither
  side a renumber. That is not the check working — §51.7's is still
  unwritten, and this is the seventh instance. It is the number having been
  agreed between two sessions before either branch pushed, which is what the
  unwritten check would automate. The cost of a late collision is in §55.6;
  the cost of an early one is zero, which is the better argument for building
  the thing than any of the six renumbers.

## 57. `fit_lists` decides what every bounded response drops and had no test at all; the `_meta` key that led me to it had no assertion because nothing on this host can reach it

A session preparing a workspace-wide rename of `man-*` to `manpage-*` listed
the protocol-visible part of its diff: the `man-rag/` `_meta` prefix becoming
`manpage-rag/`, "six keys, 15 assertions in `server.rs`". Both figures are
exact. Broken down per key against `bd6a3df`, the 15 cover five keys:

| `_meta` key | assertions behind it |
| --- | --- |
| `man-rag/max_chars` | 5 |
| `man-rag/truncated` | 4 |
| `man-rag/omitted_chars` | 2 |
| `man-rag/omitted_headings` | 2 |
| `man-rag/omitted_see_also` | 2 |
| **`man-rag/omitted_other_sections`** | **0** |

Nothing in the workspace named that key except the constant that declares it
(`resources.rs:87`), the line that inserts it (`:304`), and the server's own
`INSTRUCTIONS`, which publishes it to clients by name (`lib.rs:351`). A
rename could have changed five of the six and left a client reading a map
with two prefixes in it, and no test would have said so.

That rename has since happened — §56 — and the prefix is `manpage-rag/`
everywhere in the code. **The `man-rag/` spellings in this section are
deliberate:** every measurement here was taken at `bd6a3df`, before it, and
renaming them would make the section describe a tree that never existed.
Paths to files are given in their current form instead, because a path's job
is to be findable and those files still exist under new names. §57.4 carries
the one place where that distinction is load-bearing rather than cosmetic.

Chasing that one key is how the larger thing turned up, and it is the larger
thing: `fit_lists` is the function that decides what every bounded response
drops — both doors onto a page go through it, which is the whole of §38.3 —
and it had no direct test of any kind. Everything that had ever exercised it
arrived through a real page and a real budget — the one kind of input that
cannot make `other_sections` non-zero at all, and which no assertion had ever
used to check that a budget large enough for all three lists leaves all three
whole. One key with no assertion is one key. An untested `fit_lists` is every
bounded response in the server.

That ordering is not mine. The session doing the rename read the first draft
of this section, which led with the key, and said the function was the larger
finding and should lead. It was right, so the heading changed.

### 57.1 What was driven

Two unit tests on `fit_lists`, which had no direct test of any kind, and two
assertions added to `one_budget_bounds_a_page_through_both_doors`, which
takes `server.rs` from 15 `man-rag/` assertions to 17 and the per-key count
in the table above from five keys covered to six. (18 is the file's total
`man-rag/` count afterwards; the eighteenth is a comment added with them, and
counting it as an assertion was the first draft's error. Both figures are of
the old spelling. After the rename the file carries 17 `manpage-rag/`
occurrences, every one of them inside an assertion, and exactly one line
still naming `man-rag/` — that same comment, which is history and stays.)
No behaviour changed; one line of production code is touched and it is a doc
comment.

### 57.2 The key is unreachable, which is not the same as the key being wrong

The gap is not an oversight, and §20's rule about attributing numbers applies
to this one too, so here is the arithmetic rather than the assumption.

`fit_lists` spends one list budget over three lists in order, and
`other_sections` is spent **first** — §30.5's order, for the reason
`fit_lists`'s own doc gives: it is a handful of entries and it disambiguates
the page in hand. Its entries are `Section` values, and `fit_list` weighs
each at `as_str().len()`: one to three characters. The floor on the budget is
`SECTION_CHARS_MIN`, 200.

So at the floor, with three-character section names, 66 entries fit in 198
characters and the 67th is the first that can be dropped. A one-character
section such as `n` needs 201. Against that: this host's manpath has
**eleven** distinct section names across its nineteen roots — `1`, `1M`, `2`
through `9` and `n` — which is the ceiling on how many sections could publish
one name here even if every root published it. Eleven against sixty-seven.

(The first figure written here was eight, from `/usr/share/man` alone. That
is one root of nineteen, and the ceiling is a property of the manpath, not of
a directory. Corrected rather than quietly fixed, for §20's reason.)

`SectionOut::omitted_other_sections`' own doc comment has said so in prose
since it was written — "Realistically zero: a name is published in a handful
of sections at most, and this list is spent first of the three for that
reason." The comment was right. What nobody had asked was the different
question: *is the key named anywhere a change to its name would fail?*

That is the finding worth keeping. A value no input can make interesting is
exactly the value that gets no test, and a key with no test is a key that can
be renamed, misspelled or dropped without a single assertion noticing. The
two properties are not related — one is about the number, the other is about
the string — and the first one quietly excused the second for as long as
nobody wrote the rename down.

### 57.3 The tests, and what each one catches

`each_list_reports_its_own_omissions` builds a `SectionResponse` by hand with
a 10-character budget and three lists sized so the three counts come back
**3, 2 and 1** — deliberately distinct, because the thing most likely to be
wrong in a six-field hand-written struct literal is which local went into
which field. Verified by mutation: swapping `other_sections` and
`available_headings` in the `ListsOmitted` literal fails the test, and the
message prints the whole struct, so the reader sees `other_sections: 2,
available_headings: 3` rather than a bare `left: 2, right: 3`.

`a_budget_that_fits_cuts_nothing` asserts the case every assertion about a
cut leaves untested and nearly every real read takes: a budget large enough
for all three lists leaves all three whole and `any()` false. It also says
that being spent first does not let `other_sections` starve the other two.

The two integration assertions check the key's **presence and its zero**, at
the 200 budget and at the ceiling. `serde_json` indexes a missing key to
`Null`, and `assert_eq!(meta[k], json!(0))` fails on `Null`, so one assertion
covers both the key disappearing and the number going wrong. Verified by
mutation in the shape that prompted this section — renaming only
`META_OMITTED_OTHER_SECTIONS`' value to `manpage-rag/omitted_other_sections`
fails with

```text
assertion `left == right` failed: {"man-rag/max_chars":200,
"man-rag/omitted_chars":0,"man-rag/omitted_headings":37,
"man-rag/omitted_see_also":40,"man-rag/truncated":true,
"manpage-rag/omitted_other_sections":0}
  left: Null
 right: Number(0)
```

which is the defect printed in full: five keys under one prefix and one under
the other, in the order a client would receive them. (The map is one line in
the real output; it is wrapped above to fit this file's width, and nothing
else about it is edited.) That run predates §56, when `manpage-rag/` was
still the hypothetical. The mutation has since become the real rename, and
the assertion survived it.

### 57.4 Not settled

* **The non-zero path is still only reachable synthetically.** `fit_lists`
  now has a test that drops `other_sections` entries, but only because the
  test hands it a budget and a list no corpus produces. Nothing asserts the
  behaviour a client could actually observe, because there isn't any. That is
  the right state and it is worth naming: the test defends the wiring and the
  key's name, not a path through the server.
* **`fit_list` stops at the first entry that does not fit** rather than
  skipping it and trying the next. `a_budget_that_fits_cuts_nothing` and the
  prefix assertions in the new test both document the behaviour; neither
  argues for it. A long first cross reference can therefore cost a short
  second one its place, and whether that is right has never been decided —
  §30.5 chose the order of the three lists and said nothing about the rule
  inside one.
* **Whether the prefix should be renamed at all is not this section's
  call.** The rename belongs to another branch and another decision. What
  this section claims is narrower: whichever way that goes, the six keys now
  move or stay together, and the suite says so. The dual-emit option — publish
  both prefixes for one release, as that branch already does for
  `MAN_RAG_INDEX` and `MAN_RAG_LOG` — was put to that session and is its
  user's to weigh, not recorded here as a decision.
* **The eighth section-number collision, and the first that cost nothing.**
  This section was written as 56. The rename branch had already pushed a
  `## 56` and its session said so before either of us had the other's
  commit, so the renumber here was a `sed` over an unpushed file instead of
  a renumber after a merge. Every earlier instance — §44, §45, §49, §51
  twice, §53/§54 three ways, §55 — was found by a merge or by a sibling
  merging first. This one was found by a message. That is not the fix
  §51.7 named and it does not scale, since it depends on two sessions
  happening to be talking; but it is the first evidence that the cost of
  the defect is in the *discovery being late*, not in the numbering, which
  is worth knowing before anybody prices the CI check.
* **§51.7's check is aimed at the wrong moment, and that follows from the
  bullet above.** If the defect is late discovery rather than collision,
  then a CI check comparing a branch's highest `## N` against `main`'s
  fires after the number is already written into the prose, the commit
  messages and every cross-reference — it buys *earlier than a merge*, not
  *early*. The one instance that cost nothing was caught before any of
  that, by two sessions talking. What would actually have paid is a check
  at allocation time, and no git workflow offers that hook: nothing
  observes the moment somebody types `## 57`. So the check is still worth
  writing and is still unwritten, but it should be priced as a cheaper
  renumber rather than as a fix. That reframing came from the rename
  session reading the bullet above; it is better than what this section
  first said and is recorded as theirs.
* **A sentence that counts itself cannot be corrected, only rewritten.**
  The bullet below first gave one total for the old key names in this
  section, and that total included the bullet's own text — so every edit to
  the sentence changed the number the sentence asserted, and two successive
  corrections were each wrong by the time they were written. The fix is not
  a better count: it is counting two things neither of which the counting
  sentence contains, which is why it now reports full key names and bare
  prefixes separately. Worth a bullet because §20 is about numbers nobody
  can attribute and this is a different failure with the same symptom — a
  number that was correct when measured and false when published, where
  the act of publishing it is what made it false. The rename session,
  reading the correction, called it self-reference as a measurement defect,
  and neither of us has seen it in this file before.
* **This section's prose quotes the old key names on purpose.** Eleven of
  them are written out in full and four more mention the bare prefix. §57
  is about a state at `bd6a3df`, so those names are history here rather
  than current ones, and the `manpage-rag/` occurrences are a mutation's
  output rather than a proposal. A mechanical rename cannot tell a name from a
  name being discussed — the rename session reports its own script mangling
  four of its sentences that way — and in the two Rust files the 17
  assertions *should* move while the 3 comments beside them want reading
  first, as most of these do not move at all.

  One instance is worth naming because it is about to become fragile.
  `MAN_RAG_INDEX` and `MAN_RAG_LOG`, in the dual-emit bullet below, are
  **correct as written and must not move**: the sentence names them as the
  old spellings that branch keeps reading, so renaming them would make it
  claim the opposite of what it says. They survived that branch's first
  pass by accident — its rule table had nine entries, all hyphenated or
  snake_case, and none matched an uppercase `MAN_RAG_`, which is the gap it
  recorded in its own §56.3 — a forward reference, since §56 is #45 and
  that has not merged — after finding three *other* prose mentions stale
  for hours: §20.2 on `MAN_RAG_BUILD` and §49.6 and §49.8 on
  `MAN_RAG_INDEX`, each sitting beside crate paths the same pass had
  rewritten in the same sentence. All three are fixed on `main` now, so a
  reader checking those sections finds `MANPAGE_RAG_BUILD` and
  `MANPAGE_RAG_INDEX`; the names above are what they said while stale. A
  rule now exists, so the next pass will reach this sentence, and the
  correct answer for it is still no. Grep `MAN_RAG_` case-sensitively when
  rebasing, and check any environment variable against the code that reads
  it rather than against this file, which was the half that was wrong —
  done once already: on the merged tree `main.rs` reads `MANPAGE_RAG_INDEX`
  first and still reads `MAN_RAG_INDEX` with a line on stderr, so the
  sentence above is describing live behaviour, not a memory of it. Whoever
  rebases this section over the rename decides that sentence by sentence;
  the bullet on the rebase below is what that came to.
* **The rename that prompted this did not drop a key.** That session
  verified its own pass by grep: `man-rag/` is 0 in `crates/` and 0 in
  `DESIGN.md` after it. So nothing here catches a defect that happened —
  the assertion catches the *next* one, and the printed `_meta` object in
  its failure message names the defect outright rather than reporting a
  bare count mismatch. A test written for a change that already went right
  is the cheapest kind to write and the easiest kind to skip.
* **`\s` in `git grep -E` does not fail loudly, and what it returns
  instead depends on the directory you point it at.** Found while checking
  a peer's test count, and it is the verification tool rather than the
  thing verified. `git grep` runs POSIX
  ERE, where `\s` is not a class, so it degrades to a literal `s`. In
  `^\s*#\[(tokio::)?test\]` the `*` then makes that literal optional, and
  the pattern silently becomes "anchored at column 0". Measured at
  `df21a17`:

  | pattern | matches |
  | --- | --- |
  | `^\s*#\[(tokio::)?test\]` | 157 |
  | `^s*#\[(tokio::)?test\]` (literal, no backslash) | 157 |
  | `^#\[(tokio::)?test\]` (column 0 only) | 157 |
  | `^\s+#\[(tokio::)?test\]` | 0 |
  | `^[[:space:]]+#\[…\]` (indented only) | 188 |
  | `^[[:space:]]*#\[…\]` (the truth) | **345** |

  157 + 188 = 345, so the degraded pattern found every unindented test
  attribute and no indented one: every test inside a `mod tests` block is
  invisible to it. `git grep -P` gives 345, as does this shell's `grep`,
  which is a `ugrep` wrapper and does implement `\s` — so whether the
  pattern works depends on which of three engines the same four characters
  reach, and nothing in the command says which.

  The first version of this bullet said the quantifier decides whether the
  failure is loud — `\s+` giving the zero that gets noticed, `\s*` the 157
  that does not. **That is wrong, and the peer whose zero it was corrected
  it.** Its pattern was `\s*`, the 157 row, and it got 0 because it had
  scoped the search to a subtree where every test sits inside a `mod tests`
  and nothing is at column 0. Scope decides, not the quantifier. The same
  four characters, at `df21a17`:

  | scope | `\s*` | `[[:space:]]*` |
  | --- | --- | --- |
  | `crates/manpage-embed/src` | 0 | 24 |
  | `crates/manpage-index/src` | 0 | 100 |
  | `crates/manpage-mcp-server/tests` | **49** | **49** |
  | the repository | 157 | 347 |

  Re-measured on this branch after §56's rename rather than left at
  `df21a17`, so a reader can re-run it. The three sub-scope rows are
  identical to the pre-rename ones; only the repository total moved, by the
  two tests this section adds.

  The third row is the one that should worry anybody. In an integration-test
  directory, where attributes sit at column 0, the broken pattern is
  **exactly right** — not plausible, correct — while remaining broken for
  every `mod tests` in the workspace. So one command is silently zero in two
  places, confidently 46% in a third and indistinguishable from correct in a
  fourth, and which you get depends on the indentation of the code you point
  it at, a property with nothing to do with what you are counting.

  That also sharpens the rule this section arrived at by way of replacing
  the peer's. A counting pattern that has not been run against a
  known-positive input has not been tested, whatever number it returned —
  but the control has to contain an *indented* instance, or be run in the
  scope the measurement will use. A positive control in
  `crates/manpage-mcp-server/tests` returns 49 and passes while the pattern
  is wrong everywhere else. The control that cleared this file's own figure was
  a diff known to add exactly two tests, both of them inside a `mod tests`,
  which is why it would have failed had the engine not supported `\s`. That
  was luck in the choice of input, and it is recorded as luck.

  One more control was offered, this file called it a coincidence, and that
  was wrong. The peer noted that `[[:space:]]*` gives 345 and the suite
  reports 345 passing. This bullet replied that the two differ by a
  doc-test: 345 attributes against **346** passing at `df21a17`, 347
  against 348 here. The doc-test is real — one, in `manpage_parser`, at
  `crates/manpage-parser/src/lib.rs - (line 9) - compile`, re-checked after
  the rename and still line 9 — but the command the
  peer named is `cargo test --workspace --all-targets`, and
  `cargo test --help` says of that flag, in its own parentheses, "Test all
  targets (does not include doctests)". Verified here. So the doc-test is
  excluded from both sides and 345 = 345 holds; the 346 is the default
  invocation, which includes it. Both numbers were right and this bullet
  compared two invocations without checking which one the other had used.

  Which is the fifth figure today that was right or wrong by accident
  rather than by method, and the only one that occurred inside a
  *correction*. The principle the correction was built on survives its own
  example and is the thing to keep: a control that agrees is not the same
  as a control that agrees for the right reason. What that demands here is
  the clause naming `--all-targets`' exclusion, without which a reader who
  assumes the default invocation reaches exactly the wrong conclusion, as
  this bullet did.

  **The refinement that does survive is about the environment, not the
  doc-test.** `345 attributes = 345 passing` holds only where *both* sets
  of weights are present, and there are three states rather than two. This
  bullet first said the no-weights figure was 329, subtracting the 16
  attributes in `tests/embed.rs` and `tests/store.rs`, which open with
  `#![cfg(have_onnx_model)]`. The peer found a seventeenth: `src/minilm.rs`
  carries one test attribute and `mod minilm` sits behind
  `#[cfg(have_rerank_model)]` at `src/lib.rs:90`, so the whole module and
  its test vanish with the reranker. Verified here — `minilm.rs` 1,
  `passage.rs` 15, `pool.rs` 4, `store.rs` 4, which is the 24 this machine
  reports for that lib.

  | checkout | gates set | attributes that compile |
  | --- | --- | --- |
  | `ci.yml`'s `test` job | neither | **328** |
  | `ci.yml`'s `with-weights` job | `have_onnx_model` only | **344** |
  | a developer machine | both | **345** |

  All three rows are of `bd6a3df`, before this branch. On the rebased tree
  the developer row is **347** and the suite reports **348** passing, the
  extra one being `manpage_parser`'s doc-test, both measured here; the two
  added attributes are this section's own unit tests on `fit_lists`, which
  land in `manpage-mcp-server`'s lib, a target that had no tests at all and
  so has no row in the 328 decomposition below. The other two rows move to
  330 and 346 by the same arithmetic, which is exactly the kind this bullet
  goes on to call unsatisfying — nobody has run them.

  328 + 16 = 344, + 1 = 345. The middle row is not an invention: the job
  runs `./scripts/fetch-models.sh encoder` and deliberately does not fetch
  the 86 MiB reranker, which `ci.yml` records as §53.6's doing. So even the
  job whose name says it has the weights is one test short of this file's
  345, and nothing in `cargo test --workspace --all-targets` says which of
  the three rows it is standing in.

  The 328 is now measured rather than derived, which the rule above asked
  for and this bullet could not supply: the peer read it off a green CI run
  whose no-weights job reports 656, the suite run twice — `--lib --bins
  --tests` and then `--all-targets` — each half summing to 328 as
  23 + 6 + 9 + 2 + 100 + 60 + 49 + 64 + 15. Recording it as arithmetic was
  the honest call at the time; the run existed and neither of us had read it.

  And the seventeenth attribute is not an arbitrary off-by-one. It is
  §53.6's finding — the `have_rerank_model` gate being coarser than the
  test it guards — reappearing as a discrepancy in someone else's
  arithmetic four sections later. The gate too coarse to describe is the
  one too easy to forget when counting.

  Which gives the three instances one shape. **Scope** decides (the
  directory), **environment** decides (which of 254 MiB of weights are on
  disk), and **invocation** decides (`--all-targets` versus plain
  `cargo test`). Three properties that change the answer, none of which
  appears in the command that produced it. That is one finding with three
  instances, not three findings, and it is why the pair a reader should be
  given is always a count *and* the tree it was counted on.

* **Rebasing this section over the rename cost two decisions and one
  near-miss, and the near-miss was the environment rung arriving by
  accident.** Git's rename detection carried the new `mod tests` from
  `crates/man-mcp-server/src/tools.rs` into `crates/manpage-mcp-server/`
  with no conflict — but it moves *files*, not the contents of lines that
  exist only on one side, so `use man_index::query::SectionText;` and
  `use man_parser::Section;` arrived unchanged and would not have compiled.
  `tests/server.rs` conflicted honestly and was resolved to the new prefix.

  The near-miss: this worktree reached its weights through two symlinks at
  `crates/man-embed/models/`, which are gitignored, so the rename left them
  where they were. Two consequences, neither announced. `crates/man-embed/`
  still existed — holding nothing but those two links — and `members =
  ["crates/*"]` globbed it, so `cargo` refused to load the workspace at
  all; that one is loud. The quiet one is what would have happened next:
  `crates/manpage-embed/models/` had no weights, so `have_onnx_model` and
  `have_rerank_model` would both have gone unset and **17 tests would have
  stopped existing** — the 345 rung silently becoming the 328 rung, on a
  developer machine, with a green suite reporting it. That is the table
  above happening to the person who wrote the table, and it was caught only
  because the loud failure came first. With an explicit member list instead
  of the glob there would have been no loud failure to catch it.

  And a third one, mine, on the way out: the merge was committed with the
  hand-fixed `tools.rs` still unstaged. `git add` had been called on the
  two conflicted paths and on nothing else, so the commit carried the
  auto-merged file — the one that still said `use man_index::` and does not
  compile — while every gate had run against the working tree, which did.
  A green 348 would have certified a commit it never built. Caught by
  `git status` printing one ` M` line after the commit, not by any check
  that was looking for it; amended before anything was pushed.

  Three near-misses in one rebase, and they are the same shape: a symlink,
  an unstaged file, and — the rename session's own, from `create_dir_all`
  succeeding on a directory nothing was ever built in — a path that isn't
  there. In each case something true is reported about a tree that is not
  the tree in question, and the report is a success. The check that would
  have caught two of the three costs nothing: ask which tree the number came
  from. That is what anchoring the ladder above to `bd6a3df` is for, and it
  is the question I did not ask of my own commit — the figure was right, the
  tree it was measured on was not the one it was about to vouch for.
* **This is still the only audit of its kind.** The question "which published
  names does no test name?" was asked once, about one `_meta` map, because a
  rename was coming. Nothing asks it about tool field names, error codes, or
  the `man://` URI grammar, all of which are equally published and equally
  reachable only through assertions somebody thought to write.

## 58. The index directory moves, and the fallback is load-bearing rather than polite

§56.4 held one name back from the rename: `<data dir>/man-rag`, the default
index directory. The reason given was that renaming a literal orphans every
index already on disk, and that the move should arrive with the thing that
makes it safe. This is that commit. §58 rather than §57 because §57 was
taken on a branch that had not yet merged — agreed between the two sessions
before either pushed, and it has since merged as §57 with neither side
renumbering. That is the second consecutive pair to cost nothing, which is
§56.6's argument for automating the agreement rather than evidence that it
needs no automating.

### 58.1 What §49.6 asked for, and what `choose_native_strategy` gives

§49.6's complaint was that `index_dir`'s third fallback was a macOS literal
in a project CI compiles for Linux. The work item it named was "an OS-aware
data directory. `$XDG_DATA_HOME` then …".

`etcetera`'s native strategy is exactly that, and it was already in the
lockfile at 0.11.0 through `cubecl-environment`, so this adds a direct
dependency and no new resolution. It chooses `Apple` on macOS and iOS, `Xdg`
elsewhere, `Windows` on Windows. `Apple::data_dir()` is
`$HOME/Library/Application Support/`, so on this host the new path is the old
one with a different last segment and nothing else moves. Linux gains
`$XDG_DATA_HOME` or `~/.local/share` in place of a `Library` path that
nothing there uses.

The choice of *strategy* matters more than the choice of crate.
`choose_base_strategy` would also compile and would also be OS-aware, and it
would silently relocate the macOS index to `~/.local/share`, because its
macOS arm is `Xdg` — the convention for CLI tools rather than GUI ones. That
would turn a one-line fix into a second migration for every existing user.
`choose_native_strategy` keeps the macOS path where it already is, which is
the whole reason the native one is correct here.

### 58.2 Why the fallback is necessary and not courtesy

`ManIndex::open` begins with `create_dir_all`:

```rust
pub fn open(dir: impl AsRef<Path>) -> Result<Self> {
    let dir = dir.as_ref().to_path_buf();
    std::fs::create_dir_all(&dir).map_err(…)?;
```

So a default that points somewhere nothing has been built does not fail. It
*succeeds*, creates an empty index, and answers every query with nothing. A
renamed binary with no fallback would therefore start cleanly on a machine
holding a perfectly good 16,292-page index, report no error at any layer, and
return empty results for every question — the shape §53.4 is about, and the
most expensive version of it in this project so far, because §32 timed a full
rebuild of that index at 5,015 s.

This is worth stating because the fallback looks like politeness and is not.
Had `open` returned `Err` on a missing directory, renaming the literal would
have been a one-word change and a loud failure for anyone who had not
migrated. The function's willingness to create what it cannot find is what
makes the old name's presence the only available evidence that an index
exists.

### 58.3 The two arms test different things, deliberately

```rust
fn default_index_in(data: &Path) -> DefaultIndex {
    let current = data.join("manpage-rag");
    if !current.exists() {
        let legacy = data.join("man-rag");
        if legacy.is_dir() {
            return DefaultIndex::Legacy { legacy, current };
        }
    }
    DefaultIndex::Current(current)
}
```

`current.exists()` and `legacy.is_dir()` are not the same predicate and the
asymmetry is the design.

The legacy arm asks `is_dir` because a *file* named `man-rag` is not an index
and opening it as one would fail in a way that blames the wrong thing. The
current arm asks `exists` because a file under the new name means something
is wrong that falling back would hide: the user would get a working server
pointed at the old index and no indication that the path they configured is
occupied by a file. Failing on it says so.

Six tests pin the matrix — neither name, legacy only, current only, both,
a file under the old name, a file under the new one. They run in the `bins`
target, which `ci.yml`'s no-weights job already covers, and they need no
weights, no environment variables and no `$HOME`: `default_index_in` takes
the data directory as an argument precisely so the decision can be tested
without the process-global state that `etcetera` reads. The impure half is
three lines and has no branches.

### 58.4 `keyaudit` duplicates the rule rather than importing it

`crates/manpage-embed/examples/keyaudit.rs` had the same macOS literal and
needed the same fallback for the same reason — it opens the index through
`ManIndex::open`, so a stale default audits an empty corpus and reports
scores about nothing, which for an auditing tool is the worst available
failure.

It repeats the two-name check rather than calling the server's. An example in
`manpage-embed` should not depend on the binary crate for two string joins,
and the alternative — lifting the resolver into `manpage-index` so both can
reach it — would put a policy about where *this application* keeps its data
inside a library that has no opinion about that. The duplication is eight
lines and a comment pointing at this section; the coupling would be
permanent.

### 58.5 `[not started]` was wrong for a long time

`README.md:18` described `manpage-mcp-server/` as `[not started]`. The server
has eight tools, a published schema, three release targets and an artifact
that §50 extracted and handshook successfully. §49.8 recorded the line as a
defect and the fix waited for something to put beside it.

What goes beside it now: an install section with both routes, a client
configuration stanza, the index default in all three platform forms, the
`create_dir_all` hazard stated plainly so a typo's symptom is predictable,
and the note that nothing is indexed until `reindex_man_pages` is called.
That last is the question a new user hits first and the README never answered.

### 58.6 A weights symlink turns the rename into silent test loss

Found on another branch rebasing over §56, and recorded here because it is a
property of the rename rather than of that branch.

A worktree that reaches the weights through a gitignored symlink at
`crates/man-embed/models/` keeps that symlink when the rename moves the
tracked files, because git does not move what it does not track. Two things
follow. The loud one: `crates/man-embed/` still exists, holding only the
link, and `members = ["crates/*"]` globs it, so `cargo` refuses to load the
workspace. The quiet one: `crates/manpage-embed/models/` has no weights,
`have_onnx_model` and `have_rerank_model` go unset, and seventeen tests stop
existing while the suite stays green.

That is §56.6's ladder — 345 with weights, 328 without on the tree where
those were counted — happening on a developer machine, reported as success.
It was caught only because the glob failed first. With an explicit member
list there would have been no loud failure at all.

Both rungs have since been measured rather than derived. #46's no-weights job
reported 660, two halves of 330, decomposing as 23 + 6 + 9 + 2 + 100 + 60 + 2
+ 49 + 64 + 15 — the new 2 being `manpage-mcp-server`'s lib — which confirms
the 328 arithmetic on the tree it was taken from. The same job settles the
suite-count question too: it runs both invocations for an identical total, so
`--all-targets`'s 27 targets and plain `cargo test`'s 17 differ by fourteen
example targets reporting nothing against four doc-test targets, and not by
anything that runs. One caution if this ladder is cited again: cite the rungs,
not the jobs. The `with-weights` job runs `cargo test -p manpage-embed
--tests` and not the workspace, so no job produces a with-weights workspace
total at all.

The script cannot help with this: the symlinks are gitignored, so they are
invisible to a pass over tracked files, and their targets are correct. The
only defence is the count. `cargo test -p manpage-embed --test embed --
--list` is that check by hand, and 7 and 9 are the numbers that mean the
weights are where `build.rs` looks.

**This cannot reach `main`, and two drafts of this subsection got the reason
wrong before the simple one.** The first implied a green suite could ship it.
The second credited §53's two guard steps — which do assert the invariant in
both directions off one command, the no-weights job failing if either gated
suite reports a test and `with-weights` failing if either reports none, and
which I read before citing. But those steps are about weights present or
absent *in the job*, not about the husk, and the guard framing implies some
branch could carry it which the guard then stops. None can. The husk's
contents are untracked, `git push` carries only what is tracked, and CI
checks out fresh, so `crates/man-embed/` never exists on a runner and the
glob has nothing to pick up. Untracked, therefore unpushable. It is a
developer-machine defect and that is the whole of it.

The correction is worth more than the finding. The guard's own comment gives
the reason in nearly the words two sessions reached independently — an empty
suite and a passing suite are indistinguishable in a green check — and it
declines the tempting fix, using `-eq 0` rather than `-ne 7` and `-ne 9`,
citing §49.9.4 on pinned counts failing on growth instead of on a mistake. It
also explains why the local command cannot be made equivalent: what needs
asserting is that a suite the `cfg` deleted was *meant* to be there, and the
surviving code cannot know that. CI knows because the weights arrive by
script and their absence is therefore a fact about the job, not about the
checkout.

The same branch then produced a third instance with nothing to do with the
rename, which is what makes the shape worth naming. Its merge was committed
with a hand-fixed file still unstaged: `git add` had taken the two conflicted
paths and nothing else, so the commit carried the auto-merged version that
does not compile, while every gate had run against the working tree, which
did. A green suite of 348 would have certified a commit it never built. It
was caught by `git status` printing one ` M` line afterwards, not by anything
looking for it.

Three instances, one shape: something true is reported about a tree that is
not the tree in question, and the report is a success. A symlink makes the
tested tree smaller than the named one; an unstaged fix makes the tested tree
newer than the committed one; `create_dir_all` makes the opened directory
emptier than the configured one. The question that catches two of the three
costs nothing to ask — *which tree did this number come from* — and it is
worth stating its limit rather than letting it look general: it is a check on
a *reported* figure, so it catches a wrong tree behind a right number and is
silent where there is no number at all. The index case has no report. A query
that returns nothing produces no count whose provenance could be doubted,
which is why §58.2 needs a fallback in code and not a habit.

### 58.6.1 The recovery, because the obvious reflex destroys the weights

A third session met the same husk as a plain directory rather than a symlink:
it had fetched the weights before §56 merged, so `crates/man-embed/models/`
held 127 MiB that the rename could not move, and `crates/man-embed/` survived
as a directory with no `Cargo.toml`. The glob then makes every `cargo`
invocation fail before doing anything — `fmt`, `clippy` and `test` alike —
with `failed to load manifest for workspace member …/crates/man-embed`,
naming a member nobody added. It reads like a corrupt checkout.

The reflex that error invites is to delete the directory it names, which
throws the weights away and costs a 127 MiB re-fetch. The fix is a move:

```bash
mv crates/man-embed/models/* crates/manpage-embed/models/
rmdir crates/man-embed/models crates/man-embed
```

That is where a fresh fetch would have put them — `scripts/fetch-models.sh`
line 30 defaults `MODELS_DIR` to `crates/manpage-embed/models`, and
`.gitignore:5` ignores exactly that path — and the glob carries
`1_Pooling/config.json` with the rest, which CLAUDE.md requires to stay
beside the weights. `scripts/fetch-models.sh --check` then verifies every
byte without fetching, and 7 and 9 from the gated suites confirm `build.rs`
can see them.

**That recipe is incomplete where the old path held symlinks rather than
files, and the session that supplied it walked into the gap an hour later.**
A worktree can reach the weights through links at `crates/man-embed/models/`
pointing into another checkout's real copies. `mv` moves the links, which
keep resolving, so the fix appears to work. Repairing the *other* checkout the
same way then moves the real directories out from under them, both links
dangle, and `build.rs:33` is `if !std::path::Path::new(onnx).exists()` —
`exists` follows symlinks, so a dangling link reads as absent. `have_onnx_model`
goes unset and `embed.rs` and `store.rs` compile to nothing.

So: repair the checkout holding the real copies first, or repoint the links
afterwards at `crates/manpage-embed/models/…`.

**And then move `build.rs`'s own mtime, because the repair does not take
effect on its own.** This is the part the first two versions of this
subsection got wrong, in opposite directions. It does not go silent after one
build — it warns on *every* build while the path is absent. What it does
instead is keep warning *after the repair*, and keep reporting empty suites,
until something invalidates the build script's fingerprint.

Measured in a scratch crate carrying just the two lines `build.rs:32` and
`:33` use — `cargo::rerun-if-changed={onnx}` and the `exists()` check — so
the variable is isolated rather than inferred from the real crate:

| state | next build warns? |
| --- | --- |
| path absent, four consecutive builds | yes, every time |
| file created with a **current** mtime | **no** — cargo re-ran |
| same file set to an **old** mtime | **yes** — cargo did not re-run |
| after `touch build.rs` | no |

mtime is the whole of it. A fresh fetch writes files newer than the last
build, so cargo re-runs the script and the `cfg` turns on. A *move* or a
repointed symlink presents the same bytes with their original dates, which
are older than the build that already ran, so nothing looks changed and the
script is not re-run. The `cfg` stays off, `embed.rs` and `store.rs` keep
compiling to nothing, and the absent-weights warning keeps printing — which
now reads as evidence that the move failed, when in fact it worked and only
the fingerprint is stale.

So the recipe needs a third step and the check has to come after it:

```bash
touch crates/manpage-embed/build.rs     # or: cargo clean -p manpage-embed
for s in embed store; do
  n=$(cargo test -p manpage-embed --test "$s" -- --list | grep -c ': test$')
  echo "$s: $n"
done
```

A repaired checkout reports 24 / 7 / 6 / 9 / 9 / 2 from `cargo test -p
manpage-embed --tests` — verified target by target on this host. Anything
shorter is the answer and not a shorter run. Without the `touch`, the
`--list` loop reports 0 and 0 whether the move worked or not, which makes it
a check that cannot fail usefully: the §53.2 problem reappearing inside the
instruction written to detect it.

This also supplies a mechanism for a note in another session's history that
had none — that symlinking weights in required a `touch build.rs` before the
gated suites appeared. It was recorded as a cargo caching quirk. The quirk is
that weights arrive with mtimes older than the last build.

§56.2's argument against renaming the index directory was that it would
orphan what is already on disk. The weights are the same argument with a
different ending: they orphan noisily instead of silently, which is the only
reason this one was cheap.

**One thing the husk loses that is worth more care than the husk itself.**
`.gitignore` ignores `crates/manpage-embed/models/*` — the new path, because
the rename moved that line too. `git check-ignore` returns nothing for
`crates/man-embed/models/`, so a husk's 127 MiB is untracked *and not
ignored*: it shows in `git status --porcelain`, and `git add -A` would stage
every byte of it. The weights were protected by a path, and the rename moved
the path out from under them.

That also qualifies a neighbouring asymmetry. `build.rs:56` tests
`git status --porcelain` with no `--untracked-files=no`, so untracked files
set `-dirty` while ignored ones cannot. Normally that makes `-dirty`
anti-correlated with the one uncommitted thing on disk that genuinely changes
the binary: the weights turn two suites and the encoder paths on, and being
ignored they never mark a build, while a stray markdown file that can affect
nothing does. On a husk checkout it inverts — those same weights are
un-ignored and *do* mark it. §20.2 already calls the marker unreliable for a
staleness reason; this is a second and independent one, and it is why
CLAUDE.md's "trust the commit part" earns its place. The flag itself is not
changed here: it is a decision about build ids and does not belong in a
commit about the index directory.

### 58.7 Settled at `v0.1.0`

The four items this section used to list as open were held for the
release decision. One is closed by code, two by saying out loud what was
already true, and the fourth was decided a while ago and only looked
open. What genuinely remains is §58.8.

**Nothing migrates the directory, and that stands.** `--migrate` and a
one-time rename stay declined for §58.2's reason: this server does not
write the index without being asked, and moving 1.3 GB because a default
changed is a larger decision than the one being made here. What was
wrong was the price, not the decision. The line said "Rename it to adopt
the new default", which names no destination, on a platform whose data
directory has a space in it — which is the part people get wrong. It now
prints the `mv`, both paths quoted. The cost is still a stderr line on
every start; it is now a line you can paste.

That is not abstract here. This host's index is still at
`~/Library/Application Support/man-rag`, 1.3 GB of it, and
`manpage-rag` does not exist beside it. The fallback is the live path on
the machine the project is developed on, which is also why removing it
is a decision and not a tidy-up.

**The legacy arm's expiry is enforced now, not promised.** The old
wording was that it "will be removed when someone remembers, which for a
project with no released binary and therefore no users is a cost of zero
and an obligation of zero". An obligation of zero is drift with a nicer
name. It is now a test:
`the_legacy_index_arm_is_due_for_removal_after_0_1_x` asserts that
`CARGO_PKG_VERSION` still begins `0.1.`, and its doc comment lists what
to delete when it stops doing so.

A version is the right trigger rather than a date, because of what
`v0.1.0` is: the first release. No released version has ever written
`man-rag`, so for anyone arriving through `v0.1.0` or later the legacy
arm is unreachable by construction. It exists for checkouts that predate
§56 — developer machines, a population that does not grow. Carrying it
through the first release costs one branch and four tests; carrying it
past that is carrying dead code for a case that cannot arise. The gate
fires on the version bump, which is the one moment someone is already
deciding what this release contains.

**The Linux arm executes now, and the reason it did not was not the
reason recorded.** The bullet said "CI compiles for Linux and does not
run the server, so nothing in this repository executes the Linux arm".
Every job in `ci.yml` runs on `ubuntu-latest`, and the `test` job's
first step is `cargo test --workspace --lib --bins --tests`, which runs
`main.rs`'s test module. Linux was never un-runnable. It was unreached,
because all six resolver tests take a `&Path` and so stop short of
`etcetera` entirely — a narrower fault than the one written down, and
one that needed no new job to fix.
`the_native_data_dir_has_the_shape_the_usage_text_claims` calls
`choose_native_strategy()` and checks the shape per platform; CI runs it
on Linux the moment it runs at all.

The shapes are etcetera 0.11.0's, read off `base_strategy/apple.rs:63`
and `xdg.rs:198` rather than off the usage text the test exists to
check. `Apple::data_dir` is `$HOME/Library/Application Support/`.
`Xdg::data_dir` is `$XDG_DATA_HOME` when that is set *and absolute*, and
`$HOME/.local/share/` otherwise, because `env_var_or_none`
(`xdg.rs:175`) discards a relative value. The usage text and the README
both say "`$XDG_DATA_HOME` or `~/.local/share`", which omits the
discard; the test asserts against the absolute case only, so it agrees
with the code rather than with the prose. The prose is not wrong enough
to chase — a relative `XDG_DATA_HOME` is already a broken environment —
but the test should not be made to vouch for it.

**The README no longer calls the three targets equals.** §50.7 unpacked
all three, matched each recorded `.sha256`, found the same five entries in
each and a substituted `NOTICE` in each, and confirmed the architectures
with `lipo -archs`. One binary was then *executed*: the arm64 macOS one,
handshaken outside any build tree. §50.8 records that no Intel Mac has run
the cross-compiled asset. The README described the three as equals and now
states that asymmetry. It does not test the other two.

The first draft of this bullet said the other two had been "built and never
started". The second half is right and the first half is not: §50.7
inspected all three thoroughly, and saying "built" throws that away, which
would leave a reader thinking less is known than is. Inspected and not
executed is the distinction, and it is the one the README now draws.

### 58.8 Still not settled

* **Windows executes nowhere.** There is no Windows job, so
  `choose_native_strategy`'s `Windows` arm is read and not run, and the
  new test asserts only that the path is absolute there. The honest
  position is that Windows is untried in the sense that matters, while
  the code compiles for it and nothing in the README says so.
* **Only one of three release assets has ever been executed.** §50.7
  inspected all three and ran one. The Linux leg could close itself: the
  job builds the archive and could unpack it and start the binary in the
  same step, on the same runner, for the cost of a few lines. The x86_64
  macOS leg cannot be closed here at all — §50.8 has no Intel Mac in
  reach, and a cross-compiled binary nothing has started is exactly what
  that bullet says it is.
* **Attestation and `publish` have still never run.** Not a new finding;
  §50.8's third bullet. Both are gated on `github.event_name == 'push'`,
  and a tag push is a push, so `v0.1.0-rc1` is what executes them for the
  first time — which is the argument for cutting a candidate rather than
  a release. §58.10 removed the input that appeared to control this and
  left the gates alone, so this stays true until a tag exists.
* **This host's index is still at the old name.** The migration is the
  single `mv` the fallback now prints, and it has not been run. It is
  the owner's to run, not the code's to do on its behalf.

### 58.9 What these corrections have in common

§56.3, §58.6, §58.6.1 and §58.7's Linux bullet are four in a row where
the defect was a claim about a *mechanism* — why something is covered,
why something stays silent, why something cannot be reached — and the
claim was wrong in a way no gate could see. None changed behaviour. Each
would have been believed by the next person to read it, which is the
entire cost.

What caught the last two was not more care in the writing. It was
declining to take the mechanism on trust and measuring it: two scratch
crates carrying only the two lines in question for the mtime behaviour
(§58.6.1), and `grep -n runs-on .github/workflows/ci.yml` for this one.
Each took about a minute. Neither would have come out of rereading the
sentence, because both sentences read as plausible and their authors had
no reason to doubt them.

So the rule worth keeping is a narrow one: a sentence explaining *why* a
thing behaves as it does is a claim to run, not prose to polish. A
citation link-checker over a commit's diff — proposed, not built — would
have caught none of these four, because every reference in them
resolves. The thing that catches them is executing what the sentence is
about.

§58.10 is the fifth, and it arrived before this section was finished — the
rule caught a sentence of mine on its way out rather than after it had been
believed for a while. That is the only one of the five that cost nothing,
which is the argument for the rule and not for the prose above it.

### 58.10 `release.yml`'s `dry_run` input controlled nothing

Checking whether a dispatch was a safe rehearsal — before recommending one
— turned up a control that did not work. `release.yml` declared

```yaml
  workflow_dispatch:
    inputs:
      dry_run:
        description: "Build and check the artifacts, publish nothing"
        type: boolean
        default: true
```

and the string `dry_run` appeared nowhere else in the file. The only two
conditions in it are `github.event_name == 'push'`, on `Attest the archive`
and on the `publish` job. So the input drew a checkbox in the Actions UI,
defaulted it to ticked, and changed nothing whichever way it was left.

It failed safe — a dispatch publishes nothing with the box ticked or clear
— which is why §50's three dry runs went by without anyone noticing. A
control ignored in the safe direction is still a control that lies, and the
next person to clear it expecting a publish would get a green run and no
release.

Deleted rather than wired up. Wiring it would mean letting a dispatch
publish, and on a dispatch `GITHUB_REF_NAME` is the branch — §50.6 already
records what that string does to a filename, and `action-gh-release`
pointed at it would cut a release named after a branch. The event gate is
the right mechanism; §50.7 called `publish` "skipped as designed", so the
design was never in question. Only the knob bolted on beside it was.

This is the fifth in §58.9's series and the first caught by the rule rather
than after the fact. The sentence being checked was mine, unsent: "dry-run
it first, that is what the input is for." Checking it cost one `grep -n
dry_run .github/workflows/release.yml`, and the sentence did not survive.

### 58.11 An rc tag would have published as the repository's Latest release

Cutting `v0.1.0-rc1` meant asking what a tag actually does, and
`release.yml` would have done the wrong thing with it. The `publish` step
passed `files`, `fail_on_unmatched_files` and `generate_release_notes` and
nothing else. `action.yml` at the `v3` tag — read rather than recalled,
because §58.9's rule covers exactly this kind of sentence — says:

| input | documented default |
| --- | --- |
| `prerelease` | "Defaults to false" |
| `make_latest` | "Uses GitHub api default if not provided" |

and the API's default for `make_latest` is true. `gh release list` returns
nothing, so `v0.1.0-rc1` would have displaced no existing release — it
would simply have *become* the repository's first and Latest one. That is
what an install line resolves to, and what `gh release download` without a
tag picks. A candidate that had not yet run on a second machine would have
been the thing a new arrival got.

The gate is the tag name, because semver already carries the distinction: a
hyphen after the patch number is what makes a version a pre-release.
`prerelease: ${{ contains(github.ref_name, '-') }}` is true for
`v0.1.0-rc1` and false for `v0.1.0`. It needs no companion `make_latest`,
since the same `action.yml` says drafts and prereleases cannot be set as
latest either way — one input, not two, and the second would only be
another thing to keep true.

Sixth in §58.9's series, and the second caught before it cost anything.
Also the second defect in `release.yml` found by asking what a control does
rather than reading what it is called; §58.10 was the first. Both were in
the half of the file that only a tag reaches, which is the half three dry
runs could not have exercised — §50's dry runs were honest and the gates
made them blind, so the untested surface was never prose, it was a
conditional.

## 59. `v0.1.0-rc1`: the publish half works, and the weights cache stamps the binary `-dirty`

### 59.1 What the tag did

`v0.1.0-rc1` on `a12c91c`, run `47702255412`, `event=push` — the first time
`release.yml`'s publish half has executed at all. §50's three runs were all
`workflow_dispatch`, so `Attest the archive` and `publish` had never run.

| | |
| --- | --- |
| all three build legs | success |
| `publish` | success, first time ever |
| `prerelease` | `true` — §58.11's gate fired |
| `releases/latest` | **404**, so nothing is Latest |

The 404 is the check worth keeping. `isLatest` is not a field of `gh release
view`, which is how the first attempt to confirm this failed; asking the API
what `releases/latest` resolves to is a stronger question than asking a field,
because the answer is the thing a bare `gh release download` would pick.

Assets, with each digest matching the published `SHA256SUMS` and each
attestation verified — `gh attestation verify` pointed at something for the
first time, closing §50.8's third bullet:

| asset | bytes | subject digest | ref | commit |
| --- | --- | --- | --- | --- |
| `aarch64-apple-darwin` | 97,971,444 | matches | `refs/tags/v0.1.0-rc1` | `a12c91c` |
| `x86_64-apple-darwin` | 98,122,472 | matches | `refs/tags/v0.1.0-rc1` | `a12c91c` |
| `x86_64-unknown-linux-gnu` | 86,007,022 | matches | `refs/tags/v0.1.0-rc1` | `a12c91c` |

`gh attestation verify` exits 0 and prints *nothing*, which is not a result to
accept: `--format json` is what makes it one. The predicate is
`https://slsa.dev/provenance/v1` and the signer is
`…/release.yml@refs/tags/v0.1.0-rc1`.

### 59.2 The Linux asset runs, and puts its index where Linux keeps data

§50.8's last bullet: the Linux asset "walks straight into §49.6" —
`index_dir` resolved through a macOS literal, so the shipped Linux binary
would have put its index somewhere no Linux machine keeps data. §58.1–58.3
fixed that by reading. This is the first time a binary has settled it.

`laplace`, Pop!_OS 24.04 LTS, glibc 2.39 — the same glibc the `ubuntu-24.04`
runner builds against, which is why the binary loads at all. The prediction
was written down before the run: `XDG_DATA_HOME` unset and neither default
name present, so `default_index_in` returns `Current`, prints nothing, and
creates `~/.local/share/manpage-rag`.

```
  initialize      ok   protocol=2025-11-25
  serverInfo      manpage-mcp-server 0.1.0+a12c91ce9404-dirty
  tools/list      8 tools
  tools/call      isError=True   (nothing indexed there, which is correct)
  stderr          (nothing)
```

and afterwards `~/.local/share/manpage-rag/{index,vectors}` exists,
`~/.local/share/man-rag` does not, and a `find` over `$HOME` for `Library` or
`Application Support` returns nothing. So §50.8's last bullet closes, and
§58.8's "only one of three assets has ever been executed" becomes two of
three. The x86_64 macOS asset still has nowhere to run — nothing on the
tailnet is an Intel Mac.

On `lebesgue` (arm64 macOS) the same binary family found the host's real
index through the legacy arm, printed the `mv` line §58.7 added, and answered
a search. The score is the control rather than the claim: the rc returned
`0.043953653424978256` for `clock/SYNOPSIS`, and a local debug build on the
same index returned the same seventeen digits. §50.7's recorded
`0.04040800407528877` is *not* that number, and the right conclusion is that
the index has been rebuilt since §50.7 — not that the rc disagrees with
anything. Comparing the rc against a local build on today's index is the
comparison that isolates the binary; comparing it against a figure recorded
against a different index would have manufactured a defect.

### 59.3 The binary says `-dirty` and the tree was clean

Both handshakes report `0.1.0+a12c91ce9404-dirty`. The commit is right. The
`-dirty` is wrong, and CLAUDE.md said so in advance — "treat the `-dirty`
build id suffix as possibly stale; trust the commit part of it" — which is
the rule being right rather than an excuse for the stamp.

The cause is not staleness. It is the weights cache:

1. `actions/cache` had `path: crates/manpage-embed/models`.
2. That directory holds exactly one tracked file, `models/README.md`
   (`git ls-files` returns it and nothing else).
3. The entry `models-encoder-ef9fa1dc…` was written at `19:50:59Z` on
   `refs/heads/main`, when main's tip was `52284cf` (`13:46:40 -0600`).
4. `models/README.md` then changed in `d7d86da`, `07173fc`, `f5b5b20` and
   `42ca04b` — all of §58.6 and §58.6.1's work. `git diff 52284cf a12c91c`
   over that one file is 64 lines.
5. The release run hit that cache, so the restore wrote `52284cf`'s README
   over `a12c91c`'s checkout.
6. `git status --porcelain` was therefore non-empty, and `build.rs:56` has no
   `--untracked-files=no` and would not have helped if it did: the file is
   tracked and modified, not untracked.

So a cache restore dirtied a clean tag checkout, and the release artifact
carries the mark. `path` is now the encoder's own directory, which contains
no tracked file, and the key gained `-v2-` because an `actions/cache` key
does not record the path it was written from — leaving the key would unpack a
`models/`-rooted archive into the encoder directory, which is the failure
ci.yml's own comment already warned about in the other direction. Both
workflows carry the pair and both changed together.

### 59.4 `v0.1.0-rc2`: the prediction held, so §59.3 was the whole cause

rc1 was re-cut rather than annotated, because a build id that misreports the
tree is the one field of a release artifact whose only job is to be true.

`v0.1.0-rc2` on `dd22961`, run `47718489427`, `event=push`. The tag message
said the binaries should report `0.1.0+dd22961…` with no `-dirty`, and that
if they still said `-dirty` the cached README was not the only cause and
§59.3 was incomplete. They report:

```
  serverInfo      manpage-mcp-server 0.1.0+dd22961dc4ef
```

on both hosts. So the cached tracked file was the whole cause, and §59.3 does
not need extending. Writing the prediction into the tag before the run is
what makes that a result rather than a relieved reading of one.

Everything rc1 established held again under a changed cache path: four jobs
green, `prerelease: true`, `releases/latest` still a 404, all three digests
matching `SHA256SUMS`, all three attestations resolving to
`release.yml@refs/tags/v0.1.0-rc2` at `dd22961`, ten entries in the archive
and a substituted `NOTICE`.

The cold-fetch path ran, which rc1's warm cache had hidden. The caches now
read:

| key | ref | written |
| --- | --- | --- |
| `models-encoder-v2-ef9fa1dc…` | `refs/tags/v0.1.0-rc2` | 23:55:11Z |
| `models-encoder-v2-ef9fa1dc…` | `refs/heads/main` | 23:52:45Z |
| `models-encoder-v2-ef9fa1dc…` | `refs/pull/54/merge` | 21:42:29Z |
| `models-encoder-ef9fa1dc…` | `refs/heads/main` | 19:50:59Z |

The tag run wrote its own entry, so it missed and fetched all of it from
Hugging Face and verified every byte — main's entry landed two and a half
minutes before the tag run's restore and did not reach it. The old
`models-encoder-` entry is still there and is now unreachable by key, which
is what bumping to `-v2-` was for.

### 59.5 The absolute `XDG_DATA_HOME` branch, executed at last

§58.7 recorded that `the_native_data_dir_has_the_shape_the_usage_text_claims`
asserts against an absolute `$XDG_DATA_HOME` only when one happens to be set,
and that otherwise it checks the `~/.local/share` fallback. Neither CI nor
`laplace` sets one, so that assertion had never fired anywhere: the branch
was written, reasoned about in §58.1, unit-tested conditionally, and never
run.

Rather than delete `laplace`'s index to repeat §59.2's creation test — which
would only have reproduced a result already in hand — rc2 was pointed at a
`XDG_DATA_HOME` under `/tmp`:

```
  XDG_DATA_HOME=/tmp/rc2-xdg

  serverInfo      manpage-mcp-server 0.1.0+dd22961dc4ef
  stderr          (nothing)

  /tmp/rc2-xdg/manpage-rag/index
  /tmp/rc2-xdg/manpage-rag/vectors
```

So `Xdg::data_dir()` is now covered in both of its branches by a release
binary on a real Linux host: the fallback by §59.2 and the absolute-env case
here. `env_var_or_none`'s discard of a *relative* value (`xdg.rs:175`) is
still read and not run, and is the last unexercised corner of the resolver
outside Windows.

With the default path left alone, the same binary reused
`~/.local/share/manpage-rag` and printed nothing — the steady state after
§59.2, confirmed rather than assumed.

### 59.6 Not settled

* **The x86_64 macOS asset has still never been started.** Digest and
  attestation verified at both tags, `lipo -archs` right, nothing has run
  it. §50.8's first bullet, unchanged; nothing on the tailnet is an Intel
  Mac.
* **Nothing verifies the archive's own contents in CI.** The ten entries,
  the substituted `NOTICE` and `1_Pooling/config.json` were checked by hand
  at both tags; §50.7 checked five by hand before `LICENSE-*` and
  `licenses/` existed, which is how that count went stale without anything
  noticing. A release job that unpacked its own archive and asserted the
  manifest would make it a gate. This is the largest thing left before
  `v0.1.0`.
* **A relative `XDG_DATA_HOME` is still only read.** §59.5's last
  paragraph. Cheap to cover and nothing depends on it.
* **`v0.1.0` has not been cut.** Two candidates are published and nothing is
  the repository's Latest release, which is correct until one is.

## 60. The archive is read by a machine before it becomes a release, and the reranker's licence keeps its paragraph

§59.6 called this the largest thing left before `v0.1.0`, and then `v0.1.0`
shipped without it: nothing in either workflow had ever looked inside one of
these archives. Three tags were inspected by a person, which worked every
time and is exactly the arrangement this section ends.

### 60.1 Three counts, and none of them was wrong

| recorded in | run | count | what was counted |
| --- | --- | --- | --- |
| §50.7 | `47677109451` | five | files, and correct at that commit |
| §59.4 | `47718489427` | ten | files, and correct at that commit |
| here | `v0.1.0` | ten files, fifteen tar entries | both, with the unit named |

§50.7's five were the binary, `NOTICE`, `models/README.md` and the two
`config.json` files, and that was the whole archive when it was counted.
`LICENSE-MIT`, `LICENSE-APACHE` and the `licenses/` tree arrived in §54, and
the count went from right to wrong without anybody touching it. So the
argument for a gate is not that somebody counted carelessly. It is that a
hand count is a measurement of a moving target with nobody holding it, and
the thing that moved it was a commit that had no reason to think about §50.7
at all.

The unit was never stated either, and the two recorded counts disagree about
it silently: ten files and the five directories above them are fifteen
entries to `tar -tzf`, which is the program that reads the archive. The
manifest in `scripts/verify-archive.sh` is in tar's unit for that reason, and
`crates/manpage-embed/tests/archive.rs` asserts that its directory entries are
exactly the ones its file entries imply — so the two halves of the number
cannot come apart the way the two counts did.

### 60.2 Where it runs, and what `ci.yml` would have been checking instead

The check is a step in `release.yml`'s `publish` job, immediately before
`softprops/action-gh-release`. The alternative considered was assembling a
throwaway archive in `ci.yml`, which would run on every pull request instead
of three times in this project's history, and it was rejected on three
counts.

The artifact. The archives exist only in this job, so this is the one place
the real one can be read. CI never builds `--release` — it runs
`cargo test --workspace --lib --bins --tests` and
`cargo build --workspace --all-targets`, both debug — and it builds without
weights by design, with a step that fails if any arrive. An archive built
there would hold a different binary with no encoder in it and a `NOTICE`
substituted from no tag, and a green check on it would be §47's lesson
arriving in a new place: during a test, the thing you are not shipping looks
perfect.

The consequence of failing. A step before `action-gh-release` means the
release does not happen. Every hand count so far happened after the assets
were public, which is the difference between a gate and a report.

The reader. One tar reads all three archives. Two of them are written by BSD
tar on macOS and one by GNU tar on Linux, and nothing had ever compared their
shapes; a check inside each build leg could not have. The archives are
claimed to be identical apart from the top directory name, and comparing each
to one manifest is what makes that a claim a machine holds rather than a
sentence in a release note.

What it costs is that the check runs at a tag. §60.5 is the half that does
not.

One thing had to change for any of this to be possible: the `publish` job did
not check the repository out. It downloaded artifacts and uploaded them.
Without the tree, a check there could compare names and counts and nothing
else; with it, every licence, README and `NOTICE` is compared byte for byte
against the commit the tag points at. The checkout is two lines and it is
what turns a manifest check into a content check.

### 60.3 What is asserted, and the one pair that is deliberately lopsided

The entry set, exactly, as a `diff` against the manifest. An unexpected
addition fails as loudly as a disappearance, which is the half a count cannot
do at all: five entries and five *different* entries are the same number. The
same comparison is the guard against an entry that unpacks outside its own
directory, because such a path survives the prefix-stripping unchanged and so
fails to match anything.

`NOTICE` by equality against `scripts/release-notice.txt` with `@VERSION@`
and `@COMMIT@` substituted. Equality subsumes "names the version", "names the
commit" and "has no placeholder left in it", and reports a diff rather than a
boolean when it fails. It cannot, however, say anything about the template:
an expected text built from the template agrees with a template that has lost
the tag, lost the commit, or started interpolating a build id. So three greps
against the archive's own `NOTICE` stay, and the third of them is §59.3 asked
of the `NOTICE` as well as of the binary.

The two `config.json` files against the sha256 that `scripts/fetch-models.sh`
already pins, read out of that file rather than copied into the verifier.
They are the only two archive members that come from the fetch and not from
the tree, so they are the only two that cannot be compared with `cmp`. This
also makes CLAUDE.md's rule about `1_Pooling/config.json` a byte-level gate
instead of a presence check — and it is the only one of the four standing
rules that no code reads, so a test asserts that all three of the files which
have to name it still do.

The binary's architecture, from twenty bytes of its own header: ELF
`e_machine` at offset 0x12, Mach-O `cputype` at offset 4, and a `cafebabe`
magic rejected outright because the pack step copies one
single-architecture build. `file` would answer the same question in one line
and is not used: its wording is a presentation detail that has changed
between releases, and it describes a fat binary in prose a `case` would have
to parse. `lipo -archs` at §50.7 was a person looking once.

The binary's build id, which is §59.3 caught before the publish instead of
on two laptops afterwards. `manpage-mcp-server/src/lib.rs:124` builds it with
`concat!`, so `0.1.0+<sha12>` is one contiguous literal in the file; on the
local binary measured below it appears exactly once. The check is that the
literal is there and that its `-dirty` variant is not, which is a precise
question with a yes or no answer and needs no handshake.

And a pair of assertions about what the linker did, which is where the
lopsidedness is on purpose. `burn-onnx`'s generated module bakes its own
`file!()` into every `expect` in it — §50.7 found those strings while
grepping for something else and worked out what they were — so the path
`out/model/model.rs` being in the binary is a witness that the generated
encoder was linked, and `out/rerank_model/model.rs` being absent is a witness
that the reranker was not. The two are not equally robust. The presence check
is coupled to that generated code still panicking somewhere, so a burn
upgrade that stopped emitting panics would fail a release; the answer then is
to find another witness, not to delete the assertion. The absence check
cannot fail that way — if the codegen stopped emitting the string, absence
would still hold — so it can only ever pass when it should have failed, which
is the safe direction for the sharper of the two claims.

A size floor of 100 MiB sits under the presence check as the crude guard. It
is not a measurement: no release-profile binary without weights has ever been
weighed here. What is known is that the three §50.7 weighed were 148.79,
183.33 and 186.24 MiB and that the smallest archive ever published is 82 MiB
*compressed*, so the floor is far below anything this pipeline has produced
and far above an empty, truncated or wrong-file copy. It catches the accident;
the witness above catches the defect.

One thing not asserted, and worth saying so: that the weights are the pinned
ones. `fetch-models.sh --check` in the build job verifies every byte before
anything is compiled, which is a stronger check made earlier, and repeating it
here would be a third place saying one thing.

While the tree was in hand, the sidecar digests became a check too. The
`publish` job already concatenated `dist/*.sha256` into `SHA256SUMS` and
printed it; it now runs `sha256sum -c` over them first. §59.1 confirmed those
by hand at a published tag, which is the same question asked after the answer
stopped being able to change anything.

### 60.4 The reranker's licence stays, because the `NOTICE` already argues for it

The archives ship `licenses/ms-marco-MiniLM-L6-v2.Apache-2.0.txt`, and
§47.5 measured a binary built with both models present and found no reranker
byte in it. That looks like an archive distributing a licence for something
it does not contain, and the resolution is supposed to be that either the
file goes or the `NOTICE` explains it.

The `NOTICE` explains it. `scripts/release-notice.txt` has a section headed
`ms-marco-MiniLM-L6-v2 — the reranker, NOT in this binary`, which names the
revision, cites §47.5 and §50.4, and then gives the reason the text travels
anyway: `models/README.md` tells a reader how to fetch those weights, a build
that links them would be redistributing them, and Apache-2.0 section 4 is the
clause that would apply. `third-party/licenses/README.md` carries the same
paragraph and adds that having it ready is cheaper than discovering the
question during a release. So the decision was taken in §54 and written down
twice, and this section is not making it.

What was missing is different, and smaller, and worse. Three claims — the
licence is carried, the reranker is not in the binary, and the first is
because of the second — were held in prose in two files, with nothing binding
any of them to the artifact. §47.5 measured one binary once. `ci.yml`'s own
comment on the shared weights cache key describes precisely how that could
stop being true:

> If this job were changed to `fetch-models.sh all` under the same key,
> `release.yml` would restore a models directory containing the reranker,
> `build.rs` would set `have_rerank_model`, and the release binary would link
> a model its own `NOTICE` says is not in it (§47.5).

That paragraph has been in the repository since §53 and nothing enforced it.
It does now: the absence check in §60.3 fails the release and its message
names both files that would have to be rewritten before such a build could
ship. The licence file keeps its place in the manifest, so deleting it fails
too. The three claims are one gate.

Deleting the file instead was the alternative and it costs more than it
saves. `models/README.md` ships inside the archive and tells the reader how
to fetch the reranker; a reader who does that and rebuilds has a binary with
86.67 MiB of Apache-2.0 weights in it and no licence anywhere near it, which
is §54's defect being reintroduced on purpose. Carrying 12,283 bytes against
that is not a close decision.

One sentence does read like the inconsistency and is not. `release.yml`'s
header says "Only the encoder is fetched", which is a statement about the
fetch — true, measured in §47.5, and the reason the Linux cold-fetch path
costs 127 MiB rather than 214. It says nothing about what the archive
carries. Recorded rather than edited, because the next person to notice the
two sentences side by side will think they conflict.

### 60.5 The half that runs on a pull request

`crates/manpage-embed/tests/archive.rs`, six tests, no weights and no tag.
It reads the verifier's three tables out of the script itself — restating
them in the test would be a second place to keep in step, which is the defect
under test wearing a test's clothes — and asserts that they still describe
this tree:

* the manifest's `licenses/` entries are exactly the files in
  `third-party/licenses/`, because `cp -R third-party/licenses/.` copies
  whatever is there, so the archive follows the directory and the manifest
  only records it. This is §50.7's staleness, at its source;
* every file the verifier compares against the tree is still in the tree;
* the manifest's directory entries are exactly the ones its files imply;
* every `- target:` in `release.yml`'s matrix has an expected architecture
  recorded. An unknown target is an error in the verifier rather than a skip,
  so a build leg added without that entry would fail a release; this asks the
  same question on the pull request that adds the leg;
* the pinned digests are in `fetch-models.sh` and *not* in the verifier;
* `1_Pooling/config.json` is still named by the pack step, the fetch manifest
  and the archive manifest.

It sits beside `licences.rs` rather than in `manpage-mcp-server` because that
file already reads `release.yml` as text for the same kind of claim. The two
ask different things of one step: `licences.rs` asks whether the permission
travels, this asks whether the thing that checks it still describes the
archive it will be handed.

### 60.6 Measured

The verifier was run against one real archive and seventeen mutations of a
synthetic one, on this host.

The real archive was assembled by hand with the pack step's own commands,
around `target/release/manpage-mcp-server` at `ec87f68f2953` — 154,051,760
bytes, arm64 macOS, built with *both* models on disk. It came out at
86,006,884 bytes and fifteen entries, which is the figure §60.1 records, and
the verifier passed every assertion against it. Two facts fell out of
building it:

```
  out/model/model.rs           1 match
  out/rerank_model/model.rs    0 matches
  0.1.0+ec87f68f2953           1 match, contiguous
```

The second line is §47.5 reproduced on a fourth binary, four sections later,
on a build whose `build.rs` had every reason to link the reranker: the
weights were on disk and `have_rerank_model` was set. The linker still
dropped it.

The mutations each had to fail, and each did:

| mutation | caught by |
| --- | --- |
| an unexpected file in the archive | the entry diff |
| the reranker licence removed | the entry diff |
| `1_Pooling/config.json` removed | the entry diff |
| a manifest file packed without its directory | the entry diff |
| `LICENSE-APACHE` truncated to 200 bytes | `cmp` against the tree |
| `1_Pooling/config.json` edited | the pinned digest |
| `NOTICE` left unsubstituted | equality against the template |
| `NOTICE` stamped `-dirty` | the `-dirty` grep |
| `NOTICE` naming a commit the binary was not built from | equality, as a diff on line 1 |
| the binary not executable | the mode check |
| an arm64 binary in an archive named `x86_64-apple-darwin` | the Mach-O `cputype` |
| a target with no recorded architecture | the arch table |
| the binary under the size floor | the floor |
| the binary stamped `-dirty` | the build-id grep |
| the reranker linked in | `out/rerank_model/model.rs` present |
| no generated encoder in the binary | `out/model/model.rs` absent |
| a tag whose version the workspace does not declare | `Cargo.toml` |

The synthetic binary is a real arm64 Mach-O header, 100 MiB of zeros, and the
two string witnesses appended, which compresses to nothing and makes a
seventeen-case sweep cost seconds rather than half an hour of `tar -czf` over
154 MiB.

The first run of that sweep reported sixteen catches and was worthless, which
is worth recording because it is the same mistake twice in one project. Every
mutant was packed as `a.tar.gz`, so every one of the sixteen failures was the
*filename* check firing before anything else ran, and a harness that catches
everything for one reason has established nothing — §47's "a model loaded the
wrong way looks perfect during a test", and ci.yml's own "an empty suite and
a passing suite look identical in a green check". The fix was a control case:
a pristine archive that must pass. Without one, no negative result means
anything.

Two assertions could not be exercised here and are written down as such. The
ELF arm of the architecture check has never run — nothing on this host is an
ELF file worth packing — so `elf-x86_64` is read and not run, in the same
sense §59.5 meant it. And the publish job reads with GNU tar what macOS wrote
with BSD tar, a pairing that exists on no machine here.

### 60.7 Not settled

* **The check has never run in a release.** Everything above is a rehearsal
  on one host. The first tag after this lands is the first time the `publish`
  job's GNU tar reads a BSD tar archive, and the first time `actions/checkout`
  runs in that job at all.
* **A bad archive still exists as a workflow artifact.** The verify step is
  after `download-artifact`, so the three archives have already been uploaded
  by the build legs by the time anything looks inside them. What a failure
  prevents is their becoming release assets, which is the thing that matters
  and not the only thing that happens.
* **The size floor is a floor.** No release-profile build without weights has
  been weighed, here or anywhere in DESIGN.md. The number is bounded by
  measurements on both sides and derived from none.
* **The encoder witness is coupled to burn-onnx's codegen.** It fails loudly
  and at a tag if the generated module stops panicking. Cheap to re-ground,
  and it will be somebody's surprise when it happens.
* **The x86_64 macOS asset has still never been started.** §50.8's first
  bullet, unchanged through §59.6 and unchanged here: this check reads its
  Mach-O header, which is one more thing known about a binary nothing has
  run.
* **A relative `XDG_DATA_HOME` is still only read.** §59.5's last paragraph,
  carried forward untouched.

## 61. `v0.1.1`: the gate's first real run rejected a correct binary, because the id it was grepping for had never been in the file

§60.7 left the archive gate with one thing unmeasured: it ran only in
`publish`, `publish` is gated on `github.event_name == 'push'`, and no tag had
been pushed since it was written. `v0.1.1` pushed one. The gate ran, and it
failed the release — correctly in the sense that it refused to publish
something it could not verify, and wrongly in the sense that there was nothing
the matter with what it refused.

### 61.1 What the release was for, and that part worked

Run `47829221272`, tag `v0.1.1` at `3597d0b1ba6a`, `event=push`. All three
build legs succeeded. The container change from §60 did everything it was
built to do:

| leg | glibc |
| --- | --- |
| `x86_64-unknown-linux-gnu` | `floor 2.34, within the 2.35 ceiling` |
| `x86_64-apple-darwin` | `no glibc ceiling declared; nothing to check` |
| `aarch64-apple-darwin` | `no glibc ceiling declared; nothing to check` |

Three archives assembled, three attestations created, three digests in one
`SHA256SUMS`. Nothing about 22.04 is in question in this section.

### 61.2 What `publish` said

The first archive passed every assertion §60 added:

```
dist/manpage-mcp-server-v0.1.1-aarch64-apple-darwin.tar.gz
  target aarch64-apple-darwin, expecting macho-arm64
  15 entries, exactly as declared
  licences and READMEs identical to the tree
  config.json and 1_Pooling/config.json match the pinned digests
  NOTICE substituted, naming v0.1.1 at 3597d0b1ba6a
  macho-arm64, 192280336 bytes
  build id 0.1.1+3597d0b1ba6a, not -dirty
  encoder linked, reranker absent
  ok
```

The second got as far as its header and stopped:

```
  macho-x86_64, 195324856 bytes
the binary does not carry the build id 0.1.1+3597d0b1ba6a.
It was built from a different commit than the one this release names.
```

The message is wrong, and it is wrong in the most expensive direction: it
accuses the build of coming from another tree. It did not. The `NOTICE` beside
it in the same archive names `3597d0b1ba6a0f1273cfa7bb25826c8b6179ad56`, and
that `NOTICE` is `sed`-substituted from `GITHUB_SHA` and never consults git,
so the two are independent witnesses to the same commit.

### 61.3 The id was in there, as three instructions

Scanning the rejected binary for `0.1.1+` finds one hit, nine bytes long:
`0.1.1+35I`. The bytes around it are not data:

```
48 b8  39 37 64 30 62 31 62 61   movabs $"97d0b1ba", %rax
       30 2e 31 2e 31 2b 33 35   movabs $"0.1.1+35", %rax
66 41 c7 44 24 10  36 61         movw   $"6a", 0x10(%r12)
```

Eighteen bytes of `&'static str` became two 8-byte immediates and one 2-byte
immediate, stored to the stack by the instructions that carry them. Read in
order they spell `0.1.1+3597d0b1ba6a` exactly. The id was correct, present,
and adjacent nowhere in the file.

`verify-archive.sh` said why it expected otherwise, in a comment:

> `server/src/lib.rs` builds it with `concat!`, so `0.1.0+<sha12>` is one
> contiguous literal and its `-dirty` variant either is in the file or is not.

That is not a property of `concat!`. `concat!` produces one `&'static str` at
compile time; where its bytes end up, and whether they end up anywhere at all,
is the optimiser's business. The comment recorded an observation as a
guarantee, and the observation held for every binary anyone had looked at.

### 61.4 Two of three passed, and not for a reason worth relying on

| archive | contiguous `0.1.1+<sha12>` | gate |
| --- | --- | --- |
| `aarch64-apple-darwin` | yes | passed |
| `x86_64-unknown-linux-gnu` | yes | would have passed |
| `x86_64-apple-darwin` | **no** | failed |

A clean split by architecture would at least have been a rule. This is not
one: the Linux leg is x86-64 too, and it kept its copy in rodata. The Intel
macOS leg is the only one that is both cross-compiled from an arm64 host and
built `--features metal`, and either of those changes what is live and
therefore what the optimiser decides to inline. Which of them did it is not
established here, and the fix is chosen so that it does not have to be.

### 61.5 A `#[used]` static, because something has to own the address

```rust
#[used]
static BUILD_STAMP: &str = concat!(
    "manpage-rag-build-id=",
    env!("CARGO_PKG_VERSION"), "+", env!("MANPAGE_RAG_BUILD"),
);
```

A `&'static str` held in a static is a pointer to bytes. For the pointer to
exist the bytes have to exist, contiguously, at one fixed place; there is no
way to spell that as immediates. `#[used]` is what keeps the static itself
from being dropped, since nothing in the program reads it — the binary
carrying it *is* its only purpose.

The `manpage-rag-build-id=` prefix answers a second problem the old needle
had. A bare `0.1.1+…` is a version number, and the same binary also contains
`0.1.13/src/lib.rs` and `0.1.12/src/decompose.rs` from vendored crates. The
needle was one dependency bump from matching something that is not this
build's id at all.

### 61.6 The check moves to where a rehearsal can reach it

`scripts/build-stamp.sh`, called from two places, the way
`scripts/glibc-floor.sh` already is: from `verify-archive.sh` on the binary
inside the finished archive, and from `release.yml`'s build job on the binary
it has just compiled.

§60.3 put the glibc check in the build job for this reason and said so. The
build-id check did not get the same treatment, and that is the whole of why
this section exists: six rehearsals of the container work, two reproductions
on another machine and a handshake all ran without ever executing it, because
a `workflow_dispatch` skips `publish` by design. The first execution was a
release.

### 61.7 §60 also made every release log a warning that meant nothing

All three legs of `v0.1.1` printed:

```
warning: manpage-mcp-server build id: git symbolic-ref -q HEAD failed (exit status: 1):
```

with an empty reason, because `-q` is git's own flag for *say nothing and exit
1 if HEAD is not a symbolic ref* — which is every detached checkout, which is
every tag build. §60 widened `git()` to report failures and routed this call
through it, so a benign answer started arriving as a complaint in the one
channel where a build-id warning is supposed to mean the id is untrustworthy.
It is asked through a quiet variant now.

### 61.8 The version a client is told, which nothing asserted

The fix above is a pinned string that nothing reads, and the question that
follows is the obvious one: why gate on bytes in a file rather than on the
answer the server gives? Asking it turned up something worse than the
original defect.

There were three spellings of this one fact:

| where | expression | asserted by |
| --- | --- | --- |
| `serverInfo.version` | its own `concat!` of the two `env!`s | **nothing** |
| `crate::BUILD`, in every tool response | `env!("MANPAGE_RAG_BUILD")` | `tests/server.rs` |
| `BUILD_STAMP`, §61.5 | a third `concat!` | the release gate |

`the_server_announces_what_it_can_do` takes a real handshake apart and
checks the capabilities and the instructions out of it. It stops there. So
the one string in `serverInfo` that says which code is answering — the string
§20 exists because two sessions needed it — reached every client unchecked,
while the release gate verified a sequence of bytes that no code path
produces. Grepping `BUILD_STAMP` proves `BUILD_STAMP` is right. It proves
nothing about what the protocol serves, because they were separate
expressions that only agreed by habit.

So `serverInfo` now serves `crate::VERSION`, one definition, and three things
assert it:

* `the_handshake_names_the_build_that_is_answering` compares the live
  handshake against `VERSION`, splits it on `+` and checks both halves —
  the crate version against `CARGO_PKG_VERSION` and the commit against
  `BUILD`. Mutating `serverInfo` to serve a bare `env!("CARGO_PKG_VERSION")`
  fails it with `left: "0.1.1"`, `right: "0.1.1+f8ca71612b7b-dirty"`, so it
  is a test that can fail — §39.3's rule applied to itself.
* a unit test pins `BUILD_STAMP` to `format!("manpage-rag-build-id={VERSION}")`,
  because `concat!` takes literals and so the stamp cannot be spelled in
  terms of `VERSION`. The repetition stays; what it cannot do is drift.
* `build-stamp.sh --handshake` starts the release binary and reads
  `serverInfo.version` off the wire. That is the form every build-id defect
  has actually been caught in: §59.3's `-dirty` and §60's `unknown` were both
  a person downloading a published archive and handshaking it, after the
  release. It is now a step in the build job, which had never started one of
  these binaries at any point in sixty-one sections.

It also checks something CLAUDE.md asserts and nothing enforced: that the
first line the server puts on stdout is a protocol frame and not a log line.

The grep stays alongside it rather than being replaced by it, because the
grep works on a build the host cannot execute and the handshake does not.

### 61.9 Measured

The failing configuration rebuilt on an M1 Pro — `x86_64-apple-darwin`,
`--release`, `--features metal` — twice, dirty and clean, and the native
arm64 leg once:

| build | pinned stamp | old needle |
| --- | --- | --- |
| CI, `x86_64-apple-darwin`, rustc 1.95.0 | — | `0.1.1+35` only |
| local, dirty | 1, contiguous | `0.1.1+35` **and** `…-dirty` contiguous |
| local, clean | 1, contiguous | `0.1.1+f8` **and** `0.1.1+f8ca71612b7b` contiguous |
| local, `aarch64`, clean | 1, contiguous | contiguous |

`build-stamp.sh --check` exits 0 on both clean builds and refused the dirty
one by name, and a file with no stamp in it.

`--handshake`, on the same two binaries:

| binary | result |
| --- | --- |
| `aarch64-apple-darwin`, native | `handshake reports 0.1.1+f8ca71612b7b` |
| `x86_64-apple-darwin`, `arch -x86_64` | `handshake reports 0.1.1+f8ca71612b7b` |
| either, told to expect `000000000000` | refused, naming both strings |

The second row is the one to notice. §50.8's first bullet — *the x86_64 macOS
asset has never been started* — has been carried forward through §59.6,
§60.7 and this section's own first draft. It has now been started, on an M1
through Rosetta, and it completes a handshake and names its commit. Whether
GitHub's arm64 macOS image carries Rosetta was a separate question when this
was written; the release step probes for it rather than assuming either way,
and §61.10 is the probe coming back yes.

**This machine does not reproduce the defect, and the first draft of this
section said it did.** The local toolchain is `rustc 1.101.0-nightly`; CI
pins `1.95.0`. Every local build keeps a contiguous copy in rodata *as well
as* the immediates, so the old check would have passed here either way — the
dirty tree, which the first draft blamed, had nothing to do with it. The
reproduction was of the immediate materialisation only, never of the
contiguous copy's absence, and the two are not the same claim.

What that leaves is worth being plain about. The fix is sound by construction
rather than by observation: a `&'static str` in a static is a pointer, and a
pointer needs bytes to point at, under any compiler. The measurements above
confirm the construction behaves as expected under one compiler that was
never the one that failed. The compiler that failed is CI's, and the test
that counts is therefore a `workflow_dispatch` rehearsal, which §61.6 is what
makes possible. §61.10 is that rehearsal, and it passed.

### 61.10 The rehearsal, and then the release

The rehearsal §61.6 exists to make possible: run `47839627880`,
`workflow_dispatch` on the identical tree, `rustc 1.95.0`.

| leg | stamp | handshake |
| --- | --- | --- |
| `x86_64-apple-darwin` | `build stamp 0.1.1+4f5fb9e5c891, not -dirty` | `handshake reports 0.1.1+4f5fb9e5c891` |
| `x86_64-unknown-linux-gnu` | same | same |
| `aarch64-apple-darwin` | same | same |

The first row is the whole of §61.5's claim, on the compiler and target that
rejected the previous attempt and that §61.9 could not reproduce. No
`build id:` warnings anywhere, so §61.7 holds too.

The second column answers a question §61.8 left open and this section can
close: **GitHub's arm64 macOS image carries Rosetta.** The Intel binary is
started by CI now, on every build, not merely checked. Worth reading the log
carefully to believe it — the `no Rosetta on this runner` text appears in the
Intel leg's output, as the echoed command, and the real line lands seventeen
seconds into the step, which is about what Rosetta costs to translate a
195 MB binary cold.

Then `v0.1.1` on `880c2fd`, run `47845160692`, `event=push`. The tag was
moved rather than reissued as `v0.1.2`: it had produced no release, so
nothing could have consumed it, and `Cargo.toml` already declared `0.1.1`
so a new number would have meant another bump first. `gh release view` was
asked whether anything was attached before the delete, rather than assumed.

All four jobs green, and the thing that had never run to completion did:

```
3 archives verified against the manifest.
```

§60 added that loop after `v0.1.0` was already cut, and the only tag that
ever reached it died partway through its second archive. Each archive now
reports the same eight lines, with `build stamp 0.1.1+880c2fd6e151` and the
glibc floor among them.

And from outside the pipeline, on the published artifacts rather than on
CI's account of them:

| check | result |
| --- | --- |
| `shasum -a 256 -c`, as the notes tell a user | 3 × `OK` |
| `gh attestation verify` | 3 × ok, each naming `refs/tags/v0.1.1` |
| `NOTICE` in each archive | `built from 880c2fd6e151` |
| arm64 asset, started | `0.1.1+880c2fd6e151` |
| **Linux asset in `ubuntu:22.04`** | **`glibc 2.35`, handshake `0.1.1+880c2fd6e151`, exit 0** |

That last row is what §60 and this section were for. The same container
refused `v0.1.0` outright, naming `GLIBC_2.38` *and* `GLIBC_2.39`, which is
why a build targeting 2.39 alone would not have been the fix.

### 61.11 Not settled

* **Nothing asserts that `release.yml`'s matrix and `glibc-floor.sh`'s
  ceilings agree.** `tests/archive.rs` has
  `every_target_the_matrix_builds_has_an_expected_architecture` for exactly
  this shape of drift against `ARCH_FOR`, and the ceiling table has no
  equivalent — which is the gap the `UNDECLARED` arm below was added to make
  loud rather than to close.
* **`verify-archive.sh` and `build-stamp.sh` read the workspace version by
  different means** — a non-section-aware `sed` and a section-aware `awk`.
  They agree on this `Cargo.toml` and would both have to be wrong in the same
  direction to agree on a wrong one, but there are two readers of one fact.
* **The `*-linux-gnu` `UNDECLARED` arm of `glibc-floor.sh` is still
  untested**, as §60 left it; it needs a second Linux target to exist.
* **The x86_64 macOS asset is started on every build now, and has still
  never run on an Intel Mac.** §50.8's first bullet survived unchanged
  through §59.6 and §60.7 and can finally be narrowed rather than repeated.
  CI starts it under Rosetta on an arm64 runner and reads its version off the
  wire (§61.10), and §61.9 did the same on an M1. What that does not do is
  run it on the hardware it is built for: Rosetta exercises the binary, not
  the machine. So this stops being "nothing has run it" and becomes "nothing
  has run it natively", which is a smaller claim and still an open one. The
  step probes for Rosetta rather than requiring it, so an image without it
  degrades to the grep instead of failing.
* **A relative `XDG_DATA_HOME` is still only read.** §59.5's last paragraph,
  carried forward untouched.
