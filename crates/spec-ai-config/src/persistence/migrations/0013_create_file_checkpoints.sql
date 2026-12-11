-- Undo checkpoints for edits made by the built-in file tools, one per agent run.
CREATE TABLE IF NOT EXISTS file_checkpoints (
    checkpoint_id TEXT PRIMARY KEY,
    session_id TEXT NOT NULL,
    run_id TEXT NOT NULL,
    seq BIGINT NOT NULL,
    created_at_ms BIGINT NOT NULL,
    undone_at_ms BIGINT
);
CREATE INDEX IF NOT EXISTS idx_file_checkpoints_session ON file_checkpoints(session_id, seq);

-- One row per file touched in a checkpoint. A NULL before_hash means the
-- file did not exist before the checkpoint and is removed on undo.
CREATE TABLE IF NOT EXISTS file_checkpoint_entries (
    checkpoint_id TEXT NOT NULL,
    entry_seq BIGINT NOT NULL,
    path TEXT NOT NULL,
    tool TEXT NOT NULL,
    before_hash TEXT,
    before_content BLOB,
    after_hash TEXT NOT NULL,
    after_content BLOB,
    updated_at_ms BIGINT NOT NULL,
    PRIMARY KEY (checkpoint_id, path)
);
