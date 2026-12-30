//! Client API keys.

use std::{collections::HashMap, sync::Arc};

use axum::{
    Json,
    extract::{Path, State},
    http::StatusCode,
};

use super::AdminError;
use crate::{
    api::{ApiKey, Created, ListKeysResponse, NewKey},
    db::Patch,
    keys,
    state::App,
};

pub async fn list(State(app): State<Arc<App>>) -> Result<Json<ListKeysResponse>, AdminError> {
    let stored = app.db.stored_config().await?;
    let file_bytes = app.db.file_bytes().await?;
    let rows: HashMap<_, _> = stored.api_keys.iter().map(|row| (&row.id, row)).collect();
    let snapshot = app.live.snapshot();
    let origins = &snapshot.merged.origins;
    let items: Vec<_> = snapshot
        .config()
        .api_keys
        .iter()
        .map(|key| {
            let row = rows.get(&key.id);
            let origin = origins.api_keys.get(&key.id);
            let key = key.clone();
            ApiKey {
                name: key.name,
                key_sha256: key.key_sha256,
                models: key.models,
                openrouter_account: key.openrouter_account,
                openrouter_model: key.openrouter_model,
                openrouter_fallback: key.openrouter_fallback,
                web_search: key.web_search,
                files: key.files,
                code_interpreter: key.code_interpreter,
                max_storage_mb: key.max_storage_mb.map(i64::from),
                file_bytes: file_bytes.get(&key.id).copied().unwrap_or(0),
                mcp_servers: key.mcp_servers,
                allow_model_fallback: key.allow_model_fallback,
                max_slots: key.max_slots.map(i64::from),
                scopes: key.scopes,
                expires_at: key.expires_at,
                enabled: key.enabled,
                key_prefix: row.and_then(|row| row.key_prefix.clone()),
                last_used_at: row.and_then(|row| row.last_used_at),
                origin: origin.cloned().unwrap_or_default(),
                user: key.user.map(|user| user.username.clone()),
                id: key.id,
            }
        })
        .collect();
    let deleted = origins.deleted_api_keys.clone();
    Ok(Json(ListKeysResponse { items, deleted }))
}

/// The answer has the only copy of the key.
pub async fn create(
    State(app): State<Arc<App>>,
    Json(fields): Json<Patch>,
) -> Result<Created<NewKey>, AdminError> {
    let (id, key) = keys::create(&app.live, None, fields).await?;
    Ok(Created(NewKey { id, key }))
}

pub async fn update(
    State(app): State<Arc<App>>,
    Path(id): Path<String>,
    Json(fields): Json<Patch>,
) -> Result<StatusCode, AdminError> {
    keys::update(&app.live, None, &id, fields).await?;
    Ok(StatusCode::NO_CONTENT)
}

pub async fn delete(
    State(app): State<Arc<App>>,
    Path(id): Path<String>,
) -> Result<StatusCode, AdminError> {
    keys::delete(&app.live, None, &id).await?;
    Ok(StatusCode::NO_CONTENT)
}

pub async fn reset(
    State(app): State<Arc<App>>,
    Path(id): Path<String>,
    field: Option<String>,
) -> Result<StatusCode, AdminError> {
    keys::reset(&app.live, &id, field.as_deref()).await?;
    Ok(StatusCode::NO_CONTENT)
}
