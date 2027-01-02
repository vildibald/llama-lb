//! The API for clients.

mod api;
mod attachments;
pub mod comfyui;
mod containers;
pub mod effort;
mod embed;
mod files;
mod forward;
mod mcp;
pub mod mcp_client;
mod media;
mod modality;
mod pictures;
// The relay's Responses capture remains self-contained for its tests. Forwarding
// uses the forward-local capture so terminal persistence can fail closed.
#[allow(dead_code)]
mod relay;
mod responses;
mod responses_chat;
mod sandbox;
mod stills;
#[cfg(test)]
mod tests;
mod tool_names;
mod vector_stores;
mod videos;
mod wan2gp;
mod web_search;

pub use mcp::Pictures;
#[cfg(test)]
pub use stills::frames;
pub use vector_stores::{Indexer, run as run_indexer};

use std::{future::Future, sync::Arc};

use axum::{
    Json, Router,
    body::{Body, to_bytes},
    extract::{Path, Query, State},
    http::HeaderMap,
    response::{IntoResponse, Response},
};
use http_body_util::LengthLimitError;
use serde_json::{Map, Value, json};

use self::forward::new_id;
use crate::{
    api::{
        Server, client_public_routes, client_routes, containers_routes, conversations_routes,
        files_routes, responses_routes, vector_stores_routes,
    },
    config::{Api, Scope},
    db::{
        ConversationState, ConversationSummary, Db, NewConversation, NewConversationItem,
        ResponseState, is_constraint_error,
    },
    error::ApiError,
    state::{App, Caller},
};

pub fn routes() -> Router<Arc<App>> {
    Router::new()
        .merge(client_public_routes::<Server>())
        .merge(client_routes::<Server>())
        .merge(responses_routes::<Server>())
        .merge(conversations_routes::<Server>())
        .merge(files_routes::<Server>())
        .merge(containers_routes::<Server>())
        .merge(vector_stores_routes::<Server>())
        .merge(comfyui::more_routes())
}

/// Lists the models and aliases the key may use.
fn models(State(app): State<Arc<App>>, headers: &HeaderMap) -> Response {
    let caller = match app.authenticate(headers, &[]) {
        Ok(caller) => caller,
        Err(error) => return error.response(Api::OpenAi),
    };
    let data: Vec<_> = caller
        .snapshot
        .enabled_models()
        .filter(|model| {
            caller.key.allows(&model.name) && !comfyui::is_pool(&caller.snapshot, model)
        })
        .flat_map(|model| {
            let capabilities = media::capabilities(&caller.snapshot, model);
            let (input, output) = modality::of_model(&caller.snapshot, model);
            let formats = modality::formats_of_model(&caller.snapshot, model);
            std::iter::once(&model.name)
                .chain(&model.aliases)
                .map(move |id| {
                    let mut entry = json!({
                        "id": id, "object": "model", "created": 0, "owned_by": "llama-lb",
                        "input_modalities": input, "output_modalities": output,
                        "api": formats,
                    });
                    if let Some(capabilities) = &capabilities {
                        entry["capabilities"] = capabilities.clone();
                    }
                    if !model.reasoning_efforts.is_empty() {
                        entry["reasoning_efforts"] = json!(model.reasoning_efforts);
                    }
                    if let Some(effort) = &model.default_reasoning_effort {
                        entry["default_reasoning_effort"] = json!(effort);
                    }
                    entry
                })
        })
        .collect();
    Json(json!({"object": "list", "data": data})).into_response()
}

/// Runs an owner-scoped management operation and gives it the Responses error format.
async fn manage<F, Fut>(app: &Arc<App>, headers: &HeaderMap, f: F) -> Response
where
    F: FnOnce(Caller) -> Fut + Send,
    Fut: Future<Output = Result<Value, ApiError>> + Send,
{
    let caller = match app.authenticate(headers, &[Scope::Responses]) {
        Ok(caller) => caller,
        Err(error) => return error.response(Api::Responses),
    };
    match f(caller).await {
        Ok(value) => Json(value).into_response(),
        Err(error) => error.response(Api::Responses),
    }
}

fn internal(error: &anyhow::Error) -> ApiError {
    if is_constraint_error(error) {
        return ApiError::ResponseConflict(
            "the stored state violates a relationship or uniqueness constraint".to_owned(),
        );
    }
    tracing::warn!("Responses management database error: {error:#}");
    ApiError::Unavailable("the stored Responses state is temporarily unavailable".to_owned())
}

fn invalid_conversation_items(error: &anyhow::Error) -> ApiError {
    if is_constraint_error(error) {
        ApiError::BadRequest("conversation items are invalid or already exist".to_owned())
    } else {
        internal(error)
    }
}

async fn read_body(caller: &Caller, body: Body) -> Result<Map<String, Value>, ApiError> {
    let limit = caller.snapshot.config().server.max_body_mb << 20;
    let bytes = to_bytes(body, limit).await.map_err(|error| {
        if error.into_inner().is::<LengthLimitError>() {
            ApiError::BodyTooLarge
        } else {
            ApiError::BadRequest("the request body was cut off".to_owned())
        }
    })?;
    if bytes.is_empty() {
        return Ok(Map::new());
    }
    serde_json::from_slice(&bytes)
        .map_err(|error| ApiError::BadRequest(format!("the body is not a JSON object: {error}")))
}

fn metadata(body: &Map<String, Value>, required: bool) -> Result<Value, ApiError> {
    match body.get("metadata") {
        Some(Value::Object(metadata)) => Ok(Value::Object(metadata.clone())),
        None | Some(Value::Null) if !required => Ok(Value::Object(Map::new())),
        None => Err(ApiError::BadRequest("\"metadata\" is missing".to_owned())),
        Some(_) => Err(ApiError::BadRequest(
            "\"metadata\" must be an object".to_owned(),
        )),
    }
}

fn validate_safety_identifier(body: &Map<String, Value>) -> Result<(), ApiError> {
    match body.get("safety_identifier") {
        None | Some(Value::Null) => Ok(()),
        Some(Value::String(identifier)) if identifier.chars().count() <= 128 => Ok(()),
        Some(Value::String(_)) => Err(ApiError::BadRequest(
            "\"safety_identifier\" may contain at most 128 characters".to_owned(),
        )),
        Some(_) => Err(ApiError::BadRequest(
            "\"safety_identifier\" must be a string or null".to_owned(),
        )),
    }
}

/// Decodes the official `items` array using the Conversation input union.
/// Strings become easy-input messages; known object items are deeply validated
/// and remain intact so they can be replayed without lossy conversion.
fn conversation_items(
    body: &Map<String, Value>,
    required: bool,
    allow_null: bool,
) -> Result<Vec<Value>, ApiError> {
    let value = match body.get("items") {
        Some(value) => value,
        None if required => {
            return Err(ApiError::BadRequest("\"items\" is missing".to_owned()));
        }
        None => return Ok(Vec::new()),
    };
    if value.is_null() && allow_null {
        return Ok(Vec::new());
    }
    let items = value
        .as_array()
        .ok_or_else(|| ApiError::BadRequest("\"items\" must be an array".to_owned()))?;
    if items.len() > 20 {
        return Err(ApiError::BadRequest(
            "\"items\" may contain at most 20 items".to_owned(),
        ));
    }
    responses::normalize_input(value)
        .map_err(|error| ApiError::BadRequest(format!("\"items\" is invalid: {error}")))
}

/// Decodes either the official batch shape or the legacy singular wrapper.
/// Both paths use the same deep item validation and easy-message normalization.
fn conversation_write_items(body: &Map<String, Value>) -> Result<(bool, Vec<Value>), ApiError> {
    let singular = !body.contains_key("items") && body.contains_key("item");
    let values = if body.contains_key("items") {
        conversation_items(body, true, false)?
    } else if let Some(item) = body.get("item") {
        responses::normalize_input(&Value::Array(vec![item.clone()]))
            .map_err(|error| ApiError::BadRequest(format!("\"item\" is invalid: {error}")))?
    } else {
        return Err(ApiError::BadRequest("\"items\" is missing".to_owned()));
    };
    Ok((singular, values))
}

/// Assigns stable, nonempty IDs and builds owner-scoped rows for an atomic
/// append. Duplicate IDs within one request are rejected before any write.
fn prepare_conversation_items(
    api_key_id: &str,
    conversation_id: &str,
    values: Vec<Value>,
) -> Result<Vec<NewConversationItem>, ApiError> {
    let mut ids = std::collections::HashSet::new();
    values
        .into_iter()
        .map(|mut item| {
            let item_id = match item.get("id") {
                Some(Value::String(id)) if !id.is_empty() => {
                    let id = id.clone();
                    if !ids.insert(id.clone()) {
                        return Err(ApiError::BadRequest(
                            "conversation item IDs must be unique".to_owned(),
                        ));
                    }
                    id
                }
                Some(_) => {
                    return Err(ApiError::BadRequest(
                        "conversation item \"id\" must be a non-empty string".to_owned(),
                    ));
                }
                None => {
                    let mut id = new_id("item_");
                    while !ids.insert(id.clone()) {
                        id = new_id("item_");
                    }
                    id
                }
            };
            let object = item.as_object_mut().ok_or_else(|| {
                ApiError::BadRequest("conversation items must be JSON objects".to_owned())
            })?;
            object.insert("id".to_owned(), item_id.clone().into());
            Ok(NewConversationItem::new_append(
                api_key_id,
                conversation_id,
                item_id,
                item,
            ))
        })
        .collect()
}

/// Uses the database item ID in the public representation. Replay input keeps
/// its original JSON; this decoration only makes list/get cursor IDs resolvable.
fn conversation_item_json(item: &Value, item_id: &str) -> Value {
    let mut item = item.clone();
    let missing_id = item
        .get("id")
        .and_then(Value::as_str)
        .is_none_or(str::is_empty);
    if missing_id && let Some(object) = item.as_object_mut() {
        object.insert("id".to_owned(), item_id.into());
    }
    item
}

fn conversation_item_list(rows: &[NewConversationItem]) -> Value {
    let ids: Vec<String> = rows.iter().map(|row| row.item_id.clone()).collect();
    let data: Vec<Value> = rows
        .iter()
        .map(|row| conversation_item_json(&row.item, &row.item_id))
        .collect();
    list_json(&data, &ids, false)
}

fn active_response(status: &str) -> bool {
    matches!(status, "pending" | "queued" | "in_progress")
}

fn background_response(state: &ResponseState) -> bool {
    state.original_request.get("background") == Some(&Value::Bool(true))
}

fn ensure_complete(state: &ResponseState) -> Result<(), ApiError> {
    if active_response(&state.status) || state.response.is_none() {
        return Err(ApiError::ResponseConflict(
            "the stored response is not complete".to_owned(),
        ));
    }
    Ok(())
}

/// Reapplies the relationships that are authoritative in `response_state`.
/// Saved bodies and original requests can contain selectors left behind by an
/// unlink, so they must not be returned verbatim by the management API.
fn normalize_response(state: &ResponseState, mut response: Value) -> Value {
    let Some(object) = response.as_object_mut() else {
        return response;
    };
    if let Some(parent_id) = state.parent_response_id.as_deref() {
        object.insert("previous_response_id".to_owned(), parent_id.into());
    } else {
        object.remove("previous_response_id");
    }
    if let Some(conversation_id) = state.conversation_id.as_deref() {
        match object.get_mut("conversation") {
            Some(Value::Object(conversation)) => {
                conversation.insert("id".to_owned(), conversation_id.into());
            }
            Some(conversation @ Value::String(_)) => *conversation = conversation_id.into(),
            _ => {
                object.insert("conversation".to_owned(), json!({"id": conversation_id}));
            }
        }
        if object.contains_key("conversation_id") {
            object.insert("conversation_id".to_owned(), conversation_id.into());
        }
    } else {
        object.remove("conversation");
        object.remove("conversation_id");
    }
    response
}

fn stored_snapshot(state: &ResponseState, status: &str) -> Value {
    let snapshot = responses::response_snapshot(
        &state.id,
        status,
        &state.requested_model,
        state.created_at / 1000,
        &state.original_request,
        state.response.as_ref(),
    );
    normalize_response(state, snapshot)
}

fn response_body(state: &ResponseState) -> Result<Value, ApiError> {
    if active_response(&state.status) {
        return Ok(stored_snapshot(state, &state.status));
    }
    if state.response.is_none()
        && matches!(state.status.as_str(), "cancelled" | "failed" | "incomplete")
    {
        return Ok(stored_snapshot(state, &state.status));
    }
    ensure_complete(state)?;
    let response = state
        .response
        .clone()
        .ok_or_else(|| ApiError::ResponseConflict("the stored response has no body".to_owned()))?;
    Ok(normalize_response(state, response))
}

fn conversation_json(state: &ConversationState) -> Value {
    json!({
        "id": state.id,
        "object": "conversation",
        "created_at": state.created_at / 1000,
        "metadata": state.metadata,
        "expires_at": state.expires_at.map(|timestamp| timestamp / 1000),
    })
}

fn conversation_summary_json(row: &ConversationSummary) -> Value {
    json!({
        "id": row.id,
        "object": "conversation",
        "created_at": row.created_at / 1000,
        "updated_at": row.updated_at / 1000,
        "metadata": row.metadata,
        "model": row.model,
        "expires_at": row.expires_at.map(|timestamp| timestamp / 1000),
    })
}

fn same_conversation_instance(current: &ConversationState, expected: &ConversationState) -> bool {
    current.generation.as_str() == expected.generation.as_str()
}

fn same_conversation_revision(current: &ConversationState, expected: &ConversationState) -> bool {
    same_conversation_instance(current, expected) && current.version == expected.version
}

#[derive(Default, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct ListItemsQuery {
    after: Option<String>,
    limit: Option<String>,
    order: Option<String>,
    before: Option<String>,
    item_type: Option<String>,
    include: Option<Vec<String>>,
}

struct PageQuery {
    after: Option<String>,
    limit: u32,
    descending: bool,
}

impl ListItemsQuery {
    fn page(self) -> Result<PageQuery, ApiError> {
        if self.before.is_some() || self.item_type.is_some() || self.include.is_some() {
            return Err(ApiError::BadRequest(
                "before, item_type, and include are not supported yet".to_owned(),
            ));
        }
        let after = match self.after {
            Some(after) if after.is_empty() => {
                return Err(ApiError::BadRequest(
                    "\"after\" must be a non-empty ID".to_owned(),
                ));
            }
            after => after,
        };
        let limit = self
            .limit
            .as_deref()
            .unwrap_or("20")
            .parse::<u32>()
            .map_err(|_| {
                ApiError::BadRequest("\"limit\" must be an integer from 1 to 100".to_owned())
            })?;
        if !(1..=100).contains(&limit) {
            return Err(ApiError::BadRequest(
                "\"limit\" must be an integer from 1 to 100".to_owned(),
            ));
        }
        let descending = match self.order.as_deref() {
            None | Some("desc") => true,
            Some("asc") => false,
            Some(_) => {
                return Err(ApiError::BadRequest(
                    "\"order\" must be \"asc\" or \"desc\"".to_owned(),
                ));
            }
        };
        Ok(PageQuery {
            after,
            limit,
            descending,
        })
    }
}

struct PageWindow {
    offset: usize,
    count: usize,
    has_more: bool,
}

/// Finds the ascending-position window for a cursor page. For descending pages,
/// the window ends immediately before the cursor in the ascending list.
fn page_window(len: usize, cursor: Option<usize>, limit: u32, descending: bool) -> PageWindow {
    let limit = usize::try_from(limit).unwrap_or(usize::MAX);
    let (offset, count, has_more) = if descending {
        let boundary = cursor.unwrap_or(len);
        let count = boundary.min(limit);
        (boundary - count, count, boundary > count)
    } else {
        let offset = cursor.map_or(0, |index| index.saturating_add(1));
        let count = len.saturating_sub(offset).min(limit);
        (offset, count, len > offset + count)
    };
    PageWindow {
        offset,
        count,
        has_more,
    }
}

/// Converts an ascending-position window into the response's display order.
/// The caller supplies the same snapshot used to find the cursor, so there is
/// no second query whose offsets could be invalidated by a concurrent delete.
fn page_indices(len: usize, cursor: Option<usize>, page: &PageQuery) -> (Vec<usize>, bool) {
    let window = page_window(len, cursor, page.limit, page.descending);
    let end = window.offset + window.count;
    let mut indices: Vec<usize> = (window.offset..end).collect();
    if page.descending {
        indices.reverse();
    }
    (indices, window.has_more)
}

fn cursor_index<T, F>(
    items: &[T],
    after: Option<&str>,
    matches: F,
) -> Result<Option<usize>, ApiError>
where
    F: Fn(&T, &str) -> bool,
{
    let Some(after) = after else {
        return Ok(None);
    };
    items
        .iter()
        .position(|item| matches(item, after))
        .map(Some)
        .ok_or_else(|| ApiError::BadRequest("the pagination cursor was not found".to_owned()))
}

fn list_json(data: &[Value], ids: &[String], has_more: bool) -> Value {
    let first_id = ids.first().cloned().map_or(Value::Null, Value::from);
    let last_id = ids.last().cloned().map_or(Value::Null, Value::from);
    json!({
        "object": "list",
        "data": data,
        "first_id": first_id,
        "last_id": last_id,
        "has_more": has_more,
    })
}

fn conversation_item_matches(item_id: &str, requested: &str) -> bool {
    item_id == requested
}

/// Builds stable cursor IDs for response input items. The first nonempty
/// occurrence of an ID is retained for compatibility. Missing, empty, and later
/// duplicate IDs get position-based IDs; all explicit IDs are reserved so
/// fallback IDs cannot collide with them. The same input snapshot therefore
/// produces the same IDs for normal rows and for the incomplete-row fallback.
fn response_item_ids(items: &[Value]) -> Vec<String> {
    let mut reserved = std::collections::HashSet::<&str>::new();
    for item in items {
        if let Some(id) = item
            .get("id")
            .and_then(Value::as_str)
            .filter(|id| !id.is_empty())
        {
            reserved.insert(id);
        }
    }

    let mut used = std::collections::HashSet::<String>::new();
    items
        .iter()
        .enumerate()
        .map(|(position, item)| {
            let explicit = item
                .get("id")
                .and_then(Value::as_str)
                .filter(|id| !id.is_empty())
                .filter(|id| !used.contains(*id));
            if let Some(id) = explicit {
                used.insert(id.to_owned());
                return id.to_owned();
            }

            let base = format!("item_{position}");
            let mut candidate = base.clone();
            let mut suffix = 1;
            while used.contains(&candidate) || reserved.contains(candidate.as_str()) {
                candidate = format!("{base}_{suffix}");
                suffix += 1;
            }
            used.insert(candidate.clone());
            candidate
        })
        .collect()
}

/// Builds the public representation of a response input item with the same
/// stable ID used for pagination. Legacy scalar strings are normalized to the
/// same easy user-message shape used by the Responses input parser.
fn response_input_item_json(item: &Value, item_id: &str) -> Value {
    if let Value::String(text) = item {
        return json!({"id": item_id, "role": "user", "content": text});
    }
    let mut item = item.clone();
    if let Some(object) = item.as_object_mut() {
        object.insert("id".to_owned(), item_id.into());
    }
    item
}

/// The subset of a conversation row needed by the route. Keeping this local
/// avoids exposing storage-row types just to implement bounded pagination.
struct ConversationRow {
    item_id: String,
    item: Value,
}

async fn conversation_rows_page(
    db: &Db,
    api_key_id: &str,
    conversation_id: &str,
    limit: u32,
    offset: u32,
) -> Result<Vec<ConversationRow>, ApiError> {
    let rows = db
        .list_conversation_items_page(api_key_id, conversation_id, limit, offset)
        .await
        .map_err(|error| internal(&error))?;
    Ok(rows
        .into_iter()
        .map(|row| ConversationRow {
            item_id: row.item_id,
            item: row.item,
        })
        .collect())
}

fn pagination_offset(offset: usize) -> Result<u32, ApiError> {
    u32::try_from(offset).map_err(|_| {
        ApiError::ResponseConflict("the conversation has too many items to paginate".to_owned())
    })
}

fn pagination_limit(limit: usize) -> Result<u32, ApiError> {
    u32::try_from(limit).map_err(|_| {
        ApiError::ResponseConflict("the conversation has too many items to paginate".to_owned())
    })
}

/// Finds an `after` cursor without retaining the item set. The existing DB API
/// is offset-based, so a large cursor can require several bounded scans. A
/// keyset API can replace this scan without changing the route contract.
async fn conversation_cursor(
    db: &Db,
    api_key_id: &str,
    conversation_id: &str,
    after: &str,
) -> Result<usize, ApiError> {
    const SCAN_LIMIT: u32 = 100;
    let mut offset = 0_u32;
    loop {
        let rows =
            conversation_rows_page(db, api_key_id, conversation_id, SCAN_LIMIT, offset).await?;
        if let Some(index) = rows.iter().position(|row| row.item_id == after) {
            let base = usize::try_from(offset).map_err(|_| {
                ApiError::ResponseConflict("the conversation cursor is too large".to_owned())
            })?;
            return base.checked_add(index).ok_or_else(|| {
                ApiError::ResponseConflict("the conversation cursor is too large".to_owned())
            });
        }
        if rows.len() < usize::try_from(SCAN_LIMIT).unwrap_or(usize::MAX) {
            return Err(ApiError::BadRequest(
                "the pagination cursor was not found".to_owned(),
            ));
        }
        let advance = u32::try_from(rows.len()).map_err(|_| {
            ApiError::ResponseConflict("the conversation has too many items to paginate".to_owned())
        })?;
        offset = offset.checked_add(advance).ok_or_else(|| {
            ApiError::ResponseConflict("the conversation has too many items to paginate".to_owned())
        })?;
    }
}

/// Counts rows with bounded one-row probes. This is only needed for a descending
/// first page, where the last rows must be selected without knowing the length.
async fn conversation_item_count(
    db: &Db,
    api_key_id: &str,
    conversation_id: &str,
) -> Result<usize, ApiError> {
    if conversation_rows_page(db, api_key_id, conversation_id, 1, 0)
        .await?
        .is_empty()
    {
        return Ok(0);
    }

    // Invariant: `low` rows are known to exist and `high` is known to be past
    // the end. Exponential probing avoids reading every item just to find the
    // end; binary search then finds the exact count.
    let mut low = 1_u32;
    let mut high = 1_u32;
    loop {
        if conversation_rows_page(db, api_key_id, conversation_id, 1, high)
            .await?
            .is_empty()
        {
            break;
        }
        low = high.checked_add(1).ok_or_else(|| {
            ApiError::ResponseConflict("the conversation has too many items to paginate".to_owned())
        })?;
        high = high.checked_mul(2).ok_or_else(|| {
            ApiError::ResponseConflict("the conversation has too many items to paginate".to_owned())
        })?;
    }
    while low < high {
        let middle = low + (high - low) / 2;
        if conversation_rows_page(db, api_key_id, conversation_id, 1, middle)
            .await?
            .is_empty()
        {
            high = middle;
        } else {
            low = middle + 1;
        }
    }
    usize::try_from(low).map_err(|_| {
        ApiError::ResponseConflict("the conversation has too many items to paginate".to_owned())
    })
}

#[allow(clippy::too_many_lines)]
async fn conversation_item_page(
    db: &Db,
    api_key_id: &str,
    conversation_id: &str,
    page: &PageQuery,
) -> Result<Value, ApiError> {
    let before = db
        .load_conversation(api_key_id, conversation_id)
        .await
        .map_err(|error| internal(&error))?
        .ok_or(ApiError::ResponseNotFound)?;
    let cursor = match page.after.as_deref() {
        Some(after) => Some(conversation_cursor(db, api_key_id, conversation_id, after).await?),
        None => None,
    };
    let limit = usize::try_from(page.limit).unwrap_or(usize::MAX);
    let (mut rows, has_more) = if !page.descending {
        let offset = match cursor {
            Some(index) => index.checked_add(1).ok_or_else(|| {
                ApiError::ResponseConflict("the conversation cursor is too large".to_owned())
            })?,
            None => 0,
        };
        let mut rows = conversation_rows_page(
            db,
            api_key_id,
            conversation_id,
            page.limit + 1,
            pagination_offset(offset)?,
        )
        .await?;
        let has_more = rows.len() > limit;
        rows.truncate(limit);
        (rows, has_more)
    } else if let Some(cursor) = cursor {
        if cursor == 0 {
            (Vec::new(), false)
        } else {
            let fetch = cursor.min(limit + 1);
            let offset = cursor - fetch;
            let mut rows = conversation_rows_page(
                db,
                api_key_id,
                conversation_id,
                pagination_limit(fetch)?,
                pagination_offset(offset)?,
            )
            .await?;
            if rows.len() != fetch {
                return Err(ApiError::ResponseConflict(
                    "the conversation changed while listing items".to_owned(),
                ));
            }
            let has_more = fetch > limit;
            rows = rows.into_iter().skip(fetch.saturating_sub(limit)).collect();
            (rows, has_more)
        }
    } else {
        let total = conversation_item_count(db, api_key_id, conversation_id).await?;
        let fetch = total.min(limit + 1);
        if fetch == 0 {
            (Vec::new(), false)
        } else {
            let offset = total - fetch;
            let mut rows = conversation_rows_page(
                db,
                api_key_id,
                conversation_id,
                pagination_limit(fetch)?,
                pagination_offset(offset)?,
            )
            .await?;
            if rows.len() != fetch {
                return Err(ApiError::ResponseConflict(
                    "the conversation changed while listing items".to_owned(),
                ));
            }
            let has_more = fetch > limit;
            rows = rows.into_iter().skip(fetch.saturating_sub(limit)).collect();
            (rows, has_more)
        }
    };
    if page.descending {
        rows.reverse();
    }

    // The row queries above are deliberately bounded, but they are separate
    // SQLite statements. Fence both ordinary mutation and delete/recreate with
    // the parent generation and version captured before the first row query.
    let after = db
        .load_conversation(api_key_id, conversation_id)
        .await
        .map_err(|error| internal(&error))?
        .ok_or(ApiError::ResponseNotFound)?;
    if !same_conversation_revision(&after, &before) {
        return Err(ApiError::ResponseConflict(
            "the conversation changed while listing items".to_owned(),
        ));
    }

    let ids: Vec<String> = rows.iter().map(|row| row.item_id.clone()).collect();
    let data: Vec<Value> = rows
        .iter()
        .map(|row| conversation_item_json(&row.item, &row.item_id))
        .collect();
    Ok(list_json(&data, &ids, has_more))
}

/// Paginates an in-memory fallback when old or incomplete response rows cannot
/// be mapped back to their effective input positions.
fn fallback_page(items: &[Value], page: &PageQuery) -> Result<Value, ApiError> {
    let all_ids = response_item_ids(items);
    let cursor = cursor_index(&all_ids, page.after.as_deref(), |id, after| id == after)?;
    let (indices, has_more) = page_indices(items.len(), cursor, page);
    let data: Vec<Value> = indices
        .iter()
        .map(|&index| response_input_item_json(&items[index], &all_ids[index]))
        .collect();
    let ids: Vec<String> = indices
        .iter()
        .map(|&index| all_ids[index].clone())
        .collect();
    Ok(list_json(&data, &ids, has_more))
}

async fn get_response(
    State(app): State<Arc<App>>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Response {
    let db = app.db.clone();
    manage(&app, &headers, move |caller| async move {
        let state = db
            .load_response(&caller.key.id, &id)
            .await
            .map_err(|error| internal(&error))?
            .ok_or(ApiError::ResponseNotFound)?;
        response_body(&state)
    })
    .await
}

#[allow(clippy::too_many_lines)]
async fn input_items(
    State(app): State<Arc<App>>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Query(query): Query<ListItemsQuery>,
) -> Response {
    let db = app.db.clone();
    manage(&app, &headers, move |caller| async move {
        let page = query.page()?;
        let state = db
            .load_response(&caller.key.id, &id)
            .await
            .map_err(|error| internal(&error))?
            .ok_or(ApiError::ResponseNotFound)?;
        ensure_complete(&state)?;
        let input = state.upstream_input.as_array().ok_or_else(|| {
            ApiError::ResponseConflict("the stored response has invalid input state".to_owned())
        })?;
        let all_ids = response_item_ids(input);
        let cursor = cursor_index(&all_ids, page.after.as_deref(), |item_id, after| {
            item_id == after
        })?;
        let window = page_window(input.len(), cursor, page.limit, page.descending);

        // Response rows contain the input prefix followed by output items. Use
        // the already-loaded input length to read only the requested input
        // window on the normal path; output rows are not fetched there.
        let input_len = i64::try_from(input.len()).map_err(|_| {
            ApiError::ResponseConflict("the stored response has too many input items".to_owned())
        })?;
        let mut rows = if window.count == 0 {
            Vec::new()
        } else {
            match (u32::try_from(window.offset), u32::try_from(window.count)) {
                (Ok(offset), Ok(limit)) => db
                    .list_response_items_page(&caller.key.id, &id, limit, offset)
                    .await
                    .map_err(|error| internal(&error))?,
                _ => Vec::new(),
            }
        };
        let bounded_rows_match = rows.len() == window.count
            && rows.iter().enumerate().all(|(index, row)| {
                i64::try_from(window.offset + index).is_ok_and(|position| row.position == position)
            });
        // Legacy rows can have gaps or missing input rows. Preserve the old
        // compatibility path only for that case: inspect the full row set, but
        // discard output rows before using it. New rows never take this path.
        let mut legacy_read = false;
        if !bounded_rows_match {
            legacy_read = true;
            rows = db
                .list_response_items(&caller.key.id, &id)
                .await
                .map_err(|error| internal(&error))?
                .into_iter()
                .filter(|row| row.position >= 0 && row.position < input_len)
                .collect();
        }

        // A response has no generation column. Comparing the complete state
        // before and after the read rejects ordinary concurrent updates and
        // delete/recreate races when the recreated state differs. Strict
        // fencing of an identical recreation still needs a DB snapshot token.
        let current = db
            .load_response(&caller.key.id, &id)
            .await
            .map_err(|error| internal(&error))?
            .ok_or(ApiError::ResponseNotFound)?;
        if current != state {
            return Err(ApiError::ResponseConflict(
                "the response changed while listing input items".to_owned(),
            ));
        }

        let rows_match = if legacy_read {
            rows.len() == input.len()
                && rows.iter().enumerate().all(|(index, row)| {
                    i64::try_from(index).is_ok_and(|position| row.position == position)
                })
        } else {
            bounded_rows_match
        };
        if !rows_match {
            return fallback_page(input, &page);
        }

        let end = window.offset + window.count;
        let mut data: Vec<Value> = if legacy_read {
            (window.offset..end)
                .map(|index| rows[index].item.clone())
                .collect()
        } else {
            rows.iter().map(|row| row.item.clone()).collect()
        };
        let mut ids: Vec<String> = (window.offset..end)
            .map(|index| all_ids[index].clone())
            .collect();
        if page.descending {
            data.reverse();
            ids.reverse();
        }
        let data: Vec<Value> = data
            .iter()
            .zip(&ids)
            .map(|(item, item_id)| response_input_item_json(item, item_id))
            .collect();
        Ok(list_json(&data, &ids, window.has_more))
    })
    .await
}

async fn cancel_response(
    State(app): State<Arc<App>>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Response {
    let registry = Arc::clone(&app);
    let db = app.db.clone();
    manage(&app, &headers, move |caller| async move {
        let state = db
            .load_response(&caller.key.id, &id)
            .await
            .map_err(|error| internal(&error))?
            .ok_or(ApiError::ResponseNotFound)?;
        if background_response(&state) && state.status == "cancelled" {
            return response_body(&state);
        }
        if !background_response(&state) || !active_response(&state.status) {
            return Err(ApiError::ResponseConflict(
                "only an active background response can be cancelled".to_owned(),
            ));
        }
        if !registry.background_active(&caller.key.id, &id) {
            return Err(ApiError::ResponseConflict(
                "the background response is not running".to_owned(),
            ));
        }

        // Claim the active row first. The task's terminal update uses the same
        // active-only condition, so it cannot overwrite this cancelled state.
        let cancelled = stored_snapshot(&state, "cancelled");
        let responses_days = registry.live.snapshot().config().retention.responses;
        let updated = db
            .update_active_response_for(
                &caller.key.id,
                &id,
                state.parent_response_id.as_deref(),
                state.conversation_id.as_deref(),
                "cancelled",
                Some(cancelled.clone()),
                responses_days,
            )
            .await
            .map_err(|error| internal(&error))?;
        if !updated {
            return Err(ApiError::ResponseConflict(
                "the background response reached a terminal state".to_owned(),
            ));
        }
        registry.cancel_background(&caller.key.id, &id).await;
        Ok(cancelled)
    })
    .await
}

async fn delete_response(
    State(app): State<Arc<App>>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Response {
    let registry = Arc::clone(&app);
    let db = app.db.clone();
    manage(&app, &headers, move |caller| async move {
        let state = db
            .load_response(&caller.key.id, &id)
            .await
            .map_err(|error| internal(&error))?
            .ok_or(ApiError::ResponseNotFound)?;
        let background = background_response(&state);
        if active_response(&state.status) {
            if !background {
                return Err(ApiError::ResponseConflict(
                    "an active foreground response cannot be deleted".to_owned(),
                ));
            }
            // A peer-process task cannot be cancelled locally. If it is still
            // active, refuse deletion rather than leaving upstream work running
            // after its durable state has disappeared.
            if !registry.cancel_background(&caller.key.id, &id).await {
                let current = db
                    .load_response(&caller.key.id, &id)
                    .await
                    .map_err(|error| internal(&error))?;
                if current
                    .as_ref()
                    .is_some_and(|current| active_response(&current.status))
                {
                    return Err(ApiError::ResponseConflict(
                        "the active background response is not running locally".to_owned(),
                    ));
                }
            }
        }
        let current = db
            .load_response(&caller.key.id, &id)
            .await
            .map_err(|error| internal(&error))?
            .ok_or(ApiError::ResponseNotFound)?;
        if active_response(&current.status) {
            // The local task is aborted, but its row may not have run cleanup.
            // Claim it as cancelled before applying the terminal/child guard.
            let cancelled = stored_snapshot(&current, "cancelled");
            let responses_days = registry.live.snapshot().config().retention.responses;
            db.update_active_response_for(
                &caller.key.id,
                &id,
                current.parent_response_id.as_deref(),
                current.conversation_id.as_deref(),
                "cancelled",
                Some(cancelled),
                responses_days,
            )
            .await
            .map_err(|error| internal(&error))?;
        }
        let deleted = db
            .delete_response_if_safe(&caller.key.id, &id)
            .await
            .map_err(|error| internal(&error))?;
        if !deleted {
            let current = db
                .load_response(&caller.key.id, &id)
                .await
                .map_err(|error| internal(&error))?;
            return if current.is_none() {
                Err(ApiError::ResponseNotFound)
            } else {
                Err(ApiError::ResponseConflict(
                    "the response is active, has active children, or is required as conversation history".to_owned(),
                ))
            };
        }
        Ok(json!({"id": id, "object": "response.deleted", "deleted": true}))
    })
    .await
}

async fn create_conversation(
    State(app): State<Arc<App>>,
    headers: HeaderMap,
    body: Body,
) -> Response {
    let db = app.db.clone();
    manage(&app, &headers, move |caller| async move {
        let body = read_body(&caller, body).await?;
        validate_safety_identifier(&body)?;
        let items = conversation_items(&body, false, true)?;
        let mut row = NewConversation::new(caller.key.id.clone(), new_id("conv_"));
        row.metadata = metadata(&body, false)?;
        let initial_items = prepare_conversation_items(&caller.key.id, &row.id, items)?;
        let inserted = if initial_items.is_empty() {
            db.insert_conversation(&row).await
        } else {
            db.insert_conversation_with_items(&row, &initial_items)
                .await
        };
        inserted.map_err(|error| invalid_conversation_items(&error))?;
        let state = db
            .load_conversation(&caller.key.id, &row.id)
            .await
            .map_err(|error| internal(&error))?
            .ok_or(ApiError::ResponseNotFound)?;
        Ok(conversation_json(&state))
    })
    .await
}

async fn list_conversations(
    State(app): State<Arc<App>>,
    headers: HeaderMap,
    Query(query): Query<ListItemsQuery>,
) -> Response {
    let db = app.db.clone();
    manage(&app, &headers, move |caller| async move {
        let page = query.page()?;
        let cursor = match page.after.as_deref() {
            Some(after) => Some(
                db.load_conversation(&caller.key.id, after)
                    .await
                    .map_err(|error| internal(&error))?
                    .ok_or_else(|| {
                        ApiError::BadRequest("the pagination cursor was not found".to_owned())
                    })?,
            ),
            None => None,
        };
        // One more than asked for tells whether there are more.
        let mut rows = db
            .list_conversations(
                &caller.key.id,
                cursor.as_ref().map(|row| (row.created_at, row.id.as_str())),
                !page.descending,
                page.limit + 1,
            )
            .await
            .map_err(|error| internal(&error))?;
        let limit = usize::try_from(page.limit).unwrap_or(usize::MAX);
        let has_more = rows.len() > limit;
        rows.truncate(limit);
        let ids: Vec<String> = rows.iter().map(|row| row.id.clone()).collect();
        let data: Vec<Value> = rows.iter().map(conversation_summary_json).collect();
        Ok(list_json(&data, &ids, has_more))
    })
    .await
}

async fn get_conversation(
    State(app): State<Arc<App>>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Response {
    let db = app.db.clone();
    manage(&app, &headers, move |caller| async move {
        let state = db
            .load_conversation(&caller.key.id, &id)
            .await
            .map_err(|error| internal(&error))?
            .ok_or(ApiError::ResponseNotFound)?;
        Ok(conversation_json(&state))
    })
    .await
}

async fn update_conversation(
    State(app): State<Arc<App>>,
    headers: HeaderMap,
    Path(id): Path<String>,
    body: Body,
) -> Response {
    let db = app.db.clone();
    manage(&app, &headers, move |caller| async move {
        let body = read_body(&caller, body).await?;
        let metadata = metadata(&body, true)?;
        let state = db
            .load_conversation(&caller.key.id, &id)
            .await
            .map_err(|error| internal(&error))?
            .ok_or(ApiError::ResponseNotFound)?;
        let updated = db
            .update_conversation_for(
                &caller.key.id,
                &id,
                metadata,
                state.version,
                state.generation.as_str(),
            )
            .await
            .map_err(|error| internal(&error))?;
        if !updated {
            return Err(ApiError::ResponseConflict(
                "the conversation changed while updating it".to_owned(),
            ));
        }
        let current = db
            .load_conversation(&caller.key.id, &id)
            .await
            .map_err(|error| internal(&error))?
            .ok_or(ApiError::ResponseNotFound)?;
        if !same_conversation_instance(&current, &state) {
            return Err(ApiError::ResponseConflict(
                "the conversation was recreated while updating it".to_owned(),
            ));
        }
        Ok(conversation_json(&current))
    })
    .await
}

async fn delete_conversation(
    State(app): State<Arc<App>>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Response {
    let db = app.db.clone();
    manage(&app, &headers, move |caller| async move {
        let state = db
            .load_conversation(&caller.key.id, &id)
            .await
            .map_err(|error| internal(&error))?
            .ok_or(ApiError::ResponseNotFound)?;
        match db
            .delete_conversation_if_idle_for(
                &caller.key.id,
                &id,
                state.version,
                state.generation.as_str(),
            )
            .await
            .map_err(|error| internal(&error))?
        {
            None => Err(ApiError::ResponseNotFound),
            Some(false) => Err(ApiError::ResponseConflict(
                "the conversation changed or has active responses".to_owned(),
            )),
            Some(true) => Ok(json!({"id": id, "object": "conversation.deleted", "deleted": true})),
        }
    })
    .await
}

async fn list_conversation_items(
    State(app): State<Arc<App>>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Query(query): Query<ListItemsQuery>,
) -> Response {
    let db = app.db.clone();
    manage(&app, &headers, move |caller| async move {
        let page = query.page()?;
        conversation_item_page(&db, &caller.key.id, &id, &page).await
    })
    .await
}

async fn add_conversation_item(
    State(app): State<Arc<App>>,
    headers: HeaderMap,
    Path(id): Path<String>,
    body: Body,
) -> Response {
    let db = app.db.clone();
    manage(&app, &headers, move |caller| async move {
        let body = read_body(&caller, body).await?;
        let state = db
            .load_conversation(&caller.key.id, &id)
            .await
            .map_err(|error| internal(&error))?
            .ok_or(ApiError::ResponseNotFound)?;
        let (singular, values) = conversation_write_items(&body)?;
        let rows = prepare_conversation_items(&caller.key.id, &id, values)?;
        if singular {
            let row = rows
                .first()
                .ok_or_else(|| ApiError::BadRequest("\"item\" is missing".to_owned()))?;
            if !db
                .insert_conversation_item_for(row, state.version, state.generation.as_str())
                .await
                .map_err(|error| internal(&error))?
            {
                return Err(ApiError::ResponseConflict(
                    "the conversation changed while appending an item".to_owned(),
                ));
            }
            return Ok(conversation_item_json(&row.item, &row.item_id));
        }
        if !db
            .append_conversation_items_checked(
                &caller.key.id,
                &id,
                &rows,
                state.version,
                state.generation.as_str(),
            )
            .await
            .map_err(|error| invalid_conversation_items(&error))?
        {
            return Err(ApiError::ResponseConflict(
                "the conversation changed while appending items".to_owned(),
            ));
        }
        Ok(conversation_item_list(&rows))
    })
    .await
}

async fn get_conversation_item(
    State(app): State<Arc<App>>,
    headers: HeaderMap,
    Path((id, item_id)): Path<(String, String)>,
) -> Response {
    let db = app.db.clone();
    manage(&app, &headers, move |caller| async move {
        db.load_conversation(&caller.key.id, &id)
            .await
            .map_err(|error| internal(&error))?
            .ok_or(ApiError::ResponseNotFound)?;
        let items = db
            .list_conversation_items(&caller.key.id, &id)
            .await
            .map_err(|error| internal(&error))?;
        items
            .into_iter()
            .find(|row| conversation_item_matches(&row.item_id, &item_id))
            .map(|row| conversation_item_json(&row.item, &row.item_id))
            .ok_or(ApiError::ResponseNotFound)
    })
    .await
}

async fn delete_conversation_item(
    State(app): State<Arc<App>>,
    headers: HeaderMap,
    Path((id, item_id)): Path<(String, String)>,
) -> Response {
    let db = app.db.clone();
    manage(&app, &headers, move |caller| async move {
        let state = db
            .load_conversation(&caller.key.id, &id)
            .await
            .map_err(|error| internal(&error))?
            .ok_or(ApiError::ResponseNotFound)?;
        let deleted = db
            .delete_conversation_item_for(
                &caller.key.id,
                &id,
                &item_id,
                state.version,
                state.generation.as_str(),
            )
            .await
            .map_err(|error| internal(&error))?;
        if !deleted {
            let current = db
                .load_conversation(&caller.key.id, &id)
                .await
                .map_err(|error| internal(&error))?;
            return match current {
                Some(current)
                    if same_conversation_instance(&current, &state)
                        && current.version == state.version =>
                {
                    let latest = db
                        .load_latest_response(&caller.key.id, &id)
                        .await
                        .map_err(|error| internal(&error))?;
                    if latest
                        .as_ref()
                        .is_some_and(|latest| active_response(&latest.status))
                    {
                        Err(ApiError::ResponseConflict(
                            "the conversation has active responses".to_owned(),
                        ))
                    } else {
                        Err(ApiError::ResponseNotFound)
                    }
                }
                Some(_) => Err(ApiError::ResponseConflict(
                    "the conversation changed while deleting the item".to_owned(),
                )),
                None => Err(ApiError::ResponseNotFound),
            };
        }
        let current = db
            .load_conversation(&caller.key.id, &id)
            .await
            .map_err(|error| internal(&error))?
            .ok_or(ApiError::ResponseNotFound)?;
        if !same_conversation_instance(&current, &state) {
            return Err(ApiError::ResponseConflict(
                "the conversation was recreated while deleting the item".to_owned(),
            ));
        }
        Ok(conversation_json(&current))
    })
    .await
}

#[cfg(test)]
mod management_tests {
    use std::collections::HashSet;

    use serde_json::json;

    use super::{
        ListItemsQuery, conversation_item_json, conversation_write_items, response_body,
        response_input_item_json, response_item_ids, same_conversation_instance,
        same_conversation_revision, stored_snapshot,
    };
    use crate::db::{ConversationState, ResponseState};

    fn state() -> ResponseState {
        ResponseState {
            api_key_id: "key".to_owned(),
            id: "response".to_owned(),
            parent_response_id: None,
            conversation_id: None,
            backend_id: None,
            backend_base_url: None,
            requested_model: "model".to_owned(),
            upstream_model: None,
            original_request: json!({
                "previous_response_id": "old-parent",
                "conversation": "old-conversation"
            }),
            upstream_input: json!([]),
            response: Some(json!({
                "id": "response",
                "status": "completed",
                "metadata": {"keep": true},
                "previous_response_id": "old-parent",
                "conversation": {
                    "id": "old-conversation",
                    "metadata": {"keep": true}
                },
                "conversation_id": "old-conversation",
                "output": []
            })),
            status: "completed".to_owned(),
            created_at: 1_000,
            updated_at: 1_000,
            expires_at: None,
        }
    }

    #[test]
    fn response_bodies_use_current_relationships_without_losing_metadata() {
        let mut state = state();
        let body = response_body(&state).unwrap();
        assert!(body.get("previous_response_id").is_none());
        assert!(body.get("conversation").is_none());
        assert!(body.get("conversation_id").is_none());
        assert_eq!(body["metadata"], json!({"keep": true}));

        state.parent_response_id = Some("parent".to_owned());
        state.conversation_id = Some("conversation".to_owned());
        let body = response_body(&state).unwrap();
        assert_eq!(body["previous_response_id"], "parent");
        assert_eq!(body["conversation"]["id"], "conversation");
        assert_eq!(body["conversation"]["metadata"], json!({"keep": true}));
        assert_eq!(body["conversation_id"], "conversation");
        assert_eq!(body["metadata"], json!({"keep": true}));

        state.parent_response_id = None;
        state.conversation_id = None;
        state.response = None;
        state.status = "failed".to_owned();
        let snapshot = stored_snapshot(&state, "failed");
        assert!(snapshot.get("previous_response_id").is_none());
        assert!(snapshot.get("conversation").is_none());
    }

    #[test]
    fn unsupported_conversation_list_parameters_are_rejected() {
        let query = ListItemsQuery {
            after: None,
            limit: None,
            order: None,
            before: Some("item_1".to_owned()),
            item_type: None,
            include: None,
        };
        assert!(query.page().is_err());
    }

    #[test]
    fn singular_conversation_writes_use_deep_normalization() {
        for item in [
            json!({"type": "function_call"}),
            json!({"type": "future_item"}),
            json!({"id": "manual", "type": "message"}),
            json!({"value": "not an item"}),
        ] {
            let body = json!({"item": item});
            assert!(
                conversation_write_items(body.as_object().unwrap()).is_err(),
                "accepted {body}"
            );
        }

        let body = json!({"item": "hello"});
        let (singular, values) = conversation_write_items(body.as_object().unwrap()).unwrap();
        assert!(singular);
        assert_eq!(values, [json!({"role": "user", "content": "hello"})]);

        let body = json!({"item": {"role": "user", "content": "easy"}});
        let (singular, values) = conversation_write_items(body.as_object().unwrap()).unwrap();
        assert!(singular);
        assert_eq!(values, [json!({"role": "user", "content": "easy"})]);
    }

    #[test]
    fn conversation_item_representation_uses_the_database_id() {
        let item =
            conversation_item_json(&json!({"type": "message", "content": "hello"}), "item_7");
        assert_eq!(item["id"], "item_7");
        assert_eq!(item["type"], "message");
        let explicit = conversation_item_json(&json!({"id": "json-one"}), "item_7");
        assert_eq!(explicit["id"], "json-one");
    }

    #[test]
    fn conversation_instance_matching_uses_generation_and_version() {
        let expected = ConversationState {
            api_key_id: "key".to_owned(),
            id: "conversation".to_owned(),
            metadata: json!({}),
            created_at: 0,
            updated_at: 0,
            expires_at: None,
            version: 7,
            generation: "old-generation".to_owned(),
        };
        let mut current = expected.clone();
        assert!(same_conversation_instance(&current, &expected));
        assert!(same_conversation_revision(&current, &expected));
        current.version += 1;
        assert!(!same_conversation_revision(&current, &expected));
        current.version = expected.version;
        current.generation = "new-generation".to_owned();
        assert_eq!(current.version, expected.version);
        assert!(!same_conversation_instance(&current, &expected));
        assert!(!same_conversation_revision(&current, &expected));
    }

    #[test]
    fn response_cursor_ids_are_unique_nonempty_and_collision_safe() {
        let items = json!([
            {"id": ""},
            {"id": "item_0"},
            {"id": "duplicate"},
            {"id": "duplicate"},
            {"id": 7},
            {}
        ]);
        let items = items.as_array().unwrap();
        let ids = response_item_ids(items);
        assert!(ids.iter().all(|id| !id.is_empty()));
        let unique: HashSet<&str> = ids.iter().map(String::as_str).collect();
        assert_eq!(unique.len(), ids.len());
        assert_eq!(ids[1], "item_0");
        let decorated = response_input_item_json(&json!({"id": "duplicate"}), "item_2");
        assert_eq!(decorated["id"], "item_2");
        let scalar = response_input_item_json(&json!("raw"), "item_3");
        assert_eq!(scalar["id"], "item_3");
        assert_eq!(scalar["role"], "user");
        assert_eq!(scalar["content"], "raw");
    }
}
