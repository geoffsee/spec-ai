#!/usr/bin/env bash
set -euo pipefail

REPO_ROOT="$(git rev-parse --show-toplevel)"
HOOK_DIR="$REPO_ROOT/.git/hooks"

echo "Installing pre-commit hook..."

cat > "$HOOK_DIR/pre-commit" << 'HOOK'
#!/usr/bin/env bash
set -euo pipefail

REPO_ROOT="$(git rev-parse --show-toplevel)"

echo "==>Checking Cargo.lock Integrity"
# Run cargo check to ensure Cargo.lock is up-to-date with Cargo.toml files
cargo check --workspace --quiet 2>/dev/null || true

# Check Cargo.lock for unstaged changes
if ! git diff --exit-code --quiet Cargo.lock 2>/dev/null; then
    # Cargo.lock has unstaged changes - check if it's staged
    if ! git diff --cached --exit-code --quiet Cargo.lock 2>/dev/null; then
        # Cargo.lock has both staged and unstaged changes
        echo ""
        echo "ERROR: Cargo.lock has unstaged changes after running 'cargo check'."
        echo ""
        echo "This means your Cargo.toml files changed in a way that requires"
        echo "updating Cargo.lock, but the updated Cargo.lock is not fully staged."
        echo ""
        echo "To fix this:"
        echo "  1. Run: cargo check --workspace"
        echo "  2. Run: git add Cargo.lock"
        echo "  3. Retry your commit"
        echo ""
        echo "This check prevents releases from having out-of-sync Cargo.lock files."
        exit 1
    else
        # Cargo.lock has only unstaged changes (not staged at all)
        echo ""
        echo "ERROR: Cargo.lock is out of sync and not staged."
        echo ""
        echo "Your Cargo.toml files have changed in a way that requires updating"
        echo "Cargo.lock, but Cargo.lock is not included in this commit."
        echo ""
        echo "To fix this:"
        echo "  1. Run: cargo check --workspace"
        echo "  2. Run: git add Cargo.lock"
        echo "  3. Retry your commit"
        echo ""
        echo "This check prevents releases from having out-of-sync Cargo.lock files."
        exit 1
    fi
fi

echo "==> Running cargo fmt --check (all crates)..."
if ! cargo fmt --all -- --check; then
    echo ""
    echo "Formatting errors found. Run 'cargo fmt --all' to fix."
    exit 1
fi

echo "==> Running cargo clippy (all crates)..."
if ! cargo clippy --workspace --all-targets -- -D warnings; then
    echo ""
    echo "Clippy warnings found. Fix them before committing."
    exit 1
fi

echo "==> All checks passed."
HOOK

chmod +x "$HOOK_DIR/pre-commit"
echo "Pre-commit hook installed at $HOOK_DIR/pre-commit"

echo "Installing pre-push hook..."

cat > "$HOOK_DIR/pre-push" << 'HOOK'
#!/usr/bin/env bash
set -euo pipefail

echo "==> Running cargo test (all crates)..."
if ! cargo test --workspace; then
    echo ""
    echo "Tests failed. Fix them before pushing."
    exit 1
fi

echo "==> All tests passed."
HOOK

chmod +x "$HOOK_DIR/pre-push"
echo "Pre-push hook installed at $HOOK_DIR/pre-push"