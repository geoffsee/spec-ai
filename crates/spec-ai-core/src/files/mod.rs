//! Session-scoped file access shared by the built-in file tools.
//!
//! The service enforces three rules for edits made through `file_write` and
//! `file_edit`:
//!
//! * an existing file is only replaced after the session has read it in full
//!   and the content on disk still matches that read;
//! * writes stay inside the project root, including through symlinks;
//! * replacements are atomic (same-directory temp file, fsync, rename).
//!
//! Each change made during an agent run is folded into a checkpoint in the
//! project database so `/undo` can revert it and `/diff` can show it.

pub mod diff;
#[cfg(test)]
mod tests;

use crate::persistence::Persistence;
use crate::persistence::checkpoints::{FileChange, FileCheckpoint};
use crate::tools::ToolExecutionContext;
use anyhow::{Context, Result, anyhow, bail};
use std::collections::HashMap;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex};

/// Largest content the file tools read or write in one call.
pub const MAX_FILE_BYTES: usize = 1_048_576;
/// Largest existing file whose prior content an append keeps for undo.
const MAX_CHECKPOINT_BYTES: u64 = 8 * 1_048_576;
/// Session key used when a tool runs without a session (direct registry use).
const DEFAULT_SESSION: &str = "default";

/// Content hashes observed by full reads, keyed by session and canonical path.
/// Process-wide so they survive agent rebuilds (model or agent switches).
static READS: LazyLock<Mutex<HashMap<(String, PathBuf), String>>> = LazyLock::new(Default::default);
/// One async lock per canonical path serializes writes in this process.
static PATH_LOCKS: LazyLock<Mutex<HashMap<PathBuf, Arc<tokio::sync::Mutex<()>>>>> =
    LazyLock::new(Default::default);

#[cfg(test)]
thread_local! {
    /// Makes the next atomic replacement fail after the temp file is written.
    pub(crate) static FAIL_BEFORE_RENAME: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

pub fn content_hash(bytes: &[u8]) -> String {
    blake3::hash(bytes).to_hex().to_string()
}

/// Who is asking: the session whose reads count, the run that owns the
/// checkpoint, and an optional root override (job workspaces).
#[derive(Debug, Clone, Default)]
pub struct FileScope {
    pub session_id: Option<String>,
    pub run_id: Option<String>,
    pub root: Option<PathBuf>,
}

impl FileScope {
    pub fn from_context(context: &ToolExecutionContext) -> Self {
        Self {
            session_id: context.session_id.clone(),
            run_id: context.run_id.clone(),
            root: context.file_root.clone(),
        }
    }

    pub fn session(&self) -> &str {
        self.session_id.as_deref().unwrap_or(DEFAULT_SESSION)
    }
}

pub struct WriteRequest<'a> {
    pub path: &'a str,
    pub bytes: &'a [u8],
    pub append: bool,
    pub create_dirs: bool,
}

#[derive(Debug)]
pub struct WriteOutcome {
    pub path: PathBuf,
    pub existed: bool,
    /// Set when the change happened but is not covered by `/undo`.
    pub checkpoint_warning: Option<String>,
}

pub struct EditRequest<'a> {
    pub path: &'a str,
    pub old_string: &'a str,
    pub new_string: &'a str,
    pub expected_replacements: Option<usize>,
    pub replace_all: bool,
}

#[derive(Debug)]
pub struct EditOutcome {
    pub path: PathBuf,
    pub replacements: usize,
    /// True when `old_string == new_string` and the text already matched in the file.
    pub no_op: bool,
    pub checkpoint_warning: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UndoOutcome {
    /// Nothing was changed; the text says why.
    Nothing(String),
    /// Files changed after the checkpoint; nothing was restored.
    Conflict {
        seq: i64,
        files: Vec<(PathBuf, &'static str)>,
    },
    Restored {
        seq: i64,
        restored: Vec<PathBuf>,
        removed: Vec<PathBuf>,
    },
}

impl std::fmt::Display for UndoOutcome {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            UndoOutcome::Nothing(text) => write!(f, "{text}"),
            UndoOutcome::Conflict { seq, files } => {
                writeln!(
                    f,
                    "Cannot undo checkpoint #{seq}: these files changed after it was recorded:"
                )?;
                for (path, why) in files {
                    writeln!(f, "  - {} ({why})", path.display())?;
                }
                write!(
                    f,
                    "Nothing was restored, so those edits are kept. Revert them yourself, then run /undo again."
                )
            },
            UndoOutcome::Restored {
                seq,
                restored,
                removed,
            } => {
                write!(f, "Undid checkpoint #{seq}.")?;
                for path in restored {
                    write!(f, "\n  restored {}", path.display())?;
                }
                for path in removed {
                    write!(
                        f,
                        "\n  removed  {} (created by the checkpoint)",
                        path.display()
                    )?;
                }
                Ok(())
            },
        }
    }
}

/// Shared by `file_read`, `file_write`, and `file_edit`.
#[derive(Clone, Default)]
pub struct FileService {
    root: Option<PathBuf>,
    persistence: Option<Persistence>,
}

impl FileService {
    /// `root` limits where writes may land; without one the current
    /// directory is used. Checkpoints are recorded only with `persistence`.
    pub fn new(root: Option<PathBuf>, persistence: Option<Persistence>) -> Self {
        Self { root, persistence }
    }

    /// Root and checkpoint storage taken from an opened project database.
    pub fn from_persistence(persistence: Option<&Persistence>) -> Self {
        Self::new(
            persistence.and_then(|p| p.project_root().map(Path::to_path_buf)),
            persistence.cloned(),
        )
    }

    /// Canonical root that writes in `scope` must stay inside.
    pub fn root_for(&self, scope: &FileScope) -> Result<PathBuf> {
        let root = match scope.root.clone().or_else(|| self.root.clone()) {
            Some(root) => root,
            None => std::env::current_dir().context("reading the current directory")?,
        };
        root.canonicalize()
            .with_context(|| format!("resolving project root {}", root.display()))
    }

    /// Remember the content a full read returned.
    pub fn record_full_read(&self, scope: &FileScope, path: &Path, bytes: &[u8]) {
        if let Ok(canonical) = path.canonicalize() {
            set_tracked(scope.session(), &canonical, content_hash(bytes));
        }
    }

    pub async fn write(&self, scope: &FileScope, req: WriteRequest<'_>) -> Result<WriteOutcome> {
        let root = self.root_for(scope)?;
        let target = resolve_write_target(req.path, &root)?;
        if fs::symlink_metadata(&target).is_ok_and(|m| m.is_dir()) {
            bail!("{} is a directory", target.display());
        }
        let parent = target
            .parent()
            .with_context(|| format!("{} has no parent directory", target.display()))?
            .to_path_buf();
        if !parent.exists() && !req.create_dirs {
            bail!(
                "Parent directory does not exist for {} (set create_dirs=true to create it)",
                target.display()
            );
        }

        let _guard = lock_path(&target).await;
        if !parent.exists() {
            fs::create_dir_all(&parent).with_context(|| {
                format!(
                    "Failed to create parent directories for {}",
                    target.display()
                )
            })?;
            // A directory swapped for a symlink while creating would redirect the write.
            if parent.canonicalize()? != parent {
                bail!(
                    "{} changed while its directories were being created",
                    target.display()
                );
            }
        }

        let session = scope.session();
        let existed = target.exists();
        let (before, after, warning): (Option<Vec<u8>>, Vec<u8>, Option<String>) = if req.append {
            let before = if existed && fs::metadata(&target)?.len() <= MAX_CHECKPOINT_BYTES {
                Some(fs::read(&target).with_context(|| format!("reading {}", target.display()))?)
            } else {
                None
            };
            let fresh = before.as_ref().is_some_and(|b| {
                tracked_hash(session, &target).as_deref() == Some(&content_hash(b))
            });
            append_bytes(&target, req.bytes)?;
            let mut after = before.clone().unwrap_or_default();
            after.extend_from_slice(req.bytes);
            if fresh || !existed {
                set_tracked(session, &target, content_hash(&after));
            }
            if existed && before.is_none() {
                let warning = Some(format!(
                    "{} is larger than {MAX_CHECKPOINT_BYTES} bytes, so this append is not covered by /undo",
                    target.display()
                ));
                return Ok(WriteOutcome {
                    path: target,
                    existed,
                    checkpoint_warning: warning,
                });
            }
            (before, after, None)
        } else {
            let before = if existed {
                Some(read_verified(session, &target, "overwrite")?)
            } else {
                None
            };
            atomic_write(&target, req.bytes, !existed)?;
            set_tracked(session, &target, content_hash(req.bytes));
            (before, req.bytes.to_vec(), None)
        };
        let warning = warning
            .or_else(|| self.checkpoint(scope, &target, "file_write", before.as_deref(), &after));
        Ok(WriteOutcome {
            path: target,
            existed,
            checkpoint_warning: warning,
        })
    }

    pub async fn edit(&self, scope: &FileScope, req: EditRequest<'_>) -> Result<EditOutcome> {
        if req.old_string.is_empty() {
            bail!("old_string must not be empty");
        }
        if req.expected_replacements == Some(0) {
            bail!("expected_replacements must be at least 1");
        }
        let root = self.root_for(scope)?;
        let target = resolve_write_target(req.path, &root)?;
        if !target.is_file() {
            bail!(
                "{} does not exist or is not a regular file; use file_write to create files",
                target.display()
            );
        }

        let _guard = lock_path(&target).await;
        let session = scope.session();
        let current = read_verified(session, &target, "edit")?;
        let text = String::from_utf8(current.clone()).map_err(|_| {
            anyhow!(
                "{} is not valid UTF-8 text; file_edit only edits text files",
                target.display()
            )
        })?;
        let count = text.matches(req.old_string).count();
        if count == 0 {
            bail!(
                "{}",
                format_old_string_mismatch_hint(&target, &text, req.old_string)
            );
        }
        if req.old_string == req.new_string {
            return Ok(EditOutcome {
                path: target,
                replacements: 0,
                no_op: true,
                checkpoint_warning: None,
            });
        }
        let expected = if req.replace_all {
            req.expected_replacements.unwrap_or(count)
        } else {
            req.expected_replacements.unwrap_or(1)
        };
        if count != expected {
            bail!(
                "old_string matched {count} times in {}, but {expected} replacement(s) were expected. Include more surrounding context to make the match unique, set expected_replacements to {count}, or set replace_all=true.",
                target.display()
            );
        }
        let updated = text.replace(req.old_string, req.new_string);
        if updated.len() > MAX_FILE_BYTES {
            bail!("Edited content would exceed the maximum allowed size of {MAX_FILE_BYTES} bytes");
        }
        atomic_write(&target, updated.as_bytes(), false)?;
        set_tracked(session, &target, content_hash(updated.as_bytes()));
        let warning = self.checkpoint(
            scope,
            &target,
            "file_edit",
            Some(&current),
            updated.as_bytes(),
        );
        Ok(EditOutcome {
            path: target,
            replacements: count,
            no_op: false,
            checkpoint_warning: warning,
        })
    }

    /// Validate and apply a batch of edits atomically per file (and across all
    /// files in the batch: if any file or hunk fails validation, no file is written).
    pub async fn edit_batch(
        &self,
        scope: &FileScope,
        edits: &[EditRequest<'_>],
    ) -> Result<Vec<EditOutcome>> {
        if edits.is_empty() {
            bail!("edits must not be empty");
        }

        let root = self.root_for(scope)?;

        // Resolve and group hunks by canonical target path while preserving
        // first-seen file order and each hunk's original index for diagnostics.
        struct IndexedHunk<'a> {
            index: usize,
            req: &'a EditRequest<'a>,
        }
        let mut file_indices: HashMap<PathBuf, usize> = HashMap::new();
        let mut grouped: Vec<(PathBuf, Vec<IndexedHunk<'_>>)> = Vec::new();

        for (index, req) in edits.iter().enumerate() {
            if req.old_string.is_empty() {
                bail!("edits[{index}]: old_string must not be empty");
            }
            if req.expected_replacements == Some(0) {
                bail!("edits[{index}]: expected_replacements must be at least 1");
            }
            let target =
                resolve_write_target(req.path, &root).with_context(|| format!("edits[{index}]"))?;
            if !target.is_file() {
                bail!(
                    "edits[{index}]: {} does not exist or is not a regular file; use file_write to create files",
                    target.display()
                );
            }
            if let Some(&group_idx) = file_indices.get(&target) {
                grouped[group_idx].1.push(IndexedHunk { index, req });
            } else {
                let group_idx = grouped.len();
                file_indices.insert(target.clone(), group_idx);
                grouped.push((target, vec![IndexedHunk { index, req }]));
            }
        }

        // Acquire per-path locks in sorted canonical order to avoid deadlocks.
        let mut lock_paths: Vec<PathBuf> = grouped.iter().map(|(p, _)| p.clone()).collect();
        lock_paths.sort();
        let mut guards = Vec::with_capacity(lock_paths.len());
        for path in &lock_paths {
            guards.push(lock_path(path).await);
        }

        let session = scope.session();

        struct PlannedSpan<'a> {
            start: usize,
            end: usize,
            hunk_index: usize,
            new_string: &'a str,
        }

        struct PreparedFile {
            target: PathBuf,
            before: Vec<u8>,
            after: String,
            replacements: usize,
            no_op: bool,
        }

        // Phase 1: Validate every file and every hunk before touching disk.
        let mut prepared = Vec::with_capacity(grouped.len());
        for (target, hunks) in &grouped {
            let current = read_verified(session, target, "edit")?;
            let text = String::from_utf8(current.clone()).map_err(|_| {
                anyhow!(
                    "{} is not valid UTF-8 text; file_edit only edits text files",
                    target.display()
                )
            })?;

            let mut planned_spans: Vec<PlannedSpan<'_>> = Vec::new();
            for hunk in hunks {
                let matches: Vec<(usize, usize)> = text
                    .match_indices(hunk.req.old_string)
                    .map(|(start, matched)| (start, start + matched.len()))
                    .collect();
                if matches.is_empty() {
                    bail!(
                        "edits[{}] failed: {}",
                        hunk.index,
                        format_old_string_mismatch_hint(target, &text, hunk.req.old_string)
                    );
                }
                if hunk.req.old_string == hunk.req.new_string {
                    continue;
                }
                let count = matches.len();
                let expected = if hunk.req.replace_all {
                    hunk.req.expected_replacements.unwrap_or(count)
                } else {
                    hunk.req.expected_replacements.unwrap_or(1)
                };
                if count != expected {
                    bail!(
                        "edits[{}] failed: old_string matched {count} times in {}, but {expected} replacement(s) were expected. Include more surrounding context to make the match unique, set expected_replacements to {count}, or set replace_all=true.",
                        hunk.index,
                        target.display()
                    );
                }
                for (start, end) in matches {
                    planned_spans.push(PlannedSpan {
                        start,
                        end,
                        hunk_index: hunk.index,
                        new_string: hunk.req.new_string,
                    });
                }
            }

            if planned_spans.is_empty() {
                prepared.push(PreparedFile {
                    target: target.clone(),
                    before: current,
                    after: text,
                    replacements: 0,
                    no_op: true,
                });
                continue;
            }

            planned_spans.sort_by_key(|span| (span.start, span.end, span.hunk_index));
            for pair in planned_spans.windows(2) {
                let prev = &pair[0];
                let curr = &pair[1];
                if curr.start < prev.end {
                    let prev_line = byte_offset_to_line(&text, prev.start);
                    let curr_line = byte_offset_to_line(&text, curr.start);
                    bail!(
                        "Overlapping edits in {}: edits[{}] (line {}) and edits[{}] (line {}) match overlapping ranges. Merge them into a single edit or narrow old_string.",
                        target.display(),
                        prev.hunk_index,
                        prev_line,
                        curr.hunk_index,
                        curr_line
                    );
                }
            }

            let mut updated = String::with_capacity(text.len());
            let mut cursor = 0usize;
            for span in &planned_spans {
                updated.push_str(&text[cursor..span.start]);
                updated.push_str(span.new_string);
                cursor = span.end;
            }
            updated.push_str(&text[cursor..]);

            if updated.len() > MAX_FILE_BYTES {
                bail!(
                    "Edited content for {} would exceed the maximum allowed size of {MAX_FILE_BYTES} bytes",
                    target.display()
                );
            }

            prepared.push(PreparedFile {
                target: target.clone(),
                before: current,
                after: updated,
                replacements: planned_spans.len(),
                no_op: false,
            });
        }

        // Phase 2: All files validated; write and checkpoint each modified file.
        let mut outcomes = Vec::with_capacity(prepared.len());
        for file in prepared {
            if file.no_op {
                outcomes.push(EditOutcome {
                    path: file.target,
                    replacements: 0,
                    no_op: true,
                    checkpoint_warning: None,
                });
                continue;
            }
            atomic_write(&file.target, file.after.as_bytes(), false)?;
            set_tracked(session, &file.target, content_hash(file.after.as_bytes()));
            let warning = self.checkpoint(
                scope,
                &file.target,
                "file_edit",
                Some(&file.before),
                file.after.as_bytes(),
            );
            outcomes.push(EditOutcome {
                path: file.target,
                replacements: file.replacements,
                no_op: false,
                checkpoint_warning: warning,
            });
        }

        drop(guards);
        Ok(outcomes)
    }

    /// Checkpoints of a session in creation order.
    pub fn checkpoints(&self, session_id: &str) -> Result<Vec<FileCheckpoint>> {
        self.storage()?.list_file_checkpoints(session_id)
    }

    /// Revert the latest not-yet-undone checkpoint, or the one named by
    /// `selector` (its number, run id, or a unique run id prefix).
    pub async fn undo(&self, session_id: &str, selector: Option<&str>) -> Result<UndoOutcome> {
        let storage = self.storage()?;
        let checkpoints = storage.list_file_checkpoints(session_id)?;
        let Some(checkpoint) = select_checkpoint(&checkpoints, selector)? else {
            return Ok(UndoOutcome::Nothing(
                "Nothing to undo: no file changes from the built-in file tools remain in this session."
                    .to_string(),
            ));
        };
        if checkpoint.undone_at_ms.is_some() {
            return Ok(UndoOutcome::Nothing(format!(
                "Checkpoint #{} was already undone.",
                checkpoint.seq
            )));
        }
        let root = self.root_for(&FileScope::default())?;

        let mut paths: Vec<PathBuf> = checkpoint
            .entries
            .iter()
            .map(|e| PathBuf::from(&e.path))
            .collect();
        paths.sort();
        let mut guards = Vec::with_capacity(paths.len());
        for path in &paths {
            guards.push(lock_path(path).await);
        }

        let mut conflicts = Vec::new();
        for entry in &checkpoint.entries {
            let path = PathBuf::from(&entry.path);
            if resolve_write_target(&entry.path, &root).ok().as_ref() != Some(&path) {
                conflicts.push((
                    path,
                    "now resolves outside the project or through a new link",
                ));
                continue;
            }
            match fs::read(&path) {
                Ok(bytes) if content_hash(&bytes) == entry.after_hash => {},
                Ok(_) => conflicts.push((path, "modified")),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                    conflicts.push((path, "deleted"))
                },
                Err(_) => conflicts.push((path, "unreadable")),
            }
        }
        if !conflicts.is_empty() {
            return Ok(UndoOutcome::Conflict {
                seq: checkpoint.seq,
                files: conflicts,
            });
        }

        let mut restored = Vec::new();
        let mut removed = Vec::new();
        for entry in checkpoint.entries.iter().rev() {
            let path = PathBuf::from(&entry.path);
            match &entry.before_content {
                Some(before) if entry.before_hash.is_some() => {
                    atomic_write(&path, before, false)?;
                    restored.push(path);
                },
                _ if entry.created() => {
                    fs::remove_file(&path)
                        .with_context(|| format!("removing {}", path.display()))?;
                    if let Some(parent) = path.parent() {
                        sync_dir(parent)?;
                    }
                    removed.push(path);
                },
                _ => bail!(
                    "checkpoint #{} has no saved content for {}",
                    checkpoint.seq,
                    path.display()
                ),
            }
        }
        storage.mark_file_checkpoint_undone(&checkpoint.checkpoint_id)?;
        drop(guards);
        restored.reverse();
        removed.reverse();
        Ok(UndoOutcome::Restored {
            seq: checkpoint.seq,
            restored,
            removed,
        })
    }

    fn storage(&self) -> Result<&Persistence> {
        self.persistence
            .as_ref()
            .context("file checkpoints need project storage, which is not available here")
    }

    fn checkpoint(
        &self,
        scope: &FileScope,
        path: &Path,
        tool: &str,
        before: Option<&[u8]>,
        after: &[u8],
    ) -> Option<String> {
        let (persistence, run_id) = (self.persistence.as_ref()?, scope.run_id.as_deref()?);
        let before_hash = before.map(content_hash);
        let path = path.to_string_lossy();
        let after_hash = content_hash(after);
        let change = FileChange {
            session_id: scope.session(),
            run_id,
            path: &path,
            tool,
            before: before_hash.as_deref().zip(before),
            after_hash: &after_hash,
            after_content: after,
        };
        persistence
            .record_file_change(&change)
            .err()
            .map(|e| format!("The change was written but could not be recorded for /undo: {e:#}"))
    }
}

fn select_checkpoint<'a>(
    checkpoints: &'a [FileCheckpoint],
    selector: Option<&str>,
) -> Result<Option<&'a FileCheckpoint>> {
    let Some(selector) = selector.map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok(checkpoints.iter().rev().find(|c| c.undone_at_ms.is_none()));
    };
    let number = selector.trim_start_matches('#');
    if let Ok(seq) = number.parse::<i64>() {
        return checkpoints
            .iter()
            .find(|c| c.seq == seq)
            .map(Some)
            .with_context(|| format!("No checkpoint #{seq} in this session (see /undo list)"));
    }
    let matches: Vec<_> = checkpoints
        .iter()
        .filter(|c| c.checkpoint_id == selector || c.checkpoint_id.starts_with(selector))
        .collect();
    match matches.as_slice() {
        [one] => Ok(Some(one)),
        [] => bail!("No checkpoint '{selector}' in this session (see /undo list)"),
        _ => bail!("'{selector}' matches several checkpoints; use its number from /undo list"),
    }
}

fn tracked_hash(session: &str, path: &Path) -> Option<String> {
    READS
        .lock()
        .unwrap()
        .get(&(session.to_string(), path.to_path_buf()))
        .cloned()
}

fn set_tracked(session: &str, path: &Path, hash: String) {
    READS
        .lock()
        .unwrap()
        .insert((session.to_string(), path.to_path_buf()), hash);
}

/// Current content of `path`, provided this session read it in full and it
/// has not changed since.
fn read_verified(session: &str, path: &Path, verb: &str) -> Result<Vec<u8>> {
    let Some(tracked) = tracked_hash(session, path) else {
        bail!(
            "Refusing to {verb} {}: it has not been read in this session. Call file_read on it first (the whole file, without head/tail/offset/limit), then retry.",
            path.display()
        );
    };
    let stale = || {
        anyhow!(
            "Refusing to {verb} {}: it changed on disk since this session last read it. Call file_read on it again, then reapply your change.",
            path.display()
        )
    };
    if fs::metadata(path)?.len() > MAX_CHECKPOINT_BYTES {
        return Err(stale());
    }
    let current = fs::read(path).with_context(|| format!("reading {}", path.display()))?;
    if content_hash(&current) != tracked {
        return Err(stale());
    }
    Ok(current)
}

async fn lock_path(path: &Path) -> tokio::sync::OwnedMutexGuard<()> {
    let lock = {
        let mut locks = PATH_LOCKS.lock().unwrap();
        locks.retain(|_, lock| Arc::strong_count(lock) > 1);
        locks.entry(path.to_path_buf()).or_default().clone()
    };
    lock.lock_owned().await
}

/// Lexically resolve `.` and `..` without touching the filesystem.
fn lexical_normalize(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {},
            Component::ParentDir => {
                out.pop();
            },
            other => out.push(other.as_os_str()),
        }
    }
    out
}

/// Resolve the path a write would land on, following symlinks in the parts
/// that exist, and require it to stay inside `root` (already canonical).
/// Nothing is created.
pub fn resolve_write_target(raw: &str, root: &Path) -> Result<PathBuf> {
    if raw.trim().is_empty() {
        bail!("A non-empty file path is required");
    }
    if raw.contains('\0') {
        bail!("File path contains a NUL byte");
    }
    let requested = Path::new(raw);
    let absolute = if requested.is_absolute() {
        requested.to_path_buf()
    } else {
        std::env::current_dir()
            .context("reading the current directory")?
            .join(requested)
    };

    // Longest prefix that exists (symlinks included, even dangling ones);
    // the remaining components do not exist yet and cannot be links.
    let mut existing = PathBuf::new();
    let mut missing = Vec::new();
    for component in absolute.components() {
        if missing.is_empty() {
            let candidate = existing.join(component.as_os_str());
            if fs::symlink_metadata(&candidate).is_ok() {
                existing = candidate;
                continue;
            }
        }
        missing.push(component);
    }
    let mut resolved = existing.canonicalize().with_context(|| {
        format!(
            "Cannot resolve {} (is it a broken symbolic link?)",
            existing.display()
        )
    })?;
    for component in missing {
        match component {
            Component::CurDir => {},
            Component::ParentDir => {
                resolved.pop();
            },
            other => resolved.push(other.as_os_str()),
        }
    }

    if resolved == root || !resolved.starts_with(root) {
        let lexical = lexical_normalize(&absolute);
        let lexical_inside = lexical.starts_with(root)
            || root
                .strip_prefix("/private")
                .is_ok_and(|alias| lexical.starts_with(Path::new("/").join(alias)));
        if lexical_inside && resolved != root {
            bail!(
                "Refusing to write {raw}: it follows a symbolic link to {}, outside the project root {}",
                resolved.display(),
                root.display()
            );
        }
        bail!(
            "Refusing to write {raw}: it resolves to {}, outside the project root {}. File tools only write inside the project.",
            resolved.display(),
            root.display()
        );
    }
    Ok(resolved)
}

/// Replace or create `path` with `bytes` atomically: write a temp file in the
/// same directory, fsync it, rename it over the destination, then fsync the
/// directory. The destination is never removed first, so a failure at any
/// step leaves the previous content in place.
pub(crate) fn atomic_write(path: &Path, bytes: &[u8], create_new: bool) -> Result<()> {
    let parent = path
        .parent()
        .with_context(|| format!("{} has no parent directory", path.display()))?;
    let existing_permissions = if create_new {
        None
    } else {
        Some(
            fs::metadata(path)
                .with_context(|| format!("reading permissions of {}", path.display()))?
                .permissions(),
        )
    };
    let mut builder = tempfile::Builder::new();
    builder.prefix(".spec-ai-write-").suffix(".tmp");
    #[cfg(unix)]
    if create_new {
        use std::os::unix::fs::PermissionsExt;
        // The process umask still applies, as it would for a plain create.
        builder.permissions(fs::Permissions::from_mode(0o666));
    }
    let mut tmp = builder.tempfile_in(parent).with_context(|| {
        format!(
            "Failed to create a temporary file next to {}",
            path.display()
        )
    })?;
    tmp.write_all(bytes)
        .with_context(|| format!("Failed to write temporary file for {}", path.display()))?;
    tmp.flush()
        .with_context(|| format!("Failed to flush temporary file for {}", path.display()))?;
    if let Some(permissions) = existing_permissions {
        tmp.as_file()
            .set_permissions(permissions)
            .with_context(|| format!("Failed to copy permissions of {}", path.display()))?;
    }
    tmp.as_file()
        .sync_all()
        .with_context(|| format!("Failed to sync temporary file for {}", path.display()))?;
    #[cfg(test)]
    if FAIL_BEFORE_RENAME.with(|flag| flag.replace(false)) {
        bail!("injected failure before replacing {}", path.display());
    }
    let persisted = if create_new {
        tmp.persist_noclobber(path)
    } else {
        tmp.persist(path)
    };
    persisted.map_err(|e| anyhow!("Failed to replace {}: {}", path.display(), e.error))?;
    sync_dir(parent)
}

fn append_bytes(path: &Path, bytes: &[u8]) -> Result<()> {
    let mut file = OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .with_context(|| format!("Failed to open {} for appending", path.display()))?;
    file.write_all(bytes)
        .with_context(|| format!("Failed to append to {}", path.display()))?;
    file.sync_all()
        .with_context(|| format!("Failed to sync {}", path.display()))?;
    if let Some(parent) = path.parent() {
        sync_dir(parent)?;
    }
    Ok(())
}

/// Make a rename or create in `dir` durable.
fn sync_dir(dir: &Path) -> Result<()> {
    #[cfg(unix)]
    {
        let result = fs::File::open(dir).and_then(|d| d.sync_all());
        match result {
            Ok(()) => {},
            // Some filesystems cannot fsync directories; that is not a data error.
            Err(e)
                if matches!(
                    e.kind(),
                    std::io::ErrorKind::InvalidInput | std::io::ErrorKind::Unsupported
                ) => {},
            Err(e) => {
                return Err(e)
                    .with_context(|| format!("Failed to sync directory {}", dir.display()));
            },
        }
    }
    #[cfg(not(unix))]
    let _ = dir;
    Ok(())
}

/// 1-based line number for a byte offset within `text`.
fn byte_offset_to_line(text: &str, offset: usize) -> usize {
    let clamped = offset.min(text.len());
    text.as_bytes()[..clamped]
        .iter()
        .filter(|&&b| b == b'\n')
        .count()
        + 1
}

/// Maximum characters shown per line in `file_edit` mismatch snippets.
const MAX_PREVIEW_LINE_CHARS: usize = 120;
/// Maximum lines shown in a single `file_edit` mismatch snippet window.
const MAX_SNIPPET_LINES: usize = 5;
/// Maximum total bytes for a formatted line-window snippet.
const MAX_SNIPPET_BYTES: usize = 800;
/// Maximum line length (in bytes) for character-bigram similarity scoring.
const MAX_BIGRAM_LINE_BYTES: usize = 256;

fn truncate_preview_line(line: &str, max_chars: usize, max_bytes: usize) -> String {
    let mut end_byte = 0;
    let mut truncated = false;
    for (char_count, (idx, ch)) in line.char_indices().enumerate() {
        let next_end = idx + ch.len_utf8();
        if char_count >= max_chars || next_end > max_bytes {
            truncated = true;
            break;
        }
        end_byte = next_end;
    }
    if truncated {
        format!("{}...", &line[..end_byte])
    } else {
        line.to_string()
    }
}

fn format_line_window(lines: &[&str], start_idx: usize, end_idx: usize) -> String {
    if lines.is_empty() || start_idx >= lines.len() {
        return String::new();
    }
    let mut snippet = String::new();
    let capped_end = end_idx.min(lines.len().saturating_sub(1));
    let display_end = capped_end.min(start_idx.saturating_add(MAX_SNIPPET_LINES - 1));
    let mut shown_end = start_idx;
    let mut shown_any = false;
    for (idx, line) in lines
        .iter()
        .enumerate()
        .take(display_end + 1)
        .skip(start_idx)
    {
        let prefix = format!("\n  L{}: ", idx + 1);
        let remaining_bytes = MAX_SNIPPET_BYTES.saturating_sub(snippet.len() + prefix.len());
        if shown_any && remaining_bytes < 16 {
            break;
        }
        let line_byte_cap = remaining_bytes.saturating_sub(3).max(16);
        let preview = truncate_preview_line(line, MAX_PREVIEW_LINE_CHARS, line_byte_cap);
        snippet.push_str(&prefix);
        snippet.push_str(&preview);
        shown_end = idx;
        shown_any = true;
    }
    if shown_any && capped_end > shown_end {
        snippet.push_str(&format!(
            "\n  ... ({} more line(s))",
            capped_end - shown_end
        ));
    }
    snippet
}

fn normalize_ws(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn line_tokens(s: &str) -> Vec<String> {
    s.split(|c: char| !c.is_alphanumeric() && c != '_')
        .filter(|tok| !tok.is_empty())
        .take(256)
        .map(str::to_ascii_lowercase)
        .collect()
}

fn token_similarity(a: &[String], b: &[String]) -> f64 {
    if a.is_empty() || b.is_empty() {
        return 0.0;
    }
    let matches = a.iter().filter(|tok| b.contains(tok)).count();
    let denom = a.len().max(b.len());
    let symmetric = matches as f64 / denom as f64;
    if matches >= 2 {
        let recall = matches as f64 / a.len() as f64;
        if recall >= 0.65 {
            return symmetric.max(0.55 * recall);
        }
    }
    symmetric
}

fn bigram_similarity(a: &str, b: &str) -> f64 {
    let mut a_bigrams: Vec<(char, char)> = a.chars().zip(a.chars().skip(1)).collect();
    let mut b_bigrams: Vec<(char, char)> = b.chars().zip(b.chars().skip(1)).collect();
    if a_bigrams.is_empty() || b_bigrams.is_empty() {
        return 0.0;
    }
    a_bigrams.sort_unstable();
    b_bigrams.sort_unstable();
    let (mut i, mut j, mut common) = (0, 0, 0usize);
    while i < a_bigrams.len() && j < b_bigrams.len() {
        match a_bigrams[i].cmp(&b_bigrams[j]) {
            std::cmp::Ordering::Equal => {
                common += 1;
                i += 1;
                j += 1;
            },
            std::cmp::Ordering::Less => i += 1,
            std::cmp::Ordering::Greater => j += 1,
        }
    }
    (2 * common) as f64 / (a_bigrams.len() + b_bigrams.len()) as f64
}

struct LineAnchor<'a> {
    trimmed: &'a str,
    normalized_ws: String,
    lower: String,
    tokens: Vec<String>,
}

impl<'a> LineAnchor<'a> {
    fn new(trimmed: &'a str) -> Self {
        Self {
            trimmed,
            normalized_ws: normalize_ws(trimmed),
            lower: trimmed.to_ascii_lowercase(),
            tokens: line_tokens(trimmed),
        }
    }
}

fn line_similarity(anchor: &LineAnchor<'_>, candidate_trimmed: &str) -> f64 {
    if candidate_trimmed == anchor.trimmed {
        return 1.0;
    }
    if normalize_ws(candidate_trimmed) == anchor.normalized_ws {
        return 0.95;
    }
    let candidate_lower = candidate_trimmed.to_ascii_lowercase();
    let min_len = anchor.lower.len().min(candidate_lower.len());
    if min_len >= 4
        && (candidate_lower.contains(&anchor.lower) || anchor.lower.contains(&candidate_lower))
    {
        return 0.85;
    }
    let tokens = line_tokens(candidate_trimmed);
    let mut score = token_similarity(&anchor.tokens, &tokens);
    if score < 0.5
        && anchor.lower.len() <= MAX_BIGRAM_LINE_BYTES
        && candidate_lower.len() <= MAX_BIGRAM_LINE_BYTES
    {
        score = score.max(bigram_similarity(&anchor.lower, &candidate_lower));
    }
    score
}

fn select_anchor_line<'a>(old_lines: &[&'a str]) -> Option<(usize, &'a str)> {
    let non_empty: Vec<(usize, &str)> = old_lines
        .iter()
        .enumerate()
        .map(|(idx, line)| (idx, line.trim()))
        .filter(|(_, trimmed)| !trimmed.is_empty())
        .collect();
    if non_empty.is_empty() {
        return None;
    }
    non_empty
        .iter()
        .copied()
        .find(|(_, line)| line_tokens(line).len() >= 2 || line.chars().count() >= 8)
        .or_else(|| {
            non_empty
                .iter()
                .copied()
                .max_by_key(|(_, line)| line.chars().count())
        })
}

fn refine_multiline_candidates(
    file_lines: &[&str],
    old_lines: &[&str],
    anchor_offset: usize,
    scored: &mut [(f64, usize)],
) {
    let sampled_old: Vec<(usize, LineAnchor<'_>)> = old_lines
        .iter()
        .enumerate()
        .map(|(offset, l)| (offset, l.trim()))
        .filter(|(_, t)| !t.is_empty())
        .take(5)
        .map(|(offset, t)| (offset, LineAnchor::new(t)))
        .collect();
    if sampled_old.is_empty() {
        return;
    }
    let top_k = scored.len().min(10);
    for (score, idx) in &mut scored[..top_k] {
        let block_start = idx.saturating_sub(anchor_offset);
        let sum: f64 = sampled_old
            .iter()
            .filter_map(|(offset, anchor)| {
                let cand = file_lines.get(block_start + offset)?.trim();
                (!cand.is_empty()).then(|| line_similarity(anchor, cand))
            })
            .sum();
        let block_score = sum / sampled_old.len() as f64;
        *score = 0.4 * *score + 0.6 * block_score;
    }
    scored[..top_k].sort_by(|a, b| {
        b.0.partial_cmp(&a.0)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| a.1.cmp(&b.1))
    });
}

fn format_old_string_mismatch_hint(path: &Path, text: &str, old_string: &str) -> String {
    let file_lines: Vec<&str> = text.lines().collect();
    let total_lines = file_lines.len();
    let mut msg = format!(
        "old_string was not found in {} (0 matches; file has {total_lines} line(s)).",
        path.display()
    );

    if file_lines.is_empty() {
        msg.push_str(" File is empty; use file_write to write initial content.");
        return msg;
    }

    // 1. Check CRLF vs LF mismatch.
    let norm_text = text.replace("\r\n", "\n");
    let norm_old = old_string.replace("\r\n", "\n");
    if let Some(byte_offset) = norm_text.find(&norm_old) {
        let start_line = norm_text[..byte_offset]
            .bytes()
            .filter(|&b| b == b'\n')
            .count();
        let old_line_count = norm_old.lines().count().max(1);
        let window_start = start_line.saturating_sub(1);
        let window_end = (start_line + old_line_count).min(file_lines.len().saturating_sub(1));
        msg.push_str(&format!(
            " Hint: text matches near line {} after normalizing CRLF/LF line endings:{}",
            start_line + 1,
            format_line_window(&file_lines, window_start, window_end)
        ));
        msg.push_str(
            "\nCopy the exact text from a fresh file_read, including whitespace and indentation.",
        );
        return msg;
    }

    // 2. Check trimmed-whitespace contiguous block match.
    let old_lines: Vec<&str> = old_string.lines().collect();
    if !old_lines.is_empty() && old_lines.len() <= file_lines.len() {
        let old_trimmed: Vec<String> = old_lines.iter().map(|l| normalize_ws(l)).collect();
        let mut ws_match: Option<usize> = None;
        for start in 0..=(file_lines.len() - old_lines.len()) {
            let matches_all = old_trimmed
                .iter()
                .enumerate()
                .all(|(offset, expected)| normalize_ws(file_lines[start + offset]) == *expected);
            if matches_all {
                ws_match = Some(start);
                break;
            }
        }
        if let Some(start) = ws_match {
            let end = start + old_lines.len() - 1;
            let range = if start == end {
                format!("line {}", start + 1)
            } else {
                format!("lines {}-{}", start + 1, end + 1)
            };
            let (window_start, window_end) = if old_lines.len() <= 3 {
                (
                    start.saturating_sub(1),
                    (end + 1).min(file_lines.len().saturating_sub(1)),
                )
            } else {
                (start, end)
            };
            msg.push_str(&format!(
                " Hint: trimmed-whitespace match found at {range} (indentation or spacing differs):{}",
                format_line_window(&file_lines, window_start, window_end)
            ));
            msg.push_str(
                "\nCopy the exact text from a fresh file_read, including whitespace and indentation.",
            );
            return msg;
        }
    }

    // 3. Find closest matching line(s) for the most informative anchor line.
    if let Some((anchor_offset, anchor_line)) = select_anchor_line(&old_lines) {
        let anchor = LineAnchor::new(anchor_line);
        let mut scored: Vec<(f64, usize)> = file_lines
            .iter()
            .enumerate()
            .filter_map(|(idx, line)| {
                let trimmed = line.trim();
                if trimmed.is_empty() {
                    return None;
                }
                let score = line_similarity(&anchor, trimmed);
                (score >= 0.35).then_some((score, idx))
            })
            .collect();
        scored.sort_by(|a, b| {
            b.0.partial_cmp(&a.0)
                .unwrap_or(std::cmp::Ordering::Equal)
                .then_with(|| a.1.cmp(&b.1))
        });

        // For multi-line old_string with multiple candidate hits, refine top candidates
        // using surrounding line agreement so repeated anchor lines pick the right block.
        if old_lines.len() > 1 && scored.len() > 1 {
            refine_multiline_candidates(&file_lines, &old_lines, anchor_offset, &mut scored);
        }

        if let Some(&(_, best_idx)) = scored.first() {
            let candidate_lines: Vec<String> = scored
                .iter()
                .take(3)
                .map(|(_, idx)| format!("L{}", idx + 1))
                .collect();
            let window_start = best_idx.saturating_sub(2);
            let window_end = (best_idx + 2).min(file_lines.len().saturating_sub(1));
            msg.push_str(&format!(
                " Closest match near line {} (candidates: {}):{}",
                best_idx + 1,
                candidate_lines.join(", "),
                format_line_window(&file_lines, window_start, window_end)
            ));
        }
    }

    msg.push_str(
        " Copy the exact text from a fresh file_read, including whitespace and indentation (or use file_write for large edits).",
    );
    msg
}
