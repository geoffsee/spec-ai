CREATE TABLE supervised_jobs (
    job_id VARCHAR PRIMARY KEY,
    session_id VARCHAR NOT NULL,
    terminal BOOLEAN NOT NULL,
    revision UBIGINT NOT NULL,
    snapshot VARCHAR NOT NULL
);
CREATE INDEX idx_supervised_jobs_session ON supervised_jobs(session_id);
CREATE TABLE supervised_job_events (
    job_id VARCHAR NOT NULL,
    seq UBIGINT NOT NULL,
    event VARCHAR NOT NULL,
    PRIMARY KEY (job_id, seq)
);
