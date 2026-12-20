#!/usr/bin/env bash
# Lists every `DataKey` variant declared in src/lib.rs and fails if any of
# them is not mentioned in docs/ARCHITECTURE.md.
set -euo pipefail

cd "$(dirname "$0")/.."

LIB="src/lib.rs"
DOC="docs/ARCHITECTURE.md"

variants=$(awk '/pub enum DataKey/ { found = 1; next } found && /^}/ { exit } found' "$LIB" \
  | grep -oE '^[[:space:]]*[A-Z][A-Za-z0-9]*' \
  | sed 's/^[[:space:]]*//' \
  | sort -u || true)

if [ -z "$variants" ]; then
  echo "error: no DataKey variants found in $LIB" >&2
  exit 2
fi

missing=0
for v in $variants; do
  if grep -qF -e "\`$v\`" -e "\`$v(" "$DOC"; then
    echo "ok       $v"
  else
    echo "MISSING  $v"
    missing=1
  fi
done

if [ "$missing" -ne 0 ]; then
  echo "error: some DataKey variants are not documented in $DOC" >&2
  exit 1
fi
