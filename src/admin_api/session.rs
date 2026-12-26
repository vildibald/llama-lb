//! Login, logout and the check that every other request has to pass.

use std::{net::SocketAddr, sync::Arc};

use axum::{
    Extension, Json,
    extract::{ConnectInfo, Request, State},
    http::{HeaderMap, HeaderValue, Method, StatusCode, header},
    middleware::Next,
    response::{IntoResponse, Response},
};

use super::AdminError;
use crate::{
    api::{ChangePasswordBody, LoginBody, LoginRedirect, LoginResponse, MeResponse, SignedIn},
    auth::{limit::client_ip, password, session::Claims},
    db::{Role, User},
    state::{App, Caller},
};

const COOKIE: &str = "llb_session";

/// The user behind a request.
#[derive(Clone)]
pub struct Session {
    pub user: User,
    claims: Claims,
}

pub async fn login(
    State(app): State<Arc<App>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Json(login): Json<LoginBody>,
) -> Result<(HeaderMap, Json<LoginResponse>), AdminError> {
    let snapshot = app.live.snapshot();
    let client = client_ip(peer, &headers, &snapshot.config().server.trusted_proxies);
    if !app.logins.try_attempt(client) {
        tracing::warn!(%client, "too many failed logins");
        return Err(AdminError::new(
            StatusCode::TOO_MANY_REQUESTS,
            "too many failed logins, try again in 15 minutes",
        ));
    }
    let user = app.db.user_by_name(&login.username).await?;
    // Without an account, a password is checked all the same: the time must not tell whether a
    // username exists.
    let hash = user
        .as_ref()
        .filter(|user| !user.is_sso())
        .map_or(DUMMY_HASH, |user| &user.password_hash);
    let matches = password::verify(login.password.clone(), hash.to_owned()).await;
    let Some(user) = user.filter(|user| matches && !user.disabled) else {
        // Holders of an API key have a page of their own, where the browser logs in with the key.
        if is_key(&app, &login) {
            app.logins.succeeded(client);
            let redirect = "../usage/".to_owned();
            let answer = LoginResponse::LoginRedirect(LoginRedirect { redirect });
            return Ok((HeaderMap::new(), Json(answer)));
        }
        tracing::warn!(%client, "failed login");
        return Err(AdminError::new(
            StatusCode::UNAUTHORIZED,
            "wrong username or password",
        ));
    };
    app.logins.succeeded(client);
    app.db.note_login(user.id).await?;
    tracing::info!(%client, username = user.username, "login");
    let (headers, Json(session)) = signed_in(&app, &user)?;
    Ok((headers, Json(LoginResponse::SignedIn(session))))
}

/// Whether the login is the name or id of an API key and the key itself.
fn is_key(app: &App, login: &LoginBody) -> bool {
    let holder = app.key_holder(&login.password);
    holder.is_some_and(|Caller { key, .. }| [&key.name, &key.id].contains(&&login.username))
}

/// Argon2id with the default parameters, of a password nobody knows.
const DUMMY_HASH: &str = "$argon2id$v=19$m=19456,t=2,p=1$bGxhbWEtbGItZHVtbXktc2FsdA$\
                          3yQlV1VxH1C6a6bUu1c0Tq0mJgkq3Yl0oFh1yq3m0yE";

/// A new session: the token and the cookie with it.
pub fn issue(app: &App, user: &User) -> Result<(String, String), AdminError> {
    let hours = app.live.snapshot().config().security.jwt_ttl_hours;
    let ttl = i64::from(hours) * 3600;
    let token = app.sessions.issue(user, ttl)?;
    let cookie = cookie(&token, ttl);
    Ok((token, cookie))
}

/// Answers with a new session, as a cookie for browsers and in the body for scripts.
pub fn signed_in(app: &App, user: &User) -> Result<(HeaderMap, Json<SignedIn>), AdminError> {
    let (token, cookie) = issue(app, user)?;
    let cookie = HeaderValue::try_from(cookie).map_err(anyhow::Error::from)?;
    let session = SignedIn {
        username: user.username.clone(),
        role: user.role,
        token,
    };
    Ok((
        HeaderMap::from_iter([(header::SET_COOKIE, cookie)]),
        Json(session),
    ))
}

/// Without a path, the cookie belongs to the directory of the URL as the browser sees it, which is
/// right even when a proxy adds a path. All requests that set it are in the same directory.
fn cookie(token: &str, max_age: i64) -> String {
    format!("{COOKIE}={token}; HttpOnly; Secure; SameSite=Strict; Max-Age={max_age}")
}

impl Session {
    /// Checks the session again, for answers that go on for a long time.
    pub async fn is_current(&self, app: &App) -> bool {
        app.sessions.is_current(&self.claims)
            && matches!(user(app, &self.claims).await, Ok(Some(_)))
    }
}

/// The user a session belongs to, unless something has ended the session.
async fn user(app: &App, claims: &Claims) -> Result<Option<User>, AdminError> {
    let Ok(id) = claims.sub.parse() else {
        return Ok(None);
    };
    let user = app.db.user_by_id(id).await?;
    Ok(user.filter(|user| !user.disabled && user.token_version == claims.ver))
}

/// The valid session of a request, and whether it came from a cookie.
pub async fn session(
    app: &App,
    headers: &HeaderMap,
) -> Result<Option<(Session, bool)>, AdminError> {
    let Some((token, from_cookie)) = token(headers) else {
        return Ok(None);
    };
    let Some(claims) = app.sessions.verify(token) else {
        return Ok(None);
    };
    let user = user(app, &claims).await?;
    Ok(user.map(|user| (Session { user, claims }, from_cookie)))
}

/// Lets a request pass only with a valid session, of any user.
pub async fn require_session(
    State(app): State<Arc<App>>,
    mut request: Request,
    next: Next,
) -> Result<Response, AdminError> {
    let (session, from_cookie) = session(&app, request.headers())
        .await?
        .ok_or_else(|| AdminError::new(StatusCode::UNAUTHORIZED, "not logged in"))?;
    // Another site cannot set this header, so it cannot use a browser's cookie for a change.
    let is_write = !matches!(*request.method(), Method::GET | Method::HEAD);
    let requested_with = request.headers().get("x-requested-with");
    if is_write && from_cookie && requested_with.is_none_or(|value| value != "llama-lb") {
        return Err(AdminError::new(
            StatusCode::FORBIDDEN,
            "the header X-Requested-With: llama-lb is missing",
        ));
    }
    request.extensions_mut().insert(session);
    Ok(next.run(request).await)
}

/// Lets only admins pass. Goes behind [`require_session`].
pub async fn require_admin(
    Extension(session): Extension<Session>,
    request: Request,
    next: Next,
) -> Result<Response, AdminError> {
    if session.user.role != Role::Admin {
        return Err(AdminError::new(
            StatusCode::FORBIDDEN,
            "only admins may do this",
        ));
    }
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

pub fn me(app: &App, Extension(session): Extension<Session>) -> Json<MeResponse> {
    let user = session.user;
    let provider = app.oidc.as_ref().filter(|_| !user.is_sso());
    Json(MeResponse {
        id: user.id,
        role: user.role,
        last_login_at: user.last_login_at,
        sso: user.is_sso(),
        // What a user with a password can do to log in at the provider from now on.
        can_connect: provider.is_some(),
        can_move: provider.is_some_and(|provider| provider.rauthy.is_some()),
        // Whether an admin can create and list accounts at the provider.
        rauthy: app
            .oidc
            .as_ref()
            .is_some_and(|provider| provider.rauthy.is_some()),
        username: user.username,
    })
}

pub fn logout(State(app): State<Arc<App>>, Extension(session): Extension<Session>) -> Response {
    app.sessions.revoke(&session.claims);
    let cookie = cookie("", 0);
    ([(header::SET_COOKIE, cookie)], StatusCode::NO_CONTENT).into_response()
}

pub const SSO_ONLY: &str = "the password and the role of this user are set where they log in, at the single sign-on provider";

/// Ends all sessions of the user, and answers with a new one.
pub async fn change_password(
    State(app): State<Arc<App>>,
    Extension(session): Extension<Session>,
    Json(change): Json<ChangePasswordBody>,
) -> Result<(HeaderMap, Json<SignedIn>), AdminError> {
    let Session { user, .. } = session;
    if user.is_sso() {
        return Err(AdminError::bad_request(SSO_ONLY));
    }
    if !password::verify(change.current, user.password_hash).await {
        return Err(AdminError::bad_request("the current password is wrong"));
    }
    let hash = password::hash(change.new)
        .await
        .map_err(|error| AdminError::bad_request(error.to_string()))?;
    app.db.set_password(&user.username, &hash).await?;
    let user = app
        .db
        .user_by_id(user.id)
        .await?
        .ok_or_else(|| AdminError::not_found("the user"))?;
    signed_in(&app, &user)
}

#[cfg(test)]
mod tests {
    use reqwest::RequestBuilder;
    use serde_json::{Value, json};

    use super::*;
    use crate::testing::{KEY, TestServer};

    const PASSWORD: &str = "a long password";

    async fn server() -> TestServer {
        let server = TestServer::start(|_| {}).await;
        let hash = password::hash(PASSWORD.into()).await.unwrap();
        server
            .app
            .db
            .add_user("viliam", &hash, Role::Admin)
            .await
            .unwrap();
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
        for attribute in ["HttpOnly", "Secure", "SameSite=Strict", "Max-Age=43200"] {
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
            .set_user_disabled("viliam", true)
            .await
            .unwrap();
        assert_eq!(me(&server, &token).await, 401);
        assert_eq!(status(login(&server, "viliam", PASSWORD)).await, 401);
        server
            .app
            .db
            .set_user_disabled("viliam", false)
            .await
            .unwrap();
        assert_eq!(me(&server, &token).await, 401, "sessions stay ended");

        let token = sign_in(&server).await;
        server.app.db.remove_user("viliam").await.unwrap();
        assert_eq!(me(&server, &token).await, 401);
    }

    #[tokio::test]
    async fn an_api_key_with_its_name_leads_to_the_usage_page_without_a_session() {
        let server = server().await;
        let name = server.app.live.snapshot().config().api_keys[0].name.clone();
        for username in [name.as_str(), "laptop"] {
            let response = login(&server, username, KEY).send().await.unwrap();
            assert_eq!(response.status(), 200);
            assert!(!response.headers().contains_key("set-cookie"));
            let body: Value = response.json().await.unwrap();
            assert_eq!(body, json!({"redirect": "../usage/"}));
        }
        // A user comes first, even one whose name and password are those of a key.
        let hash = password::hash(KEY.repeat(12)).await.unwrap();
        let db = &server.app.db;
        db.add_user(&name, &hash, Role::Standard).await.unwrap();
        let row = crate::db::ApiKeyRow {
            id: "same".into(),
            key_sha256: Some(crate::auth::api_key::hash(&KEY.repeat(12))),
            patch: serde_json::from_value(json!({"name": name})).unwrap(),
            ..crate::db::ApiKeyRow::default()
        };
        let live = &server.app.live;
        live.change(&[crate::db::Change::PutKey(row)])
            .await
            .unwrap();
        let response = login(&server, &name, &KEY.repeat(12)).send().await.unwrap();
        let body: Value = response.json().await.unwrap();
        assert!(body["token"].is_string() && body["redirect"].is_null());
        // Not under another name, not with a disabled key, and only so many times.
        assert_eq!(status(login(&server, "viliam", KEY)).await, 401);
        crate::keys::revoke(&server.app.live, "laptop")
            .await
            .unwrap();
        for _ in 0..4 {
            assert_eq!(status(login(&server, "laptop", KEY)).await, 401);
        }
        assert_eq!(status(login(&server, "laptop", KEY)).await, 429);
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
            let request = server.http.post(server.url("/admin/api/password"));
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
