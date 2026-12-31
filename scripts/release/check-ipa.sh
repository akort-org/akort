#!/usr/bin/env bash
# Verifies a signed iOS .ipa archive before release upload. Bash 3.2 compatible.
set -euo pipefail

usage() {
  cat <<'EOF'
usage: check-ipa.sh <ipa> --team-id <team-id> --bundle-id <bundle-id> --version <short-version> --build-number <build-number>

Checks an exported iOS .ipa archive:
  - code signature is valid (codesign --verify --deep --strict)
  - TeamIdentifier matches --team-id
  - aps-environment entitlement is 'production' (signed binary and embedded provisioning profile)
  - CFBundleIdentifier matches --bundle-id
  - CFBundleShortVersionString matches --version
  - CFBundleVersion matches --build-number
EOF
}

IPA_PATH=""
EXPECTED_TEAM_ID=""
EXPECTED_BUNDLE_ID=""
EXPECTED_VERSION=""
EXPECTED_BUILD_NUMBER=""

while [ $# -gt 0 ]; do
  case "$1" in
    --team-id)
      [ $# -ge 2 ] || { echo "check-ipa: --team-id requires a value" >&2; exit 2; }
      EXPECTED_TEAM_ID="$2"
      shift 2
      ;;
    --bundle-id)
      [ $# -ge 2 ] || { echo "check-ipa: --bundle-id requires a value" >&2; exit 2; }
      EXPECTED_BUNDLE_ID="$2"
      shift 2
      ;;
    --version)
      [ $# -ge 2 ] || { echo "check-ipa: --version requires a value" >&2; exit 2; }
      EXPECTED_VERSION="$2"
      shift 2
      ;;
    --build-number)
      [ $# -ge 2 ] || { echo "check-ipa: --build-number requires a value" >&2; exit 2; }
      EXPECTED_BUILD_NUMBER="$2"
      shift 2
      ;;
    -h|--help)
      usage
      exit 0
      ;;
    -*)
      echo "check-ipa: unknown option: $1" >&2
      usage >&2
      exit 2
      ;;
    *)
      if [ -n "$IPA_PATH" ]; then
        echo "check-ipa: unexpected extra positional argument: $1" >&2
        usage >&2
        exit 2
      fi
      IPA_PATH="$1"
      shift
      ;;
  esac
done

if [ -z "$IPA_PATH" ] || [ -z "$EXPECTED_TEAM_ID" ] || [ -z "$EXPECTED_BUNDLE_ID" ] \
  || [ -z "$EXPECTED_VERSION" ] || [ -z "$EXPECTED_BUILD_NUMBER" ]; then
  echo "check-ipa: missing required arguments" >&2
  usage >&2
  exit 2
fi

if [ ! -f "$IPA_PATH" ]; then
  echo "check-ipa: FAIL: IPA file not found: $IPA_PATH" >&2
  exit 1
fi

work="$(mktemp -d)"
cleanup() {
  rm -rf "$work"
}
trap cleanup EXIT

declare -a FAILURES=()
fail() {
  FAILURES+=("$1")
  echo "check-ipa: FAIL: $1" >&2
}

plist_value() {
  local key="$1" plist="$2"
  plutil -extract "$key" raw -o - "$plist" 2>/dev/null
}

if ! unzip -q "$IPA_PATH" -d "$work/unpacked" 2>"$work/unzip.err"; then
  fail "could not unpack IPA archive: $(cat "$work/unzip.err")"
  exit 1
fi

app_dirs=()
if [ -d "$work/unpacked/Payload" ]; then
  for entry in "$work/unpacked/Payload"/*.app; do
    if [ -d "$entry" ]; then
      app_dirs+=("$entry")
    fi
  done
fi

if [ "${#app_dirs[@]}" -ne 1 ]; then
  fail "expected exactly one Payload/*.app bundle inside IPA, found ${#app_dirs[@]}"
  exit 1
fi

app_dir="${app_dirs[0]}"
app_name="$(basename "$app_dir")"

if ! codesign --verify --deep --strict --verbose=2 "$app_dir" >"$work/verify.out" 2>&1; then
  verify_detail="$(tr '\n' ' ' <"$work/verify.out" | sed 's/[[:space:]]*$//')"
  fail "invalid code signature for $app_name${verify_detail:+ ($verify_detail)}"
fi

if ! codesign --display --verbose=4 "$app_dir" >"$work/display.out" 2>"$work/display.err"; then
  fail "could not inspect code signature metadata for $app_name"
else
  actual_team_id="$(awk -F= '/^TeamIdentifier=/{print $2; exit}' "$work/display.err")"
  if [ -z "$actual_team_id" ]; then
    actual_team_id="$(awk -F= '/^TeamIdentifier=/{print $2; exit}' "$work/display.out")"
  fi
  if [ "$actual_team_id" != "$EXPECTED_TEAM_ID" ]; then
    fail "team id mismatch: expected '$EXPECTED_TEAM_ID', got '${actual_team_id:-<missing>}'"
  fi
fi

if ! codesign --display --entitlements - --xml "$app_dir" >"$work/entitlements.plist" 2>"$work/entitlements.err"; then
  fail "could not extract signed entitlements from $app_name"
else
  aps_env="$(plist_value "aps-environment" "$work/entitlements.plist" || true)"
  if [ "$aps_env" != "production" ]; then
    fail "signed aps-environment entitlement must be 'production', got '${aps_env:-<missing>}'"
  fi
fi

profile_path="$app_dir/embedded.mobileprovision"
if [ ! -f "$profile_path" ]; then
  fail "missing embedded.mobileprovision in $app_name"
else
  if ! security cms -D -i "$profile_path" >"$work/profile.plist" 2>"$work/profile.err"; then
    fail "could not decode embedded.mobileprovision with security cms"
  else
    profile_aps="$(plist_value "Entitlements.aps-environment" "$work/profile.plist" || true)"
    if [ "$profile_aps" != "production" ]; then
      fail "embedded provisioning profile aps-environment must be 'production', got '${profile_aps:-<missing>}'"
    fi
    profile_team="$(plist_value "TeamIdentifier.0" "$work/profile.plist" || true)"
    if [ "$profile_team" != "$EXPECTED_TEAM_ID" ]; then
      fail "embedded provisioning profile team id mismatch: expected '$EXPECTED_TEAM_ID', got '${profile_team:-<missing>}'"
    fi
  fi
fi

info_plist="$app_dir/Info.plist"
if [ ! -f "$info_plist" ]; then
  fail "missing Info.plist in $app_name"
else
  actual_bundle_id="$(plist_value "CFBundleIdentifier" "$info_plist" || true)"
  if [ "$actual_bundle_id" != "$EXPECTED_BUNDLE_ID" ]; then
    fail "bundle id mismatch: expected '$EXPECTED_BUNDLE_ID', got '${actual_bundle_id:-<missing>}'"
  fi

  actual_version="$(plist_value "CFBundleShortVersionString" "$info_plist" || true)"
  if [ "$actual_version" != "$EXPECTED_VERSION" ]; then
    fail "version mismatch: expected '$EXPECTED_VERSION', got '${actual_version:-<missing>}'"
  fi

  actual_build="$(plist_value "CFBundleVersion" "$info_plist" || true)"
  if [ "$actual_build" != "$EXPECTED_BUILD_NUMBER" ]; then
    fail "build number mismatch: expected '$EXPECTED_BUILD_NUMBER', got '${actual_build:-<missing>}'"
  fi
fi

if [ "${#FAILURES[@]}" -gt 0 ]; then
  echo "check-ipa: FAILED (${#FAILURES[@]} error(s))" >&2
  exit 1
fi

echo "check-ipa: PASS ($app_name team=$EXPECTED_TEAM_ID bundle=$EXPECTED_BUNDLE_ID version=$EXPECTED_VERSION build=$EXPECTED_BUILD_NUMBER aps=production)"
