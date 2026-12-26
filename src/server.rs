//! The HTTP server.

use std::{future::Future, net::SocketAddr, sync::Arc};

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

use crate::{admin_api, install, openapi, proxy, state::App, ui, usage_page};

/// All routes. With a base path they exist both below it and at the root, so it does not matter
/// whether the reverse proxy removes the path.
pub fn app(app: Arc<App>) -> Router {
    let routes = Router::new()
        .route("/healthz", get(|| async { "ok" }))
        .merge(proxy::routes())
        .merge(admin_api::routes(&app))
        .merge(usage_page::routes(&app))
        .merge(install::routes())
        .merge(openapi::routes())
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
        // Nesting leaves out the base path with a slash at the end.
        routes
            .clone()
            .nest(base, routes)
            .route(&format!("{base}/"), get(ui::home))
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
    serve_with_shutdown(
        addr,
        state,
        async move {
            let _ = terminate.recv().await;
        },
        async move {
            let _ = interrupt.recv().await;
        },
    )
    .await
}

async fn serve_with_shutdown(
    addr: SocketAddr,
    state: Arc<App>,
    terminate: impl Future<Output = ()> + Send + 'static,
    interrupt: impl Future<Output = ()> + Send + 'static,
) -> Result<()> {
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
            () = terminate => {}
            () = interrupt => {}
        }
        tracing::info!("shutting down");
        shutdown.send_replace(true);
    })
    .await;
    let shutdown = *drain_state.shutdown.borrow();
    finish_drain(drain, shutdown).await?;
    result.context("serving")?;
    Ok(())
}

/// Joins the shutdown drain when shutdown started, otherwise aborts it.
///
/// When `axum::serve` returns without the shutdown flag set (it failed), the
/// drain task would wait for a flag that never comes, so aborting it is the
/// only way for `serve` to return.
async fn finish_drain(drain: tokio::task::JoinHandle<Result<()>>, shutdown: bool) -> Result<()> {
    if shutdown {
        drain
            .await
            .context("joining the Responses shutdown drain")?
    } else {
        drain.abort();
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::{
        fs,
        sync::atomic::{AtomicBool, Ordering},
        time::Duration,
    };

    use axum::serve::Listener as _;

    use super::*;
    use crate::{
        config::testing::config, db::Db, live::Live, metrics::Metrics, state::App,
        testing::TestServer,
    };

    #[tokio::test]
    async fn answers_with_and_without_the_base_path() {
        let server = TestServer::start(|c| c.server.public_base_path = "/llm/".into()).await;
        for path in ["/healthz", "/llm/healthz"] {
            assert_eq!(server.get(path).await.status(), 200, "{path}");
        }
        assert_eq!(server.get("/llm/v1/models").await.status(), 200);
        assert_eq!(server.get("/other/healthz").await.status(), 404);
    }

    #[tokio::test]
    async fn healthz_answers_ok_and_only_to_get() {
        let server = TestServer::start(|_| {}).await;
        let response = server.get("/healthz").await;
        assert_eq!(response.status(), 200);
        assert_eq!(response.text().await.unwrap(), "ok");
        let response = server
            .http
            .post(server.url("/healthz"))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), 405);
        // Without a base path there is no nested copy.
        assert_eq!(server.get("/llm/healthz").await.status(), 404);
    }

    #[tokio::test]
    async fn a_multi_segment_base_path_nests_the_whole_router() {
        let server = TestServer::start(|c| c.server.public_base_path = "/llm/v1".into()).await;
        for path in ["/healthz", "/llm/v1/healthz"] {
            assert_eq!(server.get(path).await.status(), 200, "{path}");
        }
        assert_eq!(server.get("/llm/v1/v1/models").await.status(), 200);
        // A prefix of the base path is not a base path.
        assert_eq!(server.get("/llm/healthz").await.status(), 404);
        assert_eq!(server.get("/v1/healthz").await.status(), 404);
    }

    #[tokio::test]
    async fn trailing_slashes_in_the_base_path_are_ignored() {
        let server = TestServer::start(|c| c.server.public_base_path = "/llm//".into()).await;
        for path in ["/healthz", "/llm/healthz"] {
            assert_eq!(server.get(path).await.status(), 200, "{path}");
        }
        assert_eq!(server.get("/other/healthz").await.status(), 404);
    }

    #[tokio::test]
    async fn without_delay_enables_tcp_nodelay_on_accepted_connections() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let mut tapped = without_delay(listener);
        let client = TcpStream::connect(addr).await.unwrap();
        let (accepted, _peer) = tapped.accept().await;
        assert!(accepted.nodelay().unwrap(), "TCP_NODELAY should be set");
        drop(client);
    }

    #[tokio::test]
    async fn serve_rejects_an_address_already_in_use() {
        let fixture = fixture().await;
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let error = serve(addr, Arc::clone(&fixture.app)).await.unwrap_err();
        assert!(
            format!("{error:#}").contains(&format!("listening on {addr}")),
            "{error:#}"
        );
        assert!(
            !*fixture.app.shutdown.borrow(),
            "a failed bind must not shut down"
        );
    }

    #[tokio::test]
    async fn serve_with_shutdown_stops_on_terminate_and_drains() {
        let fixture = fixture().await;
        let addr = free_addr().await;
        let (send, receive) = tokio::sync::oneshot::channel::<()>();
        let task = tokio::spawn(serve_with_shutdown(
            addr,
            Arc::clone(&fixture.app),
            async move {
                let _ = receive.await;
            },
            std::future::pending::<()>(),
        ));
        wait_until_serving(addr).await;
        send.send(()).unwrap();
        // Returning Ok means the drain task was joined, not aborted.
        task.await.unwrap().unwrap();
        assert!(*fixture.app.shutdown.borrow(), "shutdown should be flagged");
        assert!(
            reqwest::Client::new()
                .get(format!("http://{addr}/healthz"))
                .send()
                .await
                .is_err(),
            "the listener should be closed after shutdown"
        );
    }

    #[tokio::test]
    async fn serve_with_shutdown_stops_on_interrupt_and_drains() {
        let fixture = fixture().await;
        let addr = free_addr().await;
        let (send, receive) = tokio::sync::oneshot::channel::<()>();
        let task = tokio::spawn(serve_with_shutdown(
            addr,
            Arc::clone(&fixture.app),
            std::future::pending::<()>(),
            async move {
                let _ = receive.await;
            },
        ));
        wait_until_serving(addr).await;
        send.send(()).unwrap();
        task.await.unwrap().unwrap();
        assert!(*fixture.app.shutdown.borrow(), "shutdown should be flagged");
    }

    #[tokio::test]
    async fn finish_drain_joins_a_drain_that_succeeded() {
        let drain = tokio::spawn(async { Ok::<(), anyhow::Error>(()) });
        assert!(finish_drain(drain, true).await.is_ok());
    }

    #[tokio::test]
    async fn finish_drain_reports_a_failed_drain() {
        let drain = tokio::spawn(async { Err::<(), _>(anyhow::anyhow!("drain failed")) });
        let error = finish_drain(drain, true).await.unwrap_err();
        assert!(format!("{error:#}").contains("drain failed"), "{error:#}");
    }

    #[tokio::test]
    async fn finish_drain_reports_a_panicked_drain() {
        let drain = tokio::spawn(async {
            panic!("drain panicked");
        });
        let error = finish_drain(drain, true).await.unwrap_err();
        assert!(
            format!("{error:#}").contains("joining the Responses shutdown drain"),
            "{error:#}"
        );
        assert!(format!("{error:#}").contains("drain panicked"), "{error:#}");
    }

    #[tokio::test]
    async fn finish_drain_aborts_a_drain_that_never_started() {
        let finished = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&finished);
        let drain = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(100)).await;
            flag.store(true, Ordering::SeqCst);
            Ok::<(), anyhow::Error>(())
        });
        assert!(finish_drain(drain, false).await.is_ok());
        tokio::time::sleep(Duration::from_millis(150)).await;
        assert!(
            !finished.load(Ordering::SeqCst),
            "the aborted drain must not finish"
        );
    }

    /// An `App` without the HTTP server, so `serve` itself can be exercised.
    struct Fixture {
        app: Arc<App>,
        _dir: tempfile::TempDir,
    }

    async fn fixture() -> Fixture {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.yaml");
        let file = config();
        assert_eq!(file.problems(), Vec::<String>::new());
        fs::write(&path, include_str!("../tests/fixtures/config.yaml")).unwrap();
        let db = Db::open(&dir.path().join("test.sqlite")).await.unwrap();
        let live = Arc::new(Live::load(&path, file, db.clone()).await.unwrap());
        let (metrics, _records) = Metrics::new();
        let app = Arc::new(App::new(live, db, metrics).unwrap());
        Fixture { app, _dir: dir }
    }

    async fn free_addr() -> SocketAddr {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        listener.local_addr().unwrap()
    }

    async fn wait_until_serving(addr: SocketAddr) {
        let http = reqwest::Client::new();
        for _ in 0..500 {
            let serving = http
                .get(format!("http://{addr}/healthz"))
                .send()
                .await
                .is_ok_and(|response| response.status().is_success());
            if serving {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("server on {addr} did not start");
    }
}
