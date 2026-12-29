//! What the stored changes make different from the YAML file.

use std::sync::Arc;

use axum::{Json, extract::State};
use serde::Serialize;
use serde_json::{Map, Value, json};

use crate::{
    config::{ApiKey, Backend, Config, Entity, McpServer, Model, OpenRouterAccount, Secret},
    db::Kind,
    state::App,
};

#[derive(Serialize)]
struct Entry {
    kind: &'static str,
    id: String,
    /// `changed`, `added` or `deleted`.
    status: &'static str,
    fields: Vec<Field>,
}

#[derive(Serialize)]
struct Field {
    #[serde(rename = "field")]
    name: String,
    yaml: Value,
    current: Value,
}

/// One side of an entry. The secret is kept apart, because serializing masks it.
struct Item {
    id: String,
    values: Map<String, Value>,
    secret: Option<Secret>,
}

pub async fn get(State(app): State<Arc<App>>) -> Json<Value> {
    let file = app.live.file_config().await;
    let snapshot = app.live.snapshot();
    Json(json!({"entries": diff(&file, snapshot.config())}))
}

fn diff(file: &Config, current: &Config) -> Vec<Entry> {
    let mut out = Vec::new();
    compare(
        "model",
        &entities::<Model>(file),
        &entities::<Model>(current),
        &mut out,
    );
    compare(
        "backend",
        &entities::<Backend>(file),
        &entities::<Backend>(current),
        &mut out,
    );
    compare(
        "openrouter_account",
        &entities::<OpenRouterAccount>(file),
        &entities::<OpenRouterAccount>(current),
        &mut out,
    );
    compare(
        "mcp_server",
        &entities::<McpServer>(file),
        &entities::<McpServer>(current),
        &mut out,
    );
    compare("api_key", &api_keys(file), &api_keys(current), &mut out);
    compare("settings", &sections(file), &sections(current), &mut out);
    out
}

fn entities<T: Entity>(config: &Config) -> Vec<Item> {
    T::all(config)
        .iter()
        .map(|entity| {
            let mut copy = entity.clone();
            // An empty key means none, as when the changes are applied.
            let secret = copy
                .api_key()
                .and_then(Option::take)
                .filter(|secret| !secret.expose().is_empty());
            let mut values = object(entity);
            values.shift_remove("api_key");
            if T::KIND == Kind::Model {
                values.shift_remove("name");
            } else {
                values.shift_remove("id");
            }
            Item {
                id: entity.id().to_owned(),
                values,
                secret,
            }
        })
        .collect()
}

fn api_keys(config: &Config) -> Vec<Item> {
    let item = |key: &ApiKey| {
        let mut values = object(key);
        values.shift_remove("id");
        values.shift_remove("key_sha256");
        Item {
            id: key.id.clone(),
            values,
            secret: None,
        }
    };
    config.api_keys.iter().map(item).collect()
}

fn sections(config: &Config) -> Vec<Item> {
    let mut openrouter = object(&config.openrouter);
    openrouter.shift_remove("accounts");
    [
        ("routing", object(&config.routing)),
        ("health", object(&config.health)),
        ("retention", object(&config.retention)),
        ("clients", object(&config.clients)),
        ("openrouter", openrouter),
    ]
    .into_iter()
    .map(|(id, values)| Item {
        id: id.to_owned(),
        values,
        secret: None,
    })
    .collect()
}

fn object(value: &impl Serialize) -> Map<String, Value> {
    match serde_json::to_value(value) {
        Ok(Value::Object(fields)) => fields,
        _ => unreachable!("config types serialize to objects"),
    }
}

fn compare(kind: &'static str, file: &[Item], current: &[Item], out: &mut Vec<Entry>) {
    for old in file {
        let new = current.iter().find(|new| new.id == old.id);
        let status = if new.is_some() { "changed" } else { "deleted" };
        let fields = fields(Some(old), new);
        if new.is_none() || !fields.is_empty() {
            out.push(Entry {
                kind,
                id: old.id.clone(),
                status,
                fields,
            });
        }
    }
    for new in current {
        if !file.iter().any(|old| old.id == new.id) {
            out.push(Entry {
                kind,
                id: new.id.clone(),
                status: "added",
                fields: fields(None, Some(new)),
            });
        }
    }
}

/// The fields that differ. A missing side has none, so all of the other one are listed.
fn fields(old: Option<&Item>, new: Option<&Item>) -> Vec<Field> {
    let value = |item: Option<&Item>, field: &str| {
        item.and_then(|item| item.values.get(field))
            .cloned()
            .unwrap_or(Value::Null)
    };
    let names = old.or(new).map(|item| item.values.keys());
    let mut out: Vec<_> = names
        .into_iter()
        .flatten()
        .map(|field| Field {
            name: field.clone(),
            yaml: value(old, field),
            current: value(new, field),
        })
        .filter(|field| field.yaml != field.current)
        .collect();
    let secret = |item: Option<&Item>| item.and_then(|item| item.secret.clone());
    let (yaml, current) = (secret(old), secret(new));
    if yaml != current {
        out.push(Field {
            name: "api_key".to_owned(),
            yaml: json!(yaml),
            current: json!(current),
        });
    }
    out
}
