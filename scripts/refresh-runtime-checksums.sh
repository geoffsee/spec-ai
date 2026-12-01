#!/usr/bin/env bash
set -euo pipefail

REPO_ROOT="$(git rev-parse --show-toplevel)"
CHECKSUM_FILE="$REPO_ROOT/.github/runtime-checksums.sha256"

if [ ! -f "$CHECKSUM_FILE" ]; then
  echo "ERROR: $CHECKSUM_FILE not found." >&2
  exit 1
fi

tmp=$(mktemp)
refreshed=0
while IFS= read -r line; do
  if [[ -z "$line" || "$line" == \#* ]]; then
    printf '%s\n' "$line" >> "$tmp"
    continue
  fi
  path=$(echo "$line" | awk '{print $2}')
  abs="$REPO_ROOT/$path"
  if [ ! -f "$abs" ]; then
    echo "WARNING: missing locked file, leaving entry unchanged: $path" >&2
    printf '%s\n' "$line" >> "$tmp"
    continue
  fi
  hash=$(shasum -a 256 "$abs" | awk '{print $1}')
  printf '%s  %s\n' "$hash" "$path" >> "$tmp"
  refreshed=$((refreshed + 1))
done < "$CHECKSUM_FILE"

mv "$tmp" "$CHECKSUM_FILE"
echo "Refreshed ${refreshed} checksum line(s) in $CHECKSUM_FILE"
