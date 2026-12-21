//! The HTTP server.

use std::net::SocketAddr;

use anyhow::{Context, Result};
use axum::{Router, routing::get};
use tokio::{
    net::TcpListener,
    signal::unix::{SignalKind, signal},
};

pub fn app() -> Router {
    Router::new().route("/healthz", get(|| async { "ok" }))
}

/// Serves until SIGTERM or Ctrl-C, then lets running requests finish.
pub async fn serve(addr: SocketAddr) -> Result<()> {
    // Handlers are installed before listening, so a signal during startup is not lost. As PID 1 in
    // a container, the process would ignore SIGTERM without one.
    let mut terminate = signal(SignalKind::terminate()).context("installing SIGTERM handler")?;
    let mut interrupt = signal(SignalKind::interrupt()).context("installing SIGINT handler")?;
    let listener = TcpListener::bind(addr)
        .await
        .with_context(|| format!("listening on {addr}"))?;
    tracing::info!(%addr, "listening");
    axum::serve(listener, app())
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
