#!/bin/sh
# The oldest glibc a release binary will start on, and the ceiling it may not
# cross.
#
# Why this is a file of its own rather than three lines in two places: it is
# needed twice, by `release.yml`'s build job on the binary it has just
# compiled and by `verify-archive.sh` on the binary it finds inside a
# finished archive. This project has been bitten three times by a fact
# duplicated across those two files and then drifting -- the weights cache
# `path`/`key` pair, the `shell: bash` default, and §50.7's hand-counted
# archive manifest. One copy, called twice.
#
#   scripts/glibc-floor.sh BINARY                 print the floor
#   scripts/glibc-floor.sh --check TARGET BINARY  print it and enforce it
#
# A target with no ceiling declared below is not an error: Mach-O binaries
# carry no glibc reference at all, and `--check` says so and succeeds.

set -eu

# The highest GLIBC_x.y a target's binary may require, and so the oldest
# distribution it starts on.
#
# 2.35 is Ubuntu 22.04 LTS. v0.1.0 required 2.39, picked up from the
# `ubuntu-24.04` runner it was built on, so it would not start on 22.04 at
# all -- with nothing in the pipeline or the README saying so. `release.yml`
# builds the Linux leg inside a 22.04 container to stay under this.
ceiling_for() {
  case "$1" in
    x86_64-unknown-linux-gnu) echo 2.35 ;;
    # Any other glibc target is a build leg added without a ceiling decided
    # for it, which is the case this check exists to stop being silent.
    # §60's `crates/manpage-embed/tests/archive.rs` does the same for the
    # archive manifest: a new target fails rather than skips.
    *-linux-gnu) echo UNDECLARED ;;
    *) echo "" ;;
  esac
}

# Read out of the binary's own `.dynstr`, where the loader reads them too,
# rather than from `readelf`: this runs on whichever host is verifying, and
# `readelf` is not everywhere. Over-matching is not worth guarding against --
# "GLIBC_" is not a byte sequence the compiled-in weights produce.
#
# `sort -V` is the obvious tool and is deliberately not used: BSD sort has no
# such flag, so a developer running this on macOS would get a silent
# mis-ordering rather than an error. That is not hypothetical. Lexical sort
# calls 2.9 the maximum of v0.1.0's versions, where the real answer is 2.39,
# and a ceiling check built on it would have passed. Numeric sort on the
# components is exact on both.
floor_of() {
  LC_ALL=C grep -ao 'GLIBC_[0-9][0-9]*\.[0-9][0-9]*\(\.[0-9][0-9]*\)\{0,1\}' "$1" \
    | sed 's/^GLIBC_//' \
    | sort -u -t. -k1,1n -k2,2n -k3,3n \
    | tail -1
}

if [ "${1:-}" = "--check" ]; then
  target="${2:?usage: $0 --check TARGET BINARY}"
  bin="${3:?usage: $0 --check TARGET BINARY}"
  ceiling=$(ceiling_for "$target")
  if [ "$ceiling" = UNDECLARED ]; then
    echo "$target links glibc and no ceiling is declared for it in $0." >&2
    echo "A build leg was added without deciding the oldest distribution its" >&2
    echo "binary has to start on. Decide, add it to ceiling_for, and say so." >&2
    exit 1
  fi
  if [ -z "$ceiling" ]; then
    echo "  no glibc ceiling declared for $target; nothing to check"
    exit 0
  fi
  floor=$(floor_of "$bin")
  if [ -z "$floor" ]; then
    echo "the binary references no GLIBC_x.y version at all, which a" >&2
    echo "dynamically linked glibc binary always does. Either it is static," >&2
    echo "or this is not the file it is supposed to be." >&2
    exit 1
  fi
  highest=$(printf '%s\n%s\n' "$ceiling" "$floor" | sort -t. -k1,1n -k2,2n -k3,3n | tail -1)
  if [ "$highest" != "$ceiling" ]; then
    echo "the binary requires GLIBC_$floor, above the $ceiling ceiling for" >&2
    echo "$target. It will not start on a distribution that old: the loader" >&2
    echo "rejects the whole binary on a missing version, including one whose" >&2
    echo "only references are weak -- v0.1.0's GLIBC_2.39 need was recorded" >&2
    echo "\`Flags: none\` though both its symbols were weak. Build it in an" >&2
    echo "older container, or move the ceiling in $0 deliberately and say" >&2
    echo "what it now excludes." >&2
    exit 1
  fi
  echo "  glibc floor $floor, within the $ceiling ceiling for $target"
  exit 0
fi

floor_of "${1:?usage: $0 [--check TARGET] BINARY}"
