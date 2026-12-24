//! Durable state for gateway-emulated Responses and Conversations.
//!
//! Every row is namespaced by `api_key_id`. Response item positions describe the
//! input/output layout; conversation item positions are allocated by the database
//! while holding its write lock.

use anyhow::{Context, Result, bail};
use rand::{RngExt, distr::Alphanumeric};
use serde_json::{Map, Value};
use sqlx::FromRow;

use super::{Db, ResponseHistoryConflict, now_ms, retention_cutoff, retention_expiry};

/// A response and the state needed to continue or retrieve it.
#[derive(Debug, Clone, PartialEq, Eq, FromRow)]
pub struct ResponseState {
    pub api_key_id: String,
    pub id: String,
    pub parent_response_id: Option<String>,
    pub conversation_id: Option<String>,
    pub backend_id: Option<String>,
    pub backend_base_url: Option<String>,
    pub requested_model: String,
    pub upstream_model: Option<String>,
    #[sqlx(json)]
    pub original_request: Value,
    #[sqlx(json)]
    pub upstream_input: Value,
    /// The latest response body, or `None` while no body has been saved.
    /// SQL `NULL` and a JSON `null` body are deliberately different: JSON null
    /// bodies are rejected when written.
    #[sqlx(json)]
    pub response: Option<Value>,
    pub status: String,
    pub created_at: i64,
    pub updated_at: i64,
    pub expires_at: Option<i64>,
}

/// `SQLx`'s JSON decoder does not treat SQL NULL as an absent JSON value. Keep the
/// nullable text representation at the row boundary and decode it explicitly.
#[derive(FromRow)]
struct ResponseRow {
    api_key_id: String,
    id: String,
    parent_response_id: Option<String>,
    conversation_id: Option<String>,
    backend_id: Option<String>,
    backend_base_url: Option<String>,
    requested_model: String,
    upstream_model: Option<String>,
    #[sqlx(json)]
    original_request: Value,
    #[sqlx(json)]
    upstream_input: Value,
    response: Option<String>,
    status: String,
    created_at: i64,
    updated_at: i64,
    expires_at: Option<i64>,
}

/// Expected relationships for an active response update. `None` values are SQL
/// `NULL` predicates, not a request to disable the attachment check.
#[derive(Clone, Copy)]
struct ResponseAttachment<'a> {
    parent_response_id: Option<&'a str>,
    conversation_id: Option<&'a str>,
}

/// Whether a conversation has an active response directly attached to it or
/// attached through one of its parent responses. The expiry predicate is kept
/// identical to conversation deletion: a legacy expired row does not block a
/// management mutation, while every live active row does.
async fn active_response_for_conversation<'e, E>(
    executor: E,
    api_key_id: &str,
    conversation_id: &str,
    timestamp: i64,
) -> Result<bool>
where
    E: sqlx::Executor<'e, Database = sqlx::Sqlite>,
{
    let active = sqlx::query_scalar::<_, i64>(
        "SELECT 1 FROM response_state AS response
         WHERE response.api_key_id = ?1
           AND response.status IN ('pending', 'queued', 'in_progress')
           AND (response.expires_at IS NULL OR response.expires_at > ?3)
           AND (
               response.conversation_id = ?2
               OR response.parent_response_id IN (
                   SELECT parent.id FROM response_state AS parent
                   WHERE parent.api_key_id = ?1 AND parent.conversation_id = ?2
               )
           )
         LIMIT 1",
    )
    .bind(api_key_id)
    .bind(conversation_id)
    .bind(timestamp)
    .fetch_optional(executor)
    .await
    .context("checking active responses for a conversation")?;
    Ok(active.is_some())
}

/// Detects history that must not authorize a continuation. Expired rows need a
/// newer completed, bodied, pinned, unexpired successor. A parentless non-root
/// row is also unsafe when an earlier completed, bodied response should have
/// been attached as its parent; without such an earlier response, a failed
/// parentless attempt must not block a later retry. Completed rows with a body
/// and backend pin are themselves usable and are therefore exempt.
async fn continuation_history_conflict<'e, E>(
    executor: E,
    api_key_id: &str,
    conversation_id: &str,
    timestamp: i64,
) -> Result<bool>
where
    E: sqlx::Executor<'e, Database = sqlx::Sqlite>,
{
    let conflict = sqlx::query_scalar::<_, i64>(
        "SELECT 1 FROM response_state AS response
         WHERE response.api_key_id = ?1
           AND response.conversation_id = ?2
           AND (
               (
                   response.expires_at IS NOT NULL
                   AND response.expires_at <= ?3
                   AND NOT EXISTS (
                       SELECT 1 FROM response_state AS successor
                       WHERE successor.api_key_id = response.api_key_id
                         AND successor.conversation_id = response.conversation_id
                         AND successor.sequence > response.sequence
                         AND successor.status = 'completed'
                         AND successor.response_json IS NOT NULL
                         AND successor.backend_id IS NOT NULL
                         AND (successor.expires_at IS NULL OR successor.expires_at > ?3)
                   )
               )
               OR (
                   response.parent_response_id IS NULL
                   AND response.sequence > 1
                   AND (
                       response.status <> 'completed'
                       OR response.response_json IS NULL
                       OR response.backend_id IS NULL
                   )
                   AND EXISTS (
                       SELECT 1 FROM response_state AS earlier
                       WHERE earlier.api_key_id = response.api_key_id
                         AND earlier.conversation_id = response.conversation_id
                         AND earlier.sequence < response.sequence
                         AND earlier.status = 'completed'
                         AND earlier.response_json IS NOT NULL
                   )
                   AND NOT EXISTS (
                       SELECT 1 FROM response_state AS successor
                       WHERE successor.api_key_id = response.api_key_id
                         AND successor.conversation_id = response.conversation_id
                         AND successor.sequence > response.sequence
                         AND successor.status = 'completed'
                         AND successor.response_json IS NOT NULL
                         AND successor.backend_id IS NOT NULL
                         AND (successor.expires_at IS NULL OR successor.expires_at > ?3)
                   )
               )
           )
         LIMIT 1",
    )
    .bind(api_key_id)
    .bind(conversation_id)
    .bind(timestamp)
    .fetch_optional(executor)
    .await
    .context("checking whether stored response history is safe to continue")?;
    Ok(conflict.is_some())
}

impl TryFrom<ResponseRow> for ResponseState {
    type Error = anyhow::Error;

    fn try_from(row: ResponseRow) -> Result<Self> {
        let response = row
            .response
            .as_deref()
            .map(serde_json::from_str)
            .transpose()
            .context("decoding a stored response body")?;
        Ok(Self {
            api_key_id: row.api_key_id,
            id: row.id,
            parent_response_id: row.parent_response_id,
            conversation_id: row.conversation_id,
            backend_id: row.backend_id,
            backend_base_url: row.backend_base_url,
            requested_model: row.requested_model,
            upstream_model: row.upstream_model,
            original_request: row.original_request,
            upstream_input: row.upstream_input,
            response,
            status: row.status,
            created_at: row.created_at,
            updated_at: row.updated_at,
            expires_at: row.expires_at,
        })
    }
}

/// A response to insert. Creation and update times are assigned by the database.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewResponse {
    pub api_key_id: String,
    pub id: String,
    pub parent_response_id: Option<String>,
    pub conversation_id: Option<String>,
    pub backend_id: Option<String>,
    pub backend_base_url: Option<String>,
    pub requested_model: String,
    pub upstream_model: Option<String>,
    pub original_request: Value,
    pub upstream_input: Value,
    pub response: Option<Value>,
    pub status: String,
    pub expires_at: Option<i64>,
}

impl NewResponse {
    /// Starts a response with no optional relationships or saved response body.
    pub fn new(
        api_key_id: impl Into<String>,
        id: impl Into<String>,
        requested_model: impl Into<String>,
        original_request: Value,
        upstream_input: Value,
    ) -> Self {
        Self {
            api_key_id: api_key_id.into(),
            id: id.into(),
            parent_response_id: None,
            conversation_id: None,
            backend_id: None,
            backend_base_url: None,
            requested_model: requested_model.into(),
            upstream_model: None,
            original_request,
            upstream_input,
            response: None,
            status: "pending".to_owned(),
            expires_at: None,
        }
    }
}

/// One item in a response, in client-visible order.
#[derive(Debug, Clone, PartialEq, Eq, FromRow)]
pub struct ResponseItem {
    pub api_key_id: String,
    pub response_id: String,
    pub position: i64,
    #[sqlx(json)]
    pub item: Value,
}

/// A response item to insert.
#[allow(dead_code)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewResponseItem {
    pub api_key_id: String,
    pub response_id: String,
    pub position: i64,
    pub item: Value,
}

#[allow(dead_code)]
impl NewResponseItem {
    pub fn new(
        api_key_id: impl Into<String>,
        response_id: impl Into<String>,
        position: i64,
        item: Value,
    ) -> Self {
        Self {
            api_key_id: api_key_id.into(),
            response_id: response_id.into(),
            position,
            item,
        }
    }
}

/// A conversation and its metadata.
#[derive(Debug, Clone, PartialEq, Eq, FromRow)]
pub struct ConversationState {
    pub api_key_id: String,
    pub id: String,
    #[sqlx(json)]
    pub metadata: Value,
    pub created_at: i64,
    pub updated_at: i64,
    pub expires_at: Option<i64>,
    /// Incremented whenever an item is appended or removed.
    pub version: i64,
    /// Random identity of this conversation instance. Unlike `version`, this is
    /// not reset when a deleted conversation ID is recreated.
    pub generation: String,
}

/// A conversation to insert. Creation and update times are assigned by the database.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewConversation {
    pub api_key_id: String,
    pub id: String,
    pub metadata: Value,
    pub expires_at: Option<i64>,
    pub generation: String,
}

impl NewConversation {
    pub fn new(api_key_id: impl Into<String>, id: impl Into<String>) -> Self {
        let generation = rand::rng()
            .sample_iter(Alphanumeric)
            .take(32)
            .map(char::from)
            .collect();
        Self {
            api_key_id: api_key_id.into(),
            id: id.into(),
            metadata: Value::Object(Map::default()),
            expires_at: None,
            generation,
        }
    }
}

/// One item in a conversation.
#[derive(Debug, Clone, PartialEq, Eq, FromRow)]
pub struct ConversationItem {
    pub api_key_id: String,
    pub conversation_id: String,
    pub position: i64,
    pub item_id: String,
    #[sqlx(json)]
    pub item: Value,
    /// The response that produced this item, if it is still stored.
    pub response_id: Option<String>,
}

/// One consistent view of a conversation and its continuation tip.
///
/// The reads which build this value share a SQLite read transaction. In
/// particular, a delete/recreate cannot put an old item list beside a new
/// generation's response and backend pin.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConversationSnapshot {
    pub conversation: ConversationState,
    pub items: Vec<ConversationItem>,
    pub latest: Option<ResponseState>,
}

/// The parent and conversation state needed to prepare one continuation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ContinuationSnapshot {
    pub parent: Option<ResponseState>,
    pub conversation: Option<ConversationSnapshot>,
}

/// A conversation item to insert.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewConversationItem {
    pub api_key_id: String,
    pub conversation_id: String,
    /// Legacy caller-supplied value, ignored by every append API.
    pub position: i64,
    pub item_id: String,
    pub item: Value,
    pub response_id: Option<String>,
}

impl NewConversationItem {
    /// Legacy constructor. The position is retained for source compatibility but
    /// is never used; use `new_append` for new callers.
    #[allow(dead_code)]
    pub fn new(
        api_key_id: impl Into<String>,
        conversation_id: impl Into<String>,
        position: i64,
        item_id: impl Into<String>,
        item: Value,
    ) -> Self {
        Self {
            api_key_id: api_key_id.into(),
            conversation_id: conversation_id.into(),
            position,
            item_id: item_id.into(),
            item,
            response_id: None,
        }
    }

    /// Creates an item without a caller-visible position. The database allocates
    /// the actual position while holding the write transaction.
    pub fn new_append(
        api_key_id: impl Into<String>,
        conversation_id: impl Into<String>,
        item_id: impl Into<String>,
        item: Value,
    ) -> Self {
        Self {
            api_key_id: api_key_id.into(),
            conversation_id: conversation_id.into(),
            position: 0,
            item_id: item_id.into(),
            item,
            response_id: None,
        }
    }
}

fn encode_json(value: &Value) -> Result<String> {
    serde_json::to_string(value).context("encoding JSON for SQLite")
}

fn encode_response(value: &Value) -> Result<String> {
    if value.is_null() {
        bail!("a JSON null response body is not supported; use SQL NULL for no body");
    }
    encode_json(value)
}

async fn load_response_with<'e, E>(
    executor: E,
    api_key_id: &str,
    id: &str,
    timestamp: i64,
) -> Result<Option<ResponseState>>
where
    E: sqlx::Executor<'e, Database = sqlx::Sqlite>,
{
    let row = sqlx::query_as::<_, ResponseRow>(
        "SELECT api_key_id, id, parent_response_id, conversation_id, backend_id,
                backend_base_url, requested_model, upstream_model,
                original_request_json AS original_request,
                upstream_input_json AS upstream_input,
                response_json AS response,
                status, created_at, updated_at, expires_at
         FROM response_state
         WHERE api_key_id = ?1 AND id = ?2
           AND (expires_at IS NULL OR expires_at > ?3)",
    )
    .bind(api_key_id)
    .bind(id)
    .bind(timestamp)
    .fetch_optional(executor)
    .await
    .context("loading a response")?;
    row.map(ResponseState::try_from).transpose()
}

async fn load_latest_response_with<'e, E>(
    executor: E,
    api_key_id: &str,
    conversation_id: &str,
    timestamp: i64,
) -> Result<Option<ResponseState>>
where
    E: sqlx::Executor<'e, Database = sqlx::Sqlite>,
{
    let row = sqlx::query_as::<_, ResponseRow>(
        "SELECT api_key_id, id, parent_response_id, conversation_id, backend_id,
                backend_base_url, requested_model, upstream_model,
                original_request_json AS original_request,
                upstream_input_json AS upstream_input,
                response_json AS response,
                status, created_at, updated_at, expires_at
         FROM response_state
         WHERE api_key_id = ?1 AND conversation_id = ?2
           AND (expires_at IS NULL OR expires_at > ?3)
           AND (
               status IN ('pending', 'queued', 'in_progress')
               OR (status = 'completed' AND response_json IS NOT NULL)
           )
         ORDER BY CASE
                      WHEN status IN ('pending', 'queued', 'in_progress') THEN 0
                      ELSE 1
                  END,
                  sequence DESC, created_at DESC, updated_at DESC, id DESC
         LIMIT 1",
    )
    .bind(api_key_id)
    .bind(conversation_id)
    .bind(timestamp)
    .fetch_optional(executor)
    .await
    .context("loading the latest conversation response")?;
    row.map(ResponseState::try_from).transpose()
}

async fn load_conversation_with<'e, E>(
    executor: E,
    api_key_id: &str,
    id: &str,
    timestamp: i64,
) -> Result<Option<ConversationState>>
where
    E: sqlx::Executor<'e, Database = sqlx::Sqlite>,
{
    sqlx::query_as::<_, ConversationState>(
        "SELECT api_key_id, id, metadata_json AS metadata,
                created_at, updated_at, expires_at, version, generation
         FROM conversation_state
         WHERE api_key_id = ?1 AND id = ?2
           AND (expires_at IS NULL OR expires_at > ?3)",
    )
    .bind(api_key_id)
    .bind(id)
    .bind(timestamp)
    .fetch_optional(executor)
    .await
    .context("loading a conversation")
}

async fn list_conversation_items_with<'e, E>(
    executor: E,
    api_key_id: &str,
    conversation_id: &str,
    timestamp: i64,
) -> Result<Vec<ConversationItem>>
where
    E: sqlx::Executor<'e, Database = sqlx::Sqlite>,
{
    sqlx::query_as::<_, ConversationItem>(
        "SELECT api_key_id, conversation_id, position, item_id, item_json AS item, response_id
         FROM conversation_item
         WHERE api_key_id = ?1 AND conversation_id = ?2
           AND EXISTS (
               SELECT 1 FROM conversation_state AS conversation
               WHERE conversation.api_key_id = conversation_item.api_key_id
                 AND conversation.id = conversation_item.conversation_id
                 AND (conversation.expires_at IS NULL OR conversation.expires_at > ?3)
           )
         ORDER BY position",
    )
    .bind(api_key_id)
    .bind(conversation_id)
    .bind(timestamp)
    .fetch_all(executor)
    .await
    .context("listing conversation items")
}

async fn load_conversation_snapshot_with(
    executor: &mut sqlx::Transaction<'static, sqlx::Sqlite>,
    api_key_id: &str,
    conversation_id: &str,
    timestamp: i64,
) -> Result<Option<ConversationSnapshot>> {
    // The first read establishes the transaction's snapshot. All subsequent
    // reads use that same snapshot, including when another connection commits
    // a delete/recreate in WAL mode while this transaction is open.
    let Some(conversation) =
        load_conversation_with(&mut **executor, api_key_id, conversation_id, timestamp).await?
    else {
        return Ok(None);
    };
    // `executor` is a mutable reference, so reborrow it for each read rather
    // than moving it into the first query.
    let items =
        list_conversation_items_with(&mut **executor, api_key_id, conversation_id, timestamp)
            .await?;
    let latest =
        load_latest_response_with(&mut **executor, api_key_id, conversation_id, timestamp).await?;
    Ok(Some(ConversationSnapshot {
        conversation,
        items,
        latest,
    }))
}

async fn load_continuation_snapshot_with(
    tx: &mut sqlx::Transaction<'static, sqlx::Sqlite>,
    api_key_id: &str,
    previous_response_id: Option<&str>,
    conversation_id: Option<&str>,
    timestamp: i64,
) -> Result<ContinuationSnapshot> {
    let parent = if let Some(id) = previous_response_id {
        load_response_with(&mut **tx, api_key_id, id, timestamp).await?
    } else {
        None
    };
    let conversation_id = conversation_id.map(str::to_owned).or_else(|| {
        parent
            .as_ref()
            .and_then(|parent| parent.conversation_id.clone())
    });
    if let Some(conversation_id) = conversation_id.as_deref()
        && continuation_history_conflict(&mut **tx, api_key_id, conversation_id, timestamp).await?
    {
        return Err(anyhow::Error::new(ResponseHistoryConflict));
    }
    let conversation = if let Some(conversation_id) = conversation_id {
        load_conversation_snapshot_with(tx, api_key_id, &conversation_id, timestamp).await?
    } else {
        None
    };
    Ok(ContinuationSnapshot {
        parent,
        conversation,
    })
}

/// Number of rows removed by an atomic expiry sweep.
#[allow(dead_code)]
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct Pruned {
    pub responses: u64,
    pub conversations: u64,
}

impl Db {
    /// Inserts a response. The composite key allows the same ID for different API keys.
    pub async fn insert_response(&self, row: &NewResponse) -> Result<()> {
        let original_request = encode_json(&row.original_request)?;
        let upstream_input = encode_json(&row.upstream_input)?;
        let response = row.response.as_ref().map(encode_response).transpose()?;
        let timestamp = now_ms();
        sqlx::query(
            "INSERT INTO response_state
                 (api_key_id, id, parent_response_id, conversation_id, backend_id,
                  backend_base_url, requested_model, upstream_model, original_request_json,
                  upstream_input_json, response_json, status, created_at, updated_at, expires_at,
                  sequence)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?13, ?14,
                     COALESCE((SELECT MAX(existing.sequence)
                               FROM response_state AS existing
                               WHERE existing.api_key_id = ?1
                                 AND existing.conversation_id IS ?4), 0) + 1)",
        )
        .bind(&row.api_key_id)
        .bind(&row.id)
        .bind(&row.parent_response_id)
        .bind(&row.conversation_id)
        .bind(&row.backend_id)
        .bind(&row.backend_base_url)
        .bind(&row.requested_model)
        .bind(&row.upstream_model)
        .bind(original_request)
        .bind(upstream_input)
        .bind(response)
        .bind(&row.status)
        .bind(timestamp)
        .bind(row.expires_at)
        .execute(&self.pool)
        .await
        .context("inserting a response")?;
        Ok(())
    }

    /// Inserts a response while atomically fencing a conversation continuation.
    ///
    /// The `INSERT ... SELECT` statement checks for an active row and the captured
    /// conversation revision in the same SQLite write statement. Competing gateway
    /// processes therefore cannot both pass the check and start generation. A
    /// false result means the reservation was rejected, not that an insert failed.
    #[allow(clippy::too_many_lines)]
    pub async fn insert_response_reserved(
        &self,
        row: &NewResponse,
        expected_conversation_version: Option<i64>,
        expected_conversation_generation: Option<&str>,
    ) -> Result<bool> {
        if row.conversation_id.is_some()
            && (expected_conversation_version.is_none()
                || expected_conversation_generation.is_none())
        {
            bail!("a conversation reservation requires its captured version and generation");
        }
        if row.conversation_id.is_none()
            && (expected_conversation_version.is_some()
                || expected_conversation_generation.is_some())
        {
            bail!("a response without a conversation cannot have a conversation revision");
        }
        if row.parent_response_id.is_none() && row.conversation_id.is_none() {
            self.insert_response(row).await?;
            return Ok(true);
        }
        let original_request = encode_json(&row.original_request)?;
        let upstream_input = encode_json(&row.upstream_input)?;
        let response = row.response.as_ref().map(encode_response).transpose()?;
        let timestamp = now_ms();
        let mut tx = self.begin_write().await?;
        if let Some(conversation_id) = row.conversation_id.as_deref()
            && continuation_history_conflict(&mut *tx, &row.api_key_id, conversation_id, timestamp)
                .await?
        {
            tx.rollback()
                .await
                .context("rolling back a reservation with unsafe response history")?;
            return Ok(false);
        }
        let inserted = sqlx::query(
            "INSERT INTO response_state
                 (api_key_id, id, parent_response_id, conversation_id, backend_id,
                  backend_base_url, requested_model, upstream_model, original_request_json,
                  upstream_input_json, response_json, status, created_at, updated_at, expires_at,
                  sequence)
             SELECT ?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?13, ?14,
                    COALESCE((SELECT MAX(existing.sequence)
                              FROM response_state AS existing
                              WHERE existing.api_key_id = ?1
                                AND existing.conversation_id IS ?4), 0) + 1
             WHERE NOT EXISTS (
                 SELECT 1 FROM response_state AS active
                 WHERE active.api_key_id = ?1
                   AND active.status IN ('pending', 'queued', 'in_progress')
                   AND (active.expires_at IS NULL OR active.expires_at > ?13)
                   AND (
                       (?4 IS NOT NULL AND active.conversation_id = ?4)
                       OR (?4 IS NULL AND ?3 IS NOT NULL
                           AND active.parent_response_id = ?3
                           AND active.conversation_id IS NULL)
                   )
             )
             AND (
                 ?3 IS NULL OR EXISTS (
                     SELECT 1 FROM response_state AS parent
                     WHERE parent.api_key_id = ?1
                       AND parent.id = ?3
                       AND parent.conversation_id IS ?4
                       AND parent.status = 'completed'
                       AND parent.response_json IS NOT NULL
                       AND (parent.expires_at IS NULL OR parent.expires_at > ?13)
                 )
             )
             AND (
                 ?4 IS NULL OR EXISTS (
                     SELECT 1 FROM conversation_state AS conversation
                     WHERE conversation.api_key_id = ?1
                       AND conversation.id = ?4
                       AND conversation.version = ?15
                       AND conversation.generation = ?16
                       AND (conversation.expires_at IS NULL OR conversation.expires_at > ?13)
                 )
             )",
        )
        .bind(&row.api_key_id)
        .bind(&row.id)
        .bind(&row.parent_response_id)
        .bind(&row.conversation_id)
        .bind(&row.backend_id)
        .bind(&row.backend_base_url)
        .bind(&row.requested_model)
        .bind(&row.upstream_model)
        .bind(original_request)
        .bind(upstream_input)
        .bind(response)
        .bind(&row.status)
        .bind(timestamp)
        .bind(row.expires_at)
        .bind(expected_conversation_version)
        .bind(expected_conversation_generation)
        .execute(&mut *tx)
        .await
        .context("reserving a response")?;
        if inserted.rows_affected() == 1 {
            tx.commit()
                .await
                .context("committing a response reservation")?;
            Ok(true)
        } else {
            tx.rollback()
                .await
                .context("rolling back a rejected response reservation")?;
            Ok(false)
        }
    }

    /// Loads an unexpired response only when both its API key and ID match.
    pub async fn load_response(&self, api_key_id: &str, id: &str) -> Result<Option<ResponseState>> {
        load_response_with(&self.pool, api_key_id, id, now_ms()).await
    }

    /// Loads the newest unexpired continuation tip in a conversation.
    ///
    /// Active rows are returned even without a body so a concurrent continuation
    /// is rejected rather than silently skipped. Only completed rows with a saved
    /// body are usable completed tips; failed, cancelled, incomplete, recovered,
    /// and body-less terminal rows do not permanently hide an older success.
    /// Unsuccessful rows remain retrievable by ID and are not deleted here.
    #[allow(dead_code)]
    pub async fn load_latest_response(
        &self,
        api_key_id: &str,
        conversation_id: &str,
    ) -> Result<Option<ResponseState>> {
        load_latest_response_with(&self.pool, api_key_id, conversation_id, now_ms()).await
    }

    /// Loads all state needed for a continuation in one owner-scoped read
    /// transaction. Exactly one selector must be supplied. If a parent is
    /// requested, its conversation snapshot is read from that same transaction
    /// as the parent itself.
    pub async fn load_continuation_snapshot(
        &self,
        api_key_id: &str,
        previous_response_id: Option<&str>,
        conversation_id: Option<&str>,
    ) -> Result<ContinuationSnapshot> {
        if previous_response_id.is_some() == conversation_id.is_some() {
            bail!("a continuation snapshot requires exactly one conversation selector");
        }
        let timestamp = now_ms();
        let mut tx = self
            .pool
            .begin()
            .await
            .context("starting a continuation snapshot read")?;
        let snapshot = load_continuation_snapshot_with(
            &mut tx,
            api_key_id,
            previous_response_id,
            conversation_id,
            timestamp,
        )
        .await?;
        tx.commit()
            .await
            .context("committing a continuation snapshot read")?;
        Ok(snapshot)
    }

    /// Saves the status and latest response body, returning whether the row existed.
    /// Passing `None` clears the saved body.
    #[allow(dead_code)]
    pub async fn update_response(
        &self,
        api_key_id: &str,
        id: &str,
        status: &str,
        response: Option<Value>,
        responses_days: u32,
    ) -> Result<bool> {
        let response = response.as_ref().map(encode_response).transpose()?;
        let timestamp = now_ms();
        let expires_at = retention_expiry(timestamp, responses_days);
        let updated = sqlx::query(
            "UPDATE response_state
             SET status = ?3, response_json = ?4, updated_at = ?5,
                 expires_at = CASE
                     WHEN ?3 IN ('completed', 'failed', 'incomplete', 'cancelled') THEN ?6
                     WHEN ?3 IN ('pending', 'queued', 'in_progress') THEN NULL
                     ELSE expires_at
                 END
             WHERE api_key_id = ?1 AND id = ?2
               AND (expires_at IS NULL OR expires_at > ?5)",
        )
        .bind(api_key_id)
        .bind(id)
        .bind(status)
        .bind(response)
        .bind(timestamp)
        .bind(expires_at)
        .execute(&self.pool)
        .await
        .context("updating a response")?;
        Ok(updated.rows_affected() == 1)
    }

    /// Updates the routing and pending status of an active background row only
    /// while its expected parent and conversation attachments still match `row`.
    /// The saved snapshot is deliberately left untouched until the terminal save.
    /// A delete or unlink race returns `false` and cannot write routing or status
    /// from a stale snapshot. Returns false if the row was deleted or terminal.
    pub async fn update_pending_response_for(&self, row: &NewResponse) -> Result<bool> {
        let original_request = encode_json(&row.original_request)?;
        let upstream_input = encode_json(&row.upstream_input)?;
        let timestamp = now_ms();
        let updated = sqlx::query(
            "UPDATE response_state
             SET parent_response_id = ?3, conversation_id = ?4, backend_id = ?5,
                 backend_base_url = ?6, requested_model = ?7, upstream_model = ?8,
                 original_request_json = ?9, upstream_input_json = ?10, status = ?11,
                 updated_at = ?12,
                 expires_at = CASE
                     WHEN ?11 IN ('pending', 'queued', 'in_progress') THEN NULL
                     ELSE expires_at
                 END
             WHERE api_key_id = ?1 AND id = ?2
               AND status IN ('pending', 'queued', 'in_progress')
               AND (expires_at IS NULL OR expires_at > ?12)
               AND parent_response_id IS ?13
               AND conversation_id IS ?14",
        )
        .bind(&row.api_key_id)
        .bind(&row.id)
        .bind(&row.parent_response_id)
        .bind(&row.conversation_id)
        .bind(&row.backend_id)
        .bind(&row.backend_base_url)
        .bind(&row.requested_model)
        .bind(&row.upstream_model)
        .bind(original_request)
        .bind(upstream_input)
        .bind(&row.status)
        .bind(timestamp)
        .bind(&row.parent_response_id)
        .bind(&row.conversation_id)
        .execute(&self.pool)
        .await
        .context("updating a pending response")?;
        Ok(updated.rows_affected() == 1)
    }

    /// Saves a terminal state only while the response is active and still attached
    /// to the expected parent and conversation. `false` means the row was deleted,
    /// unlinked, expired, or no longer active; no stale snapshot is written.
    #[allow(clippy::too_many_arguments)]
    pub async fn update_active_response_for(
        &self,
        api_key_id: &str,
        id: &str,
        expected_parent_response_id: Option<&str>,
        expected_conversation_id: Option<&str>,
        status: &str,
        response: Option<Value>,
        responses_days: u32,
    ) -> Result<bool> {
        let attachment = ResponseAttachment {
            parent_response_id: expected_parent_response_id,
            conversation_id: expected_conversation_id,
        };
        self.update_active_response_inner(
            api_key_id,
            id,
            status,
            response,
            Some(attachment),
            responses_days,
        )
        .await
    }

    async fn update_active_response_inner(
        &self,
        api_key_id: &str,
        id: &str,
        status: &str,
        response: Option<Value>,
        attachment: Option<ResponseAttachment<'_>>,
        responses_days: u32,
    ) -> Result<bool> {
        let response = response.as_ref().map(encode_response).transpose()?;
        let timestamp = now_ms();
        let expires_at = retention_expiry(timestamp, responses_days);
        let check_attachment = attachment.is_some();
        let (expected_parent, expected_conversation) = attachment
            .map_or((None, None), |attachment| {
                (attachment.parent_response_id, attachment.conversation_id)
            });
        let updated = sqlx::query(
            "UPDATE response_state
             SET status = ?3, response_json = ?4, updated_at = ?5,
                 expires_at = CASE
                     WHEN ?3 IN ('completed', 'failed', 'incomplete', 'cancelled') THEN ?9
                     WHEN ?3 IN ('pending', 'queued', 'in_progress') THEN NULL
                     ELSE expires_at
                 END
             WHERE api_key_id = ?1 AND id = ?2
               AND status IN ('pending', 'queued', 'in_progress')
               AND (expires_at IS NULL OR expires_at > ?5)
               AND (?6 = 0 OR (parent_response_id IS ?7 AND conversation_id IS ?8))",
        )
        .bind(api_key_id)
        .bind(id)
        .bind(status)
        .bind(response)
        .bind(timestamp)
        .bind(check_attachment)
        .bind(expected_parent)
        .bind(expected_conversation)
        .bind(expires_at)
        .execute(&self.pool)
        .await
        .context("updating an active response")?;
        Ok(updated.rows_affected() == 1)
    }

    /// Atomically completes a response and appends all of its items.
    ///
    /// Positions are allocated here, never supplied by the caller. Every terminal
    /// response advances the conversation revision, including an empty batch. If
    /// the expected version, generation, or relationship does not match, or an
    /// active-only update loses a cancellation race, `false` is returned and every
    /// write rolls back.
    #[allow(clippy::too_many_lines)]
    #[allow(clippy::too_many_arguments)]
    pub async fn save_response_batch(
        &self,
        row: &NewResponse,
        response_items: &[Value],
        conversation_items: &[NewConversationItem],
        expected_conversation_version: Option<i64>,
        expected_conversation_generation: Option<&str>,
        active_only: bool,
        responses_days: u32,
    ) -> Result<bool> {
        if row.conversation_id.is_none() && !conversation_items.is_empty() {
            bail!("conversation items require a response conversation");
        }
        if row.conversation_id.is_some()
            && (expected_conversation_version.is_none()
                || expected_conversation_generation.is_none())
        {
            bail!("a conversation batch requires its captured version and generation");
        }
        if row.conversation_id.is_none()
            && (expected_conversation_version.is_some()
                || expected_conversation_generation.is_some())
        {
            bail!("a response without a conversation cannot have a conversation revision");
        }
        for item in conversation_items {
            if item.api_key_id != row.api_key_id
                || Some(item.conversation_id.as_str()) != row.conversation_id.as_deref()
                || item.response_id.as_deref() != Some(row.id.as_str())
            {
                bail!("conversation item does not belong to the response batch");
            }
        }

        let response = row.response.as_ref().map(encode_response).transpose()?;
        let response_item_json = response_items
            .iter()
            .map(encode_json)
            .collect::<Result<Vec<_>>>()?;
        let conversation_item_json = conversation_items
            .iter()
            .map(|item| encode_json(&item.item))
            .collect::<Result<Vec<_>>>()?;
        let timestamp = now_ms();
        let expires_at = retention_expiry(timestamp, responses_days);
        let mut tx = self.begin_write().await?;

        // Delete triggers may unlink a response while its upstream request is
        // in flight. These IS predicates make that race a clean rollback rather
        // than a terminal write to a row with a different relationship.
        let updated = sqlx::query(
            "UPDATE response_state
             SET status = ?3, response_json = ?4, updated_at = ?5,
                 expires_at = CASE
                     WHEN ?3 IN ('completed', 'failed', 'incomplete', 'cancelled') THEN ?9
                     WHEN ?3 IN ('pending', 'queued', 'in_progress') THEN NULL
                     ELSE expires_at
                 END
             WHERE api_key_id = ?1 AND id = ?2
               AND (expires_at IS NULL OR expires_at > ?5)
               AND parent_response_id IS ?6
               AND conversation_id IS ?7
               AND (?8 = 0 OR status IN ('pending', 'queued', 'in_progress'))",
        )
        .bind(&row.api_key_id)
        .bind(&row.id)
        .bind(&row.status)
        .bind(response)
        .bind(timestamp)
        .bind(&row.parent_response_id)
        .bind(&row.conversation_id)
        .bind(active_only)
        .bind(expires_at)
        .execute(&mut *tx)
        .await
        .context("updating a response in a batch")?;
        if updated.rows_affected() != 1 {
            tx.rollback()
                .await
                .context("rolling back a response batch")?;
            return Ok(false);
        }

        if let Some(conversation_id) = row.conversation_id.as_deref() {
            let (version, generation) = sqlx::query_as::<_, (i64, String)>(
                "SELECT version, generation FROM conversation_state
                 WHERE api_key_id = ?1 AND id = ?2
                   AND (expires_at IS NULL OR expires_at > ?3)",
            )
            .bind(&row.api_key_id)
            .bind(conversation_id)
            .bind(timestamp)
            .fetch_optional(&mut *tx)
            .await
            .context("reading the conversation revision")?
            .ok_or_else(|| anyhow::anyhow!("conversation is missing or expired"))?;
            if expected_conversation_version != Some(version)
                || expected_conversation_generation != Some(generation.as_str())
            {
                tx.rollback()
                    .await
                    .context("rolling back a stale conversation batch")?;
                return Ok(false);
            }

            if !conversation_items.is_empty() {
                let mut position = sqlx::query_scalar::<_, i64>(
                    "SELECT COALESCE(MAX(position), -1) FROM conversation_item
                     WHERE api_key_id = ?1 AND conversation_id = ?2",
                )
                .bind(&row.api_key_id)
                .bind(conversation_id)
                .fetch_one(&mut *tx)
                .await
                .context("allocating conversation item positions")?;
                for (item, item_json) in conversation_items.iter().zip(&conversation_item_json) {
                    position = position
                        .checked_add(1)
                        .ok_or_else(|| anyhow::anyhow!("too many conversation items"))?;
                    sqlx::query(
                        "INSERT INTO conversation_item
                             (api_key_id, conversation_id, position, item_id, item_json, response_id)
                         VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                    )
                    .bind(&item.api_key_id)
                    .bind(&item.conversation_id)
                    .bind(position)
                    .bind(&item.item_id)
                    .bind(item_json)
                    .bind(&item.response_id)
                    .execute(&mut *tx)
                    .await
                    .context("inserting a conversation item in a batch")?;
                }
            }

            // Every terminal response advances the conversation revision, even
            // when it produced no items. Otherwise two continuations can both
            // capture the same version and race to append their histories.
            let touched = sqlx::query(
                "UPDATE conversation_state
                 SET version = version + 1, updated_at = ?3
                 WHERE api_key_id = ?1 AND id = ?2
                   AND (expires_at IS NULL OR expires_at > ?3)",
            )
            .bind(&row.api_key_id)
            .bind(conversation_id)
            .bind(timestamp)
            .execute(&mut *tx)
            .await
            .context("updating the conversation version")?;
            if touched.rows_affected() != 1 {
                bail!("conversation is missing or expired");
            }
        }

        for (index, item_json) in response_item_json.iter().enumerate() {
            let position =
                i64::try_from(index).map_err(|_| anyhow::anyhow!("too many response items"))?;
            sqlx::query(
                "INSERT INTO response_item (api_key_id, response_id, position, item_json)
                 VALUES (?1, ?2, ?3, ?4)",
            )
            .bind(&row.api_key_id)
            .bind(&row.id)
            .bind(position)
            .bind(item_json)
            .execute(&mut *tx)
            .await
            .context("inserting a response item in a batch")?;
        }

        tx.commit().await.context("committing a response batch")?;
        Ok(true)
    }

    /// Deletes a terminal response only when no active child still references it
    /// and a newer, unexpired, completed, bodied, backend-pinned response is
    /// directly attached to it, preserving the conversation history and backend
    /// pin. Standalone responses have no such history requirement. The target
    /// and child checks are one SQLite statement, so reservation or a terminal
    /// child update cannot race between the check and the delete.
    pub async fn delete_response_if_safe(&self, api_key_id: &str, id: &str) -> Result<bool> {
        let deleted = sqlx::query(
            "DELETE FROM response_state
             WHERE api_key_id = ?1 AND id = ?2
               AND status NOT IN ('pending', 'queued', 'in_progress')
               AND NOT EXISTS (
                   SELECT 1 FROM response_state AS child
                   WHERE child.api_key_id = ?1
                     AND child.parent_response_id = ?2
                     AND child.status IN ('pending', 'queued', 'in_progress')
                     AND (child.expires_at IS NULL OR child.expires_at > ?3)
               )
               AND (
                   response_state.conversation_id IS NULL
                   OR EXISTS (
                       SELECT 1 FROM response_state AS newer
                       WHERE newer.api_key_id = ?1
                         AND newer.conversation_id = response_state.conversation_id
                         AND newer.sequence > response_state.sequence
                         AND newer.parent_response_id = ?2
                         AND (newer.expires_at IS NULL OR newer.expires_at > ?3)
                         AND newer.status = 'completed'
                         AND newer.response_json IS NOT NULL
                         AND newer.backend_id IS NOT NULL
                   )
               )",
        )
        .bind(api_key_id)
        .bind(id)
        .bind(now_ms())
        .execute(&self.pool)
        .await
        .context("deleting a terminal response with no active children")?;
        Ok(deleted.rows_affected() == 1)
    }

    /// Removes all expired responses and conversations in one write transaction.
    /// This is an explicit offline maintenance operation: `Db::open` deliberately
    /// does not call it, because a peer may still own an active response row.
    #[allow(dead_code)]
    pub async fn prune_expired(&self, timestamp: i64) -> Result<Pruned> {
        let mut tx = self.begin_write().await?;
        let responses = sqlx::query(
            "DELETE FROM response_state
             WHERE expires_at IS NOT NULL AND expires_at <= ?1",
        )
        .bind(timestamp)
        .execute(&mut *tx)
        .await
        .context("pruning expired responses")?
        .rows_affected();
        let conversations = sqlx::query(
            "DELETE FROM conversation_state
             WHERE expires_at IS NOT NULL AND expires_at <= ?1",
        )
        .bind(timestamp)
        .execute(&mut *tx)
        .await
        .context("pruning expired conversations")?
        .rows_affected();
        tx.commit().await.context("committing an expiry sweep")?;
        Ok(Pruned {
            responses,
            conversations,
        })
    }

    /// Removes expired terminal responses without touching conversations or any
    /// active work. This is the online-safe counterpart to [`Db::prune_expired`].
    /// Legacy terminal rows with no explicit deadline use `updated_at` plus the
    /// configured retention. Conversation-attached rows also need a newer
    /// completed, bodied, backend-pinned response directly attached to them to
    /// preserve history and backend pin; an active successor cannot authorize
    /// destructive pruning.
    /// The target, child, and successor checks share one write transaction, so a
    /// peer cannot change them between the checks and delete.
    pub async fn prune_expired_responses(
        &self,
        timestamp: i64,
        responses_days: u32,
    ) -> Result<u64> {
        let cutoff = retention_cutoff(timestamp, responses_days);
        let mut tx = self.begin_write().await?;
        // Materialize expired legacy deadlines before evaluating the sweep.
        // Until this transaction commits, those rows are still visible through
        // the NULL-expiry read predicates and have not been pruned. Afterwards,
        // reads and the sweep both treat them as expired. Protected final tips
        // remain stored, but continuation snapshots fail closed instead of
        // replaying their hidden history without a parent and backend pin.
        sqlx::query(
            "UPDATE response_state
             SET expires_at = ?1
             WHERE status IN ('completed', 'failed', 'incomplete', 'cancelled')
               AND expires_at IS NULL
               AND updated_at <= ?2",
        )
        .bind(timestamp)
        .bind(cutoff)
        .execute(&mut *tx)
        .await
        .context("materializing expired legacy response deadlines")?;
        let deleted = sqlx::query(
            "DELETE FROM response_state
             WHERE status IN ('completed', 'failed', 'incomplete', 'cancelled')
               AND (
                   (expires_at IS NOT NULL AND expires_at <= ?1)
                   OR (expires_at IS NULL AND updated_at <= ?2)
               )
               AND NOT EXISTS (
                   SELECT 1 FROM response_state AS child
                   WHERE child.api_key_id = response_state.api_key_id
                     AND child.parent_response_id = response_state.id
                     AND child.status IN ('pending', 'queued', 'in_progress')
               )
               AND (
                   response_state.conversation_id IS NULL
                   OR EXISTS (
                       SELECT 1 FROM response_state AS newer
                       WHERE newer.api_key_id = response_state.api_key_id
                         AND newer.conversation_id = response_state.conversation_id
                         AND newer.sequence > response_state.sequence
                         AND newer.parent_response_id = response_state.id
                         AND (newer.expires_at IS NULL OR newer.expires_at > ?1)
                         AND newer.status = 'completed'
                         AND newer.response_json IS NOT NULL
                         AND newer.backend_id IS NOT NULL
                   )
               )",
        )
        .bind(timestamp)
        .bind(cutoff)
        .execute(&mut *tx)
        .await
        .context("pruning expired terminal responses")?
        .rows_affected();
        tx.commit()
            .await
            .context("committing the online response expiry sweep")?;
        Ok(deleted)
    }

    /// Deletes a response and its response items. Conversation items are retained and
    /// their optional response link is cleared. Returns whether the row existed.
    /// This unconditional form is for maintenance and tests; HTTP deletion uses
    /// [`Db::delete_response_if_safe`].
    #[allow(dead_code)]
    pub async fn delete_response(&self, api_key_id: &str, id: &str) -> Result<bool> {
        let deleted = sqlx::query("DELETE FROM response_state WHERE api_key_id = ?1 AND id = ?2")
            .bind(api_key_id)
            .bind(id)
            .execute(&self.pool)
            .await
            .context("deleting a response")?;
        Ok(deleted.rows_affected() == 1)
    }

    /// Deletes a response only while its expected parent and conversation still
    /// match. Cleanup after a failed save uses this form so an unlink race cannot
    /// delete a row whose relationship has changed. Returns whether it was deleted.
    #[allow(dead_code)]
    pub async fn delete_response_for(
        &self,
        api_key_id: &str,
        id: &str,
        expected_parent_response_id: Option<&str>,
        expected_conversation_id: Option<&str>,
    ) -> Result<bool> {
        let deleted = sqlx::query(
            "DELETE FROM response_state
             WHERE api_key_id = ?1 AND id = ?2
               AND parent_response_id IS ?3
               AND conversation_id IS ?4",
        )
        .bind(api_key_id)
        .bind(id)
        .bind(expected_parent_response_id)
        .bind(expected_conversation_id)
        .execute(&self.pool)
        .await
        .context("deleting a response with its expected relationships")?;
        Ok(deleted.rows_affected() == 1)
    }

    /// Inserts an item belonging to an existing response.
    #[allow(dead_code)]
    pub async fn insert_response_item(&self, row: &NewResponseItem) -> Result<()> {
        let item = encode_json(&row.item)?;
        sqlx::query(
            "INSERT INTO response_item (api_key_id, response_id, position, item_json)
             VALUES (?1, ?2, ?3, ?4)",
        )
        .bind(&row.api_key_id)
        .bind(&row.response_id)
        .bind(row.position)
        .bind(item)
        .execute(&self.pool)
        .await
        .context("inserting a response item")?;
        Ok(())
    }

    /// Lists all response items in ascending position order.
    pub async fn list_response_items(
        &self,
        api_key_id: &str,
        response_id: &str,
    ) -> Result<Vec<ResponseItem>> {
        sqlx::query_as::<_, ResponseItem>(
            "SELECT api_key_id, response_id, position, item_json AS item
             FROM response_item
             WHERE api_key_id = ?1 AND response_id = ?2
               AND EXISTS (
                   SELECT 1 FROM response_state AS response
                   WHERE response.api_key_id = response_item.api_key_id
                     AND response.id = response_item.response_id
                     AND (response.expires_at IS NULL OR response.expires_at > ?3)
               )
             ORDER BY position",
        )
        .bind(api_key_id)
        .bind(response_id)
        .bind(now_ms())
        .fetch_all(&self.pool)
        .await
        .context("listing response items")
    }

    /// Lists one page of response items in ascending position order.
    pub async fn list_response_items_page(
        &self,
        api_key_id: &str,
        response_id: &str,
        limit: u32,
        offset: u32,
    ) -> Result<Vec<ResponseItem>> {
        sqlx::query_as::<_, ResponseItem>(
            "SELECT api_key_id, response_id, position, item_json AS item
             FROM response_item
             WHERE api_key_id = ?1 AND response_id = ?2
               AND EXISTS (
                   SELECT 1 FROM response_state AS response
                   WHERE response.api_key_id = response_item.api_key_id
                     AND response.id = response_item.response_id
                     AND (response.expires_at IS NULL OR response.expires_at > ?3)
               )
             ORDER BY position LIMIT ?4 OFFSET ?5",
        )
        .bind(api_key_id)
        .bind(response_id)
        .bind(now_ms())
        .bind(limit)
        .bind(offset)
        .fetch_all(&self.pool)
        .await
        .context("listing a page of response items")
    }

    /// Inserts a conversation with its metadata.
    pub async fn insert_conversation(&self, row: &NewConversation) -> Result<()> {
        self.insert_conversation_with_items(row, &[]).await
    }

    /// Inserts a conversation and its initial items in one write transaction.
    /// The initial revision includes the items, so a continuation cannot capture
    /// a version before the conversation and its history become visible together.
    pub async fn insert_conversation_with_items(
        &self,
        row: &NewConversation,
        initial_items: &[NewConversationItem],
    ) -> Result<()> {
        for item in initial_items {
            let owner_matches = item.api_key_id == row.api_key_id;
            let conversation_matches = item.conversation_id == row.id;
            if !owner_matches || !conversation_matches {
                bail!("initial conversation item does not belong to the conversation");
            }
            if item.item_id.is_empty() {
                bail!("conversation item IDs must not be empty");
            }
            if item.response_id.is_some() {
                bail!("initial conversation items cannot have response links");
            }
        }
        let metadata = encode_json(&row.metadata)?;
        let item_json = initial_items
            .iter()
            .map(|item| encode_json(&item.item))
            .collect::<Result<Vec<_>>>()?;
        let timestamp = now_ms();
        let version = i64::from(!initial_items.is_empty());
        let mut tx = self.begin_write().await?;
        sqlx::query(
            "INSERT INTO conversation_state
                 (api_key_id, id, metadata_json, created_at, updated_at, expires_at, version,
                  generation)
             VALUES (?1, ?2, ?3, ?4, ?4, ?5, ?6, ?7)",
        )
        .bind(&row.api_key_id)
        .bind(&row.id)
        .bind(metadata)
        .bind(timestamp)
        .bind(row.expires_at)
        .bind(version)
        .bind(&row.generation)
        .execute(&mut *tx)
        .await
        .context("inserting a conversation")?;

        for (position, (item, item_json)) in initial_items.iter().zip(&item_json).enumerate() {
            let position = i64::try_from(position)
                .map_err(|_| anyhow::anyhow!("too many conversation items"))?;
            sqlx::query(
                "INSERT INTO conversation_item
                     (api_key_id, conversation_id, position, item_id, item_json, response_id)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            )
            .bind(&item.api_key_id)
            .bind(&item.conversation_id)
            .bind(position)
            .bind(&item.item_id)
            .bind(item_json)
            .bind(&item.response_id)
            .execute(&mut *tx)
            .await
            .context("inserting an initial conversation item")?;
        }
        tx.commit().await.context("committing a conversation")?;
        Ok(())
    }

    /// Loads an unexpired conversation only when both its API key and ID match.
    pub async fn load_conversation(
        &self,
        api_key_id: &str,
        id: &str,
    ) -> Result<Option<ConversationState>> {
        load_conversation_with(&self.pool, api_key_id, id, now_ms()).await
    }

    /// Replaces conversation metadata and refreshes its update time.
    /// This unconditional form is for maintenance and tests; management updates
    /// use [`Db::update_conversation_for`] with a captured revision.
    #[allow(dead_code)]
    pub async fn update_conversation(
        &self,
        api_key_id: &str,
        id: &str,
        metadata: Value,
    ) -> Result<bool> {
        let metadata = encode_json(&metadata)?;
        let timestamp = now_ms();
        let updated = sqlx::query(
            "UPDATE conversation_state
             SET metadata_json = ?3, updated_at = ?4
             WHERE api_key_id = ?1 AND id = ?2
               AND (expires_at IS NULL OR expires_at > ?4)",
        )
        .bind(api_key_id)
        .bind(id)
        .bind(metadata)
        .bind(timestamp)
        .execute(&self.pool)
        .await
        .context("updating a conversation")?;
        Ok(updated.rows_affected() == 1)
    }

    /// Replaces metadata only while the captured conversation generation and
    /// version still match and no attached response is active. The revision,
    /// active-response check, and update share one write transaction, so a
    /// delete/recreate or a newly active response cannot slip between them.
    pub async fn update_conversation_for(
        &self,
        api_key_id: &str,
        id: &str,
        metadata: Value,
        expected_version: i64,
        expected_generation: &str,
    ) -> Result<bool> {
        let metadata = encode_json(&metadata)?;
        let timestamp = now_ms();
        let mut tx = self.begin_write().await?;
        let revision = sqlx::query_as::<_, (i64, String)>(
            "SELECT version, generation FROM conversation_state
             WHERE api_key_id = ?1 AND id = ?2
               AND (expires_at IS NULL OR expires_at > ?3)",
        )
        .bind(api_key_id)
        .bind(id)
        .bind(timestamp)
        .fetch_optional(&mut *tx)
        .await
        .context("reading the conversation revision before updating metadata")?;
        let Some((version, generation)) = revision else {
            tx.rollback()
                .await
                .context("rolling back a missing conversation metadata update")?;
            return Ok(false);
        };
        if version != expected_version || generation.as_str() != expected_generation {
            tx.rollback()
                .await
                .context("rolling back a stale conversation metadata update")?;
            return Ok(false);
        }
        if active_response_for_conversation(&mut *tx, api_key_id, id, timestamp).await? {
            tx.rollback()
                .await
                .context("rolling back a metadata update blocked by an active response")?;
            return Ok(false);
        }
        let updated = sqlx::query(
            "UPDATE conversation_state
             SET metadata_json = ?3, updated_at = ?4
             WHERE api_key_id = ?1 AND id = ?2
               AND (expires_at IS NULL OR expires_at > ?4)
               AND version = ?5 AND generation = ?6",
        )
        .bind(api_key_id)
        .bind(id)
        .bind(metadata)
        .bind(timestamp)
        .bind(expected_version)
        .bind(expected_generation)
        .execute(&mut *tx)
        .await
        .context("updating a conversation with its captured revision")?;
        if updated.rows_affected() != 1 {
            tx.rollback()
                .await
                .context("rolling back a stale conversation metadata update")?;
            return Ok(false);
        }
        tx.commit()
            .await
            .context("committing a conversation metadata update")?;
        Ok(true)
    }

    /// Deletes a conversation, detaching and retaining its items. Returns whether
    /// the row existed. This unconditional form is for maintenance and tests;
    /// HTTP deletion uses [`Db::delete_conversation_if_idle_for`].
    #[allow(dead_code)]
    pub async fn delete_conversation(&self, api_key_id: &str, id: &str) -> Result<bool> {
        let deleted =
            sqlx::query("DELETE FROM conversation_state WHERE api_key_id = ?1 AND id = ?2")
                .bind(api_key_id)
                .bind(id)
                .execute(&self.pool)
                .await
                .context("deleting a conversation")?;
        Ok(deleted.rows_affected() == 1)
    }

    /// Deletes a conversation only when no attached response is active.
    ///
    /// `None` means the conversation does not exist, `Some(false)` means an
    /// active response blocked deletion, and `Some(true)` means it was deleted.
    /// This unconditional form is for maintenance and tests; management deletion
    /// uses [`Db::delete_conversation_if_idle_for`] with a captured revision.
    #[allow(dead_code)]
    pub async fn delete_conversation_if_idle(
        &self,
        api_key_id: &str,
        id: &str,
    ) -> Result<Option<bool>> {
        self.delete_conversation_if_idle_inner(api_key_id, id, None, None)
            .await
    }

    /// Deletes an idle conversation only while its captured generation and
    /// version match. `Some(false)` means either an active response blocked the
    /// delete or the captured revision became stale; neither case deletes the
    /// current conversation instance.
    pub async fn delete_conversation_if_idle_for(
        &self,
        api_key_id: &str,
        id: &str,
        expected_version: i64,
        expected_generation: &str,
    ) -> Result<Option<bool>> {
        self.delete_conversation_if_idle_inner(
            api_key_id,
            id,
            Some(expected_version),
            Some(expected_generation),
        )
        .await
    }

    #[allow(clippy::too_many_lines)]
    async fn delete_conversation_if_idle_inner(
        &self,
        api_key_id: &str,
        id: &str,
        expected_version: Option<i64>,
        expected_generation: Option<&str>,
    ) -> Result<Option<bool>> {
        if expected_version.is_some() != expected_generation.is_some() {
            bail!("a checked conversation delete requires its captured version and generation");
        }
        let timestamp = now_ms();
        let checked = expected_version.is_some();
        let mut tx = self.begin_write().await?;
        let revision = sqlx::query_as::<_, (i64, String)>(
            "SELECT version, generation FROM conversation_state
             WHERE api_key_id = ?1 AND id = ?2
               AND (?3 = 0 OR (expires_at IS NULL OR expires_at > ?4))",
        )
        .bind(api_key_id)
        .bind(id)
        .bind(checked)
        .bind(timestamp)
        .fetch_optional(&mut *tx)
        .await
        .context("checking a conversation before deletion")?;
        let Some((version, generation)) = revision else {
            tx.rollback()
                .await
                .context("rolling back a missing conversation delete")?;
            return Ok(None);
        };
        if expected_version.is_some_and(|expected| expected != version)
            || expected_generation.is_some_and(|expected| expected != generation.as_str())
        {
            tx.rollback()
                .await
                .context("rolling back a stale conversation delete")?;
            return Ok(Some(false));
        }
        let active = active_response_for_conversation(&mut *tx, api_key_id, id, timestamp).await?;
        if active {
            tx.rollback()
                .await
                .context("rolling back a blocked conversation delete")?;
            return Ok(Some(false));
        }
        let deleted = sqlx::query(
            "DELETE FROM conversation_state
             WHERE api_key_id = ?1 AND id = ?2
               AND (?3 = 0 OR (version = ?4 AND generation = ?5
                    AND (expires_at IS NULL OR expires_at > ?6)))",
        )
        .bind(api_key_id)
        .bind(id)
        .bind(checked)
        .bind(expected_version)
        .bind(expected_generation)
        .bind(timestamp)
        .execute(&mut *tx)
        .await
        .context("deleting an idle conversation")?;
        if deleted.rows_affected() != 1 {
            tx.rollback()
                .await
                .context("rolling back a stale conversation delete")?;
            return Ok(Some(false));
        }
        tx.commit()
            .await
            .context("committing an idle conversation delete")?;
        Ok(Some(true))
    }

    /// Inserts one item using the database-allocated append position.
    #[allow(dead_code)]
    pub async fn insert_conversation_item(&self, row: &NewConversationItem) -> Result<()> {
        if !self
            .append_conversation_items(std::slice::from_ref(row), None)
            .await?
        {
            bail!("the conversation changed while appending an item");
        }
        Ok(())
    }

    /// Inserts one item using the database-allocated append position while
    /// checking the captured conversation revision. `false` means stale.
    pub async fn insert_conversation_item_for(
        &self,
        row: &NewConversationItem,
        expected_version: i64,
        expected_generation: &str,
    ) -> Result<bool> {
        self.append_conversation_items_checked(
            &row.api_key_id,
            &row.conversation_id,
            std::slice::from_ref(row),
            expected_version,
            expected_generation,
        )
        .await
    }

    /// Appends a batch while holding `BEGIN IMMEDIATE`, allocating positions and
    /// refreshing the conversation in the same transaction. A supplied expected
    /// version provides compare-and-swap for continuations; `false` means stale.
    /// This legacy form does not capture a generation; management callers should
    /// use [`Db::append_conversation_items_checked`].
    #[allow(dead_code)]
    pub async fn append_conversation_items(
        &self,
        rows: &[NewConversationItem],
        expected_version: Option<i64>,
    ) -> Result<bool> {
        let Some(first) = rows.first() else {
            // An empty slice carries no owner or conversation with which to
            // validate a CAS. Fail closed rather than claiming a stale check
            // succeeded; use `append_conversation_items_for` for that case.
            return Ok(expected_version.is_none());
        };
        for row in rows {
            if row.api_key_id != first.api_key_id || row.conversation_id != first.conversation_id {
                bail!("a conversation append batch must have one owner and conversation");
            }
            if row.item_id.is_empty() {
                bail!("conversation item IDs must not be empty");
            }
        }
        self.append_conversation_items_inner(
            &first.api_key_id,
            &first.conversation_id,
            rows,
            expected_version,
            None,
        )
        .await
    }

    /// Appends a batch only while the captured generation and version match.
    /// The revision check, item inserts, and version update share one write
    /// transaction, so a delete/recreate cannot redirect a stale append.
    pub async fn append_conversation_items_checked(
        &self,
        api_key_id: &str,
        conversation_id: &str,
        rows: &[NewConversationItem],
        expected_version: i64,
        expected_generation: &str,
    ) -> Result<bool> {
        self.append_conversation_items_inner(
            api_key_id,
            conversation_id,
            rows,
            Some(expected_version),
            Some(expected_generation),
        )
        .await
    }

    /// Appends with explicit conversation identity. Unlike the legacy slice-only
    /// API, this can validate an expected version for an empty batch. This form
    /// remains generation-unaware for compatibility; use the checked form for
    /// management mutations.
    #[allow(dead_code)]
    pub async fn append_conversation_items_for(
        &self,
        api_key_id: &str,
        conversation_id: &str,
        rows: &[NewConversationItem],
        expected_version: Option<i64>,
    ) -> Result<bool> {
        for row in rows {
            if row.api_key_id != api_key_id || row.conversation_id != conversation_id {
                bail!("conversation append batch does not match its owner");
            }
        }
        self.append_conversation_items_inner(
            api_key_id,
            conversation_id,
            rows,
            expected_version,
            None,
        )
        .await
    }

    #[allow(clippy::too_many_lines)]
    async fn append_conversation_items_inner(
        &self,
        api_key_id: &str,
        conversation_id: &str,
        rows: &[NewConversationItem],
        expected_version: Option<i64>,
        expected_generation: Option<&str>,
    ) -> Result<bool> {
        for row in rows {
            if row.api_key_id != api_key_id || row.conversation_id != conversation_id {
                bail!("conversation append batch does not match its owner");
            }
            if row.item_id.is_empty() {
                bail!("conversation item IDs must not be empty");
            }
        }
        let items = rows
            .iter()
            .map(|row| encode_json(&row.item))
            .collect::<Result<Vec<_>>>()?;
        let timestamp = now_ms();
        let mut tx = self.begin_write().await?;
        let revision = sqlx::query_as::<_, (i64, String)>(
            "SELECT version, generation FROM conversation_state
             WHERE api_key_id = ?1 AND id = ?2
               AND (expires_at IS NULL OR expires_at > ?3)",
        )
        .bind(api_key_id)
        .bind(conversation_id)
        .bind(timestamp)
        .fetch_optional(&mut *tx)
        .await
        .context("reading the conversation version and generation")?;
        let Some((version, generation)) = revision else {
            if expected_generation.is_some() {
                tx.rollback()
                    .await
                    .context("rolling back a stale conversation append")?;
                return Ok(false);
            }
            bail!("conversation is missing or expired");
        };
        if expected_version.is_some_and(|expected| expected != version)
            || expected_generation.is_some_and(|expected| expected != generation.as_str())
        {
            tx.rollback()
                .await
                .context("rolling back a stale conversation append")?;
            return Ok(false);
        }
        if rows.is_empty() {
            tx.commit()
                .await
                .context("committing an empty conversation append")?;
            return Ok(true);
        }
        // Only the checked management API takes this guard. The legacy append
        // helpers and, importantly, save_response_batch remain available to
        // internal response completion. BEGIN IMMEDIATE makes the check and the
        // subsequent item/version writes one atomic management mutation.
        if expected_generation.is_some()
            && active_response_for_conversation(&mut *tx, api_key_id, conversation_id, timestamp)
                .await?
        {
            tx.rollback()
                .await
                .context("rolling back an append blocked by an active response")?;
            return Ok(false);
        }
        let mut position = sqlx::query_scalar::<_, i64>(
            "SELECT COALESCE(MAX(position), -1) FROM conversation_item
             WHERE api_key_id = ?1 AND conversation_id = ?2",
        )
        .bind(api_key_id)
        .bind(conversation_id)
        .fetch_one(&mut *tx)
        .await
        .context("allocating conversation item positions")?;
        for (row, item) in rows.iter().zip(&items) {
            position = position
                .checked_add(1)
                .ok_or_else(|| anyhow::anyhow!("too many conversation items"))?;
            sqlx::query(
                "INSERT INTO conversation_item
                     (api_key_id, conversation_id, position, item_id, item_json, response_id)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            )
            .bind(&row.api_key_id)
            .bind(&row.conversation_id)
            .bind(position)
            .bind(&row.item_id)
            .bind(item)
            .bind(&row.response_id)
            .execute(&mut *tx)
            .await
            .context("inserting a conversation item")?;
        }
        let checked = expected_generation.is_some();
        let touched = sqlx::query(
            "UPDATE conversation_state
             SET version = version + 1, updated_at = ?3
             WHERE api_key_id = ?1 AND id = ?2
               AND (expires_at IS NULL OR expires_at > ?3)
               AND (?4 = 0 OR (version = ?5 AND generation = ?6))",
        )
        .bind(api_key_id)
        .bind(conversation_id)
        .bind(timestamp)
        .bind(checked)
        .bind(expected_version)
        .bind(expected_generation)
        .execute(&mut *tx)
        .await
        .context("updating the conversation after appending items")?;
        if touched.rows_affected() != 1 {
            bail!("conversation is missing or expired");
        }
        tx.commit().await.context("saving conversation items")?;
        Ok(true)
    }

    /// Lists all conversation items in ascending position order.
    pub async fn list_conversation_items(
        &self,
        api_key_id: &str,
        conversation_id: &str,
    ) -> Result<Vec<ConversationItem>> {
        list_conversation_items_with(&self.pool, api_key_id, conversation_id, now_ms()).await
    }

    /// Lists one page of conversation items in ascending position order.
    pub async fn list_conversation_items_page(
        &self,
        api_key_id: &str,
        conversation_id: &str,
        limit: u32,
        offset: u32,
    ) -> Result<Vec<ConversationItem>> {
        sqlx::query_as::<_, ConversationItem>(
            "SELECT api_key_id, conversation_id, position, item_id, item_json AS item, response_id
             FROM conversation_item
             WHERE api_key_id = ?1 AND conversation_id = ?2
               AND EXISTS (
                   SELECT 1 FROM conversation_state AS conversation
                   WHERE conversation.api_key_id = conversation_item.api_key_id
                     AND conversation.id = conversation_item.conversation_id
                     AND (conversation.expires_at IS NULL OR conversation.expires_at > ?3)
               )
             ORDER BY position LIMIT ?4 OFFSET ?5",
        )
        .bind(api_key_id)
        .bind(conversation_id)
        .bind(now_ms())
        .bind(limit)
        .bind(offset)
        .fetch_all(&self.pool)
        .await
        .context("listing a page of conversation items")
    }

    /// Removes one item by its stable ID and refreshes the conversation atomically.
    #[allow(dead_code)]
    pub async fn delete_conversation_item(
        &self,
        api_key_id: &str,
        conversation_id: &str,
        item_id: &str,
    ) -> Result<bool> {
        let mut tx = self.begin_write().await?;
        let deleted = sqlx::query(
            "DELETE FROM conversation_item
             WHERE api_key_id = ?1 AND conversation_id = ?2 AND item_id = ?3",
        )
        .bind(api_key_id)
        .bind(conversation_id)
        .bind(item_id)
        .execute(&mut *tx)
        .await
        .context("deleting a conversation item")?;
        if deleted.rows_affected() != 1 {
            tx.rollback().await.context("rolling back an item delete")?;
            return Ok(false);
        }
        let timestamp = now_ms();
        let touched = sqlx::query(
            "UPDATE conversation_state
             SET version = version + 1, updated_at = ?3
             WHERE api_key_id = ?1 AND id = ?2
               AND (expires_at IS NULL OR expires_at > ?3)",
        )
        .bind(api_key_id)
        .bind(conversation_id)
        .bind(timestamp)
        .execute(&mut *tx)
        .await
        .context("updating the conversation after deleting an item")?;
        if touched.rows_affected() != 1 {
            bail!("conversation is missing or expired");
        }
        tx.commit()
            .await
            .context("committing a conversation item delete")?;
        Ok(true)
    }

    /// Removes one item only while the captured conversation generation and
    /// version match. The revision check and item delete share a write
    /// transaction. `false` means the conversation is missing, stale, or the item
    /// is absent; no current-instance item is removed in those cases.
    pub async fn delete_conversation_item_for(
        &self,
        api_key_id: &str,
        conversation_id: &str,
        item_id: &str,
        expected_version: i64,
        expected_generation: &str,
    ) -> Result<bool> {
        let timestamp = now_ms();
        let mut tx = self.begin_write().await?;
        let revision = sqlx::query_as::<_, (i64, String)>(
            "SELECT version, generation FROM conversation_state
             WHERE api_key_id = ?1 AND id = ?2
               AND (expires_at IS NULL OR expires_at > ?3)",
        )
        .bind(api_key_id)
        .bind(conversation_id)
        .bind(timestamp)
        .fetch_optional(&mut *tx)
        .await
        .context("reading the conversation revision before deleting an item")?;
        let Some((version, generation)) = revision else {
            tx.rollback()
                .await
                .context("rolling back a missing conversation item delete")?;
            return Ok(false);
        };
        if version != expected_version || generation.as_str() != expected_generation {
            tx.rollback()
                .await
                .context("rolling back a stale conversation item delete")?;
            return Ok(false);
        }
        if active_response_for_conversation(&mut *tx, api_key_id, conversation_id, timestamp)
            .await?
        {
            tx.rollback()
                .await
                .context("rolling back an item delete blocked by an active response")?;
            return Ok(false);
        }
        let deleted = sqlx::query(
            "DELETE FROM conversation_item
             WHERE api_key_id = ?1 AND conversation_id = ?2 AND item_id = ?3",
        )
        .bind(api_key_id)
        .bind(conversation_id)
        .bind(item_id)
        .execute(&mut *tx)
        .await
        .context("deleting a conversation item with its captured revision")?;
        if deleted.rows_affected() != 1 {
            tx.rollback().await.context("rolling back an item delete")?;
            return Ok(false);
        }
        let touched = sqlx::query(
            "UPDATE conversation_state
             SET version = version + 1, updated_at = ?3
             WHERE api_key_id = ?1 AND id = ?2
               AND (expires_at IS NULL OR expires_at > ?3)
               AND version = ?4 AND generation = ?5",
        )
        .bind(api_key_id)
        .bind(conversation_id)
        .bind(timestamp)
        .bind(expected_version)
        .bind(expected_generation)
        .execute(&mut *tx)
        .await
        .context("updating the conversation after deleting an item")?;
        if touched.rows_affected() != 1 {
            tx.rollback()
                .await
                .context("rolling back a stale conversation item delete")?;
            return Ok(false);
        }
        tx.commit()
            .await
            .context("committing a conversation item delete")?;
        Ok(true)
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::db::{DAY_MS, is_constraint_error, testing::temp_db};

    const TEST_RESPONSES_DAYS: u32 = 30;

    fn response(key: &str, id: &str) -> NewResponse {
        NewResponse::new(
            key,
            id,
            "requested-model",
            json!({"input": "original"}),
            json!({"input": "upstream"}),
        )
    }

    async fn conversation_generation(db: &Db, key: &str, id: &str) -> String {
        db.load_conversation(key, id)
            .await
            .unwrap()
            .unwrap()
            .generation
    }

    async fn set_response_timestamps(db: &Db, key: &str, id: &str, timestamp: i64) {
        sqlx::query(
            "UPDATE response_state
             SET created_at = ?3, updated_at = ?3
             WHERE api_key_id = ?1 AND id = ?2",
        )
        .bind(key)
        .bind(id)
        .bind(timestamp)
        .execute(&db.pool)
        .await
        .unwrap();
    }

    /// Exercise relationship triggers directly without retaining an unchecked
    /// production update API solely for these tests.
    async fn update_conversation_for_test(
        db: &Db,
        key: &str,
        id: &str,
        conversation_id: Option<&str>,
    ) -> Result<()> {
        sqlx::query(
            "UPDATE response_state
             SET conversation_id = ?3
             WHERE api_key_id = ?1 AND id = ?2",
        )
        .bind(key)
        .bind(id)
        .bind(conversation_id)
        .execute(&db.pool)
        .await
        .context("updating a conversation for a relationship test")?;
        Ok(())
    }

    #[tokio::test]
    async fn response_sequence_migration_backfills_legacy_rows() {
        let mut connection =
            <sqlx::SqliteConnection as sqlx::Connection>::connect("sqlite::memory:")
                .await
                .unwrap();
        sqlx::raw_sql(
            "CREATE TABLE response_state (
                 api_key_id TEXT NOT NULL,
                 id TEXT NOT NULL,
                 conversation_id TEXT,
                 created_at INTEGER NOT NULL,
                 updated_at INTEGER NOT NULL,
                 PRIMARY KEY (api_key_id, id)
             ) STRICT, WITHOUT ROWID;
             INSERT INTO response_state
                 (api_key_id, id, conversation_id, created_at, updated_at)
             VALUES
                 ('key-a', 'resp_z', 'shared', 100, 100),
                 ('key-a', 'resp_a', 'shared', 100, 100),
                 ('key-a', 'resp_old', 'shared', 50, 50),
                 ('key-a', 'resp_new', 'shared', 200, 200),
                 ('key-a', 'resp_other', 'other', 100, 100),
                 ('key-b', 'resp_b', 'shared', 100, 100),
                 ('key-a', 'detached_b', NULL, 100, 100),
                 ('key-a', 'detached_a', NULL, 100, 100);",
        )
        .execute(&mut connection)
        .await
        .unwrap();
        sqlx::raw_sql(include_str!("../../migrations/0009_response_sequence.sql"))
            .execute(&mut connection)
            .await
            .unwrap();

        let rows = sqlx::query_as::<_, (String, Option<String>, String, i64)>(
            "SELECT api_key_id, conversation_id, id, sequence FROM response_state
             ORDER BY api_key_id, conversation_id, sequence",
        )
        .fetch_all(&mut connection)
        .await
        .unwrap();
        assert_eq!(
            rows,
            [
                ("key-a".to_owned(), None, "detached_a".to_owned(), 1),
                ("key-a".to_owned(), None, "detached_b".to_owned(), 2),
                (
                    "key-a".to_owned(),
                    Some("other".to_owned()),
                    "resp_other".to_owned(),
                    1,
                ),
                (
                    "key-a".to_owned(),
                    Some("shared".to_owned()),
                    "resp_old".to_owned(),
                    1,
                ),
                (
                    "key-a".to_owned(),
                    Some("shared".to_owned()),
                    "resp_a".to_owned(),
                    2,
                ),
                (
                    "key-a".to_owned(),
                    Some("shared".to_owned()),
                    "resp_z".to_owned(),
                    3,
                ),
                (
                    "key-a".to_owned(),
                    Some("shared".to_owned()),
                    "resp_new".to_owned(),
                    4,
                ),
                (
                    "key-b".to_owned(),
                    Some("shared".to_owned()),
                    "resp_b".to_owned(),
                    1,
                ),
            ]
        );
    }

    #[tokio::test]
    async fn isolates_rows_and_items_by_api_key() {
        let (db, _dir) = temp_db().await;
        db.insert_response(&response("key-a", "same-id"))
            .await
            .unwrap();
        let mut other = response("key-b", "same-id");
        other.status = "completed".into();
        other.response = Some(json!({"id": "other"}));
        db.insert_response(&other).await.unwrap();

        let first = db.load_response("key-a", "same-id").await.unwrap().unwrap();
        let second = db.load_response("key-b", "same-id").await.unwrap().unwrap();
        assert_eq!(first.status, "pending");
        assert_eq!(first.response, None);
        assert_eq!(second.status, "completed");
        assert_eq!(second.response, Some(json!({"id": "other"})));
        assert!(
            db.load_response("key-c", "same-id")
                .await
                .unwrap()
                .is_none()
        );

        db.insert_response_item(&NewResponseItem::new(
            "key-a",
            "same-id",
            0,
            json!({"from": "a"}),
        ))
        .await
        .unwrap();
        db.insert_response_item(&NewResponseItem::new(
            "key-b",
            "same-id",
            0,
            json!({"from": "b"}),
        ))
        .await
        .unwrap();
        assert_eq!(
            db.list_response_items("key-a", "same-id").await.unwrap()[0].item,
            json!({"from": "a"})
        );
        assert_eq!(
            db.list_response_items("key-b", "same-id").await.unwrap()[0].item,
            json!({"from": "b"})
        );
    }

    #[tokio::test]
    async fn updates_and_deletes_a_response_and_its_items() {
        let (db, _dir) = temp_db().await;
        db.insert_conversation(&NewConversation::new("key", "conversation"))
            .await
            .unwrap();
        let mut stored = response("key", "response");
        stored.conversation_id = Some("conversation".into());
        db.insert_response(&stored).await.unwrap();
        db.insert_response_item(&NewResponseItem::new(
            "key",
            "response",
            0,
            json!({"type": "message"}),
        ))
        .await
        .unwrap();
        let mut item = NewConversationItem::new_append(
            "key",
            "conversation",
            "item",
            json!({"type": "message"}),
        );
        item.response_id = Some("response".into());
        db.insert_conversation_item(&item).await.unwrap();

        assert!(
            db.update_response(
                "key",
                "response",
                "completed",
                Some(json!({"id": "response"})),
                TEST_RESPONSES_DAYS,
            )
            .await
            .unwrap()
        );
        let saved = db.load_response("key", "response").await.unwrap().unwrap();
        assert_eq!(saved.status, "completed");
        assert_eq!(saved.response, Some(json!({"id": "response"})));
        assert!(saved.updated_at >= saved.created_at);
        assert!(
            !db.update_response("other", "response", "failed", None, TEST_RESPONSES_DAYS)
                .await
                .unwrap()
        );

        assert!(db.delete_response("key", "response").await.unwrap());
        assert!(db.load_response("key", "response").await.unwrap().is_none());
        assert_eq!(db.list_response_items("key", "response").await.unwrap(), []);
        let items = db
            .list_conversation_items("key", "conversation")
            .await
            .unwrap();
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].response_id, None);
        assert!(!db.delete_response("key", "response").await.unwrap());
    }

    #[tokio::test]
    async fn isolates_and_updates_conversations() {
        let (db, _dir) = temp_db().await;
        let mut first = NewConversation::new("key-a", "same-id");
        first.metadata = json!({"owner": "a"});
        let expires_at = now_ms() + 60_000;
        first.expires_at = Some(expires_at);
        db.insert_conversation(&first).await.unwrap();
        let mut second = NewConversation::new("key-b", "same-id");
        second.metadata = json!({"owner": "b"});
        db.insert_conversation(&second).await.unwrap();

        let saved = db
            .load_conversation("key-a", "same-id")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(saved.metadata, json!({"owner": "a"}));
        assert_eq!(saved.expires_at, Some(expires_at));
        assert_eq!(
            db.load_conversation("key-b", "same-id")
                .await
                .unwrap()
                .unwrap()
                .metadata,
            json!({"owner": "b"})
        );
        assert!(
            db.update_conversation("key-a", "same-id", json!({"owner": "updated"}))
                .await
                .unwrap()
        );
        assert!(
            !db.update_conversation("key-c", "same-id", json!({}))
                .await
                .unwrap()
        );
        assert_eq!(
            db.load_conversation("key-a", "same-id")
                .await
                .unwrap()
                .unwrap()
                .metadata,
            json!({"owner": "updated"})
        );
        assert!(!db.delete_conversation("key-c", "same-id").await.unwrap());
        assert!(db.delete_conversation("key-a", "same-id").await.unwrap());
        assert!(
            db.load_conversation("key-a", "same-id")
                .await
                .unwrap()
                .is_none()
        );
        assert!(
            db.load_conversation("key-b", "same-id")
                .await
                .unwrap()
                .is_some()
        );
    }

    #[tokio::test]
    async fn orders_and_paginates_response_items() {
        let (db, _dir) = temp_db().await;
        db.insert_response(&response("key", "response"))
            .await
            .unwrap();
        for (position, value) in [(2, "two"), (0, "zero"), (1, "one")] {
            db.insert_response_item(&NewResponseItem::new(
                "key",
                "response",
                position,
                json!({"value": value}),
            ))
            .await
            .unwrap();
        }

        let items = db.list_response_items("key", "response").await.unwrap();
        assert_eq!(
            items.iter().map(|item| item.position).collect::<Vec<_>>(),
            [0, 1, 2]
        );
        let page = db
            .list_response_items_page("key", "response", 1, 1)
            .await
            .unwrap();
        assert_eq!(page.len(), 1);
        assert_eq!(page[0].position, 1);
        assert_eq!(page[0].item, json!({"value": "one"}));
    }

    #[tokio::test]
    async fn orders_conversation_items_and_detaches_on_conversation_delete() {
        let (db, _dir) = temp_db().await;
        db.insert_conversation(&NewConversation::new("key", "conversation"))
            .await
            .unwrap();
        for value in ["zero", "one", "two"] {
            db.insert_conversation_item(&NewConversationItem::new_append(
                "key",
                "conversation",
                format!("item-{value}"),
                json!({"value": value}),
            ))
            .await
            .unwrap();
        }

        let items = db
            .list_conversation_items("key", "conversation")
            .await
            .unwrap();
        assert_eq!(
            items.iter().map(|item| item.position).collect::<Vec<_>>(),
            [0, 1, 2]
        );
        let page = db
            .list_conversation_items_page("key", "conversation", 2, 1)
            .await
            .unwrap();
        assert_eq!(
            page.iter().map(|item| item.position).collect::<Vec<_>>(),
            [1, 2]
        );
        assert!(
            db.delete_conversation_item("key", "conversation", "item-one")
                .await
                .unwrap()
        );
        assert!(
            !db.delete_conversation_item("key", "conversation", "item-one")
                .await
                .unwrap()
        );
        assert!(db.delete_conversation("key", "conversation").await.unwrap());
        assert_eq!(
            db.list_conversation_items("key", "conversation")
                .await
                .unwrap(),
            []
        );
        let retained = sqlx::query_as::<_, (String, Option<String>, Option<String>)>(
            "SELECT item_id, conversation_id, response_id
             FROM conversation_item
             WHERE api_key_id = 'key'
             ORDER BY item_key",
        )
        .fetch_all(&db.pool)
        .await
        .unwrap();
        assert_eq!(retained.len(), 2);
        assert!(
            retained.iter().all(|(_, conversation, response)| {
                conversation.is_none() && response.is_none()
            })
        );

        // Recreating the same owner/conversation ID must not resurrect detached
        // history or make its IDs collide with the retained rows.
        db.insert_conversation(&NewConversation::new("key", "conversation"))
            .await
            .unwrap();
        db.insert_conversation_item(&NewConversationItem::new_append(
            "key",
            "conversation",
            "item-zero",
            json!({"value": "new"}),
        ))
        .await
        .unwrap();
        let recreated = db
            .list_conversation_items("key", "conversation")
            .await
            .unwrap();
        assert_eq!(recreated.len(), 1);
        assert_eq!(recreated[0].item, json!({"value": "new"}));
        assert!(db.delete_conversation("key", "conversation").await.unwrap());
        assert!(!db.delete_conversation("key", "conversation").await.unwrap());
    }

    #[tokio::test]
    async fn conversation_delete_detaches_only_the_matching_owner() {
        let (db, _dir) = temp_db().await;
        for key in ["key-a", "key-b"] {
            db.insert_conversation(&NewConversation::new(key, "shared"))
                .await
                .unwrap();
            let mut stored = response(key, "shared-response");
            stored.conversation_id = Some("shared".into());
            db.insert_response(&stored).await.unwrap();
            let mut item = NewConversationItem::new_append(
                key,
                "shared",
                "shared-item",
                json!({"owner": key}),
            );
            item.response_id = Some("shared-response".into());
            db.insert_conversation_item(&item).await.unwrap();
        }

        assert!(db.delete_conversation("key-a", "shared").await.unwrap());
        let retained = sqlx::query_as::<_, (Option<String>, Option<String>)>(
            "SELECT conversation_id, response_id
             FROM conversation_item WHERE api_key_id = 'key-a'",
        )
        .fetch_one(&db.pool)
        .await
        .unwrap();
        assert_eq!(retained, (None, None));
        let other = db.list_conversation_items("key-b", "shared").await.unwrap();
        assert_eq!(other.len(), 1);
        assert_eq!(other[0].response_id.as_deref(), Some("shared-response"));
        assert_eq!(
            db.load_response("key-b", "shared-response")
                .await
                .unwrap()
                .unwrap()
                .conversation_id
                .as_deref(),
            Some("shared")
        );
    }

    #[allow(clippy::too_many_lines)]
    #[tokio::test]
    async fn batch_completion_is_atomic_and_cas_checked() {
        let (db, _dir) = temp_db().await;
        db.insert_conversation(&NewConversation::new("key", "conversation"))
            .await
            .unwrap();
        let mut pending = response("key", "response");
        pending.conversation_id = Some("conversation".into());
        db.insert_response(&pending).await.unwrap();
        let initial = db
            .load_conversation("key", "conversation")
            .await
            .unwrap()
            .unwrap();
        let initial_version = initial.version;
        let initial_generation = initial.generation;
        let mut completed = pending.clone();
        completed.status = "completed".into();
        completed.response = Some(json!({"id": "response", "status": "completed"}));
        let mut items = vec![
            NewConversationItem::new_append(
                "key",
                "conversation",
                "one",
                json!({"type": "message"}),
            ),
            NewConversationItem::new_append(
                "key",
                "conversation",
                "two",
                json!({"type": "message"}),
            ),
        ];
        for item in &mut items {
            item.response_id = Some("response".into());
        }
        assert!(
            db.save_response_batch(
                &completed,
                &[json!({"input": true}), json!({"output": true})],
                &items,
                Some(initial_version),
                Some(initial_generation.as_str()),
                false,
                TEST_RESPONSES_DAYS,
            )
            .await
            .unwrap()
        );
        let saved = db.load_response("key", "response").await.unwrap().unwrap();
        assert_eq!(saved.status, "completed");
        assert_eq!(saved.response, completed.response);
        assert_eq!(
            db.list_response_items("key", "response")
                .await
                .unwrap()
                .len(),
            2
        );
        assert_eq!(
            db.list_conversation_items("key", "conversation")
                .await
                .unwrap()
                .iter()
                .map(|item| item.position)
                .collect::<Vec<_>>(),
            [0, 1]
        );
        let current_version = db
            .load_conversation("key", "conversation")
            .await
            .unwrap()
            .unwrap()
            .version;
        assert_eq!(current_version, initial_version + 1);

        // A duplicate item ID fails after the response update and first insert;
        // neither the response nor any conversation item may become visible.
        let mut failed = response("key", "failed");
        failed.conversation_id = Some("conversation".into());
        db.insert_response(&failed).await.unwrap();
        let mut failed_done = failed.clone();
        failed_done.status = "completed".into();
        failed_done.response = Some(json!({"id": "failed"}));
        let mut duplicate = NewConversationItem::new_append(
            "key",
            "conversation",
            "one",
            json!({"type": "message"}),
        );
        duplicate.response_id = Some("failed".into());
        assert!(
            db.save_response_batch(
                &failed_done,
                &[json!({"input": true})],
                &[duplicate],
                Some(current_version),
                Some(initial_generation.as_str()),
                false,
                TEST_RESPONSES_DAYS,
            )
            .await
            .is_err()
        );
        let failed_state = db.load_response("key", "failed").await.unwrap().unwrap();
        assert_eq!(failed_state.status, "pending");
        assert_eq!(failed_state.response, None);
        assert_eq!(db.list_response_items("key", "failed").await.unwrap(), []);
        assert_eq!(
            db.list_conversation_items("key", "conversation")
                .await
                .unwrap()
                .len(),
            2
        );
        assert_eq!(
            db.load_conversation("key", "conversation")
                .await
                .unwrap()
                .unwrap()
                .version,
            current_version
        );

        // A stale continuation rolls back its response update as well.
        let mut stale = response("key", "stale");
        stale.conversation_id = Some("conversation".into());
        db.insert_response(&stale).await.unwrap();
        let mut stale_done = stale.clone();
        stale_done.status = "completed".into();
        stale_done.response = Some(json!({"id": "stale"}));
        assert!(
            !db.save_response_batch(
                &stale_done,
                &[],
                &[],
                Some(current_version - 1),
                Some(initial_generation.as_str()),
                false,
                TEST_RESPONSES_DAYS,
            )
            .await
            .unwrap()
        );
        assert_eq!(
            db.load_response("key", "stale")
                .await
                .unwrap()
                .unwrap()
                .status,
            "pending"
        );
    }

    #[tokio::test]
    async fn an_empty_batch_advances_the_conversation_version() {
        let (db, _dir) = temp_db().await;
        db.insert_conversation(&NewConversation::new("key", "conversation"))
            .await
            .unwrap();
        let mut pending = response("key", "response");
        pending.conversation_id = Some("conversation".into());
        db.insert_response(&pending).await.unwrap();
        let before = db
            .load_conversation("key", "conversation")
            .await
            .unwrap()
            .unwrap();
        let mut completed = pending;
        completed.status = "completed".into();
        completed.response = Some(json!({"id": "response", "output": []}));
        assert!(
            db.save_response_batch(
                &completed,
                &[],
                &[],
                Some(before.version),
                Some(before.generation.as_str()),
                false,
                TEST_RESPONSES_DAYS
            )
            .await
            .unwrap()
        );
        let after = db
            .load_conversation("key", "conversation")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(after.version, before.version + 1);
        assert!(after.updated_at >= before.updated_at);

        // A continuation that captured the old revision cannot complete a
        // second empty response after this one has advanced the history.
        assert!(
            !db.save_response_batch(
                &completed,
                &[],
                &[],
                Some(before.version),
                Some(before.generation.as_str()),
                false,
                TEST_RESPONSES_DAYS
            )
            .await
            .unwrap()
        );
    }

    #[tokio::test]
    async fn empty_append_for_validates_cas_without_changing_version() {
        let (db, _dir) = temp_db().await;
        db.insert_conversation(&NewConversation::new("key", "conversation"))
            .await
            .unwrap();
        let before = db
            .load_conversation("key", "conversation")
            .await
            .unwrap()
            .unwrap();
        assert!(
            db.append_conversation_items_for("key", "conversation", &[], Some(before.version))
                .await
                .unwrap()
        );
        assert!(
            !db.append_conversation_items_for(
                "key",
                "conversation",
                &[],
                Some(before.version - 1),
            )
            .await
            .unwrap()
        );
        assert!(
            !db.append_conversation_items(&[], Some(before.version))
                .await
                .unwrap()
        );
        let after = db
            .load_conversation("key", "conversation")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(after.version, before.version);
    }

    #[tokio::test]
    async fn management_cas_rejects_stale_generation_after_recreate() {
        let (db, _dir) = temp_db().await;
        let key = "key";
        let id = "conversation";
        let old = NewConversation::new(key, id);
        let old_item =
            NewConversationItem::new_append(key, id, "shared-item", json!({"instance": "old"}));
        db.insert_conversation_with_items(&old, std::slice::from_ref(&old_item))
            .await
            .unwrap();
        let stale = db.load_conversation(key, id).await.unwrap().unwrap();
        assert!(db.delete_conversation(key, id).await.unwrap());

        // Keep the version equal so only the generation can fence these writes.
        let new = NewConversation::new(key, id);
        let new_item =
            NewConversationItem::new_append(key, id, "shared-item", json!({"instance": "new"}));
        db.insert_conversation_with_items(&new, std::slice::from_ref(&new_item))
            .await
            .unwrap();
        let current = db.load_conversation(key, id).await.unwrap().unwrap();
        assert_eq!(stale.version, current.version);
        assert_ne!(stale.generation, current.generation);

        let stale_append =
            NewConversationItem::new_append(key, id, "stale-append", json!({"stale": true}));
        assert!(
            !db.append_conversation_items_checked(
                key,
                id,
                std::slice::from_ref(&stale_append),
                stale.version,
                stale.generation.as_str(),
            )
            .await
            .unwrap()
        );
        let stale_singular =
            NewConversationItem::new_append(key, id, "stale-singular", json!({"stale": true}));
        assert!(
            !db.insert_conversation_item_for(
                &stale_singular,
                stale.version,
                stale.generation.as_str(),
            )
            .await
            .unwrap()
        );
        assert!(
            !db.update_conversation_for(
                key,
                id,
                json!({"stale": true}),
                stale.version,
                stale.generation.as_str(),
            )
            .await
            .unwrap()
        );
        assert!(
            !db.delete_conversation_item_for(
                key,
                id,
                "shared-item",
                stale.version,
                stale.generation.as_str(),
            )
            .await
            .unwrap()
        );
        assert_eq!(
            db.delete_conversation_if_idle_for(key, id, stale.version, stale.generation.as_str(),)
                .await
                .unwrap(),
            Some(false)
        );

        let after = db.load_conversation(key, id).await.unwrap().unwrap();
        assert_eq!(after.generation, current.generation);
        assert_eq!(after.metadata, json!({}));
        let items = db.list_conversation_items(key, id).await.unwrap();
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].item_id, "shared-item");
        assert_eq!(items[0].item, json!({"instance": "new"}));
    }

    #[tokio::test]
    async fn management_cas_accepts_matching_generation_and_version() {
        let (db, _dir) = temp_db().await;
        let key = "key";
        let id = "conversation";
        let conversation = NewConversation::new(key, id);
        let initial = NewConversationItem::new_append(key, id, "one", json!({"n": 1}));
        db.insert_conversation_with_items(&conversation, std::slice::from_ref(&initial))
            .await
            .unwrap();
        let before = db.load_conversation(key, id).await.unwrap().unwrap();

        // Empty checked appends validate the revision without advancing it.
        assert!(
            db.append_conversation_items_checked(
                key,
                id,
                &[],
                before.version,
                before.generation.as_str(),
            )
            .await
            .unwrap()
        );
        assert_eq!(
            db.load_conversation(key, id)
                .await
                .unwrap()
                .unwrap()
                .version,
            before.version
        );

        let appended = NewConversationItem::new_append(key, id, "two", json!({"n": 2}));
        assert!(
            db.append_conversation_items_checked(
                key,
                id,
                std::slice::from_ref(&appended),
                before.version,
                before.generation.as_str(),
            )
            .await
            .unwrap()
        );
        let after_append = db.load_conversation(key, id).await.unwrap().unwrap();
        assert_eq!(after_append.version, before.version + 1);

        let singular = NewConversationItem::new_append(key, id, "three", json!({"n": 3}));
        assert!(
            db.insert_conversation_item_for(
                &singular,
                after_append.version,
                after_append.generation.as_str(),
            )
            .await
            .unwrap()
        );
        let after_singular = db.load_conversation(key, id).await.unwrap().unwrap();
        assert_eq!(after_singular.version, after_append.version + 1);

        assert!(
            db.update_conversation_for(
                key,
                id,
                json!({"fresh": true}),
                after_singular.version,
                after_singular.generation.as_str(),
            )
            .await
            .unwrap()
        );
        assert!(
            db.delete_conversation_item_for(
                key,
                id,
                "one",
                after_singular.version,
                after_singular.generation.as_str(),
            )
            .await
            .unwrap()
        );
        let after_delete = db.load_conversation(key, id).await.unwrap().unwrap();
        assert_eq!(after_delete.metadata, json!({"fresh": true}));
        assert_eq!(after_delete.version, after_singular.version + 1);
        assert_eq!(
            db.list_conversation_items(key, id)
                .await
                .unwrap()
                .iter()
                .map(|item| item.item_id.as_str())
                .collect::<Vec<_>>(),
            ["two", "three"]
        );
        assert_eq!(
            db.delete_conversation_if_idle_for(
                key,
                id,
                after_delete.version,
                after_delete.generation.as_str(),
            )
            .await
            .unwrap(),
            Some(true)
        );
        assert!(db.load_conversation(key, id).await.unwrap().is_none());
    }

    #[tokio::test]
    async fn active_only_batch_cannot_overwrite_a_cancelled_response() {
        let (db, _dir) = temp_db().await;
        let pending = response("key", "response");
        db.insert_response(&pending).await.unwrap();
        assert!(
            db.update_response(
                "key",
                "response",
                "cancelled",
                Some(json!({"status": "cancelled"})),
                TEST_RESPONSES_DAYS,
            )
            .await
            .unwrap()
        );
        let mut completed = pending;
        completed.status = "completed".into();
        completed.response = Some(json!({"status": "completed"}));
        assert!(
            !db.save_response_batch(
                &completed,
                &[json!({"output": true})],
                &[],
                None,
                None,
                true,
                TEST_RESPONSES_DAYS,
            )
            .await
            .unwrap()
        );
        let saved = db.load_response("key", "response").await.unwrap().unwrap();
        assert_eq!(saved.status, "cancelled");
        assert_eq!(saved.response, Some(json!({"status": "cancelled"})));
        assert_eq!(db.list_response_items("key", "response").await.unwrap(), []);
    }

    #[tokio::test]
    async fn concurrent_appends_serialize_positions_and_versions() {
        let (db, _dir) = temp_db().await;
        db.insert_conversation(&NewConversation::new("key", "conversation"))
            .await
            .unwrap();
        let first =
            NewConversationItem::new_append("key", "conversation", "first", json!({"n": 1}));
        let second =
            NewConversationItem::new_append("key", "conversation", "second", json!({"n": 2}));
        let (first_result, second_result) = tokio::join!(
            db.append_conversation_items(std::slice::from_ref(&first), None),
            db.append_conversation_items(std::slice::from_ref(&second), None),
        );
        assert!(first_result.unwrap());
        assert!(second_result.unwrap());
        let items = db
            .list_conversation_items("key", "conversation")
            .await
            .unwrap();
        assert_eq!(items.len(), 2);
        assert_eq!(
            items.iter().map(|item| item.position).collect::<Vec<_>>(),
            [0, 1]
        );
        let mut ids = items
            .iter()
            .map(|item| item.item_id.as_str())
            .collect::<Vec<_>>();
        ids.sort_unstable();
        assert_eq!(ids, ["first", "second"]);
        assert_eq!(
            db.load_conversation("key", "conversation")
                .await
                .unwrap()
                .unwrap()
                .version,
            2
        );
    }

    #[tokio::test]
    async fn rejects_invalid_relationships_and_preserves_unlink_behavior() {
        let (db, _dir) = temp_db().await;
        for conversation in ["a", "b"] {
            db.insert_conversation(&NewConversation::new("key", conversation))
                .await
                .unwrap();
        }
        db.insert_conversation(&NewConversation::new("other", "other-conversation"))
            .await
            .unwrap();
        let mut parent = response("key", "parent");
        parent.conversation_id = Some("a".into());
        db.insert_response(&parent).await.unwrap();

        let mut mismatched = response("key", "mismatched");
        mismatched.parent_response_id = Some("parent".into());
        mismatched.conversation_id = Some("b".into());
        assert!(db.insert_response(&mismatched).await.is_err());
        let mut orphan = response("key", "orphan");
        orphan.parent_response_id = Some("missing".into());
        assert!(db.insert_response(&orphan).await.is_err());
        let mut cross_key = response("other", "cross-key");
        cross_key.parent_response_id = Some("parent".into());
        assert!(db.insert_response(&cross_key).await.is_err());
        let mut missing_conversation = response("key", "missing-conversation");
        missing_conversation.conversation_id = Some("missing".into());
        assert!(db.insert_response(&missing_conversation).await.is_err());

        let mut linked = response("key", "linked");
        linked.conversation_id = Some("a".into());
        db.insert_response(&linked).await.unwrap();
        let mut wrong_conversation = NewConversationItem::new_append(
            "key",
            "b",
            "wrong-conversation",
            json!({"type": "message"}),
        );
        wrong_conversation.response_id = Some("linked".into());
        assert!(
            db.insert_conversation_item(&wrong_conversation)
                .await
                .is_err()
        );
        let mut cross_key_item = NewConversationItem::new_append(
            "other",
            "other-conversation",
            "cross-key-item",
            json!({"type": "message"}),
        );
        cross_key_item.response_id = Some("linked".into());
        assert!(db.insert_conversation_item(&cross_key_item).await.is_err());

        let mut valid_item =
            NewConversationItem::new_append("key", "a", "valid-item", json!({"type": "message"}));
        valid_item.response_id = Some("linked".into());
        db.insert_conversation_item(&valid_item).await.unwrap();
        let mut child = response("key", "child");
        child.parent_response_id = Some("parent".into());
        child.conversation_id = Some("a".into());
        db.insert_response(&child).await.unwrap();
        assert!(
            update_conversation_for_test(&db, "key", "child", Some("b"))
                .await
                .is_err()
        );
        assert!(
            update_conversation_for_test(&db, "key", "linked", Some("b"))
                .await
                .is_err()
        );
        assert!(
            update_conversation_for_test(&db, "key", "parent", Some("b"))
                .await
                .is_err()
        );
        assert!(
            update_conversation_for_test(&db, "key", "child", None)
                .await
                .is_err()
        );

        assert!(db.delete_response("key", "linked").await.unwrap());
        assert_eq!(
            db.list_conversation_items("key", "a").await.unwrap()[0].response_id,
            None
        );
        assert!(db.delete_response("key", "parent").await.unwrap());
        assert_eq!(
            db.load_response("key", "child")
                .await
                .unwrap()
                .unwrap()
                .parent_response_id,
            None
        );
        assert!(db.delete_conversation("key", "a").await.unwrap());
        assert_eq!(
            db.load_response("key", "child")
                .await
                .unwrap()
                .unwrap()
                .conversation_id,
            None
        );
    }

    #[tokio::test]
    async fn expiry_is_enforced_on_reads_and_pruned_atomically() {
        let (db, _dir) = temp_db().await;
        let timestamp = now_ms();
        let mut expired_response = response("key", "expired-response");
        expired_response.expires_at = Some(timestamp - 1);
        db.insert_response(&expired_response).await.unwrap();
        let mut expired_conversation = NewConversation::new("key", "expired-conversation");
        expired_conversation.expires_at = Some(timestamp - 1);
        db.insert_conversation(&expired_conversation).await.unwrap();
        assert!(
            db.load_response("key", "expired-response")
                .await
                .unwrap()
                .is_none()
        );
        assert!(
            db.load_conversation("key", "expired-conversation")
                .await
                .unwrap()
                .is_none()
        );
        assert_eq!(
            db.list_response_items("key", "expired-response")
                .await
                .unwrap(),
            []
        );
        assert_eq!(
            db.list_conversation_items("key", "expired-conversation")
                .await
                .unwrap(),
            []
        );

        let mut live_response = response("key", "live-response");
        live_response.expires_at = Some(timestamp + 60_000);
        db.insert_response(&live_response).await.unwrap();
        let mut live_conversation = NewConversation::new("key", "live-conversation");
        live_conversation.expires_at = Some(timestamp + 60_000);
        db.insert_conversation(&live_conversation).await.unwrap();
        let pruned = db.prune_expired(timestamp).await.unwrap();
        assert_eq!(pruned.responses, 1);
        assert_eq!(pruned.conversations, 1);
        assert!(
            db.load_response("key", "live-response")
                .await
                .unwrap()
                .is_some()
        );
        assert!(
            db.load_conversation("key", "live-conversation")
                .await
                .unwrap()
                .is_some()
        );
    }

    #[tokio::test]
    async fn terminal_updates_set_deadlines_while_active_updates_stay_unexpired() {
        let (db, _dir) = temp_db().await;
        for status in ["pending", "queued", "in_progress"] {
            let id = format!("active-{status}");
            let mut row = response("key", &id);
            row.status = status.into();
            db.insert_response(&row).await.unwrap();
            assert!(
                db.update_response("key", &id, status, None, 1)
                    .await
                    .unwrap()
            );
            let saved = db.load_response("key", &id).await.unwrap().unwrap();
            assert_eq!(saved.expires_at, None);
        }

        let generic = response("key", "generic-terminal");
        db.insert_response(&generic).await.unwrap();
        assert!(
            db.update_response(
                "key",
                "generic-terminal",
                "completed",
                Some(json!({"id": "generic-terminal"})),
                1,
            )
            .await
            .unwrap()
        );
        let saved = db
            .load_response("key", "generic-terminal")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            saved.expires_at,
            Some(retention_expiry(saved.updated_at, 1))
        );

        for status in ["failed", "incomplete", "cancelled"] {
            let id = format!("active-terminal-{status}");
            let row = response("key", &id);
            db.insert_response(&row).await.unwrap();
            assert!(
                db.update_active_response_for(
                    "key",
                    &id,
                    None,
                    None,
                    status,
                    Some(json!({"id": id.clone(), "status": status})),
                    1,
                )
                .await
                .unwrap()
            );
            let saved = db.load_response("key", &id).await.unwrap().unwrap();
            assert_eq!(
                saved.expires_at,
                Some(retention_expiry(saved.updated_at, 1))
            );
        }

        let batch = response("key", "batch-terminal");
        db.insert_response(&batch).await.unwrap();
        let mut completed = batch;
        completed.status = "completed".into();
        completed.response = Some(json!({"id": "batch-terminal", "output": []}));
        assert!(
            db.save_response_batch(&completed, &[], &[], None, None, true, 1)
                .await
                .unwrap()
        );
        let saved = db
            .load_response("key", "batch-terminal")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            saved.expires_at,
            Some(retention_expiry(saved.updated_at, 1))
        );
    }

    #[tokio::test]
    async fn online_sweep_preserves_the_final_tip_until_a_usable_successor_exists() {
        let (db, _dir) = temp_db().await;
        let timestamp = now_ms();
        db.insert_conversation(&NewConversation::new("key", "conversation"))
            .await
            .unwrap();
        let mut final_tip = response("key", "final-tip");
        final_tip.conversation_id = Some("conversation".into());
        final_tip.status = "completed".into();
        final_tip.response = Some(json!({"id": "final-tip", "output": []}));
        final_tip.backend_id = Some("backend-old".into());
        final_tip.expires_at = Some(timestamp - 1);
        db.insert_response(&final_tip).await.unwrap();
        let mut item = NewConversationItem::new_append(
            "key",
            "conversation",
            "item-final-tip",
            json!({"type": "message"}),
        );
        item.response_id = Some(final_tip.id.clone());
        db.insert_conversation_item(&item).await.unwrap();

        // The only conversation response is expired, but deleting it would
        // orphan the conversation's history and backend pin.
        assert_eq!(db.prune_expired_responses(timestamp, 30).await.unwrap(), 0);
        let remaining: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM response_state WHERE api_key_id = 'key' AND id = 'final-tip'",
        )
        .fetch_one(&db.pool)
        .await
        .unwrap();
        assert_eq!(remaining, 1);

        // A newer terminal row without a body is not a usable continuation tip.
        let mut bodyless = response("key", "bodyless-newer");
        bodyless.conversation_id = Some("conversation".into());
        bodyless.status = "completed".into();
        db.insert_response(&bodyless).await.unwrap();
        assert_eq!(db.prune_expired_responses(timestamp, 30).await.unwrap(), 0);

        // A newer directly attached completed row without a backend pin is
        // not a usable continuation tip either.
        let mut unpinned = response("key", "unpinned-newer");
        unpinned.parent_response_id = Some(final_tip.id.clone());
        unpinned.conversation_id = Some("conversation".into());
        unpinned.status = "completed".into();
        unpinned.response = Some(json!({"id": "unpinned-newer", "output": []}));
        db.insert_response(&unpinned).await.unwrap();
        assert_eq!(db.prune_expired_responses(timestamp, 30).await.unwrap(), 0);

        let mut usable = response("key", "usable-newer");
        usable.parent_response_id = Some(final_tip.id.clone());
        usable.conversation_id = Some("conversation".into());
        usable.status = "completed".into();
        usable.response = Some(json!({"id": "usable-newer", "output": []}));
        usable.backend_id = Some("backend-new".into());
        db.insert_response(&usable).await.unwrap();
        assert_eq!(db.prune_expired_responses(timestamp, 30).await.unwrap(), 1);
        let remaining: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM response_state WHERE api_key_id = 'key' AND id = 'final-tip'",
        )
        .fetch_one(&db.pool)
        .await
        .unwrap();
        assert_eq!(remaining, 0);

        // Deleting the old response row retains its conversation item but
        // unlinks it; the usable successor retains the history and backend pin.
        let items = db
            .list_conversation_items("key", "conversation")
            .await
            .unwrap();
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].response_id, None);
        let latest = db
            .load_latest_response("key", "conversation")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(latest.id, "usable-newer");
        assert_eq!(latest.backend_id.as_deref(), Some("backend-new"));
    }

    #[tokio::test]
    async fn online_sweep_uses_legacy_cutoff_and_protects_active_work() {
        let (db, _dir) = temp_db().await;
        let timestamp = now_ms();
        let mut legacy_old = response("key", "legacy-old");
        legacy_old.status = "completed".into();
        db.insert_response(&legacy_old).await.unwrap();
        set_response_timestamps(&db, "key", "legacy-old", timestamp - 2 * DAY_MS).await;
        let mut legacy_recent = response("key", "legacy-recent");
        legacy_recent.status = "completed".into();
        db.insert_response(&legacy_recent).await.unwrap();
        set_response_timestamps(&db, "key", "legacy-recent", timestamp).await;

        let mut expired = response("key", "expired");
        expired.status = "failed".into();
        expired.expires_at = Some(timestamp - 1);
        db.insert_response(&expired).await.unwrap();
        let mut active = response("key", "active");
        active.status = "in_progress".into();
        active.expires_at = Some(timestamp - 1);
        db.insert_response(&active).await.unwrap();

        let mut parent = response("key", "parent");
        parent.status = "completed".into();
        parent.expires_at = Some(timestamp - 1);
        db.insert_response(&parent).await.unwrap();
        let mut child = response("key", "child");
        child.parent_response_id = Some(parent.id.clone());
        child.status = "queued".into();
        // Even a legacy expired active child protects its parent from the
        // online sweep; active rows themselves are never sweep targets.
        child.expires_at = Some(timestamp - 1);
        db.insert_response(&child).await.unwrap();

        assert_eq!(db.prune_expired_responses(timestamp, 1).await.unwrap(), 2);
        let remaining: i64 = sqlx::query_scalar("SELECT count(*) FROM response_state")
            .fetch_one(&db.pool)
            .await
            .unwrap();
        assert_eq!(remaining, 4);
        assert!(
            db.load_response("key", "legacy-recent")
                .await
                .unwrap()
                .is_some()
        );
        for id in ["active", "parent", "child"] {
            let count: i64 = sqlx::query_scalar(
                "SELECT count(*) FROM response_state WHERE api_key_id = 'key' AND id = ?1",
            )
            .bind(id)
            .fetch_one(&db.pool)
            .await
            .unwrap();
            assert_eq!(count, 1, "{id} was pruned");
        }
    }

    #[tokio::test]
    async fn hidden_expired_tip_fails_continuation_and_reservation() {
        let (db, _dir) = temp_db().await;
        let timestamp = now_ms();
        db.insert_conversation(&NewConversation::new("key", "conversation"))
            .await
            .unwrap();
        let conversation = db
            .load_conversation("key", "conversation")
            .await
            .unwrap()
            .unwrap();
        let mut tip = response("key", "expired-tip");
        tip.conversation_id = Some("conversation".into());
        tip.status = "completed".into();
        tip.response = Some(json!({"id": "expired-tip", "output": []}));
        tip.backend_id = Some("backend-old".into());
        tip.expires_at = Some(timestamp - 1);
        db.insert_response(&tip).await.unwrap();

        let error = db
            .load_continuation_snapshot("key", None, Some("conversation"))
            .await
            .unwrap_err();
        assert!(is_constraint_error(&error), "{error:#}");

        let mut parentless = response("key", "parentless-root");
        parentless.conversation_id = Some("conversation".into());
        parentless.status = "in_progress".into();
        assert!(
            !db.insert_response_reserved(
                &parentless,
                Some(conversation.version),
                Some(conversation.generation.as_str()),
            )
            .await
            .unwrap()
        );
        assert!(
            db.load_response("key", "parentless-root")
                .await
                .unwrap()
                .is_none()
        );
    }

    #[tokio::test]
    async fn failed_second_parentless_attempt_does_not_block_retry_without_completed_tip() {
        let (db, _dir) = temp_db().await;
        db.insert_conversation(&NewConversation::new("key", "conversation"))
            .await
            .unwrap();
        let conversation = db
            .load_conversation("key", "conversation")
            .await
            .unwrap()
            .unwrap();

        // Two parentless attempts failed before any completed, bodied
        // response existed in the conversation. No usable tip should have
        // been attached, so the history must not be treated as a conflict.
        for id in ["first-failed", "second-failed"] {
            let mut failed = response("key", id);
            failed.conversation_id = Some("conversation".into());
            failed.status = "failed".into();
            failed.response = Some(json!({"id": id, "status": "failed"}));
            db.insert_response(&failed).await.unwrap();
        }
        assert!(
            db.load_continuation_snapshot("key", None, Some("conversation"))
                .await
                .is_ok()
        );

        let mut retry = response("key", "retry");
        retry.conversation_id = Some("conversation".into());
        retry.status = "in_progress".into();
        assert!(
            db.insert_response_reserved(
                &retry,
                Some(conversation.version),
                Some(conversation.generation.as_str()),
            )
            .await
            .unwrap()
        );
    }

    #[tokio::test]
    async fn parentless_attempt_after_completed_tip_still_blocks_continuation() {
        let (db, _dir) = temp_db().await;
        db.insert_conversation(&NewConversation::new("key", "conversation"))
            .await
            .unwrap();
        let conversation = db
            .load_conversation("key", "conversation")
            .await
            .unwrap()
            .unwrap();

        let mut tip = response("key", "completed-tip");
        tip.conversation_id = Some("conversation".into());
        tip.status = "completed".into();
        tip.response = Some(json!({"id": "completed-tip", "output": []}));
        tip.backend_id = Some("backend-old".into());
        db.insert_response(&tip).await.unwrap();

        // A parentless attempt that fails after a usable tip existed should
        // have been attached to it; the history is unsafe to continue from.
        let mut orphaned = response("key", "parentless-failed");
        orphaned.conversation_id = Some("conversation".into());
        orphaned.status = "failed".into();
        orphaned.response = Some(json!({"id": "parentless-failed", "status": "failed"}));
        db.insert_response(&orphaned).await.unwrap();

        let error = db
            .load_continuation_snapshot("key", None, Some("conversation"))
            .await
            .unwrap_err();
        assert!(is_constraint_error(&error), "{error:#}");

        let mut retry = response("key", "retry");
        retry.conversation_id = Some("conversation".into());
        retry.status = "in_progress".into();
        assert!(
            !db.insert_response_reserved(
                &retry,
                Some(conversation.version),
                Some(conversation.generation.as_str()),
            )
            .await
            .unwrap()
        );
    }

    #[tokio::test]
    async fn parentless_active_successor_cannot_prune_or_replay_hidden_tip() {
        let (db, _dir) = temp_db().await;
        let timestamp = now_ms();
        db.insert_conversation(&NewConversation::new("key", "conversation"))
            .await
            .unwrap();
        let mut tip = response("key", "expired-tip");
        tip.conversation_id = Some("conversation".into());
        tip.status = "completed".into();
        tip.response = Some(json!({"id": "expired-tip", "output": []}));
        tip.backend_id = Some("backend-old".into());
        tip.expires_at = Some(timestamp - 1);
        db.insert_response(&tip).await.unwrap();

        // Simulate a row created by the old parentless-reservation bug. A
        // direct insert bypasses the new reservation guard on purpose.
        let mut successor = response("key", "parentless-active");
        successor.conversation_id = Some("conversation".into());
        successor.status = "in_progress".into();
        successor.backend_id = Some("backend-root".into());
        db.insert_response(&successor).await.unwrap();
        assert_eq!(db.prune_expired_responses(timestamp, 30).await.unwrap(), 0);
        let remaining: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM response_state WHERE api_key_id = 'key' AND id = 'expired-tip'",
        )
        .fetch_one(&db.pool)
        .await
        .unwrap();
        assert_eq!(remaining, 1);

        assert!(
            db.update_active_response_for(
                "key",
                "parentless-active",
                None,
                Some("conversation"),
                "failed",
                Some(json!({"id": "parentless-active", "status": "failed"})),
                30,
            )
            .await
            .unwrap()
        );
        assert!(
            db.load_latest_response("key", "conversation")
                .await
                .unwrap()
                .is_none()
        );
        let error = db
            .load_continuation_snapshot("key", None, Some("conversation"))
            .await
            .unwrap_err();
        assert!(is_constraint_error(&error), "{error:#}");
    }

    #[tokio::test]
    async fn legacy_deadline_is_materialized_before_reads_and_pruning() {
        let (db, _dir) = temp_db().await;
        let timestamp = now_ms();
        db.insert_conversation(&NewConversation::new("key", "conversation"))
            .await
            .unwrap();
        let mut legacy = response("key", "legacy-tip");
        legacy.conversation_id = Some("conversation".into());
        legacy.status = "completed".into();
        legacy.response = Some(json!({"id": "legacy-tip", "output": []}));
        legacy.backend_id = Some("backend-old".into());
        db.insert_response(&legacy).await.unwrap();
        set_response_timestamps(&db, "key", "legacy-tip", timestamp - 2 * DAY_MS).await;
        assert!(
            db.load_response("key", "legacy-tip")
                .await
                .unwrap()
                .is_some()
        );

        assert_eq!(db.prune_expired_responses(timestamp, 1).await.unwrap(), 0);
        let expires_at: Option<i64> = sqlx::query_scalar(
            "SELECT expires_at FROM response_state WHERE api_key_id = 'key' AND id = 'legacy-tip'",
        )
        .fetch_one(&db.pool)
        .await
        .unwrap();
        assert_eq!(expires_at, Some(timestamp));
        assert!(
            db.load_response("key", "legacy-tip")
                .await
                .unwrap()
                .is_none()
        );
        assert!(
            db.load_latest_response("key", "conversation")
                .await
                .unwrap()
                .is_none()
        );
        let error = db
            .load_continuation_snapshot("key", None, Some("conversation"))
            .await
            .unwrap_err();
        assert!(is_constraint_error(&error), "{error:#}");
    }

    #[tokio::test]
    async fn item_ids_are_nonempty_unique_and_delete_refreshes_conversation() {
        let (db, _dir) = temp_db().await;
        db.insert_conversation(&NewConversation::new("key", "conversation"))
            .await
            .unwrap();
        assert!(
            db.insert_conversation_item(&NewConversationItem::new_append(
                "key",
                "conversation",
                "",
                json!({}),
            ))
            .await
            .is_err()
        );
        let item = NewConversationItem::new_append("key", "conversation", "same", json!({"n": 1}));
        db.insert_conversation_item(&item).await.unwrap();
        assert!(db.insert_conversation_item(&item).await.is_err());
        let before = db
            .load_conversation("key", "conversation")
            .await
            .unwrap()
            .unwrap();
        assert!(
            db.delete_conversation_item("key", "conversation", "same")
                .await
                .unwrap()
        );
        let after = db
            .load_conversation("key", "conversation")
            .await
            .unwrap()
            .unwrap();
        assert!(after.updated_at >= before.updated_at);
        assert_eq!(after.version, before.version + 1);
        assert!(
            !db.delete_conversation_item("key", "conversation", "same")
                .await
                .unwrap()
        );
    }

    #[tokio::test]
    async fn legacy_positions_are_ignored_by_appends() {
        let (db, _dir) = temp_db().await;
        db.insert_conversation(&NewConversation::new("key", "conversation"))
            .await
            .unwrap();
        let item = NewConversationItem::new("key", "conversation", 999, "legacy", json!({}));
        db.insert_conversation_item(&item).await.unwrap();
        let items = db
            .list_conversation_items("key", "conversation")
            .await
            .unwrap();
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].position, 0);
        assert!(
            db.delete_conversation_item("key", "conversation", "legacy")
                .await
                .unwrap()
        );
    }

    #[tokio::test]
    async fn initial_conversation_items_are_atomic_and_ordered() {
        let (db, _dir) = temp_db().await;
        let conversation = NewConversation::new("key", "conversation");
        let items = vec![
            NewConversationItem::new_append("key", "conversation", "one", json!({"n": 1})),
            NewConversationItem::new_append("key", "conversation", "two", json!({"n": 2})),
        ];
        db.insert_conversation_with_items(&conversation, &items)
            .await
            .unwrap();
        let state = db
            .load_conversation("key", "conversation")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(state.version, 1);
        assert_eq!(
            db.list_conversation_items("key", "conversation")
                .await
                .unwrap()
                .iter()
                .map(|item| (item.position, item.item_id.as_str()))
                .collect::<Vec<_>>(),
            [(0, "one"), (1, "two")]
        );

        let duplicate = NewConversation::new("key", "duplicate");
        let duplicate_items = vec![
            NewConversationItem::new_append("key", "duplicate", "same", json!({})),
            NewConversationItem::new_append("key", "duplicate", "same", json!({})),
        ];
        assert!(
            db.insert_conversation_with_items(&duplicate, &duplicate_items)
                .await
                .is_err()
        );
        assert!(
            db.load_conversation("key", "duplicate")
                .await
                .unwrap()
                .is_none()
        );
    }

    #[tokio::test]
    #[allow(clippy::too_many_lines)]
    async fn checked_management_mutations_wait_for_idle_conversations() {
        let (db, _dir) = temp_db().await;
        let initial = NewConversationItem::new_append(
            "key",
            "conversation",
            "initial",
            json!({"type": "message"}),
        );
        db.insert_conversation_with_items(
            &NewConversation::new("key", "conversation"),
            std::slice::from_ref(&initial),
        )
        .await
        .unwrap();
        let mut active = response("key", "active");
        active.conversation_id = Some("conversation".into());
        db.insert_response(&active).await.unwrap();
        let before = db
            .load_conversation("key", "conversation")
            .await
            .unwrap()
            .unwrap();
        let appended = NewConversationItem::new_append(
            "key",
            "conversation",
            "appended",
            json!({"type": "message"}),
        );

        assert!(
            !db.append_conversation_items_checked(
                "key",
                "conversation",
                std::slice::from_ref(&appended),
                before.version,
                before.generation.as_str(),
            )
            .await
            .unwrap()
        );
        assert!(
            !db.insert_conversation_item_for(
                &appended,
                before.version,
                before.generation.as_str(),
            )
            .await
            .unwrap()
        );
        assert!(
            !db.delete_conversation_item_for(
                "key",
                "conversation",
                "initial",
                before.version,
                before.generation.as_str(),
            )
            .await
            .unwrap()
        );
        assert!(
            !db.update_conversation_for(
                "key",
                "conversation",
                json!({"owner": "blocked"}),
                before.version,
                before.generation.as_str(),
            )
            .await
            .unwrap()
        );
        let blocked = db
            .load_conversation("key", "conversation")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(blocked.version, before.version);
        assert_eq!(blocked.metadata, before.metadata);
        assert_eq!(
            db.list_conversation_items("key", "conversation")
                .await
                .unwrap()
                .len(),
            1
        );

        // Terminalizing the response does not itself advance the conversation
        // revision, so the same captured revision can now be used by management.
        assert!(
            db.update_response(
                "key",
                "active",
                "completed",
                Some(json!({"id": "active", "output": []})),
                TEST_RESPONSES_DAYS,
            )
            .await
            .unwrap()
        );
        assert!(
            db.append_conversation_items_checked(
                "key",
                "conversation",
                std::slice::from_ref(&appended),
                before.version,
                before.generation.as_str(),
            )
            .await
            .unwrap()
        );
        let appended_state = db
            .load_conversation("key", "conversation")
            .await
            .unwrap()
            .unwrap();
        assert!(appended_state.version > before.version);
        assert!(
            db.delete_conversation_item_for(
                "key",
                "conversation",
                "initial",
                appended_state.version,
                appended_state.generation.as_str(),
            )
            .await
            .unwrap()
        );
        let deleted_state = db
            .load_conversation("key", "conversation")
            .await
            .unwrap()
            .unwrap();
        assert!(
            db.update_conversation_for(
                "key",
                "conversation",
                json!({"owner": "idle"}),
                deleted_state.version,
                deleted_state.generation.as_str(),
            )
            .await
            .unwrap()
        );
    }

    #[tokio::test]
    async fn idle_conversation_delete_rejects_active_responses() {
        let (db, _dir) = temp_db().await;
        db.insert_conversation(&NewConversation::new("key", "conversation"))
            .await
            .unwrap();
        let mut active = response("key", "active");
        active.conversation_id = Some("conversation".into());
        db.insert_response(&active).await.unwrap();
        assert_eq!(
            db.delete_conversation_if_idle("key", "conversation")
                .await
                .unwrap(),
            Some(false)
        );
        assert!(
            db.load_conversation("key", "conversation")
                .await
                .unwrap()
                .is_some()
        );

        assert!(
            db.update_response(
                "key",
                "active",
                "completed",
                Some(json!({"id": "active", "output": []})),
                TEST_RESPONSES_DAYS,
            )
            .await
            .unwrap()
        );
        assert_eq!(
            db.delete_conversation_if_idle("key", "conversation")
                .await
                .unwrap(),
            Some(true)
        );
        assert_eq!(
            db.delete_conversation_if_idle("key", "conversation")
                .await
                .unwrap(),
            None
        );
    }

    #[tokio::test]
    async fn conversation_history_delete_requires_a_newer_usable_response() {
        let (db, _dir) = temp_db().await;
        db.insert_conversation(&NewConversation::new("key", "conversation"))
            .await
            .unwrap();
        let mut first = response("key", "first");
        first.conversation_id = Some("conversation".into());
        first.status = "completed".into();
        first.response = Some(json!({"id": "first", "output": []}));
        db.insert_response(&first).await.unwrap();
        assert!(!db.delete_response_if_safe("key", "first").await.unwrap());

        let mut second = response("key", "second");
        second.conversation_id = Some("conversation".into());
        second.parent_response_id = Some("first".into());
        second.status = "completed".into();
        second.response = Some(json!({"id": "second", "output": []}));
        second.backend_id = Some("backend-new".into());
        db.insert_response(&second).await.unwrap();
        assert!(db.delete_response_if_safe("key", "first").await.unwrap());
        assert!(!db.delete_response_if_safe("key", "second").await.unwrap());
        assert!(db.load_response("key", "second").await.unwrap().is_some());
    }

    #[tokio::test]
    async fn conversation_history_delete_rejects_parentless_active_or_unpinned_successors() {
        let (db, _dir) = temp_db().await;
        db.insert_conversation(&NewConversation::new("key", "conversation"))
            .await
            .unwrap();
        let mut first = response("key", "first");
        first.conversation_id = Some("conversation".into());
        first.status = "completed".into();
        first.response = Some(json!({"id": "first", "output": []}));
        first.backend_id = Some("backend-old".into());
        db.insert_response(&first).await.unwrap();

        // A newer completed, bodied, pinned response that is not directly
        // attached to the target does not preserve its history.
        let mut parentless = response("key", "parentless-newer");
        parentless.conversation_id = Some("conversation".into());
        parentless.status = "completed".into();
        parentless.response = Some(json!({"id": "parentless-newer", "output": []}));
        parentless.backend_id = Some("backend-new".into());
        db.insert_response(&parentless).await.unwrap();
        assert!(!db.delete_response_if_safe("key", "first").await.unwrap());

        // Neither does a newer active row, attached or not.
        let mut active = response("key", "active-newer");
        active.conversation_id = Some("conversation".into());
        active.status = "in_progress".into();
        db.insert_response(&active).await.unwrap();
        assert!(!db.delete_response_if_safe("key", "first").await.unwrap());

        // A directly attached completed, bodied successor without a backend
        // pin is not usable either.
        let mut unpinned = response("key", "unpinned-newer");
        unpinned.conversation_id = Some("conversation".into());
        unpinned.parent_response_id = Some("first".into());
        unpinned.status = "completed".into();
        unpinned.response = Some(json!({"id": "unpinned-newer", "output": []}));
        db.insert_response(&unpinned).await.unwrap();
        assert!(!db.delete_response_if_safe("key", "first").await.unwrap());

        // Only a directly attached completed, bodied, backend-pinned
        // successor authorizes the deletion.
        let mut usable = response("key", "usable-newer");
        usable.conversation_id = Some("conversation".into());
        usable.parent_response_id = Some("first".into());
        usable.status = "completed".into();
        usable.response = Some(json!({"id": "usable-newer", "output": []}));
        usable.backend_id = Some("backend-new".into());
        db.insert_response(&usable).await.unwrap();
        assert!(db.delete_response_if_safe("key", "first").await.unwrap());
        assert!(db.load_response("key", "first").await.unwrap().is_none());
    }

    #[tokio::test]
    async fn terminal_response_delete_rejects_active_children() {
        let (db, _dir) = temp_db().await;
        let mut parent = response("key", "parent");
        parent.status = "completed".into();
        parent.response = Some(json!({"id": "parent", "output": []}));
        db.insert_response(&parent).await.unwrap();
        let mut child = response("key", "child");
        child.parent_response_id = Some("parent".into());
        child.status = "in_progress".into();
        db.insert_response(&child).await.unwrap();

        assert!(!db.delete_response_if_safe("key", "parent").await.unwrap());
        assert!(db.load_response("key", "parent").await.unwrap().is_some());
        assert!(
            db.update_response(
                "key",
                "child",
                "completed",
                Some(json!({"id": "child", "output": []})),
                TEST_RESPONSES_DAYS,
            )
            .await
            .unwrap()
        );
        assert!(db.delete_response_if_safe("key", "parent").await.unwrap());
        assert!(db.load_response("key", "parent").await.unwrap().is_none());
    }

    #[tokio::test]
    async fn reserved_insert_fences_active_and_stale_conversation_revisions() {
        let (db, dir) = temp_db().await;
        let peer = Db::open(&dir.path().join("test.sqlite")).await.unwrap();
        db.insert_conversation(&NewConversation::new("key", "conversation"))
            .await
            .unwrap();
        let generation = conversation_generation(&db, "key", "conversation").await;

        let mut first = response("key", "resp_first");
        first.conversation_id = Some("conversation".into());
        first.status = "in_progress".into();
        assert!(
            db.insert_response_reserved(&first, Some(0), Some(generation.as_str()))
                .await
                .unwrap()
        );

        let mut second = response("key", "resp_second");
        second.conversation_id = Some("conversation".into());
        second.status = "in_progress".into();
        assert!(
            !peer
                .insert_response_reserved(&second, Some(0), Some(generation.as_str()))
                .await
                .unwrap()
        );
        assert!(
            db.load_response("key", "resp_second")
                .await
                .unwrap()
                .is_none()
        );

        // A terminal batch advances the revision. A request that prepared before
        // that commit must not start generation with the old history.
        let mut completed = first.clone();
        completed.status = "completed".into();
        completed.response = Some(json!({"id": "resp_first", "output": []}));
        assert!(
            db.save_response_batch(
                &completed,
                &[],
                &[],
                Some(0),
                Some(generation.as_str()),
                true,
                TEST_RESPONSES_DAYS,
            )
            .await
            .unwrap()
        );
        assert!(
            !peer
                .insert_response_reserved(&second, Some(0), Some(generation.as_str()))
                .await
                .unwrap()
        );
        assert!(
            peer.insert_response_reserved(&second, Some(1), Some(generation.as_str()))
                .await
                .unwrap()
        );
        peer.close().await;
    }

    #[tokio::test]
    async fn reserved_insert_fences_parent_only_continuations() {
        let (db, dir) = temp_db().await;
        let peer = Db::open(&dir.path().join("test.sqlite")).await.unwrap();
        let mut parent = response("key", "parent");
        parent.status = "completed".into();
        parent.response = Some(json!({"id": "parent", "output": []}));
        db.insert_response(&parent).await.unwrap();

        let mut first = response("key", "child_first");
        first.parent_response_id = Some("parent".into());
        first.status = "in_progress".into();
        assert!(
            db.insert_response_reserved(&first, None, None)
                .await
                .unwrap()
        );
        let mut second = response("key", "child_second");
        second.parent_response_id = Some("parent".into());
        second.status = "in_progress".into();
        assert!(
            !peer
                .insert_response_reserved(&second, None, None)
                .await
                .unwrap()
        );
        peer.close().await;
    }

    #[tokio::test]
    async fn continuation_snapshot_is_stable_across_delete_recreate() {
        let (db, dir) = temp_db().await;
        let peer = Db::open(&dir.path().join("test.sqlite")).await.unwrap();
        let key = "key";
        let id = "conversation";
        let old_item =
            NewConversationItem::new_append(key, id, "item-old", json!({"instance": "old"}));
        db.insert_conversation_with_items(&NewConversation::new(key, id), &[old_item])
            .await
            .unwrap();
        let old_generation = db
            .load_conversation(key, id)
            .await
            .unwrap()
            .unwrap()
            .generation;
        let mut old_parent = response(key, "resp_old");
        old_parent.conversation_id = Some(id.into());
        old_parent.status = "completed".into();
        old_parent.response = Some(json!({"id": "resp_old", "status": "completed", "output": []}));
        old_parent.backend_id = Some("old-backend".into());
        db.insert_response(&old_parent).await.unwrap();

        // Establish the read snapshot with the same parent read used by a
        // previous_response_id continuation. WAL lets the peer commit while
        // this transaction remains open.
        let timestamp = now_ms();
        let mut read_tx = db.pool.begin().await.unwrap();
        let parent = load_response_with(&mut *read_tx, key, "resp_old", timestamp)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(parent.conversation_id.as_deref(), Some(id));

        assert!(peer.delete_conversation(key, id).await.unwrap());
        let new_item =
            NewConversationItem::new_append(key, id, "item-new", json!({"instance": "new"}));
        peer.insert_conversation_with_items(&NewConversation::new(key, id), &[new_item])
            .await
            .unwrap();
        let mut new_response = response(key, "resp_new");
        new_response.conversation_id = Some(id.into());
        new_response.status = "completed".into();
        new_response.response =
            Some(json!({"id": "resp_new", "status": "completed", "output": []}));
        new_response.backend_id = Some("new-backend".into());
        peer.insert_response(&new_response).await.unwrap();

        // The helper reads the parent again and then the conversation, items,
        // and latest response. None may observe the committed new generation.
        let snapshot =
            load_continuation_snapshot_with(&mut read_tx, key, Some("resp_old"), None, timestamp)
                .await
                .unwrap();
        let conversation = snapshot.conversation.unwrap();
        assert_eq!(conversation.conversation.generation, old_generation);
        assert_eq!(conversation.items.len(), 1);
        assert_eq!(conversation.items[0].item["instance"], "old");
        let latest = conversation.latest.unwrap();
        assert_eq!(latest.id, "resp_old");
        assert_eq!(latest.backend_id.as_deref(), Some("old-backend"));
        read_tx.commit().await.unwrap();

        // A new read sees only the recreated generation, never a mixture.
        let current = db
            .load_continuation_snapshot(key, None, Some(id))
            .await
            .unwrap()
            .conversation
            .unwrap();
        assert_ne!(current.conversation.generation, old_generation);
        assert_eq!(current.items[0].item["instance"], "new");
        assert_eq!(current.latest.unwrap().id, "resp_new");
        peer.close().await;
    }

    #[tokio::test]
    async fn latest_response_includes_empty_and_active_tips_deterministically() {
        let (db, _dir) = temp_db().await;
        db.insert_conversation(&NewConversation::new("key", "conversation"))
            .await
            .unwrap();
        for (id, timestamp, body) in [
            (
                "resp_empty_old",
                100,
                json!({"id": "resp_empty_old", "output": []}),
            ),
            (
                "resp_empty_new",
                200,
                json!({"id": "resp_empty_new", "output": []}),
            ),
        ] {
            let mut row = response("key", id);
            row.conversation_id = Some("conversation".into());
            row.status = "completed".into();
            row.response = Some(body);
            db.insert_response(&row).await.unwrap();
            set_response_timestamps(&db, "key", id, timestamp).await;
        }
        let empty_tip = db
            .load_latest_response("key", "conversation")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(empty_tip.id, "resp_empty_new");
        assert_eq!(empty_tip.response.unwrap()["output"], json!([]));

        for id in ["resp_active_a", "resp_active_z"] {
            let mut row = response("key", id);
            row.conversation_id = Some("conversation".into());
            row.status = "in_progress".into();
            db.insert_response(&row).await.unwrap();
            set_response_timestamps(&db, "key", id, 300).await;
        }

        // The active rows have no response body and no conversation items. They
        // still win the tip selection, and the sequence breaks equal-timestamp ties.
        let latest = db
            .load_latest_response("key", "conversation")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(latest.id, "resp_active_z");
        assert_eq!(latest.status, "in_progress");
        assert_eq!(latest.response, None);
        assert_eq!(
            db.list_conversation_items("key", "conversation")
                .await
                .unwrap(),
            []
        );
    }

    #[tokio::test]
    async fn latest_response_uses_sequence_for_same_timestamp_completed_rows() {
        let (db, _dir) = temp_db().await;
        db.insert_conversation(&NewConversation::new("key", "conversation"))
            .await
            .unwrap();
        let generation = conversation_generation(&db, "key", "conversation").await;

        // The old ID tie-breaker would choose resp_z_first. Insert the other
        // completed turn second through the reserved path to exercise both
        // sequence-allocation statements with identical timestamps.
        let mut first = response("key", "resp_z_first");
        first.conversation_id = Some("conversation".into());
        first.status = "completed".into();
        first.response = Some(json!({"id": "resp_z_first", "output": []}));
        db.insert_response(&first).await.unwrap();
        set_response_timestamps(&db, "key", "resp_z_first", 100).await;

        let mut second = response("key", "resp_a_second");
        second.conversation_id = Some("conversation".into());
        second.status = "completed".into();
        second.response = Some(json!({"id": "resp_a_second", "output": []}));
        assert!(
            db.insert_response_reserved(&second, Some(0), Some(generation.as_str()))
                .await
                .unwrap()
        );
        set_response_timestamps(&db, "key", "resp_a_second", 100).await;

        let sequences = sqlx::query_as::<_, (String, i64)>(
            "SELECT id, sequence FROM response_state
             WHERE api_key_id = 'key' AND conversation_id = 'conversation'
             ORDER BY sequence",
        )
        .fetch_all(&db.pool)
        .await
        .unwrap();
        assert_eq!(
            sequences,
            [
                ("resp_z_first".to_owned(), 1),
                ("resp_a_second".to_owned(), 2),
            ]
        );
        assert_eq!(
            db.load_latest_response("key", "conversation")
                .await
                .unwrap()
                .unwrap()
                .id,
            "resp_a_second"
        );
    }

    #[tokio::test]
    async fn latest_response_skips_unsuccessful_tips_and_keeps_active_conflicts() {
        let (db, _dir) = temp_db().await;
        db.insert_conversation(&NewConversation::new("key", "conversation"))
            .await
            .unwrap();
        let mut completed = response("key", "resp_completed");
        completed.conversation_id = Some("conversation".into());
        completed.status = "completed".into();
        completed.response = Some(json!({"id": "resp_completed", "output": []}));
        db.insert_response(&completed).await.unwrap();
        set_response_timestamps(&db, "key", "resp_completed", 100).await;

        for (index, (id, status)) in [
            ("resp_failed", "failed"),
            ("resp_cancelled", "cancelled"),
            ("resp_incomplete", "incomplete"),
            // Offline recovery also stores a failed terminal snapshot.
            ("resp_recovered", "failed"),
        ]
        .into_iter()
        .enumerate()
        {
            let mut unsuccessful = response("key", id);
            unsuccessful.conversation_id = Some("conversation".into());
            unsuccessful.status = status.into();
            unsuccessful.response = Some(if status == "failed" {
                json!({"id": id, "status": status, "error": {"code": "server_error"}})
            } else {
                json!({"id": id, "status": status, "output": []})
            });
            db.insert_response(&unsuccessful).await.unwrap();
            set_response_timestamps(&db, "key", id, 200 + i64::try_from(index).unwrap()).await;
            assert_eq!(
                db.load_latest_response("key", "conversation")
                    .await
                    .unwrap()
                    .unwrap()
                    .id,
                "resp_completed"
            );
        }

        let mut bodyless = response("key", "resp_bodyless");
        bodyless.conversation_id = Some("conversation".into());
        bodyless.status = "completed".into();
        db.insert_response(&bodyless).await.unwrap();
        set_response_timestamps(&db, "key", "resp_bodyless", 600).await;
        assert_eq!(
            db.load_latest_response("key", "conversation")
                .await
                .unwrap()
                .unwrap()
                .id,
            "resp_completed"
        );

        let mut active = response("key", "resp_active");
        active.conversation_id = Some("conversation".into());
        active.status = "in_progress".into();
        db.insert_response(&active).await.unwrap();
        set_response_timestamps(&db, "key", "resp_active", 700).await;
        assert_eq!(
            db.load_latest_response("key", "conversation")
                .await
                .unwrap()
                .unwrap()
                .id,
            "resp_active"
        );

        // A newer unsuccessful row must not hide the active conflict either.
        let mut failed = response("key", "resp_failed_after_active");
        failed.conversation_id = Some("conversation".into());
        failed.status = "failed".into();
        failed.response = Some(json!({"id": "resp_failed_after_active", "status": "failed"}));
        db.insert_response(&failed).await.unwrap();
        set_response_timestamps(&db, "key", "resp_failed_after_active", 800).await;
        assert_eq!(
            db.load_latest_response("key", "conversation")
                .await
                .unwrap()
                .unwrap()
                .id,
            "resp_active"
        );
    }

    #[tokio::test]
    async fn latest_response_skips_expired_rows_and_is_owner_scoped() {
        let (db, _dir) = temp_db().await;
        for key in ["key-a", "key-b"] {
            db.insert_conversation(&NewConversation::new(key, "shared"))
                .await
                .unwrap();
        }
        let mut older = response("key-a", "resp_older");
        older.conversation_id = Some("shared".into());
        older.status = "completed".into();
        older.response = Some(json!({"id": "resp_older", "output": []}));
        db.insert_response(&older).await.unwrap();
        set_response_timestamps(&db, "key-a", "resp_older", 100).await;

        let mut expired = response("key-a", "resp_expired");
        expired.conversation_id = Some("shared".into());
        expired.expires_at = Some(now_ms() - 1);
        db.insert_response(&expired).await.unwrap();
        set_response_timestamps(&db, "key-a", "resp_expired", 300).await;

        let mut other = response("key-b", "resp_other");
        other.conversation_id = Some("shared".into());
        db.insert_response(&other).await.unwrap();
        set_response_timestamps(&db, "key-b", "resp_other", 200).await;

        assert_eq!(
            db.load_latest_response("key-a", "shared")
                .await
                .unwrap()
                .unwrap()
                .id,
            "resp_older"
        );
        assert_eq!(
            db.load_latest_response("key-b", "shared")
                .await
                .unwrap()
                .unwrap()
                .id,
            "resp_other"
        );
        assert!(
            db.load_latest_response("key-c", "shared")
                .await
                .unwrap()
                .is_none()
        );
    }

    #[tokio::test]
    async fn checked_writes_and_cleanup_reject_parent_unlink_races() {
        let (db, _dir) = temp_db().await;
        db.insert_conversation(&NewConversation::new("key", "conversation"))
            .await
            .unwrap();
        let mut parent = response("key", "parent");
        parent.conversation_id = Some("conversation".into());
        db.insert_response(&parent).await.unwrap();
        let mut child = response("key", "child");
        child.parent_response_id = Some("parent".into());
        child.conversation_id = Some("conversation".into());
        child.status = "in_progress".into();
        child.response = Some(json!({
            "id": "child",
            "status": "in_progress",
            "previous_response_id": "parent",
            "conversation": {"id": "conversation"},
            "conversation_id": "conversation"
        }));
        db.insert_response(&child).await.unwrap();

        assert!(db.delete_response("key", "parent").await.unwrap());
        let unlinked = db.load_response("key", "child").await.unwrap().unwrap();
        assert_eq!(unlinked.parent_response_id, None);
        assert_eq!(
            unlinked.response.as_ref().unwrap()["previous_response_id"],
            Value::Null
        );
        assert_eq!(
            unlinked.response.as_ref().unwrap()["conversation"]["id"],
            "conversation"
        );

        // The stale task still carries the old parent and conversation. None of
        // its checked writes or cleanup may resurrect or delete the detached row.
        assert!(!db.update_pending_response_for(&child).await.unwrap());
        assert!(
            !db.update_active_response_for(
                "key",
                "child",
                Some("parent"),
                Some("conversation"),
                "failed",
                Some(json!({"id": "child", "status": "failed"})),
                TEST_RESPONSES_DAYS,
            )
            .await
            .unwrap()
        );
        assert!(
            !db.delete_response_for("key", "child", Some("parent"), Some("conversation"),)
                .await
                .unwrap()
        );
        let after = db.load_response("key", "child").await.unwrap().unwrap();
        assert_eq!(after.status, "in_progress");
        assert_eq!(after.parent_response_id, None);
        assert_eq!(after.response, unlinked.response);

        // A checked update and cleanup still succeed when SQL NULL is the expected
        // parent attachment, rather than disabling the relationship predicates.
        let mut fresh = response("key", "fresh");
        fresh.conversation_id = Some("conversation".into());
        fresh.status = "in_progress".into();
        db.insert_response(&fresh).await.unwrap();
        assert!(db.update_pending_response_for(&fresh).await.unwrap());
        assert!(
            db.update_active_response_for(
                "key",
                "fresh",
                None,
                Some("conversation"),
                "failed",
                Some(json!({"id": "fresh", "status": "failed"})),
                TEST_RESPONSES_DAYS,
            )
            .await
            .unwrap()
        );
        assert!(
            db.delete_response_for("key", "fresh", None, Some("conversation"))
                .await
                .unwrap()
        );
    }

    #[tokio::test]
    async fn checked_writes_reject_conversation_unlink_races_and_normalize_json() {
        let (db, _dir) = temp_db().await;
        db.insert_conversation(&NewConversation::new("key", "conversation"))
            .await
            .unwrap();
        let mut parent = response("key", "parent");
        parent.conversation_id = Some("conversation".into());
        db.insert_response(&parent).await.unwrap();
        let mut child = response("key", "child");
        child.parent_response_id = Some("parent".into());
        child.conversation_id = Some("conversation".into());
        child.status = "in_progress".into();
        child.response = Some(json!({
            "id": "child",
            "status": "in_progress",
            "previous_response_id": "parent",
            "conversation": {"id": "conversation"},
            "conversation_id": "conversation"
        }));
        db.insert_response(&child).await.unwrap();

        assert!(db.delete_conversation("key", "conversation").await.unwrap());
        let unlinked = db.load_response("key", "child").await.unwrap().unwrap();
        assert_eq!(unlinked.parent_response_id, None);
        assert_eq!(unlinked.conversation_id, None);
        let body = unlinked.response.as_ref().unwrap();
        assert_eq!(body["previous_response_id"], Value::Null);
        assert_eq!(body["conversation"], Value::Null);
        assert_eq!(body["conversation_id"], Value::Null);

        assert!(!db.update_pending_response_for(&child).await.unwrap());
        assert!(
            !db.update_active_response_for(
                "key",
                "child",
                Some("parent"),
                Some("conversation"),
                "cancelled",
                Some(json!({"id": "child", "status": "cancelled"})),
                TEST_RESPONSES_DAYS,
            )
            .await
            .unwrap()
        );
        assert!(
            !db.delete_response_for("key", "child", Some("parent"), Some("conversation"),)
                .await
                .unwrap()
        );
        let after = db.load_response("key", "child").await.unwrap().unwrap();
        assert_eq!(after.status, "in_progress");
        assert_eq!(after.response, unlinked.response);
    }

    #[tokio::test]
    async fn terminal_batch_rolls_back_when_delete_unlinks_its_parent() {
        let (db, _dir) = temp_db().await;
        db.insert_conversation(&NewConversation::new("key", "conversation"))
            .await
            .unwrap();
        let mut parent = response("key", "parent");
        parent.conversation_id = Some("conversation".into());
        db.insert_response(&parent).await.unwrap();
        let mut child = response("key", "child");
        child.parent_response_id = Some("parent".into());
        child.conversation_id = Some("conversation".into());
        db.insert_response(&child).await.unwrap();
        let before = db
            .load_conversation("key", "conversation")
            .await
            .unwrap()
            .unwrap();
        assert!(db.delete_response("key", "parent").await.unwrap());

        let mut completed = child;
        completed.status = "completed".into();
        completed.response = Some(json!({"id": "child", "output": []}));
        assert!(
            !db.save_response_batch(
                &completed,
                &[],
                &[],
                Some(before.version),
                Some(before.generation.as_str()),
                false,
                TEST_RESPONSES_DAYS
            )
            .await
            .unwrap()
        );
        let stored = db.load_response("key", "child").await.unwrap().unwrap();
        assert_eq!(stored.status, "pending");
        assert_eq!(stored.response, None);
        assert_eq!(stored.parent_response_id, None);
        assert_eq!(stored.conversation_id.as_deref(), Some("conversation"));
        assert_eq!(
            db.load_conversation("key", "conversation")
                .await
                .unwrap()
                .unwrap()
                .version,
            before.version
        );
    }

    #[tokio::test]
    async fn terminal_batch_rolls_back_when_delete_detaches_its_conversation() {
        let (db, _dir) = temp_db().await;
        db.insert_conversation(&NewConversation::new("key", "conversation"))
            .await
            .unwrap();
        let mut parent = response("key", "parent");
        parent.conversation_id = Some("conversation".into());
        db.insert_response(&parent).await.unwrap();
        let mut pending = response("key", "response");
        pending.parent_response_id = Some("parent".into());
        pending.conversation_id = Some("conversation".into());
        db.insert_response(&pending).await.unwrap();
        let mut item = NewConversationItem::new_append(
            "key",
            "conversation",
            "item",
            json!({"type": "message"}),
        );
        item.response_id = Some("response".into());
        db.insert_conversation_item(&item).await.unwrap();
        let generation = conversation_generation(&db, "key", "conversation").await;
        assert!(db.delete_conversation("key", "conversation").await.unwrap());

        let mut completed = pending;
        completed.status = "completed".into();
        completed.response = Some(json!({"id": "response", "output": []}));
        assert!(
            !db.save_response_batch(
                &completed,
                &[],
                &[],
                Some(0),
                Some(generation.as_str()),
                false,
                TEST_RESPONSES_DAYS,
            )
            .await
            .unwrap()
        );
        let stored = db.load_response("key", "response").await.unwrap().unwrap();
        assert_eq!(stored.status, "pending");
        assert_eq!(stored.response, None);
        assert_eq!(stored.parent_response_id, None);
        assert_eq!(stored.conversation_id, None);
        assert_eq!(
            db.load_response("key", "parent")
                .await
                .unwrap()
                .unwrap()
                .conversation_id,
            None
        );
        let retained = sqlx::query_as::<_, (Option<String>, Option<String>)>(
            "SELECT conversation_id, response_id FROM conversation_item WHERE item_id = 'item'",
        )
        .fetch_one(&db.pool)
        .await
        .unwrap();
        assert_eq!(retained, (None, None));
    }

    #[tokio::test]
    async fn json_null_is_rejected_while_sql_null_round_trips_as_absent() {
        let (db, _dir) = temp_db().await;
        let mut row = response("key", "response");
        row.response = Some(Value::Null);
        assert!(db.insert_response(&row).await.is_err());
        row.response = None;
        db.insert_response(&row).await.unwrap();
        assert_eq!(
            db.load_response("key", "response")
                .await
                .unwrap()
                .unwrap()
                .response,
            None
        );
        assert!(
            db.update_response(
                "key",
                "response",
                "completed",
                Some(Value::Null),
                TEST_RESPONSES_DAYS
            )
            .await
            .is_err()
        );
        assert!(
            db.update_response(
                "key",
                "response",
                "completed",
                Some(json!({"id": "response"})),
                TEST_RESPONSES_DAYS,
            )
            .await
            .unwrap()
        );
        assert_eq!(
            db.load_response("key", "response")
                .await
                .unwrap()
                .unwrap()
                .response,
            Some(json!({"id": "response"}))
        );
    }
}
