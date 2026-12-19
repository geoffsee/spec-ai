//! DuckDB implementation of GraphRepository.

use crate::persistence::models::{
    GraphEdge, GraphNode, GraphPath, GraphQuery, GraphQueryResult, GraphQueryReturnType,
};
use crate::persistence::repositories::graph::GraphRepository;
use crate::persistence::storage_adaptors::query::{FromRow, QueryExecutor, QueryExecutorExt};
use anyhow::Result;
use async_trait::async_trait;
use serde_json::Value as JsonValue;
use spec_ai_knowledge_graph::{EdgeType, NodeType, TraversalDirection};

impl FromRow for GraphNode {
    fn from_row(row: &duckdb::Row) -> Result<Self> {
        let node_type: String = row.get(2)?;
        let properties_str: String = row.get(4)?;
        let created_at_str: String = row.get(6)?;
        let updated_at_str: String = row.get(7)?;
        Ok(Self {
            id: row.get(0)?,
            session_id: row.get(1)?,
            node_type: spec_ai_knowledge_graph::NodeType::from_str(&node_type),
            label: row.get(3)?,
            properties: serde_json::from_str(&properties_str).unwrap_or(serde_json::Value::Null),
            embedding_id: row.get(5)?,
            created_at: created_at_str
                .parse()
                .unwrap_or_else(|_| chrono::Utc::now()),
            updated_at: updated_at_str
                .parse()
                .unwrap_or_else(|_| chrono::Utc::now()),
        })
    }
}

impl FromRow for GraphEdge {
    fn from_row(row: &duckdb::Row) -> Result<Self> {
        let edge_type: String = row.get(4)?;
        let predicate: Option<String> = row.get(5)?;
        let properties_str: Option<String> = row.get(6)?;
        let temporal_start_str: Option<String> = row.get(8)?;
        let temporal_end_str: Option<String> = row.get(9)?;
        let created_at_str: String = row.get(10)?;
        Ok(Self {
            id: row.get(0)?,
            session_id: row.get(1)?,
            source_id: row.get(2)?,
            target_id: row.get(3)?,
            edge_type: spec_ai_knowledge_graph::EdgeType::from_str(&edge_type),
            predicate,
            properties: properties_str.and_then(|s| serde_json::from_str(&s).ok()),
            weight: row.get(7)?,
            temporal_start: temporal_start_str.and_then(|s| s.parse().ok()),
            temporal_end: temporal_end_str.and_then(|s| s.parse().ok()),
            created_at: created_at_str
                .parse()
                .unwrap_or_else(|_| chrono::Utc::now()),
        })
    }
}

// Helper for converting KnowledgeGraphStore types to our models
fn from_kg_node(node: spec_ai_knowledge_graph::GraphNode) -> GraphNode {
    GraphNode {
        id: node.id,
        session_id: node.session_id,
        node_type: node.node_type,
        label: node.label,
        properties: node.properties,
        embedding_id: node.embedding_id,
        created_at: node.created_at,
        updated_at: node.updated_at,
    }
}

fn from_kg_edge(edge: spec_ai_knowledge_graph::GraphEdge) -> GraphEdge {
    GraphEdge {
        id: edge.id,
        session_id: edge.session_id,
        source_id: edge.source_id,
        target_id: edge.target_id,
        edge_type: edge.edge_type,
        predicate: edge.predicate,
        properties: edge.properties,
        weight: edge.weight,
        temporal_start: edge.temporal_start,
        temporal_end: edge.temporal_end,
        created_at: edge.created_at,
    }
}

fn from_kg_path(path: spec_ai_knowledge_graph::GraphPath) -> GraphPath {
    GraphPath {
        nodes: path.nodes.into_iter().map(from_kg_node).collect(),
        edges: path.edges.into_iter().map(from_kg_edge).collect(),
        length: path.length,
        weight: path.weight,
    }
}

pub struct DuckDBGraphRepository {
    executor: QueryExecutor,
    // Delegate to KnowledgeGraphStore for complex operations
    kg_store: spec_ai_knowledge_graph::KnowledgeGraphStore,
}

impl DuckDBGraphRepository {
    pub fn new(
        executor: QueryExecutor,
        kg_store: spec_ai_knowledge_graph::KnowledgeGraphStore,
    ) -> Self {
        Self { executor, kg_store }
    }
}

#[async_trait]
impl GraphRepository for DuckDBGraphRepository {
    async fn insert_graph_node(
        &self,
        session_id: &str,
        node_type: NodeType,
        label: &str,
        properties: &JsonValue,
        embedding_id: Option<i64>,
    ) -> Result<i64> {
        self.kg_store
            .insert_graph_node(session_id, node_type, label, properties, embedding_id)
    }

    async fn get_graph_node(&self, node_id: i64) -> Result<Option<GraphNode>> {
        self.kg_store
            .get_graph_node(node_id)
            .map(|opt| opt.map(from_kg_node))
    }

    async fn list_graph_nodes(
        &self,
        session_id: &str,
        node_type: Option<NodeType>,
        limit: Option<i64>,
    ) -> Result<Vec<GraphNode>> {
        self.kg_store
            .list_graph_nodes(session_id, node_type, limit)
            .map(|nodes| nodes.into_iter().map(from_kg_node).collect())
    }

    async fn count_graph_nodes(&self, session_id: &str) -> Result<i64> {
        self.kg_store.count_graph_nodes(session_id)
    }

    async fn update_graph_node(&self, node_id: i64, properties: &JsonValue) -> Result<()> {
        self.kg_store.update_graph_node(node_id, properties)
    }

    async fn delete_graph_node(&self, node_id: i64) -> Result<()> {
        self.kg_store.delete_graph_node(node_id)
    }

    async fn insert_graph_edge(
        &self,
        session_id: &str,
        source_id: i64,
        target_id: i64,
        edge_type: EdgeType,
        predicate: Option<&str>,
        properties: Option<&JsonValue>,
        weight: f32,
    ) -> Result<i64> {
        self.kg_store.insert_graph_edge(
            session_id, source_id, target_id, edge_type, predicate, properties, weight,
        )
    }

    async fn get_graph_edge(&self, edge_id: i64) -> Result<Option<GraphEdge>> {
        self.kg_store
            .get_graph_edge(edge_id)
            .map(|opt| opt.map(from_kg_edge))
    }

    async fn list_graph_edges(
        &self,
        session_id: &str,
        source_id: Option<i64>,
        target_id: Option<i64>,
    ) -> Result<Vec<GraphEdge>> {
        self.kg_store
            .list_graph_edges(session_id, source_id, target_id)
            .map(|edges| edges.into_iter().map(from_kg_edge).collect())
    }

    async fn count_graph_edges(&self, session_id: &str) -> Result<i64> {
        self.kg_store.count_graph_edges(session_id)
    }

    async fn delete_graph_edge(&self, edge_id: i64) -> Result<()> {
        self.kg_store.delete_graph_edge(edge_id)
    }

    async fn find_shortest_path(
        &self,
        session_id: &str,
        source_id: i64,
        target_id: i64,
        max_hops: Option<usize>,
    ) -> Result<Option<GraphPath>> {
        self.kg_store
            .find_shortest_path(session_id, source_id, target_id, max_hops)
            .map(|opt| opt.map(from_kg_path))
    }

    async fn traverse_neighbors(
        &self,
        session_id: &str,
        node_id: i64,
        direction: TraversalDirection,
        depth: usize,
    ) -> Result<Vec<GraphNode>> {
        self.kg_store
            .traverse_neighbors(session_id, node_id, direction, depth)
            .map(|nodes| nodes.into_iter().map(from_kg_node).collect())
    }

    async fn upsert_canonical_graph_node(
        &self,
        session_id: &str,
        node_type: NodeType,
        label: &str,
        canonical_key: &str,
        properties: &JsonValue,
        embedding_id: Option<i64>,
    ) -> Result<i64> {
        self.kg_store.upsert_canonical_node(
            session_id,
            node_type,
            label,
            canonical_key,
            properties,
            embedding_id,
        )
    }

    async fn list_project_graph_nodes(
        &self,
        node_type: Option<NodeType>,
        limit: Option<i64>,
    ) -> Result<Vec<GraphNode>> {
        self.kg_store
            .list_project_graph_nodes(node_type, limit)
            .map(|nodes| nodes.into_iter().map(from_kg_node).collect())
    }

    async fn list_project_graph_nodes_by_labels(
        &self,
        node_type: Option<NodeType>,
        labels: &[&str],
        limit: Option<i64>,
    ) -> Result<Vec<GraphNode>> {
        self.kg_store
            .list_project_graph_nodes_by_labels(node_type, labels, limit)
            .map(|nodes| nodes.into_iter().map(from_kg_node).collect())
    }

    async fn traverse_project_neighbors(
        &self,
        node_id: i64,
        direction: TraversalDirection,
        depth: usize,
        max_nodes: usize,
    ) -> Result<Vec<(GraphNode, usize, f32)>> {
        self.kg_store
            .traverse_project_neighbors(node_id, direction, depth, max_nodes)
            .map(|rows| {
                rows.into_iter()
                    .map(|(node, d, w)| (from_kg_node(node), d, w))
                    .collect()
            })
    }
}
