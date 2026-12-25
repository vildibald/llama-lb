//! Single sign-on: login at the OIDC provider, and moving users there.

use std::sync::Arc;

use axum::{
    Extension, Json,
    extract::{Query, State},
    http::{HeaderMap, StatusCode, header},
    response::{AppendHeaders, IntoResponse, Response},
};
use serde::Deserialize;
use serde_json::{Value, json};

use super::{
    AdminError,
    session::{self, SSO_ONLY, Session},
    users::find,
};
use crate::{
    auth::{
        oidc::{Callback, Identity, LOGIN_SECS, Pending, Provider},
        password,
        rauthy::RauthyError,
    },
    db::{Account, Change, NewUser, Patch, Role, User, check_username},
    live::ChangeError,
    state::App,
};

const COOKIE: &str = "llb_oidc";

/// Why a login at the provider failed. The page of the login has a text for each.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Failure {
    /// The provider cannot be reached.
    Unavailable,
    /// The answer of the provider is wrong; the log says why.
    Failed,
    /// The login took too long, or was begun in another browser.
    Expired,
    NoRole,
    /// A user with this name is here already and has not moved.
    NameTaken,
    BadName,
    Disabled,
    /// The account belongs to another user already.
    AccountTaken,
    NotLoggedIn,
}

impl Failure {
    const fn code(self) -> &'static str {
        match self {
            Self::Unavailable => "unavailable",
            Self::Failed => "failed",
            Self::Expired => "expired",
            Self::NoRole => "no-role",
            Self::NameTaken => "name-taken",
            Self::BadName => "bad-name",
            Self::Disabled => "disabled",
            Self::AccountTaken => "account-taken",
            Self::NotLoggedIn => "not-logged-in",
        }
    }
}

impl From<anyhow::Error> for Failure {
    fn from(error: anyhow::Error) -> Self {
        tracing::error!("single sign-on failed: {error:#}");
        Self::Failed
    }
}

impl From<AdminError> for Failure {
    fn from(error: AdminError) -> Self {
        tracing::error!("single sign-on failed: {}", error.message);
        Self::Failed
    }
}

/// What the login page offers.
pub async fn options(State(app): State<Arc<App>>) -> Json<Value> {
    let name = app.oidc.as_ref().map(|provider| &provider.config.name);
    Json(json!({"sso": name}))
}

#[derive(Deserialize)]
pub struct LoginQuery {
    /// Set when a user with a password wants to use an account at the provider from now on.
    connect: Option<String>,
}

/// Sends the browser to the provider.
pub async fn login(
    State(app): State<Arc<App>>,
    Query(query): Query<LoginQuery>,
    headers: HeaderMap,
) -> Response {
    let Some(provider) = &app.oidc else {
        return StatusCode::NOT_FOUND.into_response();
    };
    begin(&app, provider, query.connect.is_some(), &headers)
        .await
        .unwrap_or_else(failed)
}

async fn begin(
    app: &App,
    provider: &Provider,
    connect: bool,
    headers: &HeaderMap,
) -> Result<Response, Failure> {
    let user = if connect {
        // Other sites cannot start this: the cookie of the session is `SameSite=Strict`.
        let session = session::session(app, headers).await?;
        let (session, _) = session.ok_or(Failure::NotLoggedIn)?;
        Some(session.user.id)
    } else {
        None
    };
    let (url, pending) = provider.begin(user).await.map_err(|error| {
        tracing::error!("the single sign-on provider is not available: {error:#}");
        Failure::Unavailable
    })?;
    let cookie = cookie(&pending.seal(&app.live.keys)?, LOGIN_SECS);
    Ok(redirect(url.as_str(), &[cookie]))
}

/// Where the provider sends the browser back to.
pub async fn callback(
    State(app): State<Arc<App>>,
    Query(query): Query<Callback>,
    headers: HeaderMap,
) -> Response {
    let Some(provider) = &app.oidc else {
        return StatusCode::NOT_FOUND.into_response();
    };
    match finish(&app, provider, query, &headers).await {
        // Up from `admin/api/` to the page, below whatever path a proxy adds.
        Ok(session) => redirect("../", &[session, cookie("", 0)]),
        Err(failure) => failed(failure),
    }
}

/// The cookie of the new session.
async fn finish(
    app: &App,
    provider: &Provider,
    query: Callback,
    headers: &HeaderMap,
) -> Result<String, Failure> {
    let pending = pending_cookie(headers)
        .and_then(|sealed| Pending::open(sealed, &app.live.keys))
        .ok_or(Failure::Expired)?;
    let identity = provider.finish(&pending, query).await?;
    let Some(role) = provider.config.role(&identity.roles) else {
        tracing::warn!(sub = identity.account.sub, "login without a role");
        return Err(Failure::NoRole);
    };
    let user = match (
        app.db.user_by_account(&identity.account).await?,
        pending.connect,
    ) {
        (Some(user), connect) if connect.is_none_or(|id| id == user.id) => user,
        (Some(_), _) => return Err(Failure::AccountTaken),
        (None, Some(id)) => connect(app, id, &identity.account).await?,
        (None, None) => create(app, identity, role).await?,
    };
    if user.disabled {
        return Err(Failure::Disabled);
    }
    // Also ends a move that was interrupted: the user has just shown that the account works.
    if !user.is_sso() {
        app.db.finish_move(user.id).await?;
    }
    set_role(app, user.id, role).await?;
    app.db.note_login(user.id).await?;
    // Again, because a move and another role both end the sessions so far.
    let user = app.db.user_by_id(user.id).await?.ok_or(Failure::Failed)?;
    tracing::info!(username = user.username, "login with single sign-on");
    let (_, cookie) = session::issue(app, &user)?;
    Ok(cookie)
}

/// Gives a user who still has a password the account they have just logged in to.
async fn connect(app: &App, id: i64, account: &Account) -> Result<User, Failure> {
    let user = app.db.user_by_id(id).await?.ok_or(Failure::NotLoggedIn)?;
    if user.is_sso() {
        return Err(Failure::AccountTaken);
    }
    if user.disabled {
        return Err(Failure::Disabled);
    }
    app.db.link_user(id, Some(account)).await?;
    tracing::info!(username = user.username, "connected to single sign-on");
    Ok(user)
}

/// Adds a user who exists only at the provider so far.
async fn create(app: &App, identity: Identity, role: Role) -> Result<User, Failure> {
    let username = identity.username.ok_or(Failure::BadName)?;
    check_username(&username).map_err(|_| Failure::BadName)?;
    let user = NewUser {
        username: username.clone(),
        password_hash: String::new(),
        role,
        limits: Patch::new(),
        account: Some(identity.account.clone()),
    };
    let added = app
        .live
        .change_with(|_, stored| {
            // A name proves nothing, so this must not lead into the account of someone else.
            if stored.users.iter().any(|row| row.username == username) {
                return Err(ChangeError::Exists(username));
            }
            Ok(vec![Change::AddUser(user)])
        })
        .await;
    match added {
        Ok(_) => {}
        Err(ChangeError::Exists(username)) => {
            tracing::warn!(username, "the name of a new user is taken");
            return Err(Failure::NameTaken);
        }
        Err(error) => return Err(AdminError::from(error).into()),
    }
    let user = app.db.user_by_account(&identity.account).await?;
    user.ok_or(Failure::Failed)
}

/// The provider decides about the role.
async fn set_role(app: &App, id: i64, role: Role) -> Result<(), AdminError> {
    app.live
        .change_with(|_, stored| {
            let mut user = find(stored, id)?;
            if user.role == role {
                return Ok(Vec::new());
            }
            tracing::info!(username = user.username, %role, "new role from single sign-on");
            user.role = role;
            Ok(vec![Change::PutUser(user)])
        })
        .await?;
    Ok(())
}

fn failed(failure: Failure) -> Response {
    let to = format!("../?sso_error={}", failure.code());
    redirect(&to, &[cookie("", 0)])
}

fn redirect(to: &str, cookies: &[String]) -> Response {
    let cookies = cookies.iter().map(|cookie| (header::SET_COOKIE, cookie));
    (
        StatusCode::SEE_OTHER,
        [(header::LOCATION, to), (header::CACHE_CONTROL, "no-store")],
        AppendHeaders(cookies.collect::<Vec<_>>()),
    )
        .into_response()
}

/// `Lax`, unlike the cookie of the session: the browser comes back from another site.
fn cookie(value: &str, max_age: i64) -> String {
    format!("{COOKIE}={value}; HttpOnly; Secure; SameSite=Lax; Max-Age={max_age}")
}

fn pending_cookie(headers: &HeaderMap) -> Option<&str> {
    headers
        .get_all(header::COOKIE)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|value| value.split(';'))
        .find_map(|cookie| cookie.trim().strip_prefix(COOKIE)?.strip_prefix('='))
}

#[derive(Deserialize)]
pub struct Move {
    email: String,
    /// The password here.
    current: String,
    /// The password at the provider, if it should be another one.
    new: Option<String>,
}

/// Creates an account at the provider for a user with a password, who logs in there from now on.
/// Ends all sessions of the user, and answers with a new one.
pub async fn move_user(
    State(app): State<Arc<App>>,
    Extension(session): Extension<Session>,
    Json(request): Json<Move>,
) -> Result<Response, AdminError> {
    let user = session.user;
    if app.oidc.as_ref().is_none_or(|p| p.rauthy.is_none()) {
        return Err(AdminError::not_found("moving users"));
    }
    if user.is_sso() {
        return Err(AdminError::bad_request(SSO_ONLY));
    }
    // A stolen session must not be enough to take over the user.
    if !password::verify(request.current.clone(), user.password_hash.clone()).await {
        return Err(AdminError::bad_request("the current password is wrong"));
    }
    let id = user.id;
    // On its own, so that it does not stop halfway when the browser goes away.
    let task = tokio::spawn({
        let app = Arc::clone(&app);
        async move { create_account(&app, &user, request).await }
    });
    task.await.map_err(anyhow::Error::from)??;
    let user = app.db.user_by_id(id).await?;
    let user = user.ok_or_else(|| AdminError::not_found("the user"))?;
    session::signed_in(&app, &user)
}

async fn create_account(app: &App, user: &User, request: Move) -> Result<(), AdminError> {
    let missing = || AdminError::not_found("moving users");
    let provider = app.oidc.as_ref().ok_or_else(missing)?;
    let rauthy = provider.rauthy.as_ref().ok_or_else(missing)?;
    let role = provider.config.role_name(user.role);
    let email = request.email.trim();
    // A move that was interrupted goes on with the account it created.
    let issuer = provider.issuer().await;
    let issuer = issuer.map_err(|error| refusal(RauthyError::Other(error)))?;
    let id = match &user.oidc_sub {
        Some(id) if user.oidc_issuer.as_ref() == Some(&issuer) => id.clone(),
        _ => {
            let created = rauthy.create(email, &user.username, role).await;
            let sub = created.map_err(refusal)?.id;
            let account = Account { issuer, sub };
            app.db.link_user(user.id, Some(&account)).await?;
            account.sub
        }
    };
    let password = request.new.as_ref().unwrap_or(&request.current);
    let account = rauthy
        .set_password(&id, email, &user.username, role, password)
        .await;
    let account = match account {
        Ok(account) => account,
        Err(RauthyError::Missing) => {
            app.db.link_user(user.id, None).await?;
            return Err(AdminError::new(
                StatusCode::CONFLICT,
                "the new account has been deleted, try again",
            ));
        }
        Err(error) => return Err(refusal(error)),
    };
    // Rauthy leaves out roles that it does not know.
    if !account.roles.iter().any(|name| name == role) {
        tracing::error!("Rauthy has no role {role:?}");
        return Err(AdminError::new(
            StatusCode::BAD_GATEWAY,
            format!("the single sign-on provider has no role {role:?}, an admin has to create it"),
        ));
    }
    app.db.finish_move(user.id).await?;
    tracing::info!(username = user.username, "moved to single sign-on");
    Ok(())
}

fn refusal(error: RauthyError) -> AdminError {
    match error {
        RauthyError::Exists => AdminError::new(
            StatusCode::CONFLICT,
            "there is an account with this email already; connect it by logging in there",
        ),
        RauthyError::Refused(message) => AdminError::bad_request(message),
        RauthyError::Missing | RauthyError::Other(_) => {
            tracing::error!("moving a user failed: {error:?}");
            AdminError::new(
                StatusCode::BAD_GATEWAY,
                "the single sign-on provider does not work right now, try again later",
            )
        }
    }
}

#[cfg(test)]
mod tests;
