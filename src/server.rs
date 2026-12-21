//! The HTTP server.

use std::{net::SocketAddr, sync::Arc};

use anyhow::{Context, Result};
use axum::{Router, routing::get};
use tokio::{
    net::TcpListener,
    signal::unix::{SignalKind, signal},
};

use crate::{proxy, state::App};

pub fn app(app: Arc<App>) -> Router {
    Router::new()
        .route("/healthz", get(|| async { "ok" }))
        .merge(proxy::routes())
        .with_state(app)
}

/// Serves until SIGTERM or Ctrl-C, then lets running requests finish.
pub async fn serve(addr: SocketAddr, state: Arc<App>) -> Result<()> {
    // Handlers are installed before listening, so a signal during startup is not lost. As PID 1 in
    // a container, the process would ignore SIGTERM without one.
    let mut terminate = signal(SignalKind::terminate()).context("installing SIGTERM handler")?;
    let mut interrupt = signal(SignalKind::interrupt()).context("installing SIGINT handler")?;
    let listener = TcpListener::bind(addr)
        .await
        .with_context(|| format!("listening on {addr}"))?;
    tracing::info!(%addr, "listening");
    axum::serve(listener, app(state))
        .with_graceful_shutdown(async move {
            tokio::select! {
                _ = terminate.recv() => {}
                _ = interrupt.recv() => {}
            }
            tracing::info!("shutting down");
        })
        .await
        .context("serving")
}
