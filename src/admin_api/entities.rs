//! Backends, models and OpenRouter accounts. They differ only in their fields.

use std::sync::Arc;

use axum::{
    Json, Router,
    extract::{Path, Query, State},
    http::StatusCode,
    routing::{get, post},
};
use serde::Deserialize;
use serde_json::{Value, json};

use super::AdminError;
use crate::{
    config::{Entity, Origin, Secret, secret_owner},
    crypto::Keys,
    db::{Change, Kind, Override, Patch, Stored},
    live::{ChangeError, Snapshot},
    state::App,
};

pub fn routes<T: Entity + Send + 'static>() -> Router<Arc<App>> {
    Router::new()
        .route("/", get(list::<T>).post(create::<T>))
        .route(
            "/{id}",
            axum::routing::patch(update::<T>).delete(delete::<T>),
        )
        .route("/{id}/reset", post(reset::<T>))
}

/// Which override to drop; all of them when no field is given.
#[derive(Deserialize)]
pub struct Reset {
    pub field: Option<String>,
}

/// An item with its fields and, in `origin`, where their values come from.
pub fn describe(item: &impl serde::Serialize, origin: Option<&Origin>) -> Value {
    let mut value = json!(item);
    value["origin"] = json!(origin);
    value
}

async fn list<T: Entity>(State(app): State<Arc<App>>) -> Json<Value> {
    let snapshot = app.live.snapshot();
    let origins = &snapshot.merged.origins;
    let items: Vec<_> = T::all(snapshot.config())
        .iter()
        .map(|item| {
            let key = (T::KIND, item.id().to_owned());
            describe(
                &item.described(snapshot.config()),
                origins.entities.get(&key),
            )
        })
        .collect();
    let deleted: Vec<_> = origins
        .deleted
        .iter()
        .filter(|(kind, _)| *kind == T::KIND)
        .map(|(_, id)| id)
        .collect();
    Json(json!({"items": items, "deleted": deleted}))
}

async fn create<T: Entity>(
    State(app): State<Arc<App>>,
    Json(mut fields): Json<Patch>,
) -> Result<(StatusCode, Json<Value>), AdminError> {
    let id = match fields.shift_remove(T::ID_FIELD) {
        Some(Value::String(id)) if !id.trim().is_empty() => id.trim().to_owned(),
        _ => {
            return Err(AdminError::bad_request(format!(
                "{} is missing",
                T::ID_FIELD
            )));
        }
    };
    let keys = &app.live.keys;
    app.live
        .change_with(|snapshot, _| {
            if exists::<T>(snapshot, &id) || is_deleted::<T>(snapshot, &id) {
                return Err(ChangeError::Exists(id.clone()));
            }
            let mut row = Override::new(T::KIND, &id, false);
            set(&mut row, T::KIND, keys, fields)?;
            Ok(vec![Change::Put(row)])
        })
        .await?;
    Ok((StatusCode::CREATED, Json(json!({"id": id}))))
}

async fn update<T: Entity>(
    State(app): State<Arc<App>>,
    Path(id): Path<String>,
    Json(fields): Json<Patch>,
) -> Result<StatusCode, AdminError> {
    if fields.contains_key(T::ID_FIELD) {
        return Err(AdminError::bad_request(format!(
            "{} cannot be changed",
            T::ID_FIELD
        )));
    }
    let keys = &app.live.keys;
    app.live
        .change_with(|snapshot, stored| {
            let mut row = row::<T>(snapshot, stored, &id)?;
            set(&mut row, T::KIND, keys, fields)?;
            Ok(vec![Change::Put(row)])
        })
        .await?;
    Ok(StatusCode::NO_CONTENT)
}

async fn delete<T: Entity>(
    State(app): State<Arc<App>>,
    Path(id): Path<String>,
) -> Result<StatusCode, AdminError> {
    app.live
        .change_with(|snapshot, stored| {
            let row = row::<T>(snapshot, stored, &id)?;
            Ok(vec![if row.is_new_entity() {
                Change::Reset(T::KIND, id.clone())
            } else {
                // Only a note can keep an entry of the YAML file away.
                Change::Put(Override {
                    deleted: true,
                    ..Override::new(T::KIND, &id, true)
                })
            }])
        })
        .await?;
    Ok(StatusCode::NO_CONTENT)
}

async fn reset<T: Entity>(
    State(app): State<Arc<App>>,
    Path(id): Path<String>,
    Query(reset): Query<Reset>,
) -> Result<StatusCode, AdminError> {
    app.live
        .change_with(|snapshot, stored| {
            if !exists::<T>(snapshot, &id) && !is_deleted::<T>(snapshot, &id) {
                return Err(ChangeError::NotFound(id.clone()));
            }
            let mut row = stored_row::<T>(stored, &id)
                .cloned()
                .unwrap_or_else(|| Override::new(T::KIND, &id, true));
            if row.is_new_entity() {
                return Err(ChangeError::BadRequest(format!(
                    "{id} is not in the YAML file"
                )));
            }
            let Some(field) = reset.field else {
                return Ok(vec![Change::Reset(T::KIND, id.clone())]);
            };
            if field == "api_key" {
                row.secret_enc = None;
            } else {
                row.patch.shift_remove(&field);
            }
            Ok(vec![Change::Put(row)])
        })
        .await?;
    Ok(StatusCode::NO_CONTENT)
}

fn exists<T: Entity>(snapshot: &Snapshot, id: &str) -> bool {
    T::all(snapshot.config()).iter().any(|item| item.id() == id)
}

fn is_deleted<T: Entity>(snapshot: &Snapshot, id: &str) -> bool {
    let mut deleted = snapshot.merged.origins.deleted.iter();
    deleted.any(|(kind, deleted)| *kind == T::KIND && deleted == id)
}

fn stored_row<'a, T: Entity>(stored: &'a Stored, id: &str) -> Option<&'a Override> {
    let mut rows = stored.overrides.iter();
    rows.find(|row| row.is(T::KIND) && row.id == id)
}

/// The stored row of an existing item, or an empty one if it is only in the YAML file so far.
fn row<T: Entity>(snapshot: &Snapshot, stored: &Stored, id: &str) -> Result<Override, ChangeError> {
    if !exists::<T>(snapshot, id) {
        return Err(ChangeError::NotFound(id.to_owned()));
    }
    let row = stored_row::<T>(stored, id).cloned();
    Ok(row.unwrap_or_else(|| Override::new(T::KIND, id, true)))
}

/// Changes the given fields. A secret is encrypted and kept apart from the other fields.
fn set(row: &mut Override, kind: Kind, keys: &Keys, mut fields: Patch) -> Result<(), ChangeError> {
    if kind != Kind::Model
        && let Some(secret) = fields.shift_remove("api_key")
    {
        let secret = match secret {
            Value::String(secret) => secret,
            // An empty secret means that there is none, also when the YAML file has one.
            Value::Null => String::new(),
            _ => return Err(ChangeError::BadRequest("api_key must be text".to_owned())),
        };
        let owner = secret_owner(kind, &row.id);
        row.secret_enc = Some(keys.encrypt(&owner, &Secret::new(secret.trim()))?);
    }
    row.patch.extend(fields);
    Ok(())
}
