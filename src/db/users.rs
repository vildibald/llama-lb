//! Users of the web UI.

use std::fmt;

use anyhow::{Context, Result, bail, ensure};
use clap::ValueEnum;
use serde::{Deserialize, Serialize};
use sqlx::{FromRow, SqliteConnection};

use super::{Db, Patch, now_ms};

#[derive(
    Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize, ValueEnum, sqlx::Type,
)]
#[serde(rename_all = "lowercase")]
#[sqlx(rename_all = "lowercase")]
pub enum Role {
    /// Manages everything
    Admin,
    /// Issues API keys within the limits an admin sets, and sees only their own
    #[default]
    Standard,
}

impl fmt::Display for Role {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.pad(match self {
            Self::Admin => "admin",
            Self::Standard => "standard",
        })
    }
}

/// A user, for logging in.
#[derive(Debug, Clone, FromRow)]
pub struct User {
    pub id: i64,
    pub username: String,
    pub password_hash: String,
    pub role: Role,
    /// Part of every session token; raising it ends all sessions of the user.
    pub token_version: i64,
    pub disabled: bool,
    pub created_at: i64,
    pub last_login_at: Option<i64>,
}

/// The part of a user that decides about their API keys.
#[derive(Debug, Clone, PartialEq, Eq, FromRow)]
pub struct UserRow {
    pub id: i64,
    pub username: String,
    pub role: Role,
    pub disabled: bool,
    #[sqlx(json)]
    pub limits: Patch,
}

/// A user that does not exist yet.
#[derive(Debug, Clone)]
pub struct NewUser {
    pub username: String,
    pub password_hash: String,
    pub role: Role,
    pub limits: Patch,
}

/// What is wrong with a username, if anything.
pub fn check_username(username: &str) -> Result<()> {
    ensure!(
        !username.is_empty() && !username.contains(char::is_whitespace),
        "a username cannot be empty or contain spaces"
    );
    Ok(())
}

pub(super) async fn add(db: &mut SqliteConnection, user: &NewUser) -> Result<()> {
    let username = &user.username;
    check_username(username)?;
    let added = sqlx::query(
        "INSERT INTO users (username, password_hash, role, limits, created_at)
         VALUES (?, ?, ?, ?, ?) ON CONFLICT DO NOTHING",
    )
    .bind(username)
    .bind(&user.password_hash)
    .bind(user.role)
    .bind(serde_json::to_string(&user.limits)?)
    .bind(now_ms())
    .execute(db)
    .await
    .context("adding the user")?;
    ensure!(added.rows_affected() == 1, "{username} already exists");
    Ok(())
}

/// Saves everything but the username. Another role or a lock ends the user's sessions.
pub(super) async fn put(db: &mut SqliteConnection, user: &UserRow) -> Result<()> {
    let query = sqlx::query(
        "UPDATE users SET role = ?1, disabled = ?2, limits = ?3,
             token_version = token_version + (role <> ?1 OR ?2)
         WHERE id = ?4",
    )
    .bind(user.role)
    .bind(user.disabled)
    .bind(serde_json::to_string(&user.limits)?)
    .bind(user.id);
    expect_user(&user.username, query.execute(db).await?.rows_affected())
}

/// Deletes a user and, for good, their keys. The rows of the keys stay for the history.
pub(super) async fn remove(db: &mut SqliteConnection, user: &UserRow) -> Result<()> {
    sqlx::query("UPDATE api_keys SET deleted = 1 WHERE user_id = ?")
        .bind(user.id)
        .execute(&mut *db)
        .await
        .context("deleting the keys of the user")?;
    let query = sqlx::query("DELETE FROM users WHERE id = ?").bind(user.id);
    expect_user(&user.username, query.execute(db).await?.rows_affected())
}

pub(super) async fn rows(db: &mut SqliteConnection) -> Result<Vec<UserRow>> {
    sqlx::query_as("SELECT id, username, role, disabled, limits FROM users ORDER BY username")
        .fetch_all(db)
        .await
        .context("reading users")
}

impl Db {
    pub async fn users(&self) -> Result<Vec<User>> {
        sqlx::query_as("SELECT * FROM users ORDER BY username")
            .fetch_all(&self.pool)
            .await
            .context("reading users")
    }

    pub async fn user_by_name(&self, username: &str) -> Result<Option<User>> {
        sqlx::query_as("SELECT * FROM users WHERE username = ?")
            .bind(username)
            .fetch_optional(&self.pool)
            .await
            .context("reading a user")
    }

    pub async fn user_by_id(&self, id: i64) -> Result<Option<User>> {
        sqlx::query_as("SELECT * FROM users WHERE id = ?")
            .bind(id)
            .fetch_optional(&self.pool)
            .await
            .context("reading a user")
    }

    pub async fn note_login(&self, id: i64) -> Result<()> {
        sqlx::query("UPDATE users SET last_login_at = ? WHERE id = ?")
            .bind(now_ms())
            .bind(id)
            .execute(&self.pool)
            .await
            .context("saving the login")?;
        Ok(())
    }

    pub async fn add_user(&self, username: &str, password_hash: &str, role: Role) -> Result<()> {
        let user = NewUser {
            username: username.to_owned(),
            password_hash: password_hash.to_owned(),
            role,
            limits: Patch::new(),
        };
        add(&mut *self.pool.acquire().await?, &user).await
    }

    pub async fn set_password(&self, username: &str, password_hash: &str) -> Result<()> {
        let query = sqlx::query(
            "UPDATE users SET password_hash = ?, token_version = token_version + 1
             WHERE username = ?",
        )
        .bind(password_hash)
        .bind(username);
        expect_user(username, query.execute(&self.pool).await?.rows_affected())
    }

    pub async fn set_user_disabled(&self, username: &str, disabled: bool) -> Result<()> {
        self.edit_user(username, |user| user.disabled = disabled)
            .await
    }

    pub async fn set_user_role(&self, username: &str, role: Role) -> Result<()> {
        self.edit_user(username, |user| user.role = role).await
    }

    async fn edit_user(
        &self,
        username: &str,
        edit: impl FnOnce(&mut UserRow) + Send,
    ) -> Result<()> {
        let mut tx = self.begin_write().await?;
        let mut user = named(&mut tx, username).await?;
        edit(&mut user);
        put(&mut tx, &user).await?;
        tx.commit().await?;
        Ok(())
    }

    pub async fn remove_user(&self, username: &str) -> Result<()> {
        let mut tx = self.begin_write().await?;
        let user = named(&mut tx, username).await?;
        remove(&mut tx, &user).await?;
        tx.commit().await?;
        Ok(())
    }
}

async fn named(db: &mut SqliteConnection, username: &str) -> Result<UserRow> {
    let mut users = rows(db).await?.into_iter();
    users
        .find(|user| user.username == username)
        .with_context(|| no_user(username))
}

fn no_user(username: &str) -> String {
    format!("there is no user {username}")
}

fn expect_user(username: &str, rows: u64) -> Result<()> {
    if rows == 0 {
        bail!(no_user(username));
    }
    Ok(())
}
