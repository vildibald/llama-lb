//! The HTTP server.

use std::{net::SocketAddr, sync::Arc};

use anyhow::{Context, Result};
use axum::{
    Router,
    routing::get,
    serve::{ListenerExt, TapIo},
};
use tokio::{
    net::{TcpListener, TcpStream},
    signal::unix::{SignalKind, signal},
};

use crate::{admin_api, proxy, state::App, ui, usage_page};

/// All routes. With a base path they exist both below it and at the root, so it does not matter
/// whether the reverse proxy removes the path.
pub fn app(app: Arc<App>) -> Router {
    let routes = Router::new()
        .route("/healthz", get(|| async { "ok" }))
        .merge(proxy::routes())
        .merge(admin_api::routes(&app))
        .merge(usage_page::routes(&app))
        .merge(ui::routes());
    let snapshot = app.live.snapshot();
    let base = snapshot
        .config()
        .server
        .public_base_path
        .trim_end_matches('/');
    let routes = if base.is_empty() {
        routes
    } else {
        routes.clone().nest(base, routes)
    };
    routes.with_state(app)
}

/// Sends every token at once. By default, the system holds back a small packet until the previous one
/// was confirmed, which can take 40 ms.
pub fn without_delay(listener: TcpListener) -> TapIo<TcpListener, fn(&mut TcpStream)> {
    listener.tap_io(|connection| {
        if let Err(error) = connection.set_nodelay(true) {
            tracing::debug!("TCP_NODELAY not set: {error}");
        }
    })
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
    let shutdown = state.shutdown.clone();
    let drain_state = Arc::clone(&state);
    let drain_task_state = Arc::clone(&drain_state);
    let drain = tokio::spawn(async move {
        let mut shutdown = drain_task_state.shutdown.subscribe();
        let _ = shutdown.wait_for(|stop| *stop).await;
        drain_task_state.drain_responses().await
    });
    let result = axum::serve(
        without_delay(listener),
        app(state).into_make_service_with_connect_info::<SocketAddr>(),
    )
    .with_graceful_shutdown(async move {
        tokio::select! {
            _ = terminate.recv() => {}
            _ = interrupt.recv() => {}
        }
        tracing::info!("shutting down");
        shutdown.send_replace(true);
    })
    .await;
    let drain_result = if *drain_state.shutdown.borrow() {
        drain
            .await
            .context("joining the Responses shutdown drain")?
    } else {
        drain.abort();
        Ok(())
    };
    result.context("serving")?;
    drain_result
}

#[cfg(test)]
mod tests {
    use crate::testing::TestServer;

    #[tokio::test]
    async fn answers_with_and_without_the_base_path() {
        let server = TestServer::start(|c| c.server.public_base_path = "/llm/".into()).await;
        for path in ["/healthz", "/llm/healthz"] {
            assert_eq!(server.get(path).await.status(), 200, "{path}");
        }
        assert_eq!(server.get("/llm/v1/models").await.status(), 200);
        assert_eq!(server.get("/other/healthz").await.status(), 404);
    }
}
