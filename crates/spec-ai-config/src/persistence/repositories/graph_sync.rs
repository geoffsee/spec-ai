//! Graph synchronization repository trait and DuckDB implementation.

use crate::persistence::models::{
    ChangelogEntry, GraphSyncConfig, SyncStateRecord, SyncedEdgeRecord, SyncedNodeRecord,
};
use anyhow::Result;
use async_trait::async_trait;

/// Trait for graph synchronization persistence operations.
#[async_trait]
pub trait GraphSyncRepository: Send + Sync {
    // ===== Graph Synchronization Methods =====

    /// Append an entry to the graph changelog.
    async fn graph_changelog_append(
        &self,
        session_id: &str,
        instance_id: &str,
        entity_type: &str,
        entity_id: i64,
        operation: &str,
        vector_clock: &str,
        data: Option<&str>,
    ) -> Result<i64>;

    /// Get changelog entries since a given timestamp for a session.
    async fn graph_changelog_get_since(
        &self,
        session_id: &str,
        since_timestamp: &str,
    ) -> Result<Vec<ChangelogEntry>>;

    /// List conflict entries stored in the changelog.
    async fn graph_list_conflicts(&self, session_id: Option<&str>) -> Result<Vec<ChangelogEntry>>;

    /// Prune old changelog entries (keep last N days).
    async fn graph_changelog_prune(&self, days_to_keep: i64) -> Result<usize>;

    /// Get the vector clock for an instance/session/graph combination.
    async fn graph_sync_state_get(
        &self,
        instance_id: &str,
        session_id: &str,
        graph_name: &str,
    ) -> Result<Option<String>>;

    /// Get sync state metadata including last_sync_at.
    async fn graph_sync_state_get_metadata(
        &self,
        instance_id: &str,
        session_id: &str,
        graph_name: &str,
    ) -> Result<Option<SyncStateRecord>>;

    /// Update the vector clock for an instance/session/graph combination.
    async fn graph_sync_state_update(
        &self,
        instance_id: &str,
        session_id: &str,
        graph_name: &str,
        vector_clock: &str,
    ) -> Result<()>;

    /// Persist sync configuration for a graph.
    async fn graph_set_sync_config(
        &self,
        session_id: &str,
        graph_name: &str,
        sync_enabled: bool,
        conflict_resolution_strategy: Option<&str>,
        sync_interval_seconds: Option<u64>,
    ) -> Result<GraphSyncConfig>;

    /// Retrieve sync configuration for a graph.
    async fn graph_get_sync_config(
        &self,
        session_id: &str,
        graph_name: &str,
    ) -> Result<GraphSyncConfig>;

    /// Enable or disable sync for a graph.
    async fn graph_set_sync_enabled(
        &self,
        session_id: &str,
        graph_name: &str,
        enabled: bool,
    ) -> Result<()>;

    /// Check if sync is enabled for a graph.
    async fn graph_get_sync_enabled(&self, session_id: &str, graph_name: &str) -> Result<bool>;

    /// List all graphs for a session.
    async fn graph_list(&self, session_id: &str) -> Result<Vec<String>>;

    /// List all sync-enabled graphs across all sessions.
    async fn graph_list_sync_enabled(&self) -> Result<Vec<(String, String)>>;

    /// Get a node with its sync metadata.
    async fn graph_get_node_with_sync(&self, node_id: i64) -> Result<Option<SyncedNodeRecord>>;

    /// Get all synced nodes for a session with optional filters.
    async fn graph_list_nodes_with_sync(
        &self,
        session_id: &str,
        sync_enabled_only: bool,
        include_deleted: bool,
    ) -> Result<Vec<SyncedNodeRecord>>;

    /// Get an edge with its sync metadata.
    async fn graph_get_edge_with_sync(&self, edge_id: i64) -> Result<Option<SyncedEdgeRecord>>;

    /// Get all synced edges for a session with optional filters.
    async fn graph_list_edges_with_sync(
        &self,
        session_id: &str,
        sync_enabled_only: bool,
        include_deleted: bool,
    ) -> Result<Vec<SyncedEdgeRecord>>;

    /// Update a node's sync metadata.
    async fn graph_update_node_sync_metadata(
        &self,
        node_id: i64,
        vector_clock: &str,
        last_modified_by: &str,
        sync_enabled: bool,
    ) -> Result<()>;

    /// Update an edge's sync metadata.
    async fn graph_update_edge_sync_metadata(
        &self,
        edge_id: i64,
        vector_clock: &str,
        last_modified_by: &str,
        sync_enabled: bool,
    ) -> Result<()>;

    /// Mark a node as deleted (tombstone pattern).
    async fn graph_mark_node_deleted(
        &self,
        node_id: i64,
        vector_clock: &str,
        deleted_by: &str,
    ) -> Result<()>;

    /// Mark an edge as deleted (tombstone pattern).
    async fn graph_mark_edge_deleted(
        &self,
        edge_id: i64,
        vector_clock: &str,
        deleted_by: &str,
    ) -> Result<()>;
}
