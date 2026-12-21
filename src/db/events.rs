//! History of backends going down and coming back.

use anyhow::{Context, Result};
use serde::Serialize;
use sqlx::FromRow;

use super::{Db, now_ms};

#[derive(Debug, Clone, PartialEq, Eq, FromRow, Serialize)]
pub struct BackendEvent {
    pub ts: i64,
    pub backend_id: String,
    pub kind: String,
    pub detail: Option<String>,
}

impl Db {
    pub async fn add_backend_event(
        &self,
        id: &str,
        kind: &str,
        detail: Option<&str>,
    ) -> Result<()> {
        sqlx::query(
            "INSERT INTO backend_events (ts, backend_id, kind, detail) VALUES (?, ?, ?, ?)",
        )
        .bind(now_ms())
        .bind(id)
        .bind(kind)
        .bind(detail)
        .execute(&self.pool)
        .await
        .context("saving a backend event")?;
        Ok(())
    }

    /// The latest events, newest first, of one backend or of all.
    pub async fn backend_events(&self, id: Option<&str>, limit: u32) -> Result<Vec<BackendEvent>> {
        sqlx::query_as(
            "SELECT ts, backend_id, kind, detail FROM backend_events
             WHERE ?1 IS NULL OR backend_id = ?1 ORDER BY id DESC LIMIT ?2",
        )
        .bind(id)
        .bind(limit)
        .fetch_all(&self.pool)
        .await
        .context("reading backend events")
    }
}
