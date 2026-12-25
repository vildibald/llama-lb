//! Checks whether the backends answer, and takes dead ones out of routing.

use std::{collections::HashMap, sync::Arc, time::Duration};

use anyhow::{Context, Result, bail, ensure};
use reqwest::StatusCode;
use serde_json::Value;
use tokio::{
    task::JoinSet,
    time::{Instant, MissedTickBehavior, interval},
};

use crate::{
    config::{Backend, Engine},
    router::{Card, Pool},
    state::App,
};

const TICK: Duration = Duration::from_millis(500);

/// Checks every backend at its interval. Runs until it is aborted.
pub async fn run(app: Arc<App>) {
    let mut checked: HashMap<String, Instant> = HashMap::new();
    let mut running = JoinSet::new();
    let mut tick = interval(TICK);
    tick.set_missed_tick_behavior(MissedTickBehavior::Delay);
    loop {
        tick.tick().await;
        while running.try_join_next().is_some() {}
        let snapshot = app.live.snapshot();
        let config = &snapshot.config().health;
        checked.retain(|id, _| snapshot.backends().any(|(backend, _)| backend.id == *id));
        for (backend, pool) in snapshot.backends().filter(|(backend, _)| backend.enabled) {
            // Looked up every time: a backend that just failed is due sooner.
            let interval = Duration::from_secs(if pool.health.is_down() {
                config.dead_interval_secs
            } else {
                config.interval_secs
            });
            let due = checked
                .get(&backend.id)
                .is_none_or(|last| last.elapsed() >= interval);
            if due {
                checked.insert(backend.id.clone(), Instant::now());
                let (app, backend, pool) = (Arc::clone(&app), backend.clone(), Arc::clone(pool));
                running.spawn(async move { check(&app, &backend, &pool).await });
            }
        }
    }
}

/// Checks one backend now and records the result.
pub async fn check(app: &App, backend: &Backend, pool: &Pool) {
    let timeout = app.live.snapshot().config().health.timeout_secs;
    let timeout = Duration::from_secs(timeout);
    let result = probe(&app.http, backend, timeout).await;
    let has_card = matches!(backend.engine, Engine::Radiance | Engine::Wan2gp);
    if result.is_ok() && has_card && backend.serves_media() {
        read_card(&app.http, backend, pool, timeout).await;
    }
    report(app, pool, &result.map_err(|error| format!("{error:#}"))).await;
}

/// Where an engine describes the model of a backend.
pub fn card_url(backend: &Backend) -> Option<String> {
    let path = match backend.engine {
        Engine::Wan2gp => "/models",
        _ => "/v1/models",
    };
    let base = format!("{}{path}", backend.base_url.trim_end_matches('/'));
    let mut url = reqwest::Url::parse(&base).ok()?;
    let model = backend.upstream_model.as_ref().unwrap_or(&backend.model);
    // Names may contain slashes, which separate path segments for the engine too.
    url.path_segments_mut().ok()?.extend(model.split('/'));
    Some(url.into())
}

/// Reads what the model can do. The engines answer this without loading the model.
async fn read_card(http: &reqwest::Client, backend: &Backend, pool: &Pool, timeout: Duration) {
    let Some(url) = card_url(backend) else {
        return;
    };
    let read = async {
        let mut request = http.get(&url).timeout(timeout);
        if let Some(key) = &backend.api_key {
            request = request.bearer_auth(key.expose());
        }
        request
            .send()
            .await?
            .error_for_status()?
            .json::<Value>()
            .await
    };
    match read.await {
        // Absent while the model was never loaded and its config declares nothing.
        Ok(mut card) if card["capabilities"].is_object() => pool.set_card(Card {
            url,
            capabilities: card["capabilities"].take(),
        }),
        Ok(_) => {}
        Err(error) => {
            let error = error.without_url();
            tracing::debug!(backend = backend.id, "model card not read: {error}");
        }
    }
}

/// Records whether a backend answers, and tells the operator when that changed.
pub async fn report(app: &App, pool: &Pool, result: &Result<(), String>) {
    if !pool.health.set(result) {
        return;
    }
    let (kind, detail) = match result {
        Ok(()) => {
            tracing::info!(backend = pool.id, "backend is up");
            ("up", None)
        }
        Err(error) => {
            tracing::warn!(backend = pool.id, "backend is down: {error}");
            ("down", Some(error.as_str()))
        }
    };
    if let Err(error) = app.db.add_backend_event(&pool.id, kind, detail).await {
        tracing::warn!("{error:#}");
    }
}

async fn probe(http: &reqwest::Client, backend: &Backend, timeout: Duration) -> Result<()> {
    let get = async |path: &str| {
        let url = format!("{}{path}", backend.base_url.trim_end_matches('/'));
        let send = || {
            let mut request = http.get(&url).timeout(timeout);
            if let Some(key) = &backend.api_key {
                request = request.bearer_auth(key.expose());
            }
            request.send()
        };
        let result = match send().await {
            // The connection may have been an old one that the engine was just closing.
            Err(error) if !error.is_connect() && !error.is_timeout() => send().await,
            result => result,
        };
        result.map_err(reqwest::Error::without_url)
    };
    let health_path = match backend.engine {
        // It has no /health.
        Engine::ComfyUi if backend.health_path == "/health" => "/api/system_stats",
        _ => &backend.health_path,
    };
    let response = get(health_path).await?;
    if response.status() == StatusCode::NOT_FOUND {
        // Not every engine has a health endpoint, but all of them list their models.
        let status = get("/v1/models").await?.status();
        ensure!(status.is_success(), "/v1/models answered {status}");
        return Ok(());
    }
    let status = response.status();
    ensure!(status.is_success(), "{health_path} answered {status}");
    if backend.engine == Engine::Basalt {
        // It answers 200 even when it has no model in memory.
        let body: Value = response.json().await.context("reading the health answer")?;
        if body["loaded"] == false {
            bail!("no model is loaded");
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::{
        router::State,
        testing::{Mock, TestServer, chat, dead_url, eventually},
    };

    /// a1 is the mock, and no other backend is enabled.
    async fn server(url: String, engine: Engine) -> TestServer {
        TestServer::start(|c| {
            c.health.interval_secs = 1;
            c.health.dead_interval_secs = 1;
            c.routing.openrouter_fallback = false;
            c.backends[0].base_url = url;
            c.backends[0].engine = engine;
            c.backends[1].enabled = false;
            c.backends[2].enabled = false;
        })
        .await
    }

    fn health(server: &TestServer) -> crate::router::Health {
        let snapshot = server.app.live.snapshot();
        snapshot.backends().next().unwrap().1.health.get()
    }

    async fn check_first(server: &TestServer) -> State {
        let snapshot = server.app.live.snapshot();
        let (backend, pool) = snapshot.backends().next().unwrap();
        check(&server.app, backend, pool).await;
        pool.health.get().state
    }

    #[tokio::test]
    async fn understands_the_answers_of_the_engines() {
        let mock = Mock::start().await;
        for (engine, status, body, expected) in [
            (Engine::Radiance, 200, json!({"status": "ok"}), State::Up),
            (
                Engine::Radiance,
                503,
                json!({"status": "stuck"}),
                State::Down,
            ),
            (Engine::Basalt, 200, json!({"loaded": true}), State::Up),
            (Engine::Basalt, 200, json!({"loaded": false}), State::Down),
            // Strata can load an unloaded model on the next request.
            (Engine::Strata, 200, json!({"loaded": false}), State::Up),
            (Engine::Strata, 503, json!({"loaded": false}), State::Down),
            (Engine::Generic, 200, json!({"loaded": false}), State::Up),
            // Falls back to /v1/models, which the mock has.
            (Engine::Generic, 404, json!(null), State::Up),
        ] {
            let server = server(mock.url(), engine).await;
            mock.health(status, body);
            assert_eq!(check_first(&server).await, expected, "{engine:?} {status}");
        }
        let server = server(dead_url().await, Engine::Generic).await;
        assert_eq!(check_first(&server).await, State::Down);
        assert!(health(&server).last_error.is_some());
    }

    #[tokio::test]
    async fn a_dead_backend_gets_no_requests_until_it_is_back() {
        let mock = Mock::start().await;
        let server = server(mock.url(), Engine::Generic).await;
        assert_eq!(health(&server).state, State::Unknown);
        let task = tokio::spawn(run(Arc::clone(&server.app)));
        eventually(|| health(&server).state == State::Up).await;
        assert!(health(&server).last_seen.is_some());

        // A request that is already running is left alone.
        mock.hold(true);
        let running = server
            .post("/v1/chat/completions", &chat("model-a", true))
            .await;
        mock.health(500, json!(null));
        eventually(|| health(&server).state == State::Down).await;
        assert!(health(&server).down_since.is_some());
        let refused = server
            .post("/v1/chat/completions", &chat("model-a", true))
            .await;
        assert_eq!(refused.status(), 502);
        mock.hold(false);
        assert!(running.text().await.unwrap().contains("[DONE]"));

        mock.health(200, json!(null));
        eventually(|| health(&server).state == State::Up).await;
        let response = server
            .post("/v1/chat/completions", &chat("model-a", false))
            .await;
        assert_eq!(response.status(), 200);

        // An event is saved after the state has changed, and stopping the checks would lose it.
        let events = async || server.app.db.backend_events(Some("a1"), 10).await.unwrap();
        while events().await.len() < 3 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        task.abort();
        let events = events().await;
        let kinds: Vec<_> = events.iter().map(|e| e.kind.as_str()).collect();
        assert_eq!(kinds, ["up", "down", "up"]);
        assert!(events[1].detail.as_ref().unwrap().contains("500"));
        let other = server.app.db.backend_events(Some("b1"), 10).await.unwrap();
        assert_eq!(other, []);
    }

    #[tokio::test]
    async fn a_failed_connection_marks_the_backend_down_at_once() {
        for mark in [true, false] {
            let url = dead_url().await;
            let server = TestServer::start(|c| {
                c.health.mark_dead_on_connect_error = mark;
                c.routing.model_fallback = false;
                c.routing.openrouter_fallback = false;
                c.backends[2].base_url = url;
            })
            .await;
            server
                .post("/v1/chat/completions", &chat("model-b", false))
                .await;
            let snapshot = server.app.live.snapshot();
            let (_, pool) = snapshot.backends().nth(2).unwrap();
            assert_eq!(pool.health.is_down(), mark);
        }
    }

    #[tokio::test]
    async fn a_503_answer_does_not_mark_the_backend_down() {
        let mock = Mock::start().await;
        mock.status(503);
        let server = server(mock.url(), Engine::Generic).await;
        server
            .post("/v1/chat/completions", &chat("model-a", false))
            .await;
        assert_eq!(health(&server).state, State::Unknown);
    }

    #[tokio::test]
    async fn a_lost_connection_is_not_an_outage() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move {
            let mut buffer = [0; 1024];
            // Closes the first connection after the request, as if it had been idle for too long.
            let (mut first, _) = listener.accept().await.unwrap();
            assert_ne!(first.read(&mut buffer).await.unwrap(), 0);
            drop(first);
            let (mut second, _) = listener.accept().await.unwrap();
            assert_ne!(second.read(&mut buffer).await.unwrap(), 0);
            let answer = b"HTTP/1.1 200 OK\r\ncontent-length: 2\r\n\r\n{}";
            second.write_all(answer).await.unwrap();
        });
        let server = TestServer::start(|c| c.backends[0].base_url = url).await;
        let snapshot = server.app.live.snapshot();
        let (backend, pool) = snapshot.backends().next().unwrap();
        check(&server.app, backend, pool).await;
        assert_eq!(pool.health.get().state, State::Up);
    }
}
