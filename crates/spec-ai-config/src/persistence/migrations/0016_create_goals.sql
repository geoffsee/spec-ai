-- Standing goals. One active goal per session drives bounded agent turns until
-- recorded evidence shows the objective is met. Cleared goals are kept for audit.
CREATE TABLE IF NOT EXISTS goals (
    goal_id TEXT PRIMARY KEY,
    session_id TEXT NOT NULL,
    objective TEXT NOT NULL,
    mode TEXT NOT NULL,
    state TEXT NOT NULL,
    pause_reason TEXT,
    budget_total_tokens BIGINT NOT NULL,
    consumed_tokens BIGINT NOT NULL DEFAULT 0,
    estimated_tokens BIGINT NOT NULL DEFAULT 0,
    concurrency BIGINT,
    created_at_ms BIGINT NOT NULL,
    started_at_ms BIGINT,
    active_ms BIGINT NOT NULL DEFAULT 0,
    updated_at_ms BIGINT NOT NULL,
    finished_at_ms BIGINT
);
CREATE INDEX IF NOT EXISTS idx_goals_session ON goals(session_id);

-- Checklist produced while planning; positions are stable for the goal's life.
CREATE TABLE IF NOT EXISTS goal_checklist (
    goal_id TEXT NOT NULL,
    position BIGINT NOT NULL,
    title TEXT NOT NULL,
    status TEXT NOT NULL,
    agent TEXT,
    depends_on TEXT,
    validate_command TEXT,
    note TEXT,
    updated_at_ms BIGINT NOT NULL,
    PRIMARY KEY (goal_id, position)
);

-- Evaluator notes, pause reasons and uncertain side effects, oldest first.
CREATE SEQUENCE IF NOT EXISTS goal_notes_id_seq START 1;
CREATE TABLE IF NOT EXISTS goal_notes (
    id BIGINT PRIMARY KEY DEFAULT nextval('goal_notes_id_seq'),
    goal_id TEXT NOT NULL,
    kind TEXT NOT NULL,
    text TEXT NOT NULL,
    created_at_ms BIGINT NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_goal_notes_goal ON goal_notes(goal_id);

-- Validation evidence taken from real tool results; a goal completes only
-- when at least one successful record exists for its verification.
CREATE SEQUENCE IF NOT EXISTS goal_evidence_id_seq START 1;
CREATE TABLE IF NOT EXISTS goal_evidence (
    id BIGINT PRIMARY KEY DEFAULT nextval('goal_evidence_id_seq'),
    goal_id TEXT NOT NULL,
    item_position BIGINT,
    kind TEXT NOT NULL,
    command TEXT,
    outcome TEXT NOT NULL,
    excerpt TEXT,
    created_at_ms BIGINT NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_goal_evidence_goal ON goal_evidence(goal_id);

-- Model usage caused by a goal controller, so consumption can be attributed.
ALTER TABLE model_usage ADD COLUMN IF NOT EXISTS goal_id TEXT;
