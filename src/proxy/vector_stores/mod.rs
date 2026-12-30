//! `/v1/vector_stores`: files that clients put together to search in them.

mod filter;
mod index;
mod search;
mod split;

use std::sync::Arc;

use axum::{
    Json,
    body::Body,
    extract::{Path, Query, State},
    http::HeaderMap,
    response::Response,
};
use serde_json::{Map, Value, json};
use sqlx::types::Json as Stored;

pub use self::{
    filter::Filter,
    index::{Indexer, run},
    search::{Hit, Question, Ranking, search},
};
use super::{
    ListItemsQuery,
    files::{caller, check_permission, find as find_file, respond},
    forward::new_id,
    internal, list_json, metadata, read_body,
    responses_chat::FileSearch,
};
use crate::{
    db::{Counts, NewStoreFile, Store, StoreFile, StoreFilePage, StorePage, now_ms},
    error::ApiError,
    state::{App, Caller},
};

/// What `OpenAI` does if the client does not say.
const CHUNK_TOKENS: u32 = 800;
const OVERLAP_TOKENS: u32 = 400;
/// How many stores an API key may have, as they take space even without files.
const MAX_STORES: i64 = 10_000;
/// How many files can be added at once.
const MAX_BATCH: usize = 2000;
/// How many results a search has if the client does not say, and at most.
const RESULTS: usize = 10;
pub const MAX_RESULTS: usize = 50;
/// How many questions one search may have.
const MAX_QUESTIONS: usize = 10;

fn bad<T>(why: impl Into<String>) -> Result<T, ApiError> {
    Err(ApiError::BadRequest(why.into()))
}

fn missing(what: &str, id: &str) -> ApiError {
    ApiError::Missing(format!("{what} {id:?}"))
}

/// A field that is there and not null.
fn set<'a>(body: &'a Map<String, Value>, name: &str) -> Option<&'a Value> {
    body.get(name).filter(|value| !value.is_null())
}

async fn store(app: &App, caller: &Caller, id: &str) -> Result<Store, ApiError> {
    let store = app.db.store(&caller.key.id, id).await;
    let store = store.map_err(|error| internal(&error))?;
    store.ok_or_else(|| missing("vector store", id))
}

/// Whether the caller has all stores that the `file_search` tools of a request name, or why the
/// gateway cannot search in them. It does not tell whether somebody else has a store.
pub async fn check(
    app: &App,
    caller: &Caller,
    tools: &[&Value],
) -> Result<Result<(), String>, ApiError> {
    if tools.is_empty() {
        return Ok(Ok(()));
    }
    if let Err(error) = check_permission(caller) {
        return Ok(Err(error.message()));
    }
    let ids = tools.iter().flat_map(|tool| store_ids(tool));
    for id in ids {
        match store(app, caller, &id).await {
            Ok(_) => {}
            Err(error @ ApiError::Missing(_)) => return Ok(Err(error.message())),
            Err(error) => return Err(error),
        }
    }
    Ok(Ok(()))
}

/// The stores of a `file_search` tool.
pub fn store_ids(tool: &Value) -> Vec<String> {
    let ids = tool["vector_store_ids"].as_array().into_iter().flatten();
    ids.filter_map(Value::as_str).map(str::to_owned).collect()
}

fn counts_json(counts: &Counts) -> Value {
    json!({
        "in_progress": counts.in_progress, "completed": counts.completed, "failed": counts.failed,
        "cancelled": counts.cancelled,
        "total": counts.in_progress + counts.completed + counts.failed + counts.cancelled,
    })
}

async fn store_json(app: &App, store: &Store) -> Result<Value, ApiError> {
    let counts = app.db.count_store_files(&store.id, None).await;
    let counts = counts.map_err(|error| internal(&error))?;
    let status = if counts.in_progress > 0 {
        "in_progress"
    } else {
        "completed"
    };
    let expires_after = store
        .expires_days
        .map(|days| json!({"anchor": "last_active_at", "days": days}));
    Ok(json!({
        "id": store.id,
        "object": "vector_store",
        "created_at": store.created_at / 1000,
        "name": store.name,
        "description": store.description,
        "usage_bytes": counts.usage_bytes,
        "file_counts": counts_json(&counts),
        "status": status,
        "expires_after": expires_after,
        "expires_at": store.expires_at().map(|time| time / 1000),
        "last_active_at": store.last_active_at / 1000,
        "metadata": store.metadata.0,
    }))
}

fn file_json(file: &StoreFile) -> Value {
    let error = file.error_code.as_ref();
    let error = error.map(|code| json!({"code": code, "message": file.error}));
    json!({
        "id": file.file_id,
        "object": "vector_store.file",
        "created_at": file.created_at / 1000,
        "vector_store_id": file.store_id,
        "status": file.status,
        "last_error": error,
        "usage_bytes": file.usage_bytes,
        "attributes": file.attributes.0,
        "chunking_strategy": {"type": "static", "static": {
            "max_chunk_size_tokens": file.chunk_tokens,
            "chunk_overlap_tokens": file.overlap_tokens,
        }},
    })
}

/// A text of the client, which is empty if it is not there.
fn text(body: &Map<String, Value>, name: &str, most: usize) -> Result<String, ApiError> {
    match set(body, name) {
        None => Ok(String::new()),
        Some(Value::String(text)) if text.chars().count() <= most => Ok(text.clone()),
        Some(_) => bad(format!(
            "{name:?} must be a string of at most {most} characters"
        )),
    }
}

/// The days after the last use when a store expires.
fn lifetime(body: &Map<String, Value>) -> Result<Option<i64>, ApiError> {
    let Some(after) = set(body, "expires_after") else {
        return Ok(None);
    };
    if after["anchor"] != "last_active_at" {
        return bad("\"expires_after.anchor\" must be \"last_active_at\"");
    }
    let days = after["days"].as_i64();
    let days = days.filter(|days| (1..=365).contains(days));
    if days.is_none() {
        return bad("\"expires_after.days\" must be an integer from 1 to 365");
    }
    Ok(days)
}

/// The tokens of a chunk, and how many of them the next one repeats.
fn chunking(strategy: Option<&Value>) -> Result<(u32, u32), ApiError> {
    let default = (CHUNK_TOKENS, OVERLAP_TOKENS);
    let Some(strategy) = strategy else {
        return Ok(default);
    };
    match strategy["type"].as_str() {
        Some("auto") => return Ok(default),
        Some("static") => {}
        _ => return bad("\"chunking_strategy.type\" must be \"auto\" or \"static\""),
    }
    let number = |name: &str| {
        let number = strategy["static"][name].as_u64();
        number.and_then(|number| u32::try_from(number).ok())
    };
    let (Some(chunk), Some(overlap)) = (
        number("max_chunk_size_tokens").filter(|size| (100..=4096).contains(size)),
        number("chunk_overlap_tokens"),
    ) else {
        return bad(
            "\"chunking_strategy.static\" needs \"max_chunk_size_tokens\" from 100 to 4096, and \"chunk_overlap_tokens\"",
        );
    };
    if overlap > chunk / 2 {
        return bad("\"chunk_overlap_tokens\" must be at most half of \"max_chunk_size_tokens\"");
    }
    Ok((chunk, overlap))
}

fn attributes(attributes: Option<&Value>) -> Result<Value, ApiError> {
    let Some(attributes) = attributes else {
        return Ok(json!({}));
    };
    let is_right = attributes.as_object().is_some_and(|attributes| {
        attributes.len() <= 16
            && attributes.iter().all(|(name, value)| {
                let length = value.as_str().map_or(0, |text| text.chars().count());
                name.chars().count() <= 64 && filter::is_value(value) && length <= 512
            })
    });
    if is_right {
        return Ok(attributes.clone());
    }
    bad(
        "\"attributes\" must be an object with at most 16 strings, numbers or booleans; names have at most 64 characters and strings 512",
    )
}

/// The file with an id, as `like` says except for what the entry says itself.
async fn new_file(
    app: &App,
    caller: &Caller,
    id: Option<&Value>,
    entry: &Map<String, Value>,
    like: &Map<String, Value>,
) -> Result<NewStoreFile, ApiError> {
    let Some(id) = id.and_then(Value::as_str) else {
        return bad("\"file_id\" must be the id of a file");
    };
    if find_file(app, caller, id).await?.is_none() {
        return Err(ApiError::FileNotFound(id.to_owned()));
    }
    let either = |name| set(entry, name).or_else(|| set(like, name));
    let (chunk_tokens, overlap_tokens) = chunking(either("chunking_strategy"))?;
    Ok(NewStoreFile {
        file_id: id.to_owned(),
        attributes: attributes(either("attributes"))?,
        chunk_tokens,
        overlap_tokens,
    })
}

/// The files with the ids in `file_ids`, or those in `files` with their own settings.
async fn new_files(
    app: &App,
    caller: &Caller,
    body: &Map<String, Value>,
) -> Result<Vec<NewStoreFile>, ApiError> {
    let array = |name| match set(body, name) {
        None => Ok(&[][..]),
        Some(Value::Array(values)) => Ok(&values[..]),
        Some(_) => bad(format!("{name:?} must be an array")),
    };
    let (ids, entries) = (array("file_ids")?, array("files")?);
    if !ids.is_empty() && !entries.is_empty() {
        return bad("only one of \"file_ids\" and \"files\" can be used");
    }
    if ids.len().max(entries.len()) > MAX_BATCH {
        return bad(format!("at most {MAX_BATCH} files can be added at once"));
    }
    let mut files = Vec::new();
    let nothing = Map::new();
    for id in ids {
        files.push(new_file(app, caller, Some(id), &nothing, body).await?);
    }
    for entry in entries {
        let entry = entry.as_object().unwrap_or(&nothing);
        files.push(new_file(app, caller, entry.get("file_id"), entry, body).await?);
    }
    Ok(files)
}

pub async fn create(app: State<Arc<App>>, headers: HeaderMap, body: Body) -> Response {
    let create = async {
        let caller = caller(&app, &headers)?;
        let body = read_body(&caller, body).await?;
        let count = app.db.count_stores(&caller.key.id).await;
        if count.map_err(|error| internal(&error))? >= MAX_STORES {
            return bad("there are too many vector stores; delete others first");
        }
        let created_at = now_ms();
        let store = Store {
            id: new_id("vs_"),
            api_key_id: caller.key.id.clone(),
            name: text(&body, "name", 256)?,
            description: Some(text(&body, "description", 512)?).filter(|text| !text.is_empty()),
            metadata: Stored(metadata(&body, false)?),
            created_at,
            last_active_at: created_at,
            expires_days: lifetime(&body)?,
        };
        let files = new_files(&app, &caller, &body).await?;
        let added = app.db.add_store(&store, &files).await;
        added.map_err(|error| internal(&error))?;
        app.indexer.wake();
        store_json(&app, &store).await.map(Json)
    };
    respond(create.await)
}

pub async fn list(
    app: State<Arc<App>>,
    headers: HeaderMap,
    Query(query): Query<ListItemsQuery>,
) -> Response {
    let list = async {
        let caller = caller(&app, &headers)?;
        let page = query.page()?;
        if let Some(after) = &page.after {
            store(&app, &caller, after).await.map_err(unknown_cursor)?;
        }
        let wanted = StorePage {
            after: page.after.as_deref(),
            // One more than asked for tells whether there are more.
            limit: page.limit + 1,
            oldest_first: !page.descending,
        };
        let stores = app.db.stores(&caller.key.id, wanted).await;
        let mut stores = stores.map_err(|error| internal(&error))?;
        let has_more = stores.len() > page.limit as usize;
        stores.truncate(page.limit as usize);
        let mut data = Vec::new();
        for store in &stores {
            data.push(store_json(&app, store).await?);
        }
        let ids: Vec<_> = stores.into_iter().map(|store| store.id).collect();
        Ok(Json(list_json(&data, &ids, has_more)))
    };
    respond(list.await)
}

fn unknown_cursor(error: ApiError) -> ApiError {
    match error {
        ApiError::Missing(_) => {
            ApiError::BadRequest("the pagination cursor was not found".to_owned())
        }
        error => error,
    }
}

pub async fn get(app: State<Arc<App>>, headers: HeaderMap, Path(id): Path<String>) -> Response {
    let get = async {
        let caller = caller(&app, &headers)?;
        let store = store(&app, &caller, &id).await?;
        store_json(&app, &store).await.map(Json)
    };
    respond(get.await)
}

pub async fn update(
    app: State<Arc<App>>,
    headers: HeaderMap,
    Path(id): Path<String>,
    body: Body,
) -> Response {
    let update = async {
        let caller = caller(&app, &headers)?;
        let body = read_body(&caller, body).await?;
        let mut store = store(&app, &caller, &id).await?;
        // Fields that are not there stay as they are, and null empties them.
        if body.contains_key("name") {
            store.name = text(&body, "name", 256)?;
        }
        if body.contains_key("description") {
            let description = text(&body, "description", 512)?;
            store.description = Some(description).filter(|text| !text.is_empty());
        }
        if body.contains_key("metadata") {
            store.metadata = Stored(metadata(&body, false)?);
        }
        if body.contains_key("expires_after") {
            store.expires_days = lifetime(&body)?;
        }
        store.last_active_at = now_ms();
        let updated = app.db.update_store(&store).await;
        updated.map_err(|error| internal(&error))?;
        store_json(&app, &store).await.map(Json)
    };
    respond(update.await)
}

pub async fn delete(app: State<Arc<App>>, headers: HeaderMap, Path(id): Path<String>) -> Response {
    let delete = async {
        let caller = caller(&app, &headers)?;
        store(&app, &caller, &id).await?;
        let deleted = app.db.delete_store(&id).await;
        deleted.map_err(|error| internal(&error))?;
        Ok(Json(
            json!({"id": id, "object": "vector_store.deleted", "deleted": true}),
        ))
    };
    respond(delete.await)
}

/// The questions of a search.
fn questions(query: Option<&Value>) -> Option<Vec<String>> {
    let texts = match query? {
        Value::String(text) => vec![text.clone()],
        Value::Array(texts) => {
            let texts = texts.iter().map(|text| text.as_str().map(str::to_owned));
            texts.collect::<Option<_>>()?
        }
        _ => return None,
    };
    let is_right = (1..=MAX_QUESTIONS).contains(&texts.len())
        && texts.iter().all(|text| !text.trim().is_empty());
    is_right.then_some(texts)
}

/// How many results a client wants, if it says so.
///
/// # Errors
///
/// If there cannot be so many.
pub fn wanted_results(value: &Value) -> Result<Option<usize>, String> {
    if value.is_null() {
        return Ok(None);
    }
    let number = value.as_u64().and_then(|n| usize::try_from(n).ok());
    let number = number.filter(|number| (1..=MAX_RESULTS).contains(number));
    number
        .map(Some)
        .ok_or_else(|| format!("`max_num_results` must be an integer from 1 to {MAX_RESULTS}"))
}

pub async fn find(
    app: State<Arc<App>>,
    headers: HeaderMap,
    Path(id): Path<String>,
    body: Body,
) -> Response {
    let find = async {
        let caller = caller(&app, &headers)?;
        let body = read_body(&caller, body).await?;
        store(&app, &caller, &id).await?;
        let Some(texts) = questions(body.get("query")) else {
            return bad(format!(
                "\"query\" must be a string, or an array of 1 to {MAX_QUESTIONS} strings"
            ));
        };
        let option = |name: &str| body.get(name).unwrap_or(&Value::Null);
        let filter = Filter::read(option("filters")).map_err(ApiError::BadRequest)?;
        let ranking = Ranking::read(option("ranking_options")).map_err(ApiError::BadRequest)?;
        let max_results = wanted_results(option("max_num_results"));
        let question = Question {
            stores: std::slice::from_ref(&id),
            texts: &texts,
            filter: filter.as_ref(),
            ranking,
            max_results: max_results
                .map_err(ApiError::BadRequest)?
                .unwrap_or(RESULTS),
        };
        let hits = search(&app, &caller, &question).await;
        let hits = hits.map_err(|error| internal(&error))?.into_iter();
        let data = hits.map(|hit| {
            json!({
                "file_id": hit.file_id, "filename": hit.name, "score": hit.score,
                "attributes": hit.attributes, "content": [{"type": "text", "text": hit.text}],
            })
        });
        Ok(Json(json!({
            "object": "vector_store.search_results.page", "search_query": texts,
            "data": data.collect::<Vec<_>>(), "has_more": false, "next_page": null,
        })))
    };
    respond(find.await)
}

async fn store_file(app: &App, store_id: &str, id: &str) -> Result<StoreFile, ApiError> {
    let file = app.db.store_file(store_id, id).await;
    let file = file.map_err(|error| internal(&error))?;
    file.ok_or_else(|| missing("file in the vector store with the id", id))
}

pub async fn add_file(
    app: State<Arc<App>>,
    headers: HeaderMap,
    Path(id): Path<String>,
    body: Body,
) -> Response {
    let add = async {
        let caller = caller(&app, &headers)?;
        let body = read_body(&caller, body).await?;
        store(&app, &caller, &id).await?;
        let file = new_file(&app, &caller, body.get("file_id"), &body, &body).await?;
        let added = app
            .db
            .add_store_files(&id, None, std::slice::from_ref(&file));
        added.await.map_err(|error| internal(&error))?;
        touch(&app, &id).await?;
        app.indexer.wake();
        let file = store_file(&app, &id, &file.file_id).await?;
        Ok(Json(file_json(&file)))
    };
    respond(add.await)
}

async fn touch(app: &App, id: &str) -> Result<(), ApiError> {
    let touched = app.db.touch_stores(&[id.to_owned()]).await;
    touched.map_err(|error| internal(&error))
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FilesQuery {
    after: Option<String>,
    limit: Option<String>,
    order: Option<String>,
    filter: Option<String>,
}

async fn files_page(
    app: &App,
    caller: &Caller,
    store_id: &str,
    batch: Option<&str>,
    query: FilesQuery,
) -> Result<Json<Value>, ApiError> {
    store(app, caller, store_id).await?;
    if let Some(batch) = batch {
        batch_created_at(app, store_id, batch).await?;
    }
    let statuses = ["in_progress", "completed", "failed", "cancelled"];
    let status = query.filter;
    if status
        .as_ref()
        .is_some_and(|status| !statuses.contains(&status.as_str()))
    {
        return bad(format!("\"filter\" must be one of {}", statuses.join(", ")));
    }
    let page = ListItemsQuery {
        after: query.after,
        limit: query.limit,
        order: query.order,
        ..ListItemsQuery::default()
    };
    let page = page.page()?;
    let after = match &page.after {
        Some(after) => {
            let file = store_file(app, store_id, after).await;
            Some(file.map_err(unknown_cursor)?.id)
        }
        None => None,
    };
    let wanted = StoreFilePage {
        after,
        limit: page.limit + 1,
        oldest_first: !page.descending,
        status: status.as_deref(),
        batch,
    };
    let files = app.db.store_files(store_id, wanted).await;
    let mut files = files.map_err(|error| internal(&error))?;
    let has_more = files.len() > page.limit as usize;
    files.truncate(page.limit as usize);
    let data: Vec<_> = files.iter().map(file_json).collect();
    let ids: Vec<_> = files.into_iter().map(|file| file.file_id).collect();
    Ok(Json(list_json(&data, &ids, has_more)))
}

pub async fn list_files(
    app: State<Arc<App>>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Query(query): Query<FilesQuery>,
) -> Response {
    let list = async {
        let caller = caller(&app, &headers)?;
        files_page(&app, &caller, &id, None, query).await
    };
    respond(list.await)
}

pub async fn get_file(
    app: State<Arc<App>>,
    headers: HeaderMap,
    Path((id, file_id)): Path<(String, String)>,
) -> Response {
    let get = async {
        let caller = caller(&app, &headers)?;
        store(&app, &caller, &id).await?;
        let file = store_file(&app, &id, &file_id).await?;
        Ok(Json(file_json(&file)))
    };
    respond(get.await)
}

pub async fn update_file(
    app: State<Arc<App>>,
    headers: HeaderMap,
    Path((id, file_id)): Path<(String, String)>,
    body: Body,
) -> Response {
    let update = async {
        let caller = caller(&app, &headers)?;
        let body = read_body(&caller, body).await?;
        store(&app, &caller, &id).await?;
        let mut file = store_file(&app, &id, &file_id).await?;
        if !body.contains_key("attributes") {
            return bad("\"attributes\" is missing");
        }
        file.attributes = Stored(attributes(set(&body, "attributes"))?);
        let updated = app.db.set_attributes(file.id, &file.attributes).await;
        updated.map_err(|error| internal(&error))?;
        Ok(Json(file_json(&file)))
    };
    respond(update.await)
}

pub async fn remove_file(
    app: State<Arc<App>>,
    headers: HeaderMap,
    Path((id, file_id)): Path<(String, String)>,
) -> Response {
    let remove = async {
        let caller = caller(&app, &headers)?;
        store(&app, &caller, &id).await?;
        let file = store_file(&app, &id, &file_id).await?;
        let removed = app.db.remove_store_file(file.id).await;
        removed.map_err(|error| internal(&error))?;
        Ok(Json(
            json!({"id": file_id, "object": "vector_store.file.deleted", "deleted": true}),
        ))
    };
    respond(remove.await)
}

pub async fn file_content(
    app: State<Arc<App>>,
    headers: HeaderMap,
    Path((id, file_id)): Path<(String, String)>,
) -> Response {
    let content = async {
        let caller = caller(&app, &headers)?;
        store(&app, &caller, &id).await?;
        let file = store_file(&app, &id, &file_id).await?;
        let texts = app.db.store_file_texts(file.id).await;
        let texts = texts.map_err(|error| internal(&error))?.into_iter();
        let data = texts.map(|text| json!({"type": "text", "text": text}));
        Ok(Json(json!({
            "object": "vector_store.file_content.page", "data": data.collect::<Vec<_>>(),
            "has_more": false, "next_page": null,
        })))
    };
    respond(content.await)
}

async fn batch_created_at(app: &App, store_id: &str, id: &str) -> Result<i64, ApiError> {
    let created_at = app.db.file_batch(store_id, id).await;
    let created_at = created_at.map_err(|error| internal(&error))?;
    created_at.ok_or_else(|| missing("file batch", id))
}

async fn batch_json(app: &App, store_id: &str, id: &str) -> Result<Json<Value>, ApiError> {
    let created_at = batch_created_at(app, store_id, id).await?;
    let counts = app.db.count_store_files(store_id, Some(id)).await;
    let counts = counts.map_err(|error| internal(&error))?;
    let status = if counts.in_progress > 0 {
        "in_progress"
    } else if counts.cancelled > 0 {
        "cancelled"
    } else {
        "completed"
    };
    Ok(Json(json!({
        "id": id,
        "object": "vector_store.files_batch",
        "created_at": created_at / 1000,
        "vector_store_id": store_id,
        "status": status,
        "file_counts": counts_json(&counts),
    })))
}

pub async fn create_batch(
    app: State<Arc<App>>,
    headers: HeaderMap,
    Path(id): Path<String>,
    body: Body,
) -> Response {
    let create = async {
        let caller = caller(&app, &headers)?;
        let body = read_body(&caller, body).await?;
        store(&app, &caller, &id).await?;
        let files = new_files(&app, &caller, &body).await?;
        if files.is_empty() {
            return bad("\"file_ids\" or \"files\" must have at least one file");
        }
        let batch = new_id("vsfb_");
        let added = app.db.add_store_files(&id, Some(&batch), &files).await;
        added.map_err(|error| internal(&error))?;
        touch(&app, &id).await?;
        app.indexer.wake();
        batch_json(&app, &id, &batch).await
    };
    respond(create.await)
}

pub async fn get_batch(
    app: State<Arc<App>>,
    headers: HeaderMap,
    Path((id, batch)): Path<(String, String)>,
) -> Response {
    let get = async {
        let caller = caller(&app, &headers)?;
        store(&app, &caller, &id).await?;
        batch_json(&app, &id, &batch).await
    };
    respond(get.await)
}

pub async fn cancel_batch(
    app: State<Arc<App>>,
    headers: HeaderMap,
    Path((id, batch)): Path<(String, String)>,
) -> Response {
    let cancel = async {
        let caller = caller(&app, &headers)?;
        store(&app, &caller, &id).await?;
        batch_created_at(&app, &id, &batch).await?;
        let cancelled = app.db.cancel_file_batch(&batch).await;
        cancelled.map_err(|error| internal(&error))?;
        batch_json(&app, &id, &batch).await
    };
    respond(cancel.await)
}

pub async fn list_batch_files(
    app: State<Arc<App>>,
    headers: HeaderMap,
    Path((id, batch)): Path<(String, String)>,
    Query(query): Query<FilesQuery>,
) -> Response {
    let list = async {
        let caller = caller(&app, &headers)?;
        files_page(&app, &caller, &id, Some(&batch), query).await
    };
    respond(list.await)
}

/// Searches for a model, and returns the results as they are in a `file_search_call`, or nothing if
/// the search failed.
pub async fn search_for_model(
    app: &Arc<App>,
    caller: &Caller,
    query: &str,
    options: &FileSearch,
) -> Option<Vec<Value>> {
    if query.trim().is_empty() {
        return None;
    }
    let default = caller.snapshot.config().file_search.max_results as usize;
    let question = Question {
        stores: &options.stores,
        texts: &[query.to_owned()],
        filter: options.filter.as_ref(),
        ranking: options.ranking,
        max_results: options.max_results.unwrap_or(default),
    };
    match search(app, caller, &question).await {
        Ok(hits) => {
            let result = |hit: Hit| {
                json!({
                    "file_id": hit.file_id, "filename": hit.name, "score": hit.score,
                    "attributes": hit.attributes, "text": hit.text,
                })
            };
            Some(hits.into_iter().map(result).collect())
        }
        Err(error) => {
            tracing::error!("file search failed: {error:#}");
            None
        }
    }
}
