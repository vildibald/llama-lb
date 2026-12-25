//! The configuration in use, which can change while the server runs.

use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};

use anyhow::Result;
use arc_swap::ArcSwap;
use tokio::{
    signal::unix::Signal,
    sync::Mutex,
    time::{MissedTickBehavior, interval},
};

use crate::{
    config::{self, ApiKey, Backend, Config, Merged, Model, merge},
    crypto::Keys,
    db::{Change, Db, Stored},
    router::{Pool, Pools},
};

/// How soon the server notices a change made by the CLI.
const POLL_INTERVAL: Duration = Duration::from_secs(2);

/// An immutable view of the configuration. A request keeps the one it started with.
#[derive(Debug)]
pub struct Snapshot {
    pub merged: Merged,
    version: i64,
    /// In the order of `config.backends`.
    slots: Vec<Arc<Pool>>,
    pools: Arc<Pools>,
    /// Positions in `config.api_keys` by lowercase SHA-256.
    key_index: HashMap<String, usize>,
}

pub struct Live {
    path: PathBuf,
    db: Db,
    pub keys: Keys,
    /// The YAML file as last read. Holding the lock serializes every change of the config.
    file: Mutex<Config>,
    pools: Arc<Pools>,
    current: ArcSwap<Snapshot>,
}

/// Why a config was not accepted; the previous one stays in use.
#[derive(Debug, thiserror::Error)]
pub enum ChangeError {
    #[error("invalid configuration:\n  {}", .0.join("\n  "))]
    Invalid(Vec<String>),
    /// The request itself makes no sense.
    #[error("{0}")]
    BadRequest(String),
    #[error("{0} does not exist")]
    NotFound(String),
    #[error("{0} already exists")]
    Exists(String),
    #[error(transparent)]
    Other(#[from] anyhow::Error),
}

impl Live {
    pub async fn load(path: &Path, file: Config, db: Db) -> Result<Self, ChangeError> {
        let keys = Keys::derive(&file.security.secret)?;
        let pools = Arc::new(Pools::default());
        let accepted = Accepted::new(&file, &db.stored_config().await?, &keys)?;
        Ok(Self {
            path: path.to_owned(),
            db,
            keys,
            file: Mutex::new(file),
            current: ArcSwap::from_pointee(accepted.into_snapshot(&pools)),
            pools,
        })
    }

    pub fn snapshot(&self) -> Arc<Snapshot> {
        self.current.load_full()
    }

    /// The YAML file's values, without the stored changes.
    pub async fn file_config(&self) -> Config {
        self.file.lock().await.clone()
    }

    /// Reads the YAML file again.
    pub async fn reload_file(&self) -> Result<(), ChangeError> {
        let mut file = self.file.lock().await;
        let mut new = config::load(&self.path)?;
        // These are in use since the start: the listener, the open database, the derived keys.
        if (&new.server, &new.database, &new.security, &new.oidc)
            != (&file.server, &file.database, &file.security, &file.oidc)
        {
            tracing::warn!("changes to server, database, security and oidc apply after a restart");
            new.server = file.server.clone();
            new.database = file.database.clone();
            new.security = file.security.clone();
            new.oidc.clone_from(&file.oidc);
        }
        let accepted = Accepted::new(&new, &self.db.stored_config().await?, &self.keys)?;
        *file = new;
        self.install(accepted);
        drop(file);
        Ok(())
    }

    #[cfg(test)]
    pub async fn change(&self, changes: &[Change]) -> Result<Arc<Snapshot>, ChangeError> {
        self.change_with(|_, _| Ok(changes.to_vec())).await
    }

    /// Stores changes and puts them into use, or does neither if the result would be invalid. The
    /// changes may depend on what is stored: nothing else can change it in between.
    pub async fn change_with(
        &self,
        changes: impl FnOnce(&Snapshot, &Stored) -> Result<Vec<Change>, ChangeError> + Send,
    ) -> Result<Arc<Snapshot>, ChangeError> {
        let file = self.file.lock().await;
        let mut tx = self.db.begin_write().await?;
        let stored = Stored::read(&mut tx).await?;
        for change in changes(&self.snapshot(), &stored)? {
            change.apply(&mut tx).await?;
        }
        let stored = Stored::read(&mut tx).await?;
        // An early return drops the transaction, which rolls it back.
        let accepted = Accepted::new(&file, &stored, &self.keys)?;
        tx.commit().await.map_err(anyhow::Error::from)?;
        let snapshot = self.install(accepted);
        drop(file);
        Ok(snapshot)
    }

    fn install(&self, accepted: Accepted) -> Arc<Snapshot> {
        let snapshot = Arc::new(accepted.into_snapshot(&self.pools));
        self.current.store(Arc::clone(&snapshot));
        snapshot
    }

    /// Picks up changes that another process stored.
    async fn refresh(&self) -> Result<bool, ChangeError> {
        if self.db.config_version().await? == self.snapshot().version {
            return Ok(false);
        }
        let file = self.file.lock().await;
        let accepted = Accepted::new(&file, &self.db.stored_config().await?, &self.keys)?;
        self.install(accepted);
        drop(file);
        Ok(true)
    }

    /// Follows the stored changes, and the YAML file on `hangup`. Runs until it is aborted.
    pub async fn watch(self: Arc<Self>, mut hangup: Signal) {
        let mut poll = interval(POLL_INTERVAL);
        poll.set_missed_tick_behavior(MissedTickBehavior::Delay);
        let mut last_error = String::new();
        loop {
            tokio::select! {
                _ = hangup.recv() => match self.reload_file().await {
                    Ok(()) => tracing::info!("config file reloaded"),
                    Err(error) => tracing::error!("config file not reloaded: {error:#}"),
                },
                _ = poll.tick() => match self.refresh().await {
                    Ok(changed) => {
                        last_error.clear();
                        if changed {
                            tracing::info!("config changes loaded from the database");
                        }
                    }
                    // Once per problem, not every two seconds.
                    Err(error) => {
                        let error = format!("{error:#}");
                        if error != last_error {
                            tracing::error!("config changes not loaded: {error}");
                            last_error = error;
                        }
                    }
                },
            }
        }
    }
}

/// A valid config that is not in use yet.
struct Accepted {
    merged: Merged,
    version: i64,
}

impl Accepted {
    fn new(file: &Config, stored: &Stored, keys: &Keys) -> Result<Self, ChangeError> {
        Ok(Self {
            merged: merge(file, stored, keys).map_err(ChangeError::Invalid)?,
            version: stored.version,
        })
    }

    fn into_snapshot(self, pools: &Arc<Pools>) -> Snapshot {
        Snapshot {
            slots: pools.sync(&self.merged.config),
            pools: Arc::clone(pools),
            key_index: self
                .merged
                .config
                .api_keys
                .iter()
                .enumerate()
                .map(|(i, key)| (key.key_sha256.to_ascii_lowercase(), i))
                .collect(),
            merged: self.merged,
            version: self.version,
        }
    }
}

impl Snapshot {
    #[cfg(test)]
    pub fn for_test(config: Config, pools: &Arc<Pools>) -> Self {
        let merged = Merged {
            config,
            origins: crate::config::Origins::default(),
        };
        Accepted { merged, version: 0 }.into_snapshot(pools)
    }

    pub fn pools(&self) -> &Pools {
        &self.pools
    }

    pub fn api_key(&self, sha256: &str) -> Option<&ApiKey> {
        Some(&self.config().api_keys[*self.key_index.get(sha256)?])
    }

    /// Finds an enabled model by the name or alias a client sends.
    pub fn model(&self, name: &str) -> Option<&Model> {
        self.enabled_models()
            .find(|m| m.name == name || m.aliases.iter().any(|a| a == name))
    }

    /// Finds an enabled model by its own name, as the config refers to it. An alias of another
    /// model does not count, which a disabled model's name may be.
    pub fn model_named(&self, name: &str) -> Option<&Model> {
        self.enabled_models().find(|m| m.name == name)
    }

    pub fn enabled_models(&self) -> impl Iterator<Item = &Model> {
        self.config().models.iter().filter(|m| m.enabled)
    }

    pub fn backends(&self) -> impl Iterator<Item = (&Backend, &Arc<Pool>)> {
        self.config().backends.iter().zip(&self.slots)
    }

    pub const fn config(&self) -> &Config {
        &self.merged.config
    }
}

#[cfg(test)]
mod tests {
    use std::fs;

    use serde_json::json;
    use tempfile::TempDir;

    use super::*;
    use crate::{
        config::{Origin, Secret, secret_owner},
        db::{ApiKeyRow, Kind, Override, Patch, Role},
    };

    const YAML: &str = include_str!("../tests/fixtures/config.yaml");

    async fn live() -> (Live, TempDir) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.yaml");
        fs::write(&path, YAML).unwrap();
        (open(&dir).await.unwrap(), dir)
    }

    /// Another process, or a restart, with the same file and database.
    async fn open(dir: &TempDir) -> Result<Live, ChangeError> {
        let path = dir.path().join("config.yaml");
        let db = Db::open(&dir.path().join("test.sqlite")).await?;
        Live::load(&path, config::load(&path)?, db).await
    }

    fn patch(value: serde_json::Value) -> Patch {
        serde_json::from_value(value).unwrap()
    }

    fn put(kind: Kind, id: &str, in_file: bool, value: serde_json::Value) -> Change {
        Change::Put(Override {
            patch: patch(value),
            ..Override::new(kind, id, in_file)
        })
    }

    fn origin(live: &Live, kind: Kind, id: &str) -> Origin {
        live.snapshot().merged.origins.entities[&(kind, id.to_owned())].clone()
    }

    #[tokio::test]
    async fn without_changes_the_file_is_used_as_is() {
        let (live, _dir) = live().await;
        let snapshot = live.snapshot();
        assert_eq!(*snapshot.config(), config::load(&live.path).unwrap());
        assert_eq!(
            origin(&live, Kind::Backend, "a1"),
            Origin {
                in_yaml: true,
                ..Origin::default()
            }
        );
    }

    #[tokio::test]
    async fn a_change_overrides_only_its_fields_and_can_be_reset() {
        let (live, _dir) = live().await;
        let before = live.snapshot();
        live.change(&[put(Kind::Backend, "a1", true, json!({"slots": 8}))])
            .await
            .unwrap();
        let backend = live.snapshot().config().backends[0].clone();
        assert_eq!(backend.slots, 8);
        assert_eq!(backend.base_url, "http://10.0.0.11:8000");
        // The masked form must not replace the real key.
        assert_eq!(backend.api_key.unwrap().expose(), "backend-key-0123456789");
        assert_eq!(
            origin(&live, Kind::Backend, "a1").overridden,
            ["slots".to_owned()].into()
        );
        assert_eq!(live.snapshot().backends().next().unwrap().1.capacity(), 8);
        // A running request is not affected.
        assert_eq!(before.config().backends[0].slots, 4);

        live.change(&[Change::Reset(Kind::Backend, "a1".into())])
            .await
            .unwrap();
        assert_eq!(live.snapshot().merged.config, before.merged.config);
    }

    #[tokio::test]
    async fn entities_can_be_added_and_deleted() {
        let (live, dir) = live().await;
        live.change(&[
            put(Kind::Model, "model-c", false, json!({"aliases": ["c"]})),
            put(
                Kind::Backend,
                "c1",
                false,
                json!({"model": "model-c", "base_url": "http://c", "slots": 1}),
            ),
            Change::Put(Override {
                deleted: true,
                ..Override::new(Kind::Backend, "a2", true)
            }),
        ])
        .await
        .unwrap();
        for live in [live, open(&dir).await.unwrap()] {
            let snapshot = live.snapshot();
            let ids: Vec<_> = snapshot.config().backends.iter().map(|b| &b.id).collect();
            assert_eq!(ids, ["a1", "b1", "c1"]);
            assert_eq!(snapshot.config().models[2].aliases, ["c"]);
            assert!(!origin(&live, Kind::Backend, "c1").in_yaml);
            assert_eq!(
                snapshot.merged.origins.deleted,
                [(Kind::Backend, "a2".to_owned())]
            );
        }
    }

    #[tokio::test]
    async fn stored_secrets_are_encrypted_and_an_empty_one_removes_the_key() {
        let (live, _dir) = live().await;
        let set = |value: &str| {
            Change::Put(Override {
                secret_enc: Some(
                    live.keys
                        .encrypt(&secret_owner(Kind::Backend, "a1"), &Secret::new(value))
                        .unwrap(),
                ),
                ..Override::new(Kind::Backend, "a1", true)
            })
        };
        live.change(&[set("new-key")]).await.unwrap();
        let key = live.snapshot().config().backends[0].api_key.clone();
        assert_eq!(key.unwrap().expose(), "new-key");
        assert!(
            origin(&live, Kind::Backend, "a1")
                .overridden
                .contains("api_key")
        );
        live.change(&[set("")]).await.unwrap();
        assert_eq!(live.snapshot().config().backends[0].api_key, None);

        let foreign = Change::Put(Override {
            secret_enc: Some(vec![0; 40]),
            ..Override::new(Kind::Backend, "a1", true)
        });
        let error = live.change(&[foreign]).await.unwrap_err();
        assert!(
            error.to_string().contains("Backend a1: cannot decrypt"),
            "{error}"
        );
    }

    #[tokio::test]
    async fn settings_are_overridden_field_by_field() {
        let (live, _dir) = live().await;
        live.change(&[
            put(
                Kind::Settings,
                "routing",
                true,
                json!({"queue_wait_ms": 250}),
            ),
            put(
                Kind::Settings,
                "openrouter",
                true,
                json!({"default_account": null}),
            ),
        ])
        .await
        .unwrap();
        let snapshot = live.snapshot();
        assert_eq!(snapshot.config().routing.queue_wait_ms, 250);
        assert_eq!(snapshot.config().routing.max_attempts, 3);
        let openrouter = &snapshot.config().openrouter;
        assert_eq!(openrouter.default_account, None);
        let key = openrouter.accounts[0].api_key.as_ref().unwrap();
        assert_eq!(key.expose(), "sk-or-v1-0123456789abcdef");
    }

    #[tokio::test]
    async fn api_keys_are_added_changed_and_deleted() {
        let (live, _dir) = live().await;
        let new = ApiKeyRow {
            id: "phone".into(),
            key_sha256: Some("a".repeat(64)),
            patch: patch(json!({"name": "Phone"})),
            ..ApiKeyRow::default()
        };
        let changed = ApiKeyRow {
            id: "laptop".into(),
            patch: patch(json!({"enabled": false})),
            ..ApiKeyRow::default()
        };
        live.change(&[Change::PutKey(new.clone()), Change::PutKey(changed.clone())])
            .await
            .unwrap();
        let snapshot = live.snapshot();
        let [laptop, phone] = &snapshot.config().api_keys[..] else {
            panic!("expected two keys");
        };
        assert!(!laptop.enabled && laptop.key_sha256.starts_with("9f86d0"));
        assert_eq!((phone.name.as_str(), phone.enabled), ("Phone", true));

        live.change(&[
            Change::PutKey(ApiKeyRow {
                deleted: true,
                ..new
            }),
            Change::PutKey(ApiKeyRow {
                deleted: true,
                ..changed
            }),
        ])
        .await
        .unwrap();
        let snapshot = live.snapshot();
        assert_eq!(snapshot.config().api_keys, []);
        assert_eq!(snapshot.merged.origins.deleted_api_keys, ["laptop"]);
    }

    #[tokio::test]
    async fn users_changed_by_another_process_are_noticed_with_their_keys() {
        let (live, _dir) = live().await;
        live.db.add_user("bob", "", Role::Standard).await.unwrap();
        assert!(live.refresh().await.unwrap());
        let id = live.snapshot().config().users[0].id;
        live.change(&[Change::PutKey(ApiKeyRow {
            id: "bob-phone".into(),
            key_sha256: Some("a".repeat(64)),
            user_id: Some(id),
            ..ApiKeyRow::default()
        })])
        .await
        .unwrap();
        assert!(live.snapshot().config().api_keys[1].is_enabled());
        live.db.set_user_disabled("bob", true).await.unwrap();
        assert!(live.refresh().await.unwrap());
        assert!(!live.snapshot().config().api_keys[1].is_enabled());
        // A login is no change.
        live.db.note_login(id).await.unwrap();
        assert!(!live.refresh().await.unwrap());
        live.db.remove_user("bob").await.unwrap();
        assert!(live.refresh().await.unwrap());
        assert_eq!(live.snapshot().config().api_keys.len(), 1);
    }

    #[tokio::test]
    async fn an_invalid_change_is_not_stored() {
        let (live, dir) = live().await;
        let before = live.snapshot();
        for (bad, expected) in [
            (json!({"slots": 0}), "backends.a1.slots"),
            (json!({"slots": "many"}), "Backend a1: invalid type"),
            (json!({"typo": 1}), "unknown field `typo`"),
        ] {
            let error = live
                .change(&[put(Kind::Backend, "a1", true, bad)])
                .await
                .unwrap_err();
            assert!(error.to_string().contains(expected), "{error}");
        }
        assert!(Arc::ptr_eq(&before, &live.snapshot()));
        let reopened = open(&dir).await.unwrap();
        assert_eq!(reopened.snapshot().config(), before.config());
    }

    #[tokio::test]
    async fn changes_of_another_process_are_picked_up() {
        let (live, dir) = live().await;
        assert!(!live.refresh().await.unwrap());
        let cli = open(&dir).await.unwrap();
        cli.change(&[put(Kind::Backend, "a1", true, json!({"slots": 7}))])
            .await
            .unwrap();
        assert!(live.refresh().await.unwrap());
        assert_eq!(live.snapshot().config().backends[0].slots, 7);
        assert!(!live.refresh().await.unwrap());
    }

    #[tokio::test]
    async fn a_good_file_is_reloaded_and_a_bad_one_is_not() {
        let (live, _dir) = live().await;
        live.change(&[put(Kind::Backend, "a1", true, json!({"slots": 9}))])
            .await
            .unwrap();
        let edited = YAML.replace("http://10.0.0.11:8000", "http://new:1")
            + "server: {listen: '127.0.0.1:1'}";
        fs::write(&live.path, edited).unwrap();
        live.reload_file().await.unwrap();
        let good = live.snapshot();
        let backend = &good.config().backends[0];
        assert_eq!(
            (backend.base_url.as_str(), backend.slots),
            ("http://new:1", 9)
        );
        // Only a restart can change the listener.
        assert_eq!(good.config().server.listen.port(), 8080);

        for bad in ["not yaml: [", "security: {secret: x}"] {
            fs::write(&live.path, bad).unwrap();
            assert!(live.reload_file().await.is_err());
            assert!(Arc::ptr_eq(&good, &live.snapshot()));
        }
    }

    #[tokio::test]
    async fn changes_to_an_entry_removed_from_the_file_are_ignored() {
        let (live, _dir) = live().await;
        live.change(&[put(Kind::Backend, "a2", true, json!({"slots": 9}))])
            .await
            .unwrap();
        let without: String = YAML
            .lines()
            .filter(|line| !line.contains("id: a2"))
            .flat_map(|line| [line, "\n"])
            .collect();
        fs::write(&live.path, without).unwrap();
        live.reload_file().await.unwrap();
        assert_eq!(live.snapshot().config().backends.len(), 2);
    }
}
