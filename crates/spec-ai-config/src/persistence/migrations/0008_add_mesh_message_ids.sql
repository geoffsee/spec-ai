-- Recreate mesh_messages with a stable cross-instance message ID.
-- Mesh messages are transient, so older pending messages are discarded.

-- Drop the migration 0006 indexes explicitly before the table. DuckDB 1.4.1
-- can leave one of them in the catalog after DROP TABLE, and the orphaned
-- index aborts the next open of the database file during checkpoint load.
            DROP INDEX IF EXISTS idx_mesh_messages_target;
            DROP INDEX IF EXISTS idx_mesh_messages_created;

-- Drop the old table (messages are transient, this is safe)
            DROP TABLE IF EXISTS mesh_messages;

            -- Recreate with message_id column
            CREATE TABLE mesh_messages (
                id BIGINT PRIMARY KEY DEFAULT nextval('mesh_messages_id_seq'),
                message_id TEXT UNIQUE NOT NULL,
                source_instance TEXT NOT NULL,
                target_instance TEXT,
                message_type TEXT NOT NULL,
                payload TEXT,
                status TEXT DEFAULT 'pending',
                created_at TIMESTAMP DEFAULT CURRENT_TIMESTAMP,
                delivered_at TIMESTAMP,
                FOREIGN KEY (source_instance) REFERENCES mesh_registry(instance_id),
                FOREIGN KEY (target_instance) REFERENCES mesh_registry(instance_id)
            );

CREATE UNIQUE INDEX IF NOT EXISTS idx_mesh_messages_message_id_unique ON mesh_messages(message_id);
        CREATE INDEX IF NOT EXISTS idx_mesh_messages_status ON mesh_messages(status);
