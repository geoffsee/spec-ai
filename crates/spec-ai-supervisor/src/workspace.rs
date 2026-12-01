//! Per-job directories, explicit input staging, artifact manifests,
//! artifact application, and retention.
//!
//! Inputs are copied from the parent's *current* working tree (uncommitted
//! changes included) according to an explicit manifest. Nothing is copied
//! implicitly: `.git`, build outputs, and credential-like files inside a
//! staged directory are skipped, and naming one explicitly needs both the
//! `sensitive` flag and a human decision. Results are never copied back on
//! their own; see [`apply_artifact`].

use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::io::{self, Read, Write};
use std::path::{Component, Path, PathBuf};
use std::time::{Duration, SystemTime};
use thiserror::Error;

use crate::contract::{ArtifactChange, ArtifactEntry, ArtifactManifest, InputSpec, JobId};
use crate::output::create_private_file;

/// Size limits for staging and artifact collection.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkspaceLimits {
    /// Files staged per job.
    pub max_input_files: usize,
    /// Bytes staged per job.
    pub max_input_bytes: u64,
    /// Files listed in an artifact manifest.
    pub max_artifact_files: usize,
    /// Bytes listed in an artifact manifest.
    pub max_artifact_bytes: u64,
}

impl Default for WorkspaceLimits {
    fn default() -> Self {
        Self {
            max_input_files: 2_000,
            max_input_bytes: 64 * 1024 * 1024,
            max_artifact_files: 2_000,
            max_artifact_bytes: 64 * 1024 * 1024,
        }
    }
}

/// A file copied into a workspace.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StagedInput {
    /// Path relative to both the source root and the workspace.
    pub path: String,
    /// Size in bytes.
    pub size: u64,
    /// BLAKE3 digest at staging time.
    pub digest: String,
}

/// What was staged.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct StagedManifest {
    /// Files copied.
    pub files: Vec<StagedInput>,
    /// Paths skipped inside staged directories (sensitive or special).
    pub skipped: Vec<String>,
    /// Total bytes copied.
    pub total_bytes: u64,
}

/// Staging failures. Validation happens before any copy.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum StageError {
    /// Inputs must be relative to the working root.
    #[error("input '{0}' must be a relative path")]
    Absolute(String),
    /// `..` and similar components are not allowed.
    #[error("input '{0}' escapes the working root")]
    Traversal(String),
    /// The input does not exist.
    #[error("input '{0}' does not exist")]
    NotFound(String),
    /// A symlink resolves outside the working root.
    #[error("input '{0}' is a symlink that resolves outside the working root")]
    EscapingSymlink(String),
    /// Devices, sockets, and FIFOs are not staged.
    #[error("input '{0}' is not a regular file or directory")]
    SpecialFile(String),
    /// Sensitive inputs need the `sensitive` flag and human authorization.
    #[error(
        "input '{0}' looks sensitive (VCS metadata, build output, or credentials); it needs sensitive=true and a human approval"
    )]
    Sensitive(String),
    /// Too many files.
    #[error("input set exceeds {0} files")]
    TooManyFiles(usize),
    /// Too many bytes.
    #[error("input set exceeds {0} bytes")]
    TooLarge(u64),
    /// I/O failure.
    #[error("staging i/o error: {0}")]
    Io(String),
}

impl From<io::Error> for StageError {
    fn from(e: io::Error) -> Self {
        StageError::Io(e.to_string())
    }
}

/// Directory layout for one job.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JobPaths {
    /// `<root>/<session>/<job>`.
    pub dir: PathBuf,
    /// Agent workspace (or command scratch directory).
    pub workspace: PathBuf,
    /// Output logs.
    pub logs: PathBuf,
}

impl JobPaths {
    /// Paths under `supervisor_root` for `job_id` of `session_id`.
    pub fn new(supervisor_root: &Path, session_id: &str, job_id: &JobId) -> Self {
        let session = blake3::hash(session_id.as_bytes()).to_hex();
        let dir = supervisor_root
            .join(format!("s_{}", &session.as_str()[..16]))
            .join(job_id.as_str());
        Self {
            workspace: dir.join("workspace"),
            logs: dir.join("logs"),
            dir,
        }
    }

    /// Creates the directories with owner-only permissions.
    pub fn create(&self) -> io::Result<()> {
        create_private_dir(&self.workspace)?;
        create_private_dir(&self.logs)
    }
}

/// `create_dir_all` with mode 0700 on every created directory.
pub fn create_private_dir(path: &Path) -> io::Result<()> {
    let mut builder = fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder.create(path)
}

/// Validates a caller-supplied relative path.
pub fn validate_relative(path: &str) -> Result<PathBuf, StageError> {
    let trimmed = path.trim();
    if trimmed.is_empty() {
        return Err(StageError::Traversal(path.to_string()));
    }
    let p = Path::new(trimmed);
    if p.is_absolute() {
        return Err(StageError::Absolute(path.to_string()));
    }
    let mut clean = PathBuf::new();
    for component in p.components() {
        match component {
            Component::Normal(c) => clean.push(c),
            Component::CurDir => {}
            _ => return Err(StageError::Traversal(path.to_string())),
        }
    }
    if clean.as_os_str().is_empty() {
        return Err(StageError::Traversal(path.to_string()));
    }
    Ok(clean)
}

const SENSITIVE_DIRS: &[&str] = &[
    ".git",
    ".hg",
    ".svn",
    "target",
    "node_modules",
    ".ssh",
    ".gnupg",
    ".aws",
    ".azure",
    ".kube",
    ".docker",
    ".spec-ai-jobs",
];

/// Whether one path component names VCS metadata, build output, or a
/// credential-like file.
pub fn is_sensitive_name(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    SENSITIVE_DIRS.contains(&lower.as_str())
        || lower == ".env"
        || lower.starts_with(".env.")
        || lower.ends_with(".pem")
        || lower.ends_with(".key")
        || lower.ends_with(".p12")
        || lower.ends_with(".pfx")
        || lower.ends_with(".duckdb")
        || lower.starts_with("id_rsa")
        || lower.starts_with("id_ecdsa")
        || lower.starts_with("id_ed25519")
        || lower.contains("credential")
        || lower == ".netrc"
        || lower == ".npmrc"
        || lower == ".pypirc"
}

fn is_sensitive_path(path: &Path) -> bool {
    path.components().any(|c| match c {
        Component::Normal(n) => is_sensitive_name(&n.to_string_lossy()),
        _ => false,
    })
}

/// BLAKE3 digest and size of a file.
pub fn digest_file(path: &Path) -> io::Result<(u64, String)> {
    let mut file = fs::File::open(path)?;
    let mut hasher = blake3::Hasher::new();
    let mut buf = [0u8; 64 * 1024];
    let mut size = 0u64;
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        size += n as u64;
        hasher.update(&buf[..n]);
    }
    Ok((size, hasher.finalize().to_hex().to_string()))
}

fn copy_private(src: &Path, dst: &Path) -> io::Result<(u64, String)> {
    if let Some(parent) = dst.parent() {
        create_private_dir(parent)?;
    }
    let mut input = fs::File::open(src)?;
    let mut output = create_private_file(dst)?;
    let mut hasher = blake3::Hasher::new();
    let mut buf = [0u8; 64 * 1024];
    let mut size = 0u64;
    loop {
        let n = input.read(&mut buf)?;
        if n == 0 {
            break;
        }
        size += n as u64;
        hasher.update(&buf[..n]);
        output.write_all(&buf[..n])?;
    }
    output.flush()?;
    Ok((size, hasher.finalize().to_hex().to_string()))
}

struct Planned {
    src: PathBuf,
    rel: PathBuf,
    size: u64,
}

/// Validates and copies `inputs` from `source_root` into `dest`.
///
/// `allow_sensitive` must only be true when a human authorized this
/// submission; even then each sensitive input needs `sensitive = true`.
pub fn stage_inputs(
    source_root: &Path,
    inputs: &[InputSpec],
    dest: &Path,
    limits: WorkspaceLimits,
    allow_sensitive: bool,
) -> Result<StagedManifest, StageError> {
    let root = source_root.canonicalize()?;
    let mut plan: Vec<Planned> = Vec::new();
    let mut seen = HashSet::new();
    let mut skipped = Vec::new();
    let mut total = 0u64;

    let mut add = |plan: &mut Vec<Planned>, src: PathBuf, rel: PathBuf, size: u64| {
        if !seen.insert(rel.clone()) {
            return Ok(());
        }
        if plan.len() + 1 > limits.max_input_files {
            return Err(StageError::TooManyFiles(limits.max_input_files));
        }
        total += size;
        if total > limits.max_input_bytes {
            return Err(StageError::TooLarge(limits.max_input_bytes));
        }
        plan.push(Planned { src, rel, size });
        Ok(())
    };

    for input in inputs {
        let rel = validate_relative(&input.path)?;
        if is_sensitive_path(&rel) && !(input.sensitive && allow_sensitive) {
            return Err(StageError::Sensitive(input.path.clone()));
        }
        let src = root.join(&rel);
        let meta =
            fs::symlink_metadata(&src).map_err(|_| StageError::NotFound(input.path.clone()))?;
        let resolved = src
            .canonicalize()
            .map_err(|_| StageError::NotFound(input.path.clone()))?;
        if !resolved.starts_with(&root) {
            return Err(StageError::EscapingSymlink(input.path.clone()));
        }
        let target_meta = fs::metadata(&resolved)?;
        if target_meta.is_file() {
            add(&mut plan, resolved, rel, target_meta.len())?;
        } else if target_meta.is_dir() {
            let _ = meta;
            for entry in walkdir::WalkDir::new(&resolved)
                .follow_links(false)
                .sort_by_file_name()
            {
                let entry = entry.map_err(|e| StageError::Io(e.to_string()))?;
                let inner = entry
                    .path()
                    .strip_prefix(&resolved)
                    .unwrap_or(Path::new(""))
                    .to_path_buf();
                if inner.as_os_str().is_empty() {
                    continue;
                }
                let display = rel.join(&inner).to_string_lossy().into_owned();
                if is_sensitive_path(&inner) {
                    skipped.push(display);
                    continue;
                }
                let file_type = entry.file_type();
                if file_type.is_dir() {
                    continue;
                }
                let (src_path, size) = if file_type.is_symlink() {
                    match entry.path().canonicalize() {
                        Ok(t) if t.starts_with(&root) && t.is_file() => {
                            let size = fs::metadata(&t)?.len();
                            (t, size)
                        }
                        Ok(t) if !t.starts_with(&root) => {
                            return Err(StageError::EscapingSymlink(display));
                        }
                        _ => {
                            skipped.push(display);
                            continue;
                        }
                    }
                } else if file_type.is_file() {
                    (
                        entry.path().to_path_buf(),
                        entry.metadata().map(|m| m.len()).unwrap_or(0),
                    )
                } else {
                    skipped.push(display);
                    continue;
                };
                add(&mut plan, src_path, rel.join(&inner), size)?;
            }
        } else {
            return Err(StageError::SpecialFile(input.path.clone()));
        }
    }

    create_private_dir(dest)?;
    let mut files = Vec::with_capacity(plan.len());
    let mut total_bytes = 0;
    for item in plan {
        let (size, digest) = copy_private(&item.src, &dest.join(&item.rel))?;
        let _ = item.size;
        total_bytes += size;
        files.push(StagedInput {
            path: item.rel.to_string_lossy().into_owned(),
            size,
            digest,
        });
    }
    Ok(StagedManifest {
        files,
        skipped,
        total_bytes,
    })
}

/// Lists what changed in `workspace` relative to `staged`.
pub fn collect_artifacts(
    workspace: &Path,
    staged: &[StagedInput],
    limits: WorkspaceLimits,
) -> io::Result<ArtifactManifest> {
    let base: BTreeMap<&str, &StagedInput> = staged.iter().map(|s| (s.path.as_str(), s)).collect();
    let mut present = HashSet::new();
    let mut entries = Vec::new();
    let mut total = 0u64;
    let mut truncated = false;
    if workspace.exists() {
        for entry in walkdir::WalkDir::new(workspace)
            .follow_links(false)
            .sort_by_file_name()
        {
            let Ok(entry) = entry else { continue };
            if !entry.file_type().is_file() {
                continue;
            }
            let Ok(rel) = entry.path().strip_prefix(workspace) else {
                continue;
            };
            let rel = rel.to_string_lossy().into_owned();
            present.insert(rel.clone());
            let (size, digest) = digest_file(entry.path())?;
            let (change, base_digest) = match base.get(rel.as_str()) {
                Some(s) if s.digest == digest => continue,
                Some(s) => (ArtifactChange::Modified, Some(s.digest.clone())),
                None => (ArtifactChange::Added, None),
            };
            if entries.len() >= limits.max_artifact_files
                || total + size > limits.max_artifact_bytes
            {
                truncated = true;
                continue;
            }
            total += size;
            entries.push(ArtifactEntry {
                path: rel,
                size,
                digest,
                change,
                base_digest,
            });
        }
    }
    for s in staged {
        if !present.contains(&s.path) {
            if entries.len() >= limits.max_artifact_files {
                truncated = true;
                continue;
            }
            entries.push(ArtifactEntry {
                path: s.path.clone(),
                size: 0,
                digest: String::new(),
                change: ArtifactChange::Deleted,
                base_digest: Some(s.digest.clone()),
            });
        }
    }
    entries.sort_by(|a, b| a.path.cmp(&b.path));
    Ok(ArtifactManifest {
        entries,
        total_bytes: total,
        truncated,
    })
}

/// Why an artifact was not applied.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum ApplyError {
    /// The artifact path is invalid.
    #[error(transparent)]
    Path(#[from] StageError),
    /// The destination changed since the job's inputs were staged.
    #[error(
        "destination '{0}' changed since the job started; refusing to overwrite without a fresh decision"
    )]
    Stale(String),
    /// The artifact in the workspace no longer matches its manifest entry.
    #[error("artifact '{0}' changed after the manifest was produced")]
    ArtifactChanged(String),
    /// I/O failure.
    #[error("apply i/o error: {0}")]
    Io(String),
}

/// Result of applying one artifact.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ApplyOutcome {
    /// Relative path.
    pub path: String,
    /// What was done.
    pub action: String,
    /// Bytes written.
    pub bytes: u64,
}

fn current_digest(path: &Path) -> Result<Option<String>, ApplyError> {
    match fs::symlink_metadata(path) {
        Ok(m) if m.is_file() => digest_file(path)
            .map(|(_, d)| Some(d))
            .map_err(|e| ApplyError::Io(e.to_string())),
        Ok(_) => Err(ApplyError::Stale(path.display().to_string())),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(ApplyError::Io(e.to_string())),
    }
}

/// Applies one manifest entry from `workspace` to `dest_root`.
///
/// The destination must still match the content the job started from
/// (`base_digest`, or absence for added files); otherwise the overwrite is
/// refused unless `force` reflects a fresh human decision.
pub fn apply_artifact(
    workspace: &Path,
    entry: &ArtifactEntry,
    dest_root: &Path,
    force: bool,
) -> Result<ApplyOutcome, ApplyError> {
    let rel = validate_relative(&entry.path)?;
    let root = dest_root
        .canonicalize()
        .map_err(|e| ApplyError::Io(e.to_string()))?;
    let dest = root.join(&rel);
    // Refuse destinations whose existing ancestors resolve outside the root.
    let mut ancestor = dest.parent().map(Path::to_path_buf);
    while let Some(a) = ancestor {
        if a.exists() {
            let resolved = a
                .canonicalize()
                .map_err(|e| ApplyError::Io(e.to_string()))?;
            if !resolved.starts_with(&root) {
                return Err(StageError::EscapingSymlink(entry.path.clone()).into());
            }
            break;
        }
        ancestor = a.parent().map(Path::to_path_buf);
    }
    let current = current_digest(&dest)?;
    if current != entry.base_digest && !force {
        return Err(ApplyError::Stale(entry.path.clone()));
    }
    match entry.change {
        ArtifactChange::Deleted => {
            if current.is_some() {
                fs::remove_file(&dest).map_err(|e| ApplyError::Io(e.to_string()))?;
            }
            Ok(ApplyOutcome {
                path: entry.path.clone(),
                action: "deleted".into(),
                bytes: 0,
            })
        }
        ArtifactChange::Added | ArtifactChange::Modified => {
            let src = workspace.join(&rel);
            let (_, digest) = digest_file(&src).map_err(|e| ApplyError::Io(e.to_string()))?;
            if digest != entry.digest {
                return Err(ApplyError::ArtifactChanged(entry.path.clone()));
            }
            if let Some(parent) = dest.parent() {
                fs::create_dir_all(parent).map_err(|e| ApplyError::Io(e.to_string()))?;
            }
            let bytes = fs::copy(&src, &dest).map_err(|e| ApplyError::Io(e.to_string()))?;
            Ok(ApplyOutcome {
                path: entry.path.clone(),
                action: if current.is_some() {
                    "updated"
                } else {
                    "created"
                }
                .into(),
                bytes,
            })
        }
    }
}

/// Removes job directories under `root` older than `max_age`, except those
/// in `keep`. Only `s_*/job_*` directories are touched and symlinks are never
/// followed, so retention cannot delete anything the supervisor did not
/// create.
pub fn sweep_retention(
    root: &Path,
    max_age: Duration,
    keep: &HashSet<String>,
) -> io::Result<usize> {
    let mut removed = 0;
    let Ok(sessions) = fs::read_dir(root) else {
        return Ok(0);
    };
    let now = SystemTime::now();
    for session in sessions.flatten() {
        let name = session.file_name().to_string_lossy().into_owned();
        let Ok(meta) = fs::symlink_metadata(session.path()) else {
            continue;
        };
        if !name.starts_with("s_") || !meta.is_dir() {
            continue;
        }
        let Ok(jobs) = fs::read_dir(session.path()) else {
            continue;
        };
        for job in jobs.flatten() {
            let job_name = job.file_name().to_string_lossy().into_owned();
            let Ok(meta) = fs::symlink_metadata(job.path()) else {
                continue;
            };
            if !job_name.starts_with("job_") || !meta.is_dir() || keep.contains(&job_name) {
                continue;
            }
            let age = meta
                .modified()
                .ok()
                .and_then(|m| now.duration_since(m).ok())
                .unwrap_or_default();
            if age >= max_age && fs::remove_dir_all(job.path()).is_ok() {
                removed += 1;
            }
        }
        let _ = fs::remove_dir(session.path());
    }
    Ok(removed)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn input(path: &str) -> InputSpec {
        InputSpec {
            path: path.into(),
            sensitive: false,
        }
    }

    fn tree() -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        fs::create_dir_all(root.join("src/nested")).unwrap();
        fs::create_dir_all(root.join(".git")).unwrap();
        fs::create_dir_all(root.join("src/target")).unwrap();
        fs::write(root.join("src/lib.rs"), "pub fn a() {}\n").unwrap();
        fs::write(root.join("src/nested/mod.rs"), "// nested\n").unwrap();
        fs::write(root.join("src/.env"), "SECRET=1\n").unwrap();
        fs::write(root.join("src/target/out.o"), "bin").unwrap();
        fs::write(root.join(".git/config"), "[core]").unwrap();
        fs::write(root.join("README.md"), "readme").unwrap();
        dir
    }

    #[test]
    fn test_stages_dirty_working_tree_and_skips_sensitive_children() {
        let src = tree();
        // Uncommitted edit: staging copies what is on disk now.
        fs::write(src.path().join("src/lib.rs"), "pub fn edited() {}\n").unwrap();
        let dest = tempfile::tempdir().unwrap();
        let ws = dest.path().join("ws");
        let manifest = stage_inputs(
            src.path(),
            &[input("src"), input("./README.md")],
            &ws,
            WorkspaceLimits::default(),
            false,
        )
        .unwrap();
        let paths: Vec<&str> = manifest.files.iter().map(|f| f.path.as_str()).collect();
        assert_eq!(paths, vec!["src/lib.rs", "src/nested/mod.rs", "README.md"]);
        assert_eq!(
            fs::read_to_string(ws.join("src/lib.rs")).unwrap(),
            "pub fn edited() {}\n"
        );
        assert!(manifest.skipped.iter().any(|s| s.ends_with(".env")));
        assert!(manifest.skipped.iter().any(|s| s.contains("target")));
        assert!(!ws.join(".git").exists());
    }

    #[test]
    fn test_rejects_traversal_absolute_and_explicit_sensitive() {
        let src = tree();
        let dest = tempfile::tempdir().unwrap();
        let limits = WorkspaceLimits::default();
        let ws = dest.path().join("ws");
        assert!(matches!(
            stage_inputs(src.path(), &[input("../etc")], &ws, limits, false),
            Err(StageError::Traversal(_))
        ));
        assert!(matches!(
            stage_inputs(src.path(), &[input("/etc/passwd")], &ws, limits, false),
            Err(StageError::Absolute(_))
        ));
        assert!(matches!(
            stage_inputs(src.path(), &[input(".git")], &ws, limits, false),
            Err(StageError::Sensitive(_))
        ));
        // Flagged but not human-authorized: still refused.
        let flagged = InputSpec {
            path: ".git".into(),
            sensitive: true,
        };
        assert!(matches!(
            stage_inputs(
                src.path(),
                std::slice::from_ref(&flagged),
                &ws,
                limits,
                false
            ),
            Err(StageError::Sensitive(_))
        ));
        assert!(stage_inputs(src.path(), &[flagged], &ws, limits, true).is_ok());
        assert!(matches!(
            stage_inputs(src.path(), &[input("missing")], &ws, limits, false),
            Err(StageError::NotFound(_))
        ));
    }

    #[cfg(unix)]
    #[test]
    fn test_rejects_escaping_symlinks_and_special_files() {
        let src = tree();
        let outside = tempfile::tempdir().unwrap();
        fs::write(outside.path().join("secret"), "x").unwrap();
        std::os::unix::fs::symlink(outside.path().join("secret"), src.path().join("link")).unwrap();
        std::os::unix::fs::symlink(outside.path(), src.path().join("src/escape")).unwrap();
        std::os::unix::fs::symlink(src.path().join("README.md"), src.path().join("inside"))
            .unwrap();
        let dest = tempfile::tempdir().unwrap();
        let ws = dest.path().join("ws");
        let limits = WorkspaceLimits::default();
        assert!(matches!(
            stage_inputs(src.path(), &[input("link")], &ws, limits, false),
            Err(StageError::EscapingSymlink(_))
        ));
        assert!(matches!(
            stage_inputs(src.path(), &[input("src")], &ws, limits, false),
            Err(StageError::EscapingSymlink(_))
        ));
        let ok = stage_inputs(src.path(), &[input("inside")], &ws, limits, false).unwrap();
        assert_eq!(fs::read_to_string(ws.join("inside")).unwrap(), "readme");
        assert_eq!(ok.files.len(), 1);

        let fifo = src.path().join("fifo");
        let c = std::ffi::CString::new(fifo.to_string_lossy().as_bytes()).unwrap();
        // SAFETY: valid NUL-terminated path.
        assert_eq!(unsafe { libc::mkfifo(c.as_ptr(), 0o600) }, 0);
        assert!(matches!(
            stage_inputs(src.path(), &[input("fifo")], &ws, limits, false),
            Err(StageError::SpecialFile(_))
        ));
    }

    #[test]
    fn test_enforces_input_limits_before_copying() {
        let src = tree();
        let dest = tempfile::tempdir().unwrap();
        let ws = dest.path().join("ws");
        let few = WorkspaceLimits {
            max_input_files: 1,
            ..WorkspaceLimits::default()
        };
        assert_eq!(
            stage_inputs(src.path(), &[input("src")], &ws, few, false),
            Err(StageError::TooManyFiles(1))
        );
        let small = WorkspaceLimits {
            max_input_bytes: 3,
            ..WorkspaceLimits::default()
        };
        assert_eq!(
            stage_inputs(src.path(), &[input("README.md")], &ws, small, false),
            Err(StageError::TooLarge(3))
        );
        assert!(!ws.exists());
    }

    #[test]
    fn test_artifacts_and_conflict_checked_apply() {
        let src = tree();
        let dest = tempfile::tempdir().unwrap();
        let ws = dest.path().join("ws");
        let staged = stage_inputs(
            src.path(),
            &[input("src"), input("README.md")],
            &ws,
            WorkspaceLimits::default(),
            false,
        )
        .unwrap();
        fs::write(ws.join("src/lib.rs"), "pub fn changed() {}\n").unwrap();
        fs::write(ws.join("NEW.md"), "new").unwrap();
        fs::remove_file(ws.join("README.md")).unwrap();
        let manifest = collect_artifacts(&ws, &staged.files, WorkspaceLimits::default()).unwrap();
        let summary: Vec<(String, ArtifactChange)> = manifest
            .entries
            .iter()
            .map(|e| (e.path.clone(), e.change))
            .collect();
        assert_eq!(
            summary,
            vec![
                ("NEW.md".into(), ArtifactChange::Added),
                ("README.md".into(), ArtifactChange::Deleted),
                ("src/lib.rs".into(), ArtifactChange::Modified),
            ]
        );
        let modified = manifest
            .entries
            .iter()
            .find(|e| e.path == "src/lib.rs")
            .unwrap();
        // The parent edited the same file meanwhile: refuse.
        fs::write(src.path().join("src/lib.rs"), "pub fn parent_edit() {}\n").unwrap();
        assert_eq!(
            apply_artifact(&ws, modified, src.path(), false),
            Err(ApplyError::Stale("src/lib.rs".into()))
        );
        // A fresh decision may force it.
        apply_artifact(&ws, modified, src.path(), true).unwrap();
        assert_eq!(
            fs::read_to_string(src.path().join("src/lib.rs")).unwrap(),
            "pub fn changed() {}\n"
        );
        let added = manifest
            .entries
            .iter()
            .find(|e| e.path == "NEW.md")
            .unwrap();
        assert_eq!(
            apply_artifact(&ws, added, src.path(), false)
                .unwrap()
                .action,
            "created"
        );
        // Applying again would overwrite a file that now exists.
        assert!(matches!(
            apply_artifact(&ws, added, src.path(), false),
            Err(ApplyError::Stale(_))
        ));

        let tiny = WorkspaceLimits {
            max_artifact_bytes: 4,
            ..WorkspaceLimits::default()
        };
        let capped = collect_artifacts(&ws, &staged.files, tiny).unwrap();
        assert!(capped.truncated);
    }

    #[test]
    fn test_retention_only_removes_supervisor_job_dirs() {
        let root = tempfile::tempdir().unwrap();
        let job = root.path().join("s_abc/job_1");
        let kept = root.path().join("s_abc/job_2");
        let foreign = root.path().join("s_abc/notes");
        let other = root.path().join("unrelated/job_3");
        for d in [&job, &kept, &foreign, &other] {
            fs::create_dir_all(d).unwrap();
        }
        let keep: HashSet<String> = ["job_2".to_string()].into();
        let removed = sweep_retention(root.path(), Duration::ZERO, &keep).unwrap();
        assert_eq!(removed, 1);
        assert!(!job.exists());
        assert!(kept.exists() && foreign.exists() && other.exists());
    }
}
