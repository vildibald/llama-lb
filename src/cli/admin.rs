use std::io::{IsTerminal, Write, stdin};

use anyhow::{Context, Result, ensure};
use clap::Subcommand;

use super::{table, time};
use crate::{auth::password, db::Db};

#[derive(Subcommand)]
pub enum Command {
    /// Add an admin; asks for the password, or reads it from a pipe
    Add { username: String },
    /// Change a password and log the user out everywhere
    Passwd { username: String },
    /// Lock a user out
    Disable { username: String },
    /// Let a disabled user in again
    Enable { username: String },
    /// Delete a user
    Remove { username: String },
    /// List all admins
    List,
}

impl Command {
    pub async fn run(self, db: &Db, out: &mut impl Write) -> Result<()> {
        self.run_with(db, out, read_password).await
    }

    async fn run_with(
        self,
        db: &Db,
        out: &mut impl Write,
        read_password: impl Fn() -> Result<String>,
    ) -> Result<()> {
        match self {
            Self::Add { username } => {
                let hash = password::hash(read_password()?).await?;
                db.add_admin(&username, &hash).await?;
                writeln!(out, "added {username}")?;
            }
            Self::Passwd { username } => {
                let hash = password::hash(read_password()?).await?;
                db.set_admin_password(&username, &hash).await?;
                writeln!(out, "changed the password of {username}")?;
            }
            Self::Disable { username } => {
                db.set_admin_disabled(&username, true).await?;
                writeln!(out, "disabled {username}")?;
            }
            Self::Enable { username } => {
                db.set_admin_disabled(&username, false).await?;
                writeln!(out, "enabled {username}")?;
            }
            Self::Remove { username } => {
                db.remove_admin(&username).await?;
                writeln!(out, "removed {username}")?;
            }
            Self::List => {
                let rows: Vec<_> = db
                    .admins()
                    .await?
                    .into_iter()
                    .map(|admin| {
                        let status = if admin.disabled { "disabled" } else { "active" };
                        [
                            admin.username,
                            status.to_owned(),
                            time(Some(admin.created_at)),
                            time(admin.last_login_at),
                        ]
                    })
                    .collect();
                table(out, ["USERNAME", "STATUS", "CREATED", "LAST LOGIN"], &rows)?;
            }
        }
        Ok(())
    }
}

fn read_password() -> Result<String> {
    if !stdin().is_terminal() {
        let mut line = String::new();
        stdin()
            .read_line(&mut line)
            .context("reading the password")?;
        return Ok(line.trim_end_matches(['\r', '\n']).to_owned());
    }
    let first = rpassword::prompt_password("Password: ")?;
    let second = rpassword::prompt_password("Repeat the password: ")?;
    ensure!(first == second, "the passwords differ");
    Ok(first)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::{Admin, testing::temp_db};

    const PASSWORD: &str = "a long password";

    async fn run(db: &Db, command: Command) -> Result<String> {
        let mut out = Vec::new();
        command
            .run_with(db, &mut out, || Ok(PASSWORD.to_owned()))
            .await?;
        Ok(String::from_utf8(out)?)
    }

    async fn only_admin(db: &Db) -> Admin {
        let mut admins = db.admins().await.unwrap();
        assert_eq!(admins.len(), 1);
        admins.remove(0)
    }

    #[tokio::test]
    async fn manages_admins() {
        let (db, _dir) = temp_db().await;
        let username = || "viliam".to_owned();
        run(
            &db,
            Command::Add {
                username: username(),
            },
        )
        .await
        .unwrap();
        let admin = only_admin(&db).await;
        assert!(password::verify(PASSWORD.into(), admin.password_hash.clone()).await);
        assert_eq!((admin.token_version, admin.disabled), (0, false));

        run(
            &db,
            Command::Passwd {
                username: username(),
            },
        )
        .await
        .unwrap();
        assert_eq!(only_admin(&db).await.token_version, 1);
        run(
            &db,
            Command::Disable {
                username: username(),
            },
        )
        .await
        .unwrap();
        let admin = only_admin(&db).await;
        assert_eq!((admin.token_version, admin.disabled), (2, true));
        assert!(run(&db, Command::List).await.unwrap().contains("disabled"));
        // Enabling does not bring old sessions back.
        run(
            &db,
            Command::Enable {
                username: username(),
            },
        )
        .await
        .unwrap();
        let admin = only_admin(&db).await;
        assert_eq!((admin.token_version, admin.disabled), (2, false));

        run(
            &db,
            Command::Remove {
                username: username(),
            },
        )
        .await
        .unwrap();
        run(
            &db,
            Command::Add {
                username: username(),
            },
        )
        .await
        .unwrap();
        assert_ne!(only_admin(&db).await.id, admin.id);
    }

    #[tokio::test]
    async fn refuses_duplicates_unknown_users_and_bad_names() {
        let (db, _dir) = temp_db().await;
        for username in ["", "two words"] {
            let username = username.to_owned();
            assert!(run(&db, Command::Add { username }).await.is_err());
        }
        run(
            &db,
            Command::Add {
                username: "a".into(),
            },
        )
        .await
        .unwrap();
        assert!(
            run(
                &db,
                Command::Add {
                    username: "a".into()
                }
            )
            .await
            .is_err()
        );
        for command in [
            Command::Passwd {
                username: "b".into(),
            },
            Command::Disable {
                username: "b".into(),
            },
            Command::Remove {
                username: "b".into(),
            },
        ] {
            let error = run(&db, command).await.unwrap_err();
            assert_eq!(error.to_string(), "there is no admin user b");
        }
    }
}
