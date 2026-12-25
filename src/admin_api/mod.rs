//! The API of the admin UI.

mod api_keys;
mod diff;
mod entities;
mod error;
mod history;
mod my;
mod overview;
mod probe;
mod session;
mod settings;
mod slots;
mod sso;
#[cfg(test)]
mod tests;
mod users;

use std::sync::Arc;

use axum::{
    Router, middleware,
    routing::{get, post},
};

pub use error::AdminError;
pub use history::PeriodQuery;

use crate::{
    config::{Backend, Model, OpenRouterAccount},
    state::App,
};

pub fn routes(app: &Arc<App>) -> Router<Arc<App>> {
    let admins_only = Router::new()
        .nest("/users", users::routes())
        .nest("/backends", entities::routes::<Backend>())
        .route("/backends/{id}/check", post(probe::check_backend))
        .nest("/models", entities::routes::<Model>())
        .nest("/openrouter", entities::routes::<OpenRouterAccount>())
        .route("/openrouter/{id}/test", post(probe::test_openrouter))
        .nest("/keys", api_keys::routes())
        .route("/settings", get(settings::get).patch(settings::update))
        .route("/settings/reset", post(settings::reset))
        .route("/config/effective", get(settings::effective))
        .route("/config/diff", get(diff::get))
        .route("/overview", get(overview::get))
        .route("/events", get(overview::events))
        .route("/stats", get(history::stats))
        .route("/throughput", get(history::throughput))
        .route("/slot-usage", get(slots::history))
        .route("/slot-usage/live", get(slots::live))
        .route("/logs", get(history::logs))
        .route("/logs/stream", get(history::log_stream))
        .route("/backend-events", get(history::backend_events))
        .route_layer(middleware::from_fn(session::require_admin));
    let protected = Router::new()
        .route("/me", get(session::me))
        .route("/password", post(session::change_password))
        .route("/logout", post(session::logout))
        .route("/move", post(sso::move_user))
        .nest("/my", my::routes())
        .merge(admins_only)
        .layer(middleware::from_fn_with_state(
            Arc::clone(app),
            session::require_session,
        ));
    let api = Router::new()
        .route("/login", post(session::login))
        .route("/login-options", get(sso::options))
        // The session cookie belongs to the directory of the page that sets it, so the callback
        // has to be right here.
        .route("/oidc-login", get(sso::login))
        .route("/oidc-callback", get(sso::callback))
        .merge(protected);
    Router::new().nest("/admin/api", api)
}
