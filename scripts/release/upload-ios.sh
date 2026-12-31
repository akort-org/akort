#!/usr/bin/env bash
# Uploads one verified .ipa to App Store Connect, where TestFlight picks it up.
set -euo pipefail

[ $# -eq 1 ] || { echo "usage: upload-ios.sh <file.ipa>" >&2; exit 2; }
ipa="$1"
[ -f "$ipa" ] || { echo "::error::upload-ios.sh: no such file: $ipa" >&2; exit 1; }
for name in APPLE_API_KEY_P8 APPLE_API_KEY_ID APPLE_API_ISSUER_ID; do
  [ -n "${!name:-}" ] || { echo "::error::upload-ios.sh: $name is empty" >&2; exit 1; }
done

umask 077
work="$(mktemp -d)"
trap 'rm -rf "$work"' EXIT
trap 'exit 130' INT
trap 'exit 143' TERM
printf '%s\n' "$APPLE_API_KEY_P8" > "$work/AuthKey_${APPLE_API_KEY_ID}.p8"

status=0
API_PRIVATE_KEYS_DIR="$work" xcrun altool --upload-app --type ios --file "$ipa" \
  --apiKey "$APPLE_API_KEY_ID" --apiIssuer "$APPLE_API_ISSUER_ID" > "$work/upload.log" 2>&1 || status=$?
cat "$work/upload.log"
# altool has returned 0 after a failed upload, so its text is checked too.
if [ "$status" -ne 0 ] || grep -qE 'ERROR:|UPLOAD FAILED' "$work/upload.log"; then
  echo "::error::upload-ios.sh: the upload failed (altool exit code $status)" >&2
  exit 1
fi
