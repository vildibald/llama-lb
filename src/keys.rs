//! Creating and changing client API keys, for the command line and the admin API.

use serde_json::{Value, json};

use crate::{
    auth::api_key,
    config::{ApiKey, User},
    db::{ApiKeyRow, Change, Patch, Stored, now_ms},
    live::{ChangeError, Live, Snapshot},
};

/// Creates a key and returns its id and the key itself, which is not stored.
///
/// Here and below, `user` is the id of the user who may only work with their own keys and within
/// their limits. Without one, an admin works with any key, and can give it to a user with the field
/// `user`, the username, or take it away with null.
pub async fn create(
    live: &Live,
    user: Option<i64>,
    mut fields: Patch,
) -> Result<(String, String), ChangeError> {
    let assigned = take_owner(user, &mut fields);
    let name = match fields.get("name").and_then(Value::as_str).map(str::trim) {
        None | Some("") => {
            return Err(ChangeError::BadRequest("the key needs a name".to_owned()));
        }
        Some(name) => name.to_owned(),
    };
    let key = api_key::generate();
    let mut id = String::new();
    live.change_with(|snapshot, stored| {
        check(snapshot, &fields)?;
        let owner = user.map(|id| owner(stored, id)).transpose()?;
        if let Some(owner) = &owner {
            check_own(owner, &fields)?;
        }
        let user_id = match &assigned {
            Some(name) => owner_id(stored, name)?,
            None => user,
        };
        // Tells the keys of different users apart, for example in the request log.
        let name = owner.map_or_else(
            || name.clone(),
            |owner| format!("{} {name}", owner.username),
        );
        // Not the id of a deleted key either, whose history would seem to belong to the new one.
        id = new_id(&name, |id| {
            stored.api_keys.iter().any(|row| row.id == id)
                || snapshot.config().api_keys.iter().any(|key| key.id == id)
        });
        Ok(vec![Change::PutKey(ApiKeyRow {
            id: id.clone(),
            key_sha256: Some(api_key::hash(&key)),
            key_prefix: Some(api_key::display_prefix(&key)),
            patch: fields,
            user_id,
            ..ApiKeyRow::default()
        })])
    })
    .await?;
    Ok((id, key))
}

pub async fn update(
    live: &Live,
    user: Option<i64>,
    id: &str,
    mut fields: Patch,
) -> Result<(), ChangeError> {
    let assigned = take_owner(user, &mut fields);
    live.change_with(|snapshot, stored| {
        check(snapshot, &fields)?;
        let mut row = row(snapshot, stored, user, id)?;
        if let Some(id) = user {
            check_own(&owner(stored, id)?, &fields)?;
        }
        if let Some(name) = &assigned {
            // Only stored keys have their own hash; the others are in the YAML file.
            if row.key_sha256.is_none() {
                return Err(ChangeError::BadRequest(
                    "a key of the YAML file cannot belong to a user".to_owned(),
                ));
            }
            row.user_id = owner_id(stored, name)?;
        }
        row.patch.extend(fields);
        Ok(vec![Change::PutKey(row)])
    })
    .await?;
    Ok(())
}

/// Disables a key, which can be undone.
pub async fn revoke(live: &Live, id: &str) -> Result<(), ChangeError> {
    let fields = [("enabled".to_owned(), json!(false))];
    update(live, None, id, fields.into_iter().collect()).await
}

/// Deletes a key for good. The row stays, because the history refers to the key by its id.
pub async fn delete(live: &Live, user: Option<i64>, id: &str) -> Result<(), ChangeError> {
    live.change_with(|snapshot, stored| {
        let mut row = row(snapshot, stored, user, id)?;
        row.deleted = true;
        Ok(vec![Change::PutKey(row)])
    })
    .await?;
    Ok(())
}

/// Brings back the values of the YAML file, for one field or for all.
pub async fn reset(live: &Live, id: &str, field: Option<&str>) -> Result<(), ChangeError> {
    live.change_with(|_, stored| {
        let mut row = stored
            .api_keys
            .iter()
            .find(|row| row.id == id)
            .cloned()
            .ok_or_else(|| ChangeError::NotFound(format!("a change of API key {id}")))?;
        if row.key_sha256.is_some() {
            return Err(ChangeError::BadRequest(format!(
                "API key {id} is not in the YAML file"
            )));
        }
        if let Some(field) = field {
            row.patch.shift_remove(field);
        } else {
            row.patch.clear();
            row.deleted = false;
        }
        Ok(vec![Change::PutKey(row)])
    })
    .await?;
    Ok(())
}

/// The stored row of an existing key, or an empty one if it is only in the YAML file so far.
fn row(
    snapshot: &Snapshot,
    stored: &Stored,
    user: Option<i64>,
    id: &str,
) -> Result<ApiKeyRow, ChangeError> {
    let is_theirs = |key: &ApiKey| user.is_none() || key.user.as_ref().map(|user| user.id) == user;
    let mut keys = snapshot.config().api_keys.iter();
    if !keys.any(|key| key.id == id && is_theirs(key)) {
        return Err(ChangeError::NotFound(format!("API key {id}")));
    }
    let row = stored.api_keys.iter().find(|row| row.id == id);
    Ok(row.cloned().unwrap_or_else(|| ApiKeyRow {
        id: id.to_owned(),
        ..ApiKeyRow::default()
    }))
}

/// The owner that an admin sets, which is not a setting of the key like the other fields.
fn take_owner(user: Option<i64>, fields: &mut Patch) -> Option<Value> {
    if user.is_some() {
        return None;
    }
    fields.shift_remove("user")
}

fn owner_id(stored: &Stored, name: &Value) -> Result<Option<i64>, ChangeError> {
    if name.is_null() {
        return Ok(None);
    }
    let mut users = stored.users.iter();
    let found = users.find(|user| name.as_str() == Some(&user.username));
    found
        .map(|user| Some(user.id))
        .ok_or_else(|| ChangeError::NotFound(format!("user {name}")))
}

fn check(snapshot: &Snapshot, fields: &Patch) -> Result<(), ChangeError> {
    for field in ["id", "key_sha256"] {
        if fields.contains_key(field) {
            return Err(ChangeError::BadRequest(format!("{field} cannot be set")));
        }
    }
    // Also catches seconds in place of milliseconds.
    let end = fields.get("expires_at").and_then(Value::as_i64);
    if end.is_some_and(|end| end <= now_ms()) {
        return Err(ChangeError::BadRequest(
            "expires_at must be in the future, in Unix milliseconds".to_owned(),
        ));
    }
    check_names(snapshot, fields)
}

/// Refuses names of models and MCP servers that do not exist.
pub fn check_names(snapshot: &Snapshot, fields: &Patch) -> Result<(), ChangeError> {
    let models = fields.get("models").and_then(Value::as_array);
    for model in models.into_iter().flatten().filter_map(Value::as_str) {
        if model != "*" && !snapshot.config().models.iter().any(|m| m.name == model) {
            return Err(ChangeError::NotFound(format!("model {model}")));
        }
    }
    let servers = fields.get("mcp_servers").and_then(Value::as_array);
    for id in servers.into_iter().flatten().filter_map(Value::as_str) {
        let mut known = snapshot.config().mcp_servers.iter();
        if id != "*" && !known.any(|server| server.id == id) {
            return Err(ChangeError::NotFound(format!("MCP server {id}")));
        }
    }
    Ok(())
}

fn owner(stored: &Stored, id: i64) -> Result<User, ChangeError> {
    let mut users = stored.users.iter();
    let row = users
        .find(|user| user.id == id)
        .ok_or_else(|| ChangeError::NotFound("the user".to_owned()))?;
    Ok(User::try_from(row).map_err(anyhow::Error::from)?)
}

/// What users may set for their own keys. The rest, which decides about costs, is up to admins.
const OWN_FIELDS: [&str; 12] = [
    "name",
    "models",
    "max_slots",
    "allow_model_fallback",
    "openrouter_fallback",
    "web_search",
    "files",
    "code_interpreter",
    "mcp_servers",
    "scopes",
    "expires_at",
    "enabled",
];

/// Refuses what the limits would not let the key do anyway, so that nobody is surprised later.
fn check_own(user: &User, fields: &Patch) -> Result<(), ChangeError> {
    let refuse = |why: String| Err(ChangeError::BadRequest(why));
    let Some(limits) = user.limits() else {
        return Ok(());
    };
    if let Some(field) = fields.keys().find(|f| !OWN_FIELDS.contains(&f.as_str())) {
        return refuse(format!("{field} cannot be set"));
    }
    let models = fields.get("models").and_then(Value::as_array);
    for model in models.into_iter().flatten().filter_map(Value::as_str) {
        if model != "*" && !limits.allows(model) {
            return refuse(format!("you may not use the model {model}"));
        }
    }
    let servers = fields.get("mcp_servers").and_then(Value::as_array);
    for server in servers.into_iter().flatten().filter_map(Value::as_str) {
        if server != "*" && !limits.may_use_mcp(server) {
            return refuse(format!("you may not use the MCP server {server}"));
        }
    }
    let slots = fields.get("max_slots").and_then(Value::as_u64);
    if let (Some(slots), Some(limit)) = (slots, limits.max_slots)
        && slots > u64::from(limit)
    {
        return refuse(format!("you may use at most {limit} slots"));
    }
    Ok(())
}

/// A readable id from the key's name, with a number when it is taken.
fn new_id(name: &str, taken: impl Fn(&str) -> bool) -> String {
    let mut base = String::new();
    for c in name.to_lowercase().chars() {
        if c.is_ascii_alphanumeric() {
            base.push(c);
        } else if !base.is_empty() && !base.ends_with('-') {
            base.push('-');
        }
    }
    let base = match base.trim_end_matches('-') {
        "" => "key",
        base => base,
    };
    let mut id = base.to_owned();
    let mut n = 1;
    while taken(&id) {
        n += 1;
        id = format!("{base}-{n}");
    }
    id
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ids_come_from_the_name() {
        for (name, id) in [
            ("Laptop", "laptop"),
            ("  Viliam's  phone! ", "viliam-s-phone"),
            ("日本", "key"),
        ] {
            assert_eq!(new_id(name, |_| false), id);
        }
        assert_eq!(new_id("a", |id| id == "a" || id == "a-2"), "a-3");
    }
}
