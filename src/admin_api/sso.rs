//! Single sign-on: login at the OIDC provider, and moving users there.

use std::{collections::HashSet, sync::Arc};

use axum::{
    Extension, Json,
    extract::{Query, State},
    http::{HeaderMap, StatusCode, header},
    response::{AppendHeaders, IntoResponse, Response},
};

use super::{
    AdminError,
    session::{self, SSO_ONLY, Session},
    users::find,
};
use crate::{
    api::{
        Created, ExchangeOidcTokenBody, ImportUserBody, ImportUserResponse, LoginOptionsResponse,
        MoveToSsoBody, OidcCallbackQuery, OidcLoginQuery, RauthyAccount, SignedIn,
        SyncUsersResponse,
    },
    auth::{
        oidc::{Identity, LOGIN_SECS, Pending, Provider},
        password,
        rauthy::{Profile, Rauthy, RauthyError, RauthyUser},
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

    /// For programs, which cannot be sent to the page of the login.
    fn refusal(self) -> AdminError {
        let (status, message) = match self {
            Self::Unavailable => (
                StatusCode::BAD_GATEWAY,
                "the single sign-on provider does not work right now, try again later",
            ),
            Self::Failed => (
                StatusCode::INTERNAL_SERVER_ERROR,
                "internal error, see the server log",
            ),
            Self::Expired | Self::NotLoggedIn => (StatusCode::UNAUTHORIZED, "not logged in"),
            Self::NoRole => (
                StatusCode::FORBIDDEN,
                "the account has no role for llama-lb",
            ),
            Self::NameTaken => (
                StatusCode::FORBIDDEN,
                "a user with a password has this name already; they can connect the account in llama-lb",
            ),
            Self::BadName => (
                StatusCode::FORBIDDEN,
                "the name of the account cannot be a username",
            ),
            Self::Disabled => (StatusCode::FORBIDDEN, "the user is disabled"),
            Self::AccountTaken => (StatusCode::FORBIDDEN, "the account belongs to another user"),
        };
        AdminError {
            code: Some(self.code()),
            ..AdminError::new(status, message)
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
pub fn options(app: &App) -> Json<LoginOptionsResponse> {
    let sso = app.oidc.as_ref();
    let sso = sso.map(|provider| provider.config.name.clone());
    Json(LoginOptionsResponse { sso })
}

/// Sends the browser to the provider.
pub async fn login(
    State(app): State<Arc<App>>,
    Query(query): Query<OidcLoginQuery>,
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
    Query(query): Query<OidcCallbackQuery>,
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
    query: OidcCallbackQuery,
    headers: &HeaderMap,
) -> Result<String, Failure> {
    let pending = pending_cookie(headers)
        .and_then(|sealed| Pending::open(sealed, &app.live.keys))
        .ok_or(Failure::Expired)?;
    let identity = provider.finish(&pending, query).await?;
    let user = user_of(app, provider, identity, pending.connect).await?;
    let (_, cookie) = session::issue(app, &user)?;
    Ok(cookie)
}

/// Changes an ID token of another client, like llama-chat, into a session. That client has checked
/// that the token belongs to a login which it began.
pub async fn exchange(
    State(app): State<Arc<App>>,
    Json(request): Json<ExchangeOidcTokenBody>,
) -> Result<Json<SignedIn>, AdminError> {
    let provider = app.oidc.as_ref();
    let provider = provider
        .filter(|provider| !provider.config.token_clients.is_empty())
        .ok_or_else(|| AdminError::not_found("the exchange of tokens"))?;
    // First, so that a provider that is down does not look like a wrong token.
    provider.issuer().await.map_err(|error| {
        tracing::error!("the single sign-on provider is not available: {error:#}");
        Failure::Unavailable.refusal()
    })?;
    let identity = provider.accept(&request.id_token).await.map_err(|error| {
        tracing::warn!("refused an ID token: {error:#}");
        AdminError {
            code: Some(Failure::Failed.code()),
            ..AdminError::new(StatusCode::UNAUTHORIZED, "the ID token is not valid")
        }
    })?;
    let user = user_of(&app, provider, identity, None).await;
    let user = user.map_err(Failure::refusal)?;
    let (token, _) = session::issue(&app, &user)?;
    Ok(Json(SignedIn {
        username: user.username,
        role: user.role,
        token,
    }))
}

/// The user of an account, with the role from the provider. A new account gets a new user, unless
/// the user `connect` takes it.
async fn user_of(
    app: &App,
    provider: &Provider,
    identity: Identity,
    connect: Option<i64>,
) -> Result<User, Failure> {
    let Some(role) = provider.config.role(&identity.roles) else {
        tracing::warn!(sub = identity.account.sub, "login without a role");
        return Err(Failure::NoRole);
    };
    let user = match (app.db.user_by_account(&identity.account).await?, connect) {
        (Some(user), connect) if connect.is_none_or(|id| id == user.id) => user,
        (Some(_), _) => return Err(Failure::AccountTaken),
        (None, Some(id)) => connect_account(app, id, &identity.account).await?,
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
    Ok(user)
}

/// Gives a user who still has a password the account they have just logged in to.
async fn connect_account(app: &App, id: i64, account: &Account) -> Result<User, Failure> {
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

/// Creates an account at the provider for a user with a password, who logs in there from now on.
/// Ends all sessions of the user, and answers with a new one.
pub async fn move_user(
    State(app): State<Arc<App>>,
    Extension(session): Extension<Session>,
    Json(request): Json<MoveToSsoBody>,
) -> Result<(HeaderMap, Json<SignedIn>), AdminError> {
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

async fn create_account(app: &App, user: &User, request: MoveToSsoBody) -> Result<(), AdminError> {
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
    check_role(&account, role)?;
    app.db.finish_move(user.id).await?;
    tracing::info!(username = user.username, "moved to single sign-on");
    Ok(())
}

/// Rauthy leaves out roles that it does not know.
fn check_role(account: &RauthyUser, role: &str) -> Result<(), AdminError> {
    if account.roles.iter().any(|name| name == role) {
        return Ok(());
    }
    tracing::error!("Rauthy has no role {role:?}");
    Err(AdminError::new(
        StatusCode::BAD_GATEWAY,
        format!("the single sign-on provider has no role {role:?}, an admin has to create it"),
    ))
}

/// The provider with its API, if this server has a key for it.
fn rauthy_api(app: &App) -> Result<(&Provider, &Rauthy), AdminError> {
    app.oidc
        .as_ref()
        .and_then(|provider| Some((provider, provider.rauthy.as_ref()?)))
        .ok_or_else(|| AdminError::not_found("the API of Rauthy"))
}

async fn issuer_of(provider: &Provider) -> Result<String, AdminError> {
    let issuer = provider.issuer().await;
    issuer.map_err(|error| refusal(RauthyError::Other(error)))
}

/// Creates an account with a password for a user that an admin adds.
pub(super) async fn new_account(
    app: &App,
    username: &str,
    email: &str,
    role: Role,
    password: &str,
) -> Result<Account, AdminError> {
    let (provider, rauthy) = rauthy_api(app)?;
    let role = provider.config.role_name(role);
    let issuer = issuer_of(provider).await?;
    let created = rauthy.create(email, username, role).await;
    let id = match created {
        Ok(account) => account.id,
        Err(RauthyError::Exists) => {
            return Err(AdminError::new(
                StatusCode::CONFLICT,
                "there is an account with this email already; add it with \"Sync with Rauthy\"",
            ));
        }
        Err(error) => return Err(refusal(error)),
    };
    let account = rauthy
        .set_password(&id, email, username, role, password)
        .await;
    let checked = match account {
        Ok(account) => check_role(&account, role),
        Err(error) => Err(refusal(error)),
    };
    if let Err(error) = checked {
        delete_account(app, &id).await;
        return Err(error);
    }
    Ok(Account { issuer, sub: id })
}

/// Takes back an account that has just been created, after its user could not be added.
pub(super) async fn delete_account(app: &App, id: &str) {
    let Ok((_, rauthy)) = rauthy_api(app) else {
        return;
    };
    if let Err(error) = rauthy.delete(id).await {
        tracing::error!("the new account {id} stays in Rauthy: {error}");
    }
}

/// Takes over the roles of the linked users, and lists the accounts that have no user here.
pub async fn sync(
    State(app): State<Arc<App>>,
    Extension(session): Extension<Session>,
) -> Result<Json<SyncUsersResponse>, AdminError> {
    let (provider, rauthy) = rauthy_api(&app)?;
    let issuer = issuer_of(provider).await?;
    let ids = rauthy.ids().await.map_err(refusal)?;
    let users = app.db.users().await?;

    let mut updated = Vec::new();
    let mut problems = Vec::new();
    let mut linked = HashSet::new();
    for user in &users {
        let Some(sub) = user.oidc_sub.as_deref() else {
            continue;
        };
        if user.oidc_issuer.as_deref() != Some(issuer.as_str()) {
            continue;
        }
        linked.insert(sub);
        // A move that is not finished keeps the role from here.
        if !user.is_sso() {
            continue;
        }
        let name = &user.username;
        let profile = match rauthy.profile(sub).await {
            Ok(profile) => profile,
            Err(RauthyError::Missing) => {
                problems.push(format!("{name}: the account is gone from Rauthy"));
                continue;
            }
            Err(error) => return Err(refusal(error)),
        };
        if !profile.enabled {
            problems.push(format!("{name}: the account is disabled in Rauthy"));
        }
        match provider.config.role(&profile.roles) {
            None => problems.push(format!("{name}: no llama-lb role in Rauthy, cannot log in")),
            // Admins cannot demote themselves.
            Some(role) if role != user.role && user.id != session.user.id => {
                set_role(&app, user.id, role).await?;
                updated.push(name.clone());
            }
            Some(_) => {}
        }
    }

    let mut accounts = Vec::new();
    for id in ids.iter().filter(|id| !linked.contains(id.as_str())) {
        match rauthy.profile(id).await {
            Ok(profile) => accounts.push(listed(provider, profile)),
            // Deleted since the list was read.
            Err(RauthyError::Missing) => {}
            Err(error) => return Err(refusal(error)),
        }
    }
    Ok(Json(SyncUsersResponse {
        accounts,
        updated,
        problems,
    }))
}

fn listed(provider: &Provider, profile: Profile) -> RauthyAccount {
    RauthyAccount {
        username: profile.username().to_owned(),
        role: provider.config.role(&profile.roles),
        id: profile.id,
        email: profile.email,
        enabled: profile.enabled,
    }
}

/// Adds the user of an account, and gives the account the role.
pub async fn import(
    State(app): State<Arc<App>>,
    Json(request): Json<ImportUserBody>,
) -> Result<Created<ImportUserResponse>, AdminError> {
    let (provider, rauthy) = rauthy_api(&app)?;
    let issuer = issuer_of(provider).await?;
    let profile = match rauthy.profile(&request.id).await {
        Ok(profile) => profile,
        Err(RauthyError::Missing) => return Err(AdminError::not_found("the account")),
        Err(error) => return Err(refusal(error)),
    };
    let username = profile.username().to_owned();
    check_username(&username).map_err(|error| AdminError::bad_request(error.to_string()))?;
    let account = Account {
        issuer,
        sub: profile.id.clone(),
    };
    if app.db.user_by_account(&account).await?.is_some() {
        return Err(AdminError::new(
            StatusCode::CONFLICT,
            "the account has a user already",
        ));
    }
    // Checked before the account is changed. A name proves nothing, so a taken one is refused.
    if app.db.user_by_name(&username).await?.is_some() {
        return Err(AdminError::new(
            StatusCode::CONFLICT,
            format!("the name {username} is taken; that user can connect the account themselves"),
        ));
    }
    let config = &provider.config;
    let mut roles = profile.roles.clone();
    roles.retain(|name| *name != config.admin_role && *name != config.standard_role);
    let role = config.role_name(request.role);
    roles.push(role.to_owned());
    rauthy
        .set_roles(&profile.id, &roles)
        .await
        .map_err(refusal)?;
    let changed = rauthy.profile(&profile.id).await.map_err(refusal)?;
    check_role(
        &RauthyUser {
            id: changed.id,
            roles: changed.roles,
        },
        role,
    )?;

    let user = NewUser {
        username: username.clone(),
        password_hash: String::new(),
        role: request.role,
        limits: Patch::new(),
        account: Some(account),
    };
    app.live
        .change_with(|_, stored| {
            if stored.users.iter().any(|row| row.username == user.username) {
                return Err(ChangeError::Exists(user.username));
            }
            Ok(vec![Change::AddUser(user)])
        })
        .await?;
    tracing::info!(username, "added from single sign-on");
    Ok(Created(ImportUserResponse { username }))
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
