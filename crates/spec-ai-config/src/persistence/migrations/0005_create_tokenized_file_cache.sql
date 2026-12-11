CREATE SEQUENCE IF NOT EXISTS tokenized_files_id_seq START 1;

        CREATE TABLE IF NOT EXISTS tokenized_files (
            id BIGINT PRIMARY KEY DEFAULT nextval('tokenized_files_id_seq'),
            session_id TEXT NOT NULL,
            path TEXT NOT NULL,
            file_hash TEXT NOT NULL,
            raw_tokens INTEGER NOT NULL,
            cleaned_tokens INTEGER NOT NULL,
            bytes_captured INTEGER NOT NULL,
            truncated BOOLEAN DEFAULT FALSE,
            embedding_id BIGINT,
            updated_at TIMESTAMP DEFAULT CURRENT_TIMESTAMP,
            UNIQUE(session_id, path),
            FOREIGN KEY (embedding_id) REFERENCES memory_vectors(id)
        );

        CREATE INDEX IF NOT EXISTS idx_tokenized_files_session ON tokenized_files(session_id);
        CREATE INDEX IF NOT EXISTS idx_tokenized_files_hash ON tokenized_files(file_hash);
