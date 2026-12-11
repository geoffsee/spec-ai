//! DuckDB implementation of GraphSyncRepository.

use crate::persistence::models::{
    ChangelogEntry, GraphSyncConfig, SyncStateRecord, SyncedEdgeRecord, SyncedNodeRecord,
};
use crate::persistence::repositories::graph_sync::GraphSyncRepository;
use crate::persistence::storage_adaptors::query::{FromRow, QueryExecutor, QueryExecutorExt};
use anyhow::Result;
use async_trait::async_trait;

impl FromRow for ChangelogEntry {
    fn from_row(row: &duckdb::Row) -> Result<Self> {
        let created_at_str: String = row.get(8)?;
        Ok(Self {
            id: row.get(0)?,
            session_id: row.get(1)?,
            instance_id: row.get(2)?,
            entity_type: row.get(3)?,
            entity_id: row.get(4)?,
            operation: row.get(5)?,
            vector_clock: row.get(6)?,
            data: row.get(7)?,
            created_at: created_at_str
                .parse()
                .unwrap_or_else(|_| chrono::Utc::now()),
        })
    }
}

impl FromRow for SyncStateRecord {
    fn from_row(row: &duckdb::Row) -> Result<Self> {
        Ok(Self {
            vector_clock: row.get(0)?,
            last_sync_at: row.get(1)?,
        })
    }
}

impl FromRow for SyncedNodeRecord {
    fn from_row(row: &duckdb::Row) -> Result<Self> {
        let properties_str: String = row.get(4)?;
        let created_at_str: String = row.get(6)?;
        let updated_at_str: String = row.get(7)?;
        Ok(Self {
            id: row.get(0)?,
            session_id: row.get(1)?,
            node_type: row.get(2)?,
            label: row.get(3)?,
            properties: serde_json::from_str(&properties_str).map_err(|e| {
                duckdb::Error::FromSqlConversionFailure(4, duckdb::types::Type::Text, Box::new(e))
            })?,
            embedding_id: row.get(5)?,
            created_at: created_at_str
                .parse()
                .unwrap_or_else(|_| chrono::Utc::now()),
            updated_at: updated_at_str
                .parse()
                .unwrap_or_else(|_| chrono::Utc::now()),
            vector_clock: row.get(8)?,
            last_modified_by: row.get(9)?,
            is_deleted: row.get(10)?,
            sync_enabled: row.get(11)?,
        })
    }
}

impl FromRow for SyncedEdgeRecord {
    fn from_row(row: &duckdb::Row) -> Result<Self> {
        let properties_str: Option<String> = row.get(6)?;
        let temporal_start_str: Option<String> = row.get(8)?;
        let temporal_end_str: Option<String> = row.get(9)?;
        let created_at_str: String = row.get(10)?;
        Ok(Self {
            id: row.get(0)?,
            session_id: row.get(1)?,
            source_id: row.get(2)?,
            target_id: row.get(3)?,
            edge_type: row.get(4)?,
            predicate: row.get(5)?,
            properties: properties_str.and_then(|s| serde_json::from_str(&s).ok()),
            weight: row.get(7)?,
            temporal_start: temporal_start_str.and_then(|s| s.parse().ok()),
            temporal_end: temporal_end_str.and_then(|s| s.parse().ok()),
            created_at: created_at_str
                .parse()
                .unwrap_or_else(|_| chrono::Utc::now()),
            vector_clock: row.get(11)?,
            last_modified_by: row.get(12)?,
            is_deleted: row.get(13)?,
            sync_enabled: row.get(14)?,
        })
    }
}

impl FromRow for GraphSyncConfig {
    fn from_row(row: &duckdb::Row) -> Result<Self> {
        Ok(Self {
            sync_enabled: row.get(0)?,
            conflict_resolution_strategy: row.get(1)?,
            sync_interval_seconds: row.get(2)?,
        })
    }
}

pub struct DuckDBGraphSyncRepository {
    executor: QueryExecutor,
    kg_store: spec_ai_knowledge_graph::KnowledgeGraphStore,
}

impl DuckDBGraphSyncRepository {
    pub fn new(
        executor: QueryExecutor,
        kg_store: spec_ai_knowledge_graph::KnowledgeGraphStore,
    ) -> Self {
        Self { executor, kg_store }
    }
}

#[async_trait]
impl GraphSyncRepository for DuckDBGraphSyncRepository {
    async fn graph_changelog_append(
        &self,
        session_id: &str,
        instance_id: &str,
        entity_type: &str,
        entity_id: i64,
        operation: &str,
        vector_clock: &str,
        data: Option<&str>,
    ) -> Result<i64> {
        self.kg_store.graph_changelog_append(
            session_id,
            instance_id,
            entity_type,
            entity_id,
            operation,
            vector_clock,
            data,
        )
    }

    async fn graph_changelog_get_since(
        &self,
        session_id: &str,
        since_timestamp: &str,
    ) -> Result<Vec<ChangelogEntry>> {
        self.kg_store
            .graph_changelog_get_since(session_id, since_timestamp)
            .map(|entries| {
                entries
                    .into_iter()
                    .map(|e| ChangelogEntry {
                        id: e.id,
                        session_id: e.session_id,
                        instance_id: e.instance_id,
                        entity_type: e.entity_type,
                        entity_id: e.entity_id,
                        operation: e.operation,
                        vector_clock: e.vector_clock,
                        data: e.data,
                        created_at: e.created_at,
                    })
                    .collect()
            })
    }

    async fn graph_list_conflicts(&self, session_id: Option<&str>) -> Result<Vec<ChangelogEntry>> {
        self.kg_store
            .graph_list_conflicts(session_id, 100)
            .map(|entries| {
                entries
                    .into_iter()
                    .map(|e| ChangelogEntry {
                        id: e.id,
                        session_id: e.session_id,
                        instance_id: e.instance_id,
                        entity_type: e.entity_type,
                        entity_id: e.entity_id,
                        operation: e.operation,
                        vector_clock: e.vector_clock,
                        data: e.data,
                        created_at: e.created_at,
                    })
                    .collect()
            })
    }

    async fn graph_changelog_prune(&self, days_to_keep: i64) -> Result<usize> {
        self.kg_store.graph_changelog_prune(days_to_keep)
    }

    async fn graph_sync_state_get(
        &self,
        instance_id: &str,
        session_id: &str,
        graph_name: &str,
    ) -> Result<Option<String>> {
        self.kg_store
            .graph_sync_state_get(instance_id, session_id, graph_name)
    }

    async fn graph_sync_state_get_metadata(
        &self,
        instance_id: &str,
        session_id: &str,
        graph_name: &str,
    ) -> Result<Option<SyncStateRecord>> {
        self.kg_store
            .graph_sync_state_get_metadata(instance_id, session_id, graph_name)
            .map(|opt| {
                opt.map(|r| SyncStateRecord {
                    vector_clock: r.vector_clock,
                    last_sync_at: r.last_sync_at,
                })
            })
    }

    async fn graph_sync_state_update(
        &self,
        instance_id: &str,
        session_id: &str,
        graph_name: &str,
        vector_clock: &str,
    ) -> Result<()> {
        self.kg_store
            .graph_sync_state_update(instance_id, session_id, graph_name, vector_clock)
    }

    async fn graph_set_sync_config(
        &self,
        session_id: &str,
        graph_name: &str,
        sync_enabled: bool,
        conflict_resolution_strategy: Option<&str>,
        sync_interval_seconds: Option<u64>,
    ) -> Result<GraphSyncConfig> {
        self.kg_store
            .graph_set_sync_config(
                session_id,
                graph_name,
                sync_enabled,
                conflict_resolution_strategy,
                sync_interval_seconds,
            )
            .map(|cfg| GraphSyncConfig {
                sync_enabled: cfg.sync_enabled,
                conflict_resolution_strategy: cfg.conflict_resolution_strategy,
                sync_interval_seconds: cfg.sync_interval_seconds,
            })
    }

    async fn graph_get_sync_config(
        &self,
        session_id: &str,
        graph_name: &str,
    ) -> Result<GraphSyncConfig> {
        self.kg_store
            .graph_get_sync_config(session_id, graph_name)
            .map(|cfg| GraphSyncConfig {
                sync_enabled: cfg.sync_enabled,
                conflict_resolution_strategy: cfg.conflict_resolution_strategy,
                sync_interval_seconds: cfg.sync_interval_seconds,
            })
    }

    async fn graph_set_sync_enabled(
        &self,
        session_id: &str,
        graph_name: &str,
        enabled: bool,
    ) -> Result<()> {
        self.kg_store
            .graph_set_sync_enabled(session_id, graph_name, enabled)
    }

    async fn graph_get_sync_enabled(&self, session_id: &str, graph_name: &str) -> Result<bool> {
        self.kg_store.graph_get_sync_enabled(session_id, graph_name)
    }

    async fn graph_list(&self, session_id: &str) -> Result<Vec<String>> {
        self.kg_store.graph_list(session_id)
    }

    async fn graph_list_sync_enabled(&self) -> Result<Vec<(String, String)>> {
        self.kg_store.graph_list_sync_enabled()
    }

    async fn graph_get_node_with_sync(&self, node_id: i64) -> Result<Option<SyncedNodeRecord>> {
        self.kg_store.graph_get_node_with_sync(node_id).map(|opt| {
            opt.map(|r| SyncedNodeRecord {
                id: r.id,
                session_id: r.session_id,
                node_type: r.node_type,
                label: r.label,
                properties: r.properties,
                embedding_id: r.embedding_id,
                created_at: r.created_at,
                updated_at: r.updated_at,
                vector_clock: r.vector_clock,
                last_modified_by: r.last_modified_by,
                is_deleted: r.is_deleted,
                sync_enabled: r.sync_enabled,
            })
        })
    }

    async fn graph_list_nodes_with_sync(
        &self,
        session_id: &str,
        sync_enabled_only: bool,
        include_deleted: bool,
    ) -> Result<Vec<SyncedNodeRecord>> {
        self.kg_store
            .graph_list_nodes_with_sync(session_id, sync_enabled_only, include_deleted)
            .map(|nodes| {
                nodes
                    .into_iter()
                    .map(|r| SyncedNodeRecord {
                        id: r.id,
                        session_id: r.session_id,
                        node_type: r.node_type,
                        label: r.label,
                        properties: r.properties,
                        embedding_id: r.embedding_id,
                        created_at: r.created_at,
                        updated_at: r.updated_at,
                        vector_clock: r.vector_clock,
                        last_modified_by: r.last_modified_by,
                        is_deleted: r.is_deleted,
                        sync_enabled: r.sync_enabled,
                    })
                    .collect()
            })
    }

    async fn graph_get_edge_with_sync(&self, edge_id: i64) -> Result<Option<SyncedEdgeRecord>> {
        self.kg_store.graph_get_edge_with_sync(edge_id).map(|opt| {
            opt.map(|r| SyncedEdgeRecord {
                id: r.id,
                session_id: r.session_id,
                source_id: r.source_id,
                target_id: r.target_id,
                edge_type: r.edge_type,
                predicate: r.predicate,
                properties: r.properties,
                weight: r.weight,
                temporal_start: r.temporal_start,
                temporal_end: r.temporal_end,
                created_at: r.created_at,
                vector_clock: r.vector_clock,
                last_modified_by: r.last_modified_by,
                is_deleted: r.is_deleted,
                sync_enabled: r.sync_enabled,
            })
        })
    }

    async fn graph_list_edges_with_sync(
        &self,
        session_id: &str,
        sync_enabled_only: bool,
        include_deleted: bool,
    ) -> Result<Vec<SyncedEdgeRecord>> {
        self.kg_store
            .graph_list_edges_with_sync(session_id, sync_enabled_only, include_deleted)
            .map(|edges| {
                edges
                    .into_iter()
                    .map(|r| SyncedEdgeRecord {
                        id: r.id,
                        session_id: r.session_id,
                        source_id: r.source_id,
                        target_id: r.target_id,
                        edge_type: r.edge_type,
                        predicate: r.predicate,
                        properties: r.properties,
                        weight: r.weight,
                        temporal_start: r.temporal_start,
                        temporal_end: r.temporal_end,
                        created_at: r.created_at,
                        vector_clock: r.vector_clock,
                        last_modified_by: r.last_modified_by,
                        is_deleted: r.is_deleted,
                        sync_enabled: r.sync_enabled,
                    })
                    .collect()
            })
    }

    async fn graph_update_node_sync_metadata(
        &self,
        node_id: i64,
        vector_clock: &str,
        last_modified_by: &str,
        sync_enabled: bool,
    ) -> Result<()> {
        self.kg_store.graph_update_node_sync_metadata(
            node_id,
            vector_clock,
            last_modified_by,
            sync_enabled,
        )
    }

    async fn graph_update_edge_sync_metadata(
        &self,
        edge_id: i64,
        vector_clock: &str,
        last_modified_by: &str,
        sync_enabled: bool,
    ) -> Result<()> {
        self.kg_store.graph_update_edge_sync_metadata(
            edge_id,
            vector_clock,
            last_modified_by,
            sync_enabled,
        )
    }

    async fn graph_mark_node_deleted(
        &self,
        node_id: i64,
        vector_clock: &str,
        deleted_by: &str,
    ) -> Result<()> {
        self.kg_store
            .graph_mark_node_deleted(node_id, vector_clock, deleted_by)
    }

    async fn graph_mark_edge_deleted(
        &self,
        edge_id: i64,
        vector_clock: &str,
        deleted_by: &str,
    ) -> Result<()> {
        self.kg_store
            .graph_mark_edge_deleted(edge_id, vector_clock, deleted_by)
    }
}
