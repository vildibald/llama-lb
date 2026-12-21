//! Slot usage per API key and minute.

use anyhow::{Context, Result};
use serde::Deserialize;
use sqlx::FromRow;

use super::{Db, Period};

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

/// Slot usage summed up over a step.
#[derive(Debug, FromRow)]
pub struct SlotUsage {
    pub api_key_id: String,
    pub backend_id: String,
    pub model: String,
    /// Start of the step.
    pub ts: i64,
    /// One slot held for one minute is 1.
    pub slot_minutes: f64,
    pub peak: i64,
    pub requests: i64,
}

/// Unset fields do not limit the result.
#[derive(Debug, Default, Deserialize)]
pub struct SlotFilter {
    pub key: Option<String>,
    pub backend: Option<String>,
    pub model: Option<String>,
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

    /// Usage per key, backend and model in every step that has any.
    pub async fn slot_usage(&self, period: Period, filter: &SlotFilter) -> Result<Vec<SlotUsage>> {
        sqlx::query_as(
            "SELECT api_key_id, backend_id, model, ?1 + (minute - ?1) / ?3 * ?3 AS ts,
                 sum(slot_ms) / 60000.0 AS slot_minutes, max(peak) AS peak,
                 sum(requests) AS requests
             FROM slot_usage_minute
             WHERE minute >= ?1 AND minute < ?2 AND (?4 IS NULL OR api_key_id = ?4)
                 AND (?5 IS NULL OR backend_id = ?5) AND (?6 IS NULL OR model = ?6)
             GROUP BY 1, 2, 3, 4 ORDER BY 1, 2, 3, 4",
        )
        .bind(period.from)
        .bind(period.to)
        .bind(period.step)
        .bind(&filter.key)
        .bind(&filter.backend)
        .bind(&filter.model)
        .fetch_all(&self.pool)
        .await
        .context("reading slot usage")
    }

    /// Minutes in `from..to`, in order.
    #[cfg(test)]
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
