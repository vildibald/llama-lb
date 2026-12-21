//! SQLite storage.

mod admins;
mod events;
mod log;
mod overrides;
mod slots;

use std::{
    path::Path,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use anyhow::{Context, Result};
use sqlx::{
    Sqlite, SqlitePool, Transaction,
    sqlite::{SqliteConnectOptions, SqliteJournalMode, SqlitePoolOptions, SqliteSynchronous},
};

pub use admins::Admin;
pub use log::{LogFilter, MINUTE_MS, OwnRequest, Period, Stats, minute_of};
pub use overrides::{ApiKeyRow, Change, Kind, Override, Patch, Stored};
pub use slots::{SlotFilter, SlotMinute, SlotUsage};

/// The time format of every table: Unix milliseconds.
pub fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX))
}

#[derive(Debug, Clone)]
pub struct Db {
    pool: SqlitePool,
}

impl Db {
    /// Opens the database, creating the file if needed, and brings its schema up to date.
    pub async fn open(path: &Path) -> Result<Self> {
        let options = SqliteConnectOptions::new()
            .filename(path)
            .create_if_missing(true)
            // Readers and the writer do not block each other.
            .journal_mode(SqliteJournalMode::Wal)
            // With WAL, only the last transactions can be lost on power failure, never the file.
            .synchronous(SqliteSynchronous::Normal)
            .foreign_keys(true)
            .busy_timeout(Duration::from_secs(5));
        let pool = SqlitePoolOptions::new()
            .max_connections(5)
            .connect_with(options)
            .await
            .with_context(|| format!("opening the database {}", path.display()))?;
        sqlx::migrate!()
            .run(&pool)
            .await
            .with_context(|| format!("migrating the database {}", path.display()))?;
        Ok(Self { pool })
    }

    /// Opens an existing database without changing it, not even its schema.
    pub async fn open_read_only(path: &Path) -> Result<Self> {
        let options = SqliteConnectOptions::new().filename(path).read_only(true);
        let pool = SqlitePool::connect_with(options)
            .await
            .with_context(|| format!("opening the database {}", path.display()))?;
        Ok(Self { pool })
    }

    /// Starts a transaction that takes the write lock at once. A plain `BEGIN` would take it on the
    /// first write and fail if another connection wrote since the first read.
    pub async fn begin_write(&self) -> Result<Transaction<'static, Sqlite>> {
        self.pool
            .begin_with("BEGIN IMMEDIATE")
            .await
            .context("starting a write to the database")
    }

    pub async fn stored_config(&self) -> Result<Stored> {
        let mut tx = self.pool.begin().await?;
        Stored::read(&mut tx).await
    }

    /// Finishes pending writes and closes every connection.
    pub async fn close(&self) {
        self.pool.close().await;
    }
}

#[cfg(test)]
pub mod testing {
    use tempfile::TempDir;

    use super::Db;
    use crate::{
        config::Api,
        metrics::{Record, Sample},
        router::RouteKind,
    };

    /// A request for the model `default`, served by `model-a` if there is a target.
    pub fn record(finished_at: i64, target: Option<&str>, prefill: Option<f64>) -> Record {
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

    /// A new database that disappears with the returned directory.
    pub async fn temp_db() -> (Db, TempDir) {
        let dir = tempfile::tempdir().unwrap();
        let db = Db::open(&dir.path().join("test.sqlite")).await.unwrap();
        (db, dir)
    }
}

#[cfg(test)]
mod tests {
    use super::{testing::temp_db, *};

    #[tokio::test]
    async fn opens_a_new_and_an_existing_file() {
        let (db, dir) = temp_db().await;
        sqlx::query(
            "INSERT INTO admin_users (username, password_hash, created_at) VALUES ('a', 'h', 1)",
        )
        .execute(&db.pool)
        .await
        .unwrap();
        db.close().await;

        let db = Db::open(&dir.path().join("test.sqlite")).await.unwrap();
        let users: i64 = sqlx::query_scalar("SELECT count(*) FROM admin_users")
            .fetch_one(&db.pool)
            .await
            .unwrap();
        assert_eq!(users, 1);
        let mode: String = sqlx::query_scalar("PRAGMA journal_mode")
            .fetch_one(&db.pool)
            .await
            .unwrap();
        assert_eq!(mode, "wal");
        let foreign_keys: i64 = sqlx::query_scalar("PRAGMA foreign_keys")
            .fetch_one(&db.pool)
            .await
            .unwrap();
        assert_eq!(foreign_keys, 1);
    }

    #[tokio::test]
    async fn names_the_file_it_cannot_open() {
        let error = Db::open(Path::new("/nonexistent/x.sqlite"))
            .await
            .unwrap_err();
        assert!(error.to_string().contains("/nonexistent/x.sqlite"));
    }
}
