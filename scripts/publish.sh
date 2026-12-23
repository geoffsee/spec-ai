#!/usr/bin/env bash
#
# Publish spec-ai to crates.io as a single bundled crate.
#
# The workspace contains 11 publishable crates that internally depend on each
# other. Publishing them one-by-one is fragile (index-update waits, version
# lockstep, partial-failure recovery). Instead we stage the entire workspace
# into a single `spec-ai` crate at publish/spec-ai/ via stage-crates-io.sh and
# publish that one package.
#
# Usage:
#   scripts/publish.sh            # stage, then publish
#   scripts/publish.sh --dry-run  # stage, then `cargo publish --dry-run`
#   scripts/publish.sh --stage-only  # just regenerate publish/spec-ai/

set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
STAGE="$ROOT/publish/spec-ai"

DRY_RUN=false
STAGE_ONLY=false
case "${1:-}" in
    --dry-run) DRY_RUN=true ;;
    --stage-only) STAGE_ONLY=true ;;
    "") ;;
    *) echo "unknown argument: $1" >&2; exit 2 ;;
esac

"$ROOT/scripts/stage-crates-io.sh"

if $STAGE_ONLY; then
    exit 0
fi

VERSION="$(awk -F '"' '/^version = / { print $2; exit }' "$STAGE/Cargo.toml")"
echo "Staged spec-ai@$VERSION"

# Skip if this version is already on crates.io.
is_published() {
    local crate="$1"
    local status
    status=$(curl -s -o /dev/null -w "%{http_code}" "https://crates.io/api/v1/crates/$crate/$VERSION")
    [[ "$status" == "200" ]]
}

# Publish the proc-macro helper crate first (proc-macro crates cannot be inlined
# into the single-crate spec-ai bundle).
if ! is_published "spec-ai-otel-macros"; then
    if $DRY_RUN; then
        cargo publish --manifest-path "$ROOT/crates/spec-ai-otel-macros/Cargo.toml" --dry-run --allow-dirty
    else
        cargo publish --manifest-path "$ROOT/crates/spec-ai-otel-macros/Cargo.toml" --no-verify
        echo "Published spec-ai-otel-macros@$VERSION"
    fi
fi

if is_published "spec-ai"; then
    echo "spec-ai@$VERSION is already on crates.io; nothing to do."
    exit 0
fi

if $DRY_RUN; then
    cargo publish --manifest-path "$STAGE/Cargo.toml" --dry-run --allow-dirty
    exit 0
fi

cargo publish --manifest-path "$STAGE/Cargo.toml" --no-verify
echo "Published spec-ai@$VERSION"
