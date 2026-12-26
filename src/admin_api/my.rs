//! What every user may do: work with their own API keys and look at their own usage.

use std::{collections::HashMap, sync::Arc};

use axum::{
    Extension, Json, Router,
    extract::{Path, Query, State},
    http::StatusCode,
    routing::get,
};
use serde_json::{Value, json};

use super::{AdminError, PeriodQuery, session::Session};
use crate::{
    config::User,
    db::{Patch, RequestsOf},
    keys,
    live::Snapshot,
    state::App,
    usage_page,
};

pub fn routes() -> Router<Arc<App>> {
    Router::new()
        .route("/keys", get(list).post(create))
        .route("/keys/{id}", axum::routing::patch(update).delete(delete))
        .route("/usage/models", get(models))
        .route("/usage/performance", get(performance))
}

/// The user with their limits. A user the CLI has just added can be missing for a moment.
fn owner<'a>(snapshot: &'a Snapshot, session: &Session) -> Option<&'a User> {
    let mut users = snapshot.config().users.iter();
    Some(users.find(|user| user.id == session.user.id)?.as_ref())
}

fn may_use(user: Option<&User>, model: &str) -> bool {
    user.is_some_and(|user| user.limits().is_none_or(|limits| limits.allows(model)))
}

/// The user's keys, and what they may choose from for a key.
async fn list(
    State(app): State<Arc<App>>,
    Extension(session): Extension<Session>,
) -> Result<Json<Value>, AdminError> {
    let stored = app.db.stored_config().await?;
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
            json!({
                "id": key.id,
                "name": key.name,
                "models": key.models,
                "max_slots": key.max_slots,
                "allow_model_fallback": key.allow_model_fallback,
                "openrouter_fallback": key.openrouter_fallback,
                "scopes": key.scopes,
                "expires_at": key.expires_at,
                "enabled": key.enabled,
                "key_prefix": row.and_then(|row| row.key_prefix.as_ref()),
                "last_used_at": row.and_then(|row| row.last_used_at),
            })
        })
        .collect();
    let user = owner(&snapshot, &session);
    let models: Vec<_> = snapshot
        .enabled_models()
        .map(|model| &model.name)
        .filter(|model| may_use(user, model))
        .collect();
    let limits = user.and_then(User::limits);
    Ok(Json(json!({
        "items": items,
        "models": models,
        "max_slots": limits.and_then(|limits| limits.max_slots),
        "allow_model_fallback": limits.is_none_or(|limits| limits.allow_model_fallback),
        "openrouter_fallback": limits.is_none_or(|limits| limits.openrouter_fallback),
    })))
}

/// The answer has the only copy of the key.
async fn create(
    State(app): State<Arc<App>>,
    Extension(session): Extension<Session>,
    Json(fields): Json<Patch>,
) -> Result<(StatusCode, Json<Value>), AdminError> {
    let (id, key) = keys::create(&app.live, Some(session.user.id), fields).await?;
    Ok((StatusCode::CREATED, Json(json!({"id": id, "key": key}))))
}

async fn update(
    State(app): State<Arc<App>>,
    Extension(session): Extension<Session>,
    Path(id): Path<String>,
    Json(fields): Json<Patch>,
) -> Result<StatusCode, AdminError> {
    keys::update(&app.live, Some(session.user.id), &id, fields).await?;
    Ok(StatusCode::NO_CONTENT)
}

async fn delete(
    State(app): State<Arc<App>>,
    Extension(session): Extension<Session>,
    Path(id): Path<String>,
) -> Result<StatusCode, AdminError> {
    keys::delete(&app.live, Some(session.user.id), &id).await?;
    Ok(StatusCode::NO_CONTENT)
}

async fn models(
    State(app): State<Arc<App>>,
    Extension(session): Extension<Session>,
) -> Json<Value> {
    let snapshot = app.live.snapshot();
    let user = owner(&snapshot, &session);
    let allows = |model: &str| may_use(user, model);
    Json(usage_page::models_report(
        &snapshot,
        &session.user.username,
        allows,
    ))
}

async fn performance(
    State(app): State<Arc<App>>,
    Extension(session): Extension<Session>,
    Query(period): Query<PeriodQuery>,
) -> Result<Json<Value>, AdminError> {
    let of = RequestsOf::User(session.user.id);
    Ok(Json(
        usage_page::performance_report(&app, of, period).await?,
    ))
}
