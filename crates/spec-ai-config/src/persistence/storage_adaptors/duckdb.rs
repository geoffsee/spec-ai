//! DuckDB storage backend implementation.

use anyhow::{Context, Result};
use async_trait::async_trait;
use chrono::{DateTime, Utc};
use directories::BaseDirs;
use duckdb::{Connection, params};
use spec_ai_knowledge_graph::KnowledgeGraphStore;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use crate::persistence::migrations;
use crate::persistence::repositories::{
    DuckDBGraphRepository, DuckDBGraphSyncRepository, DuckDBMemoryRepository, DuckDBMeshRepository,
    DuckDBMessageRepository, DuckDBNeocortexTelemetryRepository, DuckDBPolicyRepository,
    DuckDBToolLogRepository, DuckDBTranscriptionRepository, GraphRepository, GraphSyncRepository,
    MemoryRepository, MeshRepository, MessageRepository, NeocortexTelemetryRepository,
    PolicyRepository, StorageBackend, ToolLogRepository, TranscriptionRepository,
};
use crate::persistence::storage_adaptors::query::QueryExecutor;

/// DuckDB storage backend that implements the `StorageBackend` trait.
pub struct DuckDBStorageBackend {
    executor: QueryExecutor,
    instance_id: String,
    kg_store: KnowledgeGraphStore,
    message_repo: DuckDBMessageRepository,
    memory_repo: DuckDBMemoryRepository,
    graph_repo: DuckDBGraphRepository,
    graph_sync_repo: DuckDBGraphSyncRepository,
    mesh_repo: DuckDBMeshRepository,
    neocortex_telemetry_repo: DuckDBNeocortexTelemetryRepository,
    policy_repo: DuckDBPolicyRepository,
    tool_log_repo: DuckDBToolLogRepository,
    transcription_repo: DuckDBTranscriptionRepository,
}

impl DuckDBStorageBackend {
    /// Create or open the database at the provided path and run migrations.
    pub fn new<P: AsRef<Path>>(db_path: P) -> Result<Self> {
        Self::with_instance_id(db_path, generate_instance_id())
    }

    /// Create with a specific instance_id.
    pub fn with_instance_id<P: AsRef<Path>>(db_path: P, instance_id: String) -> Result<Self> {
        let db_path = expand_tilde(db_path.as_ref())?;
        if let Some(dir) = db_path.parent() {
            std::fs::create_dir_all(dir).context("creating DB directory")?;
        }
        let conn = Connection::open(&db_path).context("opening DuckDB")?;
        migrations::run(&conn).context("running migrations")?;
        let conn_arc = Arc::new(Mutex::new(conn));

        let executor = QueryExecutor::new(conn_arc.clone());
        let kg_store = KnowledgeGraphStore::new(conn_arc.clone(), instance_id.clone());

        let message_repo = DuckDBMessageRepository::new(executor.clone());
        let memory_repo = DuckDBMemoryRepository::new(executor.clone());
        let graph_repo = DuckDBGraphRepository::new(executor.clone(), kg_store.clone());
        let graph_sync_repo = DuckDBGraphSyncRepository::new(executor.clone(), kg_store.clone());
        let mesh_repo = DuckDBMeshRepository::new(executor.clone());
        let neocortex_telemetry_repo = DuckDBNeocortexTelemetryRepository::new(executor.clone());
        let policy_repo = DuckDBPolicyRepository::new(executor.clone());
        let tool_log_repo = DuckDBToolLogRepository::new(executor.clone());
        let transcription_repo = DuckDBTranscriptionRepository::new(executor.clone());

        Ok(Self {
            executor,
            instance_id,
            kg_store,
            message_repo,
            memory_repo,
            graph_repo,
            graph_sync_repo,
            mesh_repo,
            neocortex_telemetry_repo,
            policy_repo,
            tool_log_repo,
            transcription_repo,
        })
    }

    /// Get the instance ID for this storage backend.
    pub fn instance_id(&self) -> &str {
        &self.instance_id
    }

    /// Get direct access to the KnowledgeGraphStore.
    pub fn knowledge_graph_store(&self) -> &KnowledgeGraphStore {
        &self.kg_store
    }

    /// Get the query executor for direct SQL execution.
    pub fn executor(&self) -> &QueryExecutor {
        &self.executor
    }

    /// Get the underlying database connection.
    pub fn connection(&self) -> Arc<Mutex<Connection>> {
        self.executor.connection().clone()
    }
}

#[async_trait]
impl StorageBackend for DuckDBStorageBackend {
    type MessageRepo = DuckDBMessageRepository;
    type MemoryRepo = DuckDBMemoryRepository;
    type GraphRepo = DuckDBGraphRepository;
    type GraphSyncRepo = DuckDBGraphSyncRepository;
    type MeshRepo = DuckDBMeshRepository;
    type NeocortexTelemetryRepo = DuckDBNeocortexTelemetryRepository;
    type PolicyRepo = DuckDBPolicyRepository;
    type ToolLogRepo = DuckDBToolLogRepository;
    type TranscriptionRepo = DuckDBTranscriptionRepository;

    fn message_repository(&self) -> &Self::MessageRepo {
        &self.message_repo
    }

    fn memory_repository(&self) -> &Self::MemoryRepo {
        &self.memory_repo
    }

    fn graph_repository(&self) -> &Self::GraphRepo {
        &self.graph_repo
    }

    fn graph_sync_repository(&self) -> &Self::GraphSyncRepo {
        &self.graph_sync_repo
    }

    fn mesh_repository(&self) -> &Self::MeshRepo {
        &self.mesh_repo
    }

    fn neocortex_telemetry_repository(&self) -> &Self::NeocortexTelemetryRepo {
        &self.neocortex_telemetry_repo
    }

    fn policy_repository(&self) -> &Self::PolicyRepo {
        &self.policy_repo
    }

    fn tool_log_repository(&self) -> &Self::ToolLogRepo {
        &self.tool_log_repo
    }

    fn transcription_repository(&self) -> &Self::TranscriptionRepo {
        &self.transcription_repo
    }

    async fn checkpoint(&self) -> Result<()> {
        let conn = self.executor.connection();
        let conn_guard = conn.lock().expect("database connection mutex poisoned");
        conn_guard
            .execute_batch("CHECKPOINT;")
            .context("checkpointing database")
    }
}

/// Create or open the default database at ~/.spec-ai/agent_data.duckdb
pub fn new_default() -> Result<DuckDBStorageBackend> {
    let base = BaseDirs::new().context("base directories not available")?;
    let path = base.home_dir().join(".agent_cli").join("agent_data.duckdb");
    DuckDBStorageBackend::new(path)
}

/// Generate a unique instance ID based on hostname and UUID v7.
fn generate_instance_id() -> String {
    let hostname = hostname::get()
        .ok()
        .and_then(|h| h.into_string().ok())
        .unwrap_or_else(|| "unknown".to_string());
    let uuid = uuid::Uuid::new_v7(uuid::Timestamp::now(uuid::NoContext));
    format!("{}-{}", hostname, uuid)
}

/// Expand tilde in path to home directory.
pub fn expand_tilde(path: &Path) -> Result<PathBuf> {
    let path_str = path.to_string_lossy();
    if path_str == "~" {
        let base = BaseDirs::new().context("base directories not available")?;
        Ok(base.home_dir().to_path_buf())
    } else if let Some(stripped) = path_str.strip_prefix("~/") {
        let base = BaseDirs::new().context("base directories not available")?;
        Ok(base.home_dir().join(stripped))
    } else {
        Ok(path.to_path_buf())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    #[test]
    fn expands_home_directory_prefix() {
        let base = BaseDirs::new().expect("home directory available");
        let expected = base.home_dir().join("demo.db");
        let result = expand_tilde(Path::new("~/demo.db")).expect("path expansion succeeds");
        assert_eq!(result, expected);
    }

    #[test]
    fn leaves_regular_paths_unchanged() {
        let input = Path::new("relative/path.db");
        let result = expand_tilde(input).expect("path expansion succeeds");
        assert_eq!(result, input);
    }

    #[test]
    fn duckdb_storage_backend_creation() -> Result<()> {
        let backend = DuckDBStorageBackend::new(":memory:")?;
        assert!(!backend.instance_id().is_empty());
        Ok(())
    }
}
