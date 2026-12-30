//! What every user may do: work with their own API keys and look at their own usage.

use std::{collections::HashMap, sync::Arc};

use axum::{
    Extension, Json,
    extract::{Path, Query, State},
    http::StatusCode,
};
use serde_json::Value;

use super::{AdminError, PeriodQuery, session::Session};
use crate::{
    api::{Created, ListOwnKeysResponse, NewKey, OwnApiKeyEntry, OwnPerformanceQuery},
    config::User,
    db::{Patch, RequestsOf},
    keys,
    live::Snapshot,
    state::App,
    usage_page,
};

/// The user with their limits. A user the CLI has just added can be missing for a moment.
fn owner<'a>(snapshot: &'a Snapshot, session: &Session) -> Option<&'a User> {
    let mut users = snapshot.config().users.iter();
    Some(users.find(|user| user.id == session.user.id)?.as_ref())
}

fn may_use(user: Option<&User>, model: &str) -> bool {
    user.is_some_and(|user| user.limits().is_none_or(|limits| limits.allows(model)))
}

/// The user's keys, and what they may choose from for a key.
pub async fn list(
    State(app): State<Arc<App>>,
    Extension(session): Extension<Session>,
) -> Result<Json<ListOwnKeysResponse>, AdminError> {
    let stored = app.db.stored_config().await?;
    let file_bytes = app.db.file_bytes().await?;
    let rows: HashMap<_, _> = stored.api_keys.iter().map(|row| (&row.id, row)).collect();
    let snapshot = app.live.snapshot();
    let items: Vec<_> = snapshot
        .config()
        .api_keys
        .iter()
        .filter(|key| {
            key.user
                .as_ref()
                .is_some_and(|user| user.id == session.user.id)
        })
        .map(|key| {
            let row = rows.get(&key.id);
            let key = key.clone();
            OwnApiKeyEntry {
                id: key.id.clone(),
                name: key.name,
                models: key.models,
                max_slots: key.max_slots.map(i64::from),
                allow_model_fallback: key.allow_model_fallback,
                openrouter_fallback: key.openrouter_fallback,
                web_search: key.web_search,
                files: key.files,
                code_interpreter: key.code_interpreter,
                file_bytes: file_bytes.get(&key.id).copied().unwrap_or(0),
                mcp_servers: key.mcp_servers,
                scopes: key.scopes,
                expires_at: key.expires_at,
                enabled: key.enabled,
                key_prefix: row.and_then(|row| row.key_prefix.clone()),
                last_used_at: row.and_then(|row| row.last_used_at),
            }
        })
        .collect();
    let user = owner(&snapshot, &session);
    let models: Vec<_> = snapshot
        .enabled_models()
        .map(|model| model.name.clone())
        .filter(|model| may_use(user, model))
        .collect();
    let limits = user.and_then(User::limits);
    let servers = snapshot.config().mcp_servers.iter();
    let mcp_servers = servers
        .filter(|server| server.enabled)
        .map(|server| server.id.clone())
        .filter(|id| limits.is_none_or(|limits| limits.may_use_mcp(id)))
        .collect();
    Ok(Json(ListOwnKeysResponse {
        items,
        models,
        max_slots: limits.and_then(|limits| limits.max_slots).map(i64::from),
        allow_model_fallback: limits.is_none_or(|limits| limits.allow_model_fallback),
        openrouter_fallback: limits.is_none_or(|limits| limits.openrouter_fallback),
        web_search: limits.is_none_or(|limits| limits.web_search),
        files: limits.is_none_or(|limits| limits.files),
        code_interpreter: limits.is_none_or(|limits| limits.code_interpreter),
        max_storage_mb: limits.map(|limits| {
            let default = snapshot.config().files.max_storage_mb;
            i64::from(limits.max_storage_mb.unwrap_or(default))
        }),
        mcp_servers,
    }))
}

/// The answer has the only copy of the key.
pub async fn create(
    State(app): State<Arc<App>>,
    Extension(session): Extension<Session>,
    Json(fields): Json<Patch>,
) -> Result<Created<NewKey>, AdminError> {
    let (id, key) = keys::create(&app.live, Some(session.user.id), fields).await?;
    Ok(Created(NewKey { id, key }))
}

pub async fn update(
    State(app): State<Arc<App>>,
    Extension(session): Extension<Session>,
    Path(id): Path<String>,
    Json(fields): Json<Patch>,
) -> Result<StatusCode, AdminError> {
    keys::update(&app.live, Some(session.user.id), &id, fields).await?;
    Ok(StatusCode::NO_CONTENT)
}

pub async fn delete(
    State(app): State<Arc<App>>,
    Extension(session): Extension<Session>,
    Path(id): Path<String>,
) -> Result<StatusCode, AdminError> {
    keys::delete(&app.live, Some(session.user.id), &id).await?;
    Ok(StatusCode::NO_CONTENT)
}

pub fn models(State(app): State<Arc<App>>, Extension(session): Extension<Session>) -> Json<Value> {
    let snapshot = app.live.snapshot();
    let user = owner(&snapshot, &session);
    let allows = |model: &str| may_use(user, model);
    Json(usage_page::models_report(
        &snapshot,
        &session.user.username,
        allows,
    ))
}

pub async fn performance(
    State(app): State<Arc<App>>,
    Extension(session): Extension<Session>,
    Query(query): Query<OwnPerformanceQuery>,
) -> Result<Json<Value>, AdminError> {
    let of = RequestsOf::User(session.user.id);
    let period = PeriodQuery::new(query.from, query.to, query.step);
    Ok(Json(
        usage_page::performance_report(&app, of, period).await?,
    ))
}
