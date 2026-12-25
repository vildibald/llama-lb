use std::io::Write;

use anyhow::Result;
use clap::Subcommand;
use serde_json::json;

use super::{table, time};
use crate::{
    db::{Db, Patch},
    keys,
    live::Live,
};

#[derive(Subcommand)]
pub enum Command {
    /// Create a key and print it; it cannot be shown again
    Create {
        #[arg(long)]
        name: String,
        /// Models the key may use, separated by commas; all when omitted
        #[arg(long, value_delimiter = ',')]
        models: Option<Vec<String>>,
        #[arg(long)]
        openrouter_account: Option<String>,
        /// Model used on OpenRouter instead of the account's default
        #[arg(long)]
        openrouter_model: Option<String>,
        /// Maximum number of local slots the key may hold at once; unlimited when omitted
        #[arg(long)]
        max_slots: Option<u32>,
    },
    /// List all keys
    List,
    /// Disable a key
    Revoke { id: String },
}

impl Command {
    pub async fn run(self, live: &Live, db: &Db, out: &mut impl Write) -> Result<()> {
        match self {
            Self::Create {
                name,
                models,
                openrouter_account,
                openrouter_model,
                max_slots,
            } => {
                let mut fields = Patch::new();
                fields.insert("name".into(), json!(name));
                if let Some(models) = models {
                    fields.insert("models".into(), json!(models));
                }
                if let Some(account) = openrouter_account {
                    fields.insert("openrouter_account".into(), json!(account));
                }
                if let Some(model) = openrouter_model {
                    fields.insert("openrouter_model".into(), json!(model));
                }
                if let Some(max_slots) = max_slots {
                    fields.insert("max_slots".into(), json!(max_slots));
                }
                let (id, key) = keys::create(live, None, fields).await?;
                writeln!(out, "created {id}; this is the only time the key is shown:")?;
                writeln!(out, "{key}")?;
            }
            Self::List => {
                let stored = db.stored_config().await?.api_keys;
                let snapshot = live.snapshot();
                let rows: Vec<_> = snapshot
                    .config()
                    .api_keys
                    .iter()
                    .map(|key| {
                        let row = stored.iter().find(|row| row.id == key.id);
                        [
                            key.id.clone(),
                            key.name.clone(),
                            key.user
                                .as_ref()
                                .map_or_else(|| "-".to_owned(), |user| user.username.clone()),
                            row.and_then(|r| r.key_prefix.clone())
                                .map_or_else(|| "-".to_owned(), |prefix| prefix + "…"),
                            key.models.join(","),
                            if key.is_enabled() {
                                "active"
                            } else {
                                "revoked"
                            }
                            .to_owned(),
                            time(row.and_then(|r| r.last_used_at)),
                        ]
                    })
                    .collect();
                table(
                    out,
                    ["ID", "NAME", "USER", "KEY", "MODELS", "STATUS", "LAST USED"],
                    &rows,
                )?;
            }
            Self::Revoke { id } => {
                keys::revoke(live, &id).await?;
                writeln!(out, "revoked {id}")?;
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::{fs, path::PathBuf};

    use tempfile::TempDir;

    use super::*;
    use crate::{auth::api_key, config, db::testing::temp_db};

    async fn setup() -> (Live, Db, TempDir) {
        let (db, dir) = temp_db().await;
        let path: PathBuf = dir.path().join("config.yaml");
        fs::write(&path, include_str!("../../tests/fixtures/config.yaml")).unwrap();
        let file = config::load(&path).unwrap();
        let live = Live::load(&path, file, db.clone()).await.unwrap();
        (live, db, dir)
    }

    async fn run(live: &Live, db: &Db, command: Command) -> Result<String> {
        let mut out = Vec::new();
        command.run(live, db, &mut out).await?;
        Ok(String::from_utf8(out)?)
    }

    fn create(name: &str, models: Option<&[&str]>, account: Option<&str>) -> Command {
        Command::Create {
            name: name.into(),
            models: models.map(|m| m.iter().map(|&m| m.to_owned()).collect()),
            openrouter_account: account.map(str::to_owned),
            openrouter_model: Some("some/other".into()),
            max_slots: Some(2),
        }
    }

    #[tokio::test]
    async fn creates_lists_and_revokes_keys() {
        let (live, db, dir) = setup().await;
        let output = run(
            &live,
            &db,
            create("My Phone", Some(&["model-b"]), Some("personal")),
        )
        .await
        .unwrap();
        let key = output.lines().last().unwrap().to_owned();
        let snapshot = live.snapshot();
        let created = &snapshot.config().api_keys[1];
        assert_eq!(created.id, "my-phone");
        assert_eq!(created.key_sha256, api_key::hash(&key));
        assert_eq!(created.models, ["model-b"]);
        assert_eq!(created.openrouter_model.as_deref(), Some("some/other"));
        assert_eq!(created.max_slots, Some(2));

        // The key itself is nowhere in the database files.
        for entry in fs::read_dir(dir.path()).unwrap() {
            let bytes = fs::read(entry.unwrap().path()).unwrap();
            assert!(!bytes.windows(key.len()).any(|w| w == key.as_bytes()));
        }

        run(
            &live,
            &db,
            Command::Revoke {
                id: "my-phone".into(),
            },
        )
        .await
        .unwrap();
        run(
            &live,
            &db,
            Command::Revoke {
                id: "laptop".into(),
            },
        )
        .await
        .unwrap();
        assert!(live.snapshot().config().api_keys.iter().all(|k| !k.enabled));
        let list = run(&live, &db, Command::List).await.unwrap();
        assert_eq!(list.matches("revoked").count(), 2, "{list}");
        assert!(list.contains(&key[..8]) && !list.contains(&key[..9]));
    }

    #[tokio::test]
    async fn refuses_unknown_models_accounts_and_ids() {
        let (live, db, _dir) = setup().await;
        for (command, message) in [
            (
                create("a", Some(&["nope"]), None),
                "model nope does not exist",
            ),
            (create("a", None, Some("nope")), "unknown account \"nope\""),
            (
                Command::Revoke { id: "nope".into() },
                "API key nope does not exist",
            ),
        ] {
            let error = run(&live, &db, command).await.unwrap_err();
            assert!(error.to_string().contains(message), "{error}");
        }
        assert_eq!(live.snapshot().config().api_keys.len(), 1);
    }
}
