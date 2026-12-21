//! The request log and what is derived from it.

use std::collections::BTreeMap;

use anyhow::{Context, Result};
use sqlx::FromRow;

use super::Db;
use crate::metrics::Record;

pub const MINUTE_MS: i64 = 60_000;
const DAY_MS: i64 = 24 * 60 * MINUTE_MS;

/// The part of a logged request that the per-minute numbers need.
#[derive(FromRow)]
struct Outcome {
    finished_at: i64,
    target: String,
    served_model: String,
    prompt_tokens: Option<i64>,
    completion_tokens: Option<i64>,
    ttft_ms: Option<f64>,
    prefill_tps: Option<f64>,
    tg_tps: Option<f64>,
}

impl Db {
    /// Saves several requests in one transaction, which costs about as much as saving one.
    pub async fn add_requests(&self, records: &[Record]) -> Result<()> {
        let mut tx = self.begin_write().await?;
        for record in records {
            let sample = &record.sample;
            sqlx::query(
                "INSERT INTO request_log (ts, finished_at, api_key_id, client_api, requested_model,
                    served_model, target, route, attempts, status, stream, prompt_tokens,
                    completion_tokens, ttft_ms, prefill_tps, tg_tps, duration_ms, metric_source,
                    error)
                 VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
            )
            .bind(record.ts)
            .bind(record.finished_at())
            .bind(&record.api_key_id)
            .bind(record.api.as_str())
            .bind(&record.requested_model)
            .bind(&record.served_model)
            .bind(&record.target)
            .bind(record.route.map(crate::router::RouteKind::as_str))
            .bind(record.attempts)
            .bind(record.status)
            .bind(record.stream)
            .bind(sample.prompt_tokens)
            .bind(sample.completion_tokens)
            .bind(sample.ttft_ms)
            .bind(sample.prefill_tps)
            .bind(sample.tg_tps)
            .bind(record.duration_ms)
            .bind(sample.source.as_str())
            .bind(&record.error)
            .execute(&mut *tx)
            .await
            .context("saving the request log")?;
        }
        tx.commit().await.context("saving the request log")
    }

    /// Computes the per-minute numbers of every minute that ended before `now`.
    ///
    /// Starts with the last computed minute instead of the one after it, because requests may have
    /// been saved late. That also covers the time while llama-lb was not running.
    pub async fn roll_up(&self, now: i64) -> Result<()> {
        let mut tx = self.begin_write().await?;
        let from: Option<i64> = sqlx::query_scalar("SELECT max(minute) FROM perf_minute")
            .fetch_one(&mut *tx)
            .await?;
        let rows: Vec<Outcome> = sqlx::query_as(
            "SELECT finished_at, target, served_model, prompt_tokens, completion_tokens,
                    CAST(ttft_ms AS REAL) AS ttft_ms, prefill_tps, tg_tps
             FROM request_log
             WHERE finished_at >= ? AND finished_at < ?
                 AND target IS NOT NULL AND served_model IS NOT NULL",
        )
        .bind(from.unwrap_or(0))
        .bind(minute_of(now))
        .fetch_all(&mut *tx)
        .await
        .context("reading the request log")?;

        let mut groups: BTreeMap<_, Vec<&Outcome>> = BTreeMap::new();
        for row in &rows {
            let key = (minute_of(row.finished_at), &row.target, &row.served_model);
            groups.entry(key).or_default().push(row);
        }
        for ((minute, target, model), rows) in groups {
            let prefill = Stats::of(rows.iter().filter_map(|r| r.prefill_tps));
            let tg = Stats::of(rows.iter().filter_map(|r| r.tg_tps));
            let ttft = Stats::of(rows.iter().filter_map(|r| r.ttft_ms));
            sqlx::query(
                "INSERT OR REPLACE INTO perf_minute (target, model, minute, requests,
                    prefill_count, prefill_avg, prefill_p50, tg_count, tg_avg, tg_p50, ttft_p50,
                    prompt_tokens, completion_tokens)
                 VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
            )
            .bind(target)
            .bind(model)
            .bind(minute)
            .bind(count(rows.len()))
            .bind(prefill.count)
            .bind(prefill.avg)
            .bind(prefill.p50)
            .bind(tg.count)
            .bind(tg.avg)
            .bind(tg.p50)
            .bind(ttft.p50)
            .bind(rows.iter().filter_map(|r| r.prompt_tokens).sum::<i64>())
            .bind(rows.iter().filter_map(|r| r.completion_tokens).sum::<i64>())
            .execute(&mut *tx)
            .await
            .context("saving the per-minute numbers")?;
        }
        tx.commit().await.context("saving the per-minute numbers")
    }

    /// Deletes what is older than the configured number of days.
    pub async fn prune(&self, now: i64, log_days: u32, stats_days: u32) -> Result<()> {
        let before = |days: u32| now - i64::from(days) * DAY_MS;
        for (query, before) in [
            (
                "DELETE FROM request_log WHERE finished_at < ?",
                before(log_days),
            ),
            (
                "DELETE FROM perf_minute WHERE minute < ?",
                before(stats_days),
            ),
            (
                "DELETE FROM slot_usage_minute WHERE minute < ?",
                before(stats_days),
            ),
            (
                "DELETE FROM backend_events WHERE ts < ?",
                before(stats_days),
            ),
        ] {
            sqlx::query(query)
                .bind(before)
                .execute(&self.pool)
                .await
                .context("deleting old history")?;
        }
        Ok(())
    }
}

pub const fn minute_of(ms: i64) -> i64 {
    ms - ms.rem_euclid(MINUTE_MS)
}

fn count(n: usize) -> i64 {
    i64::try_from(n).unwrap_or(i64::MAX)
}

/// Average and median of the known values.
#[derive(Debug, PartialEq)]
pub struct Stats {
    pub count: i64,
    pub avg: Option<f64>,
    pub p50: Option<f64>,
}

impl Stats {
    pub fn of(values: impl Iterator<Item = f64>) -> Self {
        let mut values: Vec<f64> = values.collect();
        values.sort_by(f64::total_cmp);
        let n = values.len();
        let middle = n / 2;
        let p50 = match n {
            0 => None,
            _ if n % 2 == 1 => Some(values[middle]),
            _ => Some(f64::midpoint(values[middle - 1], values[middle])),
        };
        let divisor = f64::from(u32::try_from(n).unwrap_or(u32::MAX));
        Self {
            count: count(n),
            avg: (n > 0).then(|| values.iter().sum::<f64>() / divisor),
            p50,
        }
    }
}

#[cfg(test)]
impl Db {
    pub async fn count_requests(&self) -> i64 {
        sqlx::query_scalar("SELECT count(*) FROM request_log")
            .fetch_one(&self.pool)
            .await
            .unwrap()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{config::Api, db::testing::temp_db, metrics::Sample, router::RouteKind};

    fn record(finished_at: i64, target: Option<&str>, prefill: Option<f64>) -> Record {
        Record {
            ts: finished_at - 1000,
            api_key_id: "laptop".into(),
            api: Api::OpenAi,
            requested_model: "default".into(),
            served_model: target.map(|_| "model-a".into()),
            target: target.map(str::to_owned),
            route: target.map(|_| RouteKind::Primary),
            attempts: 1,
            status: 200,
            stream: true,
            sample: Sample {
                prompt_tokens: Some(100),
                completion_tokens: Some(10),
                ttft_ms: Some(50),
                prefill_tps: prefill,
                ..Sample::default()
            },
            duration_ms: 1000,
            error: None,
        }
    }

    /// Minute, requests, prefill count, average and median, prompt tokens.
    type Row = (i64, i64, i64, Option<f64>, Option<f64>, i64);

    async fn rows(db: &Db) -> Vec<Row> {
        sqlx::query_as(
            "SELECT minute, requests, prefill_count, prefill_avg, prefill_p50, prompt_tokens
             FROM perf_minute ORDER BY minute",
        )
        .fetch_all(&db.pool)
        .await
        .unwrap()
    }

    #[tokio::test]
    async fn rolls_up_complete_minutes_once() {
        let (db, _dir) = temp_db().await;
        let m = MINUTE_MS;
        db.add_requests(&[
            record(m, Some("a1"), Some(100.0)),
            record(m + 1, Some("a1"), Some(200.0)),
            record(2 * m - 1, Some("a1"), Some(600.0)),
            record(m + 2, Some("a1"), None),
            record(m + 3, None, None),
            record(2 * m, Some("a1"), Some(50.0)),
        ])
        .await
        .unwrap();
        let first: Row = (m, 4, 3, Some(300.0), Some(200.0), 400);
        db.roll_up(2 * m + 5).await.unwrap();
        assert_eq!(rows(&db).await, [first]);

        // A request that was saved late still counts, and nothing counts twice.
        db.add_requests(&[record(m + 4, Some("a1"), None)])
            .await
            .unwrap();
        db.roll_up(3 * m).await.unwrap();
        db.roll_up(3 * m).await.unwrap();
        let first = (m, 5, 3, Some(300.0), Some(200.0), 500);
        let second = (2 * m, 1, 1, Some(50.0), Some(50.0), 100);
        assert_eq!(rows(&db).await, [first, second]);
    }

    #[tokio::test]
    async fn prunes_each_table_by_its_own_age() {
        let (db, _dir) = temp_db().await;
        let now = 100 * DAY_MS;
        for days in [1, 20, 95] {
            db.add_requests(&[record(now - days * DAY_MS, Some("a1"), None)])
                .await
                .unwrap();
        }
        db.roll_up(now).await.unwrap();
        db.prune(now, 14, 90).await.unwrap();
        assert_eq!((db.count_requests().await, rows(&db).await.len()), (1, 2));
    }

    #[test]
    fn computes_average_and_median() {
        let stats = |values: &[f64]| Stats::of(values.iter().copied());
        assert_eq!(
            stats(&[]),
            Stats {
                count: 0,
                avg: None,
                p50: None
            }
        );
        assert_eq!(
            stats(&[4.0, 1.0, 2.0, 9.0]),
            Stats {
                count: 4,
                avg: Some(4.0),
                p50: Some(3.0)
            }
        );
    }
}
