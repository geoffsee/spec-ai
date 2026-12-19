use crate::types::{EdgeType, GraphEdge, GraphNode, GraphPath, NodeType, TraversalDirection};
use crate::vector_clock::VectorClock;
use anyhow::Result;
use chrono::{DateTime, Duration, Utc};
use duckdb::{Connection, params};
use serde_json::{Map, Value as JsonValue};
use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::{Arc, Mutex, MutexGuard};

#[derive(Clone)]
pub struct KnowledgeGraphStore {
    conn: Arc<Mutex<Connection>>,
    instance_id: String,
}

impl KnowledgeGraphStore {
    pub fn new(conn: Arc<Mutex<Connection>>, instance_id: impl Into<String>) -> Self {
        Self {
            conn,
            instance_id: instance_id.into(),
        }
    }

    pub fn from_connection(conn: Connection, instance_id: impl Into<String>) -> Self {
        Self {
            conn: Arc::new(Mutex::new(conn)),
            instance_id: instance_id.into(),
        }
    }

    pub fn instance_id(&self) -> &str {
        &self.instance_id
    }

    fn conn(&self) -> MutexGuard<'_, Connection> {
        self.conn.lock().expect("database connection poisoned")
    }

    // ---------- Graph Node Operations ----------

    pub fn insert_graph_node(
        &self,
        session_id: &str,
        node_type: NodeType,
        label: &str,
        properties: &JsonValue,
        embedding_id: Option<i64>,
    ) -> Result<i64> {
        let __started = std::time::Instant::now();
        let __result = self.insert_graph_node_instrumented(
            session_id,
            node_type,
            label,
            properties,
            embedding_id,
        );
        record_graph_op("insert_graph_node", __started, &__result);
        __result
    }

    pub fn insert_graph_node_instrumented(
        &self,
        session_id: &str,
        node_type: NodeType,
        label: &str,
        properties: &JsonValue,
        embedding_id: Option<i64>,
    ) -> Result<i64> {
        let sync_enabled = self
            .graph_get_sync_enabled(session_id, "default")
            .unwrap_or(false);

        let mut vector_clock = VectorClock::new();
        vector_clock.increment(&self.instance_id);
        let vc_json = vector_clock.to_json()?;

        let conn = self.conn();

        let mut stmt = conn.prepare(
            "INSERT INTO graph_nodes (session_id, node_type, label, properties, embedding_id,
                                     vector_clock, last_modified_by, sync_enabled)
             VALUES (?, ?, ?, ?, ?, ?, ?, ?) RETURNING id",
        )?;
        let id: i64 = stmt.query_row(
            params![
                session_id,
                node_type.as_str(),
                label,
                properties.to_string(),
                embedding_id,
                vc_json,
                self.instance_id,
                sync_enabled,
            ],
            |row| row.get(0),
        )?;

        if sync_enabled {
            let node_data = serde_json::json!({
                "id": id,
                "session_id": session_id,
                "node_type": node_type.as_str(),
                "label": label,
                "properties": properties,
                "embedding_id": embedding_id,
            });

            Self::append_changelog_with_conn(
                &conn,
                session_id,
                &self.instance_id,
                "node",
                id,
                "create",
                &vc_json,
                Some(&node_data.to_string()),
            )?;
        }

        Ok(id)
    }

    pub fn get_graph_node(&self, node_id: i64) -> Result<Option<GraphNode>> {
        let __started = std::time::Instant::now();
        let __result = self.get_graph_node_instrumented(node_id);
        record_graph_op("get_graph_node", __started, &__result);
        __result
    }

    pub fn get_graph_node_instrumented(&self, node_id: i64) -> Result<Option<GraphNode>> {
        let conn = self.conn();
        let mut stmt = conn.prepare(
            "SELECT id, session_id, node_type, label, properties, embedding_id,
                    CAST(created_at AS TEXT), CAST(updated_at AS TEXT)
             FROM graph_nodes WHERE id = ?",
        )?;
        let mut rows = stmt.query(params![node_id])?;
        if let Some(row) = rows.next()? {
            Ok(Some(Self::row_to_graph_node(row)?))
        } else {
            Ok(None)
        }
    }

    pub fn list_graph_nodes(
        &self,
        session_id: &str,
        node_type: Option<NodeType>,
        limit: Option<i64>,
    ) -> Result<Vec<GraphNode>> {
        let __started = std::time::Instant::now();
        let __result = self.list_graph_nodes_instrumented(session_id, node_type, limit);
        record_graph_op("list_graph_nodes", __started, &__result);
        __result
    }

    pub fn list_graph_nodes_instrumented(
        &self,
        session_id: &str,
        node_type: Option<NodeType>,
        limit: Option<i64>,
    ) -> Result<Vec<GraphNode>> {
        let conn = self.conn();

        let nodes = if let Some(nt) = node_type {
            let mut stmt = conn.prepare(
                "SELECT id, session_id, node_type, label, properties, embedding_id,
                        CAST(created_at AS TEXT), CAST(updated_at AS TEXT)
                 FROM graph_nodes WHERE session_id = ? AND node_type = ?
                 ORDER BY id DESC LIMIT ?",
            )?;
            let query = stmt.query(params![session_id, nt.as_str(), limit.unwrap_or(100)])?;
            Self::collect_graph_nodes(query)?
        } else {
            let mut stmt = conn.prepare(
                "SELECT id, session_id, node_type, label, properties, embedding_id,
                        CAST(created_at AS TEXT), CAST(updated_at AS TEXT)
                 FROM graph_nodes WHERE session_id = ?
                 ORDER BY id DESC LIMIT ?",
            )?;
            let query = stmt.query(params![session_id, limit.unwrap_or(100)])?;
            Self::collect_graph_nodes(query)?
        };

        Ok(nodes)
    }

    pub fn count_graph_nodes(&self, session_id: &str) -> Result<i64> {
        let __started = std::time::Instant::now();
        let __result = self.count_graph_nodes_instrumented(session_id);
        record_graph_op("count_graph_nodes", __started, &__result);
        __result
    }

    pub fn count_graph_nodes_instrumented(&self, session_id: &str) -> Result<i64> {
        let conn = self.conn();
        let mut stmt = conn.prepare("SELECT COUNT(*) FROM graph_nodes WHERE session_id = ?")?;
        let count: i64 = stmt.query_row(params![session_id], |row| row.get(0))?;
        Ok(count)
    }

    pub fn update_graph_node(&self, node_id: i64, properties: &JsonValue) -> Result<()> {
        let __started = std::time::Instant::now();
        let __result = self.update_graph_node_instrumented(node_id, properties);
        record_graph_op("update_graph_node", __started, &__result);
        __result
    }

    pub fn update_graph_node_instrumented(
        &self,
        node_id: i64,
        properties: &JsonValue,
    ) -> Result<()> {
        let conn = self.conn();

        let mut stmt = conn.prepare(
            "SELECT session_id, node_type, label, vector_clock, sync_enabled
             FROM graph_nodes WHERE id = ?",
        )?;

        let (session_id, node_type, label, current_vc_json, sync_enabled): (
            String,
            String,
            String,
            Option<String>,
            bool,
        ) = stmt.query_row(params![node_id], |row| {
            Ok((
                row.get(0)?,
                row.get(1)?,
                row.get(2)?,
                row.get(3)?,
                row.get(4).unwrap_or(false),
            ))
        })?;

        let mut vector_clock = if let Some(vc_json) = current_vc_json {
            VectorClock::from_json(&vc_json).unwrap_or_else(|_| VectorClock::new())
        } else {
            VectorClock::new()
        };
        vector_clock.increment(&self.instance_id);
        let vc_json = vector_clock.to_json()?;

        conn.execute(
            "UPDATE graph_nodes
             SET properties = ?,
                 vector_clock = ?,
                 last_modified_by = ?,
                 updated_at = CURRENT_TIMESTAMP
             WHERE id = ?",
            params![properties.to_string(), vc_json, self.instance_id, node_id],
        )?;

        if sync_enabled {
            let node_data = serde_json::json!({
                "id": node_id,
                "session_id": session_id,
                "node_type": node_type,
                "label": label,
                "properties": properties,
            });

            Self::append_changelog_with_conn(
                &conn,
                &session_id,
                &self.instance_id,
                "node",
                node_id,
                "update",
                &vc_json,
                Some(&node_data.to_string()),
            )?;
        }

        Ok(())
    }

    pub fn delete_graph_node(&self, node_id: i64) -> Result<()> {
        let __started = std::time::Instant::now();
        let __result = self.delete_graph_node_instrumented(node_id);
        record_graph_op("delete_graph_node", __started, &__result);
        __result
    }

    pub fn delete_graph_node_instrumented(&self, node_id: i64) -> Result<()> {
        let conn = self.conn();

        let mut stmt = conn.prepare(
            "SELECT session_id, node_type, label, properties, vector_clock, sync_enabled
             FROM graph_nodes WHERE id = ?",
        )?;

        let result = stmt.query_row(params![node_id], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, String>(3)?,
                row.get::<_, Option<String>>(4)?,
                row.get::<_, bool>(5).unwrap_or(false),
            ))
        });

        if let Ok((session_id, node_type, label, properties, current_vc_json, sync_enabled)) =
            result
        {
            if sync_enabled {
                let mut vector_clock = if let Some(vc_json) = current_vc_json {
                    VectorClock::from_json(&vc_json).unwrap_or_else(|_| VectorClock::new())
                } else {
                    VectorClock::new()
                };
                vector_clock.increment(&self.instance_id);
                let vc_json = vector_clock.to_json()?;

                conn.execute(
                    "INSERT INTO graph_tombstones
                     (session_id, entity_type, entity_id, deleted_by, vector_clock)
                     VALUES (?, ?, ?, ?, ?)",
                    params![session_id, "node", node_id, self.instance_id, vc_json],
                )?;

                let node_data = serde_json::json!({
                    "id": node_id,
                    "session_id": session_id,
                    "node_type": node_type,
                    "label": label,
                    "properties": properties,
                });

                Self::append_changelog_with_conn(
                    &conn,
                    &session_id,
                    &self.instance_id,
                    "node",
                    node_id,
                    "delete",
                    &vc_json,
                    Some(&node_data.to_string()),
                )?;
            }
        }

        let incident_edge_ids: Vec<i64> = {
            let mut edge_stmt =
                conn.prepare("SELECT id FROM graph_edges WHERE source_id = ? OR target_id = ?")?;
            let rows = edge_stmt.query_map(params![node_id, node_id], |row| row.get(0))?;
            rows.collect::<std::result::Result<Vec<_>, _>>()?
        };
        for edge_id in incident_edge_ids {
            self.delete_graph_edge_with_conn(&conn, edge_id)?;
        }

        conn.execute("DELETE FROM graph_nodes WHERE id = ?", params![node_id])?;
        Ok(())
    }

    // ---------- Graph Edge Operations ----------

    #[allow(clippy::too_many_arguments)]
    pub fn insert_graph_edge(
        &self,
        session_id: &str,
        source_id: i64,
        target_id: i64,
        edge_type: EdgeType,
        predicate: Option<&str>,
        properties: Option<&JsonValue>,
        weight: f32,
    ) -> Result<i64> {
        let __started = std::time::Instant::now();
        let __result = self.insert_graph_edge_instrumented(
            session_id, source_id, target_id, edge_type, predicate, properties, weight,
        );
        record_graph_op("insert_graph_edge", __started, &__result);
        __result
    }

    pub fn insert_graph_edge_instrumented(
        &self,
        session_id: &str,
        source_id: i64,
        target_id: i64,
        edge_type: EdgeType,
        predicate: Option<&str>,
        properties: Option<&JsonValue>,
        weight: f32,
    ) -> Result<i64> {
        let sync_enabled = self
            .graph_get_sync_enabled(session_id, "default")
            .unwrap_or(false);

        let mut vector_clock = VectorClock::new();
        vector_clock.increment(&self.instance_id);
        let vc_json = vector_clock.to_json()?;

        let conn = self.conn();

        // Validate that both endpoints exist in graph_nodes (DuckDB FKs were removed in migration 0019).
        let source_exists: bool = conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM graph_nodes WHERE id = ?)",
            params![source_id],
            |row| row.get(0),
        )?;
        if !source_exists {
            anyhow::bail!("cannot insert graph edge: source node {source_id} does not exist");
        }

        let target_exists: bool = conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM graph_nodes WHERE id = ?)",
            params![target_id],
            |row| row.get(0),
        )?;
        if !target_exists {
            anyhow::bail!("cannot insert graph edge: target node {target_id} does not exist");
        }

        let mut stmt = conn.prepare(
            "INSERT INTO graph_edges (session_id, source_id, target_id, edge_type, predicate, properties, weight,
                                     vector_clock, last_modified_by, sync_enabled)
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?) RETURNING id",
        )?;
        let props_str = properties.map(|p| p.to_string());
        let id: i64 = stmt.query_row(
            params![
                session_id,
                source_id,
                target_id,
                edge_type.as_str(),
                predicate,
                props_str,
                weight,
                vc_json,
                self.instance_id,
                sync_enabled,
            ],
            |row| row.get(0),
        )?;

        if sync_enabled {
            let edge_data = serde_json::json!({
                "id": id,
                "session_id": session_id,
                "source_id": source_id,
                "target_id": target_id,
                "edge_type": edge_type.as_str(),
                "predicate": predicate,
                "properties": properties,
                "weight": weight,
            });

            Self::append_changelog_with_conn(
                &conn,
                session_id,
                &self.instance_id,
                "edge",
                id,
                "insert",
                &vc_json,
                Some(&edge_data.to_string()),
            )?;
        }

        Ok(id)
    }

    pub fn get_graph_edge(&self, edge_id: i64) -> Result<Option<GraphEdge>> {
        let __started = std::time::Instant::now();
        let __result = self.get_graph_edge_instrumented(edge_id);
        record_graph_op("get_graph_edge", __started, &__result);
        __result
    }

    pub fn get_graph_edge_instrumented(&self, edge_id: i64) -> Result<Option<GraphEdge>> {
        let conn = self.conn();
        let mut stmt = conn.prepare(
            "SELECT id, session_id, source_id, target_id, edge_type, predicate, properties, weight,
                    CAST(temporal_start AS TEXT), CAST(temporal_end AS TEXT), CAST(created_at AS TEXT)
             FROM graph_edges WHERE id = ?",
        )?;
        let mut rows = stmt.query(params![edge_id])?;
        if let Some(row) = rows.next()? {
            Ok(Some(Self::row_to_graph_edge(row)?))
        } else {
            Ok(None)
        }
    }

    pub fn list_graph_edges(
        &self,
        session_id: &str,
        source_id: Option<i64>,
        target_id: Option<i64>,
    ) -> Result<Vec<GraphEdge>> {
        let __started = std::time::Instant::now();
        let __result = self.list_graph_edges_instrumented(session_id, source_id, target_id);
        record_graph_op("list_graph_edges", __started, &__result);
        __result
    }

    pub fn list_graph_edges_instrumented(
        &self,
        session_id: &str,
        source_id: Option<i64>,
        target_id: Option<i64>,
    ) -> Result<Vec<GraphEdge>> {
        let conn = self.conn();

        let edges = match (source_id, target_id) {
            (Some(src), Some(tgt)) => {
                let mut stmt = conn.prepare(
                    "SELECT id, session_id, source_id, target_id, edge_type, predicate, properties, weight,
                            CAST(temporal_start AS TEXT), CAST(temporal_end AS TEXT), CAST(created_at AS TEXT)
                     FROM graph_edges WHERE session_id = ? AND source_id = ? AND target_id = ?",
                )?;
                let query = stmt.query(params![session_id, src, tgt])?;
                Self::collect_graph_edges(query)?
            },
            (Some(src), None) => {
                let mut stmt = conn.prepare(
                    "SELECT id, session_id, source_id, target_id, edge_type, predicate, properties, weight,
                            CAST(temporal_start AS TEXT), CAST(temporal_end AS TEXT), CAST(created_at AS TEXT)
                     FROM graph_edges WHERE session_id = ? AND source_id = ?",
                )?;
                let query = stmt.query(params![session_id, src])?;
                Self::collect_graph_edges(query)?
            },
            (None, Some(tgt)) => {
                let mut stmt = conn.prepare(
                    "SELECT id, session_id, source_id, target_id, edge_type, predicate, properties, weight,
                            CAST(temporal_start AS TEXT), CAST(temporal_end AS TEXT), CAST(created_at AS TEXT)
                     FROM graph_edges WHERE session_id = ? AND target_id = ?",
                )?;
                let query = stmt.query(params![session_id, tgt])?;
                Self::collect_graph_edges(query)?
            },
            (None, None) => {
                let mut stmt = conn.prepare(
                    "SELECT id, session_id, source_id, target_id, edge_type, predicate, properties, weight,
                            CAST(temporal_start AS TEXT), CAST(temporal_end AS TEXT), CAST(created_at AS TEXT)
                     FROM graph_edges WHERE session_id = ?",
                )?;
                let query = stmt.query(params![session_id])?;
                Self::collect_graph_edges(query)?
            },
        };

        Ok(edges)
    }

    pub fn count_graph_edges(&self, session_id: &str) -> Result<i64> {
        let __started = std::time::Instant::now();
        let __result = self.count_graph_edges_instrumented(session_id);
        record_graph_op("count_graph_edges", __started, &__result);
        __result
    }

    pub fn count_graph_edges_instrumented(&self, session_id: &str) -> Result<i64> {
        let conn = self.conn();
        let mut stmt = conn.prepare("SELECT COUNT(*) FROM graph_edges WHERE session_id = ?")?;
        let count: i64 = stmt.query_row(params![session_id], |row| row.get(0))?;
        Ok(count)
    }

    pub fn delete_graph_edge(&self, edge_id: i64) -> Result<()> {
        let conn = self.conn();
        self.delete_graph_edge_with_conn(&conn, edge_id)
    }

    fn delete_graph_edge_with_conn(&self, conn: &Connection, edge_id: i64) -> Result<()> {
        let mut stmt = conn.prepare(
            "SELECT session_id, source_id, target_id, edge_type, predicate, properties, weight,
                    vector_clock, sync_enabled
             FROM graph_edges WHERE id = ?",
        )?;

        let result = stmt.query_row(params![edge_id], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, i64>(1)?,
                row.get::<_, i64>(2)?,
                row.get::<_, String>(3)?,
                row.get::<_, Option<String>>(4)?,
                row.get::<_, Option<String>>(5)?,
                row.get::<_, f32>(6)?,
                row.get::<_, Option<String>>(7)?,
                row.get::<_, bool>(8).unwrap_or(false),
            ))
        });

        if let Ok((
            session_id,
            source_id,
            target_id,
            edge_type,
            predicate,
            properties,
            weight,
            current_vc_json,
            sync_enabled,
        )) = result
        {
            if sync_enabled {
                let mut vector_clock = if let Some(vc_json) = current_vc_json {
                    VectorClock::from_json(&vc_json).unwrap_or_else(|_| VectorClock::new())
                } else {
                    VectorClock::new()
                };
                vector_clock.increment(&self.instance_id);
                let vc_json = vector_clock.to_json()?;

                conn.execute(
                    "INSERT INTO graph_tombstones
                     (session_id, entity_type, entity_id, deleted_by, vector_clock)
                     VALUES (?, ?, ?, ?, ?)",
                    params![session_id, "edge", edge_id, self.instance_id, vc_json],
                )?;

                let edge_data = serde_json::json!({
                    "id": edge_id,
                    "session_id": session_id,
                    "source_id": source_id,
                    "target_id": target_id,
                    "edge_type": edge_type,
                    "predicate": predicate,
                    "properties": properties,
                    "weight": weight,
                });

                Self::append_changelog_with_conn(
                    conn,
                    &session_id,
                    &self.instance_id,
                    "edge",
                    edge_id,
                    "delete",
                    &vc_json,
                    Some(&edge_data.to_string()),
                )?;
            }
        }

        conn.execute("DELETE FROM graph_edges WHERE id = ?", params![edge_id])?;
        Ok(())
    }

    // ---------- Graph Traversal Operations ----------

    pub fn find_shortest_path(
        &self,
        session_id: &str,
        source_id: i64,
        target_id: i64,
        max_hops: Option<usize>,
    ) -> Result<Option<GraphPath>> {
        let __started = std::time::Instant::now();
        let __result =
            self.find_shortest_path_instrumented(session_id, source_id, target_id, max_hops);
        record_graph_op("find_shortest_path", __started, &__result);
        __result
    }

    pub fn find_shortest_path_instrumented(
        &self,
        session_id: &str,
        source_id: i64,
        target_id: i64,
        max_hops: Option<usize>,
    ) -> Result<Option<GraphPath>> {
        let max_depth = max_hops.unwrap_or(10);

        let mut visited = HashSet::new();
        let mut queue = VecDeque::new();
        let mut parent_map = HashMap::new();

        queue.push_back((source_id, 0));
        visited.insert(source_id);

        while let Some((current_id, depth)) = queue.pop_front() {
            if current_id == target_id {
                let path = self.reconstruct_path(&parent_map, source_id, target_id)?;
                return Ok(Some(path));
            }

            if depth >= max_depth {
                continue;
            }

            let edges = self.list_graph_edges(session_id, Some(current_id), None)?;
            for edge in edges {
                let target = edge.target_id;
                if !visited.contains(&target) {
                    visited.insert(target);
                    parent_map.insert(target, (current_id, edge));
                    queue.push_back((target, depth + 1));
                }
            }
        }

        Ok(None)
    }

    pub fn traverse_neighbors(
        &self,
        session_id: &str,
        node_id: i64,
        direction: TraversalDirection,
        depth: usize,
    ) -> Result<Vec<GraphNode>> {
        let __started = std::time::Instant::now();
        let __result = self.traverse_neighbors_instrumented(session_id, node_id, direction, depth);
        record_graph_op("traverse_neighbors", __started, &__result);
        __result
    }

    pub fn traverse_neighbors_instrumented(
        &self,
        session_id: &str,
        node_id: i64,
        direction: TraversalDirection,
        depth: usize,
    ) -> Result<Vec<GraphNode>> {
        if depth == 0 {
            return Ok(vec![]);
        }

        let mut visited = HashSet::new();
        let mut result = Vec::new();
        let mut queue = VecDeque::new();

        queue.push_back((node_id, 0));
        visited.insert(node_id);

        while let Some((current_id, current_depth)) = queue.pop_front() {
            if current_depth > 0 {
                if let Some(node) = self.get_graph_node(current_id)? {
                    result.push(node);
                }
            }

            if current_depth >= depth {
                continue;
            }

            let edges = match direction {
                TraversalDirection::Outgoing => {
                    self.list_graph_edges(session_id, Some(current_id), None)?
                },
                TraversalDirection::Incoming => {
                    self.list_graph_edges(session_id, None, Some(current_id))?
                },
                TraversalDirection::Both => {
                    let mut out_edges =
                        self.list_graph_edges(session_id, Some(current_id), None)?;
                    let in_edges = self.list_graph_edges(session_id, None, Some(current_id))?;
                    out_edges.extend(in_edges);
                    out_edges
                },
            };

            for edge in edges {
                let next_id = match direction {
                    TraversalDirection::Outgoing => edge.target_id,
                    TraversalDirection::Incoming => edge.source_id,
                    TraversalDirection::Both if edge.source_id == current_id => edge.target_id,
                    TraversalDirection::Both => edge.source_id,
                };

                if !visited.contains(&next_id) {
                    visited.insert(next_id);
                    queue.push_back((next_id, current_depth + 1));
                }
            }
        }

        Ok(result)
    }

    /// Upsert a canonical node across all sessions in the project database by
    /// `(node_type, properties->>'canonical_key')`. Increments `touch_count` and
    /// merges any new properties on hit, or inserts a new node on miss.
    pub fn upsert_canonical_node(
        &self,
        session_id: &str,
        node_type: NodeType,
        label: &str,
        canonical_key: &str,
        properties: &JsonValue,
        embedding_id: Option<i64>,
    ) -> Result<i64> {
        let existing: Option<(i64, String)> = {
            let conn = self.conn();
            let mut stmt = conn.prepare(
                "SELECT id, properties FROM graph_nodes
                 WHERE node_type = ?
                   AND COALESCE(is_deleted, FALSE) = FALSE
                   AND json_extract_string(properties, '$.canonical_key') = ?
                 ORDER BY id ASC
                 LIMIT 1",
            )?;
            let mut rows = stmt.query(params![node_type.as_str(), canonical_key])?;
            if let Some(row) = rows.next()? {
                Some((row.get(0)?, row.get(1)?))
            } else {
                None
            }
        };

        if let Some((existing_id, existing_props_str)) = existing {
            let mut merged = serde_json::from_str::<JsonValue>(&existing_props_str)
                .unwrap_or_else(|_| JsonValue::Object(Map::new()));
            let Some(obj) = merged.as_object_mut() else {
                return Ok(existing_id);
            };
            let prev_count = obj.get("touch_count").and_then(|v| v.as_u64()).unwrap_or(1);
            if let Some(new_map) = properties.as_object() {
                for (k, v) in new_map.iter().filter(|(k, v)| {
                    k.as_str() != "touch_count" && k.as_str() != "canonical_key" && !v.is_null()
                }) {
                    obj.insert(k.clone(), v.clone());
                }
            }
            obj.insert("canonical_key".to_string(), JsonValue::from(canonical_key));
            obj.insert("touch_count".to_string(), JsonValue::from(prev_count + 1));
            obj.insert("last_session_id".to_string(), JsonValue::from(session_id));
            self.update_graph_node(existing_id, &merged)?;
            return Ok(existing_id);
        }

        let mut initial = properties.clone();
        if let Some(obj) = initial.as_object_mut() {
            obj.insert("canonical_key".to_string(), JsonValue::from(canonical_key));
            obj.entry("touch_count".to_string())
                .or_insert_with(|| JsonValue::from(1u64));
            obj.insert("last_session_id".to_string(), JsonValue::from(session_id));
        }
        self.insert_graph_node(session_id, node_type, label, &initial, embedding_id)
    }

    /// List graph nodes across all sessions in the project database, ordered by
    /// most recently updated first.
    pub fn list_project_graph_nodes(
        &self,
        node_type: Option<NodeType>,
        limit: Option<i64>,
    ) -> Result<Vec<GraphNode>> {
        let conn = self.conn();
        let lim = limit.unwrap_or(100);
        if let Some(nt) = node_type {
            let mut stmt = conn.prepare(
                "SELECT id, session_id, node_type, label, properties, embedding_id,
                        CAST(created_at AS TEXT), CAST(updated_at AS TEXT)
                 FROM graph_nodes
                 WHERE node_type = ?
                 ORDER BY updated_at DESC, id DESC
                 LIMIT ?",
            )?;
            let mut rows = stmt.query(params![nt.as_str(), lim])?;
            let mut out = Vec::new();
            while let Some(row) = rows.next()? {
                out.push(Self::row_to_graph_node(row)?);
            }
            Ok(out)
        } else {
            let mut stmt = conn.prepare(
                "SELECT id, session_id, node_type, label, properties, embedding_id,
                        CAST(created_at AS TEXT), CAST(updated_at AS TEXT)
                 FROM graph_nodes
                 ORDER BY updated_at DESC, id DESC
                 LIMIT ?",
            )?;
            let mut rows = stmt.query(params![lim])?;
            let mut out = Vec::new();
            while let Some(row) = rows.next()? {
                out.push(Self::row_to_graph_node(row)?);
            }
            Ok(out)
        }
    }

    /// List graph nodes across all sessions in the project database filtered by
    /// optional `node_type` and one or more `labels` (`label IN (...)`), ordered
    /// by most recently updated first.
    ///
    /// When `labels` is empty, delegates to [`Self::list_project_graph_nodes`].
    pub fn list_project_graph_nodes_by_labels(
        &self,
        node_type: Option<NodeType>,
        labels: &[&str],
        limit: Option<i64>,
    ) -> Result<Vec<GraphNode>> {
        if labels.is_empty() {
            return self.list_project_graph_nodes(node_type, limit);
        }
        let conn = self.conn();
        let lim = limit.unwrap_or(100);
        let placeholders = std::iter::repeat_n("?", labels.len())
            .collect::<Vec<_>>()
            .join(", ");

        let mut sql = String::from(
            "SELECT id, session_id, node_type, label, properties, embedding_id,
                    CAST(created_at AS TEXT), CAST(updated_at AS TEXT)
             FROM graph_nodes
             WHERE ",
        );
        let mut owned_params: Vec<duckdb::types::Value> = Vec::with_capacity(labels.len() + 2);
        if let Some(nt) = node_type {
            sql.push_str("node_type = ? AND ");
            owned_params.push(duckdb::types::Value::Text(nt.as_str().to_string()));
        }
        sql.push_str("label IN (");
        sql.push_str(&placeholders);
        sql.push_str(") ORDER BY updated_at DESC, id DESC LIMIT ?");
        for label in labels {
            owned_params.push(duckdb::types::Value::Text((*label).to_string()));
        }
        owned_params.push(duckdb::types::Value::BigInt(lim));

        let mut stmt = conn.prepare(&sql)?;
        let param_refs: Vec<&dyn duckdb::ToSql> = owned_params
            .iter()
            .map(|v| v as &dyn duckdb::ToSql)
            .collect();
        let mut rows = stmt.query(param_refs.as_slice())?;
        let mut out = Vec::new();
        while let Some(row) = rows.next()? {
            out.push(Self::row_to_graph_node(row)?);
        }
        Ok(out)
    }

    /// List graph edges across all sessions in the project database.
    pub fn list_project_graph_edges(
        &self,
        source_id: Option<i64>,
        target_id: Option<i64>,
    ) -> Result<Vec<GraphEdge>> {
        let conn = self.conn();
        match (source_id, target_id) {
            (Some(src), Some(tgt)) => {
                let mut stmt = conn.prepare(
                    "SELECT id, session_id, source_id, target_id, edge_type, predicate, properties, weight,
                            CAST(temporal_start AS TEXT), CAST(temporal_end AS TEXT), CAST(created_at AS TEXT)
                     FROM graph_edges WHERE source_id = ? AND target_id = ?",
                )?;
                let query = stmt.query(params![src, tgt])?;
                Self::collect_graph_edges(query)
            },
            (Some(src), None) => {
                let mut stmt = conn.prepare(
                    "SELECT id, session_id, source_id, target_id, edge_type, predicate, properties, weight,
                            CAST(temporal_start AS TEXT), CAST(temporal_end AS TEXT), CAST(created_at AS TEXT)
                     FROM graph_edges WHERE source_id = ?",
                )?;
                let query = stmt.query(params![src])?;
                Self::collect_graph_edges(query)
            },
            (None, Some(tgt)) => {
                let mut stmt = conn.prepare(
                    "SELECT id, session_id, source_id, target_id, edge_type, predicate, properties, weight,
                            CAST(temporal_start AS TEXT), CAST(temporal_end AS TEXT), CAST(created_at AS TEXT)
                     FROM graph_edges WHERE target_id = ?",
                )?;
                let query = stmt.query(params![tgt])?;
                Self::collect_graph_edges(query)
            },
            (None, None) => {
                let mut stmt = conn.prepare(
                    "SELECT id, session_id, source_id, target_id, edge_type, predicate, properties, weight,
                            CAST(temporal_start AS TEXT), CAST(temporal_end AS TEXT), CAST(created_at AS TEXT)
                     FROM graph_edges LIMIT 500",
                )?;
                let query = stmt.query([])?;
                Self::collect_graph_edges(query)
            },
        }
    }

    /// Project-scoped BFS neighbor traversal returning `(GraphNode, hop_depth, edge_weight)`.
    pub fn traverse_project_neighbors(
        &self,
        node_id: i64,
        direction: TraversalDirection,
        depth: usize,
        max_nodes: usize,
    ) -> Result<Vec<(GraphNode, usize, f32)>> {
        if depth == 0 || max_nodes == 0 {
            return Ok(vec![]);
        }
        let mut visited = HashSet::new();
        let mut result = Vec::new();
        let mut queue = VecDeque::new();
        queue.push_back((node_id, 0usize, 1.0f32));
        visited.insert(node_id);

        while let Some((current_id, current_depth, current_weight)) = queue.pop_front() {
            if current_depth > 0
                && let Some(node) = self.get_graph_node(current_id)?
            {
                result.push((node, current_depth, current_weight));
                if result.len() >= max_nodes {
                    break;
                }
            }
            if current_depth >= depth {
                continue;
            }
            let edges = match direction {
                TraversalDirection::Outgoing => {
                    self.list_project_graph_edges(Some(current_id), None)?
                },
                TraversalDirection::Incoming => {
                    self.list_project_graph_edges(None, Some(current_id))?
                },
                TraversalDirection::Both => {
                    let mut out_edges = self.list_project_graph_edges(Some(current_id), None)?;
                    out_edges.extend(self.list_project_graph_edges(None, Some(current_id))?);
                    out_edges
                },
            };
            for edge in edges {
                let next_id = match direction {
                    TraversalDirection::Outgoing => edge.target_id,
                    TraversalDirection::Incoming => edge.source_id,
                    TraversalDirection::Both if edge.source_id == current_id => edge.target_id,
                    TraversalDirection::Both => edge.source_id,
                };
                if visited.insert(next_id) {
                    queue.push_back((next_id, current_depth + 1, edge.weight));
                }
            }
        }
        Ok(result)
    }

    fn row_to_graph_node(row: &duckdb::Row) -> Result<GraphNode> {
        let id: i64 = row.get(0)?;
        let session_id: String = row.get(1)?;
        let node_type: String = row.get(2)?;
        let label: String = row.get(3)?;
        let properties: String = row.get(4)?;
        let embedding_id: Option<i64> = row.get(5)?;
        let created_at: String = row.get(6)?;
        let updated_at: String = row.get(7)?;

        Ok(GraphNode {
            id,
            session_id,
            node_type: NodeType::from_str(&node_type),
            label,
            properties: serde_json::from_str(&properties).unwrap_or(JsonValue::Null),
            embedding_id,
            created_at: created_at.parse().unwrap_or_else(|_| Utc::now()),
            updated_at: updated_at.parse().unwrap_or_else(|_| Utc::now()),
        })
    }

    fn row_to_graph_edge(row: &duckdb::Row) -> Result<GraphEdge> {
        let id: i64 = row.get(0)?;
        let session_id: String = row.get(1)?;
        let source_id: i64 = row.get(2)?;
        let target_id: i64 = row.get(3)?;
        let edge_type: String = row.get(4)?;
        let predicate: Option<String> = row.get(5)?;
        let properties: Option<String> = row.get(6)?;
        let weight: f32 = row.get(7)?;
        let temporal_start: Option<String> = row.get(8)?;
        let temporal_end: Option<String> = row.get(9)?;
        let created_at: String = row.get(10)?;

        Ok(GraphEdge {
            id,
            session_id,
            source_id,
            target_id,
            edge_type: EdgeType::from_str(&edge_type),
            predicate,
            properties: properties.and_then(|p| serde_json::from_str(&p).ok()),
            weight,
            temporal_start: temporal_start.and_then(|s| s.parse().ok()),
            temporal_end: temporal_end.and_then(|s| s.parse().ok()),
            created_at: created_at.parse().unwrap_or_else(|_| Utc::now()),
        })
    }

    fn collect_graph_nodes(mut rows: duckdb::Rows) -> Result<Vec<GraphNode>> {
        let mut nodes = Vec::new();
        while let Some(row) = rows.next()? {
            nodes.push(Self::row_to_graph_node(row)?);
        }
        Ok(nodes)
    }

    fn collect_graph_edges(mut rows: duckdb::Rows) -> Result<Vec<GraphEdge>> {
        let mut edges = Vec::new();
        while let Some(row) = rows.next()? {
            edges.push(Self::row_to_graph_edge(row)?);
        }
        Ok(edges)
    }

    fn reconstruct_path(
        &self,
        parent_map: &HashMap<i64, (i64, GraphEdge)>,
        source_id: i64,
        target_id: i64,
    ) -> Result<GraphPath> {
        let mut path_edges = Vec::new();
        let mut path_nodes = Vec::new();
        let mut current = target_id;
        let mut total_weight = 0.0;

        while current != source_id {
            if let Some((parent, edge)) = parent_map.get(&current) {
                path_edges.push(edge.clone());
                total_weight += edge.weight;
                current = *parent;
            } else {
                break;
            }
        }

        path_edges.reverse();

        if let Some(node) = self.get_graph_node(source_id)? {
            path_nodes.push(node);
        }
        for edge in &path_edges {
            if let Some(node) = self.get_graph_node(edge.target_id)? {
                path_nodes.push(node);
            }
        }

        Ok(GraphPath {
            length: path_edges.len(),
            weight: total_weight,
            nodes: path_nodes,
            edges: path_edges,
        })
    }

    // ===== Graph Synchronization Methods =====

    #[allow(clippy::too_many_arguments)]
    pub fn graph_changelog_append(
        &self,
        session_id: &str,
        instance_id: &str,
        entity_type: &str,
        entity_id: i64,
        operation: &str,
        vector_clock: &str,
        data: Option<&str>,
    ) -> Result<i64> {
        let __started = std::time::Instant::now();
        let __result = self.graph_changelog_append_instrumented(
            session_id,
            instance_id,
            entity_type,
            entity_id,
            operation,
            vector_clock,
            data,
        );
        record_graph_op("graph_changelog_append", __started, &__result);
        __result
    }

    #[allow(clippy::too_many_arguments)]
    fn append_changelog_with_conn(
        conn: &Connection,
        session_id: &str,
        instance_id: &str,
        entity_type: &str,
        entity_id: i64,
        operation: &str,
        vector_clock: &str,
        data: Option<&str>,
    ) -> Result<i64> {
        let mut stmt = conn.prepare(
            "INSERT INTO graph_changelog (session_id, instance_id, entity_type, entity_id, operation, vector_clock, data)
             VALUES (?, ?, ?, ?, ?, ?, ?) RETURNING id",
        )?;
        let id: i64 = stmt.query_row(
            params![
                session_id,
                instance_id,
                entity_type,
                entity_id,
                operation,
                vector_clock,
                data
            ],
            |row| row.get(0),
        )?;
        Ok(id)
    }

    pub fn graph_changelog_append_instrumented(
        &self,
        session_id: &str,
        instance_id: &str,
        entity_type: &str,
        entity_id: i64,
        operation: &str,
        vector_clock: &str,
        data: Option<&str>,
    ) -> Result<i64> {
        let conn = self.conn();
        Self::append_changelog_with_conn(
            &conn,
            session_id,
            instance_id,
            entity_type,
            entity_id,
            operation,
            vector_clock,
            data,
        )
    }

    pub fn graph_changelog_get_since(
        &self,
        session_id: &str,
        since_timestamp: &str,
    ) -> Result<Vec<ChangelogEntry>> {
        let __started = std::time::Instant::now();
        let __result = self.graph_changelog_get_since_instrumented(session_id, since_timestamp);
        record_graph_op("graph_changelog_get_since", __started, &__result);
        __result
    }

    pub fn graph_changelog_get_since_instrumented(
        &self,
        session_id: &str,
        since_timestamp: &str,
    ) -> Result<Vec<ChangelogEntry>> {
        let conn = self.conn();
        let mut stmt = conn.prepare(
            "SELECT id, session_id, instance_id, entity_type, entity_id, operation, vector_clock, data, CAST(created_at AS TEXT)
             FROM graph_changelog
             WHERE session_id = ? AND created_at > ?
             ORDER BY created_at ASC",
        )?;
        let mut rows = stmt.query(params![session_id, since_timestamp])?;
        let mut entries = Vec::new();
        while let Some(row) = rows.next()? {
            entries.push(ChangelogEntry::from_row(row)?);
        }
        Ok(entries)
    }

    pub fn graph_list_conflicts(
        &self,
        session_id: Option<&str>,
        limit: usize,
    ) -> Result<Vec<ChangelogEntry>> {
        let conn = self.conn();
        let mut entries = Vec::new();

        if let Some(sid) = session_id {
            let mut stmt = conn.prepare(
                "SELECT id, session_id, instance_id, entity_type, entity_id, operation, vector_clock, data, CAST(created_at AS TEXT)
                 FROM graph_changelog
                 WHERE operation = 'conflict' AND session_id = ?
                 ORDER BY created_at DESC
                 LIMIT ?",
            )?;
            let mut rows = stmt.query(params![sid, limit as i64])?;
            while let Some(row) = rows.next()? {
                entries.push(ChangelogEntry::from_row(row)?);
            }
        } else {
            let mut stmt = conn.prepare(
                "SELECT id, session_id, instance_id, entity_type, entity_id, operation, vector_clock, data, CAST(created_at AS TEXT)
                 FROM graph_changelog
                 WHERE operation = 'conflict'
                 ORDER BY created_at DESC
                 LIMIT ?",
            )?;
            let mut rows = stmt.query(params![limit as i64])?;
            while let Some(row) = rows.next()? {
                entries.push(ChangelogEntry::from_row(row)?);
            }
        }

        Ok(entries)
    }

    pub fn graph_changelog_prune(&self, days_to_keep: i64) -> Result<usize> {
        let __started = std::time::Instant::now();
        let __result = self.graph_changelog_prune_instrumented(days_to_keep);
        record_graph_op("graph_changelog_prune", __started, &__result);
        __result
    }

    pub fn graph_changelog_prune_instrumented(&self, days_to_keep: i64) -> Result<usize> {
        let conn = self.conn();
        let cutoff = Utc::now() - Duration::days(days_to_keep);
        let cutoff_str = cutoff.to_rfc3339();
        let deleted = conn.execute(
            "DELETE FROM graph_changelog WHERE created_at < ?",
            params![cutoff_str],
        )?;
        Ok(deleted)
    }

    pub fn graph_sync_state_get_metadata(
        &self,
        instance_id: &str,
        session_id: &str,
        graph_name: &str,
    ) -> Result<Option<SyncStateRecord>> {
        let conn = self.conn();
        let result: Result<SyncStateRecord, _> = conn.query_row(
            "SELECT vector_clock, CAST(last_sync_at AS TEXT)
             FROM graph_sync_state WHERE instance_id = ? AND session_id = ? AND graph_name = ?",
            params![instance_id, session_id, graph_name],
            |row| {
                Ok(SyncStateRecord {
                    vector_clock: row.get(0)?,
                    last_sync_at: row.get(1).ok(),
                })
            },
        );

        match result {
            Ok(record) => Ok(Some(record)),
            Err(duckdb::Error::QueryReturnedNoRows) => Ok(None),
            Err(e) => Err(e.into()),
        }
    }

    pub fn graph_sync_state_get(
        &self,
        instance_id: &str,
        session_id: &str,
        graph_name: &str,
    ) -> Result<Option<String>> {
        let __started = std::time::Instant::now();
        let __result = self.graph_sync_state_get_instrumented(instance_id, session_id, graph_name);
        record_graph_op("graph_sync_state_get", __started, &__result);
        __result
    }

    pub fn graph_sync_state_get_instrumented(
        &self,
        instance_id: &str,
        session_id: &str,
        graph_name: &str,
    ) -> Result<Option<String>> {
        Ok(self
            .graph_sync_state_get_metadata(instance_id, session_id, graph_name)?
            .map(|r| r.vector_clock))
    }

    pub fn graph_sync_state_update(
        &self,
        instance_id: &str,
        session_id: &str,
        graph_name: &str,
        vector_clock: &str,
    ) -> Result<()> {
        let __started = std::time::Instant::now();
        let __result = self.graph_sync_state_update_instrumented(
            instance_id,
            session_id,
            graph_name,
            vector_clock,
        );
        record_graph_op("graph_sync_state_update", __started, &__result);
        __result
    }

    pub fn graph_sync_state_update_instrumented(
        &self,
        instance_id: &str,
        session_id: &str,
        graph_name: &str,
        vector_clock: &str,
    ) -> Result<()> {
        let conn = self.conn();
        conn.execute(
            "INSERT INTO graph_sync_state (instance_id, session_id, graph_name, vector_clock, last_sync_at)
             VALUES (?, ?, ?, ?, now())
             ON CONFLICT (instance_id, session_id, graph_name)
             DO UPDATE SET vector_clock = EXCLUDED.vector_clock, last_sync_at = now()",
            params![instance_id, session_id, graph_name, vector_clock],
        )?;
        Ok(())
    }

    pub fn graph_set_sync_enabled(
        &self,
        session_id: &str,
        graph_name: &str,
        enabled: bool,
    ) -> Result<()> {
        let __started = std::time::Instant::now();
        let __result = self.graph_set_sync_enabled_instrumented(session_id, graph_name, enabled);
        record_graph_op("graph_set_sync_enabled", __started, &__result);
        __result
    }

    pub fn graph_set_sync_enabled_instrumented(
        &self,
        session_id: &str,
        graph_name: &str,
        enabled: bool,
    ) -> Result<()> {
        let conn = self.conn();
        // Upsert: insert if not exists, update if exists
        conn.execute(
            "INSERT INTO graph_metadata (session_id, graph_name, sync_enabled)
             VALUES (?, ?, ?)
             ON CONFLICT (session_id, graph_name) DO UPDATE SET sync_enabled = EXCLUDED.sync_enabled",
            params![session_id, graph_name, enabled],
        )?;
        Ok(())
    }

    pub fn graph_get_sync_enabled(&self, session_id: &str, graph_name: &str) -> Result<bool> {
        let conn = self.conn();
        let result: Result<bool, _> = conn.query_row(
            "SELECT sync_enabled FROM graph_metadata WHERE session_id = ? AND graph_name = ?",
            params![session_id, graph_name],
            |row| row.get(0),
        );
        match result {
            Ok(enabled) => Ok(enabled),
            Err(duckdb::Error::QueryReturnedNoRows) => Ok(false),
            Err(e) => Err(e.into()),
        }
    }

    pub fn graph_set_sync_config(
        &self,
        session_id: &str,
        graph_name: &str,
        sync_enabled: bool,
        conflict_resolution_strategy: Option<&str>,
        sync_interval_seconds: Option<u64>,
    ) -> Result<GraphSyncConfig> {
        let conn = self.conn();

        // Load existing config to preserve unrelated keys
        let existing_config_value: JsonValue = conn
            .query_row(
                "SELECT config FROM graph_metadata WHERE session_id = ? AND graph_name = ?",
                params![session_id, graph_name],
                |row| row.get::<_, Option<String>>(0),
            )
            .unwrap_or(None)
            .as_deref()
            .and_then(|s| serde_json::from_str(s).ok())
            .unwrap_or_else(|| JsonValue::Object(Map::new()));

        let mut root_obj = existing_config_value
            .as_object()
            .cloned()
            .unwrap_or_default();
        let mut sync_obj = root_obj
            .get("sync")
            .and_then(|v| v.as_object())
            .cloned()
            .unwrap_or_default();

        let final_strategy = conflict_resolution_strategy
            .map(|s| s.to_string())
            .or_else(|| {
                sync_obj
                    .get("conflict_resolution_strategy")
                    .and_then(|v| v.as_str().map(|s| s.to_string()))
            })
            .or_else(|| Some("vector_clock".to_string()));

        let final_interval = sync_interval_seconds
            .or_else(|| {
                sync_obj
                    .get("sync_interval_seconds")
                    .and_then(|v| v.as_u64())
            })
            .or(Some(60));

        if let Some(strategy) = final_strategy.clone() {
            sync_obj.insert(
                "conflict_resolution_strategy".to_string(),
                JsonValue::String(strategy),
            );
        }
        if let Some(interval) = final_interval {
            sync_obj.insert(
                "sync_interval_seconds".to_string(),
                JsonValue::from(interval),
            );
        }

        root_obj.insert("sync".to_string(), JsonValue::Object(sync_obj));
        let merged_config = JsonValue::Object(root_obj).to_string();

        conn.execute(
            "INSERT INTO graph_metadata (session_id, graph_name, sync_enabled, config, updated_at)
             VALUES (?, ?, ?, ?, now())
             ON CONFLICT (session_id, graph_name)
             DO UPDATE SET sync_enabled = EXCLUDED.sync_enabled,
                           config = EXCLUDED.config,
                           updated_at = now()",
            params![session_id, graph_name, sync_enabled, merged_config],
        )?;

        Ok(GraphSyncConfig {
            sync_enabled,
            conflict_resolution_strategy: final_strategy,
            sync_interval_seconds: final_interval,
        })
    }

    pub fn graph_get_sync_config(
        &self,
        session_id: &str,
        graph_name: &str,
    ) -> Result<GraphSyncConfig> {
        let conn = self.conn();
        let result: Result<(bool, Option<String>), _> = conn.query_row(
            "SELECT sync_enabled, config FROM graph_metadata WHERE session_id = ? AND graph_name = ?",
            params![session_id, graph_name],
            |row| Ok((row.get(0)?, row.get(1)?)),
        );

        match result {
            Ok((sync_enabled, config_json)) => {
                let config_value: JsonValue = config_json
                    .as_deref()
                    .and_then(|s| serde_json::from_str(s).ok())
                    .unwrap_or_else(|| JsonValue::Object(Map::new()));
                let sync_obj = config_value
                    .get("sync")
                    .and_then(|v| v.as_object())
                    .cloned()
                    .unwrap_or_default();

                Ok(GraphSyncConfig {
                    sync_enabled,
                    conflict_resolution_strategy: sync_obj
                        .get("conflict_resolution_strategy")
                        .and_then(|v| v.as_str())
                        .map(|s| s.to_string())
                        .or_else(|| Some("vector_clock".to_string())),
                    sync_interval_seconds: sync_obj
                        .get("sync_interval_seconds")
                        .and_then(|v| v.as_u64())
                        .or(Some(60)),
                })
            },
            Err(duckdb::Error::QueryReturnedNoRows) => Ok(GraphSyncConfig::default()),
            Err(e) => Err(e.into()),
        }
    }

    pub fn graph_list(&self, session_id: &str) -> Result<Vec<String>> {
        let conn = self.conn();
        let mut stmt = conn.prepare(
            "SELECT DISTINCT graph_name FROM graph_metadata WHERE session_id = ?
             UNION
             SELECT DISTINCT 'default' as graph_name
             FROM graph_nodes WHERE session_id = ?
             ORDER BY graph_name",
        )?;

        let mut graphs = Vec::new();
        let mut rows = stmt.query(params![session_id, session_id])?;
        while let Some(row) = rows.next()? {
            let graph_name: String = row.get(0)?;
            graphs.push(graph_name);
        }

        if graphs.is_empty() {
            let node_count: i64 = conn.query_row(
                "SELECT COUNT(*) FROM graph_nodes WHERE session_id = ?",
                params![session_id],
                |row| row.get(0),
            )?;
            if node_count > 0 {
                graphs.push("default".to_string());
            }
        }

        Ok(graphs)
    }

    /// List all sync-enabled graphs across all sessions
    pub fn graph_list_sync_enabled(&self) -> Result<Vec<(String, String)>> {
        let conn = self.conn();
        let mut stmt = conn.prepare(
            "SELECT session_id, graph_name FROM graph_metadata WHERE sync_enabled = TRUE ORDER BY session_id, graph_name",
        )?;

        let mut results = Vec::new();
        let mut rows = stmt.query(params![])?;
        while let Some(row) = rows.next()? {
            let session_id: String = row.get(0)?;
            let graph_name: String = row.get(1)?;
            results.push((session_id, graph_name));
        }

        Ok(results)
    }

    pub fn graph_get_node_with_sync(&self, node_id: i64) -> Result<Option<SyncedNodeRecord>> {
        let conn = self.conn();
        let result: Result<SyncedNodeRecord, _> = conn.query_row(
            "SELECT id, session_id, node_type, label, properties, embedding_id,
                    CAST(created_at AS TEXT), CAST(updated_at AS TEXT),
                    COALESCE(vector_clock, '{}'), last_modified_by, is_deleted, sync_enabled
             FROM graph_nodes WHERE id = ?",
            params![node_id],
            SyncedNodeRecord::from_row,
        );
        match result {
            Ok(node) => Ok(Some(node)),
            Err(duckdb::Error::QueryReturnedNoRows) => Ok(None),
            Err(e) => Err(e.into()),
        }
    }

    pub fn graph_list_nodes_with_sync(
        &self,
        session_id: &str,
        sync_enabled_only: bool,
        include_deleted: bool,
    ) -> Result<Vec<SyncedNodeRecord>> {
        let conn = self.conn();
        let mut query = String::from(
            "SELECT id, session_id, node_type, label, properties, embedding_id,
                    CAST(created_at AS TEXT), CAST(updated_at AS TEXT),
                    COALESCE(vector_clock, '{}'), last_modified_by, is_deleted, sync_enabled
             FROM graph_nodes WHERE session_id = ?",
        );

        if sync_enabled_only {
            query.push_str(" AND sync_enabled = TRUE");
        }
        if !include_deleted {
            query.push_str(" AND is_deleted = FALSE");
        }
        query.push_str(" ORDER BY created_at ASC");

        let mut stmt = conn.prepare(&query)?;
        let mut rows = stmt.query(params![session_id])?;
        let mut nodes = Vec::new();
        while let Some(row) = rows.next()? {
            nodes.push(SyncedNodeRecord::from_row(row)?);
        }
        Ok(nodes)
    }

    pub fn graph_get_edge_with_sync(&self, edge_id: i64) -> Result<Option<SyncedEdgeRecord>> {
        let conn = self.conn();
        let result: Result<SyncedEdgeRecord, _> = conn.query_row(
            "SELECT id, session_id, source_id, target_id, edge_type, predicate, properties, weight,
                    CAST(temporal_start AS TEXT), CAST(temporal_end AS TEXT), CAST(created_at AS TEXT),
                    COALESCE(vector_clock, '{}'), last_modified_by, is_deleted, sync_enabled
             FROM graph_edges WHERE id = ?",
            params![edge_id],
            SyncedEdgeRecord::from_row,
        );
        match result {
            Ok(edge) => Ok(Some(edge)),
            Err(duckdb::Error::QueryReturnedNoRows) => Ok(None),
            Err(e) => Err(e.into()),
        }
    }

    pub fn graph_list_edges_with_sync(
        &self,
        session_id: &str,
        sync_enabled_only: bool,
        include_deleted: bool,
    ) -> Result<Vec<SyncedEdgeRecord>> {
        let conn = self.conn();
        let mut query = String::from(
            "SELECT id, session_id, source_id, target_id, edge_type, predicate, properties, weight,
                    CAST(temporal_start AS TEXT), CAST(temporal_end AS TEXT), CAST(created_at AS TEXT),
                    COALESCE(vector_clock, '{}'), last_modified_by, is_deleted, sync_enabled
             FROM graph_edges WHERE session_id = ?",
        );

        if sync_enabled_only {
            query.push_str(" AND sync_enabled = TRUE");
        }
        if !include_deleted {
            query.push_str(" AND is_deleted = FALSE");
        }
        query.push_str(" ORDER BY created_at ASC");

        let mut stmt = conn.prepare(&query)?;
        let mut rows = stmt.query(params![session_id])?;
        let mut edges = Vec::new();
        while let Some(row) = rows.next()? {
            edges.push(SyncedEdgeRecord::from_row(row)?);
        }
        Ok(edges)
    }

    pub fn graph_update_node_sync_metadata(
        &self,
        node_id: i64,
        vector_clock: &str,
        last_modified_by: &str,
        sync_enabled: bool,
    ) -> Result<()> {
        let conn = self.conn();
        conn.execute(
            "UPDATE graph_nodes SET vector_clock = ?, last_modified_by = ?, sync_enabled = ?, updated_at = CURRENT_TIMESTAMP
             WHERE id = ?",
            params![vector_clock, last_modified_by, sync_enabled, node_id],
        )?;
        Ok(())
    }

    pub fn graph_update_edge_sync_metadata(
        &self,
        edge_id: i64,
        vector_clock: &str,
        last_modified_by: &str,
        sync_enabled: bool,
    ) -> Result<()> {
        let conn = self.conn();
        conn.execute(
            "UPDATE graph_edges SET vector_clock = ?, last_modified_by = ?, sync_enabled = ?
             WHERE id = ?",
            params![vector_clock, last_modified_by, sync_enabled, edge_id],
        )?;
        Ok(())
    }

    pub fn graph_mark_node_deleted(
        &self,
        node_id: i64,
        vector_clock: &str,
        deleted_by: &str,
    ) -> Result<()> {
        let conn = self.conn();
        conn.execute(
            "UPDATE graph_nodes SET is_deleted = TRUE, vector_clock = ?, last_modified_by = ?, updated_at = CURRENT_TIMESTAMP
             WHERE id = ?",
            params![vector_clock, deleted_by, node_id],
        )?;
        Ok(())
    }

    pub fn graph_mark_edge_deleted(
        &self,
        edge_id: i64,
        vector_clock: &str,
        deleted_by: &str,
    ) -> Result<()> {
        let conn = self.conn();
        conn.execute(
            "UPDATE graph_edges SET is_deleted = TRUE, vector_clock = ?, last_modified_by = ?
             WHERE id = ?",
            params![vector_clock, deleted_by, edge_id],
        )?;
        Ok(())
    }
}

#[derive(Debug, Clone)]
pub struct SyncStateRecord {
    pub vector_clock: String,
    pub last_sync_at: Option<String>,
}

#[derive(Debug, Clone)]
pub struct GraphSyncConfig {
    pub sync_enabled: bool,
    pub conflict_resolution_strategy: Option<String>,
    pub sync_interval_seconds: Option<u64>,
}

impl Default for GraphSyncConfig {
    fn default() -> Self {
        Self {
            sync_enabled: false,
            conflict_resolution_strategy: Some("vector_clock".to_string()),
            sync_interval_seconds: Some(60),
        }
    }
}

#[derive(Debug, Clone)]
pub struct ChangelogEntry {
    pub id: i64,
    pub session_id: String,
    pub instance_id: String,
    pub entity_type: String,
    pub entity_id: i64,
    pub operation: String,
    pub vector_clock: String,
    pub data: Option<String>,
    pub created_at: DateTime<Utc>,
}

impl ChangelogEntry {
    fn from_row(row: &duckdb::Row) -> Result<Self, duckdb::Error> {
        let id: i64 = row.get(0)?;
        let session_id: String = row.get(1)?;
        let instance_id: String = row.get(2)?;
        let entity_type: String = row.get(3)?;
        let entity_id: i64 = row.get(4)?;
        let operation: String = row.get(5)?;
        let vector_clock: String = row.get(6)?;
        let data: Option<String> = row.get(7)?;
        let created_at_str: String = row.get(8)?;

        Ok(ChangelogEntry {
            id,
            session_id,
            instance_id,
            entity_type,
            entity_id,
            operation,
            vector_clock,
            data,
            created_at: created_at_str.parse().unwrap_or_else(|_| Utc::now()),
        })
    }
}

#[derive(Debug, Clone)]
pub struct SyncedNodeRecord {
    pub id: i64,
    pub session_id: String,
    pub node_type: String,
    pub label: String,
    pub properties: JsonValue,
    pub embedding_id: Option<i64>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
    pub vector_clock: String,
    pub last_modified_by: Option<String>,
    pub is_deleted: bool,
    pub sync_enabled: bool,
}

impl SyncedNodeRecord {
    fn from_row(row: &duckdb::Row) -> Result<Self, duckdb::Error> {
        let id: i64 = row.get(0)?;
        let session_id: String = row.get(1)?;
        let node_type: String = row.get(2)?;
        let label: String = row.get(3)?;
        let properties_str: String = row.get(4)?;
        let properties: JsonValue = serde_json::from_str(&properties_str).map_err(|e| {
            duckdb::Error::FromSqlConversionFailure(4, duckdb::types::Type::Text, Box::new(e))
        })?;
        let embedding_id: Option<i64> = row.get(5)?;
        let created_at_str: String = row.get(6)?;
        let updated_at_str: String = row.get(7)?;
        let vector_clock: String = row.get(8)?;
        let last_modified_by: Option<String> = row.get(9)?;
        let is_deleted: bool = row.get(10)?;
        let sync_enabled: bool = row.get(11)?;

        Ok(SyncedNodeRecord {
            id,
            session_id,
            node_type,
            label,
            properties,
            embedding_id,
            created_at: created_at_str.parse().unwrap_or_else(|_| Utc::now()),
            updated_at: updated_at_str.parse().unwrap_or_else(|_| Utc::now()),
            vector_clock,
            last_modified_by,
            is_deleted,
            sync_enabled,
        })
    }
}

#[derive(Debug, Clone)]
pub struct SyncedEdgeRecord {
    pub id: i64,
    pub session_id: String,
    pub source_id: i64,
    pub target_id: i64,
    pub edge_type: String,
    pub predicate: Option<String>,
    pub properties: Option<JsonValue>,
    pub weight: f32,
    pub temporal_start: Option<DateTime<Utc>>,
    pub temporal_end: Option<DateTime<Utc>>,
    pub created_at: DateTime<Utc>,
    pub vector_clock: String,
    pub last_modified_by: Option<String>,
    pub is_deleted: bool,
    pub sync_enabled: bool,
}

impl SyncedEdgeRecord {
    fn from_row(row: &duckdb::Row) -> Result<Self, duckdb::Error> {
        let id: i64 = row.get(0)?;
        let session_id: String = row.get(1)?;
        let source_id: i64 = row.get(2)?;
        let target_id: i64 = row.get(3)?;
        let edge_type: String = row.get(4)?;
        let predicate: Option<String> = row.get(5)?;
        let properties_str: Option<String> = row.get(6)?;
        let properties: Option<JsonValue> = properties_str
            .as_ref()
            .and_then(|s| serde_json::from_str(s).ok());
        let weight: f32 = row.get(7)?;
        let temporal_start_str: Option<String> = row.get(8)?;
        let temporal_end_str: Option<String> = row.get(9)?;
        let created_at_str: String = row.get(10)?;
        let vector_clock: String = row.get(11)?;
        let last_modified_by: Option<String> = row.get(12)?;
        let is_deleted: bool = row.get(13)?;
        let sync_enabled: bool = row.get(14)?;

        Ok(SyncedEdgeRecord {
            id,
            session_id,
            source_id,
            target_id,
            edge_type,
            predicate,
            properties,
            weight,
            temporal_start: temporal_start_str.and_then(|s| s.parse().ok()),
            temporal_end: temporal_end_str.and_then(|s| s.parse().ok()),
            created_at: created_at_str.parse().unwrap_or_else(|_| Utc::now()),
            vector_clock,
            last_modified_by,
            is_deleted,
            sync_enabled,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use anyhow::Result;
    use serde_json::json;

    fn setup_store() -> KnowledgeGraphStore {
        setup_store_with(|_| {})
    }

    fn setup_store_with<F>(extra: F) -> KnowledgeGraphStore
    where
        F: FnOnce(&Connection),
    {
        let conn = Connection::open_in_memory().expect("open in-memory database");
        conn.execute_batch(
            r#"
            CREATE SEQUENCE IF NOT EXISTS graph_nodes_id_seq START 1;
            CREATE SEQUENCE IF NOT EXISTS graph_edges_id_seq START 1;
            CREATE SEQUENCE IF NOT EXISTS graph_metadata_id_seq START 1;
            CREATE SEQUENCE IF NOT EXISTS graph_changelog_id_seq START 1;
            CREATE SEQUENCE IF NOT EXISTS graph_tombstones_id_seq START 1;

            CREATE TABLE graph_nodes (
                id BIGINT PRIMARY KEY DEFAULT nextval('graph_nodes_id_seq'),
                session_id TEXT NOT NULL,
                node_type TEXT NOT NULL,
                label TEXT NOT NULL,
                properties TEXT NOT NULL,
                embedding_id BIGINT,
                created_at TIMESTAMP DEFAULT CURRENT_TIMESTAMP,
                updated_at TIMESTAMP DEFAULT CURRENT_TIMESTAMP,
                vector_clock TEXT DEFAULT '{}',
                last_modified_by TEXT,
                is_deleted BOOLEAN DEFAULT FALSE,
                sync_enabled BOOLEAN DEFAULT FALSE
            );

            CREATE TABLE graph_edges (
                id BIGINT PRIMARY KEY DEFAULT nextval('graph_edges_id_seq'),
                session_id TEXT NOT NULL,
                source_id BIGINT NOT NULL,
                target_id BIGINT NOT NULL,
                edge_type TEXT NOT NULL,
                predicate TEXT,
                properties TEXT,
                weight REAL DEFAULT 1.0,
                temporal_start TIMESTAMP,
                temporal_end TIMESTAMP,
                created_at TIMESTAMP DEFAULT CURRENT_TIMESTAMP,
                vector_clock TEXT DEFAULT '{}',
                last_modified_by TEXT,
                is_deleted BOOLEAN DEFAULT FALSE,
                sync_enabled BOOLEAN DEFAULT FALSE
            );

            CREATE TABLE graph_metadata (
                id BIGINT PRIMARY KEY DEFAULT nextval('graph_metadata_id_seq'),
                session_id TEXT NOT NULL,
                graph_name TEXT NOT NULL,
                is_created BOOLEAN DEFAULT FALSE,
                schema_version INTEGER DEFAULT 1,
                config TEXT,
                created_at TIMESTAMP DEFAULT CURRENT_TIMESTAMP,
                updated_at TIMESTAMP DEFAULT CURRENT_TIMESTAMP,
                sync_enabled BOOLEAN DEFAULT FALSE,
                UNIQUE(session_id, graph_name)
            );

            CREATE TABLE graph_changelog (
                id BIGINT PRIMARY KEY DEFAULT nextval('graph_changelog_id_seq'),
                session_id TEXT NOT NULL,
                instance_id TEXT NOT NULL,
                entity_type TEXT NOT NULL,
                entity_id BIGINT NOT NULL,
                operation TEXT NOT NULL,
                vector_clock TEXT NOT NULL,
                data TEXT,
                created_at TIMESTAMP DEFAULT CURRENT_TIMESTAMP
            );

            CREATE TABLE graph_sync_state (
                instance_id TEXT NOT NULL,
                session_id TEXT NOT NULL,
                graph_name TEXT NOT NULL,
                vector_clock TEXT NOT NULL,
                last_sync_at TIMESTAMP DEFAULT CURRENT_TIMESTAMP,
                PRIMARY KEY (instance_id, session_id, graph_name)
            );

            CREATE TABLE graph_tombstones (
                id BIGINT PRIMARY KEY DEFAULT nextval('graph_tombstones_id_seq'),
                session_id TEXT NOT NULL,
                entity_type TEXT NOT NULL,
                entity_id BIGINT NOT NULL,
                deleted_by TEXT NOT NULL,
                vector_clock TEXT NOT NULL,
                created_at TIMESTAMP DEFAULT CURRENT_TIMESTAMP
            );
            "#,
        )
        .expect("create graph schema");

        extra(&conn);

        KnowledgeGraphStore::from_connection(conn, "test-instance")
    }

    #[test]
    fn insert_update_delete_node_flow() -> Result<()> {
        let store = setup_store();
        let props = json!({ "kind": "repository" });
        let node_id =
            store.insert_graph_node("session", NodeType::Entity, "SpecAI", &props, None)?;

        let nodes = store.list_graph_nodes("session", None, Some(10))?;
        assert_eq!(nodes.len(), 1);
        assert_eq!(nodes[0].label, "SpecAI");

        let updated_props = json!({ "kind": "repository", "stars": 42 });
        store.update_graph_node(node_id, &updated_props)?;
        let updated = store.get_graph_node(node_id)?.expect("node exists");
        assert_eq!(updated.properties["stars"], 42);

        store.delete_graph_node(node_id)?;
        assert!(store.get_graph_node(node_id)?.is_none());
        Ok(())
    }

    #[test]
    fn update_and_delete_referenced_goal_node() -> Result<()> {
        let store = setup_store();
        let goal_id = store.insert_graph_node(
            "session",
            NodeType::Goal,
            "Goal",
            &json!({ "status": "pending" }),
            None,
        )?;
        let tool_id = store.insert_graph_node(
            "session",
            NodeType::ToolResult,
            "read_file",
            &json!({ "success": true }),
            None,
        )?;

        let out_edge = store.insert_graph_edge(
            "session",
            goal_id,
            tool_id,
            EdgeType::RelatesTo,
            None,
            None,
            1.0,
        )?;
        let in_edge = store.insert_graph_edge(
            "session",
            tool_id,
            goal_id,
            EdgeType::CausedBy,
            None,
            None,
            1.0,
        )?;

        store.update_graph_node(
            goal_id,
            &json!({ "status": "completed", "satisfied": true }),
        )?;
        let updated = store.get_graph_node(goal_id)?.expect("goal exists");
        assert_eq!(updated.properties["status"], "completed");
        assert_eq!(store.list_graph_edges("session", None, None)?.len(), 2);
        assert!(store.get_graph_edge(out_edge)?.is_some());
        assert!(store.get_graph_edge(in_edge)?.is_some());

        // Deleting the node should also remove incident edges.
        store.delete_graph_node(goal_id)?;
        assert!(store.get_graph_node(goal_id)?.is_none());
        assert!(store.list_graph_edges("session", None, None)?.is_empty());
        Ok(())
    }

    #[test]
    fn insert_graph_edge_rejects_missing_or_deleted_endpoints() -> Result<()> {
        let store = setup_store();
        let a = store.insert_graph_node("session", NodeType::Entity, "A", &json!({}), None)?;
        let b = store.insert_graph_node("session", NodeType::Entity, "B", &json!({}), None)?;

        let missing_src =
            store.insert_graph_edge("session", 9999, b, EdgeType::RelatesTo, None, None, 1.0);
        assert!(missing_src.is_err());
        assert!(
            missing_src
                .unwrap_err()
                .to_string()
                .contains("source node 9999 does not exist")
        );

        let missing_tgt =
            store.insert_graph_edge("session", a, 9999, EdgeType::RelatesTo, None, None, 1.0);
        assert!(missing_tgt.is_err());
        assert!(
            missing_tgt
                .unwrap_err()
                .to_string()
                .contains("target node 9999 does not exist")
        );

        store.delete_graph_node(b)?;

        assert!(
            store
                .insert_graph_edge("session", a, b, EdgeType::RelatesTo, None, None, 1.0)
                .is_err()
        );
        assert!(
            store
                .insert_graph_edge("session", b, a, EdgeType::RelatesTo, None, None, 1.0)
                .is_err()
        );
        assert!(store.list_graph_edges("session", None, None)?.is_empty());
        Ok(())
    }

    #[test]
    fn delete_graph_node_records_tombstone_and_changelog_for_synced_incident_edges() -> Result<()> {
        let store = setup_store();

        // Create nodes while sync is disabled so the deleted node itself has sync_enabled = false.
        let a = store.insert_graph_node("session", NodeType::Entity, "A", &json!({}), None)?;
        let b = store.insert_graph_node("session", NodeType::Entity, "B", &json!({}), None)?;

        // Enable sync so incident edges are created with sync_enabled = true.
        store.graph_set_sync_enabled("session", "default", true)?;
        let out_edge =
            store.insert_graph_edge("session", a, b, EdgeType::RelatesTo, None, None, 1.0)?;
        let in_edge =
            store.insert_graph_edge("session", b, a, EdgeType::CausedBy, None, None, 1.0)?;

        store.delete_graph_node(a)?;

        assert!(store.get_graph_node(a)?.is_none());
        assert!(store.get_graph_edge(out_edge)?.is_none());
        assert!(store.get_graph_edge(in_edge)?.is_none());

        let tombstones: Vec<(String, i64)> = {
            let conn = store.conn();
            let mut stmt = conn.prepare(
                "SELECT entity_type, entity_id FROM graph_tombstones WHERE session_id = ? ORDER BY entity_id",
            )?;
            let rows = stmt.query_map(params!["session"], |row| Ok((row.get(0)?, row.get(1)?)))?;
            rows.collect::<std::result::Result<Vec<_>, _>>()?
        };
        assert_eq!(
            tombstones,
            vec![
                ("edge".to_string(), out_edge),
                ("edge".to_string(), in_edge)
            ]
        );

        let deleted_edge_ids: Vec<i64> = store
            .graph_changelog_get_since("session", "1970-01-01 00:00:00")?
            .into_iter()
            .filter(|entry| entry.entity_type == "edge" && entry.operation == "delete")
            .map(|entry| entry.entity_id)
            .collect();
        assert_eq!(deleted_edge_ids, vec![out_edge, in_edge]);

        Ok(())
    }

    // TODO (From Claude)
    // concurrent offline edits are logged as a conflict on sync
    // The gap is that no test merges two stores that have diverged, so I'd add one of those before the refactor. Want to sketch that test together?

    #[test]
    fn create_edges_and_find_paths() -> Result<()> {
        let store = setup_store();
        let a = store.insert_graph_node("session", NodeType::Entity, "A", &json!({}), None)?;
        let b = store.insert_graph_node("session", NodeType::Entity, "B", &json!({}), None)?;
        let c = store.insert_graph_node("session", NodeType::Entity, "C", &json!({}), None)?;

        store.insert_graph_edge("session", a, b, EdgeType::RelatesTo, None, None, 1.0)?;
        store.insert_graph_edge("session", b, c, EdgeType::RelatesTo, None, None, 1.0)?;

        let path = store
            .find_shortest_path("session", a, c, Some(5))?
            .expect("path exists");
        assert_eq!(path.nodes.len(), 3);
        assert_eq!(path.edges.len(), 2);
        assert_eq!(path.length, 2);
        assert_eq!(path.nodes.first().unwrap().label, "A");
        assert_eq!(path.nodes.last().unwrap().label, "C");

        let edges = store.list_graph_edges("session", None, None)?;
        assert_eq!(edges.len(), 2);

        Ok(())
    }

    #[test]
    fn traverse_neighbors_respects_direction() -> Result<()> {
        let store = setup_store();
        let alpha =
            store.insert_graph_node("session", NodeType::Entity, "Alpha", &json!({}), None)?;
        let beta =
            store.insert_graph_node("session", NodeType::Entity, "Beta", &json!({}), None)?;
        let gamma =
            store.insert_graph_node("session", NodeType::Entity, "Gamma", &json!({}), None)?;

        store.insert_graph_edge("session", alpha, beta, EdgeType::RelatesTo, None, None, 1.0)?;
        store.insert_graph_edge("session", beta, gamma, EdgeType::RelatesTo, None, None, 1.0)?;

        let outgoing =
            store.traverse_neighbors("session", alpha, TraversalDirection::Outgoing, 2)?;
        assert_eq!(outgoing.len(), 2);
        assert!(outgoing.iter().any(|node| node.label == "Beta"));
        assert!(outgoing.iter().any(|node| node.label == "Gamma"));

        let incoming =
            store.traverse_neighbors("session", gamma, TraversalDirection::Incoming, 2)?;
        assert_eq!(incoming.len(), 2);
        assert!(incoming.iter().any(|node| node.label == "Beta"));
        assert!(incoming.iter().any(|node| node.label == "Alpha"));

        Ok(())
    }

    #[test]
    fn sync_config_round_trip() -> Result<()> {
        let store = setup_store();

        let saved = store.graph_set_sync_config(
            "session",
            "default",
            true,
            Some("last_write_wins"),
            Some(120),
        )?;
        assert!(saved.sync_enabled);
        assert_eq!(
            saved.conflict_resolution_strategy.as_deref(),
            Some("last_write_wins")
        );
        assert_eq!(saved.sync_interval_seconds, Some(120));

        let fetched = store.graph_get_sync_config("session", "default")?;
        assert!(fetched.sync_enabled);
        assert_eq!(
            fetched.conflict_resolution_strategy.as_deref(),
            Some("last_write_wins")
        );
        assert_eq!(fetched.sync_interval_seconds, Some(120));

        let defaults = store.graph_get_sync_config("other_session", "missing")?;
        assert!(!defaults.sync_enabled);
        assert_eq!(
            defaults.conflict_resolution_strategy.as_deref(),
            Some("vector_clock")
        );
        assert_eq!(defaults.sync_interval_seconds, Some(60));

        Ok(())
    }

    #[test]
    fn sync_state_metadata_round_trip() -> Result<()> {
        let store = setup_store();
        store.graph_sync_state_update("instance", "session", "graph", r#"{"a":1}"#)?;

        let state = store
            .graph_sync_state_get_metadata("instance", "session", "graph")?
            .expect("state exists");

        assert_eq!(state.vector_clock, r#"{"a":1}"#);
        assert!(state.last_sync_at.is_some());

        Ok(())
    }

    #[test]
    fn graph_conflict_listing_filters() -> Result<()> {
        let store = setup_store();
        let vc_json = VectorClock::new().to_json()?;

        let conflict_payload = json!({
            "graph_name": "g1",
            "local_version": { "id": 1 },
            "remote_version": { "id": 2 },
            "resolution": "Test"
        });

        store.graph_changelog_append(
            "session_one",
            "inst1",
            "node",
            1,
            "conflict",
            &vc_json,
            Some(&conflict_payload.to_string()),
        )?;

        let second_payload = json!({
            "graph_name": "g2",
            "local_version": { "id": 3 },
            "remote_version": { "id": 4 }
        });

        store.graph_changelog_append(
            "session_two",
            "inst1",
            "edge",
            2,
            "conflict",
            &vc_json,
            Some(&second_payload.to_string()),
        )?;

        let all_conflicts = store.graph_list_conflicts(None, 10)?;
        assert_eq!(all_conflicts.len(), 2);

        let session_filtered = store.graph_list_conflicts(Some("session_one"), 10)?;
        assert_eq!(session_filtered.len(), 1);
        assert_eq!(session_filtered[0].session_id, "session_one");
        assert_eq!(session_filtered[0].entity_id, 1);

        Ok(())
    }

    #[test]
    fn canonical_upsert_and_project_graph_queries_work_across_sessions() -> Result<()> {
        let store = setup_store();

        // Insert-on-miss in session_1
        let id1 = store.upsert_canonical_node(
            "session_1",
            NodeType::Entity,
            "src/lib.rs",
            "file:src/lib.rs",
            &serde_json::json!({"lang": "rust", "ignored_null": null}),
            None,
        )?;
        // Merge-on-hit from session_2 increments touch_count and merges non-null properties
        let id2 = store.upsert_canonical_node(
            "session_2",
            NodeType::Entity,
            "src/lib.rs",
            "file:src/lib.rs",
            &serde_json::json!({"lines": 120, "ignored_null": null}),
            None,
        )?;
        assert_eq!(id1, id2);
        let merged = store.get_graph_node(id1)?.expect("canonical node exists");
        assert_eq!(merged.properties["touch_count"], 2);
        assert_eq!(merged.properties["canonical_key"], "file:src/lib.rs");
        assert_eq!(merged.properties["lang"], "rust");
        assert_eq!(merged.properties["lines"], 120);

        let sym_id = store.upsert_canonical_node(
            "session_2",
            NodeType::Concept,
            "PolicyEngine",
            "symbol:PolicyEngine",
            &serde_json::json!({"kind": "struct"}),
            None,
        )?;
        let fact_id = store.upsert_canonical_node(
            "session_1",
            NodeType::Fact,
            "deny-overrides-allow",
            "fact:deny-overrides-allow",
            &serde_json::json!({}),
            None,
        )?;

        // list_project_graph_nodes with and without node_type filter
        let files = store.list_project_graph_nodes(Some(NodeType::Entity), Some(10))?;
        assert_eq!(files.len(), 1);
        let all_nodes = store.list_project_graph_nodes(None, Some(10))?;
        assert_eq!(all_nodes.len(), 3);
        let limited = store.list_project_graph_nodes(None, Some(2))?;
        assert_eq!(limited.len(), 2);

        // Edges across sessions and all 4 filter combinations of list_project_graph_edges
        store.insert_graph_edge(
            "session_2",
            id1,
            sym_id,
            EdgeType::PartOf,
            Some("defines"),
            None,
            0.9,
        )?;
        store.insert_graph_edge(
            "session_1",
            sym_id,
            fact_id,
            EdgeType::RelatesTo,
            Some("enforces"),
            None,
            0.8,
        )?;

        assert_eq!(
            store
                .list_project_graph_edges(Some(id1), Some(sym_id))?
                .len(),
            1
        );
        assert_eq!(store.list_project_graph_edges(Some(id1), None)?.len(), 1);
        assert_eq!(
            store.list_project_graph_edges(None, Some(fact_id))?.len(),
            1
        );
        assert_eq!(store.list_project_graph_edges(None, None)?.len(), 2);

        // traverse_project_neighbors: edge cases + Outgoing / Incoming / Both
        assert!(
            store
                .traverse_project_neighbors(id1, TraversalDirection::Outgoing, 0, 10)?
                .is_empty()
        );
        assert!(
            store
                .traverse_project_neighbors(id1, TraversalDirection::Outgoing, 2, 0)?
                .is_empty()
        );
        let out_2hop =
            store.traverse_project_neighbors(id1, TraversalDirection::Outgoing, 2, 10)?;
        assert_eq!(out_2hop.len(), 2);
        assert_eq!(out_2hop[0].0.id, sym_id);
        assert_eq!(out_2hop[0].1, 1);
        assert_eq!(out_2hop[1].0.id, fact_id);
        assert_eq!(out_2hop[1].1, 2);

        let capped = store.traverse_project_neighbors(id1, TraversalDirection::Outgoing, 2, 1)?;
        assert_eq!(capped.len(), 1);

        let incoming =
            store.traverse_project_neighbors(fact_id, TraversalDirection::Incoming, 2, 10)?;
        assert_eq!(incoming.len(), 2);

        let both = store.traverse_project_neighbors(sym_id, TraversalDirection::Both, 1, 10)?;
        assert_eq!(both.len(), 2);

        Ok(())
    }

    #[test]
    fn list_project_graph_nodes_by_labels_prevents_limit_80_entity_dilution() -> Result<()> {
        let store = setup_store();

        // Insert File hubs first in a prior session
        for i in 0..5 {
            store.upsert_canonical_node(
                "session_prior",
                NodeType::Entity,
                "File",
                &format!("file:src/module_{i}.rs"),
                &serde_json::json!({"name": format!("src/module_{i}.rs")}),
                None,
            )?;
        }

        // Insert >80 non-File entities (Command, ErrorCode, URL) afterwards
        for i in 0..95 {
            let (label, prefix) = match i % 3 {
                0 => ("Command", "command"),
                1 => ("ErrorCode", "errorcode"),
                _ => ("URL", "url"),
            };
            store.upsert_canonical_node(
                "session_noisy",
                NodeType::Entity,
                label,
                &format!("{prefix}:item_{i}"),
                &serde_json::json!({"name": format!("item_{i}")}),
                None,
            )?;
        }

        // Unfiltered LIMIT 80 is completely diluted by newer non-File entities
        let unfiltered = store.list_project_graph_nodes(Some(NodeType::Entity), Some(80))?;
        assert_eq!(unfiltered.len(), 80);
        assert!(
            unfiltered.iter().all(|n| n.label != "File"),
            "expected unfiltered LIMIT 80 to be diluted by newer non-File entities"
        );

        // Label-filtered query returns all 5 File hubs without dilution
        let files = store.list_project_graph_nodes_by_labels(
            Some(NodeType::Entity),
            &["File"],
            Some(80),
        )?;
        assert_eq!(files.len(), 5);
        assert!(files.iter().all(|n| n.label == "File"));

        // Multi-label query returns only requested labels
        let cmds_and_errs = store.list_project_graph_nodes_by_labels(
            Some(NodeType::Entity),
            &["Command", "ErrorCode"],
            Some(50),
        )?;
        assert_eq!(cmds_and_errs.len(), 50);
        assert!(
            cmds_and_errs
                .iter()
                .all(|n| matches!(n.label.as_str(), "Command" | "ErrorCode"))
        );

        // Empty labels falls back to unfiltered behavior
        let fallback = store.list_project_graph_nodes_by_labels(None, &[], Some(10))?;
        assert_eq!(fallback.len(), 10);

        Ok(())
    }
}

/// KG rows: records a graph-store operation with bounded op/outcome labels.
fn record_graph_op<T>(op: &str, started: std::time::Instant, result: &Result<T>) {
    let outcome = if result.is_ok() { "success" } else { "error" };
    spec_ai_otel::instrument::record_histogram(
        "graph.store.op",
        started.elapsed().as_secs_f64() * 1000.0,
        &[
            spec_ai_otel::KeyValue::new("op", op.to_string()),
            spec_ai_otel::KeyValue::new("outcome", outcome),
        ],
    );
    if result.is_err() {
        spec_ai_otel::instrument::record_counter(
            "graph.store.errors",
            1,
            &[
                spec_ai_otel::KeyValue::new("op", op.to_string()),
                spec_ai_otel::KeyValue::new("outcome", outcome),
            ],
        );
    }
}
