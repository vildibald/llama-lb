//! Stored changes to the configuration.

use anyhow::{Context, Result};
use serde_json::{Map, Value};
use sqlx::{FromRow, SqliteConnection};

use super::{
    Db, now_ms,
    users::{self, NewUser, UserRow},
};

pub type Patch = Map<String, Value>;

/// What a stored change applies to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Kind {
    Backend,
    Model,
    OpenRouterAccount,
    McpServer,
    /// A section of global settings, such as `routing`.
    Settings,
}

impl Kind {
    const fn as_str(self) -> &'static str {
        match self {
            Self::Backend => "backend",
            Self::Model => "model",
            Self::OpenRouterAccount => "openrouter_account",
            Self::McpServer => "mcp_server",
            Self::Settings => "settings",
        }
    }
}

/// A change of one entity.
#[derive(Debug, Clone, Default, PartialEq, Eq, FromRow)]
pub struct Override {
    pub kind: String,
    pub id: String,
    /// `db` for an entity that is not in the YAML file, `file` otherwise.
    pub source: String,
    #[sqlx(json)]
    pub patch: Patch,
    pub secret_enc: Option<Vec<u8>>,
    pub deleted: bool,
}

impl Override {
    pub fn new(kind: Kind, id: impl Into<String>, in_file: bool) -> Self {
        Self {
            kind: kind.as_str().to_owned(),
            id: id.into(),
            source: if in_file { "file" } else { "db" }.to_owned(),
            ..Self::default()
        }
    }

    pub fn is(&self, kind: Kind) -> bool {
        self.kind == kind.as_str()
    }

    pub fn is_new_entity(&self) -> bool {
        self.source == "db"
    }
}

/// A client key, or the changes to one from the YAML file.
#[derive(Debug, Clone, Default, PartialEq, Eq, FromRow)]
pub struct ApiKeyRow {
    pub id: String,
    /// Unset when the key is in the YAML file.
    pub key_sha256: Option<String>,
    pub key_prefix: Option<String>,
    #[sqlx(json)]
    pub patch: Patch,
    pub deleted: bool,
    /// The user who issued the key, or whom an admin gave it to.
    pub user_id: Option<i64>,
    /// Read only: saving a row does not change it.
    pub last_used_at: Option<i64>,
}

/// One write to the stored configuration.
#[derive(Debug, Clone)]
pub enum Change {
    Put(Override),
    /// Forget the stored changes, which brings back the YAML values or removes a new entity.
    Reset(Kind, String),
    PutKey(ApiKeyRow),
    AddUser(NewUser),
    PutUser(UserRow),
    /// Also deletes the keys of the user.
    RemoveUser(UserRow),
}

/// Everything stored, at one point in time.
#[derive(Debug, Default)]
pub struct Stored {
    pub version: i64,
    pub overrides: Vec<Override>,
    pub api_keys: Vec<ApiKeyRow>,
    pub users: Vec<UserRow>,
}

impl Stored {
    pub async fn read(db: &mut SqliteConnection) -> Result<Self> {
        Ok(Self {
            // First: a change between the queries then leads to another reload, not to a lost one.
            version: version(db).await?,
            overrides: sqlx::query_as(
                "SELECT kind, id, source, patch, secret_enc, deleted FROM overrides ORDER BY id",
            )
            .fetch_all(&mut *db)
            .await
            .context("reading config overrides")?,
            api_keys: sqlx::query_as(
                "SELECT id, key_sha256, key_prefix, patch, deleted, user_id, last_used_at FROM api_keys ORDER BY id",
            )
            .fetch_all(&mut *db)
            .await
            .context("reading API keys")?,
            users: users::rows(&mut *db).await?,
        })
    }
}

async fn version(db: &mut SqliteConnection) -> Result<i64> {
    sqlx::query_scalar("SELECT version FROM config_version")
        .fetch_one(db)
        .await
        .context("reading the config version")
}

impl Change {
    pub async fn apply(&self, db: &mut SqliteConnection) -> Result<()> {
        match self {
            Self::Put(row) => sqlx::query(
                "INSERT INTO overrides (kind, id, source, patch, secret_enc, deleted, updated_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
                 ON CONFLICT (kind, id) DO UPDATE SET
                     source = ?3, patch = ?4, secret_enc = ?5, deleted = ?6, updated_at = ?7",
            )
            .bind(&row.kind)
            .bind(&row.id)
            .bind(&row.source)
            .bind(serde_json::to_string(&row.patch)?)
            .bind(&row.secret_enc)
            .bind(row.deleted)
            .bind(now_ms())
            .execute(db),
            Self::Reset(kind, id) => sqlx::query("DELETE FROM overrides WHERE kind = ? AND id = ?")
                .bind(kind.as_str())
                .bind(id)
                .execute(db),
            Self::PutKey(row) => sqlx::query(
                "INSERT INTO api_keys (id, key_sha256, key_prefix, patch, deleted, created_at, user_id)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
                 ON CONFLICT (id) DO UPDATE SET
                     key_sha256 = ?2, key_prefix = ?3, patch = ?4, deleted = ?5, user_id = ?7",
            )
            .bind(&row.id)
            .bind(&row.key_sha256)
            .bind(&row.key_prefix)
            .bind(serde_json::to_string(&row.patch)?)
            .bind(row.deleted)
            .bind(now_ms())
            .bind(row.user_id)
            .execute(db),
            Self::AddUser(user) => return users::add(db, user).await,
            Self::PutUser(user) => return users::put(db, user).await,
            Self::RemoveUser(user) => return users::remove(db, user).await,
        }
        .await
        .context("saving the config")?;
        Ok(())
    }
}

impl Db {
    pub async fn touch_api_key(&self, id: &str) -> Result<()> {
        sqlx::query(
            "INSERT INTO api_keys (id, created_at, last_used_at) VALUES (?1, ?2, ?2)
             ON CONFLICT (id) DO UPDATE SET last_used_at = ?2",
        )
        .bind(id)
        .bind(now_ms())
        .execute(&self.pool)
        .await
        .context("saving the last use of an API key")?;
        Ok(())
    }

    pub async fn config_version(&self) -> Result<i64> {
        version(&mut *self.pool.acquire().await?).await
    }
}
