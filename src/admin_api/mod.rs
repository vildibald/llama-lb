//! The API of the admin UI.

mod error;
mod session;

use std::sync::Arc;

use axum::{
    Router, middleware,
    routing::{get, post},
};

pub use error::AdminError;

use crate::state::App;

pub fn routes(app: &Arc<App>) -> Router<Arc<App>> {
    let protected = Router::new()
        .route("/me", get(session::me))
        .route("/me/password", post(session::change_password))
        .route("/logout", post(session::logout))
        .layer(middleware::from_fn_with_state(
            Arc::clone(app),
            session::require_admin,
        ));
    let api = Router::new()
        .route("/login", post(session::login))
        .merge(protected);
    Router::new().nest("/admin/api", api)
}
