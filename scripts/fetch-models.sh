#!/usr/bin/env bash
#
# Fetch the ONNX exports `crates/manpage-embed/build.rs` gates on, at pinned
# revisions, and verify every byte.
#
# The weights are not in the repository (see crates/manpage-embed/models/README.md)
# and they are compiled into the binary that ships (DESIGN.md §47), so they are
# an input with the same standing as a dependency version — and until this
# script existed they were the only input with no provenance at all. The
# README fetched them from `resolve/main`, which means two checkouts a month
# apart could embed different weights into binaries whose build stamps say
# nothing about it.
#
# Revisions and digests below were taken from the Hugging Face API and checked
# against the files every measurement in DESIGN.md was made with: all seven
# matched byte for byte. The reranker's repository has since been renamed
# (`ms-marco-MiniLM-L-6-v2` -> `ms-marco-MiniLM-L6-v2`); the local directory
# keeps the old spelling because `build.rs` names that path.
#
# Usage:
#   scripts/fetch-models.sh                 # encoder and reranker
#   scripts/fetch-models.sh encoder         # just the encoder
#   scripts/fetch-models.sh --check         # verify what is on disk, fetch nothing
#
# MODELS_DIR overrides where they land. Nothing is re-downloaded if the file on
# disk already has the right digest.

set -euo pipefail

MODELS_DIR="${MODELS_DIR:-crates/manpage-embed/models}"

# repo | revision | licence | remote path | local path | sha256
MANIFEST=$(cat <<'EOF'
encoder BAAI/bge-small-en-v1.5 5c38ec7c405ec4b44b94cc5a9bb96e735b38267a mit onnx/model.onnx bge-small-en-v1.5/model.onnx 828e1496d7fabb79cfa4dcd84fa38625c0d3d21da474a00f08db0f559940cf35
encoder BAAI/bge-small-en-v1.5 5c38ec7c405ec4b44b94cc5a9bb96e735b38267a mit tokenizer.json bge-small-en-v1.5/tokenizer.json d241a60d5e8f04cc1b2b3e9ef7a4921b27bf526d9f6050ab90f9267a1f9e5c66
encoder BAAI/bge-small-en-v1.5 5c38ec7c405ec4b44b94cc5a9bb96e735b38267a mit config.json bge-small-en-v1.5/config.json 094f8e891b932f2000c92cfc663bac4c62069f5d8af5b5278c4306aef3084750
encoder BAAI/bge-small-en-v1.5 5c38ec7c405ec4b44b94cc5a9bb96e735b38267a mit 1_Pooling/config.json bge-small-en-v1.5/1_Pooling/config.json d1caf60c96f5fba2157c0c26b76d80818fad6cf0b8eb5e73ec372ff9818eba5c
reranker cross-encoder/ms-marco-MiniLM-L6-v2 233902d25c440f23af6f7d6e94d2946bac0bee0a apache-2.0 onnx/model.onnx ms-marco-MiniLM-L-6-v2/model.onnx 5d3e70fd0c9ff14b9b5169a51e957b7a9c74897afd0a35ce4bd318150c1d4d4a
reranker cross-encoder/ms-marco-MiniLM-L6-v2 233902d25c440f23af6f7d6e94d2946bac0bee0a apache-2.0 tokenizer.json ms-marco-MiniLM-L-6-v2/tokenizer.json d241a60d5e8f04cc1b2b3e9ef7a4921b27bf526d9f6050ab90f9267a1f9e5c66
reranker cross-encoder/ms-marco-MiniLM-L6-v2 233902d25c440f23af6f7d6e94d2946bac0bee0a apache-2.0 config.json ms-marco-MiniLM-L-6-v2/config.json 380e02c93f431831be65d99a4e7e5f67c133985bf2e77d9d4eba46847190bacc
EOF
)

digest() { # file -> sha256, or nothing if absent
  [ -f "$1" ] || return 0
  if command -v sha256sum >/dev/null 2>&1; then sha256sum "$1" | cut -d' ' -f1
  else shasum -a 256 "$1" | cut -d' ' -f1; fi
}

want_models="encoder reranker"
check_only=0
for arg in "$@"; do
  case "$arg" in
    --check) check_only=1 ;;
    encoder|reranker) want_models="$arg" ;;
    all) want_models="encoder reranker" ;;
    -h|--help) sed -n '2,32p' "$0" | sed 's/^# \{0,1\}//'; exit 0 ;;
    *) echo "unknown argument: $arg" >&2; exit 2 ;;
  esac
done

failed=0
fetched=0
kept=0
while read -r model repo rev licence remote local sha; do
  [ -n "${model:-}" ] || continue
  case " $want_models " in *" $model "*) ;; *) continue ;; esac

  target="$MODELS_DIR/$local"
  have=$(digest "$target")

  if [ "$have" = "$sha" ]; then
    printf '  ok      %s\n' "$local"
    kept=$((kept + 1))
    continue
  fi

  if [ -n "$have" ]; then
    printf '  DIGEST  %s\n          on disk %s\n          pinned  %s\n' "$local" "$have" "$sha" >&2
    failed=$((failed + 1))
    continue
  fi

  if [ "$check_only" = 1 ]; then
    printf '  MISSING %s\n' "$local" >&2
    failed=$((failed + 1))
    continue
  fi

  printf '  fetch   %s (%s, %s @ %s)\n' "$local" "$licence" "$repo" "${rev:0:12}"
  mkdir -p "$(dirname "$target")"
  # The revision is pinned, so this URL cannot change under us. `-L` because
  # the reranker's repository name redirects to its current one.
  if ! curl -fL --retry 3 --retry-delay 2 -o "$target.part" \
       "https://huggingface.co/$repo/resolve/$rev/$remote"; then
    rm -f "$target.part"
    echo "  FAILED  $local could not be downloaded" >&2
    failed=$((failed + 1))
    continue
  fi
  got=$(digest "$target.part")
  if [ "$got" != "$sha" ]; then
    rm -f "$target.part"
    printf '  DIGEST  %s\n          got    %s\n          pinned %s\n' "$local" "$got" "$sha" >&2
    failed=$((failed + 1))
    continue
  fi
  mv "$target.part" "$target"
  fetched=$((fetched + 1))
done <<< "$MANIFEST"

printf '%d verified, %d fetched, %d failed\n' "$kept" "$fetched" "$failed"
[ "$failed" = 0 ] || exit 1
