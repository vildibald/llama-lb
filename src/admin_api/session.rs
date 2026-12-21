//! Login, logout and the check that every other request has to pass.

use std::{net::SocketAddr, sync::Arc};

use axum::{
    Extension, Json,
    extract::{ConnectInfo, Request, State},
    http::{HeaderMap, Method, StatusCode, header},
    middleware::Next,
    response::{IntoResponse, Response},
};
use serde::Deserialize;
use serde_json::json;

use super::AdminError;
use crate::{
    auth::{limit::client_ip, password, session::Claims},
    db::Admin,
    state::App,
};

const COOKIE: &str = "llb_session";

/// The admin behind a request.
#[derive(Clone)]
pub struct Session {
    admin: Admin,
    claims: Claims,
}

#[derive(Deserialize)]
pub struct Login {
    username: String,
    password: String,
}

pub async fn login(
    State(app): State<Arc<App>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Json(login): Json<Login>,
) -> Result<Response, AdminError> {
    let snapshot = app.live.snapshot();
    let client = client_ip(peer, &headers, &snapshot.config().server.trusted_proxies);
    if !app.logins.try_attempt(client) {
        tracing::warn!(%client, "too many failed logins");
        return Err(AdminError::new(
            StatusCode::TOO_MANY_REQUESTS,
            "too many failed logins, try again in 15 minutes",
        ));
    }
    let admin = app.db.admin_by_name(&login.username).await?;
    // Without an account, a password is checked all the same: the time must not tell whether a
    // username exists.
    let hash = admin
        .as_ref()
        .map_or(DUMMY_HASH, |admin| &admin.password_hash);
    let matches = password::verify(login.password, hash.to_owned()).await;
    let Some(admin) = admin.filter(|admin| matches && !admin.disabled) else {
        tracing::warn!(%client, "failed login");
        return Err(AdminError::new(
            StatusCode::UNAUTHORIZED,
            "wrong username or password",
        ));
    };
    app.logins.succeeded(client);
    app.db.note_login(admin.id).await?;
    tracing::info!(%client, username = admin.username, "login");
    signed_in(&app, &admin)
}

/// Argon2id with the default parameters, of a password nobody knows.
const DUMMY_HASH: &str = "$argon2id$v=19$m=19456,t=2,p=1$bGxhbWEtbGItZHVtbXktc2FsdA$\
                          3yQlV1VxH1C6a6bUu1c0Tq0mJgkq3Yl0oFh1yq3m0yE";

/// Answers with a new session, as a cookie for browsers and in the body for scripts.
fn signed_in(app: &App, admin: &Admin) -> Result<Response, AdminError> {
    let hours = app.live.snapshot().config().security.jwt_ttl_hours;
    let ttl = i64::from(hours) * 3600;
    let token = app.sessions.issue(admin, ttl)?;
    let cookie = cookie(app, &token, ttl);
    let body = json!({"username": admin.username, "token": token});
    Ok(([(header::SET_COOKIE, cookie)], Json(body)).into_response())
}

fn cookie(app: &App, token: &str, max_age: i64) -> String {
    let snapshot = app.live.snapshot();
    let base = snapshot
        .config()
        .server
        .public_base_path
        .trim_end_matches('/');
    format!(
        "{COOKIE}={token}; HttpOnly; Secure; SameSite=Strict; Path={base}/admin; Max-Age={max_age}"
    )
}

impl Session {
    /// Checks the session again, for answers that go on for a long time.
    pub async fn is_current(&self, app: &App) -> bool {
        app.sessions.is_current(&self.claims)
            && matches!(admin(app, &self.claims).await, Ok(Some(_)))
    }
}

/// The admin a session belongs to, unless something has ended the session.
async fn admin(app: &App, claims: &Claims) -> Result<Option<Admin>, AdminError> {
    let Ok(id) = claims.sub.parse() else {
        return Ok(None);
    };
    let admin = app.db.admin_by_id(id).await?;
    Ok(admin.filter(|admin| !admin.disabled && admin.token_version == claims.ver))
}

/// Lets a request pass only with a valid session.
pub async fn require_admin(
    State(app): State<Arc<App>>,
    mut request: Request,
    next: Next,
) -> Result<Response, AdminError> {
    let unauthorized = || AdminError::new(StatusCode::UNAUTHORIZED, "not logged in");
    let (token, from_cookie) = token(request.headers()).ok_or_else(unauthorized)?;
    let claims = app.sessions.verify(token).ok_or_else(unauthorized)?;
    let admin = admin(&app, &claims).await?.ok_or_else(unauthorized)?;
    // Another site cannot set this header, so it cannot use a browser's cookie for a change.
    let is_write = !matches!(*request.method(), Method::GET | Method::HEAD);
    let requested_with = request.headers().get("x-requested-with");
    if is_write && from_cookie && requested_with.is_none_or(|value| value != "llama-lb") {
        return Err(AdminError::new(
            StatusCode::FORBIDDEN,
            "the header X-Requested-With: llama-lb is missing",
        ));
    }
    request.extensions_mut().insert(Session { admin, claims });
    Ok(next.run(request).await)
}

/// The session token, and whether it came from a cookie.
fn token(headers: &HeaderMap) -> Option<(&str, bool)> {
    let bearer = headers
        .get(header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok()?.strip_prefix("Bearer "));
    if let Some(token) = bearer {
        return Some((token, false));
    }
    headers
        .get_all(header::COOKIE)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|value| value.split(';'))
        .find_map(|cookie| cookie.trim().strip_prefix(COOKIE)?.strip_prefix('='))
        .map(|token| (token, true))
}

pub async fn me(Extension(session): Extension<Session>) -> Response {
    let admin = session.admin;
    Json(json!({"username": admin.username, "last_login_at": admin.last_login_at})).into_response()
}

pub async fn logout(
    State(app): State<Arc<App>>,
    Extension(session): Extension<Session>,
) -> Response {
    app.sessions.revoke(&session.claims);
    let cookie = cookie(&app, "", 0);
    ([(header::SET_COOKIE, cookie)], StatusCode::NO_CONTENT).into_response()
}

#[derive(Deserialize)]
pub struct PasswordChange {
    current: String,
    new: String,
}

/// Ends all sessions of the admin, and answers with a new one.
pub async fn change_password(
    State(app): State<Arc<App>>,
    Extension(session): Extension<Session>,
    Json(change): Json<PasswordChange>,
) -> Result<Response, AdminError> {
    let Session { admin, .. } = session;
    if !password::verify(change.current, admin.password_hash).await {
        return Err(AdminError::bad_request("the current password is wrong"));
    }
    let hash = password::hash(change.new)
        .await
        .map_err(|error| AdminError::bad_request(error.to_string()))?;
    app.db.set_admin_password(&admin.username, &hash).await?;
    let admin = app
        .db
        .admin_by_id(admin.id)
        .await?
        .ok_or_else(|| AdminError::not_found("the user"))?;
    signed_in(&app, &admin)
}

#[cfg(test)]
mod tests {
    use reqwest::RequestBuilder;
    use serde_json::Value;

    use super::*;
    use crate::testing::{KEY, TestServer};

    const PASSWORD: &str = "a long password";

    async fn server() -> TestServer {
        let server = TestServer::start(|_| {}).await;
        let hash = password::hash(PASSWORD.into()).await.unwrap();
        server.app.db.add_admin("viliam", &hash).await.unwrap();
        server
    }

    fn login(server: &TestServer, username: &str, password: &str) -> RequestBuilder {
        let body = json!({"username": username, "password": password});
        server.http.post(server.url("/admin/api/login")).json(&body)
    }

    async fn status(request: RequestBuilder) -> u16 {
        request.send().await.unwrap().status().as_u16()
    }

    async fn sign_in(server: &TestServer) -> String {
        let response = login(server, "viliam", PASSWORD).send().await.unwrap();
        assert_eq!(response.status(), 200);
        let body: Value = response.json().await.unwrap();
        body["token"].as_str().unwrap().to_owned()
    }

    async fn me(server: &TestServer, token: &str) -> u16 {
        status(
            server
                .http
                .get(server.url("/admin/api/me"))
                .bearer_auth(token),
        )
        .await
    }

    #[tokio::test]
    async fn a_session_lasts_from_login_to_logout() {
        let server = server().await;
        let response = login(&server, "viliam", PASSWORD).send().await.unwrap();
        let cookie = response.headers()["set-cookie"]
            .to_str()
            .unwrap()
            .to_owned();
        for attribute in [
            "HttpOnly",
            "Secure",
            "SameSite=Strict",
            "Path=/admin",
            "Max-Age=43200",
        ] {
            assert!(cookie.contains(attribute), "{cookie}");
        }
        let cookie = cookie.split(';').next().unwrap();
        let get = server.http.get(server.url("/admin/api/me"));
        let me: Value = get
            .header("cookie", format!("a=b; {cookie}"))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(me["username"], "viliam");
        assert!(me["last_login_at"].is_i64());

        let logout = || {
            let request = server.http.post(server.url("/admin/api/logout"));
            request.header("cookie", cookie)
        };
        // Another site could make the browser send the cookie, but not this header.
        assert_eq!(status(logout()).await, 403);
        assert_eq!(
            status(logout().header("x-requested-with", "llama-lb")).await,
            204
        );
        assert_eq!(
            status(logout().header("x-requested-with", "llama-lb")).await,
            401
        );
    }

    #[tokio::test]
    async fn rejects_everything_but_a_valid_session() {
        let server = server().await;
        assert_eq!(
            status(server.http.get(server.url("/admin/api/me"))).await,
            401
        );
        assert_eq!(me(&server, "junk").await, 401);
        // An API key opens the client API only.
        assert_eq!(me(&server, KEY).await, 401);

        let token = sign_in(&server).await;
        assert_eq!(me(&server, &token).await, 200);
        server
            .app
            .db
            .set_admin_disabled("viliam", true)
            .await
            .unwrap();
        assert_eq!(me(&server, &token).await, 401);
        assert_eq!(status(login(&server, "viliam", PASSWORD)).await, 401);
        server
            .app
            .db
            .set_admin_disabled("viliam", false)
            .await
            .unwrap();
        assert_eq!(me(&server, &token).await, 401, "sessions stay ended");

        let token = sign_in(&server).await;
        server.app.db.remove_admin("viliam").await.unwrap();
        assert_eq!(me(&server, &token).await, 401);
    }

    #[tokio::test]
    async fn too_many_failures_block_the_address_even_with_a_forged_header() {
        let server = server().await;
        for (i, name) in ["viliam", "nobody", "viliam", "viliam", "viliam"]
            .iter()
            .enumerate()
        {
            // The peer is not a trusted proxy here, so this header changes nothing.
            let request =
                login(&server, name, "wrong").header("x-forwarded-for", format!("1.1.1.{i}"));
            assert_eq!(status(request).await, 401);
        }
        let blocked = login(&server, "viliam", PASSWORD).header("x-forwarded-for", "1.1.1.9");
        assert_eq!(status(blocked).await, 429);
    }

    #[tokio::test]
    async fn changing_the_password_ends_other_sessions() {
        let server = server().await;
        let (other, token) = (sign_in(&server).await, sign_in(&server).await);
        let change = |current: &str, new: &str| {
            let request = server.http.post(server.url("/admin/api/me/password"));
            request
                .bearer_auth(&token)
                .json(&json!({"current": current, "new": new}))
        };
        assert_eq!(status(change("wrong", "another password")).await, 400);
        assert_eq!(status(change(PASSWORD, "short")).await, 400);
        let response = change(PASSWORD, "another password").send().await.unwrap();
        let new: Value = response.json().await.unwrap();
        assert_eq!(me(&server, &other).await, 401);
        assert_eq!(me(&server, new["token"].as_str().unwrap()).await, 200);
        assert_eq!(status(login(&server, "viliam", PASSWORD)).await, 401);
    }

    #[tokio::test]
    async fn the_dummy_hash_takes_as_long_as_a_real_one() {
        // An unreadable hash would be rejected at once and give unknown usernames away.
        use argon2::password_hash::phc::PasswordHash;
        let dummy = PasswordHash::new(DUMMY_HASH).unwrap();
        let real = password::hash(PASSWORD.into()).await.unwrap();
        let real = PasswordHash::new(&real).unwrap();
        assert_eq!(dummy.algorithm, real.algorithm);
        assert_eq!(dummy.params.to_string(), real.params.to_string());
        assert_eq!(dummy.hash.unwrap().len(), real.hash.unwrap().len());
    }
}
