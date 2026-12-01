-- Sequence for transcriptions table
        CREATE SEQUENCE IF NOT EXISTS transcriptions_id_seq START 1;

        -- Transcriptions table
        CREATE TABLE IF NOT EXISTS transcriptions (
            id BIGINT PRIMARY KEY DEFAULT nextval('transcriptions_id_seq'),
            session_id TEXT NOT NULL,
            chunk_id INTEGER NOT NULL,
            text TEXT NOT NULL,
            timestamp TIMESTAMP NOT NULL,
            embedding_id BIGINT,
            created_at TIMESTAMP DEFAULT CURRENT_TIMESTAMP,
            FOREIGN KEY (embedding_id) REFERENCES memory_vectors(id)
        );

        -- Create indexes for performance
        CREATE INDEX IF NOT EXISTS idx_transcriptions_session ON transcriptions(session_id);
        CREATE INDEX IF NOT EXISTS idx_transcriptions_session_chunk ON transcriptions(session_id, chunk_id);
        CREATE INDEX IF NOT EXISTS idx_transcriptions_embedding ON transcriptions(embedding_id);
