use super::*;

impl Persistence {
    // ---------- Memory Vectors ----------

    pub fn insert_memory_vector(
        &self,
        session_id: &str,
        message_id: Option<i64>,
        embedding: &[f32],
        embedding_model: Option<&str>,
    ) -> Result<i64> {
        let conn = self.conn();
        let embedding_json = serde_json::to_string(embedding)?;
        let mut stmt = conn.prepare("INSERT INTO memory_vectors (session_id, message_id, embedding, embedding_model) VALUES (?, ?, ?, ?) RETURNING id")?;
        let id: i64 = stmt.query_row(
            params![session_id, message_id, embedding_json, embedding_model],
            |row| row.get(0),
        )?;
        Ok(id)
    }

    pub fn recall_top_k(
        &self,
        session_id: &str,
        query_embedding: &[f32],
        k: usize,
        embedding_model: Option<&str>,
    ) -> Result<Vec<(MemoryVector, f32)>> {
        let conn = self.conn();
        let mut scored: Vec<(MemoryVector, f32)> = Vec::new();
        if let Some(model) = embedding_model {
            let mut stmt = conn.prepare("SELECT id, session_id, message_id, embedding, embedding_model, CAST(created_at AS TEXT) as created_at FROM memory_vectors WHERE session_id = ? AND embedding_model = ?")?;
            let mut rows = stmt.query(params![session_id, model])?;
            while let Some(row) = rows.next()? {
                let vector = MemoryVector::from_row(row)?;
                let score = cosine_similarity(query_embedding, &vector.embedding);
                scored.push((vector, score));
            }
        } else {
            let mut stmt = conn.prepare("SELECT id, session_id, message_id, embedding, embedding_model, CAST(created_at AS TEXT) as created_at FROM memory_vectors WHERE session_id = ?")?;
            let mut rows = stmt.query(params![session_id])?;
            while let Some(row) = rows.next()? {
                let vector = MemoryVector::from_row(row)?;
                let score = cosine_similarity(query_embedding, &vector.embedding);
                scored.push((vector, score));
            }
        }
        scored.sort_by(|a, b| b.1.partial_cmp(&a.1).unwrap_or(std::cmp::Ordering::Equal));
        scored.truncate(k);
        Ok(scored)
    }

    /// List known session IDs ordered by most recent activity
    pub fn list_sessions(&self) -> Result<Vec<String>> {
        let conn = self.conn();
        let mut stmt = conn.prepare(
            "SELECT session_id, MAX(created_at) as last FROM messages GROUP BY session_id ORDER BY last DESC"
        )?;
        let mut rows = stmt.query([])?;
        let mut out = Vec::new();
        while let Some(row) = rows.next()? {
            let sid: String = row.get(0)?;
            out.push(sid);
        }
        Ok(out)
    }
}
