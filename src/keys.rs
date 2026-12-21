//! Creating and changing client API keys, for the command line and the admin API.

use serde_json::{Value, json};

use crate::{
    auth::api_key,
    db::{ApiKeyRow, Change, Patch, Stored},
    live::{ChangeError, Live, Snapshot},
};

/// Creates a key and returns its id and the key itself, which is not stored.
pub async fn create(live: &Live, fields: Patch) -> Result<(String, String), ChangeError> {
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
            ..ApiKeyRow::default()
        })])
    })
    .await?;
    Ok((id, key))
}

pub async fn update(live: &Live, id: &str, fields: Patch) -> Result<(), ChangeError> {
    live.change_with(|snapshot, stored| {
        check(snapshot, &fields)?;
        let mut row = row(snapshot, stored, id)?;
        row.patch.extend(fields);
        Ok(vec![Change::PutKey(row)])
    })
    .await?;
    Ok(())
}

/// Disables a key, which can be undone.
pub async fn revoke(live: &Live, id: &str) -> Result<(), ChangeError> {
    let fields = [("enabled".to_owned(), json!(false))];
    update(live, id, fields.into_iter().collect()).await
}

/// Deletes a key for good. The row stays, because the history refers to the key by its id.
pub async fn delete(live: &Live, id: &str) -> Result<(), ChangeError> {
    live.change_with(|snapshot, stored| {
        let mut row = row(snapshot, stored, id)?;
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
fn row(snapshot: &Snapshot, stored: &Stored, id: &str) -> Result<ApiKeyRow, ChangeError> {
    if !snapshot.config().api_keys.iter().any(|key| key.id == id) {
        return Err(ChangeError::NotFound(format!("API key {id}")));
    }
    let row = stored.api_keys.iter().find(|row| row.id == id);
    Ok(row.cloned().unwrap_or_else(|| ApiKeyRow {
        id: id.to_owned(),
        ..ApiKeyRow::default()
    }))
}

fn check(snapshot: &Snapshot, fields: &Patch) -> Result<(), ChangeError> {
    for field in ["id", "key_sha256"] {
        if fields.contains_key(field) {
            return Err(ChangeError::BadRequest(format!("{field} cannot be set")));
        }
    }
    let models = fields.get("models").and_then(Value::as_array);
    for model in models.into_iter().flatten().filter_map(Value::as_str) {
        if model != "*" && !snapshot.config().models.iter().any(|m| m.name == model) {
            return Err(ChangeError::NotFound(format!("model {model}")));
        }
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
