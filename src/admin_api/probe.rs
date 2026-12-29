//! Trying out backends, OpenRouter accounts and MCP servers.

use std::{sync::Arc, time::Duration};

use axum::{
    Json,
    extract::{Path, State},
};
use serde_json::{Value, json};
use tokio::time::Instant;

use super::AdminError;
use crate::{api::TestMcpServerResponse, health, proxy::mcp_client::Connection, state::App};

const TEST_TIMEOUT: Duration = Duration::from_secs(60);
const MAX_MESSAGE_CHARS: usize = 500;

/// Checks a backend now and returns its health.
pub async fn check_backend(
    State(app): State<Arc<App>>,
    Path(id): Path<String>,
) -> Result<Json<Value>, AdminError> {
    let snapshot = app.live.snapshot();
    let (backend, pool) = snapshot
        .backends()
        .find(|(backend, _)| backend.id == id)
        .ok_or_else(|| AdminError::not_found(&id))?;
    health::check(&app, backend, pool).await;
    Ok(Json(json!(pool.health.get())))
}

/// Connects to an MCP server and asks for its tools.
pub async fn test_mcp_server(
    State(app): State<Arc<App>>,
    Path(id): Path<String>,
) -> Result<Json<TestMcpServerResponse>, AdminError> {
    let snapshot = app.live.snapshot();
    let mut servers = snapshot.config().mcp_servers.iter();
    let server = servers
        .find(|server| server.id == id)
        .ok_or_else(|| AdminError::not_found(&id))?;
    let start = Instant::now();
    let answer = async { Connection::open(server, None).await?.tools().await };
    let (message, tools) = match answer.await {
        Ok(tools) => (String::new(), tools),
        Err(error) => (error.detail(), Vec::new()),
    };
    Ok(Json(TestMcpServerResponse {
        ok: message.is_empty(),
        message: message.chars().take(MAX_MESSAGE_CHARS).collect(),
        tools: tools
            .into_iter()
            .map(|tool| tool.name.into_owned())
            .collect(),
        duration_ms: i64::try_from(start.elapsed().as_millis()).unwrap_or(i64::MAX),
    }))
}

/// Sends a request that costs next to nothing, to see whether the key and the model work.
pub async fn test_openrouter(
    State(app): State<Arc<App>>,
    Path(id): Path<String>,
) -> Result<Json<Value>, AdminError> {
    let snapshot = app.live.snapshot();
    let openrouter = &snapshot.config().openrouter;
    let account = openrouter
        .accounts
        .iter()
        .find(|account| account.id == id)
        .ok_or_else(|| AdminError::not_found(&id))?;
    let url = format!(
        "{}/chat/completions",
        openrouter.base_url.trim_end_matches('/')
    );
    let body = json!({
        "model": account.default_model,
        "max_tokens": 16,
        "messages": [{"role": "user", "content": "Say ok."}],
    });
    let mut request = app.http.post(url).json(&body).timeout(TEST_TIMEOUT);
    if let Some(key) = &account.api_key {
        request = request.bearer_auth(key.expose());
    }
    let start = Instant::now();
    let (ok, message) = match request.send().await {
        Ok(response) if response.status().is_success() => (true, String::new()),
        Ok(response) => {
            let status = response.status();
            let text = response.text().await.unwrap_or_default();
            (false, format!("{status}: {text}"))
        }
        Err(error) => (false, format!("{:#}", anyhow::Error::from(error))),
    };
    let message: String = message.chars().take(MAX_MESSAGE_CHARS).collect();
    let ms = u64::try_from(start.elapsed().as_millis()).unwrap_or(u64::MAX);
    Ok(Json(json!({
        "ok": ok,
        "message": message,
        "model": account.default_model,
        "duration_ms": ms,
    })))
}
