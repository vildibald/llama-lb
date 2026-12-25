//! The part of Rauthy's own API that manages accounts. Everything else is OIDC.

use anyhow::{Context, Result, anyhow};
use reqwest::{Method, StatusCode, header};
use serde::{Deserialize, de::DeserializeOwned};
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

/// An account with what is needed to add its user here.
#[derive(Debug, Deserialize)]
pub struct Profile {
    pub id: String,
    pub email: String,
    pub roles: Vec<String>,
    pub enabled: bool,
    #[serde(default)]
    pub user_values: Option<UserValues>,
}

#[derive(Debug, Deserialize)]
pub struct UserValues {
    pub preferred_username: Option<String>,
}

impl Profile {
    /// The name a login of this account would have here.
    pub fn username(&self) -> &str {
        let values = self.user_values.as_ref();
        values
            .and_then(|values| values.preferred_username.as_deref())
            .unwrap_or(&self.email)
    }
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

    /// The ids of all accounts. Rauthy answers in pages when there are many.
    pub async fn ids(&self) -> Result<Vec<String>, RauthyError> {
        #[derive(Deserialize)]
        struct Listed {
            id: String,
        }
        let mut ids = Vec::new();
        let mut path = "users".to_owned();
        loop {
            let response = self.request(Method::GET, &path).send().await;
            let response = response.context("asking Rauthy")?;
            let status = response.status();
            let next = response.headers().get("x-continuation-token");
            let next = next.and_then(|token| token.to_str().ok()).map(encode);
            let body = response.bytes().await.context("asking Rauthy")?;
            if status != StatusCode::OK && status != StatusCode::PARTIAL_CONTENT {
                return Err(anyhow!("Rauthy answered {status} to the list of accounts").into());
            }
            let page: Vec<Listed> =
                serde_json::from_slice(&body).context("reading the answer of Rauthy")?;
            let is_empty = page.is_empty();
            ids.extend(page.into_iter().map(|user| user.id));
            match next {
                Some(token) if status == StatusCode::PARTIAL_CONTENT && !is_empty => {
                    path = format!("users?continuation_token={token}");
                }
                _ => return Ok(ids),
            }
        }
    }

    pub async fn profile(&self, id: &str) -> Result<Profile, RauthyError> {
        let path = format!("users/{}", encode(id));
        parse(self.send(Method::GET, &path, None).await?)
    }

    /// Replaces the roles of an account, and nothing else.
    pub async fn set_roles(&self, id: &str, roles: &[String]) -> Result<(), RauthyError> {
        let path = format!("users/{}", encode(id));
        let patch = json!({"put": [{"key": "roles", "value": roles}], "del": []});
        let answer = self.send(Method::PATCH, &path, Some(&patch)).await?;
        parse::<RauthyUser>(answer).map(drop)
    }

    pub async fn delete(&self, id: &str) -> Result<(), RauthyError> {
        let path = format!("users/{}", encode(id));
        let (status, _) = self.send(Method::DELETE, &path, None).await?;
        if status.is_success() {
            return Ok(());
        }
        Err(anyhow!("Rauthy answered {status} to deleting an account").into())
    }

    async fn has_email(&self, email: &str) -> Result<bool, RauthyError> {
        let path = format!("users/email/{}", encode(email));
        let (status, _) = self.send(Method::GET, &path, None).await?;
        Ok(status == StatusCode::OK)
    }

    async fn send(
        &self,
        method: Method,
        path: &str,
        body: Option<&Value>,
    ) -> Result<(StatusCode, Vec<u8>), RauthyError> {
        let mut request = self.request(method, path);
        if let Some(body) = body {
            request = request.json(body);
        }
        let response = request.send().await.context("asking Rauthy")?;
        let status = response.status();
        let body = response.bytes().await.context("asking Rauthy")?;
        Ok((status, body.to_vec()))
    }

    fn request(&self, method: Method, path: &str) -> reqwest::RequestBuilder {
        self.http
            .request(method, format!("{}/{path}", self.base))
            .header(
                header::AUTHORIZATION,
                format!("API-Key {}", self.api_key.expose()),
            )
    }
}

fn encode(part: &str) -> String {
    byte_serialize(part.as_bytes()).collect()
}

fn parse<T: DeserializeOwned>((status, body): (StatusCode, Vec<u8>)) -> Result<T, RauthyError> {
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
