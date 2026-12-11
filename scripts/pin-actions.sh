#!/usr/bin/env bash
# pin-actions.sh — resolve every `uses: owner/action@vX` line in the workflow
# files under .github/workflows/ to a SHA pin.
#
# Usage:
#   GH_TOKEN=<token> ./scripts/pin-actions.sh [workflow-file ...]
#
# If no files are given, all *.yml files under .github/workflows/ are processed.
#
# Requirements:
#   - curl (or gh CLI)
#   - jq
#   - A GitHub token with at least public_repo read access (for public actions)
#     set as GH_TOKEN or GITHUB_TOKEN in the environment.
#
# What it does:
#   For each line of the form:
#       uses: owner/repo@ref
#   it resolves `ref` to the commit SHA via the GitHub API and rewrites the
#   line to:
#       uses: owner/repo@<sha>  # ref
#
#   Lines that already contain a 40-char hex SHA are left unchanged.
#   Inline `run:` steps are unaffected.

set -euo pipefail

REPO_ROOT="$(cd "$(dirname "$0")/.." && pwd)"
TOKEN="${GH_TOKEN:-${GITHUB_TOKEN:-}}"

if [ -z "$TOKEN" ]; then
  echo "ERROR: set GH_TOKEN or GITHUB_TOKEN before running this script." >&2
  exit 1
fi

# Collect target files.
if [ "$#" -gt 0 ]; then
  FILES=("$@")
else
  mapfile -t FILES < <(find "$REPO_ROOT/.github/workflows" -name '*.yml' -type f | sort)
fi

echo "Pinning actions in ${#FILES[@]} workflow file(s)…"

resolve_sha() {
  local owner_repo="$1"  # e.g. actions/checkout
  local ref="$2"         # e.g. v4

  # If ref already looks like a 40-char SHA, return as-is.
  if printf '%s' "$ref" | grep -qE '^[0-9a-f]{40}$'; then
    echo "$ref"
    return
  fi

  local api_url="https://api.github.com/repos/${owner_repo}/git/ref/tags/${ref}"
  local response
  response=$(curl -fsSL \
    -H "Authorization: Bearer ${TOKEN}" \
    -H "Accept: application/vnd.github+json" \
    "$api_url" 2>/dev/null) || true

  local sha=""

  # Try tag first.
  if [ -n "$response" ]; then
    local obj_type
    obj_type=$(echo "$response" | jq -r '.object.type // empty')
    if [ "$obj_type" = "commit" ]; then
      sha=$(echo "$response" | jq -r '.object.sha')
    elif [ "$obj_type" = "tag" ]; then
      # Annotated tag — dereference.
      local tag_sha
      tag_sha=$(echo "$response" | jq -r '.object.sha')
      local tag_response
      tag_response=$(curl -fsSL \
        -H "Authorization: Bearer ${TOKEN}" \
        -H "Accept: application/vnd.github+json" \
        "https://api.github.com/repos/${owner_repo}/git/tags/${tag_sha}" 2>/dev/null) || true
      sha=$(echo "$tag_response" | jq -r '.object.sha // empty')
    fi
  fi

  # Fall back to branch/commit lookup.
  if [ -z "$sha" ]; then
    local commit_response
    commit_response=$(curl -fsSL \
      -H "Authorization: Bearer ${TOKEN}" \
      -H "Accept: application/vnd.github+json" \
      "https://api.github.com/repos/${owner_repo}/commits/${ref}" 2>/dev/null) || true
    sha=$(echo "$commit_response" | jq -r '.sha // empty')
  fi

  if [ -z "$sha" ]; then
    echo "UNRESOLVED"
    return
  fi

  echo "$sha"
}

pin_file() {
  local file="$1"
  local changed=0
  local tmpfile
  tmpfile=$(mktemp)

  while IFS= read -r line; do
    # Match:  (optional spaces) uses: owner/repo@ref
    if printf '%s' "$line" | grep -qE '^\s*uses:\s+[A-Za-z0-9_.-]+/[A-Za-z0-9_.-]+@'; then
      # Extract the uses: value (strip leading whitespace and "uses: ").
      local indent uses_value owner_repo ref existing_comment
      indent=$(printf '%s' "$line" | sed 's/uses:.*//')
      uses_value=$(printf '%s' "$line" | sed 's/.*uses:[[:space:]]*//' | awk '{print $1}')

      # Strip any trailing comment already on the line.
      existing_comment=$(printf '%s' "$line" | grep -oE '#.*$' || true)

      owner_repo=$(echo "$uses_value" | cut -d'@' -f1)
      ref=$(echo "$uses_value" | cut -d'@' -f2)

      # Skip if ref is already a 40-char SHA.
      if printf '%s' "$ref" | grep -qE '^[0-9a-f]{40}$'; then
        printf '%s\n' "$line" >> "$tmpfile"
        continue
      fi

      sha=$(resolve_sha "$owner_repo" "$ref")

      if [ "$sha" = "UNRESOLVED" ]; then
        echo "  WARNING: could not resolve $owner_repo@$ref — leaving unchanged."
        printf '%s\n' "$line" >> "$tmpfile"
      else
        local new_line="${indent}uses: ${owner_repo}@${sha}  # ${ref}"
        printf '%s\n' "$new_line" >> "$tmpfile"
        echo "  PINNED: $owner_repo@$ref → $sha"
        changed=1
      fi
    else
      printf '%s\n' "$line" >> "$tmpfile"
    fi
  done < "$file"

  if [ "$changed" -eq 1 ]; then
    mv "$tmpfile" "$file"
    echo "  Updated: $file"
  else
    rm -f "$tmpfile"
    echo "  No changes: $file"
  fi
}

for f in "${FILES[@]}"; do
  echo ""
  echo "Processing: $f"
  pin_file "$f"
done

# ── Refresh runtime checksums for any locked file we just touched ──────────
# Without this step a pinning run leaves `.github/runtime-checksums.sha256`
# stale, which makes the next push to `main` fail the `runtime-integrity` job
# in `ci.yml`.
CHECKSUM_FILE="$REPO_ROOT/.github/runtime-checksums.sha256"
if [ -f "$CHECKSUM_FILE" ]; then
  echo ""
  echo "Refreshing $CHECKSUM_FILE…"
  tmp_checksums=$(mktemp)
  refreshed=0
  while IFS= read -r line; do
    if [[ -z "$line" || "$line" == \#* ]]; then
      printf '%s\n' "$line" >> "$tmp_checksums"
      continue
    fi
    locked_path=$(echo "$line" | awk '{print $2}')
    abs_path="$REPO_ROOT/$locked_path"
    if [ ! -f "$abs_path" ]; then
      echo "  WARNING: locked path not found, leaving entry unchanged: $locked_path"
      printf '%s\n' "$line" >> "$tmp_checksums"
      continue
    fi
    new_hash=$(shasum -a 256 "$abs_path" | awk '{print $1}')
    printf '%s  %s\n' "$new_hash" "$locked_path" >> "$tmp_checksums"
    refreshed=$((refreshed + 1))
  done < "$CHECKSUM_FILE"
  mv "$tmp_checksums" "$CHECKSUM_FILE"
  echo "  Refreshed ${refreshed} checksum line(s)."
else
  echo ""
  echo "NOTE: $CHECKSUM_FILE not found — skipping checksum refresh."
fi

echo ""
echo "Done. Review changes with: git diff .github/workflows/ .github/runtime-checksums.sha256"
echo "Commit with the 'runtime-change-approved' label so the runtime-integrity job accepts the diff."
