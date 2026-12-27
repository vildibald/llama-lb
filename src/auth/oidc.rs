//! Login at an OIDC provider, with the authorization code flow and PKCE.

use std::{fmt, time::Duration};

use anyhow::{Context, Result, anyhow, bail, ensure};
use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use jsonwebtoken::{Algorithm, DecodingKey, Validation, decode, decode_header, jwk::Jwk};
use rand::{RngExt, distr::Alphanumeric};
use reqwest::{StatusCode, redirect::Policy};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::Value;
use sha2::{Digest, Sha256};
use tokio::{sync::Mutex, time::Instant};
use url::{Url, form_urlencoded};

use super::rauthy::Rauthy;
use crate::{
    api::OidcCallbackQuery,
    config::{Config, Oidc, Secret},
    crypto::Keys,
    db::{Account, now_ms},
};

/// How long a user may take to log in at the provider.
pub const LOGIN_SECS: i64 = 600;
const TIMEOUT: Duration = Duration::from_secs(10);
/// Tokens with made-up key ids must not make this server ask the provider all the time.
const KEYS_INTERVAL: Duration = Duration::from_mins(1);
/// Binds an encrypted login to its purpose, see [`Keys::encrypt`].
const PURPOSE: &str = "oidc login";

pub struct Provider {
    pub config: Oidc,
    /// For moving users there, if that is configured.
    pub rauthy: Option<Rauthy>,
    redirect_uri: String,
    http: reqwest::Client,
    /// Unset until the first login, so that this server also starts without the provider.
    discovered: Mutex<Option<Discovered>>,
}

#[derive(Clone)]
struct Discovered {
    metadata: Metadata,
    keys: Vec<Jwk>,
    fetched: Instant,
}

#[derive(Clone, Deserialize)]
struct Metadata {
    issuer: String,
    authorization_endpoint: Url,
    token_endpoint: Url,
    jwks_uri: Url,
}

/// A login that has begun. The browser keeps it, encrypted, until it comes back.
#[derive(Debug, Serialize, Deserialize)]
pub struct Pending {
    state: String,
    nonce: String,
    verifier: String,
    /// The user who connects their account, if this is not a plain login.
    pub connect: Option<i64>,
    exp: i64,
}

/// Who has logged in.
#[derive(Debug, PartialEq, Eq)]
pub struct Identity {
    pub account: Account,
    pub username: Option<String>,
    pub roles: Vec<String>,
}

#[derive(Deserialize)]
struct IdClaims {
    iss: String,
    sub: String,
    nonce: Option<String>,
    azp: Option<String>,
    preferred_username: Option<String>,
    email: Option<String>,
    #[serde(default)]
    roles: Vec<String>,
}

impl fmt::Debug for Provider {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Provider")
            .field("config", &self.config)
            .finish_non_exhaustive()
    }
}

impl Provider {
    pub fn from_config(config: &Config) -> Result<Option<Self>> {
        let Some(oidc) = config.oidc.clone() else {
            return Ok(None);
        };
        let public_url = config.server.public_url.as_deref().unwrap_or_default();
        let http = reqwest::Client::builder()
            .timeout(TIMEOUT)
            // The secrets in these requests are for the configured server only.
            .redirect(Policy::none())
            .build()
            .context("creating the HTTP client for single sign-on")?;
        let rauthy = oidc
            .rauthy_api_key()
            .map(|key| Rauthy::new(http.clone(), &oidc.issuer, key.clone()));
        Ok(Some(Self {
            redirect_uri: format!(
                "{}/admin/api/oidc-callback",
                public_url.trim_end_matches('/')
            ),
            rauthy,
            config: oidc,
            http,
            discovered: Mutex::default(),
        }))
    }

    /// Begins a login: where to send the browser, and what it has to bring back.
    pub async fn begin(&self, connect: Option<i64>) -> Result<(Url, Pending)> {
        let mut url = self.metadata().await?.authorization_endpoint;
        let pending = Pending {
            state: random(),
            nonce: random(),
            verifier: random(),
            connect,
            exp: now_ms() / 1000 + LOGIN_SECS,
        };
        let challenge = URL_SAFE_NO_PAD.encode(Sha256::digest(&pending.verifier));
        url.query_pairs_mut()
            .append_pair("response_type", "code")
            .append_pair("client_id", &self.config.client_id)
            .append_pair("redirect_uri", &self.redirect_uri)
            .append_pair("scope", "openid profile email")
            .append_pair("state", &pending.state)
            .append_pair("nonce", &pending.nonce)
            .append_pair("code_challenge", &challenge)
            .append_pair("code_challenge_method", "S256");
        Ok((url, pending))
    }

    /// Ends a login: checks what the browser brought back and asks the provider who it is.
    pub async fn finish(&self, pending: &Pending, callback: OidcCallbackQuery) -> Result<Identity> {
        ensure!(
            callback.state.as_deref() == Some(&pending.state),
            "the state differs"
        );
        if let Some(error) = callback.error {
            bail!("the provider answered {error:?}");
        }
        let code = callback.code.context("the code is missing")?;
        let metadata = self.metadata().await?;
        // A code of another provider must not be given to this one.
        ensure!(
            callback.iss.is_none_or(|issuer| issuer == metadata.issuer),
            "the answer is from another issuer"
        );
        let token = self.redeem(&metadata, &code, &pending.verifier).await?;
        let clients = std::slice::from_ref(&self.config.client_id);
        self.verify(&token, clients, Some(&pending.nonce)).await
    }

    /// Checks an ID token that another client got from the provider, for a login which it began.
    pub async fn accept(&self, token: &str) -> Result<Identity> {
        self.verify(token, &self.config.token_clients, None).await
    }

    /// Changes the code into an ID token.
    async fn redeem(&self, metadata: &Metadata, code: &str, verifier: &str) -> Result<String> {
        #[derive(Deserialize)]
        struct Tokens {
            id_token: String,
        }
        let body = form_urlencoded::Serializer::new(String::new())
            .append_pair("grant_type", "authorization_code")
            .append_pair("code", code)
            .append_pair("redirect_uri", &self.redirect_uri)
            .append_pair("client_id", &self.config.client_id)
            .append_pair("client_secret", self.config.client_secret.expose())
            .append_pair("code_verifier", verifier)
            .finish();
        let request = self
            .http
            .post(metadata.token_endpoint.clone())
            .header("content-type", "application/x-www-form-urlencoded")
            .body(body);
        let tokens: Tokens = json(request).await.context("getting the tokens")?;
        Ok(tokens.id_token)
    }

    /// `clients` are those that the token may be for. Without a `nonce`, any is right.
    async fn verify(
        &self,
        token: &str,
        clients: &[String],
        nonce: Option<&str>,
    ) -> Result<Identity> {
        let header = decode_header(token).context("reading the ID token")?;
        // The key of a symmetric signature would be the client secret or, worse, a public key.
        ensure!(
            !matches!(
                header.alg,
                Algorithm::HS256 | Algorithm::HS384 | Algorithm::HS512
            ),
            "the ID token is not signed with a key pair"
        );
        let (metadata, key) = self.key(header.kid.as_deref()).await?;
        let mut validation = Validation::new(header.alg);
        validation.set_issuer(&[&metadata.issuer]);
        validation.set_audience(clients);
        validation.set_required_spec_claims(&["exp", "iss", "aud", "sub"]);
        validation.validate_nbf = true;
        let claims = decode::<IdClaims>(token, &DecodingKey::from_jwk(&key)?, &validation)
            .context("checking the ID token")?
            .claims;
        // Only the client that began a login knows its nonce. But there must be one, because it
        // tells ID tokens from access tokens, which clients pass on to other servers.
        let known = claims.nonce.as_deref().context("the nonce is missing")?;
        ensure!(
            nonce.is_none_or(|expected| known == expected),
            "the nonce differs"
        );
        ensure!(
            claims.azp.is_none_or(|azp| clients.contains(&azp)),
            "the ID token is for another client"
        );
        ensure!(!claims.sub.is_empty(), "the ID token names nobody");
        Ok(Identity {
            account: Account {
                issuer: claims.iss,
                sub: claims.sub,
            },
            username: claims.preferred_username.or(claims.email),
            roles: claims.roles,
        })
    }

    /// The issuer exactly as in the tokens.
    pub async fn issuer(&self) -> Result<String> {
        Ok(self.metadata().await?.issuer)
    }

    async fn metadata(&self) -> Result<Metadata> {
        let mut discovered = self.discovered.lock().await;
        if let Some(discovered) = &*discovered {
            return Ok(discovered.metadata.clone());
        }
        let found = self.discover().await?;
        let metadata = found.metadata.clone();
        *discovered = Some(found);
        drop(discovered);
        Ok(metadata)
    }

    /// The key that signed a token. An unknown one can be new, so the keys are read again then.
    async fn key(&self, kid: Option<&str>) -> Result<(Metadata, Jwk)> {
        let mut discovered = self.discovered.lock().await;
        let known = discovered.as_ref().and_then(|d| d.find(kid));
        if let Some(found) = known {
            return Ok(found);
        }
        let is_recent = |d: &Discovered| d.fetched.elapsed() < KEYS_INTERVAL;
        if !discovered.as_ref().is_some_and(is_recent) {
            *discovered = Some(self.discover().await?);
        }
        let found = discovered.as_ref().and_then(|d| d.find(kid));
        drop(discovered);
        found.context("the ID token is signed with an unknown key")
    }

    /// Makes the keys old enough to be read again.
    #[cfg(test)]
    pub async fn age_keys(&self) {
        if let Some(discovered) = &mut *self.discovered.lock().await {
            discovered.fetched = Instant::now().checked_sub(KEYS_INTERVAL).unwrap();
        }
    }

    async fn discover(&self) -> Result<Discovered> {
        #[derive(Deserialize)]
        struct KeySet {
            keys: Vec<Value>,
        }

        let issuer = self.config.issuer.trim_end_matches('/');
        let url = format!("{issuer}/.well-known/openid-configuration");
        let metadata: Metadata = json(self.http.get(&url))
            .await
            .with_context(|| format!("reading {url}"))?;
        ensure!(
            metadata.issuer.trim_end_matches('/') == issuer,
            "{url} is about the issuer {:?}",
            metadata.issuer
        );
        let set: KeySet = json(self.http.get(metadata.jwks_uri.clone()))
            .await
            .context("reading the keys of the provider")?;
        // Keys of a kind that is not known here are for other clients.
        let keys = set.keys.into_iter();
        let keys = keys.filter_map(|key| serde_json::from_value(key).ok());
        Ok(Discovered {
            metadata,
            keys: keys.collect(),
            fetched: Instant::now(),
        })
    }
}

impl Discovered {
    fn find(&self, kid: Option<&str>) -> Option<(Metadata, Jwk)> {
        let key = match (kid, &self.keys[..]) {
            (Some(kid), keys) => keys
                .iter()
                .find(|key| key.common.key_id.as_deref() == Some(kid))?,
            (None, [key]) => key,
            (None, _) => return None,
        };
        Some((self.metadata.clone(), key.clone()))
    }
}

impl Pending {
    pub fn seal(&self, keys: &Keys) -> Result<String> {
        let text = Secret::new(serde_json::to_string(self)?);
        Ok(URL_SAFE_NO_PAD.encode(keys.encrypt(PURPOSE, &text)?))
    }

    /// None for a login that was changed, made up or took too long.
    pub fn open(sealed: &str, keys: &Keys) -> Option<Self> {
        let sealed = URL_SAFE_NO_PAD.decode(sealed).ok()?;
        let text = keys.decrypt(PURPOSE, &sealed).ok()?;
        let pending: Self = serde_json::from_str(text.expose()).ok()?;
        (pending.exp > now_ms() / 1000).then_some(pending)
    }
}

/// 43 characters are 256 bits, and the least that PKCE allows.
fn random() -> String {
    rand::rng()
        .sample_iter(Alphanumeric)
        .take(43)
        .map(char::from)
        .collect()
}

async fn json<T: DeserializeOwned>(request: reqwest::RequestBuilder) -> Result<T> {
    let response = request.send().await?;
    let status = response.status();
    let body = response.bytes().await?;
    if status != StatusCode::OK {
        // Errors have no secrets in them, but tokens could be in an unexpected success.
        let text = String::from_utf8_lossy(&body);
        let text: String = text.chars().take(300).collect();
        return Err(anyhow!("{status}: {text}"));
    }
    serde_json::from_slice(&body).context("reading the answer")
}
