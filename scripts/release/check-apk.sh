#!/usr/bin/env bash
# Verify a signed Android APK: apksigner signature, expected certificate SHA-256,
# non-empty libakort_mobile_ffi.so for every declared ABI, and no extra ABI folders.
set -euo pipefail

usage() {
  cat <<'EOF'
usage: scripts/release/check-apk.sh <apk-path> --cert-sha256 <hex> [--abis <abi1,abi2>]

Verifies that <apk-path>:
  1. passes `apksigner verify --print-certs`
  2. is signed by the certificate matching --cert-sha256 (or ANDROID_CERT_SHA256)
  3. contains a non-empty lib/<abi>/libakort_mobile_ffi.so for every declared ABI
  4. contains no other lib/<abi>/ folder
EOF
}

APK_PATH=""
EXPECTED_CERT="${ANDROID_CERT_SHA256:-}"
EXPECTED_ABIS="arm64-v8a,x86_64"

while [ $# -gt 0 ]; do
  case "$1" in
    --cert-sha256)
      if [ $# -lt 2 ]; then
        echo "check-apk: FAIL: --cert-sha256 requires a SHA-256 hex digest" >&2
        exit 2
      fi
      EXPECTED_CERT="$2"
      shift 2
      ;;
    --abis)
      if [ $# -lt 2 ]; then
        echo "check-apk: FAIL: --abis requires a comma-separated list" >&2
        exit 2
      fi
      EXPECTED_ABIS="$2"
      shift 2
      ;;
    -h|--help)
      usage
      exit 0
      ;;
    -*)
      echo "check-apk: FAIL: unknown option: $1" >&2
      usage >&2
      exit 2
      ;;
    *)
      if [ -n "$APK_PATH" ]; then
        echo "check-apk: FAIL: unexpected extra argument: $1" >&2
        usage >&2
        exit 2
      fi
      APK_PATH="$1"
      shift
      ;;
  esac
done

if [ -z "$APK_PATH" ]; then
  echo "check-apk: FAIL: APK path is required" >&2
  usage >&2
  exit 2
fi

if [ ! -f "$APK_PATH" ]; then
  echo "check-apk: FAIL: APK file not found: $APK_PATH" >&2
  exit 1
fi

NORMALIZED_CERT="$(printf '%s' "$EXPECTED_CERT" | tr -d ':[:space:]' | tr '[:upper:]' '[:lower:]')"
if [ -z "$NORMALIZED_CERT" ]; then
  echo "check-apk: FAIL: expected certificate SHA-256 digest is required (--cert-sha256 or ANDROID_CERT_SHA256)" >&2
  exit 2
fi
if ! [[ "$NORMALIZED_CERT" =~ ^[0-9a-f]{64}$ ]]; then
  echo "check-apk: FAIL: expected certificate SHA-256 digest must be 64 hex characters, got '$EXPECTED_CERT'" >&2
  exit 2
fi

if ! command -v apksigner >/dev/null 2>&1; then
  echo "check-apk: FAIL: apksigner not found on PATH" >&2
  exit 1
fi

FAILURES=0
fail() {
  FAILURES=$((FAILURES + 1))
  echo "check-apk: FAIL: $1" >&2
}

# 1. Verify APK signature and extract certificate SHA-256 digest.
VERIFY_OUT=""
if ! VERIFY_OUT="$(apksigner verify --print-certs "$APK_PATH" 2>&1)"; then
  fail "apksigner verify failed for $APK_PATH: $VERIFY_OUT"
else
  mapfile -t CERT_DIGESTS < <(
    printf '%s\n' "$VERIFY_OUT" | sed -nE 's/^[[:space:]]*Signer #[0-9]+ certificate SHA-256 digest:[[:space:]]*([0-9A-Fa-f:[:space:]]+)[[:space:]]*$/\1/p'
  )
  if [ "${#CERT_DIGESTS[@]}" -eq 0 ]; then
    fail "apksigner verify --print-certs did not report a certificate SHA-256 digest"
  elif [ "${#CERT_DIGESTS[@]}" -gt 1 ]; then
    fail "expected exactly 1 signing certificate, found ${#CERT_DIGESTS[@]}"
  else
    ACTUAL_CERT="$(printf '%s' "${CERT_DIGESTS[0]}" | tr -d ':[:space:]' | tr '[:upper:]' '[:lower:]')"
    if [ "$ACTUAL_CERT" != "$NORMALIZED_CERT" ]; then
      fail "certificate SHA-256 mismatch: expected $NORMALIZED_CERT, got $ACTUAL_CERT"
    fi
  fi
fi

# 2. Verify declared ABIs, non-empty libakort_mobile_ffi.so, and absence of extra ABI folders.
if ! ABI_ERRORS="$(python3 - "$APK_PATH" "$EXPECTED_ABIS" <<'PY'
import sys
import zipfile

apk_path = sys.argv[1]
expected_abis = [a.strip() for a in sys.argv[2].split(",") if a.strip()]
if not expected_abis:
    print("at least one expected ABI must be declared")
    sys.exit(1)

expected_set = set(expected_abis)
errors = []

try:
    zf = zipfile.ZipFile(apk_path, "r")
except zipfile.BadZipFile as exc:
    print(f"invalid APK zip archive: {exc}")
    sys.exit(1)

with zf:
    present_abis = set()
    entries = {}
    for info in zf.infolist():
        name = info.filename
        if not name.startswith("lib/"):
            continue
        parts = name.split("/")
        if len(parts) < 2 or not parts[1]:
            continue
        abi = parts[1]
        present_abis.add(abi)
        if not info.is_dir():
            entries[name] = info.file_size

    for abi in expected_abis:
        lib_path = f"lib/{abi}/libakort_mobile_ffi.so"
        if lib_path not in entries:
            errors.append(f"missing native library {lib_path}")
        elif entries[lib_path] <= 0:
            errors.append(f"empty native library {lib_path}")

    for abi in sorted(present_abis - expected_set):
        errors.append(f"unexpected ABI folder in APK: lib/{abi}/")

if errors:
    for err in errors:
        print(err)
    sys.exit(1)
PY
)"; then
  while IFS= read -r line; do
    [ -n "$line" ] && fail "$line"
  done <<< "$ABI_ERRORS"
fi

if [ "$FAILURES" -gt 0 ]; then
  exit 1
fi

echo "check-apk: PASS ($APK_PATH, abis=$EXPECTED_ABIS, cert=$NORMALIZED_CERT)"
