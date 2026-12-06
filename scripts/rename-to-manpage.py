#!/usr/bin/env python3
"""man-* -> manpage-* across a manpage-rag-mcp checkout. Run from the repo root.

Renames the four crate directories with `git mv`, then substitutes crate names,
module paths, the binary name, the `man-rag/` _meta prefix and the prose.

Deliberately NOT renamed, each for a reason:
  * `man://` URIs and the Man* type names — a man page is a man page.
  * The index directory literal. Moving it strands an existing index, so it
    moves in the commit that adds the migration, not in this one.
  * `man-rag-mcp-query-tools-62db48` — a worktree path quoted in DESIGN.md.
    Rewriting it would falsify the quote.
Env vars are handled in the Rust source, not here: the new name is primary and
the old one is honoured with a warning.

RUN ONCE, on a checkout that has not been renamed. This is not idempotent and
cannot be: on a renamed tree it rewrites prose that quotes the old names
deliberately, which is exactly what it did to DESIGN.md §56 on its second run
(see §56.5). It skips its own source for the same reason, which fixes the
instance and not the class.
"""
import io, re, subprocess, sys, os

if subprocess.run(["git", "rev-parse", "--show-toplevel"], capture_output=True,
                  text=True).stdout.strip() != os.getcwd():
    sys.exit("run me from the repository root")

for c in ("parser", "index", "embed", "mcp-server"):
    old, new = f"crates/man-{c}", f"crates/manpage-{c}"
    if os.path.isdir(old):
        subprocess.run(["git", "mv", old, new], check=True)
        print(f"  moved {old} -> {new}")

# Swapped out before substitution and back afterwards, so no rule can see them.
PROTECT = [
    "man-rag-mcp-query-tools",                 # a quoted worktree path
    "Library/Application Support/man-rag",     # the index directory
    '.join("man-rag")',                        # ditto, as the resolver builds it
    "<data dir>/man-rag",                      # ditto, in --help
    "~/.cache/man-rag",                        # ditto, in a README example
]
SUBS = [
    # The uppercase environment-variable prefix. Added after the fact: the
    # original table had only the hyphenated and snake_case spellings, so the
    # code was renamed by hand and three prose mentions survived the pass
    # (DESIGN.md §56.3).
    (re.compile(r"MAN_RAG_"),           "MANPAGE_RAG_"),
    (re.compile(r"\bman_mcp_server\b"), "manpage_mcp_server"),
    (re.compile(r"man-mcp-server"),     "manpage-mcp-server"),
    (re.compile(r"\bman_parser\b"),     "manpage_parser"),
    (re.compile(r"\bman_index\b"),      "manpage_index"),
    (re.compile(r"\bman_embed\b"),      "manpage_embed"),
    (re.compile(r"man-parser"),         "manpage-parser"),
    (re.compile(r"man-index"),          "manpage-index"),
    (re.compile(r"man-embed"),          "manpage-embed"),
    (re.compile(r"man-rag"),            "manpage-rag"),
]
# Cargo.lock: cargo rewrites it, and hand-editing invites drift.
# This file: its own substitution table is full of the strings it substitutes,
# so a second pass would map every rule's pattern onto its own replacement.
SKIP = {"Cargo.lock", "scripts/rename-to-manpage.py"}

files = subprocess.run(["git", "ls-files"], capture_output=True, text=True,
                       check=True).stdout.split()
touched = total = protected = 0
for f in files:
    if f in SKIP:
        continue
    try:
        s = io.open(f, encoding="utf-8").read()
    except (UnicodeDecodeError, FileNotFoundError):
        continue
    orig = s
    for i, lit in enumerate(PROTECT):
        if lit in s:
            protected += s.count(lit)
            s = s.replace(lit, f"\x00PROTECT{i}\x00")
    n = 0
    for pat, rep in SUBS:
        s, k = pat.subn(rep, s)
        n += k
    for i, lit in enumerate(PROTECT):
        s = s.replace(f"\x00PROTECT{i}\x00", lit)
    if s != orig:
        io.open(f, "w", encoding="utf-8").write(s)
        touched += 1
        total += n
print(f"  {total} replacements in {touched} files, {protected} occurrences protected")
