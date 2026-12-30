//! Background tasks that keep the history in the database.

use std::{sync::Arc, time::Duration};

use tokio::{
    sync::{mpsc, oneshot},
    time::{MissedTickBehavior, interval, sleep},
};

use super::Record;
use crate::{
    db::{Db, MINUTE_MS, now_ms},
    state::App,
};

const MAX_BATCH: usize = 1000;
/// How long to collect requests before saving them together.
const LINGER: Duration = Duration::from_millis(250);
/// Requests that finished at the end of a minute are saved by then.
const SETTLE: Duration = Duration::from_secs(2);
const PRUNE_INTERVAL: Duration = Duration::from_hours(1);

/// Saves requests until `stop` fires, then saves what is still queued.
pub async fn write_log(
    db: Db,
    mut records: mpsc::Receiver<Record>,
    mut stop: oneshot::Receiver<()>,
) {
    let mut batch = Vec::new();
    loop {
        tokio::select! {
            received = records.recv_many(&mut batch, MAX_BATCH) => {
                if received == 0 {
                    return;
                }
                // With a full batch there is more to come, so there is no reason to wait.
                if batch.len() < MAX_BATCH && !records.is_closed() {
                    tokio::select! {
                        () = sleep(LINGER) => {}
                        _ = &mut stop => records.close(),
                    }
                }
                while batch.len() < MAX_BATCH && let Ok(record) = records.try_recv() {
                    batch.push(record);
                }
            }
            _ = &mut stop, if !records.is_closed() => records.close(),
        }
        if !batch.is_empty() {
            if let Err(error) = db.add_requests(&batch).await {
                tracing::error!("{} requests not logged: {error:#}", batch.len());
            }
            batch.clear();
        }
    }
}

/// Saves the slot usage of the past minutes, and with `current` also of the running one.
pub async fn save_slot_usage(app: &App, current: bool) {
    let snapshot = app.live.snapshot();
    let usage = &snapshot.pools().usage;
    let rows = usage.take(now_ms(), current);
    if let Err(error) = app.db.add_slot_minutes(&rows).await {
        tracing::error!("{error:#}");
        // The next minute tries again.
        usage.restore(rows);
    }
}

/// Rolls up the minutes that have ended and saves the slot usage of them.
async fn roll_up_and_save(app: &App) {
    if let Err(error) = app.db.roll_up(now_ms()).await {
        tracing::error!("{error:#}");
    }
    save_slot_usage(app, false).await;
}

/// Rolls up every minute and deletes old history. Runs until it is aborted.
pub async fn maintain(app: Arc<App>) {
    let mut prune = interval(PRUNE_INTERVAL);
    prune.set_missed_tick_behavior(MissedTickBehavior::Delay);
    loop {
        let now = now_ms();
        let to_next_minute = u64::try_from(MINUTE_MS - now.rem_euclid(MINUTE_MS)).unwrap_or(0);
        tokio::select! {
            () = sleep(Duration::from_millis(to_next_minute) + SETTLE) => {
                roll_up_and_save(&app).await;
            }
            _ = prune.tick() => {
                let retention = app.live.snapshot().config().retention.clone();
                let (log, stats, responses) = (
                    retention.request_log_days,
                    retention.stats_days,
                    retention.responses,
                );
                let timestamp = now_ms();
                if let Err(error) = app.db.prune(timestamp, log, stats).await {
                    tracing::error!("{error:#}");
                }
                match app.db.prune_stores(timestamp).await {
                    Ok(0) => {}
                    Ok(count) => tracing::info!("deleted {count} old vector stores"),
                    Err(error) => tracing::error!("{error:#}"),
                }
                match app.db.prune_containers(timestamp).await {
                    Ok(0) => {}
                    Ok(count) => tracing::info!("deleted {count} old containers"),
                    Err(error) => tracing::error!("{error:#}"),
                }
                match app.db.prune_files(timestamp).await {
                    Ok(0) => {}
                    Ok(count) => tracing::info!("deleted {count} old files"),
                    Err(error) => tracing::error!("{error:#}"),
                }
                match app.db.prune_expired_responses(timestamp, responses).await {
                    Ok(pruned)
                        if pruned.responses > 0 || pruned.conversations > 0 || pruned.items > 0 =>
                    {
                        tracing::info!(
                            "pruned {} expired responses, {} conversations, and {} conversation items",
                            pruned.responses,
                            pruned.conversations,
                            pruned.items
                        );
                    }
                    Ok(_) => {}
                    Err(error) => tracing::error!("{error:#}"),
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::fs;

    use tempfile::TempDir;

    use super::*;
    use crate::{
        config::{self, Api},
        db::{
            DAY_MS, NewResponse, Period,
            testing::{record, temp_db},
        },
        live::Live,
        metrics::{Metrics, Recording},
    };

    async fn test_app() -> (Arc<App>, TempDir) {
        let (db, dir) = temp_db().await;
        let path = dir.path().join("config.yaml");
        fs::write(&path, include_str!("../../tests/fixtures/config.yaml")).unwrap();
        let live = Arc::new(
            Live::load(&path, config::load(&path).unwrap(), db.clone())
                .await
                .unwrap(),
        );
        let (metrics, _records) = Metrics::new();
        let app = Arc::new(App::new(live, db, metrics).unwrap());
        (app, dir)
    }

    #[tokio::test]
    async fn saves_everything_that_was_queued_before_the_stop() {
        let (db, _dir) = temp_db().await;
        let (metrics, records) = Metrics::new();
        let (stop, stopped) = oneshot::channel();
        for _ in 0..MAX_BATCH + 500 {
            Recording::new(&metrics, "laptop", Api::OpenAi).finish(None);
        }
        let writer = tokio::spawn(write_log(db.clone(), records, stopped));
        stop.send(()).unwrap();
        writer.await.unwrap();
        assert_eq!(db.count_requests().await, 1500);
        // Requests that end during the shutdown are dropped without a panic.
        Recording::new(&metrics, "laptop", Api::OpenAi).finish(None);
    }

    #[tokio::test]
    async fn a_locked_database_does_not_delay_requests() {
        let (db, _dir) = temp_db().await;
        let (metrics, records) = Metrics::new();
        let (stop, stopped) = oneshot::channel();
        let lock = db.begin_write().await.unwrap();
        let writer = tokio::spawn(write_log(db.clone(), records, stopped));
        let start = std::time::Instant::now();
        for _ in 0..100 {
            Recording::new(&metrics, "laptop", Api::OpenAi).finish(None);
            tokio::task::yield_now().await;
        }
        assert!(start.elapsed() < Duration::from_millis(200));
        drop(lock);
        stop.send(()).unwrap();
        writer.await.unwrap();
        assert_eq!(db.count_requests().await, 100);
    }

    #[tokio::test]
    async fn a_batch_that_cannot_be_saved_is_dropped_and_the_next_one_is_saved() {
        let (db, _dir) = temp_db().await;
        let (metrics, records) = Metrics::new();
        let (stop, stopped) = oneshot::channel();
        let lock = db.begin_write().await.unwrap();
        let writer = tokio::spawn(write_log(db.clone(), records, stopped));
        Recording::new(&metrics, "laptop", Api::OpenAi).finish(None);
        // The writer waits out the database's busy timeout, then drops the batch.
        tokio::time::sleep(Duration::from_millis(6500)).await;
        drop(lock);
        Recording::new(&metrics, "laptop", Api::OpenAi).finish(None);
        stop.send(()).unwrap();
        writer.await.unwrap();
        assert_eq!(db.count_requests().await, 1);
    }

    #[tokio::test]
    async fn saves_the_running_minute_only_when_asked() {
        let (app, _dir) = test_app().await;
        let pool = app.live.snapshot().backends().next().unwrap().1.clone();
        drop(
            pool.try_acquire(crate::router::claim("laptop", None), "model-a")
                .unwrap(),
        );
        save_slot_usage(&app, false).await;
        assert_eq!(app.db.slot_minutes(0, i64::MAX).await.unwrap(), []);
        save_slot_usage(&app, true).await;
        let saved = app.db.slot_minutes(0, i64::MAX).await.unwrap();
        assert_eq!(saved.len(), 1);
        let row = &saved[0];
        assert_eq!(
            (
                row.api_key_id.as_str(),
                row.backend_id.as_str(),
                row.model.as_str(),
                row.peak,
                row.requests
            ),
            ("laptop", "a1", "model-a", 1, 1)
        );
        // Taken out once, it is not saved twice.
        save_slot_usage(&app, true).await;
        assert_eq!(app.db.slot_minutes(0, i64::MAX).await.unwrap().len(), 1);
    }

    #[tokio::test]
    async fn slot_minutes_that_cannot_be_saved_are_put_back() {
        let (app, _dir) = test_app().await;
        let pool = app.live.snapshot().backends().next().unwrap().1.clone();
        drop(
            pool.try_acquire(crate::router::claim("laptop", None), "model-a")
                .unwrap(),
        );
        app.db.close().await;
        save_slot_usage(&app, true).await;
        let snapshot = app.live.snapshot();
        let usage = &snapshot.pools().usage;
        let rows = usage.take(now_ms(), true);
        assert_eq!(rows.len(), 1);
        assert_eq!(
            (rows[0].api_key_id.as_str(), rows[0].peak, rows[0].requests),
            ("laptop", 1, 1)
        );
    }

    #[tokio::test]
    async fn maintain_prunes_history_that_is_past_retention() {
        let (app, _dir) = test_app().await;
        let now = now_ms();
        app.db
            .add_requests(&[
                record(now - 15 * DAY_MS, Some("a1"), Some(100.0)),
                record(now, Some("a1"), Some(100.0)),
            ])
            .await
            .unwrap();
        let task = tokio::spawn(maintain(Arc::clone(&app)));
        for _ in 0..100 {
            if app.db.count_requests().await == 1 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        task.abort();
        assert_eq!(app.db.count_requests().await, 1);
    }

    #[tokio::test]
    async fn maintain_prunes_expired_responses() {
        let (app, dir) = test_app().await;
        let now = now_ms();
        // The fixture config sets no retention, so the defaults apply:
        // responses expire after 30 days. Give the expired row an explicit
        // past deadline instead of relying on its age, and keep the live
        // row's deadline in the future.
        let mut expired = NewResponse::new(
            "laptop",
            "expired-response",
            "model-a",
            serde_json::json!({"input": "expired"}),
            serde_json::json!([]),
        );
        expired.status = "completed".into();
        expired.response = Some(serde_json::json!({
            "id": "expired-response",
            "status": "completed",
            "output": []
        }));
        expired.expires_at = Some(now - 1);
        app.db.insert_response(&expired).await.unwrap();
        let mut live = NewResponse::new(
            "laptop",
            "live-response",
            "model-a",
            serde_json::json!({"input": "live"}),
            serde_json::json!([]),
        );
        live.status = "completed".into();
        live.response = Some(serde_json::json!({
            "id": "live-response",
            "status": "completed",
            "output": []
        }));
        live.expires_at = Some(now + DAY_MS);
        app.db.insert_response(&live).await.unwrap();
        // `load_response` hides expired rows, so poll the physical row
        // through a second connection to the same file.
        let options = sqlx::sqlite::SqliteConnectOptions::new()
            .filename(dir.path().join("test.sqlite"))
            .busy_timeout(Duration::from_secs(5));
        let probe = sqlx::SqlitePool::connect_with(options).await.unwrap();
        let count_expired = async || -> i64 {
            sqlx::query_scalar(
                "SELECT count(*) FROM response_state
                  WHERE api_key_id = 'laptop' AND id = 'expired-response'",
            )
            .fetch_one(&probe)
            .await
            .unwrap()
        };
        let task = tokio::spawn(maintain(Arc::clone(&app)));
        for _ in 0..100 {
            if count_expired().await == 0 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        task.abort();
        assert_eq!(count_expired().await, 0);
        assert!(
            app.db
                .load_response("laptop", "live-response")
                .await
                .unwrap()
                .is_some(),
            "the live response should remain"
        );
    }

    #[tokio::test]
    async fn rolls_up_minutes_that_have_ended() {
        let (app, _dir) = test_app().await;
        app.db
            .add_requests(&[record(now_ms() - MINUTE_MS, Some("a1"), Some(100.0))])
            .await
            .unwrap();
        roll_up_and_save(&app).await;
        let period = Period {
            from: 0,
            to: i64::MAX,
            step: MINUTE_MS,
        };
        let points = app.db.perf(period, None, None).await.unwrap();
        assert_eq!(points.len(), 1);
        assert_eq!(
            (
                points[0].target.as_str(),
                points[0].model.as_str(),
                points[0].requests
            ),
            ("a1", "model-a", 1)
        );
    }

    #[tokio::test]
    async fn maintain_keeps_running_when_the_database_is_unavailable() {
        let (app, _dir) = test_app().await;
        app.db.close().await;
        // Paused only now: opening the database waits on real time.
        tokio::time::pause();
        let task = tokio::spawn(maintain(Arc::clone(&app)));
        for _ in 0..8 {
            tokio::time::sleep(Duration::from_secs(10)).await;
            assert!(
                !task.is_finished(),
                "maintain stopped after a database error"
            );
        }
        task.abort();
    }
}
