-- Session execution settings restored on resume.
ALTER TABLE sessions ADD COLUMN IF NOT EXISTS effort TEXT;

-- Compaction boundaries. Messages are never deleted: the active context is
-- the latest summary plus messages with id >= first_kept_message_id.
CREATE SEQUENCE IF NOT EXISTS context_compactions_id_seq START 1;
CREATE TABLE IF NOT EXISTS context_compactions (
    id BIGINT PRIMARY KEY DEFAULT nextval('context_compactions_id_seq'),
    session_id TEXT NOT NULL,
    summary TEXT NOT NULL,
    last_summarized_message_id BIGINT NOT NULL,
    first_kept_message_id BIGINT,
    instructions TEXT,
    provenance TEXT,
    created_at_ms BIGINT NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_context_compactions_session ON context_compactions(session_id);
