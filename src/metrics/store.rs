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

/// Rolls up every minute and deletes old history. Runs until it is aborted.
pub async fn maintain(app: Arc<App>) {
    let mut prune = interval(PRUNE_INTERVAL);
    prune.set_missed_tick_behavior(MissedTickBehavior::Delay);
    loop {
        let now = now_ms();
        let to_next_minute = u64::try_from(MINUTE_MS - now.rem_euclid(MINUTE_MS)).unwrap_or(0);
        tokio::select! {
            () = sleep(Duration::from_millis(to_next_minute) + SETTLE) => {
                if let Err(error) = app.db.roll_up(now_ms()).await {
                    tracing::error!("{error:#}");
                }
                save_slot_usage(&app, false).await;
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
                if let Err(error) = app.db.prune_expired_responses(timestamp, responses).await {
                    tracing::error!("{error:#}");
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        config::Api,
        db::testing::temp_db,
        metrics::{Metrics, Recording},
    };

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
}
