-- Explicit session records so empty sessions exist independently of messages.
CREATE TABLE IF NOT EXISTS sessions (
    session_id TEXT PRIMARY KEY,
    title TEXT,
    agent TEXT,
    parent_session_id TEXT,
    branch_message_id BIGINT,
    created_at_ms BIGINT NOT NULL,
    updated_at_ms BIGINT NOT NULL,
    last_exit_at_ms BIGINT,
    metadata TEXT
);
CREATE INDEX IF NOT EXISTS idx_sessions_updated ON sessions(updated_at_ms);
