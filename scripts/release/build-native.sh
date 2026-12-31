#!/usr/bin/env bash
# Builds the release binaries for one Rust target, after refusing test-only features.
set -euo pipefail

[ $# -eq 1 ] || { echo "usage: build-native.sh <rust-target>" >&2; exit 2; }
rust_target="$1"
[[ "${AKORT_SOURCE_SHA:-}" =~ ^[0-9a-f]{40}$ ]] || {
  echo "::error::AKORT_SOURCE_SHA must be the 40-character commit of this build" >&2
  exit 1
}
packages=(-p akort-daemon -p akort-mcp-bridge -p akort-desktop -p akort-browser-host -p akort-shim)

tree="$(cargo tree --locked --target "$rust_target" -e no-dev,features -f '{p} [{f}]' "${packages[@]}")"
if [ -z "$tree" ]; then
  echo "::error::cargo tree printed nothing, so the release features are unchecked" >&2
  exit 1
fi
leaked="$(grep -E 'test-support|mesh-test-hooks|dev-insecure-plaintext' <<<"$tree" || [ $? -eq 1 ])"
if [ -n "$leaked" ]; then
  echo "::error::test-only features are enabled in the release build" >&2
  printf '%s\n' "$leaked" >&2
  exit 1
fi

cargo build --release --locked --target "$rust_target" "${packages[@]}"
