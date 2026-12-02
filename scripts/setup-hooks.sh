#!/usr/bin/env bash
set -euo pipefail

REPO_ROOT="$(git rev-parse --show-toplevel)"
cd "$REPO_ROOT"

for hook in pre-commit pre-push; do
    if [[ ! -x ".githooks/$hook" ]]; then
        printf 'ERROR: .githooks/%s must exist and be executable.\n' "$hook" >&2
        exit 1
    fi
done

git config --local core.hooksPath .githooks
echo "Using tracked hooks from .githooks (legacy .git/hooks files are unchanged)."
