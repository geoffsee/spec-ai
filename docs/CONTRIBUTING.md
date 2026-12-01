# Contributing to spec-ai

Thank you for contributing to spec-ai! This guide will help you set up your development environment and understand the project's requirements.

## Development Setup

### Initial Setup

When you first clone the repository, run:

```bash
cargo build
```

This will automatically install git hooks via the `dev-bootstrap` crate. The hooks enforce code quality and prevent common mistakes.

If you need to manually install hooks, run:

```bash
./scripts/setup-hooks.sh
```

### Git Hooks

The project uses git hooks to maintain code quality:

**Pre-commit hook:**
- Verifies Cargo.lock is in sync with Cargo.toml files
- Runs `cargo fmt --check` to ensure code is formatted
- Runs `cargo clippy` to catch common mistakes

**Pre-push hook:**
- Runs `cargo test --workspace` to ensure all tests pass

## Cargo.lock Sync Requirement

**Important:** If you modify any `Cargo.toml` file (dependencies, features, versions), you **must** include the updated `Cargo.lock` in your commit.

### Why This Matters

The release pipeline creates tags automatically, and smoke tests run with `--locked` to verify that the committed `Cargo.lock` exactly matches the `Cargo.toml` files. If `Cargo.lock` is out of sync, the release will fail.

### How to Fix Cargo.lock Sync Issues

If the pre-commit hook fails with a Cargo.lock sync error:

1. Run `cargo check --workspace` to update Cargo.lock
2. Run `git add Cargo.lock` to stage the changes
3. Retry your commit

The pre-commit hook will automatically detect if `Cargo.lock` needs updating and prevent you from committing without it.

## Code Quality

### Formatting

All code must be formatted with `cargo fmt`:

```bash
cargo fmt --all
```

### Linting

Fix all clippy warnings before committing:

```bash
cargo clippy --workspace --all-targets --fix --allow-dirty
```

### Testing

Run the full test suite before pushing:

```bash
cargo test --workspace
```

## Commit Messages

This project uses [Conventional Commits](https://www.conventionalcommits.org/) for automatic version bumping and changelog generation:

- `fix: <description>` — Bug fixes (patch version bump)
- `feat: <description>` — New features (minor version bump)
- `feat!: <description>` — Breaking changes (major version bump)
- `chore: <description>` — Maintenance (no version bump)
- `docs: <description>` — Documentation (no version bump)
- `test: <description>` — Tests (no version bump)
- `ci: <description>` — CI/CD changes (no version bump)

When in doubt, use `fix:` rather than inventing new prefixes.

## Pull Requests

- Keep PRs focused on a single concern
- Include tests for new features or bug fixes
- Update documentation if you change user-facing behavior
- Ensure CI passes before requesting review

## Questions?

If you run into issues, check the existing documentation in the `docs/` directory or open an issue.
