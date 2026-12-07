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
    echo "usage: $0 --check     BINARY COMMIT [REPO_ROOT]" >&2
    echo "       $0 --handshake BINARY COMMIT [REPO_ROOT]" >&2
    echo >&2
    echo "  --check      grep the file for the pinned stamp" >&2
    echo "  --handshake  start it and read serverInfo.version" >&2
    echo >&2
    echo "  \$BUILD_STAMP_VIA runs the binary through something, for a build" >&2
    echo "  the host cannot execute directly -- \`arch -x86_64\` on an arm64" >&2
    echo "  Mac. Unset, it runs the binary itself." >&2
    exit 2
}

mode="${1:-}"
case "$mode" in
    --check|--handshake) ;;
    *) usage ;;
esac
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
expected="${version}+${short}"
needle="manpage-rag-build-id=${expected}"

# Start it and ask it over the protocol, which is the only question whose
# answer a client ever sees.
#
# §61: `serverInfo.version` had no assertion anywhere -- not a test, not CI,
# not the release -- while the gate grepped the binary for a string that no
# code path served. Every build-id defect so far was found this way and not
# by reading a file: §59.3's `-dirty` and §60's `unknown` were both a
# handshake against a downloaded archive, by hand, after the publish.
#
# This also starts the binary, which nothing in either workflow had ever
# done -- see the `x86_64-apple-darwin` bullet that has been carried from
# §50.8 to here unchanged.
if [ "$mode" = "--handshake" ]; then
    request='{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-11-25","capabilities":{},"clientInfo":{"name":"build-stamp.sh","version":"0"}}}'

    # No `timeout`: it is not on a stock macOS. Closing stdin is what stops
    # the server, and `head -1` closing the pipe is a second way.
    said=$(printf '%s\n' "$request" | ${BUILD_STAMP_VIA:-} "$bin" 2>/dev/null | head -1) || true

    if [ -z "$said" ]; then
        echo "the binary said nothing on stdout when asked to initialize." >&2
        echo "It may not start on this host at all. Run it by hand:" >&2
        echo "    printf '%s\\n' '\$request' | ${BUILD_STAMP_VIA:-} $bin" >&2
        exit 1
    fi

    # CLAUDE.md: stdout carries protocol frames and nothing else. A log line
    # here would be a defect in its own right, so it is one the gate names.
    case "$said" in
        '{'*) ;;
        *)
            echo "the binary's first line of stdout is not a protocol frame:" >&2
            echo "    $said" >&2
            exit 1
            ;;
    esac

    case "$said" in
        *'"result"'*) ;;
        *)
            echo "the handshake did not come back as a result:" >&2
            echo "    $said" >&2
            exit 1
            ;;
    esac

    # `"version":"` with a lowercase v, which `"protocolVersion":"` does not
    # match, so this is serverInfo's and not the negotiated protocol's.
    got=$(printf '%s' "$said" \
        | grep -o '"version":"[^"]*"' \
        | head -1 \
        | sed -e 's/^"version":"//' -e 's/"$//')

    if [ "$got" != "$expected" ]; then
        echo "the handshake reports version \"$got\", not \"$expected\"." >&2
        echo "That is the string a client is told, so it is the one that has" >&2
        echo "to name this release's commit." >&2
        exit 1
    fi

    echo "  handshake reports $got, over the protocol"
    exit 0
fi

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
