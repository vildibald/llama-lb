//! Client API keys.

use std::{collections::HashMap, sync::Arc};

use axum::{
    Json, Router,
    extract::{Path, Query, State},
    http::StatusCode,
    routing::{get, post},
};
use serde_json::{Value, json};

use super::{
    AdminError,
    entities::{Reset, describe},
};
use crate::{db::Patch, keys, state::App};

pub fn routes() -> Router<Arc<App>> {
    Router::new()
        .route("/", get(list).post(create))
        .route("/{id}", axum::routing::patch(update).delete(delete))
        .route("/{id}/reset", post(reset))
}

async fn list(State(app): State<Arc<App>>) -> Result<Json<Value>, AdminError> {
    let stored = app.db.stored_config().await?;
    let rows: HashMap<_, _> = stored.api_keys.iter().map(|row| (&row.id, row)).collect();
    let snapshot = app.live.snapshot();
    let origins = &snapshot.merged.origins;
    let items: Vec<_> = snapshot
        .config()
        .api_keys
        .iter()
        .map(|key| {
            let mut item = describe(key, origins.api_keys.get(&key.id));
            item["user"] = json!(key.user.as_ref().map(|user| &user.username));
            let row = rows.get(&key.id);
            item["key_prefix"] = json!(row.and_then(|row| row.key_prefix.as_ref()));
            item["last_used_at"] = json!(row.and_then(|row| row.last_used_at));
            item
        })
        .collect();
    let deleted = &origins.deleted_api_keys;
    Ok(Json(json!({"items": items, "deleted": deleted})))
}

/// The answer has the only copy of the key.
async fn create(
    State(app): State<Arc<App>>,
    Json(fields): Json<Patch>,
) -> Result<(StatusCode, Json<Value>), AdminError> {
    let (id, key) = keys::create(&app.live, None, fields).await?;
    Ok((StatusCode::CREATED, Json(json!({"id": id, "key": key}))))
}

async fn update(
    State(app): State<Arc<App>>,
    Path(id): Path<String>,
    Json(fields): Json<Patch>,
) -> Result<StatusCode, AdminError> {
    keys::update(&app.live, None, &id, fields).await?;
    Ok(StatusCode::NO_CONTENT)
}

async fn delete(
    State(app): State<Arc<App>>,
    Path(id): Path<String>,
) -> Result<StatusCode, AdminError> {
    keys::delete(&app.live, None, &id).await?;
    Ok(StatusCode::NO_CONTENT)
}

async fn reset(
    State(app): State<Arc<App>>,
    Path(id): Path<String>,
    Query(reset): Query<Reset>,
) -> Result<StatusCode, AdminError> {
    keys::reset(&app.live, &id, reset.field.as_deref()).await?;
    Ok(StatusCode::NO_CONTENT)
}
