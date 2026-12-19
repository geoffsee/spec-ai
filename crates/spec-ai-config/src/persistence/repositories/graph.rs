//! Graph repository trait and DuckDB implementation.

use crate::persistence::models::{
    GraphEdge, GraphNode, GraphPath, GraphQuery, GraphQueryResult, GraphQueryReturnType,
};
use anyhow::Result;
use async_trait::async_trait;
use serde_json::Value as JsonValue;
use spec_ai_knowledge_graph::{EdgeType, NodeType, TraversalDirection};

/// Trait for graph persistence operations.
#[async_trait]
pub trait GraphRepository: Send + Sync {
    // ---------- Graph Node Operations ----------

    /// Insert a graph node and return its ID.
    async fn insert_graph_node(
        &self,
        session_id: &str,
        node_type: NodeType,
        label: &str,
        properties: &JsonValue,
        embedding_id: Option<i64>,
    ) -> Result<i64>;

    /// Get a graph node by ID.
    async fn get_graph_node(&self, node_id: i64) -> Result<Option<GraphNode>>;

    /// List graph nodes for a session with optional filters.
    async fn list_graph_nodes(
        &self,
        session_id: &str,
        node_type: Option<NodeType>,
        limit: Option<i64>,
    ) -> Result<Vec<GraphNode>>;

    /// Count graph nodes for a session.
    async fn count_graph_nodes(&self, session_id: &str) -> Result<i64>;

    /// Update a graph node's properties.
    async fn update_graph_node(&self, node_id: i64, properties: &JsonValue) -> Result<()>;

    /// Delete a graph node.
    async fn delete_graph_node(&self, node_id: i64) -> Result<()>;

    // ---------- Graph Edge Operations ----------

    /// Insert a graph edge and return its ID.
    async fn insert_graph_edge(
        &self,
        session_id: &str,
        source_id: i64,
        target_id: i64,
        edge_type: EdgeType,
        predicate: Option<&str>,
        properties: Option<&JsonValue>,
        weight: f32,
    ) -> Result<i64>;

    /// Get a graph edge by ID.
    async fn get_graph_edge(&self, edge_id: i64) -> Result<Option<GraphEdge>>;

    /// List graph edges for a session with optional filters.
    async fn list_graph_edges(
        &self,
        session_id: &str,
        source_id: Option<i64>,
        target_id: Option<i64>,
    ) -> Result<Vec<GraphEdge>>;

    /// Count graph edges for a session.
    async fn count_graph_edges(&self, session_id: &str) -> Result<i64>;

    /// Delete a graph edge.
    async fn delete_graph_edge(&self, edge_id: i64) -> Result<()>;

    // ---------- Graph Traversal Operations ----------

    /// Find the shortest path between two nodes.
    async fn find_shortest_path(
        &self,
        session_id: &str,
        source_id: i64,
        target_id: i64,
        max_hops: Option<usize>,
    ) -> Result<Option<GraphPath>>;

    /// Traverse neighbors of a node.
    async fn traverse_neighbors(
        &self,
        session_id: &str,
        node_id: i64,
        direction: TraversalDirection,
        depth: usize,
    ) -> Result<Vec<GraphNode>>;

    /// Upsert a canonical node across all sessions in the project database.
    async fn upsert_canonical_graph_node(
        &self,
        session_id: &str,
        node_type: NodeType,
        label: &str,
        canonical_key: &str,
        properties: &JsonValue,
        embedding_id: Option<i64>,
    ) -> Result<i64>;

    /// List graph nodes across all sessions in the project database.
    async fn list_project_graph_nodes(
        &self,
        node_type: Option<NodeType>,
        limit: Option<i64>,
    ) -> Result<Vec<GraphNode>>;

    /// List graph nodes across all sessions in the project database filtered by labels.
    async fn list_project_graph_nodes_by_labels(
        &self,
        node_type: Option<NodeType>,
        labels: &[&str],
        limit: Option<i64>,
    ) -> Result<Vec<GraphNode>>;

    /// Project-scoped BFS neighbor traversal returning `(node, hop_depth, edge_weight)`.
    async fn traverse_project_neighbors(
        &self,
        node_id: i64,
        direction: TraversalDirection,
        depth: usize,
        max_nodes: usize,
    ) -> Result<Vec<(GraphNode, usize, f32)>>;
}
