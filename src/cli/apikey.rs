use std::io::Write;

use anyhow::{Result, bail};
use clap::Subcommand;
use serde_json::json;

use super::{table, time};
use crate::{
    auth::api_key,
    config::Config,
    db::{ApiKeyRow, Change, Db, Patch},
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
            } => {
                let config = &live.snapshot().merged.config;
                let mut patch = Patch::new();
                patch.insert("name".into(), json!(name));
                if let Some(models) = models {
                    check_models(config, &models)?;
                    patch.insert("models".into(), json!(models));
                }
                if let Some(account) = openrouter_account {
                    patch.insert("openrouter_account".into(), json!(account));
                }
                if let Some(model) = openrouter_model {
                    patch.insert("openrouter_model".into(), json!(model));
                }
                let taken: Vec<_> = stored_ids(db).await?;
                let id = new_id(&name, |id| {
                    taken.iter().any(|t| t == id) || config.api_keys.iter().any(|k| k.id == id)
                });
                let key = api_key::generate();
                live.change(&[Change::PutKey(ApiKeyRow {
                    id: id.clone(),
                    key_sha256: Some(api_key::hash(&key)),
                    key_prefix: Some(api_key::display_prefix(&key)),
                    patch,
                    ..ApiKeyRow::default()
                })])
                .await?;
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
                            row.and_then(|r| r.key_prefix.clone())
                                .map_or_else(|| "-".to_owned(), |prefix| prefix + "…"),
                            key.models.join(","),
                            if key.enabled { "active" } else { "revoked" }.to_owned(),
                            time(row.and_then(|r| r.last_used_at)),
                        ]
                    })
                    .collect();
                table(
                    out,
                    ["ID", "NAME", "KEY", "MODELS", "STATUS", "LAST USED"],
                    &rows,
                )?;
            }
            Self::Revoke { id } => {
                if !live.snapshot().config().api_keys.iter().any(|k| k.id == id) {
                    bail!("there is no API key {id}");
                }
                let mut row = db
                    .stored_config()
                    .await?
                    .api_keys
                    .into_iter()
                    .find(|row| row.id == id)
                    .unwrap_or_else(|| ApiKeyRow {
                        id: id.clone(),
                        ..ApiKeyRow::default()
                    });
                row.patch.insert("enabled".into(), json!(false));
                live.change(&[Change::PutKey(row)]).await?;
                writeln!(out, "revoked {id}")?;
            }
        }
        Ok(())
    }
}

/// Ids of all stored keys, including deleted ones, whose history must not go to a new key.
async fn stored_ids(db: &Db) -> Result<Vec<String>> {
    let rows = db.stored_config().await?.api_keys;
    Ok(rows.into_iter().map(|row| row.id).collect())
}

fn check_models(config: &Config, models: &[String]) -> Result<()> {
    for model in models {
        if model != "*" && !config.models.iter().any(|m| m.name == *model) {
            bail!("there is no model {model}");
        }
    }
    Ok(())
}

/// A readable id from the key's name, with a number when it is taken.
pub fn new_id(name: &str, taken: impl Fn(&str) -> bool) -> String {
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
    use std::{fs, path::PathBuf};

    use tempfile::TempDir;

    use super::*;
    use crate::{config, db::testing::temp_db};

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
            (create("a", Some(&["nope"]), None), "there is no model nope"),
            (create("a", None, Some("nope")), "unknown account \"nope\""),
            (
                Command::Revoke { id: "nope".into() },
                "there is no API key nope",
            ),
        ] {
            let error = run(&live, &db, command).await.unwrap_err();
            assert!(error.to_string().contains(message), "{error}");
        }
        assert_eq!(live.snapshot().config().api_keys.len(), 1);
    }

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
