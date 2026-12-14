-- Record per-call prompt-cache hit tokens on model_usage so cache prefix breaks
-- and per-model cost can be measured directly at invocation granularity.
ALTER TABLE model_usage ADD COLUMN IF NOT EXISTS cached_tokens BIGINT DEFAULT 0;
