#!/bin/sh
# Does this binary actually say which commit it was built from?
#
# §59.3 shipped a binary stamped `-dirty` from a clean tag, and the cause was
# found by starting it and reading the handshake. §60's container shipped one
# stamped `unknown`, found the same way. Both are the same shape: an id that
# identifies nothing, produced without complaint. This is the gate that says
# so before a publish instead of after one.
#
# Two callers, one script, the way `glibc-floor.sh` has two:
#
#   * `release.yml`'s build job, on the binary it has just compiled. A gate
#     that lives only in `publish` cannot be rehearsed, because `publish` is
#     gated on `github.event_name == 'push'` and a `workflow_dispatch` always
#     skips it. §60.3 was a green rehearsal that proved nothing for exactly
#     that reason.
#   * `verify-archive.sh`, on the binary inside the finished archive.
#
# What it looks for is `BUILD_STAMP` in `manpage-mcp-server/src/lib.rs`, not
# the `concat!` that reaches `serverInfo`. §61: those bytes are contiguous
# only when the optimiser decides to put them in rodata, and on
# `x86_64-apple-darwin` it decided instead to rebuild the string from three
# `movabs` immediates. The stamp is a `#[used]` static holding a `&'static
# str`, so something owns the address and the bytes have to be there.

set -eu

usage() {
    echo "usage: $0 --check BINARY COMMIT [REPO_ROOT]" >&2
    exit 2
}

[ "${1:-}" = "--check" ] || usage
[ $# -ge 3 ] || usage
bin="$2"
commit="$3"
root="${4:-$(CDPATH= cd -- "$(dirname -- "$0")/.." && pwd)}"

[ -f "$bin" ] || { echo "$0: no binary at $bin" >&2; exit 1; }

# The version the workspace declares, which is the same place
# `verify-archive.sh` reads it from and the same place a tag is checked
# against. Read here rather than passed in, so the two callers cannot
# disagree about it.
version=$(
    awk '
        /^\[workspace\.package\]/ { inside = 1; next }
        /^\[/                    { inside = 0 }
        inside && /^version[[:space:]]*=/ {
            # Not `gsub(/.*"|".*/, "")`: `.*"` is greedy, so it eats the
            # whole line through the closing quote and prints nothing.
            # Caught by running it.
            if (match($0, /"[^"]+"/)) {
                print substr($0, RSTART + 1, RLENGTH - 2); exit
            }
        }
    ' "$root/Cargo.toml"
)
[ -n "$version" ] ||
    { echo "$0: could not read the workspace version from $root/Cargo.toml" >&2; exit 1; }

short=$(printf '%.12s' "$commit")
needle="manpage-rag-build-id=${version}+${short}"

if ! LC_ALL=C grep -aqF -- "$needle" "$bin"; then
    echo "the binary does not carry the build stamp $needle." >&2
    echo "It was built from a different commit than the one this release names," >&2
    echo "or from a tree where build.rs could not reach git -- the build log's" >&2
    echo "\`build id:\` warnings say which." >&2
    exit 1
fi

if LC_ALL=C grep -aqF -- "${needle}-dirty" "$bin"; then
    echo "the binary is stamped ${needle}-dirty: the tree it was built from was" >&2
    echo "not clean. DESIGN.md §59.3 is what that looked like last time -- a" >&2
    echo "weights cache restoring a tracked file over the checkout." >&2
    exit 1
fi

echo "  build stamp ${version}+${short}, not -dirty"
