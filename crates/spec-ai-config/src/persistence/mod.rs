//! Persistence layer for spec-ai.
//!
//! This module provides a high-level `Persistence` API for storing and retrieving
//! agent data (messages, memory vectors, graph data, transcriptions, etc.).
//! The implementation uses a trait-based repository pattern with a DuckDB backend,
//! allowing the storage backend to be swapped in the future.

pub mod a2a;
pub mod checkpoints;
pub mod compactions;
pub mod export;
pub mod goals;
pub mod jobs;
pub mod migrations;
pub mod models;
pub mod repositories;
pub mod sessions;
pub mod storage;
pub mod storage_adaptors;
pub mod usage;

pub use models::{
    ChangelogEntry, GraphEdge, GraphNode, GraphPath, GraphQuery, GraphQueryResult,
    GraphQueryReturnType, GraphSyncConfig, MemoryVector, MeshMessageRecord, Message, MessageRole,
    NeocortexTelemetry, PolicyEntry, SyncStateRecord, SyncedEdgeRecord, SyncedNodeRecord, ToolLog,
    Transcription,
};
pub use repositories::{
    GraphRepository, GraphSyncRepository, MemoryRepository, MeshRepository, MessageRepository,
    NeocortexTelemetryRepository, NeocortexTelemetryStats, PolicyRepository, StorageBackend,
    ToolLogRepository, TranscriptionRepository,
};
pub use storage_adaptors::duckdb::{DuckDBStorageBackend, new_default};

use chrono::{DateTime, Utc};

/// High-level persistence facade that provides a synchronous API over the
/// asynchronous repository traits.
///
/// This maintains backward compatibility with existing code while delegating
/// to the trait-based repository implementations.
#[derive(Clone)]
pub struct Persistence {
    backend: std::sync::Arc<DuckDBStorageBackend>,
    project_owner: Option<std::sync::Arc<std::fs::File>>,
    project_storage_dir: Option<std::path::PathBuf>,
    project_root: Option<std::path::PathBuf>,
    /// Goal that owns the model calls recorded through this handle. Clones made
    /// for a goal controller carry the tag; the interactive handle does not.
    goal_tag: Option<String>,
}

impl std::fmt::Debug for Persistence {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Persistence")
            .field("instance_id", &self.instance_id())
            .finish_non_exhaustive()
    }
}

impl Persistence {
    /// Create or open the database at the provided path and run migrations.
    pub fn new<P: AsRef<std::path::Path>>(db_path: P) -> anyhow::Result<Self> {
        let backend = DuckDBStorageBackend::new(db_path)?;
        Ok(Self {
            backend: std::sync::Arc::new(backend),
            project_owner: None,
            project_storage_dir: None,
            project_root: None,
            goal_tag: None,
        })
    }

    /// Create with a specific instance_id.
    pub fn with_instance_id<P: AsRef<std::path::Path>>(
        db_path: P,
        instance_id: String,
    ) -> anyhow::Result<Self> {
        let _span = tracing::info_span!("db.open", db.system = "duckdb").entered();
        let backend = DuckDBStorageBackend::with_instance_id(db_path, instance_id)?;
        Ok(Self {
            backend: std::sync::Arc::new(backend),
            project_owner: None,
            project_storage_dir: None,
            project_root: None,
            goal_tag: None,
        })
    }

    /// Keep project ownership until every persistence clone has been dropped.
    pub(super) fn hold_project_owner(
        &mut self,
        owner: std::sync::Arc<std::fs::File>,
        dir: std::path::PathBuf,
        root: std::path::PathBuf,
    ) {
        self.project_owner = Some(owner);
        self.project_storage_dir = Some(dir);
        self.project_root = Some(root);
    }

    pub fn project_storage_dir(&self) -> Option<&std::path::Path> {
        self.project_storage_dir.as_deref()
    }

    /// Canonical root of the project this database belongs to, when opened
    /// through project storage.
    pub fn project_root(&self) -> Option<&std::path::Path> {
        self.project_root.as_deref()
    }

    /// A handle whose model usage is attributed to `goal_id`.
    pub fn tagged_for_goal(&self, goal_id: impl Into<String>) -> Self {
        Self {
            goal_tag: Some(goal_id.into()),
            ..self.clone()
        }
    }

    /// Goal this handle attributes model usage to.
    pub fn goal_tag(&self) -> Option<&str> {
        self.goal_tag.as_deref()
    }

    /// Get the instance ID for this persistence instance.
    pub fn instance_id(&self) -> &str {
        self.backend.instance_id()
    }

    /// Get direct access to the KnowledgeGraphStore for Phase 2+ consumer migration.
    pub fn graph_store(&self) -> &spec_ai_knowledge_graph::KnowledgeGraphStore {
        self.backend.knowledge_graph_store()
    }

    /// Checkpoint the database to ensure all WAL data is written to the main database file.
    /// Call this before shutdown to ensure clean database state.
    pub fn checkpoint(&self) -> anyhow::Result<()> {
        // CFG08: checkpoint duration under load / shutdown durability.
        let started = std::time::Instant::now();
        // Run the async checkpoint in a blocking context since this is a sync API
        let rt = tokio::runtime::Handle::try_current().ok();
        let result = match rt {
            Some(handle) => block_on_handle(&handle, self.backend.checkpoint()),
            None => {
                let rt = tokio::runtime::Runtime::new()?;
                rt.block_on(self.backend.checkpoint())
            },
        };
        spec_ai_otel::instrument::record_histogram(
            "db.checkpoint",
            started.elapsed().as_secs_f64() * 1000.0,
            &[
                spec_ai_otel::KeyValue::new("db.system", "duckdb"),
                spec_ai_otel::KeyValue::new(
                    "outcome",
                    if result.is_ok() { "success" } else { "error" },
                ),
            ],
        );
        result
    }

    /// Creates or opens the default database at ~/.spec-ai/agent_data.duckdb
    pub fn new_default() -> anyhow::Result<Self> {
        let backend = new_default()?;
        Ok(Self {
            backend: std::sync::Arc::new(backend),
            project_owner: None,
            project_storage_dir: None,
            project_root: None,
            goal_tag: None,
        })
    }

    /// Execute a function with exclusive access to the pooled database connection.
    pub fn with_conn<F, R>(&self, f: F) -> R
    where
        F: FnOnce(&mut duckdb::Connection) -> R,
    {
        let conn_arc = self.backend.connection();
        let mut conn = conn_arc.lock().expect("database connection mutex poisoned");
        f(&mut conn)
    }

    // ---------- Messages ----------

    /// Insert a new message and return its ID.
    pub fn insert_message(
        &self,
        session_id: &str,
        role: MessageRole,
        content: &str,
    ) -> anyhow::Result<i64> {
        let started = std::time::Instant::now();
        let result = self.insert_message_impl(session_id, role, content);
        if result.is_ok() {
            let _ = self.touch_session(session_id);
        }
        spec_ai_otel::instrument::record_histogram(
            "db.messages",
            started.elapsed().as_secs_f64() * 1000.0,
            &db_attrs("insert", &result),
        );
        result
    }

    fn insert_message_impl(
        &self,
        session_id: &str,
        role: MessageRole,
        content: &str,
    ) -> anyhow::Result<i64> {
        let rt = tokio::runtime::Handle::try_current().ok();
        match rt {
            Some(handle) => block_on_handle(
                &handle,
                self.backend
                    .message_repository()
                    .insert_message(session_id, role, content),
            ),
            None => {
                let rt = tokio::runtime::Runtime::new()?;
                rt.block_on(
                    self.backend
                        .message_repository()
                        .insert_message(session_id, role, content),
                )
            },
        }
    }

    /// List messages for a session, most recent first, up to `limit`.
    pub fn list_messages(&self, session_id: &str, limit: i64) -> anyhow::Result<Vec<Message>> {
        let started = std::time::Instant::now();
        let result = self.list_messages_impl(session_id, limit);
        spec_ai_otel::instrument::record_histogram(
            "db.messages",
            started.elapsed().as_secs_f64() * 1000.0,
            &db_attrs("list", &result),
        );
        result
    }

    fn list_messages_impl(&self, session_id: &str, limit: i64) -> anyhow::Result<Vec<Message>> {
        let rt = tokio::runtime::Handle::try_current().ok();
        match rt {
            Some(handle) => block_on_handle(
                &handle,
                self.backend
                    .message_repository()
                    .list_messages(session_id, limit),
            ),
            None => {
                let rt = tokio::runtime::Runtime::new()?;
                rt.block_on(
                    self.backend
                        .message_repository()
                        .list_messages(session_id, limit),
                )
            },
        }
    }

    /// Get a single message by ID.
    pub fn get_message(&self, message_id: i64) -> anyhow::Result<Option<Message>> {
        let rt = tokio::runtime::Handle::try_current().ok();
        match rt {
            Some(handle) => block_on_handle(
                &handle,
                self.backend.message_repository().get_message(message_id),
            ),
            None => {
                let rt = tokio::runtime::Runtime::new()?;
                rt.block_on(self.backend.message_repository().get_message(message_id))
            },
        }
    }

    /// Simple pruning by keeping only the most recent `keep_latest` messages.
    pub fn prune_messages(&self, session_id: &str, keep_latest: i64) -> anyhow::Result<u64> {
        let started = std::time::Instant::now();
        let result = self.prune_messages_impl(session_id, keep_latest);
        spec_ai_otel::instrument::record_histogram(
            "db.messages",
            started.elapsed().as_secs_f64() * 1000.0,
            &db_attrs("prune", &result),
        );
        result
    }

    fn prune_messages_impl(&self, session_id: &str, keep_latest: i64) -> anyhow::Result<u64> {
        let rt = tokio::runtime::Handle::try_current().ok();
        match rt {
            Some(handle) => block_on_handle(
                &handle,
                self.backend
                    .message_repository()
                    .prune_messages(session_id, keep_latest),
            ),
            None => {
                let rt = tokio::runtime::Runtime::new()?;
                rt.block_on(
                    self.backend
                        .message_repository()
                        .prune_messages(session_id, keep_latest),
                )
            },
        }
    }

    // ---------- Memory Vectors ----------

    /// Insert a memory vector without a model tag and return its ID.
    pub fn insert_memory_vector(
        &self,
        session_id: &str,
        message_id: Option<i64>,
        embedding: &[f32],
    ) -> anyhow::Result<i64> {
        self.insert_memory_vector_for_model(session_id, message_id, embedding, None)
    }

    /// Insert a memory vector tagged with the producing embedding model identifier and return its ID.
    pub fn insert_memory_vector_for_model(
        &self,
        session_id: &str,
        message_id: Option<i64>,
        embedding: &[f32],
        embedding_model: Option<&str>,
    ) -> anyhow::Result<i64> {
        let started = std::time::Instant::now();
        let result =
            self.insert_memory_vector_impl(session_id, message_id, embedding, embedding_model);
        spec_ai_otel::instrument::record_histogram(
            "db.memory",
            started.elapsed().as_secs_f64() * 1000.0,
            &db_attrs("insert", &result),
        );
        result
    }

    fn insert_memory_vector_impl(
        &self,
        session_id: &str,
        message_id: Option<i64>,
        embedding: &[f32],
        embedding_model: Option<&str>,
    ) -> anyhow::Result<i64> {
        let rt = tokio::runtime::Handle::try_current().ok();
        match rt {
            Some(handle) => block_on_handle(
                &handle,
                self.backend.memory_repository().insert_memory_vector(
                    session_id,
                    message_id,
                    embedding,
                    embedding_model,
                ),
            ),
            None => {
                let rt = tokio::runtime::Runtime::new()?;
                rt.block_on(self.backend.memory_repository().insert_memory_vector(
                    session_id,
                    message_id,
                    embedding,
                    embedding_model,
                ))
            },
        }
    }

    /// Recall top-k memory vectors by cosine similarity to query embedding.
    pub fn recall_top_k(
        &self,
        session_id: &str,
        query_embedding: &[f32],
        k: usize,
    ) -> anyhow::Result<Vec<(MemoryVector, f32)>> {
        self.recall_top_k_for_model(session_id, query_embedding, k, None)
    }

    /// Recall top-k memory vectors scoped to `embedding_model` (preventing cross-model comparisons).
    pub fn recall_top_k_for_model(
        &self,
        session_id: &str,
        query_embedding: &[f32],
        k: usize,
        embedding_model: Option<&str>,
    ) -> anyhow::Result<Vec<(MemoryVector, f32)>> {
        let started = std::time::Instant::now();
        let result = self.recall_top_k_impl(session_id, query_embedding, k, embedding_model);
        spec_ai_otel::instrument::record_histogram(
            "db.memory",
            started.elapsed().as_secs_f64() * 1000.0,
            &db_attrs("recall", &result),
        );
        result
    }

    fn recall_top_k_impl(
        &self,
        session_id: &str,
        query_embedding: &[f32],
        k: usize,
        embedding_model: Option<&str>,
    ) -> anyhow::Result<Vec<(MemoryVector, f32)>> {
        let rt = tokio::runtime::Handle::try_current().ok();
        match rt {
            Some(handle) => block_on_handle(
                &handle,
                self.backend.memory_repository().recall_top_k(
                    session_id,
                    query_embedding,
                    k,
                    embedding_model,
                ),
            ),
            None => {
                let rt = tokio::runtime::Runtime::new()?;
                rt.block_on(self.backend.memory_repository().recall_top_k(
                    session_id,
                    query_embedding,
                    k,
                    embedding_model,
                ))
            },
        }
    }

    /// List up to `limit` recent non-empty messages in `session_id` that do not yet have a
    /// `memory_vectors` row tagged with `embedding_model`, ordered most recent first.
    pub fn list_messages_missing_embedding_for_model(
        &self,
        session_id: &str,
        embedding_model: &str,
        limit: usize,
    ) -> anyhow::Result<Vec<Message>> {
        let started = std::time::Instant::now();
        let result =
            self.list_messages_missing_embedding_for_model_impl(session_id, embedding_model, limit);
        spec_ai_otel::instrument::record_histogram(
            "db.memory",
            started.elapsed().as_secs_f64() * 1000.0,
            &db_attrs("list_missing_embeddings", &result),
        );
        result
    }

    fn list_messages_missing_embedding_for_model_impl(
        &self,
        session_id: &str,
        embedding_model: &str,
        limit: usize,
    ) -> anyhow::Result<Vec<Message>> {
        let rt = tokio::runtime::Handle::try_current().ok();
        match rt {
            Some(handle) => block_on_handle(
                &handle,
                self.backend
                    .memory_repository()
                    .list_messages_missing_embedding_for_model(session_id, embedding_model, limit),
            ),
            None => {
                let rt = tokio::runtime::Runtime::new()?;
                rt.block_on(
                    self.backend
                        .memory_repository()
                        .list_messages_missing_embedding_for_model(
                            session_id,
                            embedding_model,
                            limit,
                        ),
                )
            },
        }
    }

    /// List known session IDs ordered by most recent activity.
    pub fn list_sessions(&self) -> anyhow::Result<Vec<String>> {
        let rt = tokio::runtime::Handle::try_current().ok();
        match rt {
            Some(handle) => {
                block_on_handle(&handle, self.backend.memory_repository().list_sessions())
            },
            None => {
                let rt = tokio::runtime::Runtime::new()?;
                rt.block_on(self.backend.memory_repository().list_sessions())
            },
        }
    }

    // ---------- Tool Log ----------

    /// Log a tool execution and return its ID.
    pub fn log_tool(
        &self,
        session_id: &str,
        agent: &str,
        run_id: &str,
        tool_name: &str,
        arguments: &serde_json::Value,
        result: &serde_json::Value,
        success: bool,
        error: Option<&str>,
    ) -> anyhow::Result<i64> {
        let started = std::time::Instant::now();
        let result = self.log_tool_impl(
            session_id, agent, run_id, tool_name, arguments, result, success, error,
        );
        spec_ai_otel::instrument::record_histogram(
            "db.tool_log",
            started.elapsed().as_secs_f64() * 1000.0,
            &db_attrs("log", &result),
        );
        result
    }

    fn log_tool_impl(
        &self,
        session_id: &str,
        agent: &str,
        run_id: &str,
        tool_name: &str,
        arguments: &serde_json::Value,
        result: &serde_json::Value,
        success: bool,
        error: Option<&str>,
    ) -> anyhow::Result<i64> {
        let rt = tokio::runtime::Handle::try_current().ok();
        match rt {
            Some(handle) => block_on_handle(
                &handle,
                self.backend.tool_log_repository().log_tool(
                    session_id, agent, run_id, tool_name, arguments, result, success, error,
                ),
            ),
            None => {
                let rt = tokio::runtime::Runtime::new()?;
                rt.block_on(self.backend.tool_log_repository().log_tool(
                    session_id, agent, run_id, tool_name, arguments, result, success, error,
                ))
            },
        }
    }

    // ---------- Policy Cache ----------

    /// Upsert a policy entry.
    pub fn policy_upsert(&self, key: &str, value: &serde_json::Value) -> anyhow::Result<()> {
        let rt = tokio::runtime::Handle::try_current().ok();
        match rt {
            Some(handle) => block_on_handle(
                &handle,
                self.backend.policy_repository().policy_upsert(key, value),
            ),
            None => {
                let rt = tokio::runtime::Runtime::new()?;
                rt.block_on(self.backend.policy_repository().policy_upsert(key, value))
            },
        }
    }

    /// Get a policy entry by key.
    pub fn policy_get(&self, key: &str) -> anyhow::Result<Option<PolicyEntry>> {
        let rt = tokio::runtime::Handle::try_current().ok();
        match rt {
            Some(handle) => {
                block_on_handle(&handle, self.backend.policy_repository().policy_get(key))
            },
            None => {
                let rt = tokio::runtime::Runtime::new()?;
                rt.block_on(self.backend.policy_repository().policy_get(key))
            },
        }
    }

    // ---------- Graph Node Operations ----------

    /// Insert a graph node and return its ID.
    pub fn insert_graph_node(
        &self,
        session_id: &str,
        node_type: spec_ai_knowledge_graph::NodeType,
        label: &str,
        properties: &serde_json::Value,
        embedding_id: Option<i64>,
    ) -> anyhow::Result<i64> {
        let rt = tokio::runtime::Handle::try_current().ok();
        match rt {
            Some(handle) => block_on_handle(
                &handle,
                self.backend.graph_repository().insert_graph_node(
                    session_id,
                    node_type,
                    label,
                    properties,
                    embedding_id,
                ),
            ),
            None => {
                let rt = tokio::runtime::Runtime::new()?;
                rt.block_on(self.backend.graph_repository().insert_graph_node(
                    session_id,
                    node_type,
                    label,
                    properties,
                    embedding_id,
                ))
            },
        }
    }

    /// Get a graph node by ID.
    pub fn get_graph_node(&self, node_id: i64) -> anyhow::Result<Option<GraphNode>> {
        let rt = tokio::runtime::Handle::try_current().ok();
        match rt {
            Some(handle) => block_on_handle(
                &handle,
                self.backend.graph_repository().get_graph_node(node_id),
            ),
            None => {
                let rt = tokio::runtime::Runtime::new()?;
                rt.block_on(self.backend.graph_repository().get_graph_node(node_id))
            },
        }
    }

    /// List graph nodes for a session with optional filters.
    pub fn list_graph_nodes(
        &self,
        session_id: &str,
        node_type: Option<spec_ai_knowledge_graph::NodeType>,
        limit: Option<i64>,
    ) -> anyhow::Result<Vec<GraphNode>> {
        let rt = tokio::runtime::Handle::try_current().ok();
        match rt {
            Some(handle) => block_on_handle(
                &handle,
                self.backend
                    .graph_repository()
                    .list_graph_nodes(session_id, node_type, limit),
            ),
            None => {
                let rt = tokio::runtime::Runtime::new()?;
                rt.block_on(
                    self.backend
                        .graph_repository()
                        .list_graph_nodes(session_id, node_type, limit),
                )
            },
        }
    }

    /// Count graph nodes for a session.
    pub fn count_graph_nodes(&self, session_id: &str) -> anyhow::Result<i64> {
        let rt = tokio::runtime::Handle::try_current().ok();
        match rt {
            Some(handle) => block_on_handle(
                &handle,
                self.backend
                    .graph_repository()
                    .count_graph_nodes(session_id),
            ),
            None => {
                let rt = tokio::runtime::Runtime::new()?;
                rt.block_on(
                    self.backend
                        .graph_repository()
                        .count_graph_nodes(session_id),
                )
            },
        }
    }

    /// Update a graph node's properties.
    pub fn update_graph_node(
        &self,
        node_id: i64,
        properties: &serde_json::Value,
    ) -> anyhow::Result<()> {
        let rt = tokio::runtime::Handle::try_current().ok();
        match rt {
            Some(handle) => block_on_handle(
                &handle,
                self.backend
                    .graph_repository()
                    .update_graph_node(node_id, properties),
            ),
            None => {
                let rt = tokio::runtime::Runtime::new()?;
                rt.block_on(
                    self.backend
                        .graph_repository()
                        .update_graph_node(node_id, properties),
                )
            },
        }
    }

    /// Delete a graph node.
    pub fn delete_graph_node(&self, node_id: i64) -> anyhow::Result<()> {
        let rt = tokio::runtime::Handle::try_current().ok();
        match rt {
            Some(handle) => block_on_handle(
                &handle,
                self.backend.graph_repository().delete_graph_node(node_id),
            ),
            None => {
                let rt = tokio::runtime::Runtime::new()?;
                rt.block_on(self.backend.graph_repository().delete_graph_node(node_id))
            },
        }
    }

    // ---------- Graph Edge Operations ----------

    /// Insert a graph edge and return its ID.
    pub fn insert_graph_edge(
        &self,
        session_id: &str,
        source_id: i64,
        target_id: i64,
        edge_type: spec_ai_knowledge_graph::EdgeType,
        predicate: Option<&str>,
        properties: Option<&serde_json::Value>,
        weight: f32,
    ) -> anyhow::Result<i64> {
        let rt = tokio::runtime::Handle::try_current().ok();
        match rt {
            Some(handle) => block_on_handle(
                &handle,
                self.backend.graph_repository().insert_graph_edge(
                    session_id, source_id, target_id, edge_type, predicate, properties, weight,
                ),
            ),
            None => {
                let rt = tokio::runtime::Runtime::new()?;
                rt.block_on(self.backend.graph_repository().insert_graph_edge(
                    session_id, source_id, target_id, edge_type, predicate, properties, weight,
                ))
            },
        }
    }

    /// Get a graph edge by ID.
    pub fn get_graph_edge(&self, edge_id: i64) -> anyhow::Result<Option<GraphEdge>> {
        let rt = tokio::runtime::Handle::try_current().ok();
        match rt {
            Some(handle) => block_on_handle(
                &handle,
                self.backend.graph_repository().get_graph_edge(edge_id),
            ),
            None => {
                let rt = tokio::runtime::Runtime::new()?;
                rt.block_on(self.backend.graph_repository().get_graph_edge(edge_id))
            },
        }
    }

    /// List graph edges for a session with optional filters.
    pub fn list_graph_edges(
        &self,
        session_id: &str,
        source_id: Option<i64>,
        target_id: Option<i64>,
    ) -> anyhow::Result<Vec<GraphEdge>> {
        let rt = tokio::runtime::Handle::try_current().ok();
        match rt {
            Some(handle) => block_on_handle(
                &handle,
                self.backend
                    .graph_repository()
                    .list_graph_edges(session_id, source_id, target_id),
            ),
            None => {
                let rt = tokio::runtime::Runtime::new()?;
                rt.block_on(
                    self.backend
                        .graph_repository()
                        .list_graph_edges(session_id, source_id, target_id),
                )
            },
        }
    }

    /// Count graph edges for a session.
    pub fn count_graph_edges(&self, session_id: &str) -> anyhow::Result<i64> {
        let rt = tokio::runtime::Handle::try_current().ok();
        match rt {
            Some(handle) => block_on_handle(
                &handle,
                self.backend
                    .graph_repository()
                    .count_graph_edges(session_id),
            ),
            None => {
                let rt = tokio::runtime::Runtime::new()?;
                rt.block_on(
                    self.backend
                        .graph_repository()
                        .count_graph_edges(session_id),
                )
            },
        }
    }

    /// Delete a graph edge.
    pub fn delete_graph_edge(&self, edge_id: i64) -> anyhow::Result<()> {
        let rt = tokio::runtime::Handle::try_current().ok();
        match rt {
            Some(handle) => block_on_handle(
                &handle,
                self.backend.graph_repository().delete_graph_edge(edge_id),
            ),
            None => {
                let rt = tokio::runtime::Runtime::new()?;
                rt.block_on(self.backend.graph_repository().delete_graph_edge(edge_id))
            },
        }
    }

    // ---------- Graph Traversal Operations ----------

    /// Find the shortest path between two nodes.
    pub fn find_shortest_path(
        &self,
        session_id: &str,
        source_id: i64,
        target_id: i64,
        max_hops: Option<usize>,
    ) -> anyhow::Result<Option<GraphPath>> {
        let rt = tokio::runtime::Handle::try_current().ok();
        match rt {
            Some(handle) => block_on_handle(
                &handle,
                self.backend
                    .graph_repository()
                    .find_shortest_path(session_id, source_id, target_id, max_hops),
            ),
            None => {
                let rt = tokio::runtime::Runtime::new()?;
                rt.block_on(
                    self.backend
                        .graph_repository()
                        .find_shortest_path(session_id, source_id, target_id, max_hops),
                )
            },
        }
    }

    /// Traverse neighbors of a node.
    pub fn traverse_neighbors(
        &self,
        session_id: &str,
        node_id: i64,
        direction: spec_ai_knowledge_graph::TraversalDirection,
        depth: usize,
    ) -> anyhow::Result<Vec<GraphNode>> {
        let rt = tokio::runtime::Handle::try_current().ok();
        match rt {
            Some(handle) => block_on_handle(
                &handle,
                self.backend
                    .graph_repository()
                    .traverse_neighbors(session_id, node_id, direction, depth),
            ),
            None => {
                let rt = tokio::runtime::Runtime::new()?;
                rt.block_on(
                    self.backend
                        .graph_repository()
                        .traverse_neighbors(session_id, node_id, direction, depth),
                )
            },
        }
    }

    /// Upsert a canonical graph node across all sessions in the project database.
    pub fn upsert_canonical_graph_node(
        &self,
        session_id: &str,
        node_type: spec_ai_knowledge_graph::NodeType,
        label: &str,
        canonical_key: &str,
        properties: &serde_json::Value,
        embedding_id: Option<i64>,
    ) -> anyhow::Result<i64> {
        let rt = tokio::runtime::Handle::try_current().ok();
        match rt {
            Some(handle) => block_on_handle(
                &handle,
                self.backend.graph_repository().upsert_canonical_graph_node(
                    session_id,
                    node_type,
                    label,
                    canonical_key,
                    properties,
                    embedding_id,
                ),
            ),
            None => {
                let rt = tokio::runtime::Runtime::new()?;
                rt.block_on(self.backend.graph_repository().upsert_canonical_graph_node(
                    session_id,
                    node_type,
                    label,
                    canonical_key,
                    properties,
                    embedding_id,
                ))
            },
        }
    }

    /// List graph nodes across all sessions in the project database.
    pub fn list_project_graph_nodes(
        &self,
        node_type: Option<spec_ai_knowledge_graph::NodeType>,
        limit: Option<i64>,
    ) -> anyhow::Result<Vec<GraphNode>> {
        let rt = tokio::runtime::Handle::try_current().ok();
        match rt {
            Some(handle) => block_on_handle(
                &handle,
                self.backend
                    .graph_repository()
                    .list_project_graph_nodes(node_type, limit),
            ),
            None => {
                let rt = tokio::runtime::Runtime::new()?;
                rt.block_on(
                    self.backend
                        .graph_repository()
                        .list_project_graph_nodes(node_type, limit),
                )
            },
        }
    }

    /// List graph nodes across all sessions in the project database filtered by labels.
    pub fn list_project_graph_nodes_by_labels(
        &self,
        node_type: Option<spec_ai_knowledge_graph::NodeType>,
        labels: &[&str],
        limit: Option<i64>,
    ) -> anyhow::Result<Vec<GraphNode>> {
        let rt = tokio::runtime::Handle::try_current().ok();
        match rt {
            Some(handle) => block_on_handle(
                &handle,
                self.backend
                    .graph_repository()
                    .list_project_graph_nodes_by_labels(node_type, labels, limit),
            ),
            None => {
                let rt = tokio::runtime::Runtime::new()?;
                rt.block_on(
                    self.backend
                        .graph_repository()
                        .list_project_graph_nodes_by_labels(node_type, labels, limit),
                )
            },
        }
    }

    /// Traverse project-wide neighbors returning `(node, hop_depth, edge_weight)`.
    pub fn traverse_project_neighbors(
        &self,
        node_id: i64,
        direction: spec_ai_knowledge_graph::TraversalDirection,
        depth: usize,
        max_nodes: usize,
    ) -> anyhow::Result<Vec<(GraphNode, usize, f32)>> {
        let rt = tokio::runtime::Handle::try_current().ok();
        match rt {
            Some(handle) => block_on_handle(
                &handle,
                self.backend
                    .graph_repository()
                    .traverse_project_neighbors(node_id, direction, depth, max_nodes),
            ),
            None => {
                let rt = tokio::runtime::Runtime::new()?;
                rt.block_on(
                    self.backend
                        .graph_repository()
                        .traverse_project_neighbors(node_id, direction, depth, max_nodes),
                )
            },
        }
    }

    // ---------- Transcriptions ----------

    /// Insert a transcription chunk and return its ID.
    pub fn insert_transcription(
        &self,
        session_id: &str,
        chunk_id: i64,
        text: &str,
        timestamp: DateTime<Utc>,
    ) -> anyhow::Result<i64> {
        let rt = tokio::runtime::Handle::try_current().ok();
        match rt {
            Some(handle) => block_on_handle(
                &handle,
                self.backend
                    .transcription_repository()
                    .insert_transcription(session_id, chunk_id, text, timestamp),
            ),
            None => {
                let rt = tokio::runtime::Runtime::new()?;
                rt.block_on(
                    self.backend
                        .transcription_repository()
                        .insert_transcription(session_id, chunk_id, text, timestamp),
                )
            },
        }
    }

    /// Update the embedding ID for a transcription.
    pub fn update_transcription_embedding(
        &self,
        transcription_id: i64,
        embedding_id: i64,
    ) -> anyhow::Result<()> {
        let rt = tokio::runtime::Handle::try_current().ok();
        match rt {
            Some(handle) => block_on_handle(
                &handle,
                self.backend
                    .transcription_repository()
                    .update_transcription_embedding(transcription_id, embedding_id),
            ),
            None => {
                let rt = tokio::runtime::Runtime::new()?;
                rt.block_on(
                    self.backend
                        .transcription_repository()
                        .update_transcription_embedding(transcription_id, embedding_id),
                )
            },
        }
    }

    /// List transcriptions for a session.
    pub fn list_transcriptions(
        &self,
        session_id: &str,
        limit: Option<i64>,
    ) -> anyhow::Result<Vec<(i64, i64, String, DateTime<Utc>)>> {
        let rt = tokio::runtime::Handle::try_current().ok();
        match rt {
            Some(handle) => block_on_handle(&handle, async {
                let records = self
                    .backend
                    .transcription_repository()
                    .list_transcriptions(session_id, limit)
                    .await?;
                Ok(records
                    .into_iter()
                    .map(|r| (r.id, r.chunk_id, r.text, r.timestamp))
                    .collect())
            }),
            None => {
                let rt = tokio::runtime::Runtime::new()?;
                rt.block_on(async {
                    let records = self
                        .backend
                        .transcription_repository()
                        .list_transcriptions(session_id, limit)
                        .await?;
                    Ok(records
                        .into_iter()
                        .map(|r| (r.id, r.chunk_id, r.text, r.timestamp))
                        .collect())
                })
            },
        }
    }

    /// Get the full transcription text for a session (concatenated).
    pub fn get_full_transcription(&self, session_id: &str) -> anyhow::Result<String> {
        let rt = tokio::runtime::Handle::try_current().ok();
        match rt {
            Some(handle) => block_on_handle(
                &handle,
                self.backend
                    .transcription_repository()
                    .get_full_transcription(session_id),
            ),
            None => {
                let rt = tokio::runtime::Runtime::new()?;
                rt.block_on(
                    self.backend
                        .transcription_repository()
                        .get_full_transcription(session_id),
                )
            },
        }
    }

    /// Delete all transcriptions for a session.
    pub fn delete_transcriptions(&self, session_id: &str) -> anyhow::Result<()> {
        let rt = tokio::runtime::Handle::try_current().ok();
        match rt {
            Some(handle) => block_on_handle(
                &handle,
                self.backend
                    .transcription_repository()
                    .delete_transcriptions(session_id),
            ),
            None => {
                let rt = tokio::runtime::Runtime::new()?;
                rt.block_on(
                    self.backend
                        .transcription_repository()
                        .delete_transcriptions(session_id),
                )
            },
        }
    }

    /// Get transcription text by embedding ID.
    pub fn get_transcription_by_embedding(
        &self,
        embedding_id: i64,
    ) -> anyhow::Result<Option<String>> {
        let rt = tokio::runtime::Handle::try_current().ok();
        match rt {
            Some(handle) => block_on_handle(
                &handle,
                self.backend
                    .transcription_repository()
                    .get_transcription_by_embedding(embedding_id),
            ),
            None => {
                let rt = tokio::runtime::Runtime::new()?;
                rt.block_on(
                    self.backend
                        .transcription_repository()
                        .get_transcription_by_embedding(embedding_id),
                )
            },
        }
    }

    // ========== Mesh Message Persistence ==========

    /// Store a mesh message in the database.
    pub fn mesh_message_store(
        &self,
        message_id: &str,
        source_instance: &str,
        target_instance: Option<&str>,
        message_type: &str,
        payload: &serde_json::Value,
        status: &str,
    ) -> anyhow::Result<i64> {
        let rt = tokio::runtime::Handle::try_current().ok();
        match rt {
            Some(handle) => block_on_handle(
                &handle,
                self.backend.mesh_repository().mesh_message_store(
                    message_id,
                    source_instance,
                    target_instance,
                    message_type,
                    payload,
                    status,
                ),
            ),
            None => {
                let rt = tokio::runtime::Runtime::new()?;
                rt.block_on(self.backend.mesh_repository().mesh_message_store(
                    message_id,
                    source_instance,
                    target_instance,
                    message_type,
                    payload,
                    status,
                ))
            },
        }
    }

    /// Check if a message with this ID already exists (for duplicate detection).
    pub fn mesh_message_exists(&self, message_id: &str) -> anyhow::Result<bool> {
        let rt = tokio::runtime::Handle::try_current().ok();
        match rt {
            Some(handle) => block_on_handle(
                &handle,
                self.backend
                    .mesh_repository()
                    .mesh_message_exists(message_id),
            ),
            None => {
                let rt = tokio::runtime::Runtime::new()?;
                rt.block_on(
                    self.backend
                        .mesh_repository()
                        .mesh_message_exists(message_id),
                )
            },
        }
    }

    /// Update message status (e.g., delivered, failed).
    pub fn mesh_message_update_status(&self, message_id: i64, status: &str) -> anyhow::Result<()> {
        let rt = tokio::runtime::Handle::try_current().ok();
        match rt {
            Some(handle) => block_on_handle(
                &handle,
                self.backend
                    .mesh_repository()
                    .mesh_message_update_status(message_id, status),
            ),
            None => {
                let rt = tokio::runtime::Runtime::new()?;
                rt.block_on(
                    self.backend
                        .mesh_repository()
                        .mesh_message_update_status(message_id, status),
                )
            },
        }
    }

    /// Get pending messages for a target instance.
    pub fn mesh_message_get_pending(
        &self,
        target_instance: &str,
    ) -> anyhow::Result<Vec<MeshMessageRecord>> {
        let rt = tokio::runtime::Handle::try_current().ok();
        match rt {
            Some(handle) => block_on_handle(
                &handle,
                self.backend
                    .mesh_repository()
                    .mesh_message_get_pending(target_instance),
            ),
            None => {
                let rt = tokio::runtime::Runtime::new()?;
                rt.block_on(
                    self.backend
                        .mesh_repository()
                        .mesh_message_get_pending(target_instance),
                )
            },
        }
    }

    /// Get message history for analytics.
    pub fn mesh_message_get_history(
        &self,
        instance_id: Option<&str>,
        limit: usize,
    ) -> anyhow::Result<Vec<MeshMessageRecord>> {
        let rt = tokio::runtime::Handle::try_current().ok();
        match rt {
            Some(handle) => block_on_handle(
                &handle,
                self.backend
                    .mesh_repository()
                    .mesh_message_get_history(instance_id, limit),
            ),
            None => {
                let rt = tokio::runtime::Runtime::new()?;
                rt.block_on(
                    self.backend
                        .mesh_repository()
                        .mesh_message_get_history(instance_id, limit),
                )
            },
        }
    }

    // ===== Graph Synchronization Methods =====

    /// Append an entry to the graph changelog.
    pub fn graph_changelog_append(
        &self,
        session_id: &str,
        instance_id: &str,
        entity_type: &str,
        entity_id: i64,
        operation: &str,
        vector_clock: &str,
        data: Option<&str>,
    ) -> anyhow::Result<i64> {
        let rt = tokio::runtime::Handle::try_current().ok();
        match rt {
            Some(handle) => block_on_handle(
                &handle,
                self.backend.graph_sync_repository().graph_changelog_append(
                    session_id,
                    instance_id,
                    entity_type,
                    entity_id,
                    operation,
                    vector_clock,
                    data,
                ),
            ),
            None => {
                let rt = tokio::runtime::Runtime::new()?;
                rt.block_on(self.backend.graph_sync_repository().graph_changelog_append(
                    session_id,
                    instance_id,
                    entity_type,
                    entity_id,
                    operation,
                    vector_clock,
                    data,
                ))
            },
        }
    }

    /// Get changelog entries since a given timestamp for a session.
    pub fn graph_changelog_get_since(
        &self,
        session_id: &str,
        since_timestamp: &str,
    ) -> anyhow::Result<Vec<ChangelogEntry>> {
        let rt = tokio::runtime::Handle::try_current().ok();
        match rt {
            Some(handle) => block_on_handle(
                &handle,
                self.backend
                    .graph_sync_repository()
                    .graph_changelog_get_since(session_id, since_timestamp),
            ),
            None => {
                let rt = tokio::runtime::Runtime::new()?;
                rt.block_on(
                    self.backend
                        .graph_sync_repository()
                        .graph_changelog_get_since(session_id, since_timestamp),
                )
            },
        }
    }

    /// List conflict entries stored in the changelog.
    pub fn graph_list_conflicts(
        &self,
        session_id: Option<&str>,
    ) -> anyhow::Result<Vec<ChangelogEntry>> {
        let rt = tokio::runtime::Handle::try_current().ok();
        match rt {
            Some(handle) => block_on_handle(
                &handle,
                self.backend
                    .graph_sync_repository()
                    .graph_list_conflicts(session_id),
            ),
            None => {
                let rt = tokio::runtime::Runtime::new()?;
                rt.block_on(
                    self.backend
                        .graph_sync_repository()
                        .graph_list_conflicts(session_id),
                )
            },
        }
    }

    /// Prune old changelog entries (keep last N days).
    pub fn graph_changelog_prune(&self, days_to_keep: i64) -> anyhow::Result<usize> {
        let rt = tokio::runtime::Handle::try_current().ok();
        match rt {
            Some(handle) => block_on_handle(
                &handle,
                self.backend
                    .graph_sync_repository()
                    .graph_changelog_prune(days_to_keep),
            ),
            None => {
                let rt = tokio::runtime::Runtime::new()?;
                rt.block_on(
                    self.backend
                        .graph_sync_repository()
                        .graph_changelog_prune(days_to_keep),
                )
            },
        }
    }

    /// Get the vector clock for an instance/session/graph combination.
    pub fn graph_sync_state_get(
        &self,
        instance_id: &str,
        session_id: &str,
        graph_name: &str,
    ) -> anyhow::Result<Option<String>> {
        let rt = tokio::runtime::Handle::try_current().ok();
        match rt {
            Some(handle) => block_on_handle(
                &handle,
                self.backend.graph_sync_repository().graph_sync_state_get(
                    instance_id,
                    session_id,
                    graph_name,
                ),
            ),
            None => {
                let rt = tokio::runtime::Runtime::new()?;
                rt.block_on(self.backend.graph_sync_repository().graph_sync_state_get(
                    instance_id,
                    session_id,
                    graph_name,
                ))
            },
        }
    }

    /// Get sync state metadata including last_sync_at.
    pub fn graph_sync_state_get_metadata(
        &self,
        instance_id: &str,
        session_id: &str,
        graph_name: &str,
    ) -> anyhow::Result<Option<SyncStateRecord>> {
        let rt = tokio::runtime::Handle::try_current().ok();
        match rt {
            Some(handle) => block_on_handle(
                &handle,
                self.backend
                    .graph_sync_repository()
                    .graph_sync_state_get_metadata(instance_id, session_id, graph_name),
            ),
            None => {
                let rt = tokio::runtime::Runtime::new()?;
                rt.block_on(
                    self.backend
                        .graph_sync_repository()
                        .graph_sync_state_get_metadata(instance_id, session_id, graph_name),
                )
            },
        }
    }

    /// Update the vector clock for an instance/session/graph combination.
    pub fn graph_sync_state_update(
        &self,
        instance_id: &str,
        session_id: &str,
        graph_name: &str,
        vector_clock: &str,
    ) -> anyhow::Result<()> {
        let rt = tokio::runtime::Handle::try_current().ok();
        match rt {
            Some(handle) => block_on_handle(
                &handle,
                self.backend
                    .graph_sync_repository()
                    .graph_sync_state_update(instance_id, session_id, graph_name, vector_clock),
            ),
            None => {
                let rt = tokio::runtime::Runtime::new()?;
                rt.block_on(
                    self.backend
                        .graph_sync_repository()
                        .graph_sync_state_update(instance_id, session_id, graph_name, vector_clock),
                )
            },
        }
    }

    /// Persist sync configuration for a graph.
    pub fn graph_set_sync_config(
        &self,
        session_id: &str,
        graph_name: &str,
        sync_enabled: bool,
        conflict_resolution_strategy: Option<&str>,
        sync_interval_seconds: Option<u64>,
    ) -> anyhow::Result<GraphSyncConfig> {
        let rt = tokio::runtime::Handle::try_current().ok();
        match rt {
            Some(handle) => block_on_handle(
                &handle,
                self.backend.graph_sync_repository().graph_set_sync_config(
                    session_id,
                    graph_name,
                    sync_enabled,
                    conflict_resolution_strategy,
                    sync_interval_seconds,
                ),
            ),
            None => {
                let rt = tokio::runtime::Runtime::new()?;
                rt.block_on(self.backend.graph_sync_repository().graph_set_sync_config(
                    session_id,
                    graph_name,
                    sync_enabled,
                    conflict_resolution_strategy,
                    sync_interval_seconds,
                ))
            },
        }
    }

    /// Retrieve sync configuration for a graph.
    pub fn graph_get_sync_config(
        &self,
        session_id: &str,
        graph_name: &str,
    ) -> anyhow::Result<GraphSyncConfig> {
        let rt = tokio::runtime::Handle::try_current().ok();
        match rt {
            Some(handle) => block_on_handle(
                &handle,
                self.backend
                    .graph_sync_repository()
                    .graph_get_sync_config(session_id, graph_name),
            ),
            None => {
                let rt = tokio::runtime::Runtime::new()?;
                rt.block_on(
                    self.backend
                        .graph_sync_repository()
                        .graph_get_sync_config(session_id, graph_name),
                )
            },
        }
    }

    /// Enable or disable sync for a graph.
    pub fn graph_set_sync_enabled(
        &self,
        session_id: &str,
        graph_name: &str,
        enabled: bool,
    ) -> anyhow::Result<()> {
        let rt = tokio::runtime::Handle::try_current().ok();
        match rt {
            Some(handle) => block_on_handle(
                &handle,
                self.backend
                    .graph_sync_repository()
                    .graph_set_sync_enabled(session_id, graph_name, enabled),
            ),
            None => {
                let rt = tokio::runtime::Runtime::new()?;
                rt.block_on(
                    self.backend
                        .graph_sync_repository()
                        .graph_set_sync_enabled(session_id, graph_name, enabled),
                )
            },
        }
    }

    /// Check if sync is enabled for a graph.
    pub fn graph_get_sync_enabled(
        &self,
        session_id: &str,
        graph_name: &str,
    ) -> anyhow::Result<bool> {
        let rt = tokio::runtime::Handle::try_current().ok();
        match rt {
            Some(handle) => block_on_handle(
                &handle,
                self.backend
                    .graph_sync_repository()
                    .graph_get_sync_enabled(session_id, graph_name),
            ),
            None => {
                let rt = tokio::runtime::Runtime::new()?;
                rt.block_on(
                    self.backend
                        .graph_sync_repository()
                        .graph_get_sync_enabled(session_id, graph_name),
                )
            },
        }
    }

    /// List all graphs for a session.
    pub fn graph_list(&self, session_id: &str) -> anyhow::Result<Vec<String>> {
        let rt = tokio::runtime::Handle::try_current().ok();
        match rt {
            Some(handle) => block_on_handle(
                &handle,
                self.backend.graph_sync_repository().graph_list(session_id),
            ),
            None => {
                let rt = tokio::runtime::Runtime::new()?;
                rt.block_on(self.backend.graph_sync_repository().graph_list(session_id))
            },
        }
    }

    /// List all sync-enabled graphs across all sessions.
    pub fn graph_list_sync_enabled(&self) -> anyhow::Result<Vec<(String, String)>> {
        let rt = tokio::runtime::Handle::try_current().ok();
        match rt {
            Some(handle) => block_on_handle(
                &handle,
                self.backend
                    .graph_sync_repository()
                    .graph_list_sync_enabled(),
            ),
            None => {
                let rt = tokio::runtime::Runtime::new()?;
                rt.block_on(
                    self.backend
                        .graph_sync_repository()
                        .graph_list_sync_enabled(),
                )
            },
        }
    }

    /// Get a node with its sync metadata.
    pub fn graph_get_node_with_sync(
        &self,
        node_id: i64,
    ) -> anyhow::Result<Option<SyncedNodeRecord>> {
        let rt = tokio::runtime::Handle::try_current().ok();
        match rt {
            Some(handle) => block_on_handle(
                &handle,
                self.backend
                    .graph_sync_repository()
                    .graph_get_node_with_sync(node_id),
            ),
            None => {
                let rt = tokio::runtime::Runtime::new()?;
                rt.block_on(
                    self.backend
                        .graph_sync_repository()
                        .graph_get_node_with_sync(node_id),
                )
            },
        }
    }

    /// Get all synced nodes for a session with optional filters.
    pub fn graph_list_nodes_with_sync(
        &self,
        session_id: &str,
        sync_enabled_only: bool,
        include_deleted: bool,
    ) -> anyhow::Result<Vec<SyncedNodeRecord>> {
        let rt = tokio::runtime::Handle::try_current().ok();
        match rt {
            Some(handle) => block_on_handle(
                &handle,
                self.backend
                    .graph_sync_repository()
                    .graph_list_nodes_with_sync(session_id, sync_enabled_only, include_deleted),
            ),
            None => {
                let rt = tokio::runtime::Runtime::new()?;
                rt.block_on(
                    self.backend
                        .graph_sync_repository()
                        .graph_list_nodes_with_sync(session_id, sync_enabled_only, include_deleted),
                )
            },
        }
    }

    /// Get an edge with its sync metadata.
    pub fn graph_get_edge_with_sync(
        &self,
        edge_id: i64,
    ) -> anyhow::Result<Option<SyncedEdgeRecord>> {
        let rt = tokio::runtime::Handle::try_current().ok();
        match rt {
            Some(handle) => block_on_handle(
                &handle,
                self.backend
                    .graph_sync_repository()
                    .graph_get_edge_with_sync(edge_id),
            ),
            None => {
                let rt = tokio::runtime::Runtime::new()?;
                rt.block_on(
                    self.backend
                        .graph_sync_repository()
                        .graph_get_edge_with_sync(edge_id),
                )
            },
        }
    }

    /// Get all synced edges for a session with optional filters.
    pub fn graph_list_edges_with_sync(
        &self,
        session_id: &str,
        sync_enabled_only: bool,
        include_deleted: bool,
    ) -> anyhow::Result<Vec<SyncedEdgeRecord>> {
        let rt = tokio::runtime::Handle::try_current().ok();
        match rt {
            Some(handle) => block_on_handle(
                &handle,
                self.backend
                    .graph_sync_repository()
                    .graph_list_edges_with_sync(session_id, sync_enabled_only, include_deleted),
            ),
            None => {
                let rt = tokio::runtime::Runtime::new()?;
                rt.block_on(
                    self.backend
                        .graph_sync_repository()
                        .graph_list_edges_with_sync(session_id, sync_enabled_only, include_deleted),
                )
            },
        }
    }

    /// Update a node's sync metadata.
    pub fn graph_update_node_sync_metadata(
        &self,
        node_id: i64,
        vector_clock: &str,
        last_modified_by: &str,
        sync_enabled: bool,
    ) -> anyhow::Result<()> {
        let rt = tokio::runtime::Handle::try_current().ok();
        match rt {
            Some(handle) => block_on_handle(
                &handle,
                self.backend
                    .graph_sync_repository()
                    .graph_update_node_sync_metadata(
                        node_id,
                        vector_clock,
                        last_modified_by,
                        sync_enabled,
                    ),
            ),
            None => {
                let rt = tokio::runtime::Runtime::new()?;
                rt.block_on(
                    self.backend
                        .graph_sync_repository()
                        .graph_update_node_sync_metadata(
                            node_id,
                            vector_clock,
                            last_modified_by,
                            sync_enabled,
                        ),
                )
            },
        }
    }

    /// Update an edge's sync metadata.
    pub fn graph_update_edge_sync_metadata(
        &self,
        edge_id: i64,
        vector_clock: &str,
        last_modified_by: &str,
        sync_enabled: bool,
    ) -> anyhow::Result<()> {
        let rt = tokio::runtime::Handle::try_current().ok();
        match rt {
            Some(handle) => block_on_handle(
                &handle,
                self.backend
                    .graph_sync_repository()
                    .graph_update_edge_sync_metadata(
                        edge_id,
                        vector_clock,
                        last_modified_by,
                        sync_enabled,
                    ),
            ),
            None => {
                let rt = tokio::runtime::Runtime::new()?;
                rt.block_on(
                    self.backend
                        .graph_sync_repository()
                        .graph_update_edge_sync_metadata(
                            edge_id,
                            vector_clock,
                            last_modified_by,
                            sync_enabled,
                        ),
                )
            },
        }
    }

    /// Mark a node as deleted (tombstone pattern).
    pub fn graph_mark_node_deleted(
        &self,
        node_id: i64,
        vector_clock: &str,
        deleted_by: &str,
    ) -> anyhow::Result<()> {
        let rt = tokio::runtime::Handle::try_current().ok();
        match rt {
            Some(handle) => block_on_handle(
                &handle,
                self.backend
                    .graph_sync_repository()
                    .graph_mark_node_deleted(node_id, vector_clock, deleted_by),
            ),
            None => {
                let rt = tokio::runtime::Runtime::new()?;
                rt.block_on(
                    self.backend
                        .graph_sync_repository()
                        .graph_mark_node_deleted(node_id, vector_clock, deleted_by),
                )
            },
        }
    }

    /// Mark an edge as deleted (tombstone pattern).
    pub fn graph_mark_edge_deleted(
        &self,
        edge_id: i64,
        vector_clock: &str,
        deleted_by: &str,
    ) -> anyhow::Result<()> {
        let rt = tokio::runtime::Handle::try_current().ok();
        match rt {
            Some(handle) => block_on_handle(
                &handle,
                self.backend
                    .graph_sync_repository()
                    .graph_mark_edge_deleted(edge_id, vector_clock, deleted_by),
            ),
            None => {
                let rt = tokio::runtime::Runtime::new()?;
                rt.block_on(
                    self.backend
                        .graph_sync_repository()
                        .graph_mark_edge_deleted(edge_id, vector_clock, deleted_by),
                )
            },
        }
    }

    // ---------- Neocortex Telemetry ----------

    /// Insert a neocortex telemetry record
    pub fn insert_neocortex_telemetry(&self, telemetry: &NeocortexTelemetry) -> anyhow::Result<()> {
        let rt = tokio::runtime::Handle::try_current().ok();
        match rt {
            Some(handle) => block_on_handle(
                &handle,
                self.backend
                    .neocortex_telemetry_repository()
                    .insert_telemetry(telemetry),
            ),
            None => {
                let rt = tokio::runtime::Runtime::new()?;
                rt.block_on(
                    self.backend
                        .neocortex_telemetry_repository()
                        .insert_telemetry(telemetry),
                )
            },
        }
    }

    /// Get all neocortex telemetry records for a session, ordered by turn then sim_step
    pub fn list_neocortex_telemetry_by_session(
        &self,
        session_id: &str,
    ) -> anyhow::Result<Vec<NeocortexTelemetry>> {
        let rt = tokio::runtime::Handle::try_current().ok();
        match rt {
            Some(handle) => block_on_handle(
                &handle,
                self.backend
                    .neocortex_telemetry_repository()
                    .list_telemetry_by_session(session_id),
            ),
            None => {
                let rt = tokio::runtime::Runtime::new()?;
                rt.block_on(
                    self.backend
                        .neocortex_telemetry_repository()
                        .list_telemetry_by_session(session_id),
                )
            },
        }
    }

    /// Get neocortex telemetry records for a specific turn
    pub fn list_neocortex_telemetry_by_turn(
        &self,
        session_id: &str,
        turn: i64,
    ) -> anyhow::Result<Vec<NeocortexTelemetry>> {
        let rt = tokio::runtime::Handle::try_current().ok();
        match rt {
            Some(handle) => block_on_handle(
                &handle,
                self.backend
                    .neocortex_telemetry_repository()
                    .list_telemetry_by_turn(session_id, turn),
            ),
            None => {
                let rt = tokio::runtime::Runtime::new()?;
                rt.block_on(
                    self.backend
                        .neocortex_telemetry_repository()
                        .list_telemetry_by_turn(session_id, turn),
                )
            },
        }
    }

    /// Get the latest neocortex telemetry record for a session
    pub fn get_latest_neocortex_telemetry(
        &self,
        session_id: &str,
    ) -> anyhow::Result<Option<NeocortexTelemetry>> {
        let rt = tokio::runtime::Handle::try_current().ok();
        match rt {
            Some(handle) => block_on_handle(
                &handle,
                self.backend
                    .neocortex_telemetry_repository()
                    .get_latest_telemetry(session_id),
            ),
            None => {
                let rt = tokio::runtime::Runtime::new()?;
                rt.block_on(
                    self.backend
                        .neocortex_telemetry_repository()
                        .get_latest_telemetry(session_id),
                )
            },
        }
    }

    /// Get aggregated statistics for a session
    pub fn get_neocortex_telemetry_stats(
        &self,
        session_id: &str,
    ) -> anyhow::Result<NeocortexTelemetryStats> {
        let rt = tokio::runtime::Handle::try_current().ok();
        match rt {
            Some(handle) => block_on_handle(
                &handle,
                self.backend
                    .neocortex_telemetry_repository()
                    .get_session_stats(session_id),
            ),
            None => {
                let rt = tokio::runtime::Runtime::new()?;
                rt.block_on(
                    self.backend
                        .neocortex_telemetry_repository()
                        .get_session_stats(session_id),
                )
            },
        }
    }

    /// Delete all neocortex telemetry for a session
    pub fn delete_session_neocortex_telemetry(&self, session_id: &str) -> anyhow::Result<()> {
        let rt = tokio::runtime::Handle::try_current().ok();
        match rt {
            Some(handle) => block_on_handle(
                &handle,
                self.backend
                    .neocortex_telemetry_repository()
                    .delete_session_telemetry(session_id),
            ),
            None => {
                let rt = tokio::runtime::Runtime::new()?;
                rt.block_on(
                    self.backend
                        .neocortex_telemetry_repository()
                        .delete_session_telemetry(session_id),
                )
            },
        }
    }
}

// Type aliases for backward compatibility

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::{EdgeType, NodeType};

    #[test]
    fn persistence_creation_and_basic_ops() -> anyhow::Result<()> {
        let persistence = Persistence::new(":memory:")?;

        // Test message operations
        let msg_id = persistence.insert_message("test-session", MessageRole::User, "Hello")?;
        assert!(msg_id > 0);

        let messages = persistence.list_messages("test-session", 10)?;
        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0].content, "Hello");

        let msg = persistence.get_message(msg_id)?;
        assert!(msg.is_some());
        assert_eq!(msg.unwrap().content, "Hello");

        // Test memory operations
        let mem_id =
            persistence.insert_memory_vector("test-session", Some(msg_id), &[0.1, 0.2, 0.3])?;
        assert!(mem_id > 0);

        let recalled = persistence.recall_top_k("test-session", &[0.1, 0.2, 0.3], 5)?;
        assert_eq!(recalled.len(), 1);

        // Model-scoped recall excludes legacy untagged (NULL) vectors and vectors
        // produced by a different embedding model.
        let openai_vec = persistence.insert_memory_vector_for_model(
            "test-session",
            Some(msg_id),
            &[1.0, 0.0, 0.0],
            Some("openai:text-embedding-3-small"),
        )?;
        let blink_vec = persistence.insert_memory_vector_for_model(
            "test-session",
            Some(msg_id),
            &[0.0, 1.0, 0.0],
            Some("model2vec:minishlab/blink-code-16M"),
        )?;
        let scoped = persistence.recall_top_k_for_model(
            "test-session",
            &[1.0, 0.0, 0.0],
            5,
            Some("model2vec:minishlab/blink-code-16M"),
        )?;
        assert_eq!(scoped.len(), 1);
        assert_eq!(scoped[0].0.id, blink_vec);
        assert_ne!(scoped[0].0.id, mem_id);
        assert_ne!(scoped[0].0.id, openai_vec);

        // Test session listing
        let sessions = persistence.list_sessions()?;
        assert!(sessions.contains(&"test-session".to_string()));

        // Test policy operations
        persistence.policy_upsert("test-key", &serde_json::json!({"value": 42}))?;
        let policy = persistence.policy_get("test-key")?;
        assert!(policy.is_some());
        assert_eq!(policy.unwrap().key, "test-key");

        // Test checkpoint
        persistence.checkpoint()?;

        Ok(())
    }

    #[test]
    fn list_messages_missing_embedding_for_model_filters_and_orders_recent_first()
    -> anyhow::Result<()> {
        let persistence = Persistence::new(":memory:")?;
        let active_model = "model2vec:minishlab/blink-code-16M";
        let old_model = "openai:text-embedding-3-small";

        // 1. Pre-upgrade message with NULL embedding_model -> should be returned.
        let m_null = persistence.insert_message("sess-a", MessageRole::User, "pre-upgrade note")?;
        persistence.insert_memory_vector("sess-a", Some(m_null), &[0.1, 0.2])?;

        // 2. Cross-model message with old_model -> should be returned.
        let m_cross =
            persistence.insert_message("sess-a", MessageRole::Assistant, "old model reply")?;
        persistence.insert_memory_vector_for_model(
            "sess-a",
            Some(m_cross),
            &[0.3, 0.4],
            Some(old_model),
        )?;

        // 3. Empty and whitespace-only messages (including control & Unicode whitespace) -> excluded.
        let _m_empty = persistence.insert_message("sess-a", MessageRole::User, "")?;
        let _m_ws = persistence.insert_message("sess-a", MessageRole::User, " \t\n\r ")?;
        let _m_ctrl_ws = persistence.insert_message("sess-a", MessageRole::User, "\x0b\x0c")?;
        let _m_unicode_ws =
            persistence.insert_message("sess-a", MessageRole::User, "\u{00A0}\u{2003}\u{3000}")?;

        // 4. Already embedded for active_model (even if it also has a NULL row or duplicate active rows) -> excluded.
        let m_done = persistence.insert_message("sess-a", MessageRole::User, "already embedded")?;
        persistence.insert_memory_vector("sess-a", Some(m_done), &[0.5, 0.6])?;
        persistence.insert_memory_vector_for_model(
            "sess-a",
            Some(m_done),
            &[0.7, 0.8],
            Some(active_model),
        )?;
        persistence.insert_memory_vector_for_model(
            "sess-a",
            Some(m_done),
            &[0.7, 0.8],
            Some(active_model),
        )?;

        // 5. Unembedded non-whitespace Unicode message (no memory_vectors row at all) -> returned first (most recent).
        let m_unembedded = persistence.insert_message(
            "sess-a",
            MessageRole::User,
            "\u{00A0}日本語\u{2003}fresh unembedded",
        )?;

        // 6. Message in another session -> excluded.
        let _m_other =
            persistence.insert_message("sess-b", MessageRole::User, "other session message")?;

        // Full query returns most recent first and excludes empty, already-embedded, and other sessions.
        let missing =
            persistence.list_messages_missing_embedding_for_model("sess-a", active_model, 10)?;
        let ids: Vec<i64> = missing.iter().map(|m| m.id).collect();
        assert_eq!(ids, vec![m_unembedded, m_cross, m_null]);

        // Limit bound prioritizes most recent messages.
        let limited =
            persistence.list_messages_missing_embedding_for_model("sess-a", active_model, 2)?;
        let limited_ids: Vec<i64> = limited.iter().map(|m| m.id).collect();
        assert_eq!(limited_ids, vec![m_unembedded, m_cross]);

        // Zero limit and empty model return empty results cleanly.
        assert!(
            persistence
                .list_messages_missing_embedding_for_model("sess-a", active_model, 0)?
                .is_empty()
        );
        assert!(
            persistence
                .list_messages_missing_embedding_for_model("sess-a", "   ", 10)?
                .is_empty()
        );

        // Once backfilled under active_model, the message is no longer returned.
        persistence.insert_memory_vector_for_model(
            "sess-a",
            Some(m_null),
            &[0.9, 0.1],
            Some(active_model),
        )?;
        let remaining =
            persistence.list_messages_missing_embedding_for_model("sess-a", active_model, 10)?;
        let remaining_ids: Vec<i64> = remaining.iter().map(|m| m.id).collect();
        assert_eq!(remaining_ids, vec![m_unembedded, m_cross]);

        Ok(())
    }

    fn exercise_sync_api_from_async_context(persistence: &Persistence) -> anyhow::Result<()> {
        let msg_id = persistence.insert_message("async-session", MessageRole::User, "Hello")?;
        assert!(msg_id > 0);
        assert_eq!(persistence.list_messages("async-session", 10)?.len(), 1);
        persistence.policy_upsert("async-key", &serde_json::json!("value"))?;
        assert!(persistence.policy_get("async-key")?.is_some());
        // The telemetry repository offloads to tokio's blocking pool.
        assert!(
            persistence
                .list_neocortex_telemetry_by_session("async-session")?
                .is_empty()
        );
        persistence.checkpoint()?;
        Ok(())
    }

    #[tokio::test]
    async fn sync_api_works_inside_current_thread_runtime() -> anyhow::Result<()> {
        let persistence = Persistence::new(":memory:")?;
        exercise_sync_api_from_async_context(&persistence)
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn sync_api_works_inside_multi_thread_runtime() -> anyhow::Result<()> {
        let persistence = Persistence::new(":memory:")?;
        exercise_sync_api_from_async_context(&persistence)
    }

    #[test]
    fn update_goal_node_succeeds_when_referenced_as_source_and_target_edge() -> anyhow::Result<()> {
        let persistence = Persistence::new(":memory:")?;
        let session_id = "goal-fk-session";

        let goal_id = persistence.insert_graph_node(
            session_id,
            NodeType::Goal,
            "Goal",
            &serde_json::json!({
                "goal_text": "Verify DuckDB goal status updates",
                "status": "pending",
                "satisfied": false,
            }),
            None,
        )?;
        let message_id = persistence.insert_graph_node(
            session_id,
            NodeType::Message,
            "UserMessage",
            &serde_json::json!({ "role": "user" }),
            None,
        )?;
        let tool_id = persistence.insert_graph_node(
            session_id,
            NodeType::ToolResult,
            "read_file",
            &serde_json::json!({ "success": true }),
            None,
        )?;

        // Reference the goal node as BOTH source_id and target_id.
        let outgoing_edge_id = persistence.insert_graph_edge(
            session_id,
            goal_id,
            tool_id,
            EdgeType::RelatesTo,
            Some("invoked_tool"),
            Some(&serde_json::json!({ "step": 1 })),
            1.0,
        )?;
        let incoming_edge_id = persistence.insert_graph_edge(
            session_id,
            message_id,
            goal_id,
            EdgeType::CausedBy,
            Some("created_goal"),
            Some(&serde_json::json!({ "step": 0 })),
            1.0,
        )?;

        // Intermediate update (simulates mid-turn goal status update).
        persistence.update_graph_node(
            goal_id,
            &serde_json::json!({
                "goal_text": "Verify DuckDB goal status updates",
                "status": "in_progress",
                "satisfied": false,
            }),
        )?;
        let in_progress = persistence
            .get_graph_node(goal_id)?
            .expect("goal node should exist after in_progress update");
        assert_eq!(in_progress.properties["status"], "in_progress");

        // Finalize update (simulates end-of-turn goal finalization).
        persistence.update_graph_node(
            goal_id,
            &serde_json::json!({
                "goal_text": "Verify DuckDB goal status updates",
                "status": "completed",
                "satisfied": true,
            }),
        )?;
        let completed = persistence
            .get_graph_node(goal_id)?
            .expect("goal node should exist after finalize update");
        assert_eq!(completed.properties["status"], "completed");
        assert_eq!(completed.properties["satisfied"], true);

        // Verify all edges referencing the goal remain intact.
        let edges = persistence.list_graph_edges(session_id, None, None)?;
        assert_eq!(edges.len(), 2);
        let outgoing = persistence
            .get_graph_edge(outgoing_edge_id)?
            .expect("outgoing edge should remain intact");
        assert_eq!(outgoing.source_id, goal_id);
        assert_eq!(outgoing.target_id, tool_id);
        let incoming = persistence
            .get_graph_edge(incoming_edge_id)?
            .expect("incoming edge should remain intact");
        assert_eq!(incoming.source_id, message_id);
        assert_eq!(incoming.target_id, goal_id);

        Ok(())
    }
}

/// Drive a repository future to completion from the synchronous facade while a
/// Tokio runtime is active on this thread.
///
/// `Handle::block_on` panics on a thread that is driving async tasks, which is
/// how async callers (agent steps, `#[tokio::test]`) reach this facade. On a
/// multi-thread runtime the worker hands its tasks off via `block_in_place`. A
/// current-thread runtime has no other worker, so the future runs on a scoped
/// helper thread that still carries the runtime handle for `spawn_blocking`.
fn block_on_handle<F>(handle: &tokio::runtime::Handle, future: F) -> F::Output
where
    F: std::future::Future + Send,
    F::Output: Send,
{
    match handle.runtime_flavor() {
        tokio::runtime::RuntimeFlavor::CurrentThread => std::thread::scope(|scope| {
            scope
                .spawn(|| handle.block_on(future))
                .join()
                .unwrap_or_else(|panic| std::panic::resume_unwind(panic))
        }),
        _ => tokio::task::block_in_place(|| handle.block_on(future)),
    }
}

/// Bounded attribute set shared by the persistence histograms.
fn db_attrs<T>(op: &str, result: &anyhow::Result<T>) -> Vec<spec_ai_otel::KeyValue> {
    vec![
        spec_ai_otel::KeyValue::new("db.system", "duckdb"),
        spec_ai_otel::KeyValue::new("op", op.to_string()),
        spec_ai_otel::KeyValue::new("outcome", if result.is_ok() { "success" } else { "error" }),
    ]
}
