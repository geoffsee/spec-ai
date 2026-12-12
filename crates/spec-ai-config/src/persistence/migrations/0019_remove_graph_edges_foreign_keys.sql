-- Recreate graph_edges without FOREIGN KEY constraints referencing graph_nodes(id).
-- DuckDB implements UPDATE on PRIMARY KEY tables as DELETE + INSERT, which fails
-- with a foreign-key constraint violation whenever graph_edges references the
-- updated graph_nodes row via source_id or target_id (e.g. updating goal status).
--
-- Drop existing graph_edges indexes explicitly before DROP TABLE so DuckDB does
-- not leave orphaned indexes in the catalog across checkpoint/restart.

BEGIN TRANSACTION;

DROP TABLE IF EXISTS graph_edges_new;

CREATE TABLE graph_edges_new (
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

INSERT INTO graph_edges_new (
    id,
    session_id,
    source_id,
    target_id,
    edge_type,
    predicate,
    properties,
    weight,
    temporal_start,
    temporal_end,
    created_at,
    vector_clock,
    last_modified_by,
    is_deleted,
    sync_enabled
)
SELECT
    id,
    session_id,
    source_id,
    target_id,
    edge_type,
    predicate,
    properties,
    weight,
    temporal_start,
    temporal_end,
    created_at,
    vector_clock,
    last_modified_by,
    is_deleted,
    sync_enabled
FROM graph_edges;

DROP INDEX IF EXISTS idx_graph_edges_session;
DROP INDEX IF EXISTS idx_graph_edges_source;
DROP INDEX IF EXISTS idx_graph_edges_target;
DROP INDEX IF EXISTS idx_graph_edges_type;
DROP INDEX IF EXISTS idx_graph_edges_temporal;
DROP INDEX IF EXISTS idx_graph_edges_sync;
DROP INDEX IF EXISTS idx_graph_edges_deleted;
DROP INDEX IF EXISTS idx_graph_edges_modified;

DROP TABLE graph_edges;

ALTER TABLE graph_edges_new RENAME TO graph_edges;

CREATE INDEX IF NOT EXISTS idx_graph_edges_session ON graph_edges(session_id);
CREATE INDEX IF NOT EXISTS idx_graph_edges_source ON graph_edges(source_id);
CREATE INDEX IF NOT EXISTS idx_graph_edges_target ON graph_edges(target_id);
CREATE INDEX IF NOT EXISTS idx_graph_edges_type ON graph_edges(edge_type);
CREATE INDEX IF NOT EXISTS idx_graph_edges_temporal ON graph_edges(temporal_start, temporal_end);
CREATE INDEX IF NOT EXISTS idx_graph_edges_sync ON graph_edges(sync_enabled, session_id);
CREATE INDEX IF NOT EXISTS idx_graph_edges_deleted ON graph_edges(is_deleted);
CREATE INDEX IF NOT EXISTS idx_graph_edges_modified ON graph_edges(last_modified_by);

COMMIT;
