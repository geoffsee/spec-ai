//! Rendering of tracked file changes and repository changes for `/diff`,
//! `/undo list`, and `/review`.

use super::FileService;
use crate::persistence::checkpoints::FileCheckpoint;
use anyhow::{Context, Result, bail};
use similar::TextDiff;
use std::path::Path;

/// Upper bound on the text any one of these views returns.
const MAX_OUTPUT_BYTES: usize = 200_000;
const MAX_UNTRACKED_FILES: usize = 50;
/// Upper bound on file content inlined into a review prompt.
const MAX_REVIEW_FILE_BYTES: usize = 64 * 1024;

fn display_path(path: &str, root: &Path) -> String {
    Path::new(path)
        .strip_prefix(root)
        .map(|p| p.display().to_string())
        .unwrap_or_else(|_| path.to_string())
}

fn local_time(ms: i64) -> String {
    chrono::DateTime::from_timestamp_millis(ms)
        .map(|t| {
            t.with_timezone(&chrono::Local)
                .format("%Y-%m-%d %H:%M:%S")
                .to_string()
        })
        .unwrap_or_default()
}

fn short_id(id: &str) -> &str {
    id.get(..8).unwrap_or(id)
}

/// Cut `text` to `limit` bytes on a character boundary, saying how much was dropped.
pub fn truncate(mut text: String, limit: usize) -> String {
    if text.len() <= limit {
        return text;
    }
    let mut cut = limit;
    while !text.is_char_boundary(cut) {
        cut -= 1;
    }
    let dropped = text.len() - cut;
    text.truncate(cut);
    text.push_str(&format!("\n... (output truncated; {dropped} more bytes)\n"));
    text
}

/// Unified diff of one file between two states; `None` means "did not exist".
pub fn unified_diff(before: Option<&[u8]>, after: Option<&[u8]>, path: &str) -> String {
    let old_label = if before.is_some() {
        format!("a/{path}")
    } else {
        "/dev/null".to_string()
    };
    let new_label = if after.is_some() {
        format!("b/{path}")
    } else {
        "/dev/null".to_string()
    };
    let (old, new) = (before.unwrap_or_default(), after.unwrap_or_default());
    match (std::str::from_utf8(old), std::str::from_utf8(new)) {
        (Ok(old), Ok(new)) => {
            let diff = TextDiff::from_lines(old, new)
                .unified_diff()
                .context_radius(3)
                .header(&old_label, &new_label)
                .to_string();
            if diff.is_empty() {
                format!("(no content change in {path})\n")
            } else {
                diff
            }
        },
        _ => format!(
            "Binary file {path} changed ({} -> {} bytes)\n",
            old.len(),
            new.len()
        ),
    }
}

pub fn render_checkpoint_list(checkpoints: &[FileCheckpoint], root: &Path) -> String {
    if checkpoints.is_empty() {
        return "No file checkpoints in this session. One is recorded for each agent turn that changes files with file_write or file_edit.".to_string();
    }
    let mut out = String::from("File checkpoints in this session (oldest first):\n");
    for cp in checkpoints {
        out.push_str(&format!(
            "#{}  {}  run {}  {} file(s){}\n",
            cp.seq,
            local_time(cp.created_at_ms),
            short_id(&cp.run_id),
            cp.entries.len(),
            if cp.undone_at_ms.is_some() {
                "  [undone]"
            } else {
                ""
            }
        ));
        for entry in &cp.entries {
            out.push_str(&format!(
                "    {} {}\n",
                if entry.created() {
                    "created "
                } else {
                    "modified"
                },
                display_path(&entry.path, root)
            ));
        }
    }
    out.push_str("/undo reverts the latest checkpoint that is not undone; /undo <number> reverts a specific one.");
    out
}

pub fn render_tracked_diff(checkpoints: &[FileCheckpoint], root: &Path) -> String {
    if checkpoints.is_empty() {
        return "No changes from the built-in file tools in this session.\n".to_string();
    }
    let mut out = String::new();
    for cp in checkpoints {
        out.push_str(&format!(
            "--- Checkpoint #{} ({}, run {}){}\n",
            cp.seq,
            local_time(cp.created_at_ms),
            short_id(&cp.run_id),
            if cp.undone_at_ms.is_some() {
                " [undone]"
            } else {
                ""
            }
        ));
        for entry in &cp.entries {
            let path = display_path(&entry.path, root);
            let before = entry
                .before_hash
                .as_ref()
                .and(entry.before_content.as_deref());
            out.push_str(&unified_diff(before, entry.after_content.as_deref(), &path));
        }
    }
    truncate(out, MAX_OUTPUT_BYTES)
}

struct GitOutput {
    success: bool,
    code: Option<i32>,
    stdout: String,
    stderr: String,
}

const LOCAL_GIT_ENV_VARS: &[&str] = &[
    "GIT_ALTERNATE_OBJECT_DIRECTORIES",
    "GIT_COMMON_DIR",
    "GIT_DIR",
    "GIT_GRAFT_FILE",
    "GIT_IMPLICIT_WORK_TREE",
    "GIT_INDEX_FILE",
    "GIT_NO_REPLACE_OBJECTS",
    "GIT_OBJECT_DIRECTORY",
    "GIT_PREFIX",
    "GIT_REPLACE_REF_BASE",
    "GIT_SHALLOW_FILE",
    "GIT_WORK_TREE",
];

async fn git(root: &Path, args: &[&str]) -> Result<GitOutput> {
    let mut cmd = tokio::process::Command::new("git");
    for var in LOCAL_GIT_ENV_VARS {
        cmd.env_remove(var);
    }
    let output = cmd
        .arg("-C")
        .arg(root)
        .arg("--no-pager")
        .args(args)
        // Read-only views must not take the index lock or refresh it.
        .env("GIT_OPTIONAL_LOCKS", "0")
        .stdin(std::process::Stdio::null())
        .output()
        .await
        .context("running git")?;
    Ok(GitOutput {
        success: output.status.success(),
        code: output.status.code(),
        stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
    })
}

/// Staged, unstaged, and untracked changes in the repository at `root`,
/// optionally limited to `pathspec`. Nothing is staged or modified.
pub async fn repository_changes(root: &Path, pathspec: Option<&str>) -> String {
    match git(root, &["rev-parse", "--is-inside-work-tree"]).await {
        Err(_) => return "git is not available, so repository changes cannot be shown.\n".into(),
        Ok(out) if !out.success => {
            return "The project is not a git repository, so only tracked changes are shown.\n"
                .into();
        },
        Ok(_) => {},
    }
    let with_pathspec = |base: &[&'static str]| {
        let mut args: Vec<String> = base.iter().map(|s| s.to_string()).collect();
        if let Some(p) = pathspec {
            args.push("--".into());
            args.push(p.to_string());
        }
        args
    };
    let run = |args: Vec<String>| async move {
        let refs: Vec<&str> = args.iter().map(String::as_str).collect();
        git(root, &refs).await
    };

    let mut out = String::new();
    let staged = run(with_pathspec(&[
        "diff",
        "--cached",
        "--no-color",
        "--no-ext-diff",
    ]))
    .await;
    let unstaged = run(with_pathspec(&["diff", "--no-color", "--no-ext-diff"])).await;
    for (title, result) in [("Staged changes", staged), ("Unstaged changes", unstaged)] {
        match result {
            Ok(o) if o.success && !o.stdout.is_empty() => {
                out.push_str(&format!("### {title}\n{}", o.stdout));
            },
            Ok(o) if !o.success => {
                out.push_str(&format!(
                    "### {title}\n(git diff failed: {})\n",
                    o.stderr.trim()
                ));
            },
            _ => {},
        }
    }

    let status = run(with_pathspec(&[
        "status",
        "--porcelain=v1",
        "-z",
        "--untracked-files=all",
    ]))
    .await;
    if let Ok(status) = status.as_ref().map(|s| &s.stdout) {
        let untracked: Vec<&str> = status
            .split('\0')
            .filter_map(|entry| entry.strip_prefix("?? "))
            .collect();
        if !untracked.is_empty() {
            out.push_str("### Untracked files\n");
            for file in untracked.iter().take(MAX_UNTRACKED_FILES) {
                // Exit code 1 means "differences found" for --no-index.
                match git(
                    root,
                    &[
                        "diff",
                        "--no-index",
                        "--no-color",
                        "--no-ext-diff",
                        "--",
                        "/dev/null",
                        file,
                    ],
                )
                .await
                {
                    Ok(o) if o.code == Some(1) || o.success => out.push_str(&o.stdout),
                    _ => out.push_str(&format!("(could not diff untracked file {file})\n")),
                }
            }
            if untracked.len() > MAX_UNTRACKED_FILES {
                out.push_str(&format!(
                    "... and {} more untracked file(s)\n",
                    untracked.len() - MAX_UNTRACKED_FILES
                ));
            }
        }
    }
    if out.is_empty() {
        out.push_str("Working tree clean: no staged, unstaged, or untracked changes.\n");
    }
    truncate(out, MAX_OUTPUT_BYTES)
}

/// `git diff <range>`, or `None` when git does not accept `range` as a revision.
pub async fn revision_diff(root: &Path, range: &str) -> Result<Option<String>> {
    if range.starts_with('-') {
        bail!("'{range}' is not a revision range");
    }
    // The trailing "--" makes git treat `range` as a revision, never a path.
    let out = git(root, &["diff", "--no-color", "--no-ext-diff", range, "--"]).await?;
    Ok(out.success.then(|| truncate(out.stdout, MAX_OUTPUT_BYTES)))
}

/// What `/review` sends to the reviewing agent: a description of the target
/// and the change context. An empty context means there is nothing to review.
pub async fn review_context(
    service: &FileService,
    session_id: &str,
    root: &Path,
    target: Option<&str>,
) -> Result<(String, String)> {
    let target = target.map(str::trim).filter(|t| !t.is_empty());
    let Some(target) = target else {
        let in_git = git(root, &["rev-parse", "--is-inside-work-tree"])
            .await
            .is_ok_and(|o| o.success);
        let context = if in_git {
            let changes = repository_changes(root, None).await;
            if changes.starts_with("Working tree clean") {
                String::new()
            } else {
                changes
            }
        } else {
            let active: Vec<_> = service
                .checkpoints(session_id)
                .unwrap_or_default()
                .into_iter()
                .filter(|c| c.undone_at_ms.is_none())
                .collect();
            if active.is_empty() {
                String::new()
            } else {
                render_tracked_diff(&active, root)
            }
        };
        return Ok(("the current uncommitted changes".to_string(), context));
    };

    let candidate = if Path::new(target).is_absolute() {
        Path::new(target).to_path_buf()
    } else {
        root.join(target)
    };
    if candidate.exists() {
        let rel = display_path(&candidate.to_string_lossy(), root);
        let mut context = String::new();
        if candidate.is_file() {
            let bytes = std::fs::read(&candidate)
                .with_context(|| format!("reading {}", candidate.display()))?;
            match String::from_utf8(bytes) {
                Ok(text) => context.push_str(&format!(
                    "### Content of {rel}\n{}\n",
                    truncate(text, MAX_REVIEW_FILE_BYTES)
                )),
                Err(_) => context.push_str(&format!("{rel} is a binary file.\n")),
            }
        } else {
            context.push_str(&format!(
                "{rel} is a directory; inspect its files with the read-only tools.\n"
            ));
        }
        let changes = repository_changes(root, Some(&rel)).await;
        context.push_str("### Pending changes for this path\n");
        context.push_str(&changes);
        return Ok((format!("the path {rel}"), context));
    }

    match revision_diff(root, target).await? {
        Some(diff) if diff.trim().is_empty() => {
            Ok((format!("the revision range {target}"), String::new()))
        },
        Some(diff) => Ok((format!("the revision range {target}"), diff)),
        None => bail!(
            "'{target}' is neither a path in the project nor a git revision range (for example HEAD~1..HEAD)"
        ),
    }
}
