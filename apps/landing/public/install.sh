#!/bin/sh
# Akort installer — downloads the latest (or requested) release archive,
# verifies its SHA-256 digest against artifacts.sha256 from the same release (not a signature),
# and installs into ~/.local/bin.
#
# Usage:
#   curl -fsSL https://akort.dev/install.sh | sh
#   curl -fsSL https://akort.dev/install.sh | sh -s -- --version v0.1.0
#   AKORT_INSTALL_DIR=/usr/local/bin curl -fsSL https://akort.dev/install.sh | sh
set -eu

REPO="akort-org/akort"
INSTALL_DIR="${AKORT_INSTALL_DIR:-$HOME/.local/bin}"
MIN_GLIBC_VERSION="2.35"
BWRAP_BIN="${AKORT_BWRAP_BIN:-/usr/bin/bwrap}"
REQUESTED_VERSION=""

usage() {
  cat <<'EOF'
Usage: install.sh [--version vX.Y.Z] [--dir PATH]

Options:
  --version TAG   Install a specific release tag (e.g. v0.1.0). Defaults to latest.
  --dir PATH      Install binaries into PATH (default: $AKORT_INSTALL_DIR or ~/.local/bin).
  -h, --help      Show this help message.
EOF
}

while [ $# -gt 0 ]; do
  case "$1" in
    --version)
      [ $# -ge 2 ] || { echo "error: --version requires a value" >&2; exit 2; }
      REQUESTED_VERSION="$2"
      shift 2
      ;;
    --dir)
      [ $# -ge 2 ] || { echo "error: --dir requires a value" >&2; exit 2; }
      INSTALL_DIR="$2"
      shift 2
      ;;
    -h|--help)
      usage
      exit 0
      ;;
    *)
      echo "error: unknown argument: $1" >&2
      usage >&2
      exit 2
      ;;
  esac
done

need_cmd() {
  if ! command -v "$1" >/dev/null 2>&1; then
    echo "error: required command not found: $1" >&2
    exit 1
  fi
}

need_cmd curl
need_cmd tar

sha256_file() {
  if command -v sha256sum >/dev/null 2>&1; then
    sha256sum "$1" | awk '{print $1}'
  elif command -v shasum >/dev/null 2>&1; then
    shasum -a 256 "$1" | awk '{print $1}'
  else
    echo "error: neither sha256sum nor shasum found to verify download" >&2
    exit 1
  fi
}

detect_target() {
  os="$(uname -s)"
  arch="$(uname -m)"
  case "$os" in
    Linux)
      case "$arch" in
        x86_64|amd64) echo "linux-x86_64" ;;
        aarch64|arm64) echo "linux-aarch64" ;;
        *) echo "error: unsupported Linux architecture: $arch" >&2; exit 1 ;;
      esac
      ;;
    Darwin)
      case "$arch" in
        arm64|aarch64) echo "macos-arm64" ;;
        x86_64) echo "macos-x86_64" ;;
        *) echo "error: unsupported macOS architecture: $arch" >&2; exit 1 ;;
      esac
      ;;
    *)
      echo "error: unsupported OS: $os (Windows native installers are coming soon)" >&2
      exit 1
      ;;
  esac
}

resolve_tag() {
  if [ -n "$REQUESTED_VERSION" ]; then
    case "$REQUESTED_VERSION" in
      v*) echo "$REQUESTED_VERSION" ;;
      *) echo "v$REQUESTED_VERSION" ;;
    esac
    return
  fi

  effective="$(curl -fsSL -o /dev/null -w '%{url_effective}' "https://github.com/${REPO}/releases/latest")"
  tag="${effective##*/}"
  case "$tag" in
    v[0-9]*) echo "$tag" ;;
    *)
      echo "error: could not resolve latest release tag from https://github.com/${REPO}/releases/latest (got: ${tag})" >&2
      exit 1
      ;;
  esac
}

version_ge() {
  awk -v actual="$1" -v required="$2" '
    BEGIN {
      na = split(actual, a, ".")
      nr = split(required, r, ".")
      n = (na > nr ? na : nr)
      for (i = 1; i <= n; i++) {
        av = (i <= na ? a[i] + 0 : 0)
        rv = (i <= nr ? r[i] + 0 : 0)
        if (av > rv) exit 0
        if (av < rv) exit 1
      }
      exit 0
    }
  '
}

check_linux_libc() {
  ldd_out=""
  if command -v ldd >/dev/null 2>&1; then
    ldd_out="$(ldd --version 2>&1 || true)"
  fi
  case "$ldd_out" in
    *musl*|*MUSL*)
      echo "error: musl libc is not supported; Akort requires glibc ${MIN_GLIBC_VERSION} or newer" >&2
      exit 1
      ;;
  esac

  glibc_ver=""
  if command -v getconf >/dev/null 2>&1; then
    gc_out="$(getconf GNU_LIBC_VERSION 2>/dev/null || true)"
    case "$gc_out" in
      glibc\ [0-9]*)
        glibc_ver="$(printf '%s\n' "$gc_out" | awk '{print $2}')"
        ;;
    esac
  fi
  if [ -z "$glibc_ver" ] && [ -n "$ldd_out" ]; then
    glibc_ver="$(printf '%s\n' "$ldd_out" | awk 'NR==1 { if (match($0, /[0-9]+\.[0-9]+(\.[0-9]+)?$/)) print substr($0, RSTART, RLENGTH) }')"
  fi
  if [ -z "$glibc_ver" ]; then
    echo "error: could not determine glibc version; Akort requires glibc ${MIN_GLIBC_VERSION} or newer (musl is not supported)" >&2
    exit 1
  fi

  if ! version_ge "$glibc_ver" "$MIN_GLIBC_VERSION"; then
    echo "error: glibc ${glibc_ver} is older than the required ${MIN_GLIBC_VERSION}" >&2
    exit 1
  fi
}

check_linux_bwrap() {
  if [ ! -x "$BWRAP_BIN" ]; then
    {
      echo "warning: bubblewrap (${BWRAP_BIN}) is not installed; agents will not start until it is installed."
      if command -v apt-get >/dev/null 2>&1; then
        echo "  Install with: sudo apt-get install -y bubblewrap"
      elif command -v dnf >/dev/null 2>&1; then
        echo "  Install with: sudo dnf install -y bubblewrap"
      elif command -v pacman >/dev/null 2>&1; then
        echo "  Install with: sudo pacman -S bubblewrap"
      elif command -v zypper >/dev/null 2>&1; then
        echo "  Install with: sudo zypper install -y bubblewrap"
      else
        echo "  Install bubblewrap with your package manager:"
        echo "    apt:    sudo apt-get install -y bubblewrap"
        echo "    dnf:    sudo dnf install -y bubblewrap"
        echo "    pacman: sudo pacman -S bubblewrap"
        echo "    zypper: sudo zypper install -y bubblewrap"
      fi
    } >&2
    return 0
  fi

  if ! bwrap_err="$("$BWRAP_BIN" --unshare-user --ro-bind / / /bin/true 2>&1)"; then
    {
      echo "warning: bubblewrap sandbox check failed (${BWRAP_BIN} --unshare-user --ro-bind / / /bin/true):"
      if [ -n "$bwrap_err" ]; then
        printf '%s\n' "$bwrap_err"
      fi
      echo "warning: agents will not start until it is fixed."
    } >&2
    return 0
  fi
}

TARGET="$(detect_target)"

if [ -e "${INSTALL_DIR}/.akort-install.json" ]; then
  echo "error: An Akort update was interrupted. Start Akort once, then run this again." >&2
  exit 1
fi

case "$TARGET" in
  linux-*)
    check_linux_libc
    ;;
esac

TAG="$(resolve_tag)"
VERSION="${TAG#v}"
ARCHIVE="akort-${VERSION}-${TARGET}.tar.gz"
BASE_URL="https://github.com/${REPO}/releases/download/${TAG}"

TMPDIR_WORK="$(mktemp -d)"
trap 'rm -rf "$TMPDIR_WORK"' EXIT INT TERM

echo "Installing Akort ${VERSION} (${TARGET}) from ${TAG}..."
curl --proto '=https' --tlsv1.2 -fsSL "${BASE_URL}/${ARCHIVE}" -o "${TMPDIR_WORK}/${ARCHIVE}"
curl --proto '=https' --tlsv1.2 -fsSL "${BASE_URL}/artifacts.sha256" -o "${TMPDIR_WORK}/artifacts.sha256"

EXPECTED_SHA="$(awk -v file="$ARCHIVE" '
  {
    name = $2
    sub(/^\*/, "", name)
    sub(/^\.\//, "", name)
    if (name == file) { print $1; exit }
  }
' "${TMPDIR_WORK}/artifacts.sha256")"

if [ -z "$EXPECTED_SHA" ]; then
  echo "error: ${ARCHIVE} not found in artifacts.sha256 for ${TAG}" >&2
  exit 1
fi

ACTUAL_SHA="$(sha256_file "${TMPDIR_WORK}/${ARCHIVE}")"
if [ "$ACTUAL_SHA" != "$EXPECTED_SHA" ]; then
  echo "error: SHA-256 mismatch for ${ARCHIVE}" >&2
  echo "  expected: ${EXPECTED_SHA}" >&2
  echo "  actual:   ${ACTUAL_SHA}" >&2
  exit 1
fi

tar -xzf "${TMPDIR_WORK}/${ARCHIVE}" -C "${TMPDIR_WORK}"
STAGE_DIR="${TMPDIR_WORK}/akort-${VERSION}-${TARGET}"
if [ ! -d "$STAGE_DIR" ]; then
  echo "error: expected archive directory missing: akort-${VERSION}-${TARGET}" >&2
  exit 1
fi

mkdir -p "$INSTALL_DIR"
for bin in akortd akort-desktop akort-mcp-bridge akort-browser-host akort-shim; do
  if [ ! -f "${STAGE_DIR}/${bin}" ]; then
    echo "error: missing binary in release archive: ${bin}" >&2
    exit 1
  fi
  cp "${STAGE_DIR}/${bin}" "${INSTALL_DIR}/${bin}.tmp.$$"
  chmod 0755 "${INSTALL_DIR}/${bin}.tmp.$$"
  mv -f "${INSTALL_DIR}/${bin}.tmp.$$" "${INSTALL_DIR}/${bin}"
done
# The same program under a second name.
ln -s akort-mcp-bridge "${INSTALL_DIR}/akort-run.tmp.$$"
mv -f "${INSTALL_DIR}/akort-run.tmp.$$" "${INSTALL_DIR}/akort-run"

echo "Installed Akort ${VERSION} into ${INSTALL_DIR}"
case ":${PATH}:" in
  *":${INSTALL_DIR}:"*)
    echo "Run: akort-desktop"
    ;;
  *)
    echo "Add ${INSTALL_DIR} to your PATH, then run: akort-desktop"
    echo "  export PATH=\"${INSTALL_DIR}:\$PATH\""
    ;;
esac

case "$TARGET" in
  linux-*)
    check_linux_bwrap
    ;;
esac
