use std::io::{IsTerminal, Write, stdin};

use anyhow::{Context, Result, ensure};
use clap::Subcommand;

use super::{table, time};
use crate::{
    auth::password,
    db::{Db, Role},
};

#[derive(Subcommand)]
pub enum Command {
    /// Add a user; asks for the password, or reads it from a pipe
    Add {
        username: String,
        #[arg(long, value_enum, default_value_t = Role::Admin)]
        role: Role,
    },
    /// Change the role of a user and log them out everywhere
    Role { username: String, role: Role },
    /// Change a password and log the user out everywhere
    Passwd { username: String },
    /// Let a user of the single sign-on log in with a password again, and log them out everywhere
    Unlink { username: String },
    /// Lock a user out and stop their API keys
    Disable { username: String },
    /// Let a disabled user in again
    Enable { username: String },
    /// Delete a user and their API keys
    Remove { username: String },
    /// List all users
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
            Self::Add { username, role } => {
                let hash = password::hash(read_password()?).await?;
                db.add_user(&username, &hash, role).await?;
                writeln!(out, "added {username}")?;
            }
            Self::Passwd { username } => {
                let hash = password::hash(read_password()?).await?;
                db.set_password(&username, &hash).await?;
                writeln!(out, "changed the password of {username}")?;
            }
            Self::Role { username, role } => {
                db.set_user_role(&username, role).await?;
                writeln!(out, "{username} is {role} now")?;
            }
            Self::Unlink { username } => {
                let hash = password::hash(read_password()?).await?;
                db.unlink_user(&username, &hash).await?;
                writeln!(out, "{username} logs in with the new password now")?;
            }
            Self::Disable { username } => {
                db.set_user_disabled(&username, true).await?;
                writeln!(out, "disabled {username}")?;
            }
            Self::Enable { username } => {
                db.set_user_disabled(&username, false).await?;
                writeln!(out, "enabled {username}")?;
            }
            Self::Remove { username } => {
                db.remove_user(&username).await?;
                writeln!(out, "removed {username}")?;
            }
            Self::List => {
                let rows: Vec<_> = db
                    .users()
                    .await?
                    .into_iter()
                    .map(|user| {
                        let status = if user.disabled { "disabled" } else { "active" };
                        let login = if user.is_sso() { "sso" } else { "password" };
                        [
                            user.username,
                            user.role.to_string(),
                            status.to_owned(),
                            login.to_owned(),
                            time(Some(user.created_at)),
                            time(user.last_login_at),
                        ]
                    })
                    .collect();
                table(
                    out,
                    [
                        "USERNAME",
                        "ROLE",
                        "STATUS",
                        "LOGIN",
                        "CREATED",
                        "LAST LOGIN",
                    ],
                    &rows,
                )?;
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
    use crate::db::{User, testing::temp_db};

    const PASSWORD: &str = "a long password";

    async fn run(db: &Db, command: Command) -> Result<String> {
        let mut out = Vec::new();
        command
            .run_with(db, &mut out, || Ok(PASSWORD.to_owned()))
            .await?;
        Ok(String::from_utf8(out)?)
    }

    async fn only_admin(db: &Db) -> User {
        let mut admins = db.users().await.unwrap();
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
                role: Role::Admin,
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
                role: Role::Admin,
            },
        )
        .await
        .unwrap();
        assert_ne!(only_admin(&db).await.id, admin.id);
    }

    #[tokio::test]
    async fn unlink_brings_a_user_of_the_single_sign_on_back() {
        let (db, _dir) = temp_db().await;
        db.add_user("viliam", "h", Role::Admin).await.unwrap();
        let account = crate::db::Account {
            issuer: "https://auth.example/".into(),
            sub: "1".into(),
        };
        let id = only_admin(&db).await.id;
        db.link_user(id, Some(&account)).await.unwrap();
        db.finish_move(id).await.unwrap();
        assert!(only_admin(&db).await.is_sso());
        let username = || "viliam".to_owned();
        for refused in [
            Command::Passwd {
                username: username(),
            },
            Command::Role {
                username: username(),
                role: Role::Standard,
            },
        ] {
            let error = run(&db, refused).await.unwrap_err().to_string();
            assert!(error.contains("admin unlink"), "{error}");
        }
        assert!(run(&db, Command::List).await.unwrap().contains("sso"));

        let command = Command::Unlink {
            username: username(),
        };
        run(&db, command).await.unwrap();
        let user = only_admin(&db).await;
        assert_eq!((user.oidc_sub, user.token_version), (None, 2));
        assert!(password::verify(PASSWORD.into(), user.password_hash).await);
    }

    #[tokio::test]
    async fn changes_the_role_and_ends_the_sessions() {
        let (db, _dir) = temp_db().await;
        let username = || "bob".to_owned();
        let add = Command::Add {
            username: username(),
            role: Role::Standard,
        };
        run(&db, add).await.unwrap();
        assert!(run(&db, Command::List).await.unwrap().contains("standard"));
        let command = Command::Role {
            username: username(),
            role: Role::Admin,
        };
        run(&db, command).await.unwrap();
        let user = only_admin(&db).await;
        assert_eq!((user.role, user.token_version), (Role::Admin, 1));
    }

    #[tokio::test]
    async fn refuses_duplicates_unknown_users_and_bad_names() {
        let (db, _dir) = temp_db().await;
        for username in ["", "two words"] {
            let username = username.to_owned();
            assert!(
                run(
                    &db,
                    Command::Add {
                        username,
                        role: Role::Admin
                    }
                )
                .await
                .is_err()
            );
        }
        run(
            &db,
            Command::Add {
                username: "a".into(),
                role: Role::Admin,
            },
        )
        .await
        .unwrap();
        assert!(
            run(
                &db,
                Command::Add {
                    username: "a".into(),
                    role: Role::Admin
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
            assert_eq!(error.to_string(), "there is no user b");
        }
    }
}
