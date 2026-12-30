//! SQLite storage.

mod containers;
mod events;
mod files;
mod log;
mod media;
mod overrides;
mod responses;
mod slots;
mod users;
mod vector_stores;

use std::{
    path::Path,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use anyhow::{Context, Result, ensure};
use serde_json::{Value, json};
use sqlx::{
    Sqlite, SqlitePool, Transaction,
    sqlite::{SqliteConnectOptions, SqliteJournalMode, SqlitePoolOptions, SqliteSynchronous},
};

pub use containers::{Container, ContainerFile};
pub use files::{File, FilePage, Quota};
pub use log::{
    LogEntry, LogFilter, MINUTE_MS, OwnRequest, Period, RequestsOf, Stats, TimedRequest, minute_of,
};
pub use media::{COMFYUI, JobPage, MediaJob, VIDEO};
pub use overrides::{ApiKeyRow, Change, Kind, Override, Patch, Stored};
pub use responses::{
    ConversationState, ConversationSummary, NewConversation, NewConversationItem, NewResponse,
    ResponseState,
};
#[allow(unused_imports)]
pub use responses::{NewResponseItem, Pruned};
pub use slots::{SlotFilter, SlotMinute, SlotUsage};
pub use users::{Account, NewUser, Role, User, UserRow, check_username};
pub use vector_stores::{
    ChunkToEmbed, Counts, Indexed, NewStoreFile, Store, StoreFile, StoreFilePage, StorePage,
    Unindexed,
};

/// The time format of every table: Unix milliseconds.
pub fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX))
}

pub const DAY_MS: i64 = 24 * 60 * MINUTE_MS;

pub fn retention_expiry(updated_at: i64, days: u32) -> i64 {
    updated_at.saturating_add(i64::from(days) * DAY_MS)
}

pub fn retention_cutoff(timestamp: i64, days: u32) -> i64 {
    timestamp.saturating_sub(i64::from(days) * DAY_MS)
}

/// The stored history cannot safely authorize a continuation. The proxy maps
/// this database error to a conflict through `is_constraint_error`.
#[derive(Debug, thiserror::Error)]
#[error("stored response history is expired or inconsistent")]
pub struct ResponseHistoryConflict;

/// Whether an error represents a SQLite relationship or uniqueness constraint.
pub fn is_constraint_error(error: &anyhow::Error) -> bool {
    if error
        .chain()
        .any(|cause| cause.downcast_ref::<ResponseHistoryConflict>().is_some())
    {
        return true;
    }
    error
        .chain()
        .find_map(|cause| cause.downcast_ref::<sqlx::Error>())
        .is_some_and(|error| match error {
            sqlx::Error::Database(database) => {
                database.is_unique_violation()
                    || database.is_foreign_key_violation()
                    || database.is_check_violation()
                    || matches!(database.code().as_deref(), Some("1811" | "2299"))
            }
            _ => false,
        })
}

const RESTART_ERROR_MESSAGE: &str = "the response was interrupted by a restart";

#[derive(sqlx::FromRow)]
struct ActiveResponseRow {
    api_key_id: String,
    id: String,
    parent_response_id: Option<String>,
    conversation_id: Option<String>,
    requested_model: String,
    original_request_json: String,
    response_json: Option<String>,
    created_at: i64,
}

/// Makes a terminal snapshot without depending on the proxy's in-memory state.
fn recovery_snapshot(row: &ActiveResponseRow, request: &Value, saved: Option<Value>) -> Value {
    let mut response = saved.filter(Value::is_object).unwrap_or_else(|| json!({}));
    let object = response
        .as_object_mut()
        .expect("a recovery snapshot is always an object");
    object.insert("id".to_owned(), row.id.clone().into());
    object.insert("object".to_owned(), "response".into());
    object.insert("status".to_owned(), "failed".into());
    object
        .entry("created_at".to_owned())
        .or_insert_with(|| (row.created_at / 1000).into());
    object
        .entry("model".to_owned())
        .or_insert_with(|| row.requested_model.clone().into());
    if !object.get("output").is_some_and(Value::is_array) {
        object.insert("output".to_owned(), json!([]));
    }
    object.insert(
        "background".to_owned(),
        (request.get("background") == Some(&Value::Bool(true))).into(),
    );
    object.insert(
        "store".to_owned(),
        (request.get("store") != Some(&Value::Bool(false))).into(),
    );
    // The durable columns are authoritative after an unlink or recovery. Do not
    // resurrect selectors from an older request or saved snapshot.
    match row.parent_response_id.as_deref() {
        Some(parent_id) => {
            object.insert("previous_response_id".to_owned(), parent_id.into());
        }
        None => {
            object.remove("previous_response_id");
        }
    }
    if let Some(conversation_id) = row.conversation_id.as_deref() {
        let conversation = object
            .entry("conversation".to_owned())
            .or_insert_with(|| json!({}));
        if let Some(conversation) = conversation.as_object_mut() {
            conversation.insert("id".to_owned(), conversation_id.into());
        } else {
            *conversation = json!({"id": conversation_id});
        }
        if object.contains_key("conversation_id") {
            object.insert("conversation_id".to_owned(), conversation_id.into());
        }
    } else {
        object.remove("conversation");
        object.remove("conversation_id");
    }
    object.insert(
        "error".to_owned(),
        json!({"code": "server_error", "message": RESTART_ERROR_MESSAGE}),
    );
    object.remove("last_error");
    response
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
        // Do not prune or infer that another process died merely because this
        // database was opened. Multiple gateways and CLI commands can share this
        // file, including with live peer tasks. The raw expiry sweep and recovery
        // remain offline operations; online maintenance only prunes safe terminal
        // rows, fully-expired conversations and their items, and detached items.
        Ok(Self { pool })
    }

    /// Fails work whose process-local task did not survive a restart.
    ///
    /// This is deliberately not called by [`Db::open`]. Run it only while every
    /// gateway instance using the database is stopped; otherwise it can fail a
    /// live peer's response. Owner leases can make automatic recovery safe later.
    pub async fn recover_interrupted_responses_offline(&self, responses_days: u32) -> Result<()> {
        let mut tx = self.begin_write().await?;
        let timestamp = now_ms();
        let expires_at = retention_expiry(timestamp, responses_days);
        let rows = sqlx::query_as::<_, ActiveResponseRow>(
            "SELECT api_key_id, id, parent_response_id, conversation_id, requested_model,
                    original_request_json, response_json, created_at
             FROM response_state
             WHERE status IN ('pending', 'queued', 'in_progress')
               AND (expires_at IS NULL OR expires_at > ?1)",
        )
        .bind(timestamp)
        .fetch_all(&mut *tx)
        .await
        .context("reading active responses")?;
        for row in rows {
            let request: Value = serde_json::from_str(&row.original_request_json)
                .with_context(|| format!("decoding the request for response {}", row.id))?;
            let saved: Option<Value> = row
                .response_json
                .as_deref()
                .map(serde_json::from_str)
                .transpose()
                .with_context(|| format!("decoding the snapshot for response {}", row.id))?;
            let snapshot = serde_json::to_string(&recovery_snapshot(&row, &request, saved))
                .context("encoding an interrupted response snapshot")?;
            let updated = sqlx::query(
                "UPDATE response_state
                 SET status = 'failed', response_json = ?3, updated_at = ?4, expires_at = ?7
                 WHERE api_key_id = ?1 AND id = ?2
                   AND status IN ('pending', 'queued', 'in_progress')
                   AND (expires_at IS NULL OR expires_at > ?4)
                   AND parent_response_id IS ?5
                   AND conversation_id IS ?6",
            )
            .bind(&row.api_key_id)
            .bind(&row.id)
            .bind(snapshot)
            .bind(timestamp)
            .bind(&row.parent_response_id)
            .bind(&row.conversation_id)
            .bind(expires_at)
            .execute(&mut *tx)
            .await
            .context("marking an interrupted response failed")?;
            if updated.rows_affected() != 1 {
                anyhow::bail!("an active response changed during startup recovery");
            }
        }
        tx.commit()
            .await
            .context("committing interrupted response recovery")?;
        Ok(())
    }

    /// Opens an existing database without changing it, not even its schema.
    pub async fn open_read_only(path: &Path) -> Result<Self> {
        let options = SqliteConnectOptions::new().filename(path).read_only(true);
        let pool = SqlitePool::connect_with(options)
            .await
            .with_context(|| format!("opening the database {}", path.display()))?;
        let version: Option<i64> = sqlx::query_scalar("SELECT max(version) FROM _sqlx_migrations")
            .fetch_one(&pool)
            .await
            .context("reading the version of the database")?;
        let latest = sqlx::migrate!().iter().map(|m| m.version).max();
        ensure!(
            version >= latest,
            "the database is from an older version; starting the server updates it"
        );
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
    async fn users_and_keys_of_an_older_version_stay_as_they_are() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("test.sqlite");
        let options = SqliteConnectOptions::new()
            .filename(&path)
            .create_if_missing(true);
        let pool = SqlitePool::connect_with(options).await.unwrap();
        sqlx::migrate!().run_to(16, &pool).await.unwrap();
        for query in [
            "INSERT INTO admin_users (username, password_hash, created_at) VALUES ('old', 'h', 1)",
            "DELETE FROM admin_users",
            "INSERT INTO admin_users (username, password_hash, created_at) VALUES ('a', 'h', 1)",
            "INSERT INTO api_keys (id, key_sha256, created_at) VALUES ('phone', 'x', 1)",
        ] {
            sqlx::query(query).execute(&pool).await.unwrap();
        }
        pool.close().await;
        let error = Db::open_read_only(&path).await.unwrap_err();
        assert!(error.to_string().contains("older version"), "{error}");

        let db = Db::open(&path).await.unwrap();
        let stored = db.stored_config().await.unwrap();
        assert_eq!(stored.api_keys[0].user_id, None);
        let user = &stored.users[0];
        assert_eq!((user.role, user.disabled), (Role::Admin, false));
        // Ids are still never used again.
        db.remove_user("a").await.unwrap();
        db.add_user("a", "h", Role::Standard).await.unwrap();
        let users = db.users().await.unwrap();
        assert_eq!((users[0].id, users[0].role), (user.id + 1, Role::Standard));
        db.close().await;
        assert!(Db::open_read_only(&path).await.is_ok());
    }

    #[tokio::test]
    async fn opens_a_new_and_an_existing_file() {
        let (db, dir) = temp_db().await;
        sqlx::query("INSERT INTO users (username, password_hash, created_at) VALUES ('a', 'h', 1)")
            .execute(&db.pool)
            .await
            .unwrap();
        db.close().await;

        let db = Db::open(&dir.path().join("test.sqlite")).await.unwrap();
        let users: i64 = sqlx::query_scalar("SELECT count(*) FROM users")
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
    async fn fails_interrupted_responses_when_the_database_is_reopened() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("test.sqlite");
        let db = Db::open(&path).await.unwrap();
        for (key, id, status) in [
            ("key-a", "resp_pending", "pending"),
            ("key-a", "resp_queued", "queued"),
            ("key-b", "resp_in_progress", "in_progress"),
            ("key-b", "resp_pending", "in_progress"),
        ] {
            let mut row = NewResponse::new(
                key,
                id,
                "model-a",
                serde_json::json!({"input": "hello", "store": true, "background": true}),
                serde_json::json!([]),
            );
            row.status = status.into();
            row.response = Some(serde_json::json!({
                "id": "upstream-id",
                "status": status,
                "output": [{"type": "output_text", "text": id}]
            }));
            db.insert_response(&row).await.unwrap();
        }
        for (id, status) in [
            ("resp_completed", "completed"),
            ("resp_cancelled", "cancelled"),
            ("resp_failed", "failed"),
        ] {
            let mut row = NewResponse::new(
                "key-a",
                id,
                "model-a",
                serde_json::json!({"input": "hello"}),
                serde_json::json!([]),
            );
            row.status = status.into();
            row.response = Some(serde_json::json!({
                "id": id,
                "status": status,
                "output": [{"type": "terminal"}]
            }));
            db.insert_response(&row).await.unwrap();
        }
        db.close().await;

        let db = Db::open(&path).await.unwrap();
        db.recover_interrupted_responses_offline(30).await.unwrap();
        for (key, id, _) in [
            ("key-a", "resp_pending", "pending"),
            ("key-a", "resp_queued", "queued"),
            ("key-b", "resp_in_progress", "in_progress"),
            ("key-b", "resp_pending", "in_progress"),
        ] {
            let saved = db.load_response(key, id).await.unwrap().unwrap();
            assert_eq!(saved.api_key_id, key);
            assert_eq!(saved.id, id);
            assert_eq!(saved.status, "failed");
            assert_eq!(
                saved.expires_at,
                Some(retention_expiry(saved.updated_at, 30))
            );
            let response = saved.response.unwrap();
            assert_eq!(response["id"], id);
            assert_eq!(response["status"], "failed");
            assert_eq!(response["output"][0]["text"], id);
            assert_eq!(response["background"], true);
            assert_eq!(response["store"], true);
            assert_eq!(
                response["error"],
                serde_json::json!({
                    "code": "server_error",
                    "message": RESTART_ERROR_MESSAGE
                })
            );
        }
        for (id, status) in [
            ("resp_completed", "completed"),
            ("resp_cancelled", "cancelled"),
            ("resp_failed", "failed"),
        ] {
            let saved = db.load_response("key-a", id).await.unwrap().unwrap();
            assert_eq!(saved.status, status);
            assert_eq!(
                saved.response,
                Some(serde_json::json!({
                    "id": id,
                    "status": status,
                    "output": [{"type": "terminal"}]
                }))
            );
        }
    }

    #[tokio::test]
    async fn opening_a_peer_preserves_active_responses() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("test.sqlite");
        let first = Db::open(&path).await.unwrap();
        let mut row = NewResponse::new(
            "key-a",
            "resp_active",
            "model-a",
            serde_json::json!({"input": "hello", "background": true}),
            serde_json::json!([]),
        );
        row.status = "in_progress".into();
        first.insert_response(&row).await.unwrap();

        let second = Db::open(&path).await.unwrap();
        assert_eq!(
            second
                .load_response("key-a", "resp_active")
                .await
                .unwrap()
                .unwrap()
                .status,
            "in_progress"
        );
        first.close().await;
        second.close().await;
    }

    #[tokio::test]
    async fn opening_a_peer_preserves_expired_active_rows() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("test.sqlite");
        let first = Db::open(&path).await.unwrap();
        let mut row = NewResponse::new(
            "key-a",
            "resp_active_expired",
            "model-a",
            serde_json::json!({"input": "hello", "background": true}),
            serde_json::json!([]),
        );
        row.status = "in_progress".into();
        row.expires_at = Some(now_ms() - 1);
        first.insert_response(&row).await.unwrap();
        first.close().await;

        let second = Db::open(&path).await.unwrap();
        let status: String = sqlx::query_scalar(
            "SELECT status FROM response_state WHERE api_key_id = 'key-a' AND id = 'resp_active_expired'",
        )
        .fetch_one(&second.pool)
        .await
        .unwrap();
        assert_eq!(status, "in_progress");
        second.close().await;
    }

    #[tokio::test]
    async fn offline_recovery_normalizes_selectors_and_skips_expired_rows() {
        let (db, _dir) = temp_db().await;
        db.insert_conversation(&NewConversation::new("key", "conversation"))
            .await
            .unwrap();
        let mut parent = NewResponse::new(
            "key",
            "parent",
            "model-a",
            serde_json::json!({"input": "hello"}),
            serde_json::json!([]),
        );
        parent.conversation_id = Some("conversation".into());
        parent.status = "completed".into();
        parent.response = Some(serde_json::json!({"id": "parent", "status": "completed"}));
        db.insert_response(&parent).await.unwrap();

        let mut attached = NewResponse::new(
            "key",
            "attached",
            "model-a",
            serde_json::json!({"input": "hello"}),
            serde_json::json!([]),
        );
        attached.parent_response_id = Some("parent".into());
        attached.conversation_id = Some("conversation".into());
        attached.status = "in_progress".into();
        attached.response = Some(serde_json::json!({
            "id": "attached",
            "status": "in_progress",
            "previous_response_id": "stale-parent",
            "conversation": {"id": "stale-conversation"},
            "conversation_id": "stale-conversation"
        }));
        db.insert_response(&attached).await.unwrap();

        let mut detached = NewResponse::new(
            "key",
            "detached",
            "model-a",
            serde_json::json!({
                "input": "hello",
                "previous_response_id": "stale-parent",
                "conversation": {"id": "stale-conversation"}
            }),
            serde_json::json!([]),
        );
        detached.status = "in_progress".into();
        detached.response = Some(serde_json::json!({
            "id": "detached",
            "status": "in_progress",
            "previous_response_id": "stale-parent",
            "conversation": {"id": "stale-conversation"},
            "conversation_id": "stale-conversation"
        }));
        db.insert_response(&detached).await.unwrap();

        let mut expired = NewResponse::new(
            "key",
            "expired",
            "model-a",
            serde_json::json!({"input": "hello"}),
            serde_json::json!([]),
        );
        expired.status = "in_progress".into();
        expired.expires_at = Some(now_ms() - 1);
        db.insert_response(&expired).await.unwrap();

        db.recover_interrupted_responses_offline(30).await.unwrap();
        let attached = db.load_response("key", "attached").await.unwrap().unwrap();
        let body = attached.response.unwrap();
        assert_eq!(body["previous_response_id"], "parent");
        assert_eq!(body["conversation"]["id"], "conversation");
        assert_eq!(body["conversation_id"], "conversation");

        let detached = db.load_response("key", "detached").await.unwrap().unwrap();
        let body = detached.response.unwrap();
        assert!(body.get("previous_response_id").is_none());
        assert!(body.get("conversation").is_none());
        assert!(body.get("conversation_id").is_none());
        let expired_status: String = sqlx::query_scalar(
            "SELECT status FROM response_state WHERE api_key_id = 'key' AND id = 'expired'",
        )
        .fetch_one(&db.pool)
        .await
        .unwrap();
        assert_eq!(expired_status, "in_progress");
    }

    #[tokio::test]
    async fn reports_response_recovery_failures() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("test.sqlite");
        let db = Db::open(&path).await.unwrap();
        let row = NewResponse::new(
            "key-a",
            "resp_active",
            "model-a",
            serde_json::json!({"input": "hello"}),
            serde_json::json!([]),
        );
        db.insert_response(&row).await.unwrap();
        sqlx::query(
            "CREATE TRIGGER reject_response_recovery BEFORE UPDATE ON response_state
             BEGIN SELECT RAISE(ABORT, 'recovery blocked'); END",
        )
        .execute(&db.pool)
        .await
        .unwrap();
        db.close().await;

        let db = Db::open(&path).await.unwrap();
        let error = db
            .recover_interrupted_responses_offline(30)
            .await
            .unwrap_err();
        let message = format!("{error:#}");
        assert!(message.contains("recovery blocked"), "{message}");
    }

    #[tokio::test]
    async fn names_the_file_it_cannot_open() {
        let error = Db::open(Path::new("/nonexistent/x.sqlite"))
            .await
            .unwrap_err();
        assert!(error.to_string().contains("/nonexistent/x.sqlite"));
    }
}
