use chrono::{DateTime, Utc};

pub struct Transcription {
    pub id: i64,
    pub chunk_id: i64,
    pub text: String,
    pub timestamp: DateTime<Utc>,
}
