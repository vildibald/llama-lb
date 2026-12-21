//! Slot usage per API key and minute.

use anyhow::{Context, Result};
use sqlx::FromRow;

use super::Db;

#[derive(Debug, Clone, PartialEq, Eq, FromRow)]
pub struct SlotMinute {
    pub api_key_id: String,
    pub backend_id: String,
    pub model: String,
    pub minute: i64,
    /// Time that slots were held, summed over the slots.
    pub slot_ms: i64,
    pub peak: i64,
    pub requests: i64,
}

impl Db {
    /// Adds to what is already saved: after a restart, a minute is saved in two parts.
    pub async fn add_slot_minutes(&self, rows: &[SlotMinute]) -> Result<()> {
        if rows.is_empty() {
            return Ok(());
        }
        let mut tx = self.begin_write().await?;
        for row in rows {
            sqlx::query(
                "INSERT INTO slot_usage_minute
                     (api_key_id, backend_id, model, minute, slot_ms, peak, requests)
                 VALUES (?, ?, ?, ?, ?, ?, ?)
                 ON CONFLICT DO UPDATE SET slot_ms = slot_ms + excluded.slot_ms,
                     peak = max(peak, excluded.peak), requests = requests + excluded.requests",
            )
            .bind(&row.api_key_id)
            .bind(&row.backend_id)
            .bind(&row.model)
            .bind(row.minute)
            .bind(row.slot_ms)
            .bind(row.peak)
            .bind(row.requests)
            .execute(&mut *tx)
            .await
            .context("saving slot usage")?;
        }
        tx.commit().await.context("saving slot usage")
    }

    /// Minutes in `from..to`, in order.
    pub async fn slot_minutes(&self, from: i64, to: i64) -> Result<Vec<SlotMinute>> {
        sqlx::query_as(
            "SELECT * FROM slot_usage_minute WHERE minute >= ? AND minute < ? ORDER BY minute",
        )
        .bind(from)
        .bind(to)
        .fetch_all(&self.pool)
        .await
        .context("reading slot usage")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::testing::temp_db;

    #[tokio::test]
    async fn adds_up_a_minute_that_is_saved_twice() {
        let (db, _dir) = temp_db().await;
        let row = |slot_ms, peak, requests| SlotMinute {
            api_key_id: "a".into(),
            backend_id: "a1".into(),
            model: "m".into(),
            minute: 60_000,
            slot_ms,
            peak,
            requests,
        };
        db.add_slot_minutes(&[]).await.unwrap();
        db.add_slot_minutes(&[row(100, 3, 1)]).await.unwrap();
        db.add_slot_minutes(&[row(50, 2, 4)]).await.unwrap();
        assert_eq!(
            db.slot_minutes(60_000, 60_001).await.unwrap(),
            [row(150, 3, 5)]
        );
        assert_eq!(db.slot_minutes(0, 60_000).await.unwrap(), []);
    }
}
