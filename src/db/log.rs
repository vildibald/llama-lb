//! The request log and what is derived from it.

use std::collections::BTreeMap;

use anyhow::{Context, Result};
use serde::Serialize;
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

/// Whose requests to read.
#[derive(Debug, Clone, Copy)]
pub enum RequestsOf<'a> {
    Key(&'a str),
    /// Of all keys the user ever had.
    User(i64),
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

    /// Speeds over time, of one target or model or of all.
    pub async fn perf(
        &self,
        period: Period,
        target: Option<&str>,
        model: Option<&str>,
    ) -> Result<Vec<PerfPoint>> {
        // A division by zero gives NULL in SQLite: no requests, no speed.
        sqlx::query_as(
            "SELECT target, model, ?1 + (minute - ?1) / ?3 * ?3 AS ts, sum(requests) AS requests,
                 sum(prefill_count) AS prefill_count, sum(tg_count) AS tg_count,
                 sum(prefill_avg * prefill_count) / sum(prefill_count) AS prefill_avg,
                 sum(prefill_p50 * prefill_count) / sum(prefill_count) AS prefill_p50,
                 sum(tg_avg * tg_count) / sum(tg_count) AS tg_avg,
                 sum(tg_p50 * tg_count) / sum(tg_count) AS tg_p50,
                 sum(ttft_p50 * requests) / sum(iif(ttft_p50 IS NULL, 0, requests)) AS ttft_p50,
                 sum(prompt_tokens) AS prompt_tokens, sum(completion_tokens) AS completion_tokens
             FROM perf_minute
             WHERE minute >= ?1 AND minute < ?2
                 AND (?4 IS NULL OR target = ?4) AND (?5 IS NULL OR model = ?5)
             GROUP BY 1, 2, 3 ORDER BY 3, 1, 2",
        )
        .bind(period.from)
        .bind(period.to)
        .bind(period.step)
        .bind(target)
        .bind(model)
        .fetch_all(&self.pool)
        .await
        .context("reading the performance history")
    }

    /// The requests that ran on a target in the period, at least in part, with their speeds.
    pub async fn timed_requests(
        &self,
        period: Period,
        model: Option<&str>,
    ) -> Result<Vec<TimedRequest>> {
        sqlx::query_as(
            "SELECT target, served_model AS model, finished_at, duration_ms, ttft_ms,
                 completion_tokens, prefill_tps, tg_tps
             FROM request_log
             WHERE finished_at >= ?1 AND ts < ?2 AND target IS NOT NULL
                 AND served_model IS NOT NULL AND (?3 IS NULL OR served_model = ?3)",
        )
        .bind(period.from)
        .bind(period.to)
        .bind(model)
        .fetch_all(&self.pool)
        .await
        .context("reading the request log")
    }

    /// The successful requests of a key or a user that finished in `from..to`.
    pub async fn own_requests(
        &self,
        of: RequestsOf<'_>,
        from: i64,
        to: i64,
    ) -> Result<Vec<OwnRequest>> {
        let (key, user) = match of {
            RequestsOf::Key(id) => (Some(id), None),
            RequestsOf::User(id) => (None, Some(id)),
        };
        sqlx::query_as(
            "SELECT finished_at, served_model AS model, route = 'openrouter' AS is_openrouter,
                 prompt_tokens, completion_tokens, CAST(ttft_ms AS REAL) AS ttft_ms, prefill_tps,
                 tg_tps
             FROM request_log
             WHERE api_key_id IN (SELECT ?1 WHERE ?1 IS NOT NULL
                                  UNION ALL SELECT id FROM api_keys WHERE user_id = ?2)
                 AND finished_at >= ?3 AND finished_at < ?4 AND status < 400
                 AND served_model IS NOT NULL AND route IS NOT NULL",
        )
        .bind(key)
        .bind(user)
        .bind(from)
        .bind(to)
        .fetch_all(&self.pool)
        .await
        .context("reading the request log")
    }

    /// Logged requests, newest first.
    pub async fn requests(&self, filter: &LogFilter, limit: u32) -> Result<Vec<LogEntry>> {
        let (min, max) = filter.status.unwrap_or((0, u16::MAX));
        sqlx::query_as(
            "SELECT id, ts, api_key_id, client_api, requested_model, served_model, target, route,
                 attempts, status, stream, prompt_tokens, completion_tokens, ttft_ms, prefill_tps,
                 tg_tps, duration_ms, metric_source, error
             FROM request_log
             WHERE (?1 IS NULL OR api_key_id = ?1) AND (?2 IS NULL OR target = ?2)
                 AND (?3 IS NULL OR served_model = ?3 OR requested_model = ?3)
                 AND (?4 IS NULL OR route = ?4) AND status BETWEEN ?5 AND ?6
                 AND (?7 IS NULL OR ts >= ?7) AND (?8 IS NULL OR ts < ?8)
                 AND id < coalesce(?9, 9223372036854775807) AND id > coalesce(?11, -1)
             ORDER BY id DESC LIMIT ?10",
        )
        .bind(&filter.key)
        .bind(&filter.target)
        .bind(&filter.model)
        .bind(&filter.route)
        .bind(min)
        .bind(max)
        .bind(filter.from)
        .bind(filter.to)
        .bind(filter.before)
        .bind(limit)
        .bind(filter.after)
        .fetch_all(&self.pool)
        .await
        .context("reading the request log")
    }

    /// The largest id in the request log, or `None` when it is empty.
    pub async fn max_request_id(&self) -> Result<Option<i64>> {
        sqlx::query_scalar("SELECT max(id) FROM request_log")
            .fetch_one(&self.pool)
            .await
            .context("reading the request log")
    }

    /// Logged requests after `filter.after`, oldest first, up to and
    /// including `max_id`. The other filter fields apply as in
    /// [`Db::requests`]; `filter.before` does not, as `max_id` bounds
    /// the result instead. An empty log, or no `max_id`, gives no rows.
    pub async fn requests_after(
        &self,
        filter: &LogFilter,
        max_id: Option<i64>,
        limit: u32,
    ) -> Result<Vec<LogEntry>> {
        let Some(max_id) = max_id else {
            return Ok(Vec::new());
        };
        let (min, max) = filter.status.unwrap_or((0, u16::MAX));
        sqlx::query_as(
            "SELECT id, ts, api_key_id, client_api, requested_model, served_model, target, route,
                 attempts, status, stream, prompt_tokens, completion_tokens, ttft_ms, prefill_tps,
                 tg_tps, duration_ms, metric_source, error
             FROM request_log
             WHERE (?1 IS NULL OR api_key_id = ?1) AND (?2 IS NULL OR target = ?2)
                 AND (?3 IS NULL OR served_model = ?3 OR requested_model = ?3)
                 AND (?4 IS NULL OR route = ?4) AND status BETWEEN ?5 AND ?6
                 AND (?7 IS NULL OR ts >= ?7) AND (?8 IS NULL OR ts < ?8)
                 AND id <= coalesce(?9, 9223372036854775807) AND id > coalesce(?11, -1)
             ORDER BY id ASC LIMIT ?10",
        )
        .bind(&filter.key)
        .bind(&filter.target)
        .bind(&filter.model)
        .bind(&filter.route)
        .bind(min)
        .bind(max)
        .bind(filter.from)
        .bind(filter.to)
        .bind(max_id)
        .bind(limit)
        .bind(filter.after)
        .fetch_all(&self.pool)
        .await
        .context("reading the request log")
    }

    /// Deletes what is older than the configured number of days.
    pub async fn prune(&self, now: i64, log_days: u32, stats_days: u32) -> Result<()> {
        let before = |days: u32| now - i64::from(days) * DAY_MS;
        for (query, before) in [
            (
                "DELETE FROM request_log WHERE finished_at < ?",
                before(log_days),
            ),
            // Unfinished jobs have no such time and stay.
            (
                "DELETE FROM media_job WHERE finished_at < ?",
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

/// A part of the history, split into steps. Times are Unix milliseconds.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct Period {
    pub from: i64,
    /// Not included.
    pub to: i64,
    /// Counted from `from`, so the last step may be shorter.
    pub step: i64,
}

/// Speeds of one model on one target during one step.
#[derive(Debug, PartialEq, FromRow, Serialize)]
pub struct PerfPoint {
    pub target: String,
    pub model: String,
    pub ts: i64,
    pub requests: i64,
    /// Requests with a known prefill speed, to weight averages with.
    pub prefill_count: i64,
    pub tg_count: i64,
    pub prefill_avg: Option<f64>,
    /// Medians of steps longer than a minute are the mean of the medians per minute, weighted by
    /// the number of requests. That is close to the real median, which would need every request.
    pub prefill_p50: Option<f64>,
    pub tg_avg: Option<f64>,
    pub tg_p50: Option<f64>,
    pub ttft_p50: Option<f64>,
    pub prompt_tokens: i64,
    pub completion_tokens: i64,
}

/// What a request log entry says about speeds and times.
#[derive(Debug, FromRow)]
pub struct TimedRequest {
    pub target: String,
    pub model: String,
    pub finished_at: i64,
    pub duration_ms: i64,
    pub ttft_ms: Option<i64>,
    pub completion_tokens: Option<i64>,
    pub prefill_tps: Option<f64>,
    pub tg_tps: Option<f64>,
}

/// A successful request of one API key.
#[derive(Debug, FromRow)]
pub struct OwnRequest {
    pub finished_at: i64,
    pub model: String,
    pub is_openrouter: bool,
    pub prompt_tokens: Option<i64>,
    pub completion_tokens: Option<i64>,
    pub ttft_ms: Option<f64>,
    pub prefill_tps: Option<f64>,
    pub tg_tps: Option<f64>,
}

/// Unset fields do not limit the result.
#[derive(Debug, Clone, Default)]
pub struct LogFilter {
    pub key: Option<String>,
    pub target: Option<String>,
    pub model: Option<String>,
    pub route: Option<String>,
    /// First and last status.
    pub status: Option<(u16, u16)>,
    pub from: Option<i64>,
    pub to: Option<i64>,
    /// Only requests logged before the one with this id, for paging.
    pub before: Option<i64>,
    /// Only requests logged after the one with this id, for live updates.
    pub after: Option<i64>,
}

#[derive(Debug, Clone, FromRow, Serialize)]
pub struct LogEntry {
    pub id: i64,
    pub ts: i64,
    pub api_key_id: String,
    pub client_api: String,
    pub requested_model: String,
    pub served_model: Option<String>,
    pub target: Option<String>,
    pub route: Option<String>,
    pub attempts: i64,
    pub status: i64,
    pub stream: bool,
    pub prompt_tokens: Option<i64>,
    pub completion_tokens: Option<i64>,
    pub ttft_ms: Option<i64>,
    pub prefill_tps: Option<f64>,
    pub tg_tps: Option<f64>,
    pub duration_ms: i64,
    pub metric_source: String,
    pub error: Option<String>,
}

/// Average and median of the known values.
#[derive(Debug, PartialEq, Serialize)]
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
    use crate::db::testing::{record, temp_db};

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

    #[tokio::test]
    async fn requests_after_returns_only_newer_entries_newest_first() {
        let (db, _dir) = temp_db().await;
        db.add_requests(&[
            record(1000, Some("a1"), None),
            record(2000, Some("a1"), None),
            record(3000, Some("a1"), None),
        ])
        .await
        .unwrap();
        let all = db.requests(&LogFilter::default(), 10).await.unwrap();
        assert_eq!(all.len(), 3);
        let filter = LogFilter {
            after: Some(all[1].id),
            ..LogFilter::default()
        };
        let newer = db.requests(&filter, 10).await.unwrap();
        assert_eq!(
            newer.iter().map(|entry| entry.id).collect::<Vec<_>>(),
            [all[0].id]
        );
    }

    #[tokio::test]
    async fn requests_after_returns_oldest_first_up_to_the_max_id() {
        let (db, _dir) = temp_db().await;
        db.add_requests(&[
            record(1000, Some("a1"), None),
            record(2000, Some("a1"), None),
            record(3000, Some("a1"), None),
        ])
        .await
        .unwrap();
        let all = db.requests(&LogFilter::default(), 10).await.unwrap();
        let ids = |entries: &[LogEntry]| entries.iter().map(|entry| entry.id).collect::<Vec<_>>();
        let filter = LogFilter {
            after: Some(all[2].id),
            ..LogFilter::default()
        };
        // Oldest first, bounded by the max id: the newest entry is left out.
        let bounded = db
            .requests_after(&filter, Some(all[1].id), 10)
            .await
            .unwrap();
        assert_eq!(ids(&bounded), [all[1].id]);
        let all_newer = db
            .requests_after(&filter, Some(all[0].id), 10)
            .await
            .unwrap();
        assert_eq!(ids(&all_newer), [all[1].id, all[0].id]);
        assert_eq!(
            db.requests_after(&filter, Some(all[0].id), 1)
                .await
                .unwrap()
                .len(),
            1
        );
        assert!(
            db.requests_after(&filter, None, 10)
                .await
                .unwrap()
                .is_empty()
        );
        assert_eq!(db.max_request_id().await.unwrap(), Some(all[0].id));
    }

    #[tokio::test]
    async fn request_log_ids_are_not_reused_after_it_is_emptied() {
        let (db, _dir) = temp_db().await;
        db.add_requests(&[
            record(1000, Some("a1"), None),
            record(2000, Some("a1"), None),
        ])
        .await
        .unwrap();
        let newest = db.requests(&LogFilter::default(), 10).await.unwrap()[0].id;
        sqlx::query("DELETE FROM request_log")
            .execute(&db.pool)
            .await
            .unwrap();
        assert_eq!(db.max_request_id().await.unwrap(), None);
        db.add_requests(&[record(3000, Some("a1"), None)])
            .await
            .unwrap();
        let only = db.requests(&LogFilter::default(), 10).await.unwrap();
        assert_eq!(only.len(), 1);
        assert!(
            only[0].id > newest,
            "id {} reused after emptying",
            only[0].id
        );
    }

    #[derive(Debug, PartialEq, sqlx::FromRow)]
    struct RequestRow {
        id: i64,
        ts: i64,
        finished_at: i64,
        api_key_id: String,
        client_api: String,
        requested_model: String,
        served_model: Option<String>,
        target: Option<String>,
        route: Option<String>,
        attempts: i64,
        status: i64,
        stream: i64,
        prompt_tokens: Option<i64>,
        completion_tokens: Option<i64>,
        ttft_ms: Option<i64>,
        prefill_tps: Option<f64>,
        tg_tps: Option<f64>,
        duration_ms: i64,
        metric_source: String,
        error: Option<String>,
    }

    #[tokio::test]
    #[allow(clippy::too_many_lines)]
    async fn request_log_ids_are_preserved_by_migration_0011() {
        // `Db::open` runs `sqlx::migrate!()`, which always applies every
        // migration, so a pre-0011 database cannot be built through it.
        // Apply the migration files directly, in order, as the 0009 test
        // does, then insert rows into the pre-0011 `request_log`.
        let mut connection =
            <sqlx::SqliteConnection as sqlx::Connection>::connect("sqlite::memory:")
                .await
                .unwrap();
        for sql in [
            include_str!("../../migrations/0001_init.sql"),
            include_str!("../../migrations/0002_config_version.sql"),
            include_str!("../../migrations/0003_admin_ids.sql"),
            include_str!("../../migrations/0004_backend_events.sql"),
            include_str!("../../migrations/0005_request_log.sql"),
            include_str!("../../migrations/0006_slot_usage.sql"),
            include_str!("../../migrations/0007_responses.sql"),
            include_str!("../../migrations/0008_conversation_generation.sql"),
            include_str!("../../migrations/0009_response_sequence.sql"),
            include_str!("../../migrations/0010_response_active_index.sql"),
        ] {
            sqlx::raw_sql(sql).execute(&mut connection).await.unwrap();
        }
        sqlx::raw_sql(
            "INSERT INTO request_log (id, ts, finished_at, api_key_id, client_api,
                requested_model, served_model, target, route, attempts, status, stream,
                prompt_tokens, completion_tokens, ttft_ms, prefill_tps, tg_tps,
                duration_ms, metric_source, error)
             VALUES
                (3, 1000, 2000, 'laptop', 'openai', 'default', 'model-a', 'a1', 'primary',
                 1, 200, 1, 100, 10, 50, 100.0, 20.0, 1000, 'engine', NULL),
                (7, 3000, 4000, 'phone', 'anthropic', 'default', NULL, NULL, NULL,
                 2, 502, 0, NULL, NULL, NULL, NULL, NULL, 2000, 'measured', 'boom')",
        )
        .execute(&mut connection)
        .await
        .unwrap();

        sqlx::raw_sql(include_str!(
            "../../migrations/0011_request_log_autoincrement.sql"
        ))
        .execute(&mut connection)
        .await
        .unwrap();

        let rows = sqlx::query_as::<_, RequestRow>(
            "SELECT id, ts, finished_at, api_key_id, client_api, requested_model,
                    served_model, target, route, attempts, status, stream, prompt_tokens,
                    completion_tokens, ttft_ms, prefill_tps, tg_tps, duration_ms,
                    metric_source, error
             FROM request_log ORDER BY id",
        )
        .fetch_all(&mut connection)
        .await
        .unwrap();
        assert_eq!(
            rows,
            [
                RequestRow {
                    id: 3,
                    ts: 1000,
                    finished_at: 2000,
                    api_key_id: "laptop".to_owned(),
                    client_api: "openai".to_owned(),
                    requested_model: "default".to_owned(),
                    served_model: Some("model-a".to_owned()),
                    target: Some("a1".to_owned()),
                    route: Some("primary".to_owned()),
                    attempts: 1,
                    status: 200,
                    stream: 1,
                    prompt_tokens: Some(100),
                    completion_tokens: Some(10),
                    ttft_ms: Some(50),
                    prefill_tps: Some(100.0),
                    tg_tps: Some(20.0),
                    duration_ms: 1000,
                    metric_source: "engine".to_owned(),
                    error: None,
                },
                RequestRow {
                    id: 7,
                    ts: 3000,
                    finished_at: 4000,
                    api_key_id: "phone".to_owned(),
                    client_api: "anthropic".to_owned(),
                    requested_model: "default".to_owned(),
                    served_model: None,
                    target: None,
                    route: None,
                    attempts: 2,
                    status: 502,
                    stream: 0,
                    prompt_tokens: None,
                    completion_tokens: None,
                    ttft_ms: None,
                    prefill_tps: None,
                    tg_tps: None,
                    duration_ms: 2000,
                    metric_source: "measured".to_owned(),
                    error: Some("boom".to_owned()),
                },
            ]
        );
        let ddl: String = sqlx::query_scalar(
            "SELECT sql FROM sqlite_master WHERE type = 'table' AND name = 'request_log'",
        )
        .fetch_one(&mut connection)
        .await
        .unwrap();
        assert!(ddl.contains("AUTOINCREMENT"), "{ddl}");
        let seq: i64 =
            sqlx::query_scalar("SELECT seq FROM sqlite_sequence WHERE name = 'request_log'")
                .fetch_one(&mut connection)
                .await
                .unwrap();
        assert_eq!(seq, 7);

        sqlx::query("DELETE FROM request_log")
            .execute(&mut connection)
            .await
            .unwrap();
        sqlx::query(
            "INSERT INTO request_log (ts, finished_at, api_key_id, client_api, requested_model,
                attempts, status, stream, duration_ms, metric_source)
             VALUES (5000, 6000, 'laptop', 'openai', 'default', 1, 200, 1, 1000, 'engine')",
        )
        .execute(&mut connection)
        .await
        .unwrap();
        let id: i64 = sqlx::query_scalar("SELECT id FROM request_log")
            .fetch_one(&mut connection)
            .await
            .unwrap();
        assert_eq!(
            id, 8,
            "the first id after emptying must follow the preserved high-water mark"
        );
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
