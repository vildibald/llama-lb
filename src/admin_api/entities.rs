//! Backends, models, OpenRouter accounts and MCP servers. They differ only in their fields.

use std::sync::Arc;

use axum::{
    Json,
    extract::{Path, State},
    http::StatusCode,
};
use serde_json::Value;

use super::AdminError;
use crate::{
    api::{self, Created, NewEntry},
    config::{
        Backend, Config, Entity, McpServer, Model, OpenRouterAccount, Origin, Secret, secret_owner,
    },
    crypto::Keys,
    db::{Change, Kind, Override, Patch, Stored},
    live::{ChangeError, Snapshot},
    state::App,
};

/// How an entity looks in the admin API.
pub trait Shown: Entity {
    type View;

    /// `origin` tells where the values come from.
    fn view(&self, config: &Config, origin: Origin) -> Self::View;
}

impl Shown for Model {
    type View = api::Model;

    fn view(&self, _: &Config, origin: Origin) -> api::Model {
        let model = self.clone();
        api::Model {
            name: model.name,
            display_name: model.display_name,
            aliases: model.aliases,
            fallback_order: model.fallback_order,
            input: model.input.into_iter().collect(),
            output: model.output.into_iter().collect(),
            enabled: model.enabled,
            origin,
            context_window: model.context_window.map(i64::from),
            max_output_tokens: model.max_output_tokens.map(i64::from),
            reasoning_efforts: model.reasoning_efforts,
            default_reasoning_effort: model.default_reasoning_effort,
        }
    }
}

impl Shown for Backend {
    type View = api::Backend;

    /// With the formats and tags that apply, so that nobody has to know the defaults.
    fn view(&self, config: &Config, origin: Origin) -> api::Backend {
        api::Backend {
            id: self.id.clone(),
            display_name: self.display_name.clone(),
            model: self.model.clone(),
            base_url: self.base_url.clone(),
            upstream_model: self.upstream_model.clone(),
            slots: self.slots.into(),
            enabled: self.enabled,
            api: self.formats().collect(),
            input: config.inputs(self).into_iter().collect(),
            output: config.outputs(self).into_iter().collect(),
            engine: self.engine,
            api_key: self.api_key.as_ref().map(Secret::masked),
            health_path: self.health_path.clone(),
            workflows: self.workflows.clone(),
            origin,
        }
    }
}

impl Shown for OpenRouterAccount {
    type View = api::OpenRouterAccount;

    fn view(&self, _: &Config, origin: Origin) -> api::OpenRouterAccount {
        api::OpenRouterAccount {
            id: self.id.clone(),
            api_key: self.api_key.as_ref().map(Secret::masked),
            default_model: self.default_model.clone(),
            origin,
        }
    }
}

impl Shown for McpServer {
    type View = api::McpServer;

    fn view(&self, _: &Config, origin: Origin) -> api::McpServer {
        let server = self.clone();
        api::McpServer {
            id: server.id,
            url: server.url,
            api_key: self.api_key.as_ref().map(Secret::masked),
            allowed_tools: server.allowed_tools,
            timeout_secs: i64::try_from(server.timeout_secs).unwrap_or(i64::MAX),
            enabled: server.enabled,
            origin,
        }
    }
}

/// All items, and the ids of those that were deleted.
pub fn list<T: Shown>(app: &App) -> (Vec<T::View>, Vec<String>) {
    let snapshot = app.live.snapshot();
    let origins = &snapshot.merged.origins;
    let items = T::all(snapshot.config())
        .iter()
        .map(|item| {
            let origin = origins.entities.get(&(T::KIND, item.id().to_owned()));
            item.view(snapshot.config(), origin.cloned().unwrap_or_default())
        })
        .collect();
    let deleted = origins
        .deleted
        .iter()
        .filter(|(kind, _)| *kind == T::KIND)
        .map(|(_, id)| id.clone())
        .collect();
    (items, deleted)
}

pub async fn create<T: Entity>(
    State(app): State<Arc<App>>,
    Json(mut fields): Json<Patch>,
) -> Result<Created<NewEntry>, AdminError> {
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
    Ok(Created(NewEntry { id }))
}

pub async fn update<T: Entity>(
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

pub async fn delete<T: Entity>(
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

/// Drops the override of one field, or all of them when no field is given.
pub async fn reset<T: Entity>(
    State(app): State<Arc<App>>,
    Path(id): Path<String>,
    field: Option<String>,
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
            let Some(field) = field else {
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

/// Encrypts the secret for a row.
pub(super) fn sealed(
    keys: &Keys,
    kind: Kind,
    row: &Override,
    field: &str,
    secret: Value,
) -> Result<Vec<u8>, ChangeError> {
    let secret = match secret {
        Value::String(secret) => secret,
        // An empty secret means that there is none, also when the YAML file has one.
        Value::Null => String::new(),
        _ => return Err(ChangeError::BadRequest(format!("{field} must be text"))),
    };
    let owner = secret_owner(kind, &row.id);
    Ok(keys.encrypt(&owner, &Secret::new(secret.trim()))?)
}

/// Changes the given fields. A secret is encrypted and kept apart from the other fields.
fn set(row: &mut Override, kind: Kind, keys: &Keys, mut fields: Patch) -> Result<(), ChangeError> {
    if kind != Kind::Model
        && let Some(secret) = fields.shift_remove("api_key")
    {
        row.secret_enc = Some(sealed(keys, kind, row, "api_key", secret)?);
    }
    row.patch.extend(fields);
    Ok(())
}
