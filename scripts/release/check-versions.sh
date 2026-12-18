#!/usr/bin/env bash
# Release version gate: every version-bearing source file must agree before a
# candidate is built. Fail-closed: missing required sources or keys are errors.
set -euo pipefail

STRICT=1
ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"

usage() {
  cat <<'EOF'
usage: scripts/release/check-versions.sh [--strict] [--root <repo-root>]

Fail-closed verification that Cargo.toml workspace version,
apps/mobile-android/app/build.gradle.kts versionName, apps/mobile-ios/Project.yml
marketing version (MARKETING_VERSION or CFBundleShortVersionString),
nix/package.nix version and shipped binaries (including akort-browser-host),
apps/browser-extension/package.json and the other shipped package manifests
all exist and agree on the exact same version.
EOF
}

while [ $# -gt 0 ]; do
  case "$1" in
    --strict)
      STRICT=1
      shift
      ;;
    --root)
      if [ $# -lt 2 ]; then
        echo "check-versions: --root requires a directory" >&2
        exit 2
      fi
      ROOT="$2"
      shift 2
      ;;
    -h|--help)
      usage
      exit 0
      ;;
    *)
      echo "check-versions: unknown argument: $1" >&2
      usage >&2
      exit 2
      ;;
  esac
done

if [ ! -d "$ROOT" ]; then
  echo "check-versions: root directory not found: $ROOT" >&2
  exit 2
fi
ROOT="$(cd "$ROOT" && pwd)"

declare -a FAILURES=()
declare -a MATCHES=()
BASELINE=""
BASELINE_SOURCE=""

fail() {
  FAILURES+=("$1")
  echo "check-versions: FAIL: $1" >&2
}

agree() {
  local source="$1" version="$2"
  MATCHES+=("$source=$version")
  if [ -z "$BASELINE" ]; then
    BASELINE="$version"
    BASELINE_SOURCE="$source"
    echo "check-versions: baseline $source = $version"
    return 0
  fi
  if [ "$version" != "$BASELINE" ]; then
    fail "$source has version '$version' but $BASELINE_SOURCE has '$BASELINE'"
  else
    echo "check-versions: ok $source = $version"
  fi
}

require_file() {
  local rel="$1"
  if [ ! -f "$ROOT/$rel" ]; then
    fail "required file missing: $rel"
    return 1
  fi
  return 0
}

# --- Cargo.toml workspace version (the source of truth) ---------------------
CARGO_VERSION=""
CARGO_TOML="$ROOT/Cargo.toml"
if require_file "Cargo.toml"; then
  CARGO_VERSION="$(awk '
    /^\[/ { in_ws = ($0 == "[workspace.package]") }
    in_ws && $0 ~ /^[[:space:]]*version[[:space:]]*=/ {
      line = $0
      sub(/^[^=]*=[[:space:]]*"/, "", line)
      sub(/".*$/, "", line)
      print line
      exit
    }
  ' "$CARGO_TOML")"
  if [ -z "$CARGO_VERSION" ]; then
    fail "Cargo.toml: [workspace.package] version not found"
  else
    agree "Cargo.toml workspace.package.version" "$CARGO_VERSION"
  fi
fi

# --- Android build.gradle.kts versionName -----------------------------------
GRADLE_FILE="apps/mobile-android/app/build.gradle.kts"
if require_file "$GRADLE_FILE"; then
  GRADLE_VERSION="$(sed -nE 's/^[[:space:]]*versionName[[:space:]]*=[[:space:]]*"([^"]+)".*/\1/p' "$ROOT/$GRADLE_FILE" | head -n 1)"
  if [ -z "$GRADLE_VERSION" ]; then
    fail "$GRADLE_FILE: versionName not found"
  else
    agree "$GRADLE_FILE versionName" "$GRADLE_VERSION"
  fi
fi

# --- iOS Project.yml marketing version --------------------------------------
PROJECT_YML="apps/mobile-ios/Project.yml"
if require_file "$PROJECT_YML"; then
  IOS_VERSION="$(sed -nE 's/^[[:space:]]*(MARKETING_VERSION|CFBundleShortVersionString|INFOPLIST_KEY_CFBundleShortVersionString)[[:space:]]*:[[:space:]]*"?([^"[:space:]]+)"?.*/\2/p' "$ROOT/$PROJECT_YML" | head -n 1)"
  if [ -z "$IOS_VERSION" ]; then
    fail "$PROJECT_YML: marketing version (MARKETING_VERSION or CFBundleShortVersionString) not found"
  else
    agree "$PROJECT_YML marketing version" "$IOS_VERSION"
  fi
fi

# --- nix/package.nix version + shipped binaries -----------------------------
NIX_FILE="nix/package.nix"
if require_file "$NIX_FILE"; then
  if grep -qE 'inherit[[:space:]]*\(cargoToml\.workspace\.package\)[[:space:]]+version;' "$ROOT/$NIX_FILE"; then
    if [ -n "$CARGO_VERSION" ]; then
      agree "nix/package.nix version (inherited from Cargo.toml)" "$CARGO_VERSION"
    fi
  else
    NIX_VERSION="$(sed -nE 's/^[[:space:]]*version[[:space:]]*=[[:space:]]*"([^"]+)".*/\1/p' "$ROOT/$NIX_FILE" | head -n 1)"
    if [ -z "$NIX_VERSION" ]; then
      fail "$NIX_FILE: version not inherited from Cargo.toml and no literal version found"
    else
      agree "$NIX_FILE version" "$NIX_VERSION"
    fi
  fi

  NIX_BINS_BLOCK="$(awk '
    /cargoBuildFlags[[:space:]]*=[[:space:]]*\[/ { in_block = 1 }
    in_block { print }
    in_block && /\]/ { exit }
  ' "$ROOT/$NIX_FILE")"
  if [ -z "$NIX_BINS_BLOCK" ]; then
    fail "$NIX_FILE: cargoBuildFlags block not found"
  else
    NIX_BINS_OK=1
    for bin in akortd akort-desktop akort-mcp-bridge akort-browser-host akort-shim; do
      if ! printf '%s\n' "$NIX_BINS_BLOCK" | grep -qE "\"${bin}\""; then
        fail "$NIX_FILE: cargoBuildFlags is missing shipped binary '$bin'"
        NIX_BINS_OK=0
      fi
    done
    if [ "$NIX_BINS_OK" -eq 1 ]; then
      echo "check-versions: ok nix/package.nix cargoBuildFlags include akortd, akort-desktop, akort-mcp-bridge, akort-browser-host, akort-shim"
    fi
  fi
fi

# --- package.json version files ---------------------------------------------
check_package_json() {
  local rel="$1" label="$2"
  if ! require_file "$rel"; then
    return 0
  fi
  local version
  version="$(python3 - "$ROOT/$rel" <<'PY'
import json
import sys

with open(sys.argv[1], "r", encoding="utf-8") as handle:
    data = json.load(handle)
version = data.get("version")
if not isinstance(version, str) or not version:
    raise SystemExit("missing string version field")
print(version)
PY
  )" || {
    fail "$rel: could not parse a string version field"
    return 0
  }
  agree "$label" "$version"
}

check_package_json "apps/browser-extension/package.json" "apps/browser-extension/package.json version"
check_package_json "apps/coordination-portal/package.json" "apps/coordination-portal/package.json version"
check_package_json "apps/landing/package.json" "apps/landing/package.json version"

# --- standalone Cargo manifests ---------------------------------------------
check_cargo_crate() {
  local rel="$1"
  if ! require_file "$rel"; then
    return 0
  fi
  local version
  version="$(awk '
    /^\[/ { in_pkg = ($0 == "[package]") }
    in_pkg && $0 ~ /^[[:space:]]*version[[:space:]]*=/ {
      line = $0
      sub(/^[^=]*=[[:space:]]*"/, "", line)
      sub(/".*$/, "", line)
      print line
      exit
    }
  ' "$ROOT/$rel")"
  if [ -z "$version" ]; then
    fail "$rel: [package] version not found"
    return 0
  fi
  agree "$rel version" "$version"
}

check_cargo_crate "apps/coordination-server/Cargo.toml"

if [ "${#FAILURES[@]}" -gt 0 ]; then
  echo "check-versions: FAILED (${#FAILURES[@]} problem(s), baseline ${BASELINE:-unknown} from ${BASELINE_SOURCE:-unknown})" >&2
  for failure in "${FAILURES[@]}"; do
    echo "  - $failure" >&2
  done
  exit 1
fi

if [ -z "$BASELINE" ]; then
  echo "check-versions: FAILED (no version sources found)" >&2
  exit 1
fi

echo "check-versions: PASS (all ${#MATCHES[@]} sources agree on ${BASELINE})"
