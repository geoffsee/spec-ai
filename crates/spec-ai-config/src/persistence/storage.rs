//! Project-scoped storage layout.
//!
//! A small global catalog (`~/.spec-ai/sessions.duckdb` by default, or the
//! configured `[database].path`) records which projects exist and where each
//! session lives. Each project has its own database under
//! `<catalog dir>/projects/<uuid>/project.db` holding messages, tool logs,
//! memory, graphs, goals, usage, checkpoints, and job journals.
//!
//! The catalog is only opened for short operations, serialized across
//! processes by an advisory lock file. A project database is owned by one
//! process at a time; the owner holds `owner.lock` in the project directory
//! for as long as the database is open. The project database is authoritative:
//! catalog rows can always be rebuilt from `project.json` and the project's
//! `sessions` table.

use super::Persistence;
use super::sessions::{SessionRecord, validate_session_id};
use super::storage_adaptors::duckdb::expand_tilde;
use anyhow::{Context, Result};
use duckdb::Connection;
use serde::{Deserialize, Serialize};
use std::fs::{File, OpenOptions};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

/// Default catalog file name inside `~/.spec-ai`.
pub const CATALOG_FILE_NAME: &str = "sessions.duckdb";
/// Project database file name inside each project directory.
pub const PROJECT_DB_FILE_NAME: &str = "project.db";
const PROJECT_META_FILE_NAME: &str = "project.json";
const OWNER_LOCK_FILE_NAME: &str = "owner.lock";
const DEFAULT_CATALOG_LOCK_TIMEOUT: Duration = Duration::from_secs(10);

/// Storage failures callers may want to present specially.
#[derive(Debug, thiserror::Error)]
pub enum StorageError {
    #[error(
        "the project database {db} is in use by another spec-ai process ({holder}); close that process or run from a different project"
    )]
    ProjectInUse { db: PathBuf, holder: String },
    #[error(
        "the session catalog {path} stayed locked for {secs}s by another spec-ai process; try again"
    )]
    CatalogBusy { path: PathBuf, secs: u64 },
    #[error(
        "{path} uses the old single-file spec-ai database layout and its history is not migrated. Run `spec-ai storage reset` to delete old databases, or set [database].path to a new catalog file such as ~/.spec-ai/sessions.duckdb"
    )]
    LegacyDatabase { path: PathBuf },
    #[error("session '{0}' was not found in the session catalog")]
    SessionNotFound(String),
    #[error(
        "session '{id}' exists in more than one project ({roots}); run spec-ai from the intended project directory and use /session switch"
    )]
    AmbiguousSession { id: String, roots: String },
}

/// Locations derived from the configured catalog path.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StorageLayout {
    pub catalog_path: PathBuf,
    pub projects_root: PathBuf,
}

/// Default catalog location: `~/.spec-ai/sessions.duckdb`.
pub fn default_catalog_path() -> PathBuf {
    PathBuf::from("~/.spec-ai").join(CATALOG_FILE_NAME)
}

impl StorageLayout {
    /// Build a layout from a catalog path, expanding `~` and anchoring
    /// relative paths at the current directory.
    pub fn new(catalog_path: impl AsRef<Path>) -> Result<Self> {
        let mut catalog_path = expand_tilde(catalog_path.as_ref())?;
        if catalog_path.is_relative() {
            catalog_path = std::env::current_dir()?.join(catalog_path);
        }
        let dir = catalog_path
            .parent()
            .map(Path::to_path_buf)
            .unwrap_or_else(|| PathBuf::from("."));
        Ok(Self {
            projects_root: dir.join("projects"),
            catalog_path,
        })
    }

    pub fn from_config(config: &crate::config::DatabaseConfig) -> Result<Self> {
        Self::new(&config.path)
    }

    pub fn catalog(&self) -> Catalog {
        Catalog::new(self.catalog_path.clone())
    }

    pub fn project_dir(&self, project_id: &str) -> PathBuf {
        self.projects_root.join(project_id)
    }
}

/// A project registered in the catalog.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProjectEntry {
    pub project_id: String,
    pub root: PathBuf,
    pub db_path: PathBuf,
}

/// Where a session lives, as recorded by the catalog.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionLookup {
    pub session_id: String,
    pub project: ProjectEntry,
    pub title: Option<String>,
    pub agent: Option<String>,
    pub cwd: Option<PathBuf>,
    pub updated_at_ms: i64,
    pub input_tokens: i64,
    pub output_tokens: i64,
    pub cached_tokens: i64,
}

/// Short-lived, lock-serialized access to the global session catalog.
#[derive(Debug, Clone)]
pub struct Catalog {
    path: PathBuf,
    lock_path: PathBuf,
    lock_timeout: Duration,
}

impl Catalog {
    pub fn new(path: PathBuf) -> Self {
        let mut lock_name = path.file_name().unwrap_or_default().to_os_string();
        lock_name.push(".lock");
        Self {
            lock_path: path.with_file_name(lock_name),
            path,
            lock_timeout: DEFAULT_CATALOG_LOCK_TIMEOUT,
        }
    }

    pub fn with_lock_timeout(mut self, timeout: Duration) -> Self {
        self.lock_timeout = timeout;
        self
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Run `f` inside one catalog transaction while holding the catalog lock.
    /// The connection is closed before the lock is released.
    pub fn with_connection<R>(
        &self,
        f: impl FnOnce(&duckdb::Transaction<'_>) -> Result<R>,
    ) -> Result<R> {
        if let Some(dir) = self.path.parent() {
            create_private_dir(dir)?;
        }
        let lock = acquire_lock(&self.lock_path, self.lock_timeout).map_err(|e| match e {
            LockFailure::Busy => StorageError::CatalogBusy {
                path: self.path.clone(),
                secs: self.lock_timeout.as_secs(),
            }
            .into(),
            LockFailure::Io(e) => anyhow::Error::new(e).context("locking session catalog"),
        })?;
        let mut conn = Connection::open(&self.path).map_err(|e| {
            if is_duckdb_lock_error(&e.to_string()) {
                StorageError::CatalogBusy {
                    path: self.path.clone(),
                    secs: 0,
                }
                .into()
            } else {
                anyhow::Error::new(e)
                    .context(format!("opening session catalog {}", self.path.display()))
            }
        })?;
        ensure_catalog_schema(&conn, &self.path)?;
        let tx = conn.transaction()?;
        let result = f(&tx)?;
        tx.commit().context("committing session catalog update")?;
        drop(conn);
        drop(lock);
        Ok(result)
    }

    pub fn find_project_by_root(&self, root: &Path) -> Result<Option<ProjectEntry>> {
        let root = root.to_string_lossy().to_string();
        self.with_connection(|tx| {
            let mut stmt = tx
                .prepare("SELECT project_id, root, db_path FROM catalog_projects WHERE root = ?")?;
            let mut rows = stmt.query([root])?;
            Ok(match rows.next()? {
                Some(row) => Some(read_project(row)?),
                None => None,
            })
        })
    }

    pub fn list_projects(&self) -> Result<Vec<ProjectEntry>> {
        self.with_connection(|tx| {
            let mut stmt =
                tx.prepare("SELECT project_id, root, db_path FROM catalog_projects ORDER BY root")?;
            let rows = stmt.query_map([], read_project)?;
            Ok(rows.collect::<duckdb::Result<Vec<_>>>()?)
        })
    }

    /// Register a project, or refresh its database path and last-opened time.
    pub fn upsert_project(&self, entry: &ProjectEntry) -> Result<()> {
        self.with_connection(|tx| upsert_project_tx(tx, entry))
    }

    /// Replace the catalog's session rows for a project with the authoritative
    /// records from its database, preserving accumulated token usage counters.
    pub fn sync_project_sessions(
        &self,
        entry: &ProjectEntry,
        sessions: &[SessionRecord],
    ) -> Result<()> {
        self.with_connection(|tx| {
            upsert_project_tx(tx, entry)?;
            let mut preserved_usage: std::collections::HashMap<String, (i64, i64, i64)> =
                std::collections::HashMap::new();
            {
                let mut stmt = tx.prepare(
                    "SELECT session_id, COALESCE(input_tokens, 0), COALESCE(output_tokens, 0), COALESCE(cached_tokens, 0)
                     FROM catalog_sessions WHERE project_id = ?",
                )?;
                let mut rows = stmt.query([&entry.project_id])?;
                while let Some(row) = rows.next()? {
                    preserved_usage.insert(
                        row.get::<_, String>(0)?,
                        (row.get(1)?, row.get(2)?, row.get(3)?),
                    );
                }
            }
            tx.execute(
                "DELETE FROM catalog_sessions WHERE project_id = ?",
                [&entry.project_id],
            )?;
            for s in sessions {
                upsert_session_tx(tx, &entry.project_id, s)?;
                if let Some(&(input, output, cached)) = preserved_usage.get(&s.session_id)
                    && (input != 0 || output != 0 || cached != 0)
                {
                    tx.execute(
                        "UPDATE catalog_sessions
                         SET input_tokens = ?, output_tokens = ?, cached_tokens = ?
                         WHERE project_id = ? AND session_id = ?",
                        duckdb::params![input, output, cached, &entry.project_id, &s.session_id],
                    )?;
                }
            }
            Ok(())
        })
    }

    pub fn upsert_session(&self, project_id: &str, session: &SessionRecord) -> Result<()> {
        self.with_connection(|tx| upsert_session_tx(tx, project_id, session))
    }

    /// Atomically increment cumulative token usage totals for a session across the catalog.
    pub fn record_session_token_usage(
        &self,
        session_id: &str,
        input_tokens: u64,
        output_tokens: u64,
        cached_tokens: u64,
    ) -> Result<()> {
        self.with_connection(|tx| {
            tx.execute(
                "UPDATE catalog_sessions
                 SET input_tokens = COALESCE(input_tokens, 0) + ?,
                     output_tokens = COALESCE(output_tokens, 0) + ?,
                     cached_tokens = COALESCE(cached_tokens, 0) + ?
                 WHERE session_id = ?",
                duckdb::params![
                    input_tokens as i64,
                    output_tokens as i64,
                    cached_tokens as i64,
                    session_id,
                ],
            )?;
            Ok(())
        })
    }

    /// Atomically increment cumulative token usage totals for a project-scoped session.
    pub fn record_project_session_token_usage(
        &self,
        project_id: &str,
        session_id: &str,
        input_tokens: u64,
        output_tokens: u64,
        cached_tokens: u64,
    ) -> Result<()> {
        self.with_connection(|tx| {
            tx.execute(
                "UPDATE catalog_sessions
                 SET input_tokens = COALESCE(input_tokens, 0) + ?,
                     output_tokens = COALESCE(output_tokens, 0) + ?,
                     cached_tokens = COALESCE(cached_tokens, 0) + ?
                 WHERE project_id = ? AND session_id = ?",
                duckdb::params![
                    input_tokens as i64,
                    output_tokens as i64,
                    cached_tokens as i64,
                    project_id,
                    session_id,
                ],
            )?;
            Ok(())
        })
    }

    /// Every catalog row with this session ID (normally zero or one).
    pub fn find_session(&self, session_id: &str) -> Result<Vec<SessionLookup>> {
        self.with_connection(|tx| {
            let mut stmt = tx.prepare(&format!("{SELECT_LOOKUP} WHERE s.session_id = ?"))?;
            let rows = stmt.query_map([session_id], read_lookup)?;
            Ok(rows.collect::<duckdb::Result<Vec<_>>>()?)
        })
    }

    /// Sessions across all projects, or for one project, newest first.
    pub fn list_sessions(&self, project_id: Option<&str>) -> Result<Vec<SessionLookup>> {
        self.with_connection(|tx| {
            let sql = match project_id {
                Some(_) => {
                    format!("{SELECT_LOOKUP} WHERE s.project_id = ? ORDER BY s.updated_at_ms DESC")
                },
                None => format!("{SELECT_LOOKUP} ORDER BY s.updated_at_ms DESC"),
            };
            let mut stmt = tx.prepare(&sql)?;
            let rows = match project_id {
                Some(id) => stmt
                    .query_map([id], read_lookup)?
                    .collect::<duckdb::Result<Vec<_>>>()?,
                None => stmt
                    .query_map([], read_lookup)?
                    .collect::<duckdb::Result<Vec<_>>>()?,
            };
            Ok(rows)
        })
    }
}

const SELECT_LOOKUP: &str =
    "SELECT s.session_id, p.project_id, p.root, p.db_path, s.title, s.agent, s.updated_at_ms, s.cwd,
            COALESCE(s.input_tokens, 0), COALESCE(s.output_tokens, 0), COALESCE(s.cached_tokens, 0)
     FROM catalog_sessions s JOIN catalog_projects p ON p.project_id = s.project_id";

fn read_project(row: &duckdb::Row<'_>) -> duckdb::Result<ProjectEntry> {
    Ok(ProjectEntry {
        project_id: row.get(0)?,
        root: PathBuf::from(row.get::<_, String>(1)?),
        db_path: PathBuf::from(row.get::<_, String>(2)?),
    })
}

fn read_lookup(row: &duckdb::Row<'_>) -> duckdb::Result<SessionLookup> {
    Ok(SessionLookup {
        session_id: row.get(0)?,
        project: ProjectEntry {
            project_id: row.get(1)?,
            root: PathBuf::from(row.get::<_, String>(2)?),
            db_path: PathBuf::from(row.get::<_, String>(3)?),
        },
        title: row.get(4)?,
        agent: row.get(5)?,
        updated_at_ms: row.get(6)?,
        cwd: row.get::<_, Option<String>>(7)?.map(PathBuf::from),
        input_tokens: row.get(8)?,
        output_tokens: row.get(9)?,
        cached_tokens: row.get(10)?,
    })
}

fn upsert_project_tx(tx: &duckdb::Transaction<'_>, entry: &ProjectEntry) -> Result<()> {
    tx.execute(
        "INSERT INTO catalog_projects (project_id, root, db_path, last_opened_at_ms) VALUES (?, ?, ?, ?)
         ON CONFLICT (project_id) DO UPDATE SET root = excluded.root, db_path = excluded.db_path,
            last_opened_at_ms = excluded.last_opened_at_ms",
        duckdb::params![
            entry.project_id,
            entry.root.to_string_lossy(),
            entry.db_path.to_string_lossy(),
            super::sessions::now_ms()
        ],
    )?;
    Ok(())
}

fn upsert_session_tx(
    tx: &duckdb::Transaction<'_>,
    project_id: &str,
    s: &SessionRecord,
) -> Result<()> {
    tx.execute(
        "INSERT INTO catalog_sessions (project_id, session_id, title, agent, created_at_ms, updated_at_ms, cwd)
         VALUES (?, ?, ?, ?, ?, ?, ?)
         ON CONFLICT (project_id, session_id) DO UPDATE SET title = excluded.title,
            agent = excluded.agent, updated_at_ms = excluded.updated_at_ms, cwd = excluded.cwd",
        duckdb::params![
            project_id,
            s.session_id,
            s.title,
            s.agent,
            s.created_at_ms,
            s.updated_at_ms,
            s.cwd
        ],
    )?;
    Ok(())
}

fn ensure_catalog_schema(conn: &Connection, path: &Path) -> Result<()> {
    let mut stmt = conn.prepare(
        "SELECT table_name FROM information_schema.tables
         WHERE table_name IN ('messages', 'catalog_projects')",
    )?;
    let tables: Vec<String> = stmt
        .query_map([], |row| row.get(0))?
        .collect::<duckdb::Result<_>>()?;
    if tables.iter().any(|t| t == "messages") && !tables.iter().any(|t| t == "catalog_projects") {
        return Err(StorageError::LegacyDatabase {
            path: path.to_path_buf(),
        }
        .into());
    }
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS catalog_meta (key TEXT PRIMARY KEY, value TEXT NOT NULL);
         INSERT INTO catalog_meta VALUES ('format', 'spec-ai-catalog-v1') ON CONFLICT DO NOTHING;
         CREATE TABLE IF NOT EXISTS catalog_projects (
             project_id TEXT PRIMARY KEY,
             root TEXT NOT NULL UNIQUE,
             db_path TEXT NOT NULL,
             last_opened_at_ms BIGINT
         );
         CREATE TABLE IF NOT EXISTS catalog_sessions (
             project_id TEXT NOT NULL,
             session_id TEXT NOT NULL,
             title TEXT,
             agent TEXT,
             created_at_ms BIGINT,
             updated_at_ms BIGINT,
             cwd TEXT,
             input_tokens BIGINT DEFAULT 0,
             output_tokens BIGINT DEFAULT 0,
             cached_tokens BIGINT DEFAULT 0,
             PRIMARY KEY (project_id, session_id)
         );
         ALTER TABLE catalog_sessions ADD COLUMN IF NOT EXISTS cwd TEXT;
         ALTER TABLE catalog_sessions ADD COLUMN IF NOT EXISTS input_tokens BIGINT DEFAULT 0;
         ALTER TABLE catalog_sessions ADD COLUMN IF NOT EXISTS output_tokens BIGINT DEFAULT 0;
         ALTER TABLE catalog_sessions ADD COLUMN IF NOT EXISTS cached_tokens BIGINT DEFAULT 0;",
    )
    .context("initializing session catalog schema")
}

/// Authoritative per-project metadata stored beside the project database.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct ProjectMeta {
    project_id: String,
    root: PathBuf,
}

/// An opened project database owned by this process.
#[derive(Debug)]
pub struct ProjectStore {
    pub entry: ProjectEntry,
    pub dir: PathBuf,
    layout: StorageLayout,
    _owner: std::sync::Arc<File>,
}

impl ProjectStore {
    pub fn layout(&self) -> &StorageLayout {
        &self.layout
    }

    pub fn catalog(&self) -> Catalog {
        self.layout.catalog()
    }

    /// Directory for supervised job workspaces.
    pub fn jobs_root(&self) -> PathBuf {
        self.dir.join("jobs")
    }

    /// Directory for recoverable file contents (undo checkpoints).
    pub fn blobs_root(&self) -> PathBuf {
        self.dir.join("blobs")
    }

    /// Publish one session's metadata to the catalog.
    pub fn publish_session(&self, session: &SessionRecord) -> Result<()> {
        self.catalog()
            .upsert_session(&self.entry.project_id, session)
    }

    /// Atomically increment cumulative token usage totals for a session in this project's catalog entry.
    pub fn record_session_token_usage(
        &self,
        session_id: &str,
        input_tokens: u64,
        output_tokens: u64,
        cached_tokens: u64,
    ) -> Result<()> {
        self.catalog().record_project_session_token_usage(
            &self.entry.project_id,
            session_id,
            input_tokens,
            output_tokens,
            cached_tokens,
        )
    }

    /// Rebuild this project's catalog rows from the project database.
    pub fn publish_all(&self, persistence: &Persistence) -> Result<()> {
        let sessions = persistence.list_session_records()?;
        self.catalog().sync_project_sessions(&self.entry, &sessions)
    }
}

/// Canonical project root for a working directory: the nearest ancestor
/// containing `.git`, or the directory itself.
pub fn resolve_project_root(start: &Path) -> Result<PathBuf> {
    let start = start
        .canonicalize()
        .with_context(|| format!("resolving project directory {}", start.display()))?;
    Ok(start
        .ancestors()
        .find(|dir| dir.join(".git").exists())
        .map(Path::to_path_buf)
        .unwrap_or(start))
}

/// Open (registering if needed) the project database for `root`.
///
/// Fails with [`StorageError::ProjectInUse`] when another process owns it.
pub fn open_project(layout: &StorageLayout, root: &Path) -> Result<(ProjectStore, Persistence)> {
    let root = root
        .canonicalize()
        .with_context(|| format!("resolving project root {}", root.display()))?;
    let catalog = layout.catalog();
    // Reserve the UUID under the catalog lock, before opening the project.
    // Concurrent first launches must agree on the same owner lock.
    let entry = catalog.with_connection(|tx| {
        let existing = {
            let mut stmt = tx
                .prepare("SELECT project_id, root, db_path FROM catalog_projects WHERE root = ?")?;
            let mut rows = stmt.query([root.to_string_lossy().as_ref()])?;
            match rows.next()? {
                Some(row) => Some(read_project(row)?),
                None => None,
            }
        };
        let entry = existing.unwrap_or_else(|| {
            let project_id = find_project_meta_by_root(layout, &root)
                .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
            ProjectEntry {
                db_path: layout.project_dir(&project_id).join(PROJECT_DB_FILE_NAME),
                project_id,
                root: root.clone(),
            }
        });
        upsert_project_tx(tx, &entry)?;
        Ok(entry)
    })?;
    let dir = layout.project_dir(&entry.project_id);
    create_private_dir(&dir)?;
    let owner = std::sync::Arc::new(acquire_owner_lock(&dir, &entry.db_path)?);
    write_project_meta(&dir, &entry)?;
    let mut persistence = Persistence::new(&entry.db_path).map_err(|e| {
        let chain = format!("{e:#}");
        if is_duckdb_lock_error(&chain) {
            StorageError::ProjectInUse {
                db: entry.db_path.clone(),
                holder: "database file lock".into(),
            }
            .into()
        } else {
            e.context(format!(
                "opening project database {}",
                entry.db_path.display()
            ))
        }
    })?;
    persistence.hold_project_owner(owner.clone(), dir.clone(), entry.root.clone());
    let store = ProjectStore {
        entry,
        dir,
        layout: layout.clone(),
        _owner: owner,
    };
    store.publish_all(&persistence)?;
    Ok((store, persistence))
}

/// Open the project that contains `dir` using the configured catalog.
pub fn open_project_for_dir(
    config: &crate::config::DatabaseConfig,
    dir: &Path,
) -> Result<(ProjectStore, Persistence)> {
    let layout = StorageLayout::from_config(config)?;
    open_project(&layout, &resolve_project_root(dir)?)
}

/// Find where a session lives. Rebuilds catalog rows from project
/// directories when the catalog has no record of it.
pub fn locate_session(layout: &StorageLayout, session_id: &str) -> Result<SessionLookup> {
    validate_session_id(session_id)?;
    let catalog = layout.catalog();
    let mut found = catalog.find_session(session_id)?;
    if found.is_empty() {
        recover_catalog(layout)?;
        found = catalog.find_session(session_id)?;
    }
    match found.len() {
        0 => Err(StorageError::SessionNotFound(session_id.to_string()).into()),
        1 => Ok(found.remove(0)),
        _ => Err(StorageError::AmbiguousSession {
            id: session_id.to_string(),
            roots: found
                .iter()
                .map(|f| f.project.root.display().to_string())
                .collect::<Vec<_>>()
                .join(", "),
        }
        .into()),
    }
}

/// Re-register every project directory and its sessions from the
/// authoritative project files. Projects owned by a running process are
/// skipped; their owner publishes its own rows.
pub fn recover_catalog(layout: &StorageLayout) -> Result<usize> {
    let Ok(entries) = std::fs::read_dir(&layout.projects_root) else {
        return Ok(0);
    };
    let catalog = layout.catalog();
    let mut recovered = 0;
    for dir in entries.flatten().map(|e| e.path()).filter(|p| p.is_dir()) {
        let Some(meta) = read_project_meta(&dir) else {
            continue;
        };
        let entry = ProjectEntry {
            db_path: dir.join(PROJECT_DB_FILE_NAME),
            project_id: meta.project_id,
            root: meta.root,
        };
        if !entry.db_path.exists() {
            continue;
        }
        let Ok(_owner) = acquire_owner_lock(&dir, &entry.db_path) else {
            continue;
        };
        let persistence = Persistence::new(&entry.db_path)?;
        let sessions = persistence.list_session_records()?;
        drop(persistence);
        catalog.sync_project_sessions(&entry, &sessions)?;
        recovered += 1;
    }
    Ok(recovered)
}

fn find_project_meta_by_root(layout: &StorageLayout, root: &Path) -> Option<String> {
    std::fs::read_dir(&layout.projects_root)
        .ok()?
        .flatten()
        .filter_map(|e| read_project_meta(&e.path()))
        .find(|meta| meta.root == root)
        .map(|meta| meta.project_id)
}

fn read_project_meta(dir: &Path) -> Option<ProjectMeta> {
    let text = std::fs::read_to_string(dir.join(PROJECT_META_FILE_NAME)).ok()?;
    let meta: ProjectMeta = serde_json::from_str(&text).ok()?;
    (dir.file_name()?.to_str()? == meta.project_id).then_some(meta)
}

fn write_project_meta(dir: &Path, entry: &ProjectEntry) -> Result<()> {
    if let Some(existing) = read_project_meta(dir) {
        if existing.root == entry.root {
            return Ok(());
        }
    }
    let meta = ProjectMeta {
        project_id: entry.project_id.clone(),
        root: entry.root.clone(),
    };
    let tmp = dir.join(format!(
        ".{PROJECT_META_FILE_NAME}.{}.tmp",
        std::process::id()
    ));
    {
        let mut file = File::create(&tmp)?;
        file.write_all(serde_json::to_string_pretty(&meta)?.as_bytes())?;
        file.sync_all()?;
    }
    std::fs::rename(&tmp, dir.join(PROJECT_META_FILE_NAME)).context("writing project metadata")
}

fn acquire_owner_lock(dir: &Path, db_path: &Path) -> Result<File> {
    let path = dir.join(OWNER_LOCK_FILE_NAME);
    let mut file = OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(&path)
        .with_context(|| format!("opening {}", path.display()))?;
    match file.try_lock() {
        Ok(()) => {},
        Err(std::fs::TryLockError::WouldBlock) => {
            let mut holder = String::new();
            let _ = file.read_to_string(&mut holder);
            let holder = holder.trim();
            return Err(StorageError::ProjectInUse {
                db: db_path.to_path_buf(),
                holder: if holder.is_empty() {
                    "owner unknown".into()
                } else {
                    holder.to_string()
                },
            }
            .into());
        },
        Err(std::fs::TryLockError::Error(e)) => {
            return Err(anyhow::Error::new(e).context("locking project database"));
        },
    }
    file.set_len(0)?;
    let host = hostname::get()
        .ok()
        .and_then(|h| h.into_string().ok())
        .unwrap_or_else(|| "unknown".into());
    write!(file, "pid {} on {host}", std::process::id())?;
    file.flush()?;
    Ok(file)
}

enum LockFailure {
    Busy,
    Io(std::io::Error),
}

fn acquire_lock(path: &Path, timeout: Duration) -> std::result::Result<File, LockFailure> {
    let file = OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(path)
        .map_err(LockFailure::Io)?;
    let deadline = Instant::now() + timeout;
    loop {
        match file.try_lock() {
            Ok(()) => return Ok(file),
            Err(std::fs::TryLockError::WouldBlock) if Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(20));
            },
            Err(std::fs::TryLockError::WouldBlock) => return Err(LockFailure::Busy),
            Err(std::fs::TryLockError::Error(e)) => return Err(LockFailure::Io(e)),
        }
    }
}

fn create_private_dir(dir: &Path) -> Result<()> {
    std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        // Project data can contain conversation history; keep it owner-only.
        let in_projects = dir.ends_with("projects")
            || dir
                .parent()
                .is_some_and(|parent| parent.ends_with("projects"));
        if in_projects {
            std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))?;
        }
    }
    Ok(())
}
/// Whether a DuckDB error reports that another process holds the file.
pub fn is_duckdb_lock_error(message: &str) -> bool {
    message.contains("Could not set lock") || message.contains("Conflicting lock")
}

/// Quote a string for POSIX shells.
pub fn shell_quote(value: &str) -> String {
    if !value.is_empty()
        && value.chars().all(|c| {
            c.is_ascii_alphanumeric()
                || matches!(c, '-' | '_' | '.' | '/' | ':' | '=' | '@' | '+' | ',')
        })
    {
        return value.to_string();
    }
    format!("'{}'", value.replace('\'', "'\\''"))
}

/// The command that resumes a session, including an explicit config path.
pub fn resume_command(session_id: &str, config_path: Option<&Path>) -> String {
    let mut cmd = String::from("spec-ai");
    if let Some(config) = config_path {
        let config = config
            .canonicalize()
            .unwrap_or_else(|_| config.to_path_buf());
        cmd.push_str(" --config ");
        cmd.push_str(&shell_quote(&config.to_string_lossy()));
    }
    cmd.push_str(" resume ");
    cmd.push_str(&shell_quote(session_id));
    cmd
}

// ---------- One-time reset of the old single-file layout ----------

/// What the reset will do with one candidate file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ResetStatus {
    /// An unused old-layout spec-ai database that will be deleted.
    Delete,
    /// Kept because it is open in another process.
    InUse,
    /// Kept because it is not an old-layout spec-ai database.
    Skip(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResetCandidate {
    pub path: PathBuf,
    /// Write-ahead log beside the database, when present.
    pub wal: Option<PathBuf>,
    pub status: ResetStatus,
}

/// Database files used by earlier spec-ai releases and sample configs.
pub fn legacy_default_paths() -> Vec<PathBuf> {
    [
        "~/.spec-ai/demo-agent_data.db",
        "~/.spec-ai/agent_data.duckdb",
        "~/.spec-ai/agent_data.db",
        "~/.agent_cli/agent_data.duckdb",
        "spec-ai.duckdb",
    ]
    .iter()
    .filter_map(|p| expand_tilde(Path::new(p)).ok())
    .collect()
}

/// Inspect candidate files without changing anything. Missing files are omitted.
pub fn plan_storage_reset(layout: &StorageLayout, extra: &[PathBuf]) -> Vec<ResetCandidate> {
    let mut paths: Vec<PathBuf> = vec![layout.catalog_path.clone()];
    paths.extend(extra.iter().cloned());
    paths.extend(legacy_default_paths());
    let mut seen = std::collections::HashSet::new();
    let cwd = std::env::current_dir().unwrap_or_default();
    paths
        .into_iter()
        .filter_map(|p| expand_tilde(&p).ok())
        .map(|p| if p.is_relative() { cwd.join(p) } else { p })
        .filter(|p| p.exists() || std::fs::symlink_metadata(p).is_ok())
        .filter(|p| seen.insert(p.canonicalize().unwrap_or_else(|_| p.clone())))
        .map(|path| inspect_reset_candidate(layout, path))
        .collect()
}

fn inspect_reset_candidate(layout: &StorageLayout, path: PathBuf) -> ResetCandidate {
    let mut wal_name = path.file_name().unwrap_or_default().to_os_string();
    wal_name.push(".wal");
    let wal = Some(path.with_file_name(wal_name)).filter(|w| w.is_file());
    let status = classify_reset_candidate(layout, &path);
    ResetCandidate { path, wal, status }
}

fn classify_reset_candidate(layout: &StorageLayout, path: &Path) -> ResetStatus {
    let skip = |why: &str| ResetStatus::Skip(why.to_string());
    let Ok(meta) = std::fs::symlink_metadata(path) else {
        return skip("cannot read file metadata");
    };
    if !meta.file_type().is_file() {
        return skip("not a regular file");
    }
    if let Ok(canonical) = path.canonicalize() {
        let projects = layout
            .projects_root
            .canonicalize()
            .unwrap_or_else(|_| layout.projects_root.clone());
        if canonical.starts_with(projects) {
            return skip("belongs to the current project storage");
        }
    }
    let mut header = [0u8; 12];
    match File::open(path).and_then(|mut f| f.read_exact(&mut header)) {
        Ok(()) if &header[8..12] == b"DUCK" => {},
        _ => return skip("not a DuckDB database"),
    }
    let config = match duckdb::Config::default().access_mode(duckdb::AccessMode::ReadOnly) {
        Ok(config) => config,
        Err(e) => return ResetStatus::Skip(format!("cannot configure inspection: {e}")),
    };
    let conn = match Connection::open_with_flags(path, config) {
        Ok(conn) => conn,
        Err(e) if is_duckdb_lock_error(&e.to_string()) => return ResetStatus::InUse,
        Err(e) => return ResetStatus::Skip(format!("cannot open: {e}")),
    };
    let tables: Vec<String> = conn
        .prepare("SELECT table_name FROM information_schema.tables")
        .and_then(|mut stmt| {
            stmt.query_map([], |row| row.get::<_, String>(0))?
                .collect::<duckdb::Result<Vec<_>>>()
        })
        .unwrap_or_default();
    let has = |t: &str| tables.iter().any(|name| name == t);
    if has("catalog_projects") {
        return skip("already a project-layout session catalog");
    }
    if !(has("schema_migrations") && has("messages")) {
        return skip("not a spec-ai database");
    }
    ResetStatus::Delete
}

/// Delete the files a plan marked for deletion, re-checking each first.
/// Returns the removed paths (databases and their WAL files).
pub fn execute_storage_reset(
    layout: &StorageLayout,
    plan: &[ResetCandidate],
) -> Result<Vec<PathBuf>> {
    let mut removed = Vec::new();
    for candidate in plan.iter().filter(|c| c.status == ResetStatus::Delete) {
        let fresh = inspect_reset_candidate(layout, candidate.path.clone());
        match fresh.status {
            ResetStatus::Delete => {},
            ResetStatus::InUse => anyhow::bail!(
                "{} is now in use by another process; nothing further was deleted",
                candidate.path.display()
            ),
            ResetStatus::Skip(why) => anyhow::bail!(
                "{} changed since it was inspected ({why}); nothing further was deleted",
                candidate.path.display()
            ),
        }
        std::fs::remove_file(&fresh.path)
            .with_context(|| format!("deleting {}", fresh.path.display()))?;
        removed.push(fresh.path.clone());
        // Inspection opens the database, which can replay and drop its WAL, so
        // the WAL seen at planning time may already be gone.
        let wal = fresh.wal.or_else(|| candidate.wal.clone());
        if let Some(wal) = wal {
            match std::fs::remove_file(&wal) {
                Ok(()) => {},
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {},
                Err(e) => return Err(e).with_context(|| format!("deleting {}", wal.display())),
            }
            removed.push(wal);
        }
    }
    Ok(removed)
}

#[cfg(test)]
mod tests;
