-- Persist the session-specific working directory separately from the canonical project root.
ALTER TABLE sessions ADD COLUMN IF NOT EXISTS cwd VARCHAR;
