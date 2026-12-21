//! Admin users.

use anyhow::{Context, Result, bail, ensure};
use sqlx::FromRow;

use super::{Db, now_ms};

#[derive(Debug, Clone, FromRow)]
pub struct Admin {
    pub id: i64,
    pub username: String,
    pub password_hash: String,
    /// Part of every session token; raising it ends all sessions of the user.
    pub token_version: i64,
    pub disabled: bool,
    pub created_at: i64,
    pub last_login_at: Option<i64>,
}

impl Db {
    pub async fn admins(&self) -> Result<Vec<Admin>> {
        sqlx::query_as("SELECT * FROM admin_users ORDER BY username")
            .fetch_all(&self.pool)
            .await
            .context("reading admin users")
    }

    pub async fn admin_by_name(&self, username: &str) -> Result<Option<Admin>> {
        sqlx::query_as("SELECT * FROM admin_users WHERE username = ?")
            .bind(username)
            .fetch_optional(&self.pool)
            .await
            .context("reading an admin user")
    }

    pub async fn admin_by_id(&self, id: i64) -> Result<Option<Admin>> {
        sqlx::query_as("SELECT * FROM admin_users WHERE id = ?")
            .bind(id)
            .fetch_optional(&self.pool)
            .await
            .context("reading an admin user")
    }

    pub async fn note_login(&self, id: i64) -> Result<()> {
        sqlx::query("UPDATE admin_users SET last_login_at = ? WHERE id = ?")
            .bind(now_ms())
            .bind(id)
            .execute(&self.pool)
            .await
            .context("saving the login")?;
        Ok(())
    }

    pub async fn add_admin(&self, username: &str, password_hash: &str) -> Result<()> {
        ensure!(
            !username.is_empty() && !username.contains(char::is_whitespace),
            "a username cannot be empty or contain spaces"
        );
        let added = sqlx::query(
            "INSERT INTO admin_users (username, password_hash, created_at) VALUES (?, ?, ?)
             ON CONFLICT DO NOTHING",
        )
        .bind(username)
        .bind(password_hash)
        .bind(now_ms())
        .execute(&self.pool)
        .await
        .context("adding the admin user")?;
        ensure!(added.rows_affected() == 1, "{username} already exists");
        Ok(())
    }

    pub async fn set_admin_password(&self, username: &str, password_hash: &str) -> Result<()> {
        let query = sqlx::query(
            "UPDATE admin_users SET password_hash = ?, token_version = token_version + 1
             WHERE username = ?",
        )
        .bind(password_hash)
        .bind(username);
        expect_user(username, query.execute(&self.pool).await?.rows_affected())
    }

    pub async fn set_admin_disabled(&self, username: &str, disabled: bool) -> Result<()> {
        let query = sqlx::query(
            "UPDATE admin_users SET disabled = ?1, token_version = token_version + ?1
             WHERE username = ?2",
        )
        .bind(disabled)
        .bind(username);
        expect_user(username, query.execute(&self.pool).await?.rows_affected())
    }

    pub async fn remove_admin(&self, username: &str) -> Result<()> {
        let query = sqlx::query("DELETE FROM admin_users WHERE username = ?").bind(username);
        expect_user(username, query.execute(&self.pool).await?.rows_affected())
    }
}

fn expect_user(username: &str, rows: u64) -> Result<()> {
    if rows == 0 {
        bail!("there is no admin user {username}");
    }
    Ok(())
}
