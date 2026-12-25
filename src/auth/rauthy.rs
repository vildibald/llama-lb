//! The part of Rauthy's own API that moves users there. Everything else is OIDC.

use anyhow::{Context, Result, anyhow};
use reqwest::{Method, StatusCode, header};
use serde::Deserialize;
use serde_json::{Value, json};
use url::form_urlencoded::byte_serialize;

use crate::config::Secret;

pub struct Rauthy {
    http: reqwest::Client,
    /// The API is below the issuer, without a slash at the end.
    base: String,
    api_key: Secret,
}

/// A user as Rauthy stored it.
#[derive(Debug, Deserialize)]
pub struct RauthyUser {
    pub id: String,
    pub roles: Vec<String>,
}

#[derive(Debug, thiserror::Error)]
pub enum RauthyError {
    /// There is an account with this email already.
    #[error("the email is taken")]
    Exists,
    #[error("the account does not exist")]
    Missing,
    /// Something is wrong with the input, such as a password that is too short.
    #[error("{0}")]
    Refused(String),
    #[error(transparent)]
    Other(#[from] anyhow::Error),
}

impl Rauthy {
    pub fn new(http: reqwest::Client, issuer: &str, api_key: Secret) -> Self {
        Self {
            http,
            base: issuer.trim_end_matches('/').to_owned(),
            api_key,
        }
    }

    /// Creates an account that has no password yet.
    pub async fn create(
        &self,
        email: &str,
        username: &str,
        role: &str,
    ) -> Result<RauthyUser, RauthyError> {
        let mut user = json!({
            "email": email,
            "given_name": given_name(username),
            "language": "en",
            "roles": [role],
        });
        if is_username(username) {
            user["preferred_username"] = json!(username);
        }
        let mut answer = self.send(Method::POST, "users", Some(&user)).await?;
        if answer.0 != StatusCode::OK {
            if self.has_email(email).await? {
                return Err(RauthyError::Exists);
            }
            // The username may be taken or forbidden. It is only shown there, so do without it.
            if let Some(user) = user.as_object_mut()
                && user.shift_remove("preferred_username").is_some()
            {
                answer = self.send(Method::POST, "users", Some(&json!(user))).await?;
            }
        }
        parse(answer)
    }

    /// Sets the password, and everything else once more.
    pub async fn set_password(
        &self,
        id: &str,
        email: &str,
        username: &str,
        role: &str,
        password: &str,
    ) -> Result<RauthyUser, RauthyError> {
        let user = json!({
            "email": email,
            "given_name": given_name(username),
            "roles": [role],
            "enabled": true,
            // Nobody has checked it.
            "email_verified": false,
            "password": password,
        });
        parse(
            self.send(Method::PUT, &format!("users/{id}"), Some(&user))
                .await?,
        )
    }

    async fn has_email(&self, email: &str) -> Result<bool, RauthyError> {
        let email: String = byte_serialize(email.as_bytes()).collect();
        let path = format!("users/email/{email}");
        let (status, _) = self.send(Method::GET, &path, None).await?;
        Ok(status == StatusCode::OK)
    }

    async fn send(
        &self,
        method: Method,
        path: &str,
        body: Option<&Value>,
    ) -> Result<(StatusCode, Vec<u8>), RauthyError> {
        let mut request = self
            .http
            .request(method, format!("{}/{path}", self.base))
            .header(
                header::AUTHORIZATION,
                format!("API-Key {}", self.api_key.expose()),
            );
        if let Some(body) = body {
            request = request.json(body);
        }
        let response = request.send().await.context("asking Rauthy")?;
        let status = response.status();
        let body = response.bytes().await.context("asking Rauthy")?;
        Ok((status, body.to_vec()))
    }
}

fn parse((status, body): (StatusCode, Vec<u8>)) -> Result<RauthyUser, RauthyError> {
    if status == StatusCode::OK {
        let user = serde_json::from_slice(&body).context("reading the answer of Rauthy")?;
        return Ok(user);
    }
    let error: Value = serde_json::from_slice(&body).unwrap_or_default();
    let message = error["message"].as_str().unwrap_or_default().to_owned();
    match status {
        StatusCode::NOT_FOUND => Err(RauthyError::Missing),
        StatusCode::BAD_REQUEST | StatusCode::NOT_ACCEPTABLE => Err(RauthyError::Refused(message)),
        _ => Err(anyhow!("Rauthy answered {status}: {message}").into()),
    }
}

/// Rauthy's default rule for usernames.
fn is_username(name: &str) -> bool {
    let is_end = |c: Option<char>| c.is_some_and(|c| c.is_ascii_alphanumeric());
    name.len() >= 2
        && is_end(name.chars().next())
        && is_end(name.chars().next_back())
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '.'))
}

/// Rauthy asks for a name by default, and llama-lb knows only the username.
fn given_name(username: &str) -> String {
    let name: String = username
        .chars()
        .filter(|c| c.is_alphanumeric() || matches!(c, '\'' | '.' | '-'))
        .take(32)
        .collect();
    if name.is_empty() {
        "User".to_owned()
    } else {
        name
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sends_only_names_that_rauthy_takes() {
        for name in ["viliam", "a.b-c", "A1"] {
            assert!(is_username(name), "{name}");
        }
        for name in ["", "a", "-ab", "ab.", "a_b", "ľubo", "a@b.example"] {
            assert!(!is_username(name), "{name}");
        }
        assert_eq!(given_name("ľubo_k@home"), "ľubokhome");
        assert_eq!(given_name("___"), "User");
        assert_eq!(given_name(&"x".repeat(40)).len(), 32);
    }
}
