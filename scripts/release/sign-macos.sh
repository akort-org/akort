#!/usr/bin/env bash
# Signs and notarizes the five macOS binaries in <folder>. Runs on macOS, whose bash is 3.2.
set -euo pipefail

BINARIES="akortd akort-desktop akort-mcp-bridge akort-browser-host akort-shim"

fail() {
  echo "::error::sign-macos.sh: $1" >&2
  exit 1
}

[ $# -eq 1 ] || { echo "usage: sign-macos.sh <folder>" >&2; exit 2; }
folder="$1"
for name in $BINARIES; do
  [ -f "$folder/$name" ] || fail "missing binary: $folder/$name"
done

case "${AKORT_APPLE_SIGNING:-}" in
  required) ;;
  off)
    echo "::warning::macOS binaries are unsigned, because AKORT_APPLE_SIGNING is off"
    exit 0
    ;;
  *) fail "AKORT_APPLE_SIGNING must be 'required' or 'off', got '${AKORT_APPLE_SIGNING:-}'" ;;
esac

for name in APPLE_TEAM_ID APPLE_DEVELOPER_ID_P12 APPLE_DEVELOPER_ID_P12_PASSWORD \
  APPLE_API_KEY_P8 APPLE_API_KEY_ID APPLE_API_ISSUER_ID; do
  [ -n "${!name:-}" ] || fail "$name is empty"
done

umask 077
work="$(mktemp -d)"
keychain="$work/akort-signing.keychain-db"
saved_keychains=()
search_list_changed=0

cleanup() {
  status=$?
  trap - EXIT
  if [ "$search_list_changed" -eq 1 ]; then
    security list-keychains -d user -s ${saved_keychains[@]+"${saved_keychains[@]}"} ||
      echo "::warning::sign-macos.sh: could not restore the keychain search list" >&2
  fi
  if [ -e "$keychain" ]; then
    security delete-keychain "$keychain" ||
      echo "::warning::sign-macos.sh: could not delete the temporary keychain" >&2
  fi
  rm -rf "$work"
  exit "$status"
}
trap cleanup EXIT
trap 'exit 130' INT
trap 'exit 143' TERM

printf '%s' "$APPLE_DEVELOPER_ID_P12" | base64 --decode > "$work/certificate.p12" ||
  fail "APPLE_DEVELOPER_ID_P12 is not base64"
printf '%s\n' "$APPLE_API_KEY_P8" > "$work/api-key.p8"
grep -q -- '-----BEGIN PRIVATE KEY-----' "$work/api-key.p8" ||
  fail "APPLE_API_KEY_P8 is not the text of a .p8 key"

keychain_password="$(openssl rand -hex 24)"
security create-keychain -p "$keychain_password" "$keychain"
security set-keychain-settings -lut 7200 "$keychain"
security unlock-keychain -p "$keychain_password" "$keychain"
security import "$work/certificate.p12" -k "$keychain" -f pkcs12 \
  -P "$APPLE_DEVELOPER_ID_P12_PASSWORD" -T /usr/bin/codesign
security set-key-partition-list -S apple-tool:,apple: -s -k "$keychain_password" "$keychain" >/dev/null

# codesign builds the certificate chain only from keychains in the search list.
security list-keychains -d user > "$work/keychains"
while IFS= read -r line; do
  line="${line#"${line%%[![:space:]]*}"}"
  line="${line#\"}"
  line="${line%\"}"
  [ -z "$line" ] || saved_keychains+=("$line")
done < "$work/keychains"
search_list_changed=1
security list-keychains -d user -s "$keychain" ${saved_keychains[@]+"${saved_keychains[@]}"}

security find-identity -v -p codesigning "$keychain" > "$work/identities"
identity="$(awk -v team="($APPLE_TEAM_ID)\"" \
  '/"Developer ID Application: / && index($0, team) { print $2 }' "$work/identities")"
[[ "$identity" =~ ^[0-9A-F]{40}$ ]] ||
  fail "expected exactly one valid 'Developer ID Application' identity of team $APPLE_TEAM_ID"

mkdir "$work/notarize"
for name in $BINARIES; do
  codesign --force --options runtime --timestamp --keychain "$keychain" --sign "$identity" "$folder/$name"
  cp "$folder/$name" "$work/notarize/$name"
done

ditto -c -k "$work/notarize" "$work/notarize.zip"
notary=(--key "$work/api-key.p8" --key-id "$APPLE_API_KEY_ID" --issuer "$APPLE_API_ISSUER_ID")
submit_status=0
xcrun notarytool submit "$work/notarize.zip" "${notary[@]}" \
  --wait --timeout 45m --output-format json > "$work/notary.json" || submit_status=$?
result="$(python3 -c 'import json, sys; d = json.load(open(sys.argv[1])); print(d.get("status", "unknown"), d.get("id", ""))' \
  "$work/notary.json")" || fail "notarytool exited $submit_status without a JSON answer"
if [ "$submit_status" -ne 0 ] || [ "${result%% *}" != "Accepted" ]; then
  submission="${result##* }"
  [ -z "$submission" ] || xcrun notarytool log "$submission" "${notary[@]}" >&2 ||
    echo "::warning::sign-macos.sh: could not read the notarization log" >&2
  fail "notarization ended with '$result' (exit code $submit_status)"
fi

for name in $BINARIES; do
  codesign --verify --strict --check-notarization -R=notarized --verbose=2 "$folder/$name"
  codesign --display --verbose=4 "$folder/$name" 2> "$work/details"
  grep -qxF "TeamIdentifier=$APPLE_TEAM_ID" "$work/details" || fail "$name is not signed by team $APPLE_TEAM_ID"
  grep -qE '^CodeDirectory .*flags=0x[0-9a-f]+\([^)]*runtime' "$work/details" ||
    fail "$name does not have the hardened runtime"
  grep -q '^Timestamp=' "$work/details" || fail "$name has no secure timestamp"
  echo "$name: signed and notarized"
done
