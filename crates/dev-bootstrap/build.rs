use std::env;
use std::path::{Path, PathBuf};
use std::process::Command;

fn find_repo_root(start: &Path) -> Option<PathBuf> {
    let mut dir = Some(start);
    while let Some(d) = dir {
        if d.join(".git").exists() {
            return Some(d.to_path_buf());
        }
        dir = d.parent();
    }
    None
}

fn main() {
    // Prefer running only in local developer checkouts. However, allow opting-in on CI
    // (e.g., for automation like Claude that commits code in CI) via env or author name.
    let is_ci = env::var_os("CI").is_some();
    let enforce_in_ci = env::var_os("ENFORCE_GIT_HOOKS_IN_CI").is_some()
        || env::var("GIT_AUTHOR_NAME")
            .map(|v| v.contains("Claude"))
            .unwrap_or(false)
        || env::var("GIT_COMMITTER_NAME")
            .map(|v| v.contains("Claude"))
            .unwrap_or(false);

    if is_ci && !enforce_in_ci {
        println!(
            "cargo:warning=dev-bootstrap: CI detected; skipping hook installation (set ENFORCE_GIT_HOOKS_IN_CI=1 to enable, or run scripts/setup-hooks.sh explicitly)."
        );
        return;
    }

    let manifest_dir = PathBuf::from(env::var("CARGO_MANIFEST_DIR").unwrap());
    let Some(repo_root) = find_repo_root(&manifest_dir) else {
        // Not a git checkout — nothing to do.
        println!("cargo:warning=dev-bootstrap: not a git checkout; skipping hook installation");
        return;
    };

    let hook_dir = repo_root.join(".git").join("hooks");
    let pre_commit = hook_dir.join("pre-commit");
    let pre_push = hook_dir.join("pre-push");

    // Idempotency: if both hooks exist, nothing to do
    if pre_commit.exists() && pre_push.exists() {
        return;
    }

    let script = repo_root.join("scripts").join("setup-hooks.sh");
    if !script.exists() {
        println!(
            "cargo:warning=dev-bootstrap: setup script not found at {}; skipping",
            script.display()
        );
        return;
    }

    match Command::new("bash")
        .arg(&script)
        .current_dir(&repo_root)
        .status()
    {
        Ok(status) if status.success() => {
            println!("cargo:warning=dev-bootstrap: git hooks installed/updated");
        }
        Ok(status) => {
            println!(
                "cargo:warning=dev-bootstrap: setup-hooks.sh exited with status {:?}; hooks may not be installed",
                status.code()
            );
        }
        Err(err) => {
            println!("cargo:warning=dev-bootstrap: failed to run setup-hooks.sh: {err}; skipping");
        }
    }
}
