//! Global settings and the config as a whole.

use std::sync::Arc;

use axum::{
    Json,
    extract::{Query, State},
    http::StatusCode,
};
use serde_json::{Map, Value, json};

use super::{AdminError, entities::sealed};
use crate::{
    api::ResetSettingsQuery,
    db::{Change, Kind, Override, Patch, Stored},
    live::{ChangeError, Snapshot},
    state::App,
};

const SECTIONS: [&str; 9] = [
    "routing",
    "health",
    "retention",
    "clients",
    "web_search",
    "files",
    "file_search",
    "code_interpreter",
    "openrouter",
];

/// The section with a secret.
const CODE_INTERPRETER: &str = "code_interpreter";

fn section(snapshot: &Snapshot, name: &str) -> Value {
    let config = snapshot.config();
    let mut values = match name {
        "routing" => json!(config.routing),
        "health" => json!(config.health),
        "retention" => json!(config.retention),
        "clients" => json!(config.clients),
        "web_search" => json!(config.web_search),
        "files" => json!(config.files),
        "file_search" => json!(config.file_search),
        CODE_INTERPRETER => json!(config.code_interpreter),
        _ => json!(config.openrouter),
    };
    // Accounts have an API of their own.
    if let Some(values) = values.as_object_mut() {
        values.shift_remove("accounts");
    }
    let key = (Kind::Settings, name.to_owned());
    values["origin"] = json!(snapshot.merged.origins.entities.get(&key));
    values
}

pub fn get(State(app): State<Arc<App>>) -> Json<Value> {
    let snapshot = app.live.snapshot();
    let sections: Map<_, _> = SECTIONS
        .iter()
        .map(|name| ((*name).to_owned(), section(&snapshot, name)))
        .collect();
    Json(sections.into())
}

/// Takes changed fields by section: `{"routing": {"queue_wait_ms": 500}}`.
pub async fn update(
    State(app): State<Arc<App>>,
    Json(sections): Json<Map<String, Value>>,
) -> Result<StatusCode, AdminError> {
    app.live
        .change_with(|_, stored| {
            let mut changes = Vec::new();
            for (name, fields) in sections {
                let mut row = row(stored, &name)?;
                let Value::Object(mut fields) = fields else {
                    return Err(ChangeError::BadRequest(format!("{name} must be an object")));
                };
                if name == "openrouter" && fields.contains_key("accounts") {
                    return Err(ChangeError::BadRequest(
                        "accounts are changed on their own".to_owned(),
                    ));
                }
                if name == CODE_INTERPRETER
                    && let Some(token) = fields.shift_remove("token")
                {
                    row.secret_enc = Some(sealed(
                        &app.live.keys,
                        Kind::Settings,
                        &row,
                        "token",
                        token,
                    )?);
                }
                row.patch.extend(fields);
                changes.push(Change::Put(row));
            }
            Ok(changes)
        })
        .await?;
    Ok(StatusCode::NO_CONTENT)
}

pub async fn reset(
    State(app): State<Arc<App>>,
    Query(reset): Query<ResetSettingsQuery>,
) -> Result<StatusCode, AdminError> {
    app.live
        .change_with(|_, stored| {
            let mut row = row(stored, &reset.section)?;
            match reset.field {
                Some(field) if reset.section == CODE_INTERPRETER && field == "token" => {
                    row.secret_enc = None;
                }
                Some(field) => {
                    row.patch.shift_remove(&field);
                }
                None => {
                    row.patch = Patch::new();
                    row.secret_enc = None;
                }
            }
            Ok(vec![Change::Put(row)])
        })
        .await?;
    Ok(StatusCode::NO_CONTENT)
}

fn row(stored: &Stored, name: &str) -> Result<Override, ChangeError> {
    if !SECTIONS.contains(&name) {
        return Err(ChangeError::NotFound(format!("section {name}")));
    }
    let mut rows = stored.overrides.iter();
    let row = rows.find(|row| row.is(Kind::Settings) && row.id == name);
    Ok(row
        .cloned()
        .unwrap_or_else(|| Override::new(Kind::Settings, name, true)))
}

/// The config in use. Its types mask secrets when they are serialized.
pub fn effective(State(app): State<Arc<App>>) -> Json<Value> {
    Json(json!(app.live.snapshot().config()))
}
