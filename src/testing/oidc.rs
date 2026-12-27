//! An OIDC provider with the part of Rauthy's API that moves users.

use std::{
    collections::HashMap,
    sync::{Arc, Mutex, MutexGuard},
};

use axum::{
    Form, Json, Router,
    extract::{Path, State},
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    routing::{get, post, put},
};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use jsonwebtoken::{Algorithm, EncodingKey, Header, encode};
use serde_json::{Value, json};
use tokio::{net::TcpListener, task::JoinHandle};

use crate::{
    config::{Config, Oidc, Secret},
    db::now_ms,
};

const API_KEY: &str = "llama-lb$secret";

/// Private keys as PKCS #8, and their public parts. Made for these tests.
const KEYS: [(&str, &str); 2] = [
    (
        "MC4CAQAwBQYDK2VwBCIEIFuz5KmiOqhKvQuc5Ea8XGDcT1hXpyuEIwGsHRW4yv7p",
        "urUPpmx2bbkrAgH_6UNqH2QIIiAl4SyfAhdPR6hzfV0",
    ),
    (
        "MC4CAQAwBQYDK2VwBCIEIKY98f+9gLIvyNqRlH9bh6+qCaga7fTizaOCypw6zIA7",
        "XzohKNC80KMD7lYYi5_wFmzsMbvuEiWNKor3mD_mxXg",
    ),
];

#[derive(Default)]
pub struct Inner {
    base: String,
    /// The key that signs tokens, and the ones that are published.
    pub signing_key: usize,
    pub published: Vec<usize>,
    /// Replaces claims of the next token; null removes one.
    pub claims: Value,
    /// Signs the next token with the client secret.
    pub symmetric: bool,
    /// The user who logs in.
    pub user: Value,
    /// Codes that were given out: the nonce, the PKCE challenge and the redirect URI.
    codes: HashMap<String, [String; 3]>,
    /// Accounts by id.
    pub accounts: HashMap<String, Value>,
    pub roles: Vec<String>,
    pub min_password: usize,
    /// How often the keys were read.
    pub key_reads: u32,
    /// Answers every request to the API with an error.
    pub broken: bool,
}

type Shared = Arc<Mutex<Inner>>;

pub struct OidcMock {
    inner: Shared,
    task: JoinHandle<()>,
}

impl OidcMock {
    pub async fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let inner = Shared::default();
        {
            let mut inner = inner.lock().unwrap();
            // The slash at the end is part of the name.
            inner.base = format!("http://{}/auth/v1/", listener.local_addr().unwrap());
            inner.published = vec![0];
            inner.min_password = 12;
            inner.roles = vec!["llama-lb:admin".into(), "llama-lb:standard".into()];
            inner.user = json!({"sub": "sub-1", "preferred_username": "viliam", "roles": ["llama-lb:admin"]});
        }
        let routes = Router::new()
            .route("/.well-known/openid-configuration", get(discovery))
            .route("/oidc/certs", get(certs))
            .route("/oidc/token", post(token))
            .route("/users", post(create))
            .route("/users/{id}", put(update))
            .route("/users/email/{email}", get(by_email))
            .with_state(Arc::clone(&inner));
        let app = Router::new().nest("/auth/v1", routes);
        let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        Self { inner, task }
    }

    pub fn lock(&self) -> MutexGuard<'_, Inner> {
        self.inner.lock().unwrap()
    }

    /// Makes a server use this provider.
    pub fn configure(&self, config: &mut Config) {
        config.server.public_url = Some("https://ai.example/llm/".into());
        config.oidc = Some(Oidc {
            issuer: self.lock().base.clone(),
            client_id: "llama-lb".into(),
            client_secret: Secret::new("client-secret"),
            name: "Log in with Rauthy".into(),
            admin_role: "llama-lb:admin".into(),
            standard_role: "llama-lb:standard".into(),
            token_clients: vec!["llama-chat".into()],
            rauthy_api_key: Some(Secret::new(API_KEY)),
        });
    }

    /// The ID token of a login that another client began.
    pub fn id_token(&self, client: &str) -> String {
        sign(&mut self.lock(), client, "a nonce of the client")
    }

    /// What the login page of the provider does: the parameters of the callback.
    pub fn authorize(&self, url: &str) -> HashMap<String, String> {
        let url = url::Url::parse(url).unwrap();
        let query: HashMap<_, _> = url.query_pairs().into_owned().collect();
        let mut inner = self.lock();
        assert!(
            url.as_str()
                .starts_with(&format!("{}oidc/authorize?", inner.base))
        );
        assert_eq!(query["client_id"], "llama-lb");
        assert_eq!(query["response_type"], "code");
        assert_eq!(query["code_challenge_method"], "S256");
        assert!(query["scope"].split(' ').any(|scope| scope == "openid"));
        let code = format!("code-{}", inner.codes.len());
        let values = ["nonce", "code_challenge", "redirect_uri"].map(|name| query[name].clone());
        inner.codes.insert(code.clone(), values);
        HashMap::from([
            ("state".to_owned(), query["state"].clone()),
            ("code".to_owned(), code),
            ("iss".to_owned(), inner.base.clone()),
        ])
    }
}

impl Drop for OidcMock {
    fn drop(&mut self) {
        self.task.abort();
    }
}

async fn discovery(State(inner): State<Shared>) -> Json<Value> {
    let base = inner.lock().unwrap().base.clone();
    Json(json!({
        "issuer": base,
        "authorization_endpoint": format!("{base}oidc/authorize"),
        "token_endpoint": format!("{base}oidc/token"),
        "jwks_uri": format!("{base}oidc/certs"),
    }))
}

async fn certs(State(inner): State<Shared>) -> Json<Value> {
    let mut inner = inner.lock().unwrap();
    inner.key_reads += 1;
    let key = |i: &usize| json!({"kty": "OKP", "crv": "Ed25519", "alg": "EdDSA", "kid": format!("key-{i}"), "x": KEYS[*i].1});
    let mut keys: Vec<_> = inner.published.iter().map(key).collect();
    drop(inner);
    // Of a kind that this server does not know.
    keys.insert(
        0,
        json!({"kty": "AKP", "alg": "ML-DSA-65", "kid": "pq", "pub": "AAAA"}),
    );
    Json(json!({"keys": keys}))
}

async fn token(State(inner): State<Shared>, Form(form): Form<HashMap<String, String>>) -> Response {
    use base64::engine::general_purpose::URL_SAFE_NO_PAD;
    use sha2::{Digest, Sha256};

    let mut inner = inner.lock().unwrap();
    let Some([nonce, challenge, redirect_uri]) = inner.codes.remove(&form["code"]) else {
        return StatusCode::BAD_REQUEST.into_response();
    };
    let verifier = URL_SAFE_NO_PAD.encode(Sha256::digest(&form["code_verifier"]));
    if verifier != challenge
        || form["redirect_uri"] != redirect_uri
        || form["client_secret"] != "client-secret"
    {
        return StatusCode::BAD_REQUEST.into_response();
    }
    let token = sign(&mut inner, "llama-lb", &nonce);
    drop(inner);
    Json(json!({"id_token": token, "access_token": "a", "token_type": "Bearer"})).into_response()
}

/// An ID token about the user who logs in.
fn sign(inner: &mut Inner, client: &str, nonce: &str) -> String {
    let now = now_ms() / 1000;
    let mut claims = json!({
        "iss": inner.base, "aud": client, "azp": client, "nonce": nonce,
        "iat": now, "nbf": now, "exp": now + 300,
    });
    for part in [inner.user.clone(), inner.claims.take()] {
        for (name, value) in part.as_object().into_iter().flatten() {
            claims[name] = value.clone();
        }
    }
    claims
        .as_object_mut()
        .unwrap()
        .retain(|_, value| !value.is_null());
    let (algorithm, key) = if std::mem::take(&mut inner.symmetric) {
        (
            Algorithm::HS256,
            EncodingKey::from_secret(b"client-secret-of-at-least-32-bytes").unwrap(),
        )
    } else {
        let der = STANDARD.decode(KEYS[inner.signing_key].0).unwrap();
        (Algorithm::EdDSA, EncodingKey::from_ed_der(&der))
    };
    let mut header = Header::new(algorithm);
    header.kid = Some(format!("key-{}", inner.signing_key));
    encode(&header, &claims, &key).unwrap()
}

fn error(status: StatusCode, message: &str) -> Response {
    (status, Json(json!({"error": "x", "message": message}))).into_response()
}

/// The error for a request that the API does not take.
fn check(inner: &Inner, headers: &HeaderMap) -> Option<Response> {
    if inner.broken {
        return Some(error(StatusCode::INTERNAL_SERVER_ERROR, "broken"));
    }
    let is_allowed = headers["authorization"] == format!("API-Key {API_KEY}");
    (!is_allowed).then(|| error(StatusCode::UNAUTHORIZED, "no"))
}

/// Unknown roles are left out, as in Rauthy.
fn with_known_roles(inner: &Inner, mut user: Value) -> Value {
    let roles = user["roles"].as_array_mut().unwrap();
    roles.retain(|role| inner.roles.iter().any(|known| role == known));
    user
}

async fn create(
    State(inner): State<Shared>,
    headers: HeaderMap,
    Json(user): Json<Value>,
) -> Response {
    let mut inner = inner.lock().unwrap();
    if let Some(error) = check(&inner, &headers) {
        return error;
    }
    for field in ["email", "preferred_username"] {
        let is_taken = |other: &Value| !user[field].is_null() && other[field] == user[field];
        if inner.accounts.values().any(is_taken) {
            return error(
                StatusCode::NOT_ACCEPTABLE,
                &format!("UNIQUE constraint on: '{field}'"),
            );
        }
    }
    let id = format!("id-{}", inner.accounts.len());
    let mut user = with_known_roles(&inner, user);
    user["id"] = json!(id);
    inner.accounts.insert(id, user.clone());
    drop(inner);
    Json(user).into_response()
}

async fn update(
    State(inner): State<Shared>,
    Path(id): Path<String>,
    headers: HeaderMap,
    Json(changes): Json<Value>,
) -> Response {
    let mut inner = inner.lock().unwrap();
    if let Some(error) = check(&inner, &headers) {
        return error;
    }
    if !inner.accounts.contains_key(&id) {
        return error(StatusCode::NOT_FOUND, "no rows");
    }
    if changes["password"].as_str().unwrap().len() < inner.min_password {
        return error(
            StatusCode::BAD_REQUEST,
            "Minimum password length is too short",
        );
    }
    let changes = with_known_roles(&inner, changes);
    let user = inner.accounts.get_mut(&id).unwrap();
    for (name, value) in changes.as_object().unwrap() {
        user[name] = value.clone();
    }
    let user = user.clone();
    drop(inner);
    Json(user).into_response()
}

async fn by_email(
    State(inner): State<Shared>,
    Path(email): Path<String>,
    headers: HeaderMap,
) -> Response {
    let inner = inner.lock().unwrap();
    if let Some(error) = check(&inner, &headers) {
        return error;
    }
    let mut accounts = inner.accounts.values();
    let user = accounts.find(|user| user["email"] == email).cloned();
    drop(inner);
    user.map_or_else(
        || error(StatusCode::NOT_FOUND, "no rows"),
        |user| Json(user).into_response(),
    )
}
