//! Puts the stored changes on top of the YAML file.

use std::{
    collections::{BTreeSet, HashMap},
    sync::Arc,
};

use serde::{Serialize, de::DeserializeOwned};
use serde_json::Value;

use super::{ApiKey, Backend, Config, Model, OpenRouterAccount, Secret, User};
use crate::{
    crypto::Keys,
    db::{ApiKeyRow, Kind, Override, Patch, Stored, UserRow},
};

/// Where an entity's values come from.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct Origin {
    pub in_yaml: bool,
    /// Fields whose value is stored in the database.
    pub overridden: BTreeSet<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Origins {
    pub entities: HashMap<(Kind, String), Origin>,
    pub api_keys: HashMap<String, Origin>,
    /// Entities of the YAML file that were deleted.
    pub deleted: Vec<(Kind, String)>,
    pub deleted_api_keys: Vec<String>,
}

#[derive(Debug, Clone)]
pub struct Merged {
    pub config: Config,
    pub origins: Origins,
}

/// Merges and validates. On failure, returns every problem found.
pub fn merge(file: &Config, stored: &Stored, keys: &Keys) -> Result<Merged, Vec<String>> {
    let mut merger = Merger {
        keys,
        overrides: &stored.overrides,
        origins: Origins::default(),
        problems: Vec::new(),
    };
    let mut config = file.clone();
    config.models = merger.entities(&file.models);
    config.backends = merger.entities(&file.backends);
    merger.section("health", &mut config.health);
    merger.section("routing", &mut config.routing);
    merger.section("retention", &mut config.retention);
    // Accounts are entities of their own, so the section's patch never contains them.
    merger.section("openrouter", &mut config.openrouter);
    config.openrouter.accounts = merger.entities(&file.openrouter.accounts);
    config.users = merger.users(&stored.users);
    config.api_keys = merger.api_keys(&file.api_keys, &stored.api_keys, &config.users);

    let Merger {
        origins,
        mut problems,
        ..
    } = merger;
    problems.extend(config.problems());
    if problems.is_empty() {
        Ok(Merged { config, origins })
    } else {
        Err(problems)
    }
}

/// A list item of the config that is identified by an id.
pub trait Entity: Serialize + DeserializeOwned + Clone {
    const KIND: Kind;
    const ID_FIELD: &str = "id";

    fn id(&self) -> &str;

    fn api_key(&mut self) -> Option<&mut Option<Secret>>;

    /// The fields as the admin API shows them.
    fn described(&self, _config: &Config) -> Value {
        serde_json::to_value(self).unwrap_or_default()
    }

    /// All entities of this kind.
    fn all(config: &Config) -> &[Self];
}

impl Entity for Model {
    const KIND: Kind = Kind::Model;
    const ID_FIELD: &str = "name";

    fn id(&self) -> &str {
        &self.name
    }

    fn api_key(&mut self) -> Option<&mut Option<Secret>> {
        None
    }

    fn all(config: &Config) -> &[Self] {
        &config.models
    }
}

impl Entity for Backend {
    const KIND: Kind = Kind::Backend;

    fn id(&self) -> &str {
        &self.id
    }

    fn api_key(&mut self) -> Option<&mut Option<Secret>> {
        Some(&mut self.api_key)
    }

    /// With the formats and tags that apply, so that nobody has to know the defaults.
    fn described(&self, config: &Config) -> Value {
        let mut value = serde_json::to_value(self).unwrap_or_default();
        value["api"] = serde_json::json!(self.formats().collect::<Vec<_>>());
        value["input"] = serde_json::json!(config.inputs(self));
        value["output"] = serde_json::json!(config.outputs(self));
        value
    }

    fn all(config: &Config) -> &[Self] {
        &config.backends
    }
}

impl Entity for OpenRouterAccount {
    const KIND: Kind = Kind::OpenRouterAccount;

    fn id(&self) -> &str {
        &self.id
    }

    fn api_key(&mut self) -> Option<&mut Option<Secret>> {
        Some(&mut self.api_key)
    }

    fn all(config: &Config) -> &[Self] {
        &config.openrouter.accounts
    }
}

/// The name an encrypted secret is bound to.
pub fn secret_owner(kind: Kind, id: &str) -> String {
    format!("{kind:?}/{id}")
}

struct Merger<'a> {
    keys: &'a Keys,
    overrides: &'a [Override],
    origins: Origins,
    problems: Vec<String>,
}

impl Merger<'_> {
    fn entities<T: Entity>(&mut self, file: &[T]) -> Vec<T> {
        let rows: Vec<&Override> = self
            .overrides
            .iter()
            .filter(|row| row.is(T::KIND))
            .collect();
        let mut out = Vec::new();
        for base in file {
            let row = rows.iter().find(|row| row.id == base.id());
            if row.is_some_and(|row| row.deleted) {
                self.origins.deleted.push((T::KIND, base.id().to_owned()));
                continue;
            }
            out.extend(self.entity(base.id(), Some(base), row.copied()));
        }
        for row in rows {
            if row.deleted || file.iter().any(|base| base.id() == row.id) {
                continue;
            }
            if row.is_new_entity() {
                out.extend(self.entity::<T>(&row.id, None, Some(row)));
            } else {
                // Its YAML entry is gone, and the patch alone does not describe an entity.
                tracing::warn!(kind = ?T::KIND, id = row.id, "ignoring changes to an entry that is no longer in the YAML file");
            }
        }
        out
    }

    fn entity<T: Entity>(
        &mut self,
        id: &str,
        base: Option<&T>,
        row: Option<&Override>,
    ) -> Option<T> {
        let mut origin = Origin {
            in_yaml: base.is_some(),
            ..Origin::default()
        };
        let mut entity = match row {
            None => base?.clone(),
            Some(row) => {
                origin.overridden = row.patch.keys().cloned().collect();
                let what = format!("{:?} {id}", T::KIND);
                // Serializing masks the secret, so it is carried over separately.
                let mut secret = base.cloned().and_then(|mut b| b.api_key()?.take());
                if let Some(data) = &row.secret_enc {
                    origin.overridden.insert("api_key".to_owned());
                    match self.keys.decrypt(&secret_owner(T::KIND, id), data) {
                        Ok(stored) => secret = Some(stored),
                        Err(error) => self.problems.push(format!("{what}: {error}")),
                    }
                }
                let mut entity: T = self.overlay(&what, base, T::ID_FIELD, id, &row.patch)?;
                if let Some(slot) = entity.api_key() {
                    *slot = secret;
                }
                entity
            }
        };
        // An empty key means none, so that the UI can remove one that the YAML file sets.
        if let Some(slot) = entity.api_key() {
            slot.take_if(|secret| secret.expose().is_empty());
        }
        self.origins
            .entities
            .insert((T::KIND, id.to_owned()), origin);
        Some(entity)
    }

    fn users(&mut self, rows: &[UserRow]) -> Vec<Arc<User>> {
        rows.iter()
            .filter_map(|row| {
                User::try_from(row)
                    .map_err(|error| {
                        self.problems
                            .push(format!("user {}: {error}", row.username));
                    })
                    .ok()
                    .map(Arc::new)
            })
            .collect()
    }

    fn api_keys(
        &mut self,
        file: &[ApiKey],
        rows: &[ApiKeyRow],
        users: &[Arc<User>],
    ) -> Vec<ApiKey> {
        let mut out = Vec::new();
        for base in file {
            // A user's key of the same id must not change this one.
            let row = rows
                .iter()
                .find(|row| row.id == base.id && row.user_id.is_none());
            if row.is_some_and(|row| row.deleted) {
                self.origins.deleted_api_keys.push(base.id.clone());
                continue;
            }
            let patch = row.map(|row| row.patch.clone()).unwrap_or_default();
            out.extend(self.api_key(Some(base), &base.id, &base.key_sha256, &patch));
        }
        for row in rows {
            if row.deleted || file.iter().any(|base| base.id == row.id) {
                continue;
            }
            let Some(hash) = &row.key_sha256 else {
                continue;
            };
            let user = row
                .user_id
                .map(|id| users.iter().find(|user| user.id == id));
            // Without its user, nobody would know the limits of the key.
            if user == Some(None) {
                continue;
            }
            let key = self.api_key(None, &row.id, hash, &row.patch);
            out.extend(key.map(|key| ApiKey {
                user: user.flatten().cloned(),
                ..key
            }));
        }
        out
    }

    fn api_key(
        &mut self,
        base: Option<&ApiKey>,
        id: &str,
        hash: &str,
        patch: &Patch,
    ) -> Option<ApiKey> {
        self.origins.api_keys.insert(
            id.to_owned(),
            Origin {
                in_yaml: base.is_some(),
                overridden: patch.keys().cloned().collect(),
            },
        );
        let mut patch = patch.clone();
        patch.insert("key_sha256".to_owned(), hash.into());
        self.overlay(&format!("API key {id}"), base, "id", id, &patch)
    }

    fn section<T: Serialize + DeserializeOwned>(&mut self, name: &str, section: &mut T) {
        let row = self
            .overrides
            .iter()
            .find(|row| row.is(Kind::Settings) && row.id == name);
        let patch = row.map(|row| row.patch.clone()).unwrap_or_default();
        self.origins.entities.insert(
            (Kind::Settings, name.to_owned()),
            Origin {
                in_yaml: true,
                overridden: patch.keys().cloned().collect(),
            },
        );
        if !patch.is_empty()
            && let Some(merged) = self.overlay_value(name, to_object(section), patch)
        {
            *section = merged;
        }
    }

    fn overlay<T: Serialize + DeserializeOwned>(
        &mut self,
        what: &str,
        base: Option<&T>,
        id_field: &str,
        id: &str,
        patch: &Patch,
    ) -> Option<T> {
        let mut patch = patch.clone();
        patch.insert(id_field.to_owned(), id.into());
        self.overlay_value(what, base.map(to_object).unwrap_or_default(), patch)
    }

    fn overlay_value<T: DeserializeOwned>(
        &mut self,
        what: &str,
        mut base: Patch,
        patch: Patch,
    ) -> Option<T> {
        base.extend(patch);
        serde_json::from_value(Value::Object(base))
            .map_err(|error| self.problems.push(format!("{what}: {error}")))
            .ok()
    }
}

fn to_object(value: &impl Serialize) -> Patch {
    match serde_json::to_value(value) {
        Ok(Value::Object(fields)) => fields,
        _ => unreachable!("config types serialize to objects"),
    }
}
