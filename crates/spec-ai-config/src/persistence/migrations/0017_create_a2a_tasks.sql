-- A2A protocol tasks this project serves. The snapshot column holds the task
-- as A2A 1.0 JSON; owner is the authenticated principal that created it and is
-- the only principal allowed to read, list, cancel, or subscribe to it.
CREATE TABLE IF NOT EXISTS a2a_tasks (
    task_id TEXT PRIMARY KEY,
    context_id TEXT NOT NULL,
    owner TEXT NOT NULL,
    state TEXT NOT NULL,
    terminal BOOLEAN NOT NULL,
    snapshot TEXT NOT NULL,
    created_at_ms BIGINT NOT NULL,
    updated_at_ms BIGINT NOT NULL
);

-- Ordered lifecycle events (StreamResponse JSON) per task.
CREATE TABLE IF NOT EXISTS a2a_task_events (
    task_id TEXT NOT NULL,
    seq BIGINT NOT NULL,
    event TEXT NOT NULL,
    created_at_ms BIGINT NOT NULL,
    PRIMARY KEY (task_id, seq)
);

-- Message ids already accepted from a principal, so a retried SendMessage
-- returns the existing task instead of running the work twice.
CREATE TABLE IF NOT EXISTS a2a_message_ids (
    owner TEXT NOT NULL,
    message_id TEXT NOT NULL,
    task_id TEXT NOT NULL,
    created_at_ms BIGINT NOT NULL,
    PRIMARY KEY (owner, message_id)
);

-- Push notification configurations registered for served tasks.
CREATE TABLE IF NOT EXISTS a2a_push_configs (
    task_id TEXT NOT NULL,
    config_id TEXT NOT NULL,
    owner TEXT NOT NULL,
    config TEXT NOT NULL,
    created_at_ms BIGINT NOT NULL,
    PRIMARY KEY (task_id, config_id)
);

-- Tasks this project created on remote A2A agents. After a restart they are
-- polled with GetTask; the original message is never sent again.
CREATE TABLE IF NOT EXISTS a2a_remote_tasks (
    remote TEXT NOT NULL,
    task_id TEXT NOT NULL,
    context_id TEXT,
    state TEXT NOT NULL,
    terminal BOOLEAN NOT NULL,
    summary TEXT,
    created_at_ms BIGINT NOT NULL,
    updated_at_ms BIGINT NOT NULL,
    PRIMARY KEY (remote, task_id)
);
