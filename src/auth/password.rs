//! Passwords of users.

use anyhow::{Result, anyhow, ensure};
use argon2::{Argon2, PasswordHasher, PasswordVerifier, password_hash::phc::PasswordHash};

const MIN_LENGTH: usize = 12;

/// Hashes with Argon2id. Slow on purpose, so it runs outside the async threads.
pub async fn hash(password: String) -> Result<String> {
    ensure!(
        password.chars().count() >= MIN_LENGTH,
        "the password needs at least {MIN_LENGTH} characters"
    );
    tokio::task::spawn_blocking(move || {
        Argon2::default()
            .hash_password(password.as_bytes())
            .map(|hash| hash.to_string())
            .map_err(|error| anyhow!("hashing the password: {error}"))
    })
    .await?
}

/// False for a wrong password and for an unreadable hash.
pub async fn verify(password: String, hash: String) -> bool {
    tokio::task::spawn_blocking(move || {
        PasswordHash::new(&hash).is_ok_and(|hash| {
            Argon2::default()
                .verify_password(password.as_bytes(), &hash)
                .is_ok()
        })
    })
    .await
    .unwrap_or(false)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn verifies_only_the_right_password() {
        let first = hash("correct horse".into()).await.unwrap();
        assert!(first.starts_with("$argon2id$"));
        assert_ne!(first, hash("correct horse".into()).await.unwrap());
        assert!(verify("correct horse".into(), first.clone()).await);
        assert!(!verify("wrong horse".into(), first).await);
        assert!(!verify("correct horse".into(), "junk".into()).await);
    }

    #[tokio::test]
    async fn rejects_a_short_password() {
        assert!(hash("elevenchars".into()).await.is_err());
        // Characters count, not bytes.
        assert!(hash("ľščťžýáíéôä".into()).await.is_err());
    }
}
