-- Migration 0010: Create neocortex_telemetry table
-- Stores telemetry measurements from the neocortex SNN engine per conversation turn

CREATE TABLE IF NOT EXISTS neocortex_telemetry (
    id UUID PRIMARY KEY,
    session_id VARCHAR NOT NULL,
    turn BIGINT NOT NULL,
    sim_step UINTEGER NOT NULL,
    time_ms FLOAT NOT NULL,
    lfp FLOAT NOT NULL,
    kuramoto_r FLOAT NOT NULL,
    population_rate_hz FLOAT NOT NULL,
    mean_v_soma FLOAT NOT NULL,
    mean_v_apical FLOAT NOT NULL,
    fano_factor FLOAT NOT NULL,
    decoded_probs JSON NOT NULL,
    dopamine FLOAT NOT NULL,
    k_out_mm FLOAT NOT NULL,
    e_leak_mv FLOAT NOT NULL,
    predicted_label BIGINT NOT NULL,
    confidence FLOAT NOT NULL,
    created_at TIMESTAMP NOT NULL DEFAULT CURRENT_TIMESTAMP
);

-- Index for querying by session
CREATE INDEX IF NOT EXISTS idx_neocortex_telemetry_session_id ON neocortex_telemetry(session_id);

-- Index for querying by session and turn
CREATE INDEX IF NOT EXISTS idx_neocortex_telemetry_session_turn ON neocortex_telemetry(session_id, turn);

-- Index for time-range queries
CREATE INDEX IF NOT EXISTS idx_neocortex_telemetry_created_at ON neocortex_telemetry(created_at);
