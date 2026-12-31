#!/usr/bin/env bash
# Publishes a verified candidate folder to the GitHub release of the current tag.
set -euo pipefail

[ $# -eq 1 ] || { echo "usage: publish-github.sh <candidate-folder>" >&2; exit 2; }
candidate="$1"
scripts="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
tag="${GITHUB_REF#refs/tags/}"
[ "$tag" = "v${VERSION}" ] || { echo "::error::$GITHUB_REF is not the tag v${VERSION}" >&2; exit 1; }

work="$(mktemp -d)"
trap 'rm -rf "$work"' EXIT
python3 "$scripts/inventory.py" github --version "$VERSION" --apple-signing="$APPLE_SIGNING" > "$work/names"
files=("$candidate/release-manifest.json" "$candidate/artifacts.sha256")
while IFS= read -r name; do
  files+=("$candidate/artifacts/$name")
done < "$work/names"

{
  printf 'Certified candidate release for %s\n\n' "$GITHUB_SHA"
  python3 "$scripts/inventory.py" notice --apple-signing="$APPLE_SIGNING"
} > "$work/notes.md"

prerelease=false
case "${VERSION%%+*}" in
  *-*) prerelease=true ;;
esac

if gh release view "$tag" >/dev/null 2>&1; then
  # Marked first, so a prerelease never becomes releases/latest while its files upload.
  gh release edit "$tag" --prerelease="$prerelease" --notes-file "$work/notes.md"
  gh release upload "$tag" "${files[@]}" --clobber
else
  gh release create "$tag" "${files[@]}" --verify-tag --prerelease="$prerelease" \
    --title "Akort ${VERSION}" --notes-file "$work/notes.md"
fi
