#!/usr/bin/env bash
# Highest shipped SQLite migration version (e.g. 0012 -> 12); feeds manifest min_schema_version.
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
MIGRATIONS_DIR="$ROOT/crates/akort-daemon/migrations"

if [ ! -d "$MIGRATIONS_DIR" ]; then
  echo "schema-version: migrations directory not found: $MIGRATIONS_DIR" >&2
  exit 1
fi

max=0
found=0
for file in "$MIGRATIONS_DIR"/[0-9][0-9][0-9][0-9]_*.sql; do
  [ -e "$file" ] || continue
  base="$(basename "$file")"
  prefix="${base%%_*}"
  if ! [[ "$prefix" =~ ^[0-9]{4}$ ]]; then
    echo "schema-version: malformed migration filename: $base" >&2
    exit 1
  fi
  value=$((10#$prefix))
  found=1
  if [ "$value" -gt "$max" ]; then
    max="$value"
  fi
done

if [ "$found" -eq 0 ]; then
  echo "schema-version: no migrations found in $MIGRATIONS_DIR" >&2
  exit 1
fi

# Migration numbers must be contiguous from 1 so min_schema_version cannot overstate.
expected=1
for file in $(printf '%s\n' "$MIGRATIONS_DIR"/[0-9][0-9][0-9][0-9]_*.sql | sort); do
  [ -e "$file" ] || continue
  base="$(basename "$file")"
  prefix="${base%%_*}"
  value=$((10#$prefix))
  if [ "$value" -ne "$expected" ]; then
    echo "schema-version: migration numbering gap at $base (expected $expected)" >&2
    exit 1
  fi
  expected=$((expected + 1))
done

echo "$max"
