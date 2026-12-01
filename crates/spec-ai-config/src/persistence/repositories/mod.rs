//! Repository traits and implementations for persistence operations.
//!
//! This module defines a trait-based abstraction layer over the storage backend.
//! Each domain (messages, memory, graph, etc.) has its own repository trait
//! and a DuckDB implementation. This allows swapping the storage backend
//! (e.g., to Postgres) while keeping the public `Persistence` API stable.

pub mod duckdb_graph;
pub mod duckdb_graph_sync;
pub mod duckdb_memory;
pub mod duckdb_mesh;
pub mod duckdb_messages;
pub mod duckdb_neocortex_telemetry;
pub mod duckdb_policy;
pub mod duckdb_tool_log;
pub mod duckdb_transcriptions;
pub mod graph;
pub mod graph_sync;
pub mod memory;
pub mod mesh;
pub mod messages;
pub mod neocortex_telemetry;
pub mod policy;
pub mod tool_log;
pub mod transcriptions;

use anyhow::Result;
use async_trait::async_trait;
use chrono::{DateTime, Utc};
use serde_json::Value as JsonValue;
use spec_ai_knowledge_graph::{EdgeType, NodeType, TraversalDirection};
use std::sync::{Arc, Mutex};

use super::models::*;

// Re-export all traits
pub use graph::GraphRepository;
pub use graph_sync::GraphSyncRepository;
pub use memory::MemoryRepository;
pub use mesh::MeshRepository;
pub use messages::MessageRepository;
pub use neocortex_telemetry::{NeocortexTelemetryRepository, NeocortexTelemetryStats};
pub use policy::PolicyRepository;
pub use tool_log::ToolLogRepository;
pub use transcriptions::TranscriptionRepository;

// Re-export DuckDB implementations
pub use duckdb_graph::DuckDBGraphRepository;
pub use duckdb_graph_sync::DuckDBGraphSyncRepository;
pub use duckdb_memory::DuckDBMemoryRepository;
pub use duckdb_mesh::DuckDBMeshRepository;
pub use duckdb_messages::DuckDBMessageRepository;
pub use duckdb_neocortex_telemetry::DuckDBNeocortexTelemetryRepository;
pub use duckdb_policy::DuckDBPolicyRepository;
pub use duckdb_tool_log::DuckDBToolLogRepository;
pub use duckdb_transcriptions::DuckDBTranscriptionRepository;

/// A type-erased boxed repository trait object for dynamic dispatch.
/// Used internally by `Persistence` to hold the concrete implementations.
pub type BoxedMessageRepository = Box<dyn MessageRepository + Send + Sync>;
pub type BoxedMemoryRepository = Box<dyn MemoryRepository + Send + Sync>;
pub type BoxedGraphRepository = Box<dyn GraphRepository + Send + Sync>;
pub type BoxedGraphSyncRepository = Box<dyn GraphSyncRepository + Send + Sync>;
pub type BoxedMeshRepository = Box<dyn MeshRepository + Send + Sync>;
pub type BoxedNeocortexTelemetryRepository = Box<dyn NeocortexTelemetryRepository + Send + Sync>;
pub type BoxedPolicyRepository = Box<dyn PolicyRepository + Send + Sync>;
pub type BoxedToolLogRepository = Box<dyn ToolLogRepository + Send + Sync>;
pub type BoxedTranscriptionRepository = Box<dyn TranscriptionRepository + Send + Sync>;

/// Storage backend trait - implemented by each concrete backend (DuckDB, Postgres, etc.)
#[async_trait]
pub trait StorageBackend: Send + Sync {
    type MessageRepo: MessageRepository + Send + Sync;
    type MemoryRepo: MemoryRepository + Send + Sync;
    type GraphRepo: GraphRepository + Send + Sync;
    type GraphSyncRepo: GraphSyncRepository + Send + Sync;
    type MeshRepo: MeshRepository + Send + Sync;
    type NeocortexTelemetryRepo: NeocortexTelemetryRepository + Send + Sync;
    type PolicyRepo: PolicyRepository + Send + Sync;
    type ToolLogRepo: ToolLogRepository + Send + Sync;
    type TranscriptionRepo: TranscriptionRepository + Send + Sync;

    fn message_repository(&self) -> &Self::MessageRepo;
    fn memory_repository(&self) -> &Self::MemoryRepo;
    fn graph_repository(&self) -> &Self::GraphRepo;
    fn graph_sync_repository(&self) -> &Self::GraphSyncRepo;
    fn mesh_repository(&self) -> &Self::MeshRepo;
    fn neocortex_telemetry_repository(&self) -> &Self::NeocortexTelemetryRepo;
    fn policy_repository(&self) -> &Self::PolicyRepo;
    fn tool_log_repository(&self) -> &Self::ToolLogRepo;
    fn transcription_repository(&self) -> &Self::TranscriptionRepo;

    /// Checkpoint the database to ensure all WAL data is written to the main database file.
    async fn checkpoint(&self) -> Result<()>;
}
