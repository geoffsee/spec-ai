-- One row per model invocation. Estimated rows have token counts derived
-- from prompt/response sizes because the provider reported no usage.
CREATE SEQUENCE IF NOT EXISTS model_usage_id_seq START 1;
CREATE TABLE IF NOT EXISTS model_usage (
    id BIGINT PRIMARY KEY DEFAULT nextval('model_usage_id_seq'),
    session_id TEXT NOT NULL,
    run_id TEXT,
    provider TEXT NOT NULL,
    model TEXT NOT NULL,
    purpose TEXT NOT NULL,
    prompt_tokens BIGINT NOT NULL,
    completion_tokens BIGINT NOT NULL,
    total_tokens BIGINT NOT NULL,
    estimated BOOLEAN NOT NULL DEFAULT FALSE,
    created_at_ms BIGINT NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_model_usage_session ON model_usage(session_id);
