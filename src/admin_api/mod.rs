//! The API of the admin UI.

mod api;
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

use axum::{Router, middleware};

pub use error::AdminError;
pub use history::PeriodQuery;
pub use users::{Create as NewUser, Update as UserChange};

use crate::{
    api::{Server, account_public_routes, account_routes, admin_routes, monitoring_routes},
    state::App,
};

pub fn routes(app: &Arc<App>) -> Router<Arc<App>> {
    let admins_only = Router::new()
        .merge(admin_routes::<Server>())
        .merge(monitoring_routes::<Server>())
        .route_layer(middleware::from_fn(session::require_admin));
    let protected =
        account_routes::<Server>()
            .merge(admins_only)
            .layer(middleware::from_fn_with_state(
                Arc::clone(app),
                session::require_session,
            ));
    account_public_routes::<Server>().merge(protected)
}
