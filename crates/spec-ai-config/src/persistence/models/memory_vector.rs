use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MemoryVector {
    pub id: i64,
    pub session_id: String,
    pub message_id: Option<i64>,
    pub embedding: Vec<f32>,
    pub embedding_model: Option<String>,
    pub created_at: DateTime<Utc>,
}
