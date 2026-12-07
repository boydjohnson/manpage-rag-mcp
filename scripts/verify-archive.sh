#!/usr/bin/env bash
#
# Verify a release archive's own contents, before it becomes a release.
#
# Nothing had ever looked inside one of these except a person. The archives
# were unpacked by hand at three tags — five entries in DESIGN.md §50.7, ten
# in §59.4, fifteen at `v0.1.0` — and every one of those counts was right
# when it was taken. That is the argument for this file rather than a
# complaint about whoever counted: §50.7's five stopped being true because
# `LICENSE-MIT`, `LICENSE-APACHE` and the whole `licenses/` tree arrived in
# §54, and nothing re-counted. A hand count is a measurement of a moving
# target with nobody holding it. DESIGN.md §60.
#
# It also settles what "entries" means, which the two recorded counts did
# not agree about: ten files and five directories are fifteen tar entries,
# and §50.7 and §59.4 were both counting files. The manifest below is the
# tar's own unit, because `tar -tzf` is what reads it.
#
# WHAT THIS ASSERTS, and why each one is here rather than assumed:
#
#   * The entry set, exactly. An unexpected addition fails as loudly as a
#     disappearance, which is the half a count cannot do: five entries and
#     five *different* entries are the same number.
#   * The two `config.json` files against the sha256 the pins in
#     `scripts/fetch-models.sh` already carry, so CLAUDE.md's rule about
#     `1_Pooling/config.json` is a byte-level gate and not a presence check.
#   * Every licence and README byte-for-byte against the tree the archive was
#     built from. §54 is about a release that was not allowed to exist
#     because a notice was not travelling; a truncated copy of that notice is
#     the same defect wearing the right filename.
#   * `NOTICE` equal to `scripts/release-notice.txt` with `@VERSION@` and
#     `@COMMIT@` substituted — which subsumes "names the version", "names the
#     commit" and "has no placeholders left" — plus three assertions *about
#     the template*, because equality against a template cannot catch the
#     template itself losing the tag or gaining a build id.
#   * The binary's architecture, from its own header rather than from `file`,
#     and that it is not a fat binary: the pack step copies one
#     single-architecture build and `lipo -archs` was a person looking once
#     (§50.7).
#   * The binary's build id, which is the §59.3 defect caught before the
#     publish instead of after it. `server/src/lib.rs` builds it with
#     `concat!`, so `0.1.0+<sha12>` is one contiguous literal and its
#     `-dirty` variant either is in the file or is not.
#   * That the encoder's generated code is linked and the reranker's is not.
#     §47.5 measured that once, on one binary, on one host. The `NOTICE`
#     tells every downloader the reranker is not in there, and ci.yml's own
#     comment names the exact way that could stop being true — a weights
#     cache key widened to fetch both models — with nothing enforcing it.
#     This is the enforcement.
#
# WHAT IT DOES NOT ASSERT. The weights being the pinned ones: that is
# `fetch-models.sh --check` in the build job, which verifies every byte
# before anything is compiled. The binary running: three assets, two of which
# have ever been started (§59.2), and a tag runner cannot execute two of the
# three anyway.
#
# Usage:
#   scripts/verify-archive.sh ARCHIVE.tar.gz \
#       --tag v0.1.0 --commit <40-hex> [--target <triple>] [--repo-root DIR]
#
# `--target` defaults to the triple read off the archive's own filename, so
# the release workflow can loop over `dist/*.tar.gz` with no list of targets
# to keep in step with the build matrix. An unknown triple is an error and
# not a skip: a build leg added without teaching ARCH_FOR below fails the
# release until somebody decides what its binary should look like.

set -euo pipefail

# The archive's whole content, in `tar -tzf`'s unit, with the top-level
# directory written `./` and every other path relative to it. Directories
# carry their trailing slash because tar does.
#
# Changing the archive means changing this list, and
# `crates/manpage-embed/tests/archive.rs` is what says so in ordinary CI —
# on a pull request, with no tag and no weights — rather than at the next
# release.
MANIFEST=$(cat <<'EOF'
./
LICENSE-APACHE
LICENSE-MIT
NOTICE
licenses/
licenses/README.md
licenses/bge-small-en-v1.5.MIT.txt
licenses/ms-marco-MiniLM-L6-v2.Apache-2.0.txt
manpage-mcp-server
models/
models/README.md
models/bge-small-en-v1.5/
models/bge-small-en-v1.5/1_Pooling/
models/bge-small-en-v1.5/1_Pooling/config.json
models/bge-small-en-v1.5/config.json
EOF
)

# Archive path -> repository path, for the files the archive copies verbatim
# out of the tree. Both config.json files are deliberately absent: they come
# from the fetch, not from the repository, and are checked against the pinned
# digests instead.
COPIED=$(cat <<'EOF'
LICENSE-APACHE LICENSE-APACHE
LICENSE-MIT LICENSE-MIT
licenses/README.md third-party/licenses/README.md
licenses/bge-small-en-v1.5.MIT.txt third-party/licenses/bge-small-en-v1.5.MIT.txt
licenses/ms-marco-MiniLM-L6-v2.Apache-2.0.txt third-party/licenses/ms-marco-MiniLM-L6-v2.Apache-2.0.txt
models/README.md crates/manpage-embed/models/README.md
EOF
)

# The architecture each target's binary must report, in the terms
# `arch_of` below reads out of the file's own header.
ARCH_FOR=$(cat <<'EOF'
aarch64-apple-darwin macho-arm64
x86_64-apple-darwin macho-x86_64
x86_64-unknown-linux-gnu elf-x86_64
EOF
)

# The highest `GLIBC_x.y` a target's binary may require, and so the oldest
# distribution it starts on. Only the glibc targets have one: a Mach-O binary
# carries no such reference and is skipped rather than guessed at.
#
# 2.35 is Ubuntu 22.04 LTS. v0.1.0 shipped requiring 2.39, picked up from the
# `ubuntu-24.04` runner it was built on, and so would not start on 22.04 at
# all — with nothing in the pipeline or the README saying so. The number is
# here rather than in the workflow because this is the file that reads the
# artifact; `release.yml` builds in a container old enough to satisfy it.
GLIBC_CEILING_FOR=$(cat <<'EOF'
x86_64-unknown-linux-gnu 2.35
EOF
)

# A floor, not a measurement of the weights. The three release binaries
# §50.7 weighed were 148.79, 183.33 and 186.24 MiB, and the smallest archive
# ever published is 82 MiB *compressed*, so 100 MiB is far below anything
# this pipeline has produced and far above an empty, truncated or
# wrong-file copy. What proves the encoder is in there is the generated-code
# witness below; this catches the cruder accident.
MIN_BINARY_BYTES=104857600

die() { printf '%s\n' "$*" >&2; exit 1; }
note() { printf '  %s\n' "$*"; }

sha256_of() {
  if command -v sha256sum >/dev/null 2>&1; then sha256sum "$1" | cut -d' ' -f1
  else shasum -a 256 "$1" | cut -d' ' -f1; fi
}

# The architecture a binary says it is, read from its own header.
#
# `file` would answer this in one line and is not used, for two reasons: its
# wording is a presentation detail that has changed between releases, and it
# reports a fat binary as a fat binary in prose that a `case` has to parse.
# Twenty bytes of header answer the same question exactly.
arch_of() {
  local head
  head=$(od -An -N20 -tx1 -v "$1" | tr -d ' \n')
  case "$head" in
    7f454c46*)
      # ELF. e_machine is two little-endian bytes at offset 0x12.
      case "${head:36:4}" in
        3e00) echo elf-x86_64 ;;
        b700) echo elf-aarch64 ;;
        *) echo "elf-e_machine-${head:36:4}" ;;
      esac ;;
    cffaedfe*)
      # Mach-O 64-bit, little-endian. cputype is four bytes at offset 4.
      case "${head:8:8}" in
        07000001) echo macho-x86_64 ;;
        0c000001) echo macho-arm64 ;;
        *) echo "macho-cputype-${head:8:8}" ;;
      esac ;;
    cafebabe*|bebafeca*|cafebabf*|bfbafeca*) echo fat ;;
    *) echo "unrecognised-${head:0:8}" ;;
  esac
}

lookup() { # table name -> value, or nothing
  awk -v want="$2" '$1 == want { print $2; found = 1 } END { exit !found }' <<< "$1"
}

archive=""
tag=""
commit=""
target=""
repo_root=""

while [ $# -gt 0 ]; do
  case "$1" in
    --tag) tag="${2:?--tag needs a value}"; shift 2 ;;
    --commit) commit="${2:?--commit needs a value}"; shift 2 ;;
    --target) target="${2:?--target needs a value}"; shift 2 ;;
    --repo-root) repo_root="${2:?--repo-root needs a value}"; shift 2 ;;
    -h|--help) sed -n '2,65p' "$0" | sed 's/^# \{0,1\}//'; exit 0 ;;
    -*) die "unknown option: $1" ;;
    *) [ -z "$archive" ] || die "more than one archive given: $archive and $1"
       archive="$1"; shift ;;
  esac
done

[ -n "$archive" ] || die "usage: $0 ARCHIVE.tar.gz --tag TAG --commit SHA [--target TRIPLE]"
[ -f "$archive" ] || die "$archive: no such file"
[ -n "$tag" ] || die "--tag is required: it is in the archive's directory name and in NOTICE"
[ -n "$commit" ] || die "--commit is required: NOTICE names it and the binary is stamped with it"

if [ -z "$repo_root" ]; then
  repo_root=$(CDPATH= cd -- "$(dirname -- "$0")/.." && pwd)
fi
[ -f "$repo_root/scripts/release-notice.txt" ] ||
  die "$repo_root does not look like this repository: no scripts/release-notice.txt"

base=$(basename "$archive" .tar.gz)

# The same mangling the pack step applies, and for the same reason: a ref
# name can hold a slash, an archive name cannot. DESIGN.md §50.6.
safe_tag="${tag//\//-}"
top="manpage-mcp-server-${safe_tag}"

case "$base" in
  "$top-"*) ;;
  *) die "$archive is not named for tag $tag: expected $top-<target>.tar.gz" ;;
esac

named_target="${base#"$top-"}"
if [ -z "$target" ]; then
  target="$named_target"
elif [ "$target" != "$named_target" ]; then
  # A caller's mistake rather than a defect in the archive, and worth saying
  # so: without this the mismatch surfaces as an entry-set diff in which
  # every path looks wrong, because the prefix being stripped is not the one
  # the archive has.
  die "--target $target does not match the archive's own name, which says $named_target"
fi

want_arch=$(lookup "$ARCH_FOR" "$target") ||
  die "no expected architecture recorded for target '$target'.
A build leg was added without teaching ARCH_FOR in $0 what its binary
should be. Decide that deliberately; do not skip the check."

# The tag and the crate version are two places naming one release.
crate_version=$(sed -n 's/^version = "\(.*\)"$/\1/p' "$repo_root/Cargo.toml" | head -n1)
[ -n "$crate_version" ] || die "could not read the workspace version out of Cargo.toml"
tag_base="${safe_tag#v}"
tag_base="${tag_base%%-*}"
[ "$tag_base" = "$crate_version" ] ||
  die "tag $tag carries version $tag_base and the workspace declares $crate_version"

expected_build="${crate_version}+${commit:0:12}"

echo "$archive"
note "target $target, expecting $want_arch"

work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT

# ---------------------------------------------------------------- entry set

# `./` for the top-level entry, everything else relative to it. An entry that
# does not live under the top directory survives this unchanged and so fails
# the comparison, which is also the guard against an archive that unpacks
# outside its own directory.
tar -tzf "$archive" \
  | sed -e "s|^${top}-${target}/\$|./|" -e "s|^${top}-${target}/||" \
  | LC_ALL=C sort > "$work/actual"
LC_ALL=C sort <<< "$MANIFEST" > "$work/expected"

if ! diff -u "$work/expected" "$work/actual" > "$work/entries.diff"; then
  {
    echo "$archive does not hold the entries MANIFEST declares."
    echo "Lines marked - are missing, lines marked + were not expected."
    echo "An addition fails here on purpose: if it belongs in the archive,"
    echo "add it to MANIFEST in $0 deliberately."
    echo
    cat "$work/entries.diff"
  } >&2
  exit 1
fi
note "$(wc -l < "$work/actual" | tr -d ' ') entries, exactly as declared"

# ----------------------------------------------------------------- contents

tar -xzf "$archive" -C "$work"
root="$work/${top}-${target}"
[ -d "$root" ] || die "the archive unpacked without a ${top}-${target}/ directory"

# The files copied straight out of the tree, byte for byte. A licence that is
# present and truncated is §54's defect with the right filename on it.
while read -r in_archive in_repo; do
  [ -n "${in_archive:-}" ] || continue
  cmp -s "$root/$in_archive" "$repo_root/$in_repo" ||
    die "$in_archive in the archive differs from $in_repo in the tree"
done <<< "$COPIED"
note "licences and READMEs identical to the tree"

# The two files that come from the fetch rather than from the tree, against
# the digests `fetch-models.sh` already pins. Checking them here rather than
# repeating the digests keeps one set of pins in one file.
for pair in "models/bge-small-en-v1.5/config.json bge-small-en-v1.5/config.json" \
            "models/bge-small-en-v1.5/1_Pooling/config.json bge-small-en-v1.5/1_Pooling/config.json"; do
  set -- $pair
  pinned=$(awk -v want="$2" '$6 == want { print $7; found = 1 } END { exit !found }' \
           "$repo_root/scripts/fetch-models.sh") ||
    die "scripts/fetch-models.sh pins no digest for $2"
  got=$(sha256_of "$root/$1")
  [ "$got" = "$pinned" ] || die "$1
  in archive $got
  pinned    $pinned"
done
# Named out loud because CLAUDE.md's rule is the reason one of them is in the
# archive at all, and no code reads it: a check that did not say so would be
# the first thing deleted as redundant.
note "config.json and 1_Pooling/config.json match the pinned digests"

# ------------------------------------------------------------------- NOTICE

sed -e "s|@VERSION@|${tag}|" -e "s|@COMMIT@|${commit}|" \
    "$repo_root/scripts/release-notice.txt" > "$work/notice.expected"
if ! diff -u "$work/notice.expected" "$root/NOTICE" > "$work/notice.diff"; then
  { echo "NOTICE is not release-notice.txt with $tag and $commit substituted:"
    cat "$work/notice.diff"; } >&2
  exit 1
fi

# Three assertions about the *template*, which the equality above cannot
# make: an expected text built from the template agrees with a template that
# has lost the version, lost the commit, or started interpolating a build id.
# The third is §59.3 — the one field of a release artifact whose only job is
# to be true — asked of the NOTICE as well as of the binary.
grep -qF -- "$tag" "$root/NOTICE" || die "NOTICE does not name the tag $tag"
grep -qF -- "$commit" "$root/NOTICE" || die "NOTICE does not name the commit $commit"
! grep -qF -- '-dirty' "$root/NOTICE" ||
  die "NOTICE carries a -dirty suffix; see DESIGN.md §59.3"
note "NOTICE substituted, naming $tag at ${commit:0:12}"

# ------------------------------------------------------------------- binary

bin="$root/manpage-mcp-server"
[ -x "$bin" ] || die "manpage-mcp-server is not executable in the archive"

got_arch=$(arch_of "$bin")
[ "$got_arch" = "$want_arch" ] ||
  die "the binary is $got_arch and $target wants $want_arch"

bytes=$(wc -c < "$bin" | tr -d ' ')
[ "$bytes" -ge "$MIN_BINARY_BYTES" ] ||
  die "the binary is $bytes bytes, under the ${MIN_BINARY_BYTES}-byte floor:
too small to be carrying the encoder's weights at all."
note "$got_arch, $bytes bytes"

# §59.3, caught here instead of on somebody's laptop after the publish.
grep -aqF -- "$expected_build" "$bin" ||
  die "the binary does not carry the build id $expected_build.
It was built from a different commit than the one this release names."
! grep -aqF -- "${expected_build}-dirty" "$bin" ||
  die "the binary is stamped ${expected_build}-dirty: the tree it was built
from was not clean. DESIGN.md §59.3 is what that looked like last time —
a weights cache restoring a tracked file over the checkout."
note "build id $expected_build, not -dirty"

# What makes the binary start somewhere other than the machine that built it.
#
# The versions are read out of the binary's own `.dynstr`, where the loader
# reads them too, rather than from `readelf`: this script runs on whatever
# host is verifying, and `readelf` is not everywhere. Over-matching is not a
# risk worth guarding — "GLIBC_" is not a byte sequence the weights produce.
#
# `sort -V` would be the obvious tool and is not portable: BSD sort has no
# such flag, and a developer running this on macOS would get a silent
# mis-ordering rather than an error. Numeric sort on the components is exact
# and works on both, and is why 2.9 does not come out above 2.35.
glibc_ceiling=$(lookup "$GLIBC_CEILING_FOR" "$target" || true)
if [ -n "$glibc_ceiling" ]; then
  glibc_floor=$(LC_ALL=C grep -ao 'GLIBC_[0-9][0-9]*\.[0-9][0-9]*\(\.[0-9][0-9]*\)\{0,1\}' "$bin" \
    | sed 's/^GLIBC_//' | sort -u -t. -k1,1n -k2,2n -k3,3n | tail -1)
  [ -n "$glibc_floor" ] ||
    die "the binary references no GLIBC_x.y version at all, which a
dynamically linked glibc binary always does. Either it is static, or this
is not the file it is supposed to be."
  highest=$(printf '%s\n%s\n' "$glibc_ceiling" "$glibc_floor" \
    | sort -t. -k1,1n -k2,2n -k3,3n | tail -1)
  [ "$highest" = "$glibc_ceiling" ] ||
    die "the binary requires GLIBC_$glibc_floor, above the $glibc_ceiling
ceiling for $target. It will not start on a distribution that old: the
loader rejects the whole binary on a missing version, including one whose
only references are weak. Build it in an older container, or move the
ceiling here deliberately and say what it now excludes."
  note "glibc floor $glibc_floor, within the $glibc_ceiling ceiling"
fi

# The encoder is in and the reranker is out, which is what the NOTICE tells
# every downloader. `burn-onnx`'s generated module bakes its own `file!()`
# into every `expect` in it (§50.7 found those strings and worked out what
# they were), so the presence of that path is a witness that the generated
# code was linked.
#
# The two are not equally robust and that asymmetry is deliberate. The
# presence check is coupled to the generated code still panicking somewhere,
# so a burn upgrade that stops emitting panics would fail this at a tag; the
# answer then is to find another witness, not to delete the assertion. The
# absence check cannot fail that way — if the codegen stopped emitting the
# string, absence would still hold — so it can only ever pass when it should
# have failed, which is the safe direction for the sharper claim.
grep -aqF -- 'out/model/model.rs' "$bin" ||
  die "no trace of the generated encoder in the binary. Either this was built
without the weights — the lexical-only program §10.1 measures, not a slower
release — or burn-onnx stopped baking its source path in and this check needs
a new witness."
! grep -aqF -- 'out/rerank_model/model.rs' "$bin" ||
  die "the generated reranker is linked into this binary, and NOTICE and
licenses/README.md both tell the reader it is not. ci.yml's comment on the
shared weights cache key names exactly this: a key widened to fetch both
models sets have_rerank_model and the binary starts redistributing 86 MiB of
Apache-2.0 weights. Either stop linking it or rewrite both those files."
note "encoder linked, reranker absent"

echo "  ok"
