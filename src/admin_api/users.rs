//! Users, their roles and the limits of their API keys.

use std::{collections::HashMap, sync::Arc};

use anyhow::Context;
use axum::{
    Extension, Json,
    extract::{Path, State},
    http::StatusCode,
};
use serde::Deserialize;

use super::{
    AdminError,
    session::{SSO_ONLY, Session},
    sso,
};
use crate::{
    api::{CreateUserResponse, Created, ListUsersResponse, SetUserPasswordBody, User},
    auth::password,
    db::{Change, NewUser, Patch, Role, Stored, UserRow, check_username},
    keys::check_names,
    live::ChangeError,
    state::App,
};

pub async fn list(State(app): State<Arc<App>>) -> Result<Json<ListUsersResponse>, AdminError> {
    let users = app.db.users().await?;
    let snapshot = app.live.snapshot();
    let config = snapshot.config();
    let limits: HashMap<_, _> = config.users.iter().map(|u| (u.id, &u.limits)).collect();
    let items: Vec<_> = users
        .into_iter()
        .map(|user| {
            let keys = config.api_keys.iter().filter_map(|key| key.user.as_ref());
            let keys = keys.filter(|owner| owner.id == user.id).count();
            // One the CLI has just added can be missing in the config for a moment.
            let limits = limits.get(&user.id).copied().cloned().unwrap_or_default();
            User {
                id: user.id,
                role: user.role,
                enabled: !user.disabled,
                keys: i64::try_from(keys).unwrap_or(i64::MAX),
                created_at: user.created_at,
                last_login_at: user.last_login_at,
                models: limits.models,
                openrouter_account: limits.openrouter_account,
                openrouter_model: limits.openrouter_model,
                openrouter_fallback: limits.openrouter_fallback,
                web_search: limits.web_search,
                files: limits.files,
                code_interpreter: limits.code_interpreter,
                max_storage_mb: limits.max_storage_mb.map(i64::from),
                mcp_servers: limits.mcp_servers,
                allow_model_fallback: limits.allow_model_fallback,
                max_slots: limits.max_slots.map(i64::from),
                sso: user.is_sso(),
                username: user.username,
            }
        })
        .collect();
    Ok(Json(ListUsersResponse { items }))
}

#[derive(Deserialize)]
pub struct Create {
    username: String,
    password: String,
    #[serde(default)]
    role: Role,
    /// Creates the account at Rauthy too, where the user then logs in.
    email: Option<String>,
    #[serde(flatten)]
    limits: Patch,
}

pub async fn create(
    State(app): State<Arc<App>>,
    Extension(session): Extension<Session>,
    Json(new): Json<Create>,
) -> Result<Created<CreateUserResponse>, AdminError> {
    let username = new.username;
    check_username(&username).map_err(|error| AdminError::bad_request(error.to_string()))?;
    let email = new.email.as_deref().map(str::trim);
    let account = match email.filter(|email| !email.is_empty()) {
        Some(email) => {
            // Checked before there is an account that would have to be taken back.
            check_names(&app.live.snapshot(), &new.limits)?;
            if app.db.user_by_name(&username).await?.is_some() {
                return Err(ChangeError::Exists(username).into());
            }
            let account = sso::new_account(&app, &username, email, new.role, &new.password);
            Some(account.await?)
        }
        None => None,
    };
    // Without a password here, the user logs in at the provider only.
    let password_hash = match account {
        Some(_) => String::new(),
        None => hash(new.password).await?,
    };
    let user = NewUser {
        username: username.clone(),
        password_hash,
        role: new.role,
        limits: new.limits,
        account: account.clone(),
    };
    let added = app
        .live
        .change_with(|snapshot, stored| {
            check_admin(stored, &session)?;
            check_names(snapshot, &user.limits)?;
            if stored.users.iter().any(|row| row.username == user.username) {
                return Err(ChangeError::Exists(user.username));
            }
            Ok(vec![Change::AddUser(user)])
        })
        .await;
    let snapshot = match added {
        Ok(snapshot) => snapshot,
        Err(error) => {
            if let Some(account) = &account {
                sso::delete_account(&app, &account.sub).await;
            }
            return Err(error.into());
        }
    };
    let mut users = snapshot.config().users.iter();
    let user = users.find(|user| user.username == username);
    let id = user.context("the new user is missing")?.id;
    Ok(Created(CreateUserResponse { id, username }))
}

#[derive(Deserialize)]
pub struct Update {
    role: Option<Role>,
    enabled: Option<bool>,
    #[serde(flatten)]
    limits: Patch,
}

pub async fn update(
    State(app): State<Arc<App>>,
    Extension(session): Extension<Session>,
    Path(id): Path<i64>,
    Json(update): Json<Update>,
) -> Result<StatusCode, AdminError> {
    let is_loss = update.role == Some(Role::Standard) || update.enabled == Some(false);
    if id == session.user.id && is_loss {
        return Err(AdminError::bad_request(
            "you cannot lock yourself out, another admin has to do it",
        ));
    }
    app.live
        .change_with(|snapshot, stored| {
            check_admin(stored, &session)?;
            check_names(snapshot, &update.limits)?;
            let mut user = find(stored, id)?;
            if user.sso && update.role.is_some_and(|role| role != user.role) {
                return Err(ChangeError::BadRequest(SSO_ONLY.to_owned()));
            }
            user.role = update.role.unwrap_or(user.role);
            user.disabled = update.enabled.map_or(user.disabled, |enabled| !enabled);
            user.limits.extend(update.limits);
            Ok(vec![Change::PutUser(user)])
        })
        .await?;
    Ok(StatusCode::NO_CONTENT)
}

pub async fn delete(
    State(app): State<Arc<App>>,
    Extension(session): Extension<Session>,
    Path(id): Path<i64>,
) -> Result<StatusCode, AdminError> {
    if id == session.user.id {
        return Err(AdminError::bad_request(
            "you cannot delete yourself, another admin has to do it",
        ));
    }
    app.live
        .change_with(|_, stored| {
            check_admin(stored, &session)?;
            Ok(vec![Change::RemoveUser(find(stored, id)?)])
        })
        .await?;
    Ok(StatusCode::NO_CONTENT)
}

/// For a user who has forgotten theirs. Ends all sessions of the user.
pub async fn set_password(
    State(app): State<Arc<App>>,
    Extension(session): Extension<Session>,
    Path(id): Path<i64>,
    Json(new): Json<SetUserPasswordBody>,
) -> Result<StatusCode, AdminError> {
    if id == session.user.id {
        return Err(AdminError::bad_request(
            "change your own password on the account page",
        ));
    }
    let user = app.db.user_by_id(id).await?;
    let user = user.ok_or_else(|| AdminError::not_found("the user"))?;
    if user.is_sso() {
        return Err(AdminError::bad_request(SSO_ONLY));
    }
    let hash = hash(new.password).await?;
    app.db.set_password(&user.username, &hash).await?;
    Ok(StatusCode::NO_CONTENT)
}

async fn hash(password: String) -> Result<String, AdminError> {
    password::hash(password)
        .await
        .map_err(|error| AdminError::bad_request(error.to_string()))
}

pub fn find(stored: &Stored, id: i64) -> Result<UserRow, ChangeError> {
    let mut users = stored.users.iter();
    users
        .find(|user| user.id == id)
        .cloned()
        .ok_or_else(|| ChangeError::NotFound("the user".to_owned()))
}

/// Checked again under the lock of the config: two admins who demote each other at the same moment
/// would leave none.
fn check_admin(stored: &Stored, session: &Session) -> Result<(), ChangeError> {
    let me = find(stored, session.user.id)?;
    if me.role == Role::Admin && !me.disabled {
        return Ok(());
    }
    Err(ChangeError::BadRequest(
        "you are not an admin any more".to_owned(),
    ))
}
