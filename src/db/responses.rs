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

/// A conversation as shown in the list of an API key's conversations.
#[derive(Debug, Clone, PartialEq, Eq, FromRow)]
pub struct ConversationSummary {
    pub id: String,
    #[sqlx(json)]
    pub metadata: Value,
    pub created_at: i64,
    pub updated_at: i64,
    pub expires_at: Option<i64>,
    /// The model requested by the newest response of the conversation.
    pub model: Option<String>,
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

/// Number of rows removed by an expiry sweep.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct Pruned {
    pub responses: u64,
    pub conversations: u64,
    pub items: u64,
}

/// Keys of expired terminal responses examined by one successor-pruning
/// chunk, in `(expires_at, api_key_id, id)` order. This is the
/// successor-delete predicate without the successor check: rows retained
/// only because no usable successor exists are still examined, so the
/// sweep cursor can advance past them instead of rescanning them on
/// every chunk. The materialization loop has already drained terminal
/// rows with `expires_at IS NULL AND updated_at <= cutoff`, so only
/// rows with an explicit expiry at or before the sweep timestamp are
/// candidates here. Parameters are `?1` sweep timestamp, `?2`/`?3`/`?4`
/// the exclusive lower `(expires_at, api_key_id, id)` cursor
/// (`(i64::MIN, '', '')` for the first chunk), and `?5` the chunk
/// limit. The row-value comparison lets SQLite seek
/// `response_state_by_expiry`, whose `expires_at` lead column carries
/// the `(api_key_id, id)` primary key after it in a `WITHOUT ROWID`
/// table, instead of scanning `response_state` in primary-key order.
const SUCCESSOR_CANDIDATE_SCAN_SQL: &str = "
    SELECT candidate.expires_at, candidate.api_key_id, candidate.id
    FROM response_state AS candidate
    WHERE candidate.status IN ('completed', 'failed', 'incomplete', 'cancelled')
      AND candidate.expires_at IS NOT NULL
      AND candidate.expires_at <= ?1
      AND (candidate.expires_at, candidate.api_key_id, candidate.id) > (?2, ?3, ?4)
      AND NOT EXISTS (
          SELECT 1 FROM response_state AS child
          WHERE child.api_key_id = candidate.api_key_id
            AND child.parent_response_id = candidate.id
            AND child.status IN ('pending', 'queued', 'in_progress')
      )
    ORDER BY candidate.expires_at, candidate.api_key_id, candidate.id
    LIMIT ?5";

/// Deletes expired terminal responses with a usable successor, restricted
/// to the chunk examined by [`SUCCESSOR_CANDIDATE_SCAN_SQL`]. The full
/// candidate predicate is re-checked here — terminal status, expired, no
/// active direct child, and standalone or any newer usable successor —
/// so a row fetched as a candidate is deleted only when it still
/// qualifies in the same write transaction. The materialization loop
/// has already drained terminal rows with `expires_at IS NULL AND
/// updated_at <= cutoff`, materializing their deadline as the sweep
/// timestamp, so the `expires_at <= ?1` branch covers them and no
/// `expires_at IS NULL` branch is needed. Parameters are `?1` sweep
/// timestamp, `?2`/`?3`/`?4` the exclusive lower
/// `(expires_at, api_key_id, id)` cursor (`(i64::MIN, '', '')` for the
/// first chunk), `?5`/`?6`/`?7` the inclusive upper
/// `(expires_at, api_key_id, id)` key of the last examined candidate,
/// and `?8` the chunk limit. The row-value comparisons let SQLite seek
/// `response_state_by_expiry` — `expires_at` first, with the
/// `(api_key_id, id)` primary key after it in a `WITHOUT ROWID` table —
/// instead of scanning `response_state` in primary-key order.
const SUCCESSOR_DELETE_SQL: &str = "
    DELETE FROM response_state
    WHERE (api_key_id, id) IN (
        SELECT candidate.api_key_id, candidate.id
        FROM response_state AS candidate
        WHERE candidate.status IN ('completed', 'failed', 'incomplete', 'cancelled')
          AND candidate.expires_at IS NOT NULL
          AND candidate.expires_at <= ?1
          AND (candidate.expires_at, candidate.api_key_id, candidate.id) > (?2, ?3, ?4)
          AND (candidate.expires_at, candidate.api_key_id, candidate.id) <= (?5, ?6, ?7)
          AND NOT EXISTS (
              SELECT 1 FROM response_state AS child
              WHERE child.api_key_id = candidate.api_key_id
                AND child.parent_response_id = candidate.id
                AND child.status IN ('pending', 'queued', 'in_progress')
          )
          AND (
              candidate.conversation_id IS NULL
              OR EXISTS (
                  SELECT 1 FROM response_state AS newer
                  WHERE newer.api_key_id = candidate.api_key_id
                    AND newer.conversation_id = candidate.conversation_id
                    AND newer.sequence > candidate.sequence
                    AND newer.expires_at IS NULL
                    AND newer.status = 'completed'
                    AND newer.response_json IS NOT NULL
                    AND newer.backend_id IS NOT NULL
              )
              OR EXISTS (
                  SELECT 1 FROM response_state AS newer
                  WHERE newer.api_key_id = candidate.api_key_id
                    AND newer.conversation_id = candidate.conversation_id
                    AND newer.sequence > candidate.sequence
                    AND newer.expires_at > ?1
                    AND newer.status = 'completed'
                    AND newer.response_json IS NOT NULL
                    AND newer.backend_id IS NOT NULL
              )
          )
        ORDER BY candidate.expires_at, candidate.api_key_id, candidate.id
        LIMIT ?8
    )";

/// Keys of fully-expired conversations examined by one batch, in
/// `(api_key_id, conversation_id)` order. A conversation is a candidate
/// when its tip is an expired terminal response, no row in it is live,
/// and the conversation itself is past retention. Parameters are `?1`
/// sweep timestamp, `?2` retention cutoff, `?3`/`?4` the exclusive
/// lower `(api_key_id, conversation_id)` cursor (`("", "")` for the
/// first batch), and `?5` the batch limit. The row-value comparison
/// lets SQLite seek `response_state_by_conversation_sequence` on its
/// leading `(api_key_id, conversation_id)` columns instead of scanning
/// `response_state` in primary-key order.
const FULLY_EXPIRED_CANDIDATE_SQL: &str = "
    SELECT response.api_key_id, response.conversation_id
    FROM response_state AS response
    WHERE response.conversation_id IS NOT NULL
      AND response.status IN ('completed', 'failed', 'incomplete', 'cancelled')
      AND response.expires_at IS NOT NULL
      AND response.expires_at <= ?1
      AND response.sequence = (
          SELECT MAX(tip.sequence)
          FROM response_state AS tip
          WHERE tip.api_key_id = response.api_key_id
            AND tip.conversation_id = response.conversation_id
      )
      AND EXISTS (
          SELECT 1 FROM conversation_state AS conversation
          WHERE conversation.api_key_id = response.api_key_id
            AND conversation.id = response.conversation_id
            AND (
                (conversation.expires_at IS NOT NULL
                 AND conversation.expires_at <= ?1)
                OR (conversation.expires_at IS NULL
                    AND conversation.updated_at <= ?2)
            )
      )
      AND NOT EXISTS (
          SELECT 1 FROM response_state AS other
          WHERE other.api_key_id = response.api_key_id
            AND other.conversation_id = response.conversation_id
            AND (
                other.status NOT IN ('completed', 'failed', 'incomplete', 'cancelled')
                OR other.expires_at IS NULL
                OR other.expires_at > ?1
            )
      )
      AND (response.api_key_id, response.conversation_id) > (?3, ?4)
    ORDER BY response.api_key_id, response.conversation_id
    LIMIT ?5";

/// Keys of idle conversations examined by one batch, in `(api_key_id,
/// id)` order. A conversation is a candidate when it has no responses
/// and is past retention: an explicit `expires_at` at or before the
/// sweep timestamp takes precedence, and only when there is no
/// explicit deadline is `updated_at` compared against the retention
/// cutoff. Parameters are `?1` sweep timestamp, `?2` retention cutoff,
/// `?3`/`?4` the exclusive lower `(api_key_id, id)` cursor (`("", "")`
/// for the first batch), and `?5` the batch limit. The row-value
/// comparison lets SQLite seek the `conversation_state` primary key
/// instead of scanning the table.
const IDLE_CANDIDATE_SQL: &str = "
    SELECT conversation.api_key_id, conversation.id
    FROM conversation_state AS conversation
    WHERE ((conversation.expires_at IS NOT NULL AND conversation.expires_at <= ?1)
           OR (conversation.expires_at IS NULL AND conversation.updated_at <= ?2))
      AND NOT EXISTS (
          SELECT 1 FROM response_state AS response
          WHERE response.api_key_id = conversation.api_key_id
            AND response.conversation_id = conversation.id
      )
      AND (conversation.api_key_id, conversation.id) > (?3, ?4)
    ORDER BY conversation.api_key_id, conversation.id
    LIMIT ?5";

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
                             (api_key_id, conversation_id, position, item_id, item_json, response_id,
                              created_at)
                         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                    )
                    .bind(&item.api_key_id)
                    .bind(&item.conversation_id)
                    .bind(position)
                    .bind(&item.item_id)
                    .bind(item_json)
                    .bind(&item.response_id)
                    .bind(timestamp)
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
            items: 0,
        })
    }

    /// Removes expired terminal responses without touching any active work.
    /// This is the online-safe counterpart to [`Db::prune_expired`].
    /// Legacy terminal rows with no explicit deadline use `updated_at` plus the
    /// configured retention. Conversation-attached rows also need a newer
    /// completed, bodied, backend-pinned response in the same conversation to
    /// preserve history and backend pin; an active successor cannot authorize
    /// destructive pruning. Any newer usable response qualifies, not only a
    /// direct child, so a chain whose middle rows expire together (or a
    /// failed turn later turns skipped over) still prunes.
    ///
    /// A conversation whose tip (highest `sequence`) is expired, which has
    /// no active or unexpired row, and which is itself past retention — its
    /// explicit `expires_at` is at or before the sweep timestamp, or, when
    /// it has no explicit deadline, its last activity (`updated_at`) is at
    /// or before the retention cutoff — is pruned as a whole instead: its
    /// expired responses, its items, and the
    /// conversation row itself. Deleting the items in the same transaction
    /// is what keeps the deletion fail-closed: once every response is gone
    /// there is no history left to replay, so continuations see a missing
    /// conversation rather than hidden items.
    /// Conversations with no responses are pruned when an explicit
    /// `expires_at` takes precedence and is at or before the sweep
    /// timestamp; only when there is no explicit deadline is `updated_at`
    /// compared against the retention cutoff. Detached items are pruned
    /// once their `created_at` passes the retention cutoff (legacy items
    /// with no `created_at` are already past retention).
    /// The target, child, and successor checks for each conversation share
    /// one write transaction, so a peer cannot change them between the
    /// checks and delete; batches commit independently of each other.
    #[allow(clippy::too_many_lines)]
    pub async fn prune_expired_responses(
        &self,
        timestamp: i64,
        responses_days: u32,
    ) -> Result<Pruned> {
        let mut pruned = Pruned::default();
        // The body runs as an async block so a failure in a later batch can
        // still report the counts committed by earlier batches.
        let result = async {
            const BATCH_SIZE: i64 = 32;
            // The materialization and successor-delete phases are single
            // statements per chunk, so they can drain a large backlog in
            // fewer chunks than the per-conversation loops below.
            const ROW_BATCH_SIZE: i64 = 500;
            // Successor deletes use a smaller chunk: deleting a parent
            // fires the `response_unlink_children` trigger and rewrites
            // its child rows, so a 500-row chunk could hold the write
            // lock too long on a long chain.
            const SUCCESSOR_DELETE_BATCH_SIZE: i64 = 100;
            // Fully-expired batches are bounded by conversations, but a
            // conversation can hold many responses and items; deleting each
            // parent fires the `response_unlink_children` trigger. Cap the
            // number of response and item rows deleted per batch so one
            // batch cannot hold the write lock for a long chain of
            // conversations.
            const RESPONSE_BATCH_BUDGET: u64 = 100;
            const DETACHED_BATCH_SIZE: i64 = 1000;
            let cutoff = retention_cutoff(timestamp, responses_days);
            // Every phase runs in bounded chunks, each in its own write
            // transaction, so a large historical backlog cannot hold the
            // write lock for the whole sweep. `response_state` is WITHOUT
            // ROWID, so chunks are keyed by its composite primary key via
            // an `IN (SELECT ... LIMIT ?)` subquery carrying the full
            // predicate; the statement runs inside `BEGIN IMMEDIATE`, so
            // no peer can change a selected row between selection and
            // update/delete.
            //
            // Materialize expired legacy deadlines before evaluating the
            // sweep. Until a chunk commits, those rows are still visible
            // through the NULL-expiry read predicates and have not been
            // pruned. Afterwards, reads and the sweep both treat them as
            // expired. Protected final tips remain stored until the
            // conversation itself is past retention, but continuation
            // snapshots fail closed instead of replaying their hidden
            // history without a parent and backend pin.
            loop {
                let mut tx = self.begin_write().await?;
                let materialized = sqlx::query(
                    "UPDATE response_state
             SET expires_at = ?1
             WHERE (api_key_id, id) IN (
                 SELECT candidate.api_key_id, candidate.id
                 FROM response_state AS candidate
                 WHERE candidate.status IN ('completed', 'failed', 'incomplete', 'cancelled')
                   AND candidate.expires_at IS NULL
                   AND candidate.updated_at <= ?2
                 LIMIT ?3
             )",
                )
                .bind(timestamp)
                .bind(cutoff)
                .bind(ROW_BATCH_SIZE)
                .execute(&mut *tx)
                .await
                .context("materializing expired legacy response deadlines")?
                .rows_affected();
                tx.commit()
                    .await
                    .context("committing legacy response deadline materialization")?;
                if materialized == 0 {
                    break;
                }
                // Yield briefly so other writers can take the write lock
                // between chunks instead of waiting out the busy timeout.
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
            // Expired terminal rows with a usable successor. Each chunk
            // first examines a bounded, cursor-ordered run of expired
            // terminal rows, then deletes the qualifying rows in that run
            // in the same write transaction. The cursor advances past
            // every examined candidate once the chunk commits, so a run
            // of retained rows (for example, conversation-attached rows
            // with no usable successor) cannot be rescanned forever or
            // stop the sweep before deletable rows later in expiry
            // order. The cursor is `(expires_at, api_key_id, id)`, so
            // each chunk can seek `response_state_by_expiry` instead of
            // rescanning the table. The count is only merged into
            // `pruned` once the chunk commits, so a failed chunk is not
            // reported as progress. `(i64::MIN, '', '')` sorts before
            // every real key, so the first chunk needs no NULL sentinel
            // or special case.
            let mut cursor: (i64, String, String) = (i64::MIN, String::new(), String::new());
            loop {
                let mut tx = self.begin_write().await?;
                let examined =
                    sqlx::query_as::<_, (i64, String, String)>(SUCCESSOR_CANDIDATE_SCAN_SQL)
                        .bind(timestamp)
                        .bind(cursor.0)
                        .bind(&cursor.1)
                        .bind(&cursor.2)
                        .bind(SUCCESSOR_DELETE_BATCH_SIZE)
                        .fetch_all(&mut *tx)
                        .await
                        .context("finding expired terminal responses for successor pruning")?;
                let Some(next_cursor) = examined.last().cloned() else {
                    tx.commit()
                        .await
                        .context("committing the online response expiry sweep")?;
                    break;
                };
                let deleted = sqlx::query(SUCCESSOR_DELETE_SQL)
                    .bind(timestamp)
                    .bind(cursor.0)
                    .bind(&cursor.1)
                    .bind(&cursor.2)
                    .bind(next_cursor.0)
                    .bind(&next_cursor.1)
                    .bind(&next_cursor.2)
                    .bind(SUCCESSOR_DELETE_BATCH_SIZE)
                    .execute(&mut *tx)
                    .await
                    .context("pruning expired terminal responses")?
                    .rows_affected();
                tx.commit()
                    .await
                    .context("committing the online response expiry sweep")?;
                pruned.responses += deleted;
                cursor = next_cursor;
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
            // Fully-expired batches use a `(api_key_id, conversation_id)`
            // keyset cursor, like the successor pass above: each batch
            // examines a bounded, cursor-ordered run, and the cursor
            // advances past every examined candidate once the batch
            // commits, so a run of retained or skipped candidates cannot
            // be rescanned on every batch. `("", "")` sorts before every
            // real key, so the first batch needs no special case. When
            // the response/item budget stops a batch early, the cursor
            // advances only to the last examined candidate, leaving the
            // unexamined fetched candidates for the next batch.
            let mut fully_expired_cursor: (String, String) = (String::new(), String::new());
            loop {
                let mut tx = self.begin_write().await?;

                // Fully expired conversations: the tip is expired and no row in the
                // conversation is active, unexpired, or still without a deadline.
                // The successor delete above cannot touch these, because a usable
                // successor would be unexpired by definition. The conversation
                // itself must also be past retention: appends and metadata updates
                // still succeed after the last response expires and refresh
                // `updated_at`, so a recently edited conversation is not deleted
                // out from under its client.
                let fully_expired =
                    sqlx::query_as::<_, (String, String)>(FULLY_EXPIRED_CANDIDATE_SQL)
                        .bind(timestamp)
                        .bind(cutoff)
                        .bind(&fully_expired_cursor.0)
                        .bind(&fully_expired_cursor.1)
                        .bind(BATCH_SIZE)
                        .fetch_all(&mut *tx)
                        .await
                        .context("finding fully expired conversations")?;
                if fully_expired.is_empty() {
                    tx.commit()
                        .await
                        .context("committing the online response expiry sweep")?;
                    break;
                }
                // Accumulate into a per-batch value and merge it into
                // `pruned` only after this batch commits, so a rolled-back
                // batch is not reported as partial progress.
                let mut batch = Pruned::default();
                // The cursor advances to the last candidate examined in
                // this batch, including candidates skipped by the
                // re-checks below, so they are not rescanned. A budget
                // break leaves later fetched candidates unexamined, so
                // they stay ahead of the cursor for the next batch.
                let mut last_examined: Option<(String, String)> = None;
                for (api_key_id, conversation_id) in fully_expired {
                    last_examined = Some((api_key_id.clone(), conversation_id.clone()));
                    // Re-check inside the write transaction before deleting items:
                    // the conversation row must only go once no live row remains.
                    let live: i64 = sqlx::query_scalar(
                        "SELECT count(*) FROM response_state
                 WHERE api_key_id = ?1 AND conversation_id = ?2
                   AND (
                       status NOT IN ('completed', 'failed', 'incomplete', 'cancelled')
                       OR expires_at IS NULL
                       OR expires_at > ?3
                   )",
                    )
                    .bind(&api_key_id)
                    .bind(&conversation_id)
                    .bind(timestamp)
                    .fetch_one(&mut *tx)
                    .await
                    .context("checking a fully expired conversation")?;
                    if live != 0 {
                        continue;
                    }
                    batch.responses += sqlx::query(
                        "DELETE FROM response_state
                 WHERE api_key_id = ?1 AND conversation_id = ?2
                   AND status IN ('completed', 'failed', 'incomplete', 'cancelled')
                   AND expires_at IS NOT NULL AND expires_at <= ?3",
                    )
                    .bind(&api_key_id)
                    .bind(&conversation_id)
                    .bind(timestamp)
                    .execute(&mut *tx)
                    .await
                    .context("pruning a fully expired conversation's responses")?
                    .rows_affected();
                    // Only touch items and the conversation once no response row
                    // remains; deleting `conversation_state` would otherwise only
                    // detach the items through its trigger.
                    let remaining: i64 = sqlx::query_scalar(
                        "SELECT count(*) FROM response_state
                 WHERE api_key_id = ?1 AND conversation_id = ?2",
                    )
                    .bind(&api_key_id)
                    .bind(&conversation_id)
                    .fetch_one(&mut *tx)
                    .await
                    .context("checking a fully expired conversation after pruning")?;
                    if remaining != 0 {
                        continue;
                    }
                    batch.items += sqlx::query(
                        "DELETE FROM conversation_item
                 WHERE api_key_id = ?1 AND conversation_id = ?2",
                    )
                    .bind(&api_key_id)
                    .bind(&conversation_id)
                    .execute(&mut *tx)
                    .await
                    .context("pruning a fully expired conversation's items")?
                    .rows_affected();
                    batch.conversations += sqlx::query(
                        "DELETE FROM conversation_state
                 WHERE api_key_id = ?1 AND id = ?2",
                    )
                    .bind(&api_key_id)
                    .bind(&conversation_id)
                    .execute(&mut *tx)
                    .await
                    .context("pruning a fully expired conversation")?
                    .rows_affected();
                    // A conversation is atomic: only stop once it is fully
                    // pruned, so the next batch picks up the remaining
                    // conversations instead of splitting one conversation.
                    if batch.responses + batch.items >= RESPONSE_BATCH_BUDGET {
                        break;
                    }
                }

                tx.commit()
                    .await
                    .context("committing a fully-expired conversation batch")?;
                pruned.responses += batch.responses;
                pruned.conversations += batch.conversations;
                pruned.items += batch.items;
                // Advance past every examined candidate, even when this
                // batch deleted nothing: the next batch resumes after
                // them, and the loop ends on an empty selection instead
                // of stopping on a zero-progress batch.
                if let Some(next_cursor) = last_examined {
                    fully_expired_cursor = next_cursor;
                }
                // Yield briefly so other writers can take the write lock
                // between batches instead of waiting out the busy timeout.
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
            // Conversations with no responses at all have no tip to expire; their
            // last activity is `updated_at`, which every append and terminal
            // batch refreshes. Only touch them once no response references them.
            // Batched like the fully-expired pass above, with an
            // `(api_key_id, id)` keyset cursor: the cursor advances
            // past every examined candidate once the batch commits,
            // and only to the last examined candidate when the budget
            // stops a batch early, leaving unexamined fetched
            // candidates for the next batch.
            let mut idle_cursor: (String, String) = (String::new(), String::new());
            loop {
                let mut tx = self.begin_write().await?;
                let idle = sqlx::query_as::<_, (String, String)>(IDLE_CANDIDATE_SQL)
                    .bind(timestamp)
                    .bind(cutoff)
                    .bind(&idle_cursor.0)
                    .bind(&idle_cursor.1)
                    .bind(BATCH_SIZE)
                    .fetch_all(&mut *tx)
                    .await
                    .context("finding idle expired conversations")?;
                if idle.is_empty() {
                    tx.commit()
                        .await
                        .context("committing the online response expiry sweep")?;
                    break;
                }
                let mut batch = Pruned::default();
                let mut last_examined: Option<(String, String)> = None;
                for (api_key_id, conversation_id) in idle {
                    last_examined = Some((api_key_id.clone(), conversation_id.clone()));
                    batch.items += sqlx::query(
                        "DELETE FROM conversation_item
                     WHERE api_key_id = ?1 AND conversation_id = ?2",
                    )
                    .bind(&api_key_id)
                    .bind(&conversation_id)
                    .execute(&mut *tx)
                    .await
                    .context("pruning an idle expired conversation's items")?
                    .rows_affected();
                    batch.conversations += sqlx::query(
                        "DELETE FROM conversation_state
                     WHERE api_key_id = ?1 AND id = ?2",
                    )
                    .bind(&api_key_id)
                    .bind(&conversation_id)
                    .execute(&mut *tx)
                    .await
                    .context("pruning an idle expired conversation")?
                    .rows_affected();
                    // A conversation is atomic: only stop once it is fully
                    // pruned, so the next batch picks up the remaining
                    // conversations instead of splitting one conversation.
                    // Items count towards the budget, as in the
                    // fully-expired pass, so a batch of item-heavy idle
                    // conversations cannot delete thousands of items in
                    // one write transaction.
                    if batch.items + batch.conversations >= RESPONSE_BATCH_BUDGET {
                        break;
                    }
                }
                tx.commit()
                    .await
                    .context("committing an idle expired conversation batch")?;
                pruned.conversations += batch.conversations;
                pruned.items += batch.items;
                // Advance past every examined candidate, even when this
                // batch deleted nothing: the next batch resumes after
                // them, and the loop ends on an empty selection instead
                // of stopping on a zero-progress batch.
                if let Some(next_cursor) = last_examined {
                    idle_cursor = next_cursor;
                }
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }

            // Items detached by a conversation deletion keep their age signal in
            // `created_at`; rows with no timestamp predate retention tracking and
            // are purged by the next sweep after they are detached.
            // Deliberately not scoped by `api_key_id`: a `NULL` `conversation_id`
            // is only reachable through the conversation-deletion trigger, so the
            // row is already unaddressable by any owner. Deleted in bounded
            // chunks keyed by the row's own primary key.
            loop {
                let mut tx = self.begin_write().await?;
                let deleted = sqlx::query(
                    "DELETE FROM conversation_item
                 WHERE item_key IN (
                     SELECT item_key FROM conversation_item
                     WHERE conversation_id IS NULL
                       AND (created_at IS NULL OR created_at <= ?1)
                     LIMIT ?2
                 )",
                )
                .bind(cutoff)
                .bind(DETACHED_BATCH_SIZE)
                .execute(&mut *tx)
                .await
                .context("pruning detached conversation items")?
                .rows_affected();
                tx.commit()
                    .await
                    .context("committing a detached conversation item batch")?;
                pruned.items += deleted;
                if deleted == 0 {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
            Ok(())
        }
        .await;
        match result {
            Ok(()) => Ok(pruned),
            Err(error) if pruned != Pruned::default() => Err(error).context(format!(
                "partial progress before failure: pruned {} responses, {} conversations, and {} conversation items",
                pruned.responses, pruned.conversations, pruned.items
            )),
            Err(error) => Err(error),
        }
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
                     (api_key_id, conversation_id, position, item_id, item_json, response_id,
                      created_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            )
            .bind(&item.api_key_id)
            .bind(&item.conversation_id)
            .bind(position)
            .bind(&item.item_id)
            .bind(item_json)
            .bind(&item.response_id)
            .bind(timestamp)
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

    /// The unexpired conversations of an API key in creation order. `after` is the
    /// creation time and ID of the conversation that the page follows.
    pub async fn list_conversations(
        &self,
        api_key_id: &str,
        after: Option<(i64, &str)>,
        oldest_first: bool,
        limit: u32,
    ) -> Result<Vec<ConversationSummary>> {
        macro_rules! page_query {
            ($comparison:literal, $order:literal) => {
                concat!(
                    "SELECT id, metadata_json AS metadata, created_at, updated_at, expires_at,
                            (SELECT requested_model FROM response_state AS response
                             WHERE response.api_key_id = conversation.api_key_id
                               AND response.conversation_id = conversation.id
                             ORDER BY response.sequence DESC LIMIT 1) AS model
                     FROM conversation_state AS conversation
                     WHERE api_key_id = ?1 AND (created_at, id) ",
                    $comparison,
                    " (?2, ?3) AND (expires_at IS NULL OR expires_at > ?4) ORDER BY ",
                    $order,
                    " LIMIT ?5"
                )
            };
        }
        // The first page starts beyond every creation time.
        let (query, start) = if oldest_first {
            (page_query!(">", "created_at, id"), i64::MIN)
        } else {
            (page_query!("<", "created_at DESC, id DESC"), i64::MAX)
        };
        let (created_at, id) = after.unwrap_or((start, ""));
        sqlx::query_as(query)
            .bind(api_key_id)
            .bind(created_at)
            .bind(id)
            .bind(now_ms())
            .bind(limit)
            .fetch_all(&self.pool)
            .await
            .context("listing conversations")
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
                     (api_key_id, conversation_id, position, item_id, item_json, response_id,
                      created_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            )
            .bind(&row.api_key_id)
            .bind(&row.conversation_id)
            .bind(position)
            .bind(&row.item_id)
            .bind(item)
            .bind(&row.response_id)
            .bind(timestamp)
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

    async fn set_conversation_item_created_at(db: &Db, key: &str, item_id: &str, timestamp: i64) {
        sqlx::query(
            "UPDATE conversation_item
             SET created_at = ?3
             WHERE api_key_id = ?1 AND item_id = ?2",
        )
        .bind(key)
        .bind(item_id)
        .bind(timestamp)
        .execute(&db.pool)
        .await
        .unwrap();
    }

    async fn set_conversation_expires_at(db: &Db, key: &str, id: &str, timestamp: i64) {
        sqlx::query(
            "UPDATE conversation_state
             SET expires_at = ?3
             WHERE api_key_id = ?1 AND id = ?2",
        )
        .bind(key)
        .bind(id)
        .bind(timestamp)
        .execute(&db.pool)
        .await
        .unwrap();
    }

    async fn set_conversation_updated_at(db: &Db, key: &str, id: &str, timestamp: i64) {
        sqlx::query(
            "UPDATE conversation_state
             SET updated_at = ?3
             WHERE api_key_id = ?1 AND id = ?2",
        )
        .bind(key)
        .bind(id)
        .bind(timestamp)
        .execute(&db.pool)
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn pages_through_the_conversations_of_one_key() {
        let (db, _dir) = temp_db().await;
        // b and c were created at the same moment.
        for (key, id, created_at) in [
            ("k", "a", 1),
            ("k", "b", 2),
            ("k", "c", 2),
            ("k", "expired", 3),
            ("other", "a", 4),
        ] {
            db.insert_conversation(&NewConversation::new(key, id))
                .await
                .unwrap();
            sqlx::query(
                "UPDATE conversation_state SET created_at = ?3 WHERE api_key_id = ?1 AND id = ?2",
            )
            .bind(key)
            .bind(id)
            .bind(created_at)
            .execute(&db.pool)
            .await
            .unwrap();
        }
        set_conversation_expires_at(&db, "k", "expired", 1).await;

        let ids = async |after, oldest_first, limit| {
            let page = db
                .list_conversations("k", after, oldest_first, limit)
                .await
                .unwrap();
            page.into_iter().map(|row| row.id).collect::<String>()
        };
        assert_eq!(ids(None, false, 9).await, "cba");
        assert_eq!(ids(None, false, 2).await, "cb");
        assert_eq!(ids(Some((2, "c")), false, 9).await, "ba");
        assert_eq!(ids(Some((2, "b")), false, 9).await, "a");
        assert_eq!(ids(None, true, 9).await, "abc");
        assert_eq!(ids(Some((2, "b")), true, 9).await, "c");
        assert_eq!(ids(Some((2, "c")), true, 9).await, "");
    }

    #[tokio::test]
    async fn listed_conversations_name_the_model_of_their_newest_response() {
        let (db, _dir) = temp_db().await;
        for (key, id) in [("k", "chat"), ("k", "empty"), ("other", "chat")] {
            db.insert_conversation(&NewConversation::new(key, id))
                .await
                .unwrap();
        }
        // The IDs sort against the order of insertion.
        for (key, id, model) in [
            ("k", "z", "first"),
            ("k", "a", "second"),
            ("other", "b", "foreign"),
        ] {
            let mut row = response(key, id);
            row.requested_model = model.into();
            row.conversation_id = Some("chat".into());
            row.status = "completed".into();
            db.insert_response(&row).await.unwrap();
        }
        let rows = db.list_conversations("k", None, true, 9).await.unwrap();
        let model = |id: &str| rows.iter().find(|row| row.id == id).unwrap().model.clone();
        assert_eq!(rows.len(), 2);
        assert_eq!(model("chat").as_deref(), Some("second"));
        assert_eq!(model("empty"), None);
    }

    async fn count_rows(db: &Db, table: &str, key: &str, id: &str) -> i64 {
        let count: i64 = match table {
            "response_state" => sqlx::query_scalar(
                "SELECT count(*) FROM response_state WHERE api_key_id = ?1 AND id = ?2",
            )
            .bind(key)
            .bind(id)
            .fetch_one(&db.pool)
            .await
            .unwrap(),
            "conversation_state" => sqlx::query_scalar(
                "SELECT count(*) FROM conversation_state WHERE api_key_id = ?1 AND id = ?2",
            )
            .bind(key)
            .bind(id)
            .fetch_one(&db.pool)
            .await
            .unwrap(),
            "conversation_item" => sqlx::query_scalar(
                "SELECT count(*) FROM conversation_item WHERE api_key_id = ?1 AND item_id = ?2",
            )
            .bind(key)
            .bind(id)
            .fetch_one(&db.pool)
            .await
            .unwrap(),
            _ => unreachable!("unexpected table"),
        };
        count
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
        assert_eq!(pruned.items, 0);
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
    async fn online_sweep_prunes_a_fully_expired_conversation() {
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
        // The conversation itself must also be past retention; the append
        // above refreshed `updated_at`, so backdate it past the cutoff.
        set_conversation_updated_at(&db, "key", "conversation", timestamp - 31 * DAY_MS).await;

        // The only conversation response is expired, so the whole
        // conversation — response, item, and conversation row — is pruned.
        // Nothing remains that a continuation could replay.
        assert_eq!(
            db.prune_expired_responses(timestamp, 30).await.unwrap(),
            Pruned {
                responses: 1,
                conversations: 1,
                items: 1
            }
        );
        assert_eq!(
            count_rows(&db, "response_state", "key", "final-tip").await,
            0
        );
        assert_eq!(
            count_rows(&db, "conversation_item", "key", "item-final-tip").await,
            0
        );
        assert_eq!(
            count_rows(&db, "conversation_state", "key", "conversation").await,
            0
        );
        assert!(
            db.load_conversation("key", "conversation")
                .await
                .unwrap()
                .is_none()
        );
        assert_eq!(
            db.load_continuation_snapshot("key", None, Some("conversation"))
                .await
                .unwrap(),
            ContinuationSnapshot {
                parent: None,
                conversation: None
            }
        );
    }

    #[tokio::test]
    async fn online_sweep_recent_activity_blocks_fully_expired_pruning() {
        let (db, _dir) = temp_db().await;
        let timestamp = now_ms();
        // Two expired conversations: one kept alive by a fresh append, one
        // by a fresh metadata update. Both must survive until their last
        // activity itself passes the retention cutoff.
        for (conversation, item_id) in [("appended", "appended-item"), ("edited", "edited-item")] {
            db.insert_conversation(&NewConversation::new("key", conversation))
                .await
                .unwrap();
            let mut tip = response("key", &format!("{conversation}-tip"));
            tip.conversation_id = Some(conversation.into());
            tip.status = "completed".into();
            tip.response = Some(json!({"id": tip.id.clone(), "output": []}));
            tip.backend_id = Some("backend-old".into());
            tip.expires_at = Some(timestamp - 1);
            db.insert_response(&tip).await.unwrap();
            let mut item = NewConversationItem::new_append(
                "key",
                conversation,
                item_id,
                json!({"type": "message"}),
            );
            item.response_id = Some(tip.id.clone());
            db.insert_conversation_item(&item).await.unwrap();
        }
        assert!(
            db.update_conversation("key", "edited", json!({"title": "edited"}))
                .await
                .unwrap()
        );

        assert_eq!(
            db.prune_expired_responses(timestamp, 30).await.unwrap(),
            Pruned::default()
        );
        for (conversation, item_id) in [("appended", "appended-item"), ("edited", "edited-item")] {
            assert_eq!(
                count_rows(&db, "conversation_state", "key", conversation).await,
                1,
                "{conversation}"
            );
            assert_eq!(
                count_rows(&db, "conversation_item", "key", item_id).await,
                1,
                "{item_id}"
            );
        }

        // Once the last activity is past the cutoff, both prune.
        for conversation in ["appended", "edited"] {
            set_conversation_updated_at(&db, "key", conversation, timestamp - 31 * DAY_MS).await;
        }
        assert_eq!(
            db.prune_expired_responses(timestamp, 30).await.unwrap(),
            Pruned {
                responses: 2,
                conversations: 2,
                items: 2
            }
        );
    }

    #[tokio::test]
    #[allow(clippy::too_many_lines)]
    async fn online_sweep_keeps_partially_expired_history_until_a_usable_successor() {
        let (db, _dir) = temp_db().await;
        let timestamp = now_ms();

        // An expired row under an unexpired bodyless tip is retained: the
        // bodyless row cannot authorize pruning or continuation.
        db.insert_conversation(&NewConversation::new("key", "bodyless-conversation"))
            .await
            .unwrap();
        let mut expired = response("key", "expired-under-bodyless");
        expired.conversation_id = Some("bodyless-conversation".into());
        expired.status = "completed".into();
        expired.response = Some(json!({"id": "expired-under-bodyless", "output": []}));
        expired.backend_id = Some("backend-old".into());
        expired.expires_at = Some(timestamp - 1);
        db.insert_response(&expired).await.unwrap();
        let mut bodyless = response("key", "bodyless-newer");
        // Directly attached and backend-pinned, so only the missing body
        // can block pruning.
        bodyless.backend_id = Some("backend-new".into());
        bodyless.parent_response_id = Some(expired.id.clone());
        bodyless.conversation_id = Some("bodyless-conversation".into());
        bodyless.status = "completed".into();
        db.insert_response(&bodyless).await.unwrap();

        // An expired row under an unexpired, directly attached but unpinned
        // successor is retained for the same reason.
        db.insert_conversation(&NewConversation::new("key", "unpinned-conversation"))
            .await
            .unwrap();
        let mut expired = response("key", "expired-under-unpinned");
        expired.conversation_id = Some("unpinned-conversation".into());
        expired.status = "completed".into();
        expired.response = Some(json!({"id": "expired-under-unpinned", "output": []}));
        expired.backend_id = Some("backend-old".into());
        expired.expires_at = Some(timestamp - 1);
        db.insert_response(&expired).await.unwrap();
        let mut unpinned = response("key", "unpinned-newer");
        unpinned.parent_response_id = Some(expired.id.clone());
        unpinned.conversation_id = Some("unpinned-conversation".into());
        unpinned.status = "completed".into();
        unpinned.response = Some(json!({"id": "unpinned-newer", "output": []}));
        db.insert_response(&unpinned).await.unwrap();

        // An expired row under a usable successor is pruned, but the
        // conversation, its items, and the successor remain.
        db.insert_conversation(&NewConversation::new("key", "usable-conversation"))
            .await
            .unwrap();
        let mut expired = response("key", "expired-under-usable");
        expired.conversation_id = Some("usable-conversation".into());
        expired.status = "completed".into();
        expired.response = Some(json!({"id": "expired-under-usable", "output": []}));
        expired.backend_id = Some("backend-old".into());
        expired.expires_at = Some(timestamp - 1);
        db.insert_response(&expired).await.unwrap();
        let mut item = NewConversationItem::new_append(
            "key",
            "usable-conversation",
            "item-expired-under-usable",
            json!({"type": "message"}),
        );
        item.response_id = Some(expired.id.clone());
        db.insert_conversation_item(&item).await.unwrap();
        let mut usable = response("key", "usable-newer");
        usable.parent_response_id = Some(expired.id.clone());
        usable.conversation_id = Some("usable-conversation".into());
        usable.status = "completed".into();
        usable.response = Some(json!({"id": "usable-newer", "output": []}));
        usable.backend_id = Some("backend-new".into());
        db.insert_response(&usable).await.unwrap();

        assert_eq!(
            db.prune_expired_responses(timestamp, 30).await.unwrap(),
            Pruned {
                responses: 1,
                conversations: 0,
                items: 0
            }
        );
        assert_eq!(
            count_rows(&db, "response_state", "key", "expired-under-bodyless").await,
            1
        );
        assert_eq!(
            count_rows(&db, "response_state", "key", "expired-under-unpinned").await,
            1
        );
        assert_eq!(
            count_rows(&db, "response_state", "key", "expired-under-usable").await,
            0
        );
        assert_eq!(
            count_rows(&db, "conversation_state", "key", "bodyless-conversation").await,
            1
        );
        assert_eq!(
            count_rows(&db, "conversation_state", "key", "unpinned-conversation").await,
            1
        );
        assert_eq!(
            count_rows(&db, "conversation_state", "key", "usable-conversation").await,
            1
        );
        // Deleting the old response row retains its conversation item but
        // unlinks it; the usable successor retains the history and backend pin.
        let items = db
            .list_conversation_items("key", "usable-conversation")
            .await
            .unwrap();
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].response_id, None);
        let latest = db
            .load_latest_response("key", "usable-conversation")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(latest.id, "usable-newer");
        assert_eq!(latest.backend_id.as_deref(), Some("backend-new"));
        // The retained expired rows still fail closed.
        assert!(
            db.load_continuation_snapshot("key", None, Some("bodyless-conversation"))
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn online_sweep_prunes_expired_non_completed_tips() {
        let (db, _dir) = temp_db().await;
        let timestamp = now_ms();
        for status in ["failed", "incomplete", "cancelled"] {
            let conversation = format!("conversation-{status}");
            db.insert_conversation(&NewConversation::new("key", &conversation))
                .await
                .unwrap();
            let mut tip = response("key", &format!("tip-{status}"));
            tip.conversation_id = Some(conversation.clone());
            tip.status = status.into();
            tip.response = Some(json!({"id": tip.id.clone(), "status": status}));
            tip.expires_at = Some(timestamp - 1);
            db.insert_response(&tip).await.unwrap();
            db.insert_conversation_item(&NewConversationItem::new_append(
                "key",
                &conversation,
                format!("item-{status}"),
                json!({"type": "message"}),
            ))
            .await
            .unwrap();
            set_conversation_updated_at(&db, "key", &conversation, timestamp - 31 * DAY_MS).await;
        }
        // These tips have no successor at all, so only the
        // whole-conversation path can prune them.
        assert_eq!(
            db.prune_expired_responses(timestamp, 30).await.unwrap(),
            Pruned {
                responses: 3,
                conversations: 3,
                items: 3
            }
        );
        for status in ["failed", "incomplete", "cancelled"] {
            assert_eq!(
                count_rows(&db, "response_state", "key", &format!("tip-{status}")).await,
                0,
                "{status}"
            );
            assert_eq!(
                count_rows(
                    &db,
                    "conversation_state",
                    "key",
                    &format!("conversation-{status}")
                )
                .await,
                0,
                "{status}"
            );
        }
    }

    #[tokio::test]
    async fn online_sweep_prunes_a_chain_that_expires_together() {
        let (db, _dir) = temp_db().await;
        let timestamp = now_ms();
        db.insert_conversation(&NewConversation::new("key", "chain"))
            .await
            .unwrap();
        let mut previous = None;
        for (index, status) in ["completed", "failed", "incomplete"]
            .into_iter()
            .enumerate()
        {
            let id = format!("turn-{index}");
            let mut row = response("key", &id);
            row.parent_response_id = previous.clone();
            row.conversation_id = Some("chain".into());
            row.status = status.into();
            row.response = Some(json!({"id": id.clone(), "status": status}));
            row.expires_at = Some(timestamp - 1);
            db.insert_response(&row).await.unwrap();
            let mut item = NewConversationItem::new_append(
                "key",
                "chain",
                format!("item-{index}"),
                json!({"type": "message"}),
            );
            item.response_id = Some(id.clone());
            db.insert_conversation_item(&item).await.unwrap();
            previous = Some(id);
        }
        set_conversation_updated_at(&db, "key", "chain", timestamp - 31 * DAY_MS).await;
        // Every turn is expired, so no turn can authorize another's pruning
        // through the successor rule; the fully-expired path removes all.
        assert_eq!(
            db.prune_expired_responses(timestamp, 30).await.unwrap(),
            Pruned {
                responses: 3,
                conversations: 1,
                items: 3
            }
        );
        let responses_remaining: i64 = sqlx::query_scalar("SELECT count(*) FROM response_state")
            .fetch_one(&db.pool)
            .await
            .unwrap();
        assert_eq!(responses_remaining, 0);
        let items_remaining: i64 = sqlx::query_scalar("SELECT count(*) FROM conversation_item")
            .fetch_one(&db.pool)
            .await
            .unwrap();
        assert_eq!(items_remaining, 0);
    }

    #[tokio::test]
    async fn online_sweep_active_row_blocks_fully_expired_conversation() {
        let (db, _dir) = temp_db().await;
        let timestamp = now_ms();
        db.insert_conversation(&NewConversation::new("key", "conversation"))
            .await
            .unwrap();
        // An active row below an expired terminal tip: the tip alone does
        // not make the conversation fully expired.
        let mut active = response("key", "active-first");
        active.conversation_id = Some("conversation".into());
        active.status = "in_progress".into();
        // A past deadline must not mask the status check: only the
        // `in_progress` status itself may block pruning here.
        active.expires_at = Some(timestamp - 1);
        db.insert_response(&active).await.unwrap();
        let mut tip = response("key", "expired-tip");
        tip.conversation_id = Some("conversation".into());
        tip.status = "completed".into();
        tip.response = Some(json!({"id": "expired-tip", "output": []}));
        tip.backend_id = Some("backend-old".into());
        tip.expires_at = Some(timestamp - 1);
        db.insert_response(&tip).await.unwrap();
        // Backdate the conversation so only the active row can block
        // pruning; a fresh `updated_at` would mask the guard.
        set_conversation_updated_at(&db, "key", "conversation", timestamp - 31 * DAY_MS).await;

        assert_eq!(
            db.prune_expired_responses(timestamp, 30).await.unwrap(),
            Pruned::default()
        );
        assert_eq!(
            count_rows(&db, "response_state", "key", "active-first").await,
            1
        );
        assert_eq!(
            count_rows(&db, "response_state", "key", "expired-tip").await,
            1
        );
        assert_eq!(
            count_rows(&db, "conversation_state", "key", "conversation").await,
            1
        );
    }

    #[tokio::test]
    async fn online_sweep_fully_expired_pruning_is_owner_scoped() {
        let (db, _dir) = temp_db().await;
        let timestamp = now_ms();
        for (key, expired) in [("key-a", true), ("key-b", false)] {
            db.insert_conversation(&NewConversation::new(key, "shared"))
                .await
                .unwrap();
            let mut tip = response(key, "tip");
            tip.conversation_id = Some("shared".into());
            tip.status = "completed".into();
            tip.response = Some(json!({"id": "tip", "output": []}));
            tip.backend_id = Some("backend".into());
            tip.expires_at = Some(if expired {
                timestamp - 1
            } else {
                timestamp + DAY_MS
            });
            db.insert_response(&tip).await.unwrap();
            let mut item =
                NewConversationItem::new_append(key, "shared", "item", json!({"type": "message"}));
            item.response_id = Some("tip".into());
            db.insert_conversation_item(&item).await.unwrap();
            if expired {
                set_conversation_updated_at(&db, key, "shared", timestamp - 31 * DAY_MS).await;
            }
        }
        // Only key-a's instance of the shared conversation ID is expired.
        assert_eq!(
            db.prune_expired_responses(timestamp, 30).await.unwrap(),
            Pruned {
                responses: 1,
                conversations: 1,
                items: 1
            }
        );
        assert_eq!(count_rows(&db, "response_state", "key-a", "tip").await, 0);
        assert_eq!(
            count_rows(&db, "conversation_state", "key-a", "shared").await,
            0
        );
        assert_eq!(
            count_rows(&db, "conversation_item", "key-a", "item").await,
            0
        );
        assert_eq!(count_rows(&db, "response_state", "key-b", "tip").await, 1);
        assert_eq!(
            count_rows(&db, "conversation_state", "key-b", "shared").await,
            1
        );
        assert_eq!(
            count_rows(&db, "conversation_item", "key-b", "item").await,
            1
        );
    }

    #[tokio::test]
    async fn online_sweep_idle_pruning_keeps_conversations_with_responses() {
        let (db, _dir) = temp_db().await;
        let timestamp = now_ms();
        db.insert_conversation(&NewConversation::new("key", "stale"))
            .await
            .unwrap();
        db.insert_conversation_item(&NewConversationItem::new_append(
            "key",
            "stale",
            "stale-item",
            json!({"type": "message"}),
        ))
        .await
        .unwrap();
        let mut tip = response("key", "live-tip");
        tip.conversation_id = Some("stale".into());
        tip.status = "completed".into();
        tip.response = Some(json!({"id": "live-tip", "output": []}));
        tip.expires_at = Some(timestamp + DAY_MS);
        db.insert_response(&tip).await.unwrap();
        // Stale last activity alone must not prune a conversation that
        // still has a response; only the no-response idle path may.
        set_conversation_updated_at(&db, "key", "stale", timestamp - 2 * DAY_MS).await;

        assert_eq!(
            db.prune_expired_responses(timestamp, 1).await.unwrap(),
            Pruned::default()
        );
        assert_eq!(
            count_rows(&db, "conversation_state", "key", "stale").await,
            1
        );
        assert_eq!(
            count_rows(&db, "conversation_item", "key", "stale-item").await,
            1
        );
    }

    #[tokio::test]
    async fn online_sweep_prunes_legacy_fully_expired_conversation() {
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
        let mut item = NewConversationItem::new_append(
            "key",
            "conversation",
            "legacy-item",
            json!({"type": "message"}),
        );
        item.response_id = Some("legacy-tip".into());
        db.insert_conversation_item(&item).await.unwrap();
        set_conversation_updated_at(&db, "key", "conversation", timestamp - 2 * DAY_MS).await;

        // Materialization makes the legacy deadline expired, and the
        // fully-expired path then removes the whole conversation in the
        // same sweep.
        assert_eq!(
            db.prune_expired_responses(timestamp, 1).await.unwrap(),
            Pruned {
                responses: 1,
                conversations: 1,
                items: 1
            }
        );
        assert_eq!(
            count_rows(&db, "response_state", "key", "legacy-tip").await,
            0
        );
        assert_eq!(
            count_rows(&db, "conversation_state", "key", "conversation").await,
            0
        );
    }

    #[tokio::test]
    async fn online_sweep_prunes_detached_items_without_a_timestamp() {
        let (db, _dir) = temp_db().await;
        let timestamp = now_ms();
        db.insert_conversation(&NewConversation::new("key", "conversation"))
            .await
            .unwrap();
        db.insert_conversation_item(&NewConversationItem::new_append(
            "key",
            "conversation",
            "legacy-detached",
            json!({"type": "message"}),
        ))
        .await
        .unwrap();
        assert!(db.delete_conversation("key", "conversation").await.unwrap());
        // Simulate a pre-migration row: detached, with no creation time.
        sqlx::query(
            "UPDATE conversation_item SET created_at = NULL WHERE api_key_id = 'key' AND item_id = 'legacy-detached'",
        )
        .execute(&db.pool)
        .await
        .unwrap();

        assert_eq!(
            db.prune_expired_responses(timestamp, 30).await.unwrap(),
            Pruned {
                responses: 0,
                conversations: 0,
                items: 1
            }
        );
        assert_eq!(
            count_rows(&db, "conversation_item", "key", "legacy-detached").await,
            0
        );
    }

    #[tokio::test]
    async fn online_sweep_prunes_expired_rows_under_any_usable_successor() {
        let (db, _dir) = temp_db().await;
        let timestamp = now_ms();
        // A chain A <- B <- C where A and B expired together: B's direct
        // child C is usable, but deleting B unlinks C, so a direct-child
        // rule alone could never prune A.
        db.insert_conversation(&NewConversation::new("key", "chain"))
            .await
            .unwrap();
        let mut previous = None;
        for (id, status, expired) in [
            ("chain-a", "completed", true),
            ("chain-b", "completed", true),
            ("chain-c", "completed", false),
        ] {
            let mut row = response("key", id);
            row.parent_response_id = previous.clone();
            row.conversation_id = Some("chain".into());
            row.status = status.into();
            row.response = Some(json!({"id": id, "output": []}));
            row.backend_id = Some("backend".into());
            if expired {
                row.expires_at = Some(timestamp - 1);
            } else if id == "chain-c" {
                // A future explicit deadline exercises the
                // `expires_at > ?1` successor branch; the skipped-tip
                // below keeps a NULL deadline for the `IS NULL` branch.
                row.expires_at = Some(timestamp + DAY_MS);
            }
            db.insert_response(&row).await.unwrap();
            previous = Some(id.into());
        }
        // A failed turn that later turns skipped over: the usable tip is
        // parentless, so the failed row has no child at all.
        db.insert_conversation(&NewConversation::new("key", "skipped"))
            .await
            .unwrap();
        let mut first = response("key", "skipped-first");
        first.conversation_id = Some("skipped".into());
        first.status = "completed".into();
        first.response = Some(json!({"id": "skipped-first", "output": []}));
        first.backend_id = Some("backend".into());
        first.expires_at = Some(timestamp - 1);
        db.insert_response(&first).await.unwrap();
        let mut failed = response("key", "skipped-failed");
        failed.conversation_id = Some("skipped".into());
        failed.status = "failed".into();
        failed.response = Some(json!({"id": "skipped-failed", "status": "failed"}));
        failed.expires_at = Some(timestamp - 1);
        db.insert_response(&failed).await.unwrap();
        let mut tip = response("key", "skipped-tip");
        tip.conversation_id = Some("skipped".into());
        tip.status = "completed".into();
        tip.response = Some(json!({"id": "skipped-tip", "output": []}));
        tip.backend_id = Some("backend".into());
        db.insert_response(&tip).await.unwrap();

        assert_eq!(
            db.prune_expired_responses(timestamp, 30).await.unwrap(),
            Pruned {
                responses: 4,
                conversations: 0,
                items: 0
            }
        );
        for id in ["chain-a", "chain-b", "skipped-first", "skipped-failed"] {
            assert_eq!(
                count_rows(&db, "response_state", "key", id).await,
                0,
                "{id}"
            );
        }
        assert_eq!(count_rows(&db, "response_state", "key", "chain-c").await, 1);
        assert_eq!(
            count_rows(&db, "response_state", "key", "skipped-tip").await,
            1
        );
        assert_eq!(
            count_rows(&db, "conversation_state", "key", "chain").await,
            1
        );
        assert_eq!(
            count_rows(&db, "conversation_state", "key", "skipped").await,
            1
        );
        // Pruning the expired rows did not break continuation: both
        // conversations still resolve to their usable tips.
        for (conversation, tip_id) in [("chain", "chain-c"), ("skipped", "skipped-tip")] {
            let snapshot = db
                .load_continuation_snapshot("key", None, Some(conversation))
                .await
                .unwrap();
            let latest = snapshot
                .conversation
                .as_ref()
                .and_then(|conversation| conversation.latest.as_ref())
                .unwrap();
            assert_eq!(latest.id, tip_id, "{conversation}");
        }
    }

    #[tokio::test]
    async fn online_sweep_successor_expiring_at_sweep_timestamp_is_not_usable() {
        let (db, _dir) = temp_db().await;
        let timestamp = now_ms();
        db.insert_conversation(&NewConversation::new("key", "boundary"))
            .await
            .unwrap();
        let mut expired = response("key", "expired");
        expired.conversation_id = Some("boundary".into());
        expired.status = "completed".into();
        expired.response = Some(json!({"id": "expired", "output": []}));
        expired.backend_id = Some("backend".into());
        expired.expires_at = Some(timestamp - 1);
        db.insert_response(&expired).await.unwrap();
        let mut successor = response("key", "successor");
        successor.parent_response_id = Some("expired".into());
        successor.conversation_id = Some("boundary".into());
        successor.status = "completed".into();
        successor.response = Some(json!({"id": "successor", "output": []}));
        successor.backend_id = Some("backend".into());
        // At the sweep timestamp the successor is already expired:
        // `expires_at > ?1` is false and it is not NULL, so it cannot
        // authorize pruning the expired row.
        successor.expires_at = Some(timestamp);
        db.insert_response(&successor).await.unwrap();

        assert_eq!(
            db.prune_expired_responses(timestamp, 30).await.unwrap(),
            Pruned::default()
        );
        assert_eq!(count_rows(&db, "response_state", "key", "expired").await, 1);
        assert_eq!(
            count_rows(&db, "response_state", "key", "successor").await,
            1
        );

        // Move the successor's deadline just past the sweep timestamp;
        // the same expired row now prunes under the `expires_at > ?1`
        // successor branch.
        sqlx::query(
            "UPDATE response_state
             SET expires_at = ?3
             WHERE api_key_id = ?1 AND id = ?2",
        )
        .bind("key")
        .bind("successor")
        .bind(timestamp + 1)
        .execute(&db.pool)
        .await
        .unwrap();

        assert_eq!(
            db.prune_expired_responses(timestamp, 30).await.unwrap(),
            Pruned {
                responses: 1,
                conversations: 0,
                items: 0
            }
        );
        assert_eq!(count_rows(&db, "response_state", "key", "expired").await, 0);
        assert_eq!(
            count_rows(&db, "response_state", "key", "successor").await,
            1
        );
        assert_eq!(
            count_rows(&db, "conversation_state", "key", "boundary").await,
            1
        );
    }

    #[tokio::test]
    async fn online_sweep_successor_check_is_owner_scoped() {
        let (db, _dir) = temp_db().await;
        let timestamp = now_ms();
        // key-a's only response is expired. key-b has a usable response at
        // sequence 2 in the same conversation ID; if the successor check
        // dropped `api_key_id`, key-a's row would be pruned via key-b's tip.
        db.insert_conversation(&NewConversation::new("key-a", "shared"))
            .await
            .unwrap();
        let mut expired = response("key-a", "expired");
        expired.conversation_id = Some("shared".into());
        expired.status = "completed".into();
        expired.response = Some(json!({"id": "expired", "output": []}));
        expired.backend_id = Some("backend".into());
        expired.expires_at = Some(timestamp - 1);
        db.insert_response(&expired).await.unwrap();
        db.insert_conversation(&NewConversation::new("key-b", "shared"))
            .await
            .unwrap();
        for (id, parent) in [("first", None), ("tip", Some("first"))] {
            let mut row = response("key-b", id);
            row.parent_response_id = parent.map(str::to_owned);
            row.conversation_id = Some("shared".into());
            row.status = "completed".into();
            row.response = Some(json!({"id": id, "output": []}));
            row.backend_id = Some("backend".into());
            db.insert_response(&row).await.unwrap();
        }
        assert_eq!(
            db.prune_expired_responses(timestamp, 30).await.unwrap(),
            Pruned::default()
        );
        assert_eq!(
            count_rows(&db, "response_state", "key-a", "expired").await,
            1
        );
    }

    #[tokio::test]
    async fn prune_successor_checks_use_usable_by_conversation_index() {
        let (db, _dir) = temp_db().await;
        let timestamp = now_ms();
        // Explain the production successor-delete statement itself: both
        // successor checks are correlated EXISTS subqueries joined by OR
        // inside the DELETE's candidate subquery, exactly as in
        // `prune_expired_responses`. SQLite prints the `IS NULL` branch
        // as an `expires_at=?` equality seek and the `expires_at > ?1`
        // branch as an `expires_at>?` range seek, both on the
        // expiry-first usable index. Bind the lower cursor as the
        // `(i64::MIN, '', '')` initial cursor and the upper bound as a
        // high sentinel so the plan covers the same statement
        // production runs for a first chunk.
        let plan = sqlx::query_as::<_, (i64, i64, i64, String)>(sqlx::AssertSqlSafe(format!(
            "EXPLAIN QUERY PLAN {SUCCESSOR_DELETE_SQL}"
        )))
        .bind(timestamp)
        .bind(i64::MIN)
        .bind("")
        .bind("")
        .bind(i64::MAX)
        .bind("~")
        .bind("~")
        .bind(100_i64)
        .fetch_all(&db.pool)
        .await
        .unwrap();
        assert!(
            plan.iter().any(|row| {
                row.3.contains("response_state_usable_by_conversation")
                    && row.3.contains("expires_at=?")
            }),
            "expires_at IS NULL successor did not seek the usable index by expires_at: {plan:?}"
        );
        assert!(
            plan.iter().any(|row| {
                row.3.contains("response_state_usable_by_conversation")
                    && row.3.contains("expires_at>?")
            }),
            "expires_at > timestamp successor did not seek the usable index by expires_at: {plan:?}"
        );
        // Expiry precedes sequence in the seek: the `expires_at=?`
        // equality lets `sequence` be sought as well, in index order.
        assert!(
            plan.iter().any(|row| {
                row.3.contains("response_state_usable_by_conversation")
                    && row.3.find("expires_at=?").is_some_and(|expires| {
                        row.3
                            .find("sequence>?")
                            .is_some_and(|sequence| expires < sequence)
                    })
            }),
            "usable-index successor seek was not expiry-first: {plan:?}"
        );
        // The candidate selection itself must also seek
        // `response_state_by_expiry` on its `(expires_at, api_key_id, id)`
        // key, as the successor-candidate scan does, rather than scanning
        // `response_state` in primary-key order.
        assert!(
            plan.iter().any(|row| {
                row.3.contains("response_state_by_expiry")
                    && row.3.contains("(expires_at,api_key_id,id)>")
            }),
            "successor delete did not seek response_state_by_expiry by (expires_at, api_key_id, id): {plan:?}"
        );
        // Expiry precedes the primary key in the seek: the row-value
        // lower bound lists `expires_at` before `api_key_id`.
        assert!(
            plan.iter().any(|row| {
                row.3.contains("response_state_by_expiry")
                    && row.3.find("expires_at").is_some_and(|expires| {
                        row.3
                            .find("api_key_id")
                            .is_some_and(|api_key_id| expires < api_key_id)
                    })
            }),
            "successor delete seek was not expiry-first: {plan:?}"
        );
    }

    #[tokio::test]
    async fn prune_successor_candidate_scan_seeks_response_state_by_expiry() {
        let (db, _dir) = temp_db().await;
        let timestamp = now_ms();
        // Explain the production successor-candidate scan itself, binding
        // the lower cursor as the `(i64::MIN, '', '')` initial cursor so
        // the plan covers the same statement production runs for a first
        // chunk. The scan must seek `response_state_by_expiry` on its
        // `expires_at` lead column (with the `(api_key_id, id)` primary
        // key after it in a `WITHOUT ROWID` table) rather than scanning
        // `response_state` in primary-key order.
        let plan = sqlx::query_as::<_, (i64, i64, i64, String)>(sqlx::AssertSqlSafe(format!(
            "EXPLAIN QUERY PLAN {SUCCESSOR_CANDIDATE_SCAN_SQL}"
        )))
        .bind(timestamp)
        .bind(i64::MIN)
        .bind("")
        .bind("")
        .bind(100_i64)
        .fetch_all(&db.pool)
        .await
        .unwrap();
        assert!(
            plan.iter().any(|row| {
                row.3.contains("response_state_by_expiry")
                    && row.3.contains("(expires_at,api_key_id,id)>")
            }),
            "successor candidate scan did not seek response_state_by_expiry by (expires_at, api_key_id, id): {plan:?}"
        );
        // Expiry precedes the primary key in the seek: the row-value
        // lower bound lists `expires_at` before `api_key_id`.
        assert!(
            plan.iter().any(|row| {
                row.3.contains("response_state_by_expiry")
                    && row.3.find("expires_at").is_some_and(|expires| {
                        row.3
                            .find("api_key_id")
                            .is_some_and(|api_key_id| expires < api_key_id)
                    })
            }),
            "successor candidate scan seek was not expiry-first: {plan:?}"
        );
    }

    #[tokio::test]
    async fn prune_conversation_candidate_queries_seek_on_cursor_key() {
        let (db, _dir) = temp_db().await;
        let timestamp = now_ms();
        let cutoff = retention_cutoff(timestamp, 30);
        // Explain both production conversation candidate queries,
        // binding the initial `("", "")` cursor so the plans cover the
        // same statements production runs for a first batch. Each must
        // seek on its cursor key instead of scanning its table: the
        // fully-expired selection on the leading
        // `(api_key_id, conversation_id)` columns of
        // `response_state_by_conversation_sequence`, and the idle
        // selection on the `conversation_state` primary key.
        let fully_expired_plan = sqlx::query_as::<_, (i64, i64, i64, String)>(sqlx::AssertSqlSafe(
            format!("EXPLAIN QUERY PLAN {FULLY_EXPIRED_CANDIDATE_SQL}"),
        ))
        .bind(timestamp)
        .bind(cutoff)
        .bind("")
        .bind("")
        .bind(32_i64)
        .fetch_all(&db.pool)
        .await
        .unwrap();
        assert!(
            fully_expired_plan.iter().any(|row| {
                row.3
                    .contains("SEARCH response USING INDEX response_state_by_conversation_sequence")
                    && row.3.contains("(api_key_id,conversation_id)>")
            }),
            "fully-expired candidate did not seek response_state_by_conversation_sequence by (api_key_id, conversation_id): {fully_expired_plan:?}"
        );
        assert!(
            !fully_expired_plan
                .iter()
                .any(|row| row.3.contains("SCAN response") || row.3.contains("SCAN conversation")),
            "fully-expired candidate scanned a table instead of seeking on its cursor: {fully_expired_plan:?}"
        );
        let idle_plan = sqlx::query_as::<_, (i64, i64, i64, String)>(sqlx::AssertSqlSafe(format!(
            "EXPLAIN QUERY PLAN {IDLE_CANDIDATE_SQL}"
        )))
        .bind(timestamp)
        .bind(cutoff)
        .bind("")
        .bind("")
        .bind(32_i64)
        .fetch_all(&db.pool)
        .await
        .unwrap();
        assert!(
            idle_plan.iter().any(|row| {
                row.3.contains("SEARCH conversation USING PRIMARY KEY")
                    && row.3.contains("(api_key_id,id)>")
            }),
            "idle candidate did not seek the conversation_state primary key by (api_key_id, id): {idle_plan:?}"
        );
        assert!(
            !idle_plan
                .iter()
                .any(|row| row.3.contains("SCAN conversation") || row.3.contains("SCAN response")),
            "idle candidate scanned a table instead of seeking on its cursor: {idle_plan:?}"
        );
    }

    #[tokio::test]
    async fn online_sweep_successor_cursor_reaches_standalone_after_retained_rows() {
        let (db, _dir) = temp_db().await;
        let timestamp = now_ms();
        // 150 expired, conversation-attached rows with no usable
        // successor: more than one successor-delete chunk, all sharing
        // the standalone row's `expires_at` and sorting before it by
        // the `(api_key_id, id)` tie-breaker. Fresh
        // conversation activity keeps the fully-expired path from
        // pruning them, so only the successor cursor can carry the
        // sweep past them to the standalone row.
        db.insert_conversation(&NewConversation::new("key", "retained"))
            .await
            .unwrap();
        for index in 0..150 {
            let mut retained = response("key", &format!("a-retained-{index:03}"));
            retained.conversation_id = Some("retained".into());
            retained.status = "completed".into();
            retained.response = Some(json!({"id": retained.id.clone(), "output": []}));
            retained.backend_id = Some("backend-old".into());
            retained.expires_at = Some(timestamp - 1);
            db.insert_response(&retained).await.unwrap();
        }
        set_conversation_updated_at(&db, "key", "retained", timestamp).await;
        let mut standalone = response("key", "zz-standalone");
        standalone.status = "completed".into();
        standalone.response = Some(json!({"id": "zz-standalone", "output": []}));
        standalone.expires_at = Some(timestamp - 1);
        db.insert_response(&standalone).await.unwrap();

        assert_eq!(
            db.prune_expired_responses(timestamp, 30).await.unwrap(),
            Pruned {
                responses: 1,
                conversations: 0,
                items: 0
            }
        );
        assert_eq!(
            count_rows(&db, "response_state", "key", "zz-standalone").await,
            0
        );
        let remaining: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM response_state
             WHERE api_key_id = 'key' AND id LIKE 'a-retained-%'",
        )
        .fetch_one(&db.pool)
        .await
        .unwrap();
        assert_eq!(remaining, 150);
        assert_eq!(
            count_rows(&db, "conversation_state", "key", "retained").await,
            1
        );
    }

    #[tokio::test]
    async fn online_sweep_successor_cursor_crosses_api_keys_to_standalone_after_retained_rows() {
        let (db, _dir) = temp_db().await;
        let timestamp = now_ms();
        // More than one successor-delete chunk of expired,
        // conversation-attached rows under `key-a`, with no usable
        // successor and high-sorting IDs. All rows share the same
        // `expires_at`, so the standalone row under `key-b` sorts after
        // every `key-a` row by the `api_key_id` tie-breaker but before
        // them by `id`, so only a cursor that advances across API keys
        // — not one keyed on `id` alone — reaches it.
        // Fresh conversation activity keeps the fully-expired path
        // from pruning the retained rows, so only the successor
        // cursor can carry the sweep past them to the standalone row.
        db.insert_conversation(&NewConversation::new("key-a", "retained"))
            .await
            .unwrap();
        for index in 0..150 {
            let mut retained = response("key-a", &format!("z-retained-{index:03}"));
            retained.conversation_id = Some("retained".into());
            retained.status = "completed".into();
            retained.response = Some(json!({"id": retained.id.clone(), "output": []}));
            retained.backend_id = Some("backend-old".into());
            retained.expires_at = Some(timestamp - 1);
            db.insert_response(&retained).await.unwrap();
        }
        set_conversation_updated_at(&db, "key-a", "retained", timestamp).await;
        let mut standalone = response("key-b", "a-standalone");
        standalone.status = "completed".into();
        standalone.response = Some(json!({"id": "a-standalone", "output": []}));
        standalone.expires_at = Some(timestamp - 1);
        db.insert_response(&standalone).await.unwrap();

        assert_eq!(
            db.prune_expired_responses(timestamp, 30).await.unwrap(),
            Pruned {
                responses: 1,
                conversations: 0,
                items: 0
            }
        );
        assert_eq!(
            count_rows(&db, "response_state", "key-b", "a-standalone").await,
            0
        );
        let remaining: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM response_state
             WHERE api_key_id = 'key-a' AND id LIKE 'z-retained-%'",
        )
        .fetch_one(&db.pool)
        .await
        .unwrap();
        assert_eq!(remaining, 150);
        assert_eq!(
            count_rows(&db, "conversation_state", "key-a", "retained").await,
            1
        );
    }

    #[tokio::test]
    async fn online_sweep_activity_check_is_owner_scoped() {
        let (db, _dir) = temp_db().await;
        let timestamp = now_ms();
        // Both owners share a conversation ID with an expired tip. Only
        // key-b's conversation is stale; key-a's is freshly edited. If the
        // activity check dropped `api_key_id`, key-a would be pruned via
        // key-b's stale row.
        for (key, stale) in [("key-a", false), ("key-b", true)] {
            db.insert_conversation(&NewConversation::new(key, "shared"))
                .await
                .unwrap();
            let mut tip = response(key, "tip");
            tip.conversation_id = Some("shared".into());
            tip.status = "completed".into();
            tip.response = Some(json!({"id": "tip", "output": []}));
            tip.backend_id = Some("backend".into());
            tip.expires_at = Some(timestamp - 1);
            db.insert_response(&tip).await.unwrap();
            if stale {
                set_conversation_updated_at(&db, key, "shared", timestamp - 31 * DAY_MS).await;
            }
        }
        assert_eq!(
            db.prune_expired_responses(timestamp, 30).await.unwrap(),
            Pruned {
                responses: 1,
                conversations: 1,
                items: 0
            }
        );
        assert_eq!(count_rows(&db, "response_state", "key-a", "tip").await, 1);
        assert_eq!(
            count_rows(&db, "conversation_state", "key-a", "shared").await,
            1
        );
        assert_eq!(count_rows(&db, "response_state", "key-b", "tip").await, 0);
        assert_eq!(
            count_rows(&db, "conversation_state", "key-b", "shared").await,
            0
        );
    }

    #[tokio::test]
    async fn online_sweep_keeps_conversations_with_a_future_expiry() {
        let (db, _dir) = temp_db().await;
        let timestamp = now_ms();
        // Idle conversation: stale `updated_at` but a future explicit
        // deadline, so neither pruning path may touch it.
        db.insert_conversation(&NewConversation::new("key", "idle"))
            .await
            .unwrap();
        set_conversation_updated_at(&db, "key", "idle", timestamp - 31 * DAY_MS).await;
        set_conversation_expires_at(&db, "key", "idle", timestamp + DAY_MS).await;
        // Fully-expired responses under a future explicit deadline.
        db.insert_conversation(&NewConversation::new("key", "tipped"))
            .await
            .unwrap();
        let mut tip = response("key", "future-tip");
        tip.conversation_id = Some("tipped".into());
        tip.status = "completed".into();
        tip.response = Some(json!({"id": "future-tip", "output": []}));
        tip.backend_id = Some("backend".into());
        tip.expires_at = Some(timestamp - 1);
        db.insert_response(&tip).await.unwrap();
        set_conversation_updated_at(&db, "key", "tipped", timestamp - 31 * DAY_MS).await;
        set_conversation_expires_at(&db, "key", "tipped", timestamp + DAY_MS).await;

        assert_eq!(
            db.prune_expired_responses(timestamp, 30).await.unwrap(),
            Pruned::default()
        );
        assert_eq!(
            count_rows(&db, "conversation_state", "key", "idle").await,
            1
        );
        assert_eq!(
            count_rows(&db, "conversation_state", "key", "tipped").await,
            1
        );
        assert_eq!(
            count_rows(&db, "response_state", "key", "future-tip").await,
            1
        );
    }

    #[tokio::test]
    async fn online_sweep_prunes_fully_expired_conversation_with_past_expiry_and_fresh_activity() {
        let (db, _dir) = temp_db().await;
        let timestamp = now_ms();
        db.insert_conversation(&NewConversation::new("key", "conversation"))
            .await
            .unwrap();
        let mut tip = response("key", "past-expiry-tip");
        tip.conversation_id = Some("conversation".into());
        tip.status = "completed".into();
        tip.response = Some(json!({"id": "past-expiry-tip", "output": []}));
        tip.backend_id = Some("backend-old".into());
        tip.expires_at = Some(timestamp - 1);
        db.insert_response(&tip).await.unwrap();
        let mut item = NewConversationItem::new_append(
            "key",
            "conversation",
            "past-expiry-item",
            json!({"type": "message"}),
        );
        item.response_id = Some(tip.id.clone());
        db.insert_conversation_item(&item).await.unwrap();
        // Only the conversation's explicit deadline is past: its last
        // activity is fresh, so the `updated_at` cutoff alone would keep it.
        set_conversation_updated_at(&db, "key", "conversation", timestamp).await;
        set_conversation_expires_at(&db, "key", "conversation", timestamp - 1).await;

        assert_eq!(
            db.prune_expired_responses(timestamp, 30).await.unwrap(),
            Pruned {
                responses: 1,
                conversations: 1,
                items: 1
            }
        );
        assert_eq!(
            count_rows(&db, "response_state", "key", "past-expiry-tip").await,
            0
        );
        assert_eq!(
            count_rows(&db, "conversation_item", "key", "past-expiry-item").await,
            0
        );
        assert_eq!(
            count_rows(&db, "conversation_state", "key", "conversation").await,
            0
        );
    }

    #[tokio::test]
    async fn online_sweep_prunes_idle_conversation_with_past_expiry_and_fresh_activity() {
        let (db, _dir) = temp_db().await;
        let timestamp = now_ms();
        db.insert_conversation(&NewConversation::new("key", "idle"))
            .await
            .unwrap();
        db.insert_conversation_item(&NewConversationItem::new_append(
            "key",
            "idle",
            "idle-past-expiry-item",
            json!({"type": "message"}),
        ))
        .await
        .unwrap();
        // No responses: only the conversation's explicit deadline is past,
        // so the `updated_at` cutoff alone would keep it.
        set_conversation_updated_at(&db, "key", "idle", timestamp).await;
        set_conversation_expires_at(&db, "key", "idle", timestamp - 1).await;

        assert_eq!(
            db.prune_expired_responses(timestamp, 30).await.unwrap(),
            Pruned {
                responses: 0,
                conversations: 1,
                items: 1
            }
        );
        assert_eq!(
            count_rows(&db, "conversation_item", "key", "idle-past-expiry-item").await,
            0
        );
        assert_eq!(
            count_rows(&db, "conversation_state", "key", "idle").await,
            0
        );
    }

    #[tokio::test]
    async fn online_sweep_prunes_more_than_one_batch_of_conversations() {
        let (db, _dir) = temp_db().await;
        let timestamp = now_ms();
        // 33 conversations exceed the 32-per-batch limit, so the sweep
        // must loop instead of stopping after the first batch.
        for index in 0..33 {
            let conversation = format!("batch-{index}");
            db.insert_conversation(&NewConversation::new("key", &conversation))
                .await
                .unwrap();
            let mut tip = response("key", &format!("batch-tip-{index}"));
            tip.conversation_id = Some(conversation.clone());
            tip.status = "completed".into();
            tip.response = Some(json!({"id": tip.id.clone(), "output": []}));
            tip.expires_at = Some(timestamp - 1);
            db.insert_response(&tip).await.unwrap();
            set_conversation_updated_at(&db, "key", &conversation, timestamp - 31 * DAY_MS).await;
        }
        assert_eq!(
            db.prune_expired_responses(timestamp, 30).await.unwrap(),
            Pruned {
                responses: 33,
                conversations: 33,
                items: 0
            }
        );
        let remaining: i64 = sqlx::query_scalar("SELECT count(*) FROM response_state")
            .fetch_one(&db.pool)
            .await
            .unwrap();
        assert_eq!(remaining, 0);
    }

    #[tokio::test]
    async fn online_sweep_fully_expired_cursor_crosses_api_keys() {
        let (db, _dir) = temp_db().await;
        let timestamp = now_ms();
        // 33 fully-expired conversations under `key-a` with
        // high-sorting IDs, plus one under `key-b` with a low-sorting
        // ID. The first batch (32) leaves the cursor at a `key-a`
        // conversation, so the `key-b` conversation sorts after it
        // only by the `(api_key_id, conversation_id)` tuple: a cursor
        // comparing `conversation_id` alone would skip it.
        for index in 0..33 {
            let conversation = format!("z-conversation-{index:02}");
            db.insert_conversation(&NewConversation::new("key-a", &conversation))
                .await
                .unwrap();
            let mut tip = response("key-a", &format!("z-tip-{index:02}"));
            tip.conversation_id = Some(conversation.clone());
            tip.status = "completed".into();
            tip.response = Some(json!({"id": tip.id.clone(), "output": []}));
            tip.backend_id = Some("backend-old".into());
            tip.expires_at = Some(timestamp - 1);
            db.insert_response(&tip).await.unwrap();
            set_conversation_updated_at(&db, "key-a", &conversation, timestamp - 31 * DAY_MS).await;
        }
        db.insert_conversation(&NewConversation::new("key-b", "a-conversation"))
            .await
            .unwrap();
        let mut tip = response("key-b", "a-tip");
        tip.conversation_id = Some("a-conversation".into());
        tip.status = "completed".into();
        tip.response = Some(json!({"id": "a-tip", "output": []}));
        tip.backend_id = Some("backend-old".into());
        tip.expires_at = Some(timestamp - 1);
        db.insert_response(&tip).await.unwrap();
        set_conversation_updated_at(&db, "key-b", "a-conversation", timestamp - 31 * DAY_MS).await;

        assert_eq!(
            db.prune_expired_responses(timestamp, 30).await.unwrap(),
            Pruned {
                responses: 34,
                conversations: 34,
                items: 0
            }
        );
        let remaining_responses: i64 = sqlx::query_scalar("SELECT count(*) FROM response_state")
            .fetch_one(&db.pool)
            .await
            .unwrap();
        assert_eq!(remaining_responses, 0);
        let remaining_conversations: i64 =
            sqlx::query_scalar("SELECT count(*) FROM conversation_state")
                .fetch_one(&db.pool)
                .await
                .unwrap();
        assert_eq!(remaining_conversations, 0);
        assert_eq!(
            count_rows(&db, "conversation_state", "key-b", "a-conversation").await,
            0
        );
    }

    #[tokio::test]
    async fn online_sweep_response_budget_splits_fully_expired_batches() {
        let (db, _dir) = temp_db().await;
        let timestamp = now_ms();
        // Three conversations of 60 responses each: the first batch must
        // stop after the second conversation (120 responses, past the
        // 100-response budget) and commit, even though the batch could
        // hold 32 conversations. The third conversation lands in the
        // second batch, whatever order the batches select them in.
        for index in 0..3 {
            let conversation = format!("budget-{index}");
            db.insert_conversation(&NewConversation::new("key", &conversation))
                .await
                .unwrap();
            for response_index in 0..60 {
                let mut row = response("key", &format!("budget-{index}-{response_index}"));
                row.conversation_id = Some(conversation.clone());
                row.status = "completed".into();
                row.expires_at = Some(timestamp - 1);
                db.insert_response(&row).await.unwrap();
            }
            set_conversation_updated_at(&db, "key", &conversation, timestamp - 31 * DAY_MS).await;
        }
        sqlx::raw_sql(
            "CREATE TABLE prune_budget_counter (n INTEGER NOT NULL);
             INSERT INTO prune_budget_counter VALUES (0);
             CREATE TRIGGER prune_block_second_budget_batch
             BEFORE DELETE ON conversation_state
             BEGIN
                 UPDATE prune_budget_counter SET n = n + 1;
                 SELECT RAISE(ABORT, 'blocked second budget batch')
                 WHERE (SELECT n FROM prune_budget_counter) > 2;
             END;",
        )
        .execute(&db.pool)
        .await
        .unwrap();

        let error = db
            .prune_expired_responses(timestamp, 30)
            .await
            .expect_err("the second budget batch should fail");
        let rendered = format!("{error:#}");
        assert!(
            rendered.contains(
                "partial progress before failure: pruned 120 responses, 2 conversations, and 0 conversation items"
            ),
            "unexpected error: {rendered}"
        );
        assert!(
            rendered.contains("blocked second budget batch"),
            "unexpected error: {rendered}"
        );
        let remaining_responses: i64 = sqlx::query_scalar("SELECT count(*) FROM response_state")
            .fetch_one(&db.pool)
            .await
            .unwrap();
        assert_eq!(remaining_responses, 60);
        let remaining_conversations: i64 =
            sqlx::query_scalar("SELECT count(*) FROM conversation_state")
                .fetch_one(&db.pool)
                .await
                .unwrap();
        assert_eq!(remaining_conversations, 1);
    }

    #[tokio::test]
    async fn online_sweep_prunes_more_than_one_batch_of_idle_conversations() {
        let (db, _dir) = temp_db().await;
        let timestamp = now_ms();
        // 33 idle conversations exceed the 32-per-batch limit, so the
        // idle pass must loop instead of stopping after the first batch.
        for index in 0..33 {
            let conversation = format!("idle-{index}");
            db.insert_conversation(&NewConversation::new("key", &conversation))
                .await
                .unwrap();
            db.insert_conversation_item(&NewConversationItem::new_append(
                "key",
                &conversation,
                format!("idle-item-{index}"),
                json!({"type": "message"}),
            ))
            .await
            .unwrap();
            set_conversation_updated_at(&db, "key", &conversation, timestamp - 31 * DAY_MS).await;
        }
        assert_eq!(
            db.prune_expired_responses(timestamp, 30).await.unwrap(),
            Pruned {
                responses: 0,
                conversations: 33,
                items: 33
            }
        );
        let remaining_conversations: i64 =
            sqlx::query_scalar("SELECT count(*) FROM conversation_state")
                .fetch_one(&db.pool)
                .await
                .unwrap();
        assert_eq!(remaining_conversations, 0);
        let remaining_items: i64 = sqlx::query_scalar("SELECT count(*) FROM conversation_item")
            .fetch_one(&db.pool)
            .await
            .unwrap();
        assert_eq!(remaining_items, 0);
    }

    #[tokio::test]
    async fn online_sweep_idle_cursor_crosses_api_keys() {
        let (db, _dir) = temp_db().await;
        let timestamp = now_ms();
        // 33 idle conversations under `key-a` with high-sorting IDs,
        // plus one under `key-b` with a low-sorting ID, all with no
        // responses and activity past the cutoff. The first batch
        // (32) leaves the cursor at a `key-a` conversation, so the
        // `key-b` conversation sorts after it only by the
        // `(api_key_id, id)` tuple: a cursor comparing `id` alone
        // would skip it.
        for index in 0..33 {
            let conversation = format!("z-idle-{index:02}");
            db.insert_conversation(&NewConversation::new("key-a", &conversation))
                .await
                .unwrap();
            db.insert_conversation_item(&NewConversationItem::new_append(
                "key-a",
                &conversation,
                format!("z-idle-item-{index:02}"),
                json!({"type": "message"}),
            ))
            .await
            .unwrap();
            set_conversation_updated_at(&db, "key-a", &conversation, timestamp - 31 * DAY_MS).await;
        }
        db.insert_conversation(&NewConversation::new("key-b", "a-idle"))
            .await
            .unwrap();
        db.insert_conversation_item(&NewConversationItem::new_append(
            "key-b",
            "a-idle",
            "a-idle-item",
            json!({"type": "message"}),
        ))
        .await
        .unwrap();
        set_conversation_updated_at(&db, "key-b", "a-idle", timestamp - 31 * DAY_MS).await;

        assert_eq!(
            db.prune_expired_responses(timestamp, 30).await.unwrap(),
            Pruned {
                responses: 0,
                conversations: 34,
                items: 34
            }
        );
        let remaining_conversations: i64 =
            sqlx::query_scalar("SELECT count(*) FROM conversation_state")
                .fetch_one(&db.pool)
                .await
                .unwrap();
        assert_eq!(remaining_conversations, 0);
        let remaining_items: i64 = sqlx::query_scalar("SELECT count(*) FROM conversation_item")
            .fetch_one(&db.pool)
            .await
            .unwrap();
        assert_eq!(remaining_items, 0);
        assert_eq!(
            count_rows(&db, "conversation_state", "key-b", "a-idle").await,
            0
        );
    }

    #[tokio::test]
    async fn online_sweep_prunes_more_than_one_batch_of_detached_items() {
        let (db, _dir) = temp_db().await;
        let timestamp = now_ms();
        // 1,001 detached items exceed the 1,000-per-chunk limit, so the
        // detached pass must loop instead of stopping after the first chunk.
        db.insert_conversation(&NewConversation::new("key", "detached-batch"))
            .await
            .unwrap();
        let items: Vec<NewConversationItem> = (0..1001)
            .map(|index| {
                NewConversationItem::new_append(
                    "key",
                    "detached-batch",
                    format!("detached-{index}"),
                    json!({"type": "message"}),
                )
            })
            .collect();
        assert!(db.append_conversation_items(&items, None).await.unwrap());
        assert!(
            db.delete_conversation("key", "detached-batch")
                .await
                .unwrap()
        );
        sqlx::query(
            "UPDATE conversation_item
             SET created_at = ?1
             WHERE api_key_id = 'key' AND conversation_id IS NULL",
        )
        .bind(timestamp - 2 * DAY_MS)
        .execute(&db.pool)
        .await
        .unwrap();

        assert_eq!(
            db.prune_expired_responses(timestamp, 1).await.unwrap(),
            Pruned {
                responses: 0,
                conversations: 0,
                items: 1001
            }
        );
        let remaining: i64 = sqlx::query_scalar("SELECT count(*) FROM conversation_item")
            .fetch_one(&db.pool)
            .await
            .unwrap();
        assert_eq!(remaining, 0);
    }

    #[tokio::test]
    async fn online_sweep_prunes_more_than_one_chunk_of_legacy_standalone_responses() {
        let (db, _dir) = temp_db().await;
        let timestamp = now_ms();
        // 501 standalone legacy rows exceed the 500-per-chunk materialization
        // limit (and the 100-per-chunk successor-delete limit), so both
        // phases must loop instead of stopping after the first chunk.
        for index in 0..501 {
            let mut row = response("key", &format!("legacy-standalone-{index}"));
            row.status = "completed".into();
            db.insert_response(&row).await.unwrap();
            set_response_timestamps(&db, "key", &row.id, timestamp - 31 * DAY_MS).await;
        }
        assert_eq!(
            db.prune_expired_responses(timestamp, 30).await.unwrap(),
            Pruned {
                responses: 501,
                conversations: 0,
                items: 0
            }
        );
        let remaining: i64 = sqlx::query_scalar("SELECT count(*) FROM response_state")
            .fetch_one(&db.pool)
            .await
            .unwrap();
        assert_eq!(remaining, 0);
    }

    #[tokio::test]
    async fn online_sweep_materializes_more_than_one_chunk_of_legacy_fully_expired_conversation() {
        let (db, _dir) = temp_db().await;
        let timestamp = now_ms();
        db.insert_conversation(&NewConversation::new("key", "legacy-fully-expired"))
            .await
            .unwrap();
        // 501 legacy rows in one conversation exceed the 500-per-chunk
        // materialization limit. None has a body or backend pin, so no
        // row is a usable successor and the successor delete cannot
        // remove any of them; only the fully-expired path can, and it
        // requires every row to have a materialized deadline. If
        // materialization stopped after one chunk, the remaining row
        // would keep a NULL deadline and block that path.
        for index in 0..501 {
            let mut row = response("key", &format!("legacy-fully-expired-{index}"));
            row.conversation_id = Some("legacy-fully-expired".into());
            row.status = "completed".into();
            db.insert_response(&row).await.unwrap();
            set_response_timestamps(&db, "key", &row.id, timestamp - 2 * DAY_MS).await;
        }
        set_conversation_updated_at(&db, "key", "legacy-fully-expired", timestamp - 2 * DAY_MS)
            .await;
        assert_eq!(
            db.prune_expired_responses(timestamp, 1).await.unwrap(),
            Pruned {
                responses: 501,
                conversations: 1,
                items: 0
            }
        );
        let remaining_responses: i64 = sqlx::query_scalar("SELECT count(*) FROM response_state")
            .fetch_one(&db.pool)
            .await
            .unwrap();
        assert_eq!(remaining_responses, 0);
        assert_eq!(
            count_rows(&db, "conversation_state", "key", "legacy-fully-expired").await,
            0
        );
    }

    #[tokio::test]
    async fn online_sweep_prunes_more_than_one_chunk_of_expired_chain_under_usable_tip() {
        let (db, _dir) = temp_db().await;
        let timestamp = now_ms();
        db.insert_conversation(&NewConversation::new("key", "chain"))
            .await
            .unwrap();
        // 501 expired rows in a chain exceed the 100-per-chunk successor
        // delete limit, so it must loop instead of stopping after the
        // first chunk.
        let mut previous = None;
        for index in 0..501 {
            let id = format!("chain-expired-{index}");
            let mut row = response("key", &id);
            row.parent_response_id = previous.clone();
            row.conversation_id = Some("chain".into());
            row.status = "completed".into();
            row.response = Some(json!({"id": id.clone(), "output": []}));
            row.backend_id = Some("backend-old".into());
            row.expires_at = Some(timestamp - 1);
            db.insert_response(&row).await.unwrap();
            previous = Some(id);
        }
        let mut tip = response("key", "chain-usable-tip");
        tip.parent_response_id = previous;
        tip.conversation_id = Some("chain".into());
        tip.status = "completed".into();
        tip.response = Some(json!({"id": "chain-usable-tip", "output": []}));
        tip.backend_id = Some("backend-new".into());
        db.insert_response(&tip).await.unwrap();

        assert_eq!(
            db.prune_expired_responses(timestamp, 30).await.unwrap(),
            Pruned {
                responses: 501,
                conversations: 0,
                items: 0
            }
        );
        assert_eq!(
            count_rows(&db, "response_state", "key", "chain-usable-tip").await,
            1
        );
        assert_eq!(
            count_rows(&db, "conversation_state", "key", "chain").await,
            1
        );
        let remaining: i64 = sqlx::query_scalar("SELECT count(*) FROM response_state")
            .fetch_one(&db.pool)
            .await
            .unwrap();
        assert_eq!(remaining, 1);
    }

    #[tokio::test]
    async fn online_sweep_reports_partial_progress_when_second_batch_fails() {
        let (db, _dir) = temp_db().await;
        let timestamp = now_ms();
        // 33 fully-expired conversations: the first batch of 32 commits,
        // the 33rd lands in the second batch.
        for index in 0..33 {
            let conversation = format!("partial-{index:02}");
            db.insert_conversation(&NewConversation::new("key", &conversation))
                .await
                .unwrap();
            let mut tip = response("key", &format!("partial-tip-{index:02}"));
            tip.conversation_id = Some(conversation.clone());
            tip.status = "completed".into();
            tip.response = Some(json!({"id": tip.id.clone(), "output": []}));
            tip.expires_at = Some(timestamp - 1);
            db.insert_response(&tip).await.unwrap();
            let mut item = NewConversationItem::new_append(
                "key",
                &conversation,
                format!("partial-item-{index:02}"),
                json!({"type": "message"}),
            );
            item.response_id = Some(tip.id.clone());
            db.insert_conversation_item(&item).await.unwrap();
            set_conversation_updated_at(&db, "key", &conversation, timestamp - 31 * DAY_MS).await;
        }
        // Abort the 33rd conversation deletion, regardless of the order
        // batches select conversations in, so the failure lands in the
        // second fully-expired batch.
        sqlx::raw_sql(
            "CREATE TABLE prune_partial_counter (n INTEGER NOT NULL);
             INSERT INTO prune_partial_counter VALUES (0);
             CREATE TRIGGER prune_block_second_batch
             BEFORE DELETE ON conversation_state
             BEGIN
                 UPDATE prune_partial_counter SET n = n + 1;
                 SELECT RAISE(ABORT, 'blocked second fully-expired batch')
                 WHERE (SELECT n FROM prune_partial_counter) > 32;
             END;",
        )
        .execute(&db.pool)
        .await
        .unwrap();

        let error = db
            .prune_expired_responses(timestamp, 30)
            .await
            .expect_err("the second batch should fail");
        let rendered = format!("{error:#}");
        assert!(
            rendered.contains(
                "partial progress before failure: pruned 32 responses, 32 conversations, and 32 conversation items"
            ),
            "unexpected error: {rendered}"
        );
        assert!(
            rendered.contains("blocked second fully-expired batch"),
            "unexpected error: {rendered}"
        );
        // The first batch committed, but the rolled-back second batch
        // left its conversation, response, and item behind.
        let remaining_responses: i64 = sqlx::query_scalar("SELECT count(*) FROM response_state")
            .fetch_one(&db.pool)
            .await
            .unwrap();
        assert_eq!(remaining_responses, 1);
        let remaining_conversations: i64 =
            sqlx::query_scalar("SELECT count(*) FROM conversation_state")
                .fetch_one(&db.pool)
                .await
                .unwrap();
        assert_eq!(remaining_conversations, 1);
        let remaining_items: i64 = sqlx::query_scalar("SELECT count(*) FROM conversation_item")
            .fetch_one(&db.pool)
            .await
            .unwrap();
        assert_eq!(remaining_items, 1);
    }

    #[tokio::test]
    async fn online_sweep_reports_partial_progress_when_second_idle_batch_fails() {
        let (db, _dir) = temp_db().await;
        let timestamp = now_ms();
        // 33 idle conversations, each with one item: the first batch of
        // 32 commits, the 33rd lands in the second batch.
        for index in 0..33 {
            let conversation = format!("idle-partial-{index:02}");
            db.insert_conversation(&NewConversation::new("key", &conversation))
                .await
                .unwrap();
            db.insert_conversation_item(&NewConversationItem::new_append(
                "key",
                &conversation,
                format!("idle-partial-item-{index:02}"),
                json!({"type": "message"}),
            ))
            .await
            .unwrap();
            set_conversation_updated_at(&db, "key", &conversation, timestamp - 31 * DAY_MS).await;
        }
        // Abort the 33rd conversation deletion, regardless of the order
        // batches select conversations in, so the failure lands in the
        // second idle batch.
        sqlx::raw_sql(
            "CREATE TABLE prune_idle_partial_counter (n INTEGER NOT NULL);
             INSERT INTO prune_idle_partial_counter VALUES (0);
             CREATE TRIGGER prune_block_second_idle_batch
             BEFORE DELETE ON conversation_state
             BEGIN
                 UPDATE prune_idle_partial_counter SET n = n + 1;
                 SELECT RAISE(ABORT, 'blocked second idle batch')
                 WHERE (SELECT n FROM prune_idle_partial_counter) > 32;
             END;",
        )
        .execute(&db.pool)
        .await
        .unwrap();

        let error = db
            .prune_expired_responses(timestamp, 30)
            .await
            .expect_err("the second idle batch should fail");
        let rendered = format!("{error:#}");
        assert!(
            rendered.contains(
                "partial progress before failure: pruned 0 responses, 32 conversations, and 32 conversation items"
            ),
            "unexpected error: {rendered}"
        );
        assert!(
            rendered.contains("blocked second idle batch"),
            "unexpected error: {rendered}"
        );
        // The first batch committed, but the rolled-back second batch
        // left its conversation and item behind.
        let remaining_conversations: i64 =
            sqlx::query_scalar("SELECT count(*) FROM conversation_state")
                .fetch_one(&db.pool)
                .await
                .unwrap();
        assert_eq!(remaining_conversations, 1);
        let remaining_items: i64 = sqlx::query_scalar("SELECT count(*) FROM conversation_item")
            .fetch_one(&db.pool)
            .await
            .unwrap();
        assert_eq!(remaining_items, 1);
    }

    #[tokio::test]
    async fn online_sweep_item_budget_splits_idle_batches() {
        let (db, _dir) = temp_db().await;
        let timestamp = now_ms();
        // Three idle conversations of 60 items each: the first batch must
        // stop after the second conversation (120 items, past the
        // 100-row budget) and commit, even though the batch could hold
        // 32 conversations. The third conversation lands in the second
        // batch, whatever order the batches select them in.
        for index in 0..3 {
            let conversation = format!("idle-budget-{index}");
            db.insert_conversation(&NewConversation::new("key", &conversation))
                .await
                .unwrap();
            let items: Vec<NewConversationItem> = (0..60)
                .map(|item_index| {
                    NewConversationItem::new_append(
                        "key",
                        &conversation,
                        format!("idle-budget-{index}-{item_index}"),
                        json!({"type": "message"}),
                    )
                })
                .collect();
            assert!(db.append_conversation_items(&items, None).await.unwrap());
            set_conversation_updated_at(&db, "key", &conversation, timestamp - 31 * DAY_MS).await;
        }
        sqlx::raw_sql(
            "CREATE TABLE prune_idle_budget_counter (n INTEGER NOT NULL);
             INSERT INTO prune_idle_budget_counter VALUES (0);
             CREATE TRIGGER prune_block_second_idle_budget_batch
             BEFORE DELETE ON conversation_state
             BEGIN
                 UPDATE prune_idle_budget_counter SET n = n + 1;
                 SELECT RAISE(ABORT, 'blocked second idle budget batch')
                 WHERE (SELECT n FROM prune_idle_budget_counter) > 2;
             END;",
        )
        .execute(&db.pool)
        .await
        .unwrap();

        let error = db
            .prune_expired_responses(timestamp, 30)
            .await
            .expect_err("the second idle budget batch should fail");
        let rendered = format!("{error:#}");
        assert!(
            rendered.contains(
                "partial progress before failure: pruned 0 responses, 2 conversations, and 120 conversation items"
            ),
            "unexpected error: {rendered}"
        );
        assert!(
            rendered.contains("blocked second idle budget batch"),
            "unexpected error: {rendered}"
        );
        let remaining_conversations: i64 =
            sqlx::query_scalar("SELECT count(*) FROM conversation_state")
                .fetch_one(&db.pool)
                .await
                .unwrap();
        assert_eq!(remaining_conversations, 1);
        let remaining_items: i64 = sqlx::query_scalar("SELECT count(*) FROM conversation_item")
            .fetch_one(&db.pool)
            .await
            .unwrap();
        assert_eq!(remaining_items, 60);
    }

    #[tokio::test]
    async fn online_sweep_item_budget_splits_fully_expired_batches() {
        let (db, _dir) = temp_db().await;
        let timestamp = now_ms();
        // Three fully-expired conversations, each with one expired terminal
        // response and 60 items: the first batch must stop after the second
        // conversation (2 responses + 120 items, past the 100-row budget)
        // and commit, even though the batch could hold 32 conversations.
        // The third conversation lands in the second batch, whatever order
        // the batches select them in.
        for index in 0..3 {
            let conversation = format!("fully-expired-budget-{index}");
            db.insert_conversation(&NewConversation::new("key", &conversation))
                .await
                .unwrap();
            let mut tip = response("key", &format!("fully-expired-budget-tip-{index}"));
            tip.conversation_id = Some(conversation.clone());
            tip.status = "completed".into();
            tip.response = Some(json!({"id": tip.id.clone(), "output": []}));
            tip.expires_at = Some(timestamp - 1);
            db.insert_response(&tip).await.unwrap();
            let mut items: Vec<NewConversationItem> = (0..60)
                .map(|item_index| {
                    NewConversationItem::new_append(
                        "key",
                        &conversation,
                        format!("fully-expired-budget-{index}-{item_index}"),
                        json!({"type": "message"}),
                    )
                })
                .collect();
            for item in &mut items {
                item.response_id = Some(tip.id.clone());
            }
            assert!(db.append_conversation_items(&items, None).await.unwrap());
            set_conversation_updated_at(&db, "key", &conversation, timestamp - 31 * DAY_MS).await;
        }
        sqlx::raw_sql(
            "CREATE TABLE prune_fully_expired_budget_counter (n INTEGER NOT NULL);
             INSERT INTO prune_fully_expired_budget_counter VALUES (0);
             CREATE TRIGGER prune_block_second_fully_expired_budget_batch
             BEFORE DELETE ON conversation_state
             BEGIN
                 UPDATE prune_fully_expired_budget_counter SET n = n + 1;
                 SELECT RAISE(ABORT, 'blocked second fully-expired budget batch')
                 WHERE (SELECT n FROM prune_fully_expired_budget_counter) > 2;
             END;",
        )
        .execute(&db.pool)
        .await
        .unwrap();

        let error = db
            .prune_expired_responses(timestamp, 30)
            .await
            .expect_err("the second fully-expired budget batch should fail");
        let rendered = format!("{error:#}");
        assert!(
            rendered.contains(
                "partial progress before failure: pruned 2 responses, 2 conversations, and 120 conversation items"
            ),
            "unexpected error: {rendered}"
        );
        assert!(
            rendered.contains("blocked second fully-expired budget batch"),
            "unexpected error: {rendered}"
        );
        // The first batch committed, but the rolled-back second batch left
        // its conversation, response, and 60 items behind.
        let remaining_responses: i64 = sqlx::query_scalar("SELECT count(*) FROM response_state")
            .fetch_one(&db.pool)
            .await
            .unwrap();
        assert_eq!(remaining_responses, 1);
        let remaining_conversations: i64 =
            sqlx::query_scalar("SELECT count(*) FROM conversation_state")
                .fetch_one(&db.pool)
                .await
                .unwrap();
        assert_eq!(remaining_conversations, 1);
        let remaining_items: i64 = sqlx::query_scalar("SELECT count(*) FROM conversation_item")
            .fetch_one(&db.pool)
            .await
            .unwrap();
        assert_eq!(remaining_items, 60);
    }

    #[tokio::test]
    async fn online_sweep_prunes_detached_items_after_retention() {
        let (db, _dir) = temp_db().await;
        let timestamp = now_ms();
        // Old and recent detached items for one owner, an old detached item
        // for another owner, and an old item still attached to a live
        // conversation: only the detached old ones may go.
        for (key, conversation, item_id, old) in [
            ("key-a", "old-conversation", "old-detached", true),
            ("key-a", "recent-conversation", "recent-detached", false),
            ("key-b", "other-conversation", "other-detached", true),
        ] {
            db.insert_conversation(&NewConversation::new(key, conversation))
                .await
                .unwrap();
            db.insert_conversation_item(&NewConversationItem::new_append(
                key,
                conversation,
                item_id,
                json!({"type": "message"}),
            ))
            .await
            .unwrap();
            if old {
                set_conversation_item_created_at(&db, key, item_id, timestamp - 2 * DAY_MS).await;
            }
            assert!(db.delete_conversation(key, conversation).await.unwrap());
        }
        db.insert_conversation(&NewConversation::new("key-a", "live-conversation"))
            .await
            .unwrap();
        db.insert_conversation_item(&NewConversationItem::new_append(
            "key-a",
            "live-conversation",
            "attached-old",
            json!({"type": "message"}),
        ))
        .await
        .unwrap();
        // Fresh appends carry a creation time, checked before backdating.
        let created_at: Option<i64> = sqlx::query_scalar(
            "SELECT created_at FROM conversation_item WHERE api_key_id = 'key-a' AND item_id = 'attached-old'",
        )
        .fetch_one(&db.pool)
        .await
        .unwrap();
        assert!(created_at.is_some());
        set_conversation_item_created_at(&db, "key-a", "attached-old", timestamp - 2 * DAY_MS)
            .await;

        assert_eq!(
            db.prune_expired_responses(timestamp, 1).await.unwrap(),
            Pruned {
                responses: 0,
                conversations: 0,
                items: 2
            }
        );
        assert_eq!(
            count_rows(&db, "conversation_item", "key-a", "old-detached").await,
            0
        );
        assert_eq!(
            count_rows(&db, "conversation_item", "key-b", "other-detached").await,
            0
        );
        assert_eq!(
            count_rows(&db, "conversation_item", "key-a", "recent-detached").await,
            1
        );
        assert_eq!(
            count_rows(&db, "conversation_item", "key-a", "attached-old").await,
            1
        );
    }

    #[tokio::test]
    async fn online_sweep_prunes_idle_conversations_past_retention() {
        let (db, _dir) = temp_db().await;
        let timestamp = now_ms();
        db.insert_conversation(&NewConversation::new("key", "stale"))
            .await
            .unwrap();
        db.insert_conversation_item(&NewConversationItem::new_append(
            "key",
            "stale",
            "stale-item",
            json!({"type": "message"}),
        ))
        .await
        .unwrap();
        set_conversation_updated_at(&db, "key", "stale", timestamp - 2 * DAY_MS).await;
        db.insert_conversation(&NewConversation::new("key", "fresh"))
            .await
            .unwrap();
        db.insert_conversation_item(&NewConversationItem::new_append(
            "key",
            "fresh",
            "fresh-item",
            json!({"type": "message"}),
        ))
        .await
        .unwrap();

        assert_eq!(
            db.prune_expired_responses(timestamp, 1).await.unwrap(),
            Pruned {
                responses: 0,
                conversations: 1,
                items: 1
            }
        );
        assert_eq!(
            count_rows(&db, "conversation_state", "key", "stale").await,
            0
        );
        assert_eq!(
            count_rows(&db, "conversation_item", "key", "stale-item").await,
            0
        );
        assert_eq!(
            count_rows(&db, "conversation_state", "key", "fresh").await,
            1
        );
        assert_eq!(
            count_rows(&db, "conversation_item", "key", "fresh-item").await,
            1
        );
    }

    #[tokio::test]
    async fn conversation_item_created_at_migration_preserves_legacy_rows() {
        let mut connection =
            <sqlx::SqliteConnection as sqlx::Connection>::connect("sqlite::memory:")
                .await
                .unwrap();
        sqlx::raw_sql(
            "CREATE TABLE conversation_item (
                 item_key INTEGER PRIMARY KEY,
                 api_key_id TEXT NOT NULL,
                 conversation_id TEXT,
                 position INTEGER NOT NULL,
                 item_id TEXT NOT NULL,
                 item_json TEXT NOT NULL,
                 response_id TEXT
             ) STRICT;
             INSERT INTO conversation_item
                 (api_key_id, conversation_id, position, item_id, item_json, response_id)
             VALUES ('key', NULL, 0, 'legacy-item', '{}', NULL);",
        )
        .execute(&mut connection)
        .await
        .unwrap();
        sqlx::raw_sql(include_str!(
            "../../migrations/0012_conversation_item_created_at.sql"
        ))
        .execute(&mut connection)
        .await
        .unwrap();

        let created_at: Option<i64> = sqlx::query_scalar(
            "SELECT created_at FROM conversation_item WHERE item_id = 'legacy-item'",
        )
        .fetch_one(&mut connection)
        .await
        .unwrap();
        assert_eq!(created_at, None);
        let index: Option<String> = sqlx::query_scalar(
            "SELECT name FROM sqlite_master WHERE type = 'index' AND name = 'conversation_item_detached_created_at'",
        )
        .fetch_one(&mut connection)
        .await
        .unwrap();
        assert_eq!(
            index.as_deref(),
            Some("conversation_item_detached_created_at")
        );
    }

    #[tokio::test]
    async fn conversation_item_inserts_stamp_created_at() {
        let (db, _dir) = temp_db().await;
        let before = now_ms();
        db.insert_conversation_with_items(
            &NewConversation::new("key", "initial"),
            &[NewConversationItem::new_append(
                "key",
                "initial",
                "initial-item",
                json!({"type": "message"}),
            )],
        )
        .await
        .unwrap();
        db.insert_conversation(&NewConversation::new("key", "batched"))
            .await
            .unwrap();
        let mut pending = response("key", "batched-response");
        pending.conversation_id = Some("batched".into());
        db.insert_response(&pending).await.unwrap();
        let conversation = db
            .load_conversation("key", "batched")
            .await
            .unwrap()
            .unwrap();
        let mut completed = pending.clone();
        completed.status = "completed".into();
        completed.response = Some(json!({"id": "batched-response", "status": "completed"}));
        let mut batch_item = NewConversationItem::new_append(
            "key",
            "batched",
            "batch-item",
            json!({"type": "message"}),
        );
        batch_item.response_id = Some("batched-response".into());
        assert!(
            db.save_response_batch(
                &completed,
                &[],
                std::slice::from_ref(&batch_item),
                Some(conversation.version),
                Some(conversation.generation.as_str()),
                true,
                TEST_RESPONSES_DAYS,
            )
            .await
            .unwrap()
        );
        db.insert_conversation(&NewConversation::new("key", "appended"))
            .await
            .unwrap();
        db.insert_conversation_item(&NewConversationItem::new_append(
            "key",
            "appended",
            "appended-item",
            json!({"type": "message"}),
        ))
        .await
        .unwrap();
        for item_id in ["initial-item", "batch-item", "appended-item"] {
            let created_at: Option<i64> = sqlx::query_scalar(
                "SELECT created_at FROM conversation_item WHERE api_key_id = 'key' AND item_id = ?1",
            )
            .bind(item_id)
            .fetch_one(&db.pool)
            .await
            .unwrap();
            assert!(
                created_at.is_some_and(|created| created >= before),
                "{item_id} was not stamped"
            );
        }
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

        assert_eq!(
            db.prune_expired_responses(timestamp, 1).await.unwrap(),
            Pruned {
                responses: 2,
                conversations: 0,
                items: 0
            }
        );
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
        assert_eq!(
            db.prune_expired_responses(timestamp, 30).await.unwrap(),
            Pruned::default()
        );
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
        // An unexpired bodyless tip keeps the conversation partially
        // expired, so the legacy row is materialized but retained and
        // still fails closed instead of being pruned with the conversation.
        let mut bodyless = response("key", "bodyless-newer");
        bodyless.conversation_id = Some("conversation".into());
        bodyless.status = "completed".into();
        db.insert_response(&bodyless).await.unwrap();
        assert!(
            db.load_response("key", "legacy-tip")
                .await
                .unwrap()
                .is_some()
        );

        assert_eq!(
            db.prune_expired_responses(timestamp, 1).await.unwrap(),
            Pruned::default()
        );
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
