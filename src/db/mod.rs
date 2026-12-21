//! SQLite storage.

use std::{path::Path, time::Duration};

use anyhow::{Context, Result};
use sqlx::{
    SqlitePool,
    sqlite::{SqliteConnectOptions, SqliteJournalMode, SqlitePoolOptions, SqliteSynchronous},
};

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

    /// Finishes pending writes and closes every connection.
    pub async fn close(&self) {
        self.pool.close().await;
    }
}

#[cfg(test)]
pub mod testing {
    use tempfile::TempDir;

    use super::Db;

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
