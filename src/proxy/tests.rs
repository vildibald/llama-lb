mod containers;
mod files;
mod vector_stores;

use std::{sync::Arc, time::Duration};

use axum::{
    body::{Body, Bytes},
    http::{HeaderMap, HeaderValue, header},
    response::IntoResponse,
};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use futures::{StreamExt, stream};
use reqwest::StatusCode;
use serde_json::{Value, json};

use crate::{
    config::{Api, Config, Modality, OpenRouterAccount, Scope, Secret},
    db::{
        ApiKeyRow, Change, Kind, NewConversation, NewConversationItem, NewResponse,
        NewResponseItem, Override, now_ms,
    },
    router::EndpointKind,
    testing::{
        Embedder, KEY, McpStandIn, Mock, SearXng, Searcher, TestServer, chat, dead_url, eventually,
        screenshot,
    },
};

async fn ids(server: &TestServer) -> Vec<String> {
    let body: Value = server.get("/v1/models").await.json().await.unwrap();
    let data = body["data"].as_array().unwrap();
    data.iter()
        .map(|m| m["id"].as_str().unwrap().to_owned())
        .collect()
}

#[tokio::test]
async fn lists_only_the_models_of_the_key() {
    let server = TestServer::start(|_| {}).await;
    assert_eq!(ids(&server).await, ["model-a", "default", "model-b"]);
    let server = TestServer::start(|c| c.api_keys[0].models = vec!["model-b".into()]).await;
    assert_eq!(ids(&server).await, ["model-b"]);
}

#[tokio::test]
async fn a_disabled_model_is_not_listed_and_its_names_are_free() {
    let server = TestServer::start(|c| {
        c.models[1].enabled = false;
        c.models[1].aliases = vec!["default".into()];
    })
    .await;
    assert_eq!(ids(&server).await, ["model-a", "default"]);
    let response = server
        .post("/v1/chat/completions", &chat("model-b", false))
        .await;
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn accepts_the_key_in_both_headers_only_when_valid() {
    let server = TestServer::start(|_| {}).await;
    for (name, value, expected) in [
        ("authorization", format!("Bearer {KEY}"), StatusCode::OK),
        ("authorization", format!("bearer {KEY}"), StatusCode::OK),
        ("x-api-key", KEY.to_owned(), StatusCode::OK),
        ("x-api-key", format!("{KEY}x"), StatusCode::UNAUTHORIZED),
        (
            "authorization",
            format!("Basic {KEY}"),
            StatusCode::UNAUTHORIZED,
        ),
        // user:test, test: and user:wrong
        ("authorization", "Basic dXNlcjp0ZXN0".into(), StatusCode::OK),
        ("authorization", "Basic dGVzdDo=".into(), StatusCode::OK),
        (
            "authorization",
            "Basic dXNlcjp3cm9uZw==".into(),
            StatusCode::UNAUTHORIZED,
        ),
        ("x-other", KEY.to_owned(), StatusCode::UNAUTHORIZED),
    ] {
        let request = server.http.get(server.url("/v1/models"));
        let response = request.header(name, &value).send().await.unwrap();
        assert_eq!(response.status(), expected, "{name}: {value}");
    }
}

#[tokio::test]
async fn rejects_a_disabled_key() {
    let server = TestServer::start(|c| c.api_keys[0].enabled = false).await;
    let response = server.get("/v1/models").await;
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    let body: Value = response.json().await.unwrap();
    assert_eq!(body["error"]["code"], "invalid_api_key");
}

#[tokio::test]
async fn a_key_works_until_it_expires() {
    for (expires_at, status) in [
        (now_ms() - 1, StatusCode::UNAUTHORIZED),
        (now_ms() + 3_600_000, StatusCode::OK),
    ] {
        let server = TestServer::start(|c| c.api_keys[0].expires_at = Some(expires_at)).await;
        assert_eq!(server.get("/v1/models").await.status(), status);
    }

    // Without a change of the config in between.
    let server = TestServer::start(|c| c.api_keys[0].expires_at = Some(now_ms() + 1000)).await;
    assert_eq!(server.get("/v1/models").await.status(), StatusCode::OK);
    tokio::time::sleep(Duration::from_millis(1100)).await;
    let response = server.get("/v1/models").await;
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    let body: Value = response.json().await.unwrap();
    assert_eq!(body["error"]["code"], "invalid_api_key");
}

/// Every client route that takes an API key, with the scopes that open it.
const SCOPED: &[(&str, &str, &[Scope])] = &[
    ("GET", "/v1/models", &[]),
    ("POST", "/v1/chat/completions", &[Scope::Chat]),
    ("POST", "/v1/completions", &[Scope::Chat]),
    ("POST", "/v1/embeddings", &[Scope::Embeddings]),
    ("POST", "/v1/messages", &[Scope::Chat]),
    ("POST", "/v1/messages/count_tokens", &[Scope::Chat]),
    ("POST", "/v1/responses", &[Scope::Responses]),
    ("POST", "/v1/responses/input_tokens", &[Scope::Responses]),
    ("POST", "/v1/responses/compact", &[Scope::Responses]),
    ("GET", "/v1/responses/x", &[Scope::Responses]),
    ("DELETE", "/v1/responses/x", &[Scope::Responses]),
    ("GET", "/v1/responses/x/input_items", &[Scope::Responses]),
    ("POST", "/v1/responses/x/cancel", &[Scope::Responses]),
    ("GET", "/v1/conversations", &[Scope::Responses]),
    ("POST", "/v1/conversations", &[Scope::Responses]),
    ("GET", "/v1/conversations/x", &[Scope::Responses]),
    ("POST", "/v1/conversations/x", &[Scope::Responses]),
    ("DELETE", "/v1/conversations/x", &[Scope::Responses]),
    ("GET", "/v1/conversations/x/items", &[Scope::Responses]),
    ("POST", "/v1/conversations/x/items", &[Scope::Responses]),
    ("GET", "/v1/conversations/x/items/y", &[Scope::Responses]),
    ("DELETE", "/v1/conversations/x/items/y", &[Scope::Responses]),
    ("GET", "/v1/files", &[Scope::Responses]),
    ("POST", "/v1/files", &[Scope::Responses]),
    ("GET", "/v1/files/x", &[Scope::Responses]),
    ("DELETE", "/v1/files/x", &[Scope::Responses]),
    ("GET", "/v1/files/x/content", &[Scope::Responses]),
    ("POST", "/v1/images/generations", &[Scope::Images]),
    ("POST", "/v1/images/edits", &[Scope::Images]),
    ("POST", "/v1/images/mask", &[Scope::Images]),
    ("GET", "/v1/videos", &[Scope::Videos]),
    ("GET", "/v1/videos?after=x", &[Scope::Videos]),
    ("POST", "/v1/videos", &[Scope::Videos]),
    ("GET", "/v1/videos/x", &[Scope::Videos]),
    ("DELETE", "/v1/videos/x", &[Scope::Videos]),
    ("GET", "/v1/videos/x/content", &[Scope::Videos]),
    (
        "GET",
        "/v1/loras?model=nope",
        &[Scope::Images, Scope::Videos],
    ),
    ("GET", "/comfyui/nope/queue", &[Scope::ComfyUi]),
    ("POST", "/comfyui/nope/prompt", &[Scope::ComfyUi]),
    ("POST", "/mcp", &[Scope::Mcp]),
];

#[tokio::test]
async fn a_key_opens_only_the_routes_of_its_scopes() {
    for scopes in [
        vec![],
        vec![Scope::Any],
        vec![Scope::Chat],
        vec![Scope::Responses],
        vec![Scope::Embeddings],
        vec![Scope::Images],
        vec![Scope::Videos],
        vec![Scope::ComfyUi],
        vec![Scope::Mcp],
        vec![Scope::Chat, Scope::Images],
    ] {
        let server = TestServer::start(|c| {
            c.api_keys[0].scopes.clone_from(&scopes);
            c.api_keys[0].files = true;
        })
        .await;
        for (method, path, needs) in SCOPED {
            let method = method.parse().unwrap();
            let request = server.http.request(method, server.url(path));
            let request = request.bearer_auth(KEY).json(&json!({"model": "nope"}));
            let response = request.send().await.unwrap();
            let status = response.status();
            assert_ne!(status, StatusCode::UNAUTHORIZED, "{path}");
            let opens = needs.is_empty()
                || scopes.contains(&Scope::Any)
                || needs.iter().any(|need| scopes.contains(need));
            assert_eq!(
                status != StatusCode::FORBIDDEN,
                opens,
                "{path} with {scopes:?}: {status}"
            );
        }
    }
}

#[tokio::test]
async fn a_missing_scope_is_named_in_the_format_of_the_api() {
    let server = TestServer::start(|c| c.api_keys[0].scopes = vec![Scope::Mcp]).await;
    let response = server.post("/v1/messages", &chat("model-a", false)).await;
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    let body: Value = response.json().await.unwrap();
    assert_eq!(body["error"]["type"], "permission_error");
    let message = body["error"]["message"].as_str().unwrap();
    assert!(message.ends_with("needs the scope chat"), "{message}");

    let response = server.get("/v1/loras?model=model-a").await;
    let body: Value = response.json().await.unwrap();
    let message = body["error"]["message"].as_str().unwrap();
    assert!(message.ends_with("scope images or videos"), "{message}");
}

#[tokio::test]
async fn records_the_last_use_without_reloading_the_config_each_time() {
    let server = TestServer::start(|_| {}).await;
    server.get("/v1/models").await;
    let used = async || {
        let stored = server.app.db.stored_config().await.unwrap();
        stored.api_keys.first().and_then(|row| row.last_used_at)
    };
    while used().await.is_none() {
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    let version = server.app.db.config_version().await.unwrap();
    server.app.db.touch_api_key("laptop").await.unwrap();
    assert_eq!(server.app.db.config_version().await.unwrap(), version);
}

/// A server whose a1, a2 and b1 are the given mocks.
async fn with_backends(mocks: [&Mock; 3]) -> TestServer {
    let urls = mocks.map(Mock::url);
    TestServer::start(|c| {
        for (backend, url) in c.backends.iter_mut().zip(urls) {
            backend.base_url = url;
        }
    })
    .await
}

async fn with_responses_backends(mocks: [&Mock; 3]) -> TestServer {
    let urls = mocks.map(Mock::url);
    TestServer::start(|c| {
        for (backend, url) in c.backends.iter_mut().zip(urls) {
            backend.base_url = url;
            backend.api.push(Api::Responses);
        }
    })
    .await
}

/// A small raw upstream for responses that the standard mock cannot express.
struct RawUpstream {
    url: String,
    task: tokio::task::JoinHandle<()>,
}

impl RawUpstream {
    async fn start(content_type: &'static str, chunks: Vec<Vec<u8>>) -> Self {
        Self::start_at("/v1/responses", content_type, chunks).await
    }

    async fn start_at(
        path: &'static str,
        content_type: &'static str,
        chunks: Vec<Vec<u8>>,
    ) -> Self {
        Self::start_at_with_headers(path, content_type, chunks, HeaderMap::new()).await
    }

    async fn start_with_headers(
        content_type: &'static str,
        chunks: Vec<Vec<u8>>,
        headers: HeaderMap,
    ) -> Self {
        Self::start_at_with_headers("/v1/responses", content_type, chunks, headers).await
    }

    async fn start_at_with_headers(
        path: &'static str,
        content_type: &'static str,
        chunks: Vec<Vec<u8>>,
        headers: HeaderMap,
    ) -> Self {
        let chunks = Arc::new(chunks);
        let headers = Arc::new(headers);
        let app = axum::Router::new().route(
            path,
            axum::routing::post(move || {
                let chunks = Arc::clone(&chunks);
                let headers = Arc::clone(&headers);
                async move {
                    let chunks = chunks
                        .iter()
                        .cloned()
                        .map(|chunk| Ok::<Bytes, std::io::Error>(Bytes::from(chunk)))
                        .collect::<Vec<_>>();
                    let body = Body::from_stream(stream::iter(chunks));
                    let mut response =
                        ([(header::CONTENT_TYPE, content_type)], body).into_response();
                    for (name, value) in headers.iter() {
                        response.headers_mut().insert(name.clone(), value.clone());
                    }
                    response
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let task = tokio::spawn(async move {
            axum::serve(crate::server::without_delay(listener), app)
                .await
                .unwrap();
        });
        Self { url, task }
    }
}

impl Drop for RawUpstream {
    fn drop(&mut self) {
        self.task.abort();
    }
}

async fn with_raw_responses_backend(upstream: &RawUpstream) -> TestServer {
    let url = upstream.url.clone();
    TestServer::start(move |config| {
        for backend in &mut config.backends {
            backend.base_url = url.clone();
            backend.api.push(Api::Responses);
        }
    })
    .await
}

/// An upstream whose response headers are held until the test releases them.
/// This makes the two-request preparation race deterministic.
struct GatedUpstream {
    url: String,
    requests: Arc<std::sync::Mutex<Vec<Value>>>,
    release: tokio::sync::watch::Sender<bool>,
    task: tokio::task::JoinHandle<()>,
}

impl GatedUpstream {
    async fn start() -> Self {
        let requests = Arc::new(std::sync::Mutex::new(Vec::new()));
        let handler_requests = Arc::clone(&requests);
        let (release, released) = tokio::sync::watch::channel(false);
        let app = axum::Router::new().route(
            "/v1/responses",
            axum::routing::post(move |axum::Json(body): axum::Json<Value>| {
                let requests = Arc::clone(&handler_requests);
                let mut released = released.clone();
                async move {
                    requests.lock().unwrap().push(body.clone());
                    released.wait_for(|value| *value).await.unwrap();
                    if body["stream"] == true {
                        let created = json!({
                            "type": "response.created",
                            "response": {"id": "resp_upstream", "status": "in_progress", "output": []}
                        });
                        let completed = json!({
                            "type": "response.completed",
                            "response": {"id": "resp_upstream", "status": "completed", "output": []}
                        });
                        let chunks = vec![sse_event(&created), sse_event(&completed)];
                        let body = Body::from_stream(stream::iter(chunks.into_iter().map(
                            |chunk| Ok::<Bytes, std::io::Error>(Bytes::from(chunk)),
                        )));
                        ([(header::CONTENT_TYPE, "text/event-stream")], body).into_response()
                    } else {
                        axum::Json(json!({
                            "id": "resp_upstream",
                            "status": "completed",
                            "output": []
                        }))
                        .into_response()
                    }
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let task = tokio::spawn(async move {
            axum::serve(crate::server::without_delay(listener), app)
                .await
                .unwrap();
        });
        Self {
            url,
            requests,
            release,
            task,
        }
    }

    fn requests(&self) -> Vec<Value> {
        self.requests.lock().unwrap().clone()
    }

    fn release(&self) {
        self.release.send_replace(true);
    }
}

impl Drop for GatedUpstream {
    fn drop(&mut self) {
        self.task.abort();
    }
}

async fn with_gated_responses_backend(upstream: &GatedUpstream) -> TestServer {
    let url = upstream.url.clone();
    TestServer::start(move |config| {
        for backend in &mut config.backends {
            backend.base_url = url.clone();
            backend.api.push(Api::Responses);
        }
    })
    .await
}

/// A chat-completions upstream that sends a `prompt_progress` chunk, then
/// (when held) waits before the first answer chunk. With `break_off`, the
/// stream errors right after the progress chunk, during prefill.
struct ProgressUpstream {
    url: String,
    requests: Arc<std::sync::Mutex<Vec<Value>>>,
    release: tokio::sync::watch::Sender<bool>,
    break_off: Arc<std::sync::Mutex<bool>>,
    task: tokio::task::JoinHandle<()>,
}

impl ProgressUpstream {
    async fn start() -> Self {
        let requests = Arc::new(std::sync::Mutex::new(Vec::new()));
        let handler_requests = Arc::clone(&requests);
        let (release, released) = tokio::sync::watch::channel(true);
        let break_off = Arc::new(std::sync::Mutex::new(false));
        let handler_break_off = Arc::clone(&break_off);
        let app = axum::Router::new().route(
            "/v1/chat/completions",
            axum::routing::post(move |axum::Json(body): axum::Json<Value>| {
                let requests = Arc::clone(&handler_requests);
                let break_off = Arc::clone(&handler_break_off);
                let released = released.clone();
                async move {
                    requests.lock().unwrap().push(body);
                    let chunks = vec![
                        "data: {\"choices\":[{\"delta\":{\"role\":\"assistant\",\"content\":null}}],\"prompt_progress\":{\"total\":1234,\"cache\":0,\"processed\":10,\"time_ms\":1}}\n\n"
                            .to_owned(),
                        "data: {\"choices\":[{\"delta\":{\"content\":\"hi\"},\"finish_reason\":null}]}\n\n"
                            .to_owned(),
                        "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n"
                            .to_owned(),
                        "data: [DONE]\n\n".to_owned(),
                    ];
                    let body = Body::from_stream(
                        stream::iter(chunks.into_iter().enumerate()).then(move |(i, chunk)| {
                            let mut released = released.clone();
                            let break_off = Arc::clone(&break_off);
                            async move {
                                if i == 1 {
                                    if *break_off.lock().unwrap() {
                                        return Err(std::io::Error::other(
                                            "upstream died in prefill",
                                        ));
                                    }
                                    released.wait_for(|value| *value).await.unwrap();
                                }
                                Ok::<Bytes, std::io::Error>(Bytes::from(chunk))
                            }
                        }),
                    );
                    ([(header::CONTENT_TYPE, "text/event-stream")], body).into_response()
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let task = tokio::spawn(async move {
            axum::serve(crate::server::without_delay(listener), app)
                .await
                .unwrap();
        });
        Self {
            url,
            requests,
            release,
            break_off,
            task,
        }
    }

    fn requests(&self) -> Vec<Value> {
        self.requests.lock().unwrap().clone()
    }

    fn hold(&self, hold: bool) {
        self.release.send_replace(!hold);
    }

    fn break_off(&self, break_off: bool) {
        *self.break_off.lock().unwrap() = break_off;
    }
}

impl Drop for ProgressUpstream {
    fn drop(&mut self) {
        self.task.abort();
    }
}

async fn with_progress_backend(upstream: &ProgressUpstream) -> TestServer {
    use crate::config::Engine;
    let url = upstream.url.clone();
    TestServer::start(move |config| {
        config.backends[0].base_url = url;
        config.backends[0].engine = Engine::Radiance;
        config.backends[1].enabled = false;
        config.backends[2].enabled = false;
    })
    .await
}

fn spawn_response_request(
    server: &TestServer,
    body: Value,
) -> tokio::task::JoinHandle<reqwest::Response> {
    let client = server.http.clone();
    let url = server.url("/v1/responses");
    tokio::spawn(async move {
        client
            .post(url)
            .bearer_auth(KEY)
            .json(&body)
            .send()
            .await
            .unwrap()
    })
}

fn response_request(model: &str, stream: bool) -> Value {
    // Existing pass-through tests deliberately use the stateless mode. The
    // Responses API default (`store: true`) is covered by the stateful tests.
    json!({"model": model, "input": "hi", "stream": stream, "store": false})
}

/// Invokes an operation through the forwarding handler directly. The main route
/// table is registered separately; keeping this helper here lets the forwarding
/// tests run before that integration lands.
async fn forward_operation(
    server: &TestServer,
    path: &'static str,
    kind: EndpointKind,
    takes_slot: bool,
    body: &Value,
) -> axum::response::Response {
    let endpoint = super::forward::Endpoint {
        path,
        api: Api::Responses,
        kind,
        takes_slot,
    };
    let mut headers = HeaderMap::new();
    headers.insert(
        header::AUTHORIZATION,
        HeaderValue::from_str(&format!("Bearer {KEY}")).unwrap(),
    );
    super::forward::handle(
        &server.app,
        endpoint,
        &headers,
        Body::from(serde_json::to_vec(body).unwrap()),
    )
    .await
}

async fn operation_json(response: axum::response::Response) -> Value {
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    serde_json::from_slice(&bytes).unwrap()
}

async fn operation_text(response: axum::response::Response) -> String {
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    String::from_utf8(bytes.to_vec()).unwrap()
}

fn user_message(text: &str) -> Value {
    json!({"role": "user", "content": text})
}

fn sse_events(text: &str) -> Vec<Value> {
    text.lines()
        .filter_map(|line| line.strip_prefix("data: "))
        .filter_map(|data| serde_json::from_str(data).ok())
        .collect()
}

fn sse_event(event: &Value) -> Vec<u8> {
    format!(
        "event: {}\ndata: {}\n\n",
        event["type"].as_str().unwrap(),
        event
    )
    .into_bytes()
}

fn non_replayable_partial_item() -> Value {
    json!({
        "id": "msg_partial",
        "type": "message",
        "status": "in_progress",
        "role": "assistant",
        "content": [{
            "type": "output_audio",
            "data": "UklGRg==",
            "format": {"type": "audio/wav"}
        }]
    })
}

async fn response_count(server: &TestServer) -> i64 {
    let mut tx = server.app.db.begin_write().await.unwrap();
    sqlx::query_scalar("SELECT COUNT(*) FROM response_state WHERE api_key_id = 'laptop'")
        .fetch_one(&mut *tx)
        .await
        .unwrap()
}

async fn wait_for_failure_cleanup(server: &TestServer, id: &str) -> bool {
    for _ in 0..500 {
        match server.app.db.load_response("laptop", id).await.unwrap() {
            None => return true,
            Some(row) if matches!(row.status.as_str(), "failed" | "cancelled") => return true,
            Some(_) => {}
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    false
}

async fn inject_terminal_update_failure(server: &TestServer) {
    let mut tx = server.app.db.begin_write().await.unwrap();
    sqlx::query(
        "CREATE TRIGGER inject_terminal_update_failure
         BEFORE UPDATE ON response_state
         WHEN NEW.status IN ('completed', 'failed', 'incomplete', 'cancelled')
         BEGIN SELECT RAISE(ABORT, 'injected terminal update failure'); END",
    )
    .execute(&mut *tx)
    .await
    .unwrap();
    tx.commit().await.unwrap();
}

async fn remove_terminal_update_failure(server: &TestServer) {
    let mut tx = server.app.db.begin_write().await.unwrap();
    sqlx::query("DROP TRIGGER inject_terminal_update_failure")
        .execute(&mut *tx)
        .await
        .unwrap();
    tx.commit().await.unwrap();
}

/// Keeps terminal persistence and every failed-cleanup attempt failing, while
/// counting the latter so a test can wait until retry work is actually running.
async fn inject_retry_failures(server: &TestServer) {
    let mut tx = server.app.db.begin_write().await.unwrap();
    sqlx::query("CREATE TABLE retry_attempts (id INTEGER PRIMARY KEY AUTOINCREMENT)")
        .execute(&mut *tx)
        .await
        .unwrap();
    sqlx::query(
        "CREATE TRIGGER inject_terminal_save_failure
         BEFORE UPDATE ON response_state
         WHEN NEW.status = 'completed'
         BEGIN SELECT RAISE(ABORT, 'injected terminal save failure'); END",
    )
    .execute(&mut *tx)
    .await
    .unwrap();
    sqlx::query(
        "CREATE TRIGGER inject_retry_failure
         BEFORE UPDATE ON response_state
         WHEN NEW.status = 'failed'
         BEGIN
             INSERT INTO retry_attempts (id) VALUES (NULL);
             SELECT RAISE(FAIL, 'injected retry failure');
         END",
    )
    .execute(&mut *tx)
    .await
    .unwrap();
    tx.commit().await.unwrap();
}

async fn retry_attempt_count(server: &TestServer) -> i64 {
    let mut tx = server.app.db.begin_write().await.unwrap();
    sqlx::query_scalar("SELECT COUNT(*) FROM retry_attempts")
        .fetch_one(&mut *tx)
        .await
        .unwrap()
}

async fn remove_retry_failures(server: &TestServer) {
    let mut tx = server.app.db.begin_write().await.unwrap();
    for statement in [
        "DROP TRIGGER IF EXISTS inject_retry_failure",
        "DROP TRIGGER IF EXISTS inject_terminal_save_failure",
        "DROP TABLE IF EXISTS retry_attempts",
    ] {
        sqlx::query(statement).execute(&mut *tx).await.unwrap();
    }
    tx.commit().await.unwrap();
}

async fn management_json(server: &TestServer, path: &str) -> Value {
    let response = server.get(path).await;
    assert_eq!(response.status(), StatusCode::OK, "{path}");
    response.json().await.unwrap()
}

async fn add_conversation_items<S: AsRef<str> + Sync>(
    server: &TestServer,
    conversation_id: &str,
    items: &[(S, Value)],
) {
    server
        .app
        .db
        .insert_conversation(&NewConversation::new("laptop", conversation_id))
        .await
        .unwrap();
    for (item_id, item) in items {
        server
            .app
            .db
            .insert_conversation_item(&NewConversationItem::new_append(
                "laptop",
                conversation_id,
                item_id.as_ref(),
                item.clone(),
            ))
            .await
            .unwrap();
    }
}

async fn add_response_state(server: &TestServer, response_id: &str, input: Value, output: Value) {
    let input_items = input.as_array().cloned().unwrap();
    let output_items = output.as_array().cloned().unwrap();
    let mut row = NewResponse::new(
        "laptop",
        response_id,
        "model-a",
        json!({"input": input.clone()}),
        input,
    );
    row.status = "completed".into();
    row.response = Some(json!({"id": response_id, "status": "completed", "output": output}));
    server.app.db.insert_response(&row).await.unwrap();
    for (position, item) in input_items.iter().chain(&output_items).enumerate() {
        let position = i64::try_from(position).unwrap();
        server
            .app
            .db
            .insert_response_item(&NewResponseItem::new(
                "laptop",
                response_id,
                position,
                item.clone(),
            ))
            .await
            .unwrap();
    }
}

#[tokio::test]
async fn passes_openai_requests_through() {
    let mock = Mock::start().await;
    let server = with_backends([&mock; 3]).await;
    let response = server
        .post("/v1/chat/completions", &chat("default", false))
        .await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.headers()["x-llama-lb-target"], "a1");
    assert_eq!(response.headers()["x-llama-lb-route"], "primary");
    let body: Value = response.json().await.unwrap();
    assert_eq!(body["choices"][0]["message"]["content"], "t0 t1 t2 ");

    let seen = mock.requests().remove(0);
    assert_eq!(seen.path, "/v1/chat/completions");
    // The alias is replaced, and the backend gets its own key instead of the client's.
    assert_eq!(seen.body["model"], "model-a");
    assert_eq!(seen.body["messages"], chat("", false)["messages"]);
    assert_eq!(
        seen.headers["authorization"],
        "Bearer backend-key-0123456789"
    );
}

#[tokio::test]
async fn names_the_tool_messages_of_a_long_chat() {
    let mock = Mock::start().await;
    let server = with_backends([&mock; 3]).await;
    let mut body = chat("default", false);
    let messages = body["messages"].as_array_mut().unwrap();
    for turn in 0..500 {
        let id = format!("call_{turn}");
        messages.push(json!({"role": "assistant", "content": null, "tool_calls": [
            {"id": id, "type": "function", "function": {
                "name": format!("tool_{turn}"), "arguments": "{}",
            }},
        ]}));
        messages.push(json!({"role": "tool", "tool_call_id": id, "content": "ok"}));
    }
    let mut named = body["messages"].clone();
    for (turn, pair) in named.as_array_mut().unwrap()[1..].chunks_mut(2).enumerate() {
        pair[1]["name"] = format!("tool_{turn}").into();
    }

    // Other formats have no such messages, so theirs are not read.
    for (path, expected) in [
        ("/v1/chat/completions", &named),
        ("/v1/messages", &body["messages"]),
    ] {
        let response = server.post(path, &body).await;
        assert_eq!(response.status(), StatusCode::OK);
        let seen = mock.requests().pop().unwrap();
        assert_eq!(seen.path, path);
        assert_eq!(&seen.body["messages"], expected);
    }
}

#[tokio::test]
async fn passes_responses_requests_through() {
    let mock = Mock::start().await;
    let server = with_responses_backends([&mock; 3]).await;
    let response = server
        .post("/v1/responses", &response_request("default", false))
        .await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.headers()["x-llama-lb-target"], "a1");
    let body: Value = response.json().await.unwrap();
    assert_eq!(body["object"], "response");
    assert_eq!(body["output"][0]["content"][0]["text"], "t0 t1 t2 ");

    let seen = mock.requests().remove(0);
    assert_eq!(seen.path, "/v1/responses");
    assert_eq!(seen.body["model"], "model-a");
    assert_eq!(seen.body["input"], "hi");
    assert_eq!(seen.body["store"], false);
    assert_eq!(seen.body["background"], false);
    assert_eq!(
        seen.headers["authorization"],
        "Bearer backend-key-0123456789"
    );
}

#[tokio::test]
async fn omitted_store_preserves_legacy_stateless_input() {
    let mock = Mock::start().await;
    let server = with_responses_backends([&mock; 3]).await;
    let input = json!([
        {
            "role": "assistant",
            "content": [{"type": "output_text", "text": "legacy"}]
        },
        {"type": "local_shell_call", "call_id": "shell", "action": {}},
        {"type": "future_item", "value": 1}
    ]);
    let response = server
        .post(
            "/v1/responses",
            &json!({"model": "model-a", "input": input}),
        )
        .await;
    assert_eq!(response.status(), StatusCode::OK);
    let seen = mock.requests().remove(0);
    assert_eq!(seen.body["input"], input);
    assert_eq!(seen.body["store"], false);
    assert_eq!(response_count(&server).await, 0);
}

#[tokio::test]
async fn responses_operations_use_their_own_routes_without_persistence() {
    let mock = Mock::start().await;
    let server = with_responses_backends([&mock; 3]).await;
    let request = json!({"model": "model-a", "input": "hi"});

    let response = server.post("/v1/responses/input_tokens", &request).await;
    assert_eq!(response.status(), StatusCode::OK);
    let body: Value = response.json().await.unwrap();
    assert_eq!(body["object"], "response.input_tokens");
    assert!(body["input_tokens"].as_u64().is_some());

    let response = server.post("/v1/responses/compact", &request).await;
    assert_eq!(response.status(), StatusCode::OK);
    let body: Value = response.json().await.unwrap();
    assert_eq!(body["object"], "response.compaction");
    assert!(body["output"].is_array());
    for field in ["input_tokens", "output_tokens", "total_tokens"] {
        assert!(body["usage"][field].as_u64().is_some(), "{field}");
    }
    let id = body["id"].as_str().unwrap();
    assert!(
        server
            .app
            .db
            .load_response("laptop", id)
            .await
            .unwrap()
            .is_none()
    );

    let requests = mock.requests();
    assert_eq!(requests.len(), 2);
    assert_eq!(requests[0].path, "/v1/responses/input_tokens");
    assert_eq!(requests[1].path, "/v1/responses/compact");
    for request in requests {
        assert!(request.body.get("store").is_none());
        assert!(request.body.get("background").is_none());
        assert!(request.body.get("stream").is_none());
    }
    eventually(|| server.in_flight() == 0).await;
}

#[tokio::test]
async fn response_operations_reconstruct_history_and_keep_the_backend_pin() {
    let first = Mock::start().await;
    let second = Mock::start().await;
    let third = Mock::start().await;
    let server = with_responses_backends([&first, &second, &third]).await;
    let mut request = response_request("model-a", false);
    request["store"] = json!(true);
    request["input"] = json!("first");
    let response = server.post("/v1/responses", &request).await;
    assert_eq!(response.status(), StatusCode::OK);
    let first_body: Value = response.json().await.unwrap();
    let first_id = first_body["id"].as_str().unwrap().to_owned();
    eventually(|| server.in_flight() == 0).await;

    let continuation = json!({
        "input": "next",
        "previous_response_id": first_id,
        "store": false
    });
    let response = forward_operation(
        &server,
        "/v1/responses/input_tokens",
        EndpointKind::ResponsesInputTokens,
        false,
        &continuation,
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.headers()["x-llama-lb-target"], "a1");
    operation_json(response).await;

    let response = forward_operation(
        &server,
        "/v1/responses/compact",
        EndpointKind::ResponsesCompact,
        true,
        &continuation,
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.headers()["x-llama-lb-target"], "a1");
    operation_json(response).await;

    let requests = first.requests();
    assert_eq!(requests.len(), 3);
    assert_eq!(requests[1].path, "/v1/responses/input_tokens");
    assert_eq!(requests[2].path, "/v1/responses/compact");
    for seen in &requests[1..] {
        assert_eq!(seen.body["model"], "model-a");
        assert_eq!(seen.body["input"].as_array().unwrap().len(), 3);
        assert!(seen.body.get("previous_response_id").is_none());
        assert!(seen.body.get("store").is_none());
    }
    assert!(second.requests().is_empty());
    assert!(third.requests().is_empty());

    let mismatch = json!({
        "model": "model-b",
        "input": "no",
        "previous_response_id": first_id,
        "store": false
    });
    let response = forward_operation(
        &server,
        "/v1/responses/input_tokens",
        EndpointKind::ResponsesInputTokens,
        false,
        &mismatch,
    )
    .await;
    assert_eq!(response.status(), StatusCode::CONFLICT);
    assert_eq!(first.requests().len(), 3);
    eventually(|| server.in_flight() == 0).await;
}

#[tokio::test]
async fn response_operations_normalize_successful_upstream_bodies() {
    let input_upstream = RawUpstream::start_at(
        "/v1/responses/input_tokens",
        "application/json",
        vec![
            serde_json::to_vec(&json!({
                "object": "response",
                "input_tokens": 7
            }))
            .unwrap(),
        ],
    )
    .await;
    let input_server = with_raw_responses_backend(&input_upstream).await;
    let response = forward_operation(
        &input_server,
        "/v1/responses/input_tokens",
        EndpointKind::ResponsesInputTokens,
        false,
        &json!({"model": "model-a", "input": "hi"}),
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    let body = operation_json(response).await;
    assert_eq!(body["object"], "response.input_tokens");
    assert_eq!(body["input_tokens"], 7);

    let compact_upstream = RawUpstream::start_at(
        "/v1/responses/compact",
        "application/json",
        vec![
            serde_json::to_vec(&json!({
                "id": "resp_raw",
                "object": "response",
                "created_at": 0,
                "output": [
                    {"id": "cmp_raw", "type": "compaction", "encrypted_content": "raw"},
                    {
                        "id": "msg_retained",
                        "type": "message",
                        "role": "assistant",
                        "status": "completed",
                        "content": [{"type": "output_text", "text": "retained"}]
                    }
                ],
                "usage": {"input_tokens": 3, "output_tokens": 4, "total_tokens": 7}
            }))
            .unwrap(),
        ],
    )
    .await;
    let compact_server = with_raw_responses_backend(&compact_upstream).await;
    let response = forward_operation(
        &compact_server,
        "/v1/responses/compact",
        EndpointKind::ResponsesCompact,
        true,
        &json!({"model": "model-a", "input": "hi"}),
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    let body = operation_json(response).await;
    assert_eq!(body["object"], "response.compaction");
    assert_eq!(body["output"][0]["id"], "cmp_raw");
    assert_eq!(body["output"][1]["id"], "msg_retained");
    assert_eq!(body["usage"]["total_tokens"], 7);
    eventually(|| compact_server.in_flight() == 0).await;
}

#[tokio::test]
async fn malformed_response_operation_bodies_are_rejected() {
    let cases = vec![
        (
            "/v1/responses/input_tokens",
            EndpointKind::ResponsesInputTokens,
            false,
            b"{not-json}".to_vec(),
        ),
        (
            "/v1/responses/input_tokens",
            EndpointKind::ResponsesInputTokens,
            false,
            serde_json::to_vec(&json!({"input_tokens": "11"})).unwrap(),
        ),
        (
            "/v1/responses/compact",
            EndpointKind::ResponsesCompact,
            true,
            serde_json::to_vec(&json!({
                "output": {},
                "usage": {"input_tokens": 1, "output_tokens": 2, "total_tokens": 3}
            }))
            .unwrap(),
        ),
        (
            "/v1/responses/compact",
            EndpointKind::ResponsesCompact,
            true,
            serde_json::to_vec(&json!({
                "output": [],
                "usage": {"input_tokens": 1, "output_tokens": 2}
            }))
            .unwrap(),
        ),
        (
            "/v1/responses/compact",
            EndpointKind::ResponsesCompact,
            true,
            serde_json::to_vec(&json!({
                "object": "response",
                "output": [{
                    "id": "msg_ordinary",
                    "type": "message",
                    "role": "assistant",
                    "content": [{"type": "output_text", "text": "not a compaction"}]
                }],
                "usage": {"input_tokens": 1, "output_tokens": 2, "total_tokens": 3}
            }))
            .unwrap(),
        ),
    ];
    for (path, kind, takes_slot, raw) in cases {
        let upstream = RawUpstream::start_at(path, "application/json", vec![raw]).await;
        let server = with_raw_responses_backend(&upstream).await;
        let response = forward_operation(
            &server,
            path,
            kind,
            takes_slot,
            &json!({"model": "model-a", "input": "hi"}),
        )
        .await;
        assert_eq!(response.status(), StatusCode::BAD_GATEWAY, "{path}");
        let error = operation_json(response).await;
        assert_eq!(error["error"]["type"], "server_error", "{path}");
    }
}

#[tokio::test]
async fn unsupported_response_operations_pass_through_the_upstream_error() {
    let upstream = RawUpstream::start(
        "application/json",
        vec![
            serde_json::to_vec(&json!({
                "id": "resp_mock",
                "object": "response",
                "status": "completed",
                "output": [],
                "usage": {"input_tokens": 1, "output_tokens": 2, "total_tokens": 3}
            }))
            .unwrap(),
        ],
    )
    .await;
    let server = with_raw_responses_backend(&upstream).await;
    for (path, kind, takes_slot) in [
        (
            "/v1/responses/input_tokens",
            EndpointKind::ResponsesInputTokens,
            false,
        ),
        (
            "/v1/responses/compact",
            EndpointKind::ResponsesCompact,
            true,
        ),
    ] {
        let response = forward_operation(
            &server,
            path,
            kind,
            takes_slot,
            &json!({"model": "model-a", "input": "hi"}),
        )
        .await;
        assert_eq!(response.status(), StatusCode::NOT_FOUND, "{path}");
        operation_text(response).await;
    }
}

#[tokio::test]
async fn oversized_response_operation_bodies_are_rejected() {
    let chunk = vec![b'x'; 1 << 20];
    let mut chunks = (0..32).map(|_| chunk.clone()).collect::<Vec<_>>();
    chunks.push(vec![b'x']);
    let upstream =
        RawUpstream::start_at("/v1/responses/input_tokens", "application/json", chunks).await;
    let server = with_raw_responses_backend(&upstream).await;
    let response = forward_operation(
        &server,
        "/v1/responses/input_tokens",
        EndpointKind::ResponsesInputTokens,
        false,
        &json!({"model": "model-a", "input": "hi"}),
    )
    .await;
    assert_eq!(response.status(), StatusCode::BAD_GATEWAY);
}

#[tokio::test]
async fn rejects_malformed_or_unsupported_responses_fields_before_forwarding() {
    let mock = Mock::start().await;
    let server = with_responses_backends([&mock; 3]).await;
    for (field, value) in [
        ("previous_response_id", json!(1)),
        ("previous_response_id", json!("")),
        ("conversation", json!(1)),
        ("conversation", json!({})),
        ("prompt", json!({"id": "pmpt_1"})),
        ("store", json!(1)),
        ("store", json!("true")),
        ("background", json!(1)),
        ("background", json!("true")),
    ] {
        let mut body = response_request("model-a", false);
        body[field] = value;
        let response = server.post("/v1/responses", &body).await;
        assert_eq!(response.status(), StatusCode::BAD_REQUEST, "{field}");
        let error: Value = response.json().await.unwrap();
        assert_eq!(error["error"]["type"], "invalid_request_error");
        if field == "prompt" {
            assert_eq!(error["error"]["code"], "saved_prompts_deprecated");
            assert_eq!(error["error"]["param"], "prompt");
        }
    }
    let mut conflicting = response_request("model-a", false);
    conflicting["previous_response_id"] = json!("resp_1");
    conflicting["conversation"] = json!("conv_1");
    assert_eq!(
        server.post("/v1/responses", &conflicting).await.status(),
        StatusCode::BAD_REQUEST
    );
    assert!(mock.requests().is_empty());

    let mut body = response_request("model-a", false);
    body["previous_response_id"] = Value::Null;
    body["conversation"] = Value::Null;
    body["prompt"] = Value::Null;
    body["background"] = Value::Null;
    let response = server.post("/v1/responses", &body).await;
    assert_eq!(response.status(), StatusCode::OK);
    response.json::<Value>().await.unwrap();
    let seen = mock.requests().pop().unwrap();
    assert_eq!(seen.body["store"], false);
    assert_eq!(seen.body["background"], false);
    assert!(!seen.body.as_object().unwrap().contains_key("prompt"));
}

#[tokio::test]
async fn rejects_background_combinations_that_need_no_generation() {
    let mock = Mock::start().await;
    let server = with_responses_backends([&mock; 3]).await;
    for body in [
        json!({
            "model": "model-a",
            "input": "hi",
            "store": false,
            "background": true
        }),
        json!({
            "model": "model-a",
            "input": "hi",
            "store": true,
            "background": true,
            "stream": true
        }),
    ] {
        let response = server.post("/v1/responses", &body).await;
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        let error: Value = response.json().await.unwrap();
        assert_eq!(error["error"]["type"], "invalid_request_error");
    }
    assert!(mock.requests().is_empty());
}

#[tokio::test]
async fn background_responses_return_snapshots_and_complete() {
    let mock = Mock::start().await;
    mock.hold(true);
    let server = with_responses_backends([&mock; 3]).await;
    let request = json!({
        "model": "model-a",
        "input": "hello",
        "store": true,
        "background": true
    });
    let response = tokio::time::timeout(
        Duration::from_secs(1),
        server.post("/v1/responses", &request),
    )
    .await
    .expect("background creation waited for generation");
    assert_eq!(response.status(), StatusCode::OK);
    let initial: Value = response.json().await.unwrap();
    let id = initial["id"].as_str().unwrap().to_owned();
    assert!(id.starts_with("resp_"));
    assert_eq!(initial["object"], "response");
    assert!(matches!(
        initial["status"].as_str(),
        Some("queued" | "in_progress")
    ));
    assert_eq!(initial["output"], json!([]));
    assert_eq!(initial["background"], true);

    let fetched = server.get(&format!("/v1/responses/{id}")).await;
    assert_eq!(fetched.status(), StatusCode::OK);
    let snapshot: Value = fetched.json().await.unwrap();
    assert_eq!(snapshot["id"], id);
    assert!(matches!(
        snapshot["status"].as_str(),
        Some("queued" | "in_progress")
    ));
    eventually(|| server.in_flight() == 1).await;

    mock.hold(false);
    let mut completed = None;
    for _ in 0..500 {
        if let Some(stored) = server.app.db.load_response("laptop", &id).await.unwrap()
            && stored.status == "completed"
        {
            completed = Some(stored);
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let completed = completed.expect("background response did not complete");
    assert_eq!(completed.response.as_ref().unwrap()["id"], id);
    assert_eq!(
        completed.backend_base_url.as_deref(),
        Some(mock.url().as_str())
    );
    let fetched = management_json(&server, &format!("/v1/responses/{id}")).await;
    assert_eq!(fetched["status"], "completed");
    assert_eq!(fetched["output"][0]["content"][0]["text"], "t0 t1 t2 ");
    let cancel = server
        .http
        .post(server.url(&format!("/v1/responses/{id}/cancel")))
        .bearer_auth(KEY)
        .send()
        .await
        .unwrap();
    assert_eq!(cancel.status(), StatusCode::CONFLICT);
    eventually(|| server.in_flight() == 0).await;
    let target = completed
        .backend_id
        .as_deref()
        .expect("completed background response has a backend")
        .to_owned();
    eventually(|| server.app.metrics.recent(&target).len() == 1).await;
    let record = server.app.metrics.recent(&target).pop().unwrap();
    assert_eq!(record.status, 200);
    assert_eq!(
        (record.sample.prompt_tokens, record.sample.completion_tokens),
        (Some(10), Some(3))
    );
    let seen = mock.requests().pop().unwrap();
    assert_eq!(seen.body["stream"], false);
    assert_eq!(seen.body["store"], false);
    assert_eq!(seen.body["background"], false);
}

#[tokio::test]
async fn background_upstream_errors_become_failed_snapshots() {
    let mock = Mock::start().await;
    mock.status(500);
    let server = with_responses_backends([&mock; 3]).await;
    let request = json!({
        "model": "model-a",
        "input": "hello",
        "store": true,
        "background": true
    });
    let response = server.post("/v1/responses", &request).await;
    assert_eq!(response.status(), StatusCode::OK);
    let initial: Value = response.json().await.unwrap();
    let id = initial["id"].as_str().unwrap().to_owned();
    let mut failed = None;
    for _ in 0..500 {
        if let Some(stored) = server.app.db.load_response("laptop", &id).await.unwrap()
            && stored.status == "failed"
        {
            failed = Some(stored);
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(failed.is_some(), "background response did not fail");
    let fetched = management_json(&server, &format!("/v1/responses/{id}")).await;
    assert_eq!(fetched["id"], id);
    assert_eq!(fetched["status"], "failed");
    eventually(|| server.in_flight() == 0).await;
}

#[tokio::test]
async fn background_cleanup_retries_after_transient_database_failure() {
    let mock = Mock::start().await;
    mock.hold(true);
    let server = with_responses_backends([&mock; 3]).await;
    let response = server
        .post(
            "/v1/responses",
            &json!({
                "model": "model-a",
                "input": "hello",
                "store": true,
                "background": true
            }),
        )
        .await;
    let initial: Value = response.json().await.unwrap();
    let id = initial["id"].as_str().unwrap().to_owned();
    eventually(|| server.in_flight() == 1).await;

    inject_terminal_update_failure(&server).await;
    mock.hold(false);
    // Let the terminal save and the first cleanup attempt both hit the trigger.
    eventually(|| server.in_flight() == 0).await;
    remove_terminal_update_failure(&server).await;

    assert!(wait_for_failure_cleanup(&server, &id).await);
    let stored = server
        .app
        .db
        .load_response("laptop", &id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(stored.status, "failed");
    assert_eq!(
        stored.response.as_ref().unwrap()["error"]["code"],
        "server_error"
    );
}

#[tokio::test]
async fn background_retry_remains_cancellable() {
    let mock = Mock::start().await;
    mock.hold(true);
    let server = with_responses_backends([&mock; 3]).await;
    let response = server
        .post(
            "/v1/responses",
            &json!({
                "model": "model-a",
                "input": "hello",
                "store": true,
                "background": true
            }),
        )
        .await;
    let initial: Value = response.json().await.unwrap();
    let id = initial["id"].as_str().unwrap().to_owned();
    eventually(|| server.in_flight() == 1).await;

    inject_retry_failures(&server).await;
    mock.hold(false);
    for _ in 0..500 {
        if retry_attempt_count(&server).await > 0 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(retry_attempt_count(&server).await > 0);
    eventually(|| server.in_flight() == 0).await;
    let owned = server.app.background_active("laptop", &id);

    let cancelled = server
        .http
        .post(server.url(&format!("/v1/responses/{id}/cancel")))
        .bearer_auth(KEY)
        .send()
        .await
        .unwrap();
    let status = cancelled.status();
    // Let an unregistered retry finish on a failing implementation rather than
    // leaking it into the rest of the test run.
    remove_retry_failures(&server).await;
    assert!(owned, "the registered task finished before its retry");
    assert_eq!(status, StatusCode::OK);
    let stored = server
        .app
        .db
        .load_response("laptop", &id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(stored.status, "cancelled");
    assert!(!server.app.background_active("laptop", &id));
}

#[tokio::test]
async fn background_admission_is_bounded_before_rows_are_inserted() {
    let mock = Mock::start().await;
    mock.hold(true);
    let url = mock.url();
    let server = TestServer::start(move |c| {
        c.routing.model_fallback = false;
        c.routing.openrouter_fallback = false;
        c.backends[0].base_url = url;
        c.backends[0].api.push(Api::Responses);
        c.backends[0].slots = 1;
        c.backends[1].enabled = false;
        c.backends[2].enabled = false;
    })
    .await;
    let request = json!({
        "model": "model-a",
        "input": "hello",
        "store": true,
        "background": true
    });
    let first = server.post("/v1/responses", &request).await;
    assert_eq!(first.status(), StatusCode::OK);
    let initial: Value = first.json().await.unwrap();
    let id = initial["id"].as_str().unwrap().to_owned();
    eventually(|| server.in_flight() == 1).await;
    let before = response_count(&server).await;

    let saturated = server.post("/v1/responses", &request).await;
    assert_eq!(saturated.status(), StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(saturated.headers()["retry-after"], "1");
    assert_eq!(response_count(&server).await, before);
    assert_eq!(mock.requests().len(), 1);
    assert_eq!(server.in_flight(), 1);

    mock.hold(false);
    eventually(|| server.in_flight() == 0).await;
    let stored = server
        .app
        .db
        .load_response("laptop", &id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(stored.status, "completed");
}

#[tokio::test]
async fn background_admission_does_not_block_unrelated_continuations() {
    let first = Mock::start().await;
    let second = Mock::start().await;
    let third = Mock::start().await;
    let urls = [first.url(), second.url(), third.url()];
    let server = TestServer::start(move |config| {
        config.routing.model_fallback = false;
        config.routing.session_affinity = false;
        config.routing.queue_wait_ms = 2_000;
        config.backends[0].slots = 1;
        config.backends[1].enabled = false;
        config.backends[2].slots = 1;
        for (backend, url) in config.backends.iter_mut().zip(urls) {
            backend.base_url = url;
            backend.api.push(Api::Responses);
        }
    })
    .await;

    let parent_a = server
        .post(
            "/v1/responses",
            &json!({"model": "model-a", "input": "parent-a", "store": true}),
        )
        .await;
    assert_eq!(parent_a.status(), StatusCode::OK);
    let parent_a: Value = parent_a.json().await.unwrap();
    let parent_a = parent_a["id"].as_str().unwrap().to_owned();
    let parent_b = server
        .post(
            "/v1/responses",
            &json!({"model": "model-b", "input": "parent-b", "store": true}),
        )
        .await;
    assert_eq!(parent_b.status(), StatusCode::OK);
    let parent_b: Value = parent_b.json().await.unwrap();
    let parent_b = parent_b["id"].as_str().unwrap().to_owned();
    eventually(|| server.in_flight() == 0).await;

    first.hold(true);
    let occupy = spawn_response_request(
        &server,
        json!({"model": "model-a", "input": "occupy", "store": false}),
    );
    eventually(|| server.in_flight() == 1).await;
    let waiting = spawn_response_request(
        &server,
        json!({
            "model": "model-a",
            "input": "next-a",
            "previous_response_id": parent_a,
            "store": true,
            "background": true
        }),
    );
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert!(!waiting.is_finished());

    let unrelated = spawn_response_request(
        &server,
        json!({
            "model": "model-b",
            "input": "next-b",
            "previous_response_id": parent_b,
            "store": true
        }),
    );
    let unrelated = tokio::time::timeout(Duration::from_millis(250), unrelated)
        .await
        .expect("unrelated continuation was blocked by background admission")
        .unwrap();
    assert_eq!(unrelated.status(), StatusCode::OK);
    unrelated.json::<Value>().await.unwrap();
    assert_eq!(response_count(&server).await, 3);
    assert_eq!(first.requests().len(), 2);

    first.hold(false);
    assert_eq!(occupy.await.unwrap().status(), StatusCode::OK);
    let waiting = tokio::time::timeout(Duration::from_secs(2), waiting)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(waiting.status(), StatusCode::OK);
    eventually(|| server.in_flight() == 0).await;
}

#[tokio::test]
async fn background_cancellation_is_owner_scoped_and_releases_slots() {
    let mock = Mock::start().await;
    mock.hold(true);
    let urls = [&mock; 3].map(Mock::url);
    let server = TestServer::start(|c| {
        for (backend, url) in c.backends.iter_mut().zip(urls) {
            backend.base_url = url;
            backend.api.push(Api::Responses);
        }
        let mut other = c.api_keys[0].clone();
        other.id = "phone".into();
        other.key_sha256 = crate::auth::api_key::hash("other");
        c.api_keys.push(other);
    })
    .await;
    let request = json!({
        "model": "model-a",
        "input": "hello",
        "store": true,
        "background": true
    });
    let response = server.post("/v1/responses", &request).await;
    assert_eq!(response.status(), StatusCode::OK);
    let initial: Value = response.json().await.unwrap();
    let id = initial["id"].as_str().unwrap().to_owned();
    eventually(|| server.in_flight() == 1).await;

    let foreign = server
        .http
        .post(server.url(&format!("/v1/responses/{id}/cancel")))
        .bearer_auth("other")
        .send()
        .await
        .unwrap();
    assert_eq!(foreign.status(), StatusCode::NOT_FOUND);
    let missing = server
        .http
        .post(server.url("/v1/responses/resp_missing/cancel"))
        .bearer_auth(KEY)
        .send()
        .await
        .unwrap();
    assert_eq!(missing.status(), StatusCode::NOT_FOUND);

    let cancelled = server
        .http
        .post(server.url(&format!("/v1/responses/{id}/cancel")))
        .bearer_auth(KEY)
        .send()
        .await
        .unwrap();
    assert_eq!(cancelled.status(), StatusCode::OK);
    let cancelled: Value = cancelled.json().await.unwrap();
    assert_eq!(cancelled["id"], id);
    assert_eq!(cancelled["status"], "cancelled");
    assert_eq!(server.in_flight(), 0);
    let fetched = management_json(&server, &format!("/v1/responses/{id}")).await;
    assert_eq!(fetched["status"], "cancelled");
    let again = server
        .http
        .post(server.url(&format!("/v1/responses/{id}/cancel")))
        .bearer_auth(KEY)
        .send()
        .await
        .unwrap();
    assert_eq!(again.status(), StatusCode::OK);
    let again: Value = again.json().await.unwrap();
    assert_eq!(again["id"], id);
    assert_eq!(again["status"], "cancelled");
    mock.hold(false);
}

#[tokio::test]
async fn shutdown_drains_only_local_response_owners() {
    let upstream = GatedUpstream::start().await;
    let server = with_gated_responses_backend(&upstream).await;
    let foreground = spawn_response_request(
        &server,
        json!({"model": "model-a", "input": "foreground", "store": true}),
    );
    eventually(|| upstream.requests().len() == 1).await;
    let background = server
        .post(
            "/v1/responses",
            &json!({
                "model": "model-a",
                "input": "background",
                "store": true,
                "background": true
            }),
        )
        .await;
    assert_eq!(background.status(), StatusCode::OK);
    let background: Value = background.json().await.unwrap();
    let background_id = background["id"].as_str().unwrap().to_owned();
    eventually(|| upstream.requests().len() == 2).await;

    // This row has no local owner and must survive the drain unchanged.
    let mut peer = NewResponse::new(
        "laptop",
        "resp_peer_shutdown",
        "model-a",
        json!({"input": "peer"}),
        json!([]),
    );
    peer.status = "in_progress".into();
    server.app.db.insert_response(&peer).await.unwrap();

    let app = server.app.clone();
    let drain = tokio::spawn(async move { app.drain_responses().await });
    tokio::time::timeout(Duration::from_secs(5), drain)
        .await
        .expect("response shutdown drain did not finish")
        .unwrap()
        .unwrap();

    let background_row = server
        .app
        .db
        .load_response("laptop", &background_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(background_row.status, "failed");
    let peer_row = server
        .app
        .db
        .load_response("laptop", "resp_peer_shutdown")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(peer_row.status, "in_progress");

    let mut tx = server.app.db.begin_write().await.unwrap();
    let rows = sqlx::query_as::<_, (String, String)>(
        "SELECT id, status FROM response_state WHERE api_key_id = 'laptop'",
    )
    .fetch_all(&mut *tx)
    .await
    .unwrap();
    tx.commit().await.unwrap();
    for (id, status) in rows {
        if id != "resp_peer_shutdown" {
            assert!(
                matches!(
                    status.as_str(),
                    "completed" | "failed" | "incomplete" | "cancelled"
                ),
                "local row {id} remained {status}"
            );
        }
    }

    upstream.release();
    // The client may observe a shutdown error or a disconnected connection;
    // either way the server-side owner has already been drained.
    let _ = foreground.await;
}

#[tokio::test]
async fn a_stateless_request_still_finishes_after_shutdown_starts() {
    let mock = Mock::start().await;
    mock.hold(true);
    let url = mock.url();
    let server = TestServer::start(move |c| {
        for backend in &mut c.backends {
            backend.base_url = url.clone();
        }
    })
    .await;
    let client = server.http.clone();
    let url = server.url("/v1/chat/completions");
    let request = tokio::spawn(async move {
        client
            .post(url)
            .bearer_auth(KEY)
            .json(&chat("model-a", false))
            .send()
            .await
            .unwrap()
    });
    eventually(|| server.in_flight() == 1).await;
    // Shutdown must not abort a stateless request that is already running;
    // only requests owning a stored row race shutdown.
    server.app.shutdown.send_replace(true);
    mock.hold(false);
    let response = request.await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    response.json::<Value>().await.unwrap();
}

#[tokio::test]
async fn registration_rejected_during_shutdown_does_not_leak_a_pending_owner() {
    let server = TestServer::start(|_| {}).await;
    let responses = &server.app.responses;
    let register = |id: &str| {
        let row = NewResponse::new(
            "laptop",
            id,
            "model-a",
            json!({"input": "hello"}),
            json!([]),
        );
        responses
            .register_response(row, json!({"id": id, "status": "queued"}), 30)
            .expect("reservation registered before shutdown")
    };

    // Register both owners before shutdown, as a request racing it would.
    let first_owner = register("resp_rejected_insertion");
    let second_owner = register("resp_rejected_background");

    // Drive the registry into closing with Pending owners that have no
    // insertion tasks: the first drain fails closed, but `closing` stays
    // set and the owners stay registered, as in the shutdown race.
    assert!(server.app.drain_responses().await.is_err());

    // A task spawned before shutdown now registers too late. It waits for a
    // start signal that is never sent, so it never inserts; rejecting it
    // must forget the owner instead of leaking it to the next drain.
    let task_id = responses.allocate_task();
    let (_start_sender, start_receiver) = tokio::sync::oneshot::channel::<()>();
    let finish = responses.task_finish(task_id);
    let task = tokio::spawn(async move {
        let _finish = finish;
        let _ = start_receiver.await;
    });
    assert!(!responses.register_insertion(task_id, first_owner, task));
    assert!(
        server
            .app
            .db
            .load_response("laptop", "resp_rejected_insertion")
            .await
            .unwrap()
            .is_none()
    );

    // The same applies to a background registration racing shutdown.
    let task_id = responses.allocate_task();
    let (_start_sender, start_receiver) = tokio::sync::oneshot::channel::<()>();
    let finish = responses.task_finish(task_id);
    let task = tokio::spawn(async move {
        let _finish = finish;
        let _ = start_receiver.await;
    });
    assert!(!server.app.register_background(
        "laptop",
        "resp_rejected_background",
        second_owner,
        task_id,
        task
    ));

    // With both rejected owners forgotten, the drain succeeds.
    server.app.drain_responses().await.unwrap();
}

#[tokio::test]
async fn deleting_an_active_background_response_stops_it() {
    let mock = Mock::start().await;
    mock.hold(true);
    let server = with_responses_backends([&mock; 3]).await;
    let request = json!({
        "model": "model-a",
        "input": "hello",
        "store": true,
        "background": true
    });
    let response = server.post("/v1/responses", &request).await;
    let initial: Value = response.json().await.unwrap();
    let id = initial["id"].as_str().unwrap().to_owned();
    eventually(|| server.in_flight() == 1).await;
    let deleted = server
        .http
        .delete(server.url(&format!("/v1/responses/{id}")))
        .bearer_auth(KEY)
        .send()
        .await
        .unwrap();
    assert_eq!(deleted.status(), StatusCode::OK);
    assert_eq!(server.in_flight(), 0);
    assert_eq!(
        server.get(&format!("/v1/responses/{id}")).await.status(),
        StatusCode::NOT_FOUND
    );
    mock.hold(false);
}

#[tokio::test]
async fn stores_rewrites_and_retrieves_a_whole_response() {
    let mock = Mock::start().await;
    let server = with_responses_backends([&mock; 3]).await;
    let mut request = response_request("model-a", false);
    request["store"] = json!(true);
    request["input"] = json!("hello");
    let response = server.post("/v1/responses", &request).await;
    assert_eq!(response.status(), StatusCode::OK);
    let body: Value = response.json().await.unwrap();
    let id = body["id"].as_str().unwrap().to_owned();
    assert!(id.starts_with("resp_"));
    assert_ne!(id, "resp_mock");

    let stored = server
        .app
        .db
        .load_response("laptop", &id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(stored.status, "completed");
    assert_eq!(
        stored.response.as_ref().unwrap()["id"].as_str(),
        Some(id.as_str())
    );
    assert_eq!(stored.upstream_input, json!([user_message("hello")]));
    assert_eq!(stored.original_request["store"], true);
    assert_eq!(stored.backend_id.as_deref(), Some("a1"));
    assert_eq!(
        stored.backend_base_url.as_deref(),
        Some(mock.url().as_str())
    );
    assert_eq!(stored.upstream_model.as_deref(), Some("model-a"));
    assert_eq!(
        server
            .app
            .db
            .list_response_items("laptop", &id)
            .await
            .unwrap()
            .len(),
        2
    );

    let seen = mock.requests().pop().unwrap();
    assert_eq!(seen.body["input"], json!([user_message("hello")]));
    assert_eq!(seen.body["store"], false);
    let fetched = server.get(&format!("/v1/responses/{id}")).await;
    assert_eq!(fetched.status(), StatusCode::OK);
    let fetched: Value = fetched.json().await.unwrap();
    assert_eq!(fetched["id"].as_str(), Some(id.as_str()));
    let input = server.get(&format!("/v1/responses/{id}/input_items")).await;
    assert_eq!(input.status(), StatusCode::OK);
    let input: Value = input.json().await.unwrap();
    assert_eq!(input["object"], "list");
    assert_eq!(
        input["data"],
        json!([{"role": "user", "content": "hello", "id": "item_0"}])
    );

    let deleted = server
        .http
        .delete(server.url(&format!("/v1/responses/{id}")))
        .bearer_auth(KEY)
        .send()
        .await
        .unwrap();
    assert_eq!(deleted.status(), StatusCode::OK);
    let deleted_body: Value = deleted.json().await.unwrap();
    assert_eq!(deleted_body["id"], id);
    assert_eq!(deleted_body["object"], "response.deleted");
    assert_eq!(deleted_body["deleted"], true);
    assert_eq!(
        server.get(&format!("/v1/responses/{id}")).await.status(),
        StatusCode::NOT_FOUND
    );
}

#[tokio::test]
async fn stateful_whole_response_drops_stale_representation_headers() {
    let mut headers = HeaderMap::new();
    headers.insert(header::ETAG, HeaderValue::from_static("\"upstream-etag\""));
    headers.insert(header::CONTENT_ENCODING, HeaderValue::from_static("gzip"));
    let upstream = RawUpstream::start_with_headers(
        "application/json",
        vec![
            serde_json::to_vec(&json!({
                "id": "resp_upstream",
                "status": "completed",
                "output": []
            }))
            .unwrap(),
        ],
        headers,
    )
    .await;
    let server = with_raw_responses_backend(&upstream).await;
    let mut request = response_request("model-a", false);
    request["store"] = json!(true);
    let response = server.post("/v1/responses", &request).await;
    assert_eq!(response.status(), StatusCode::OK);
    assert!(response.headers().get(header::ETAG).is_none());
    assert!(response.headers().get(header::CONTENT_ENCODING).is_none());
    let body: Value = response.json().await.unwrap();
    assert!(body["id"].as_str().unwrap().starts_with("resp_"));
    assert_ne!(body["id"], "resp_upstream");
}

#[tokio::test]
async fn stateful_whole_response_accepts_null_status_fields() {
    let upstream = RawUpstream::start(
        "application/json",
        vec![
            serde_json::to_vec(&json!({
                "id": "resp_upstream",
                "object": "response",
                "status": null,
                "output": [{
                    "id": "msg_null",
                    "type": "message",
                    "role": "assistant",
                    "status": null,
                    "content": [{
                        "type": "output_text",
                        "text": "ok",
                        "annotations": [],
                        "logprobs": []
                    }]
                }]
            }))
            .unwrap(),
        ],
    )
    .await;
    let server = with_raw_responses_backend(&upstream).await;
    let mut request = response_request("model-a", false);
    request["store"] = json!(true);
    let response = server.post("/v1/responses", &request).await;
    assert_eq!(response.status(), StatusCode::OK);
    let body: Value = response.json().await.unwrap();
    assert_eq!(body["status"], "completed");
    let id = body["id"].as_str().unwrap();
    let stored = server
        .app
        .db
        .load_response("laptop", id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(stored.status, "completed");
}

#[tokio::test]
async fn whole_unsuccessful_responses_default_missing_output() {
    for status in ["failed", "cancelled", "incomplete"] {
        let upstream = RawUpstream::start(
            "application/json",
            vec![
                serde_json::to_vec(&json!({
                    "id": "resp_upstream",
                    "status": status
                }))
                .unwrap(),
            ],
        )
        .await;
        let server = with_raw_responses_backend(&upstream).await;
        let mut request = response_request("model-a", false);
        request["store"] = json!(true);
        let response = server.post("/v1/responses", &request).await;
        assert_eq!(response.status(), StatusCode::OK, "status: {status}");
        let body: Value = response.json().await.unwrap();
        assert_eq!(body["status"], status);
        assert_eq!(body["output"], json!([]));
        let id = body["id"].as_str().unwrap();
        let stored = server
            .app
            .db
            .load_response("laptop", id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(stored.status, status);
        assert_eq!(stored.response.unwrap()["output"], json!([]));
    }
}

#[tokio::test]
async fn unsuccessful_whole_snapshots_keep_non_replayable_output() {
    for status in ["failed", "cancelled", "incomplete"] {
        let output = json!([non_replayable_partial_item()]);
        let mut snapshot = json!({
            "id": "resp_upstream",
            "status": status,
            "output": output.clone()
        });
        if status == "failed" {
            snapshot["error"] = json!({"code": "backend_error", "message": "raw failure"});
        }
        let upstream = RawUpstream::start(
            "application/json",
            vec![serde_json::to_vec(&snapshot).unwrap()],
        )
        .await;
        let server = with_raw_responses_backend(&upstream).await;
        let conversation_id = format!("conv_unsuccessful_whole_{status}");
        server
            .app
            .db
            .insert_conversation(&NewConversation::new("laptop", &conversation_id))
            .await
            .unwrap();
        let response = server
            .post(
                "/v1/responses",
                &json!({
                    "model": "model-a",
                    "input": "hello",
                    "store": true,
                    "conversation": conversation_id
                }),
            )
            .await;
        assert_eq!(response.status(), StatusCode::OK, "status: {status}");
        let body: Value = response.json().await.unwrap();
        assert_eq!(body["status"], status);
        assert_eq!(body["output"], output);
        let id = body["id"].as_str().unwrap();
        let stored = server
            .app
            .db
            .load_response("laptop", id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(stored.status, status);
        assert_eq!(stored.response.as_ref().unwrap()["output"], output);
        if status == "failed" {
            assert_eq!(
                stored.response.as_ref().unwrap()["error"]["code"],
                "backend_error"
            );
        }
    }
}

#[tokio::test]
async fn completed_standalone_rejects_malformed_output() {
    for output in [
        json!([{"type": "message"}]),
        json!([42]),
        json!("not-an-array"),
    ] {
        let upstream = RawUpstream::start(
            "application/json",
            vec![
                serde_json::to_vec(&json!({
                    "id": "resp_upstream",
                    "status": "completed",
                    "output": output
                }))
                .unwrap(),
            ],
        )
        .await;
        let server = with_raw_responses_backend(&upstream).await;
        let mut request = response_request("model-a", false);
        request["store"] = json!(true);
        let response = server.post("/v1/responses", &request).await;
        assert_eq!(response.status(), StatusCode::BAD_GATEWAY, "{output}");
    }
}

#[tokio::test]
async fn compaction_trigger_cannot_be_followed_by_stored_output() {
    let upstream = RawUpstream::start(
        "application/json",
        vec![
            serde_json::to_vec(&json!({
                "id": "resp_upstream",
                "status": "completed",
                "output": [{
                    "id": "msg_after_trigger",
                    "type": "message",
                    "role": "assistant",
                    "content": [{"type": "output_text", "text": "after trigger"}]
                }]
            }))
            .unwrap(),
        ],
    )
    .await;
    let server = with_raw_responses_backend(&upstream).await;
    let conversation_id = "conv_compaction_trigger_output";
    server
        .app
        .db
        .insert_conversation(&NewConversation::new("laptop", conversation_id))
        .await
        .unwrap();
    let response = server
        .post(
            "/v1/responses",
            &json!({
                "model": "model-a",
                "input": [{"id": "trigger", "type": "compaction_trigger"}],
                "store": true,
                "conversation": conversation_id,
                "stream": false
            }),
        )
        .await;
    assert_eq!(response.status(), StatusCode::BAD_GATEWAY);
    let items = server
        .app
        .db
        .list_conversation_items("laptop", conversation_id)
        .await
        .unwrap();
    assert_eq!(items.len(), 0);
}

#[tokio::test]
async fn persists_responses_only_output_items_in_a_conversation() {
    let output = json!([
        {
            "id": "cfg_1",
            "type": "configuration_update",
            "reasoning": {"effort": "high"}
        },
        {"id": "clock_1", "type": "clock_call", "call_id": "call_clock"},
        {
            "id": "deadline_1",
            "type": "reasoning_deadline",
            "deadline": "2026-12-23T12:00:00Z",
            "reason": "turn_start"
        },
        {
            "id": "video_1",
            "type": "video_metadata_call",
            "call_id": "call_video",
            "execution": "server",
            "file_id": "file_video"
        }
    ]);
    let upstream = RawUpstream::start(
        "application/json",
        vec![
            serde_json::to_vec(&json!({
                "id": "resp_upstream",
                "status": "completed",
                "output": output.clone()
            }))
            .unwrap(),
        ],
    )
    .await;
    let server = with_raw_responses_backend(&upstream).await;
    let conversation_id = "conv_responses_only_output";
    server
        .app
        .db
        .insert_conversation(&NewConversation::new("laptop", conversation_id))
        .await
        .unwrap();
    let request = json!({
        "model": "model-a",
        "input": "hello",
        "store": true,
        "conversation": conversation_id
    });
    let response = server.post("/v1/responses", &request).await;
    assert_eq!(response.status(), StatusCode::OK);
    let body: Value = response.json().await.unwrap();
    let response_id = body["id"].as_str().unwrap();
    assert_eq!(body["output"], output);

    let stored = server
        .app
        .db
        .load_response("laptop", response_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(stored.status, "completed");
    let items = server
        .app
        .db
        .list_conversation_items("laptop", conversation_id)
        .await
        .unwrap();
    assert_eq!(items.len(), 5);
    assert_eq!(items[0].item, user_message("hello"));
    let persisted_output = items
        .iter()
        .skip(1)
        .map(|item| item.item.clone())
        .collect::<Vec<_>>();
    assert_eq!(persisted_output, output.as_array().unwrap().clone());
    eventually(|| server.in_flight() == 0).await;
}

#[tokio::test]
async fn continues_from_the_stored_response_and_inherits_its_model() {
    let mock = Mock::start().await;
    let server = with_responses_backends([&mock; 3]).await;
    let mut first = response_request("model-a", false);
    first["store"] = json!(true);
    first["input"] = json!("first");
    let response = server.post("/v1/responses", &first).await;
    assert_eq!(response.status(), StatusCode::OK);
    let first: Value = response.json().await.unwrap();
    let first_id = first["id"].as_str().unwrap().to_owned();
    // An unchanged reload must not invalidate an otherwise identical pin.
    server.app.live.change(&[]).await.unwrap();

    let mut second = response_request("model-a", false);
    second["store"] = json!(true);
    second["input"] = json!("second");
    second["previous_response_id"] = json!(first_id);
    let response = server.post("/v1/responses", &second).await;
    assert_eq!(response.status(), StatusCode::OK);
    let second: Value = response.json().await.unwrap();
    let second_id = second["id"].as_str().unwrap().to_owned();
    let requests = mock.requests();
    assert_eq!(requests.len(), 2);
    let sent = &requests[1].body;
    assert_eq!(sent["input"].as_array().unwrap().len(), 3);
    assert_eq!(sent["input"][0], user_message("first"));
    assert_eq!(sent["input"][1]["content"][0]["type"], "input_text");
    assert_eq!(sent["input"][2], user_message("second"));

    // The model is filled from the parent when the client omits it.
    let third = json!({
        "input": "third",
        "previous_response_id": second_id,
        "store": true
    });
    let response = server.post("/v1/responses", &third).await;
    assert_eq!(response.status(), StatusCode::OK);
    response.json::<Value>().await.unwrap();
    let requests = mock.requests();
    assert_eq!(requests[2].body["model"], "model-a");
    assert_eq!(requests[2].body["input"].as_array().unwrap().len(), 5);

    let mismatch = json!({
        "model": "model-b",
        "input": "no",
        "previous_response_id": first_id,
        "store": true
    });
    assert_eq!(
        server.post("/v1/responses", &mismatch).await.status(),
        StatusCode::CONFLICT
    );
    assert_eq!(mock.requests().len(), 3);
}

#[tokio::test]
async fn initial_stateful_response_falls_back_and_keeps_its_actual_pin() {
    let mock = Mock::start().await;
    let url = mock.url();
    let server = TestServer::start(move |c| {
        c.routing.model_fallback = true;
        c.backends[0].enabled = false;
        c.backends[1].enabled = false;
        for backend in &mut c.backends {
            backend.base_url = url.clone();
            backend.api.push(Api::Responses);
        }
    })
    .await;

    // Explicit storage opts into gateway statefulness. There is no stored pin
    // yet, so the usual model fallback must remain available.
    let response = server
        .post(
            "/v1/responses",
            &json!({"model": "model-a", "input": "first", "store": true}),
        )
        .await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.headers()["x-llama-lb-target"], "b1");
    assert_eq!(response.headers()["x-llama-lb-route"], "model_fallback");
    let first: Value = response.json().await.unwrap();
    let first_id = first["id"].as_str().unwrap().to_owned();
    let stored = server
        .app
        .db
        .load_response("laptop", &first_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(stored.backend_id.as_deref(), Some("b1"));
    assert_eq!(stored.requested_model, "model-a");
    assert_eq!(stored.upstream_model.as_deref(), Some("model-b"));

    // The continuation inherits the requested model but must route with the
    // configured model of the pinned fallback backend.
    let response = server
        .post(
            "/v1/responses",
            &json!({"input": "next", "previous_response_id": first_id}),
        )
        .await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.headers()["x-llama-lb-target"], "b1");
    response.json::<Value>().await.unwrap();
    let requests = mock.requests();
    assert_eq!(requests.len(), 2);
    assert_eq!(requests[0].body["model"], "model-b");
    assert_eq!(requests[1].body["model"], "model-b");
    assert_eq!(requests[1].body["input"].as_array().unwrap().len(), 3);
}

#[tokio::test]
async fn stored_responses_and_continuations_are_isolated_by_api_key() {
    let mock = Mock::start().await;
    let urls = [&mock; 3].map(Mock::url);
    let server = TestServer::start(|c| {
        for (backend, url) in c.backends.iter_mut().zip(urls) {
            backend.base_url = url;
            backend.api.push(Api::Responses);
        }
        let mut other = c.api_keys[0].clone();
        other.id = "phone".into();
        other.key_sha256 = crate::auth::api_key::hash("other");
        c.api_keys.push(other);
    })
    .await;
    let mut request = response_request("model-a", false);
    request["store"] = json!(true);
    let response = server.post("/v1/responses", &request).await;
    assert_eq!(response.status(), StatusCode::OK);
    let body: Value = response.json().await.unwrap();
    let id = body["id"].as_str().unwrap().to_owned();

    let other = server
        .http
        .get(server.url(&format!("/v1/responses/{id}")))
        .bearer_auth("other")
        .send()
        .await
        .unwrap();
    assert_eq!(other.status(), StatusCode::NOT_FOUND);
    let continuation = json!({
        "model": "model-a",
        "input": "other",
        "previous_response_id": id,
        "store": true
    });
    let other = server
        .http
        .post(server.url("/v1/responses"))
        .bearer_auth("other")
        .json(&continuation)
        .send()
        .await
        .unwrap();
    assert_eq!(other.status(), StatusCode::NOT_FOUND);
    assert_eq!(mock.requests().len(), 1);
}

#[tokio::test]
async fn a_continuation_stays_on_its_parent_backend() {
    let first = Mock::start().await;
    let second = Mock::start().await;
    let third = Mock::start().await;
    let server = with_responses_backends([&first, &second, &third]).await;
    let mut request = response_request("model-a", false);
    request["store"] = json!(true);
    let response = server.post("/v1/responses", &request).await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.headers()["x-llama-lb-target"], "a1");
    let body: Value = response.json().await.unwrap();
    let id = body["id"].as_str().unwrap().to_owned();

    let mut continuation = response_request("model-a", false);
    continuation["store"] = json!(true);
    continuation["input"] = json!("next");
    continuation["previous_response_id"] = json!(id);
    let response = server.post("/v1/responses", &continuation).await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.headers()["x-llama-lb-target"], "a1");
    response.json::<Value>().await.unwrap();
    assert_eq!(first.requests().len(), 2);
    assert!(second.requests().is_empty());
    assert!(third.requests().is_empty());
}

#[tokio::test]
async fn continuation_rejects_a_reused_backend_id_with_a_new_url() {
    let first = Mock::start().await;
    let second = Mock::start().await;
    let server = with_responses_backends([&first, &second, &second]).await;
    let mut request = response_request("model-a", false);
    request["store"] = json!(true);
    let response = server.post("/v1/responses", &request).await;
    assert_eq!(response.status(), StatusCode::OK);
    let body: Value = response.json().await.unwrap();
    let id = body["id"].as_str().unwrap().to_owned();

    let patch = serde_json::from_value(json!({"base_url": second.url()})).unwrap();
    server
        .app
        .live
        .change(&[Change::Put(Override {
            patch,
            ..Override::new(Kind::Backend, "a1", true)
        })])
        .await
        .unwrap();
    let continuation = json!({
        "model": "model-a",
        "input": "next",
        "previous_response_id": id,
        "store": true
    });
    let response = server.post("/v1/responses", &continuation).await;
    assert_eq!(response.status(), StatusCode::CONFLICT);
    assert!(second.requests().is_empty());
    assert_eq!(first.requests().len(), 1);
}

#[tokio::test]
async fn continuation_rejects_a_changed_actual_upstream_model() {
    let first = Mock::start().await;
    let second = Mock::start().await;
    let urls = [first.url(), second.url(), second.url()];
    let server = TestServer::start(|config| {
        for (backend, url) in config.backends.iter_mut().zip(urls) {
            backend.base_url = url;
            backend.api.push(Api::Responses);
        }
        config.backends[0].upstream_model = Some("upstream-a".into());
    })
    .await;
    let mut request = response_request("model-a", false);
    request["store"] = json!(true);
    let response = server.post("/v1/responses", &request).await;
    assert_eq!(response.status(), StatusCode::OK);
    let body: Value = response.json().await.unwrap();
    let id = body["id"].as_str().unwrap().to_owned();
    let stored = server
        .app
        .db
        .load_response("laptop", &id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(stored.upstream_model.as_deref(), Some("upstream-a"));

    let patch = serde_json::from_value(json!({"upstream_model": "upstream-b"})).unwrap();
    server
        .app
        .live
        .change(&[Change::Put(Override {
            patch,
            ..Override::new(Kind::Backend, "a1", true)
        })])
        .await
        .unwrap();
    let continuation = json!({
        "model": "model-a",
        "input": "next",
        "previous_response_id": id,
        "store": true
    });
    let response = server.post("/v1/responses", &continuation).await;
    assert_eq!(response.status(), StatusCode::CONFLICT);
    assert!(second.requests().is_empty());
    assert_eq!(first.requests().len(), 1);
}

#[tokio::test]
async fn pinned_continuation_rechecks_current_model_permissions() {
    let first = Mock::start().await;
    let second = Mock::start().await;
    let third = Mock::start().await;
    let urls = [first.url(), second.url(), third.url()];
    let server = TestServer::start(move |config| {
        config.routing.model_fallback = true;
        config.backends[0].enabled = false;
        config.backends[1].enabled = false;
        config.api_keys[0].models = vec!["model-a".into(), "model-b".into()];
        for (backend, url) in config.backends.iter_mut().zip(urls) {
            backend.base_url = url;
            backend.api.push(Api::Responses);
        }
    })
    .await;
    let mut request = response_request("model-a", false);
    request["store"] = json!(true);
    let response = server.post("/v1/responses", &request).await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.headers()["x-llama-lb-target"], "b1");
    let body: Value = response.json().await.unwrap();
    let id = body["id"].as_str().unwrap().to_owned();

    let patch = serde_json::from_value(json!({"models": ["model-a"]})).unwrap();
    server
        .app
        .live
        .change(&[Change::PutKey(ApiKeyRow {
            id: "laptop".into(),
            patch,
            ..ApiKeyRow::default()
        })])
        .await
        .unwrap();
    let continuation = json!({
        "input": "next",
        "previous_response_id": id,
        "store": true
    });
    let response = server.post("/v1/responses", &continuation).await;
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
    assert_eq!(third.requests().len(), 1);
}

#[tokio::test]
async fn conversation_continuation_rejects_an_advanced_parent() {
    let mock = Mock::start().await;
    let server = with_responses_backends([&mock; 3]).await;
    let created = server
        .http
        .post(server.url("/v1/conversations"))
        .bearer_auth(KEY)
        .json(&json!({}))
        .send()
        .await
        .unwrap();
    let created: Value = created.json().await.unwrap();
    let conversation_id = created["id"].as_str().unwrap().to_owned();
    let mut first = response_request("model-a", false);
    first["store"] = json!(true);
    first["conversation"] = json!(conversation_id);
    let response = server.post("/v1/responses", &first).await;
    assert_eq!(response.status(), StatusCode::OK);
    let second = first.clone();
    let first: Value = response.json().await.unwrap();
    let first_id = first["id"].as_str().unwrap().to_owned();
    let response = server.post("/v1/responses", &second).await;
    assert_eq!(response.status(), StatusCode::OK);
    response.json::<Value>().await.unwrap();

    let stale = json!({
        "model": "model-a",
        "input": "stale branch",
        "previous_response_id": first_id,
        "store": true
    });
    let response = server.post("/v1/responses", &stale).await;
    assert_eq!(response.status(), StatusCode::CONFLICT);
    assert_eq!(mock.requests().len(), 2);
}

async fn assert_conversation_continuation_single_flight(stream: bool) {
    let upstream = GatedUpstream::start().await;
    let server = with_gated_responses_backend(&upstream).await;
    let conversation_id = "conv_single_flight";
    server
        .app
        .db
        .insert_conversation(&NewConversation::new("laptop", conversation_id))
        .await
        .unwrap();
    let request = |input: &str| {
        json!({
            "model": "model-a",
            "input": input,
            "conversation": conversation_id,
            "store": true,
            "stream": stream
        })
    };
    let mut first = spawn_response_request(&server, request("first"));
    let mut second = spawn_response_request(&server, request("second"));
    let (loser, response) = tokio::time::timeout(Duration::from_secs(2), async {
        tokio::select! {
            result = &mut first => (0, result.unwrap()),
            result = &mut second => (1, result.unwrap()),
        }
    })
    .await
    .expect("both continuations waited for upstream instead of single-flighting");
    assert_eq!(response.status(), StatusCode::CONFLICT);
    // The loser can be rejected by the reservation before the winner reaches
    // the gated upstream, so wait for the single upstream request.
    eventually(|| upstream.requests().len() == 1).await;

    upstream.release();
    let winner = if loser == 0 {
        second.await.unwrap()
    } else {
        first.await.unwrap()
    };
    assert_eq!(winner.status(), StatusCode::OK);
    let text = winner.text().await.unwrap();
    if stream {
        assert!(text.contains("response.completed"), "{text}");
    } else {
        let body: Value = serde_json::from_str(&text).unwrap();
        assert_eq!(body["status"], "completed");
    }
    assert_eq!(upstream.requests().len(), 1);
}

#[tokio::test]
async fn concurrent_whole_conversation_continuations_run_one_upstream() {
    assert_conversation_continuation_single_flight(false).await;
}

#[tokio::test]
async fn concurrent_streaming_conversation_continuations_run_one_upstream() {
    assert_conversation_continuation_single_flight(true).await;
}

#[tokio::test]
async fn non_persisting_continuation_does_not_block_an_unrelated_conversation() {
    let gated = GatedUpstream::start().await;
    let mock = Mock::start().await;
    let gated_url = gated.url.clone();
    let mock_url = mock.url();
    let server = TestServer::start(move |config| {
        for (backend, url) in
            config
                .backends
                .iter_mut()
                .zip([gated_url, mock_url.clone(), mock_url])
        {
            backend.base_url = url;
            backend.api.push(Api::Responses);
        }
    })
    .await;
    for conversation_id in ["conv_long_stream", "conv_unrelated"] {
        server
            .app
            .db
            .insert_conversation(&NewConversation::new("laptop", conversation_id))
            .await
            .unwrap();
    }

    let long = spawn_response_request(
        &server,
        json!({
            "model": "model-a",
            "input": "wait",
            "conversation": "conv_long_stream",
            "store": false,
            "stream": true
        }),
    );
    eventually(|| gated.requests().len() == 1).await;

    // This request must not wait for the first request's upstream headers or
    // response body, even though both are continuations.
    let unrelated = tokio::time::timeout(
        Duration::from_secs(1),
        server.post(
            "/v1/responses",
            &json!({
                "model": "model-b",
                "input": "other",
                "conversation": "conv_unrelated",
                "store": false,
                "stream": false
            }),
        ),
    )
    .await;
    gated.release();
    let first = long.await.unwrap();
    assert_eq!(first.status(), StatusCode::OK);
    first.text().await.unwrap();
    let unrelated = unrelated.expect("unrelated continuation was blocked by the gated upstream");
    assert_eq!(unrelated.status(), StatusCode::OK);
    unrelated.json::<Value>().await.unwrap();
    assert_eq!(mock.requests().len(), 1);
}

#[tokio::test]
async fn active_conversation_rejects_management_edits() {
    let upstream = GatedUpstream::start().await;
    let server = with_gated_responses_backend(&upstream).await;
    let conversation_id = "conv_active_edits";
    let items = [NewConversationItem::new_append(
        "laptop",
        conversation_id,
        "item-1",
        user_message("initial"),
    )];
    server
        .app
        .db
        .insert_conversation_with_items(&NewConversation::new("laptop", conversation_id), &items)
        .await
        .unwrap();
    let pending = spawn_response_request(
        &server,
        json!({
            "model": "model-a",
            "input": "wait",
            "conversation": conversation_id,
            "store": true,
            "stream": false
        }),
    );
    eventually(|| upstream.requests().len() == 1).await;

    for body in [
        json!({"items": [user_message("blocked")]}),
        json!({"item": user_message("blocked")}),
    ] {
        let response = server
            .post(&format!("/v1/conversations/{conversation_id}/items"), &body)
            .await;
        assert_eq!(response.status(), StatusCode::CONFLICT);
    }
    let deleted = server
        .http
        .delete(server.url(&format!("/v1/conversations/{conversation_id}/items/item-1")))
        .bearer_auth(KEY)
        .send()
        .await
        .unwrap();
    assert_eq!(deleted.status(), StatusCode::CONFLICT);
    let metadata = server
        .post(
            &format!("/v1/conversations/{conversation_id}"),
            &json!({"metadata": {"blocked": true}}),
        )
        .await;
    assert_eq!(metadata.status(), StatusCode::CONFLICT);

    upstream.release();
    assert_eq!(pending.await.unwrap().status(), StatusCode::OK);
    eventually(|| server.in_flight() == 0).await;
}

#[tokio::test]
async fn terminal_responses_receive_expiry_but_active_rows_do_not() {
    let upstream = GatedUpstream::start().await;
    let url = upstream.url.clone();
    let server = TestServer::start(move |config| {
        config.retention.responses = 1;
        for backend in &mut config.backends {
            backend.base_url = url.clone();
            backend.api.push(Api::Responses);
        }
    })
    .await;
    let conversation_id = "conv_retention";
    server
        .app
        .db
        .insert_conversation(&NewConversation::new("laptop", conversation_id))
        .await
        .unwrap();
    let pending = spawn_response_request(
        &server,
        json!({
            "model": "model-a",
            "input": "wait",
            "conversation": conversation_id,
            "store": true,
            "stream": false
        }),
    );
    eventually(|| upstream.requests().len() == 1).await;
    let active = server
        .app
        .db
        .load_latest_response("laptop", conversation_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(active.expires_at, None);

    upstream.release();
    let response = pending.await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let body: Value = response.json().await.unwrap();
    let id = body["id"].as_str().unwrap();
    let stored = server
        .app
        .db
        .load_response("laptop", id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(stored.status, "completed");
    assert!(stored.expires_at.is_some());
    eventually(|| server.in_flight() == 0).await;
}

#[tokio::test]
async fn active_foreground_work_blocks_response_and_conversation_deletion() {
    let upstream = GatedUpstream::start().await;
    let server = with_gated_responses_backend(&upstream).await;
    let conversation_id = "conv_active_delete";
    server
        .app
        .db
        .insert_conversation(&NewConversation::new("laptop", conversation_id))
        .await
        .unwrap();
    let pending = spawn_response_request(
        &server,
        json!({
            "model": "model-a",
            "input": "wait",
            "conversation": conversation_id,
            "store": true,
            "stream": false
        }),
    );
    eventually(|| upstream.requests().len() == 1).await;
    let active = server
        .app
        .db
        .load_latest_response("laptop", conversation_id)
        .await
        .unwrap()
        .unwrap();
    let response_id = active.id;

    let deleted = server
        .http
        .delete(server.url(&format!("/v1/responses/{response_id}")))
        .bearer_auth(KEY)
        .send()
        .await
        .unwrap();
    assert_eq!(deleted.status(), StatusCode::CONFLICT);
    let deleted = server
        .http
        .delete(server.url(&format!("/v1/conversations/{conversation_id}")))
        .bearer_auth(KEY)
        .send()
        .await
        .unwrap();
    assert_eq!(deleted.status(), StatusCode::CONFLICT);

    upstream.release();
    let response = pending.await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let deleted = server
        .http
        .delete(server.url(&format!("/v1/conversations/{conversation_id}")))
        .bearer_auth(KEY)
        .send()
        .await
        .unwrap();
    assert_eq!(deleted.status(), StatusCode::OK);
}

#[tokio::test]
async fn conversation_rejects_reused_item_ids_before_upstream() {
    let mock = Mock::start().await;
    let server = with_responses_backends([&mock; 3]).await;
    let conversation_id = "conv_duplicate_item_id";
    server
        .app
        .db
        .insert_conversation_with_items(
            &NewConversation::new("laptop", conversation_id),
            &[NewConversationItem::new_append(
                "laptop",
                conversation_id,
                "existing",
                json!({"id": "existing", "type": "message", "role": "user", "content": "old"}),
            )],
        )
        .await
        .unwrap();
    let response = server
        .post(
            "/v1/responses",
            &json!({
                "model": "model-a",
                "conversation": conversation_id,
                "store": true,
                "input": [{
                    "id": "existing",
                    "type": "message",
                    "role": "user",
                    "content": "new"
                }]
            }),
        )
        .await;
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    assert_eq!(mock.requests().len(), 0);
}

#[tokio::test]
async fn non_stored_conversation_continuation_allows_reused_item_ids() {
    let mock = Mock::start().await;
    let server = with_responses_backends([&mock; 3]).await;
    let conversation_id = "conv_duplicate_item_id_not_stored";
    server
        .app
        .db
        .insert_conversation_with_items(
            &NewConversation::new("laptop", conversation_id),
            &[NewConversationItem::new_append(
                "laptop",
                conversation_id,
                "existing",
                json!({"id": "existing", "type": "message", "role": "user", "content": "old"}),
            )],
        )
        .await
        .unwrap();
    let response = server
        .post(
            "/v1/responses",
            &json!({
                "model": "model-a",
                "conversation": conversation_id,
                "store": false,
                "input": [{
                    "id": "existing",
                    "type": "message",
                    "role": "user",
                    "content": "new"
                }]
            }),
        )
        .await;
    assert_eq!(response.status(), StatusCode::OK);
    response.json::<Value>().await.unwrap();
    let requests = mock.requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].body["input"].as_array().unwrap().len(), 2);
}

#[allow(clippy::too_many_lines)]
#[tokio::test]
async fn conversation_routes_store_replayable_items() {
    let mock = Mock::start().await;
    let server = with_responses_backends([&mock; 3]).await;
    let created = server
        .http
        .post(server.url("/v1/conversations"))
        .bearer_auth(KEY)
        .json(&json!({"metadata": {"topic": "test"}}))
        .send()
        .await
        .unwrap();
    assert_eq!(created.status(), StatusCode::OK);
    let created: Value = created.json().await.unwrap();
    let id = created["id"].as_str().unwrap().to_owned();

    let mut first = response_request("model-a", false);
    first["store"] = json!(true);
    first["input"] = json!("one");
    first["conversation"] = json!(id);
    let response = server.post("/v1/responses", &first).await;
    assert_eq!(response.status(), StatusCode::OK);
    response.json::<Value>().await.unwrap();
    let items = server
        .get(&format!("/v1/conversations/{id}/items?order=asc"))
        .await;
    let items: Value = items.json().await.unwrap();
    assert_eq!(items["data"].as_array().unwrap().len(), 2);
    assert_eq!(items["data"][1]["content"][0]["type"], "input_text");

    let mut second = response_request("model-a", false);
    second["store"] = json!(true);
    second["input"] = json!("two");
    second["conversation"] = json!(id);
    let response = server.post("/v1/responses", &second).await;
    assert_eq!(response.status(), StatusCode::OK);
    response.json::<Value>().await.unwrap();
    let sent = mock.requests().pop().unwrap();
    assert_eq!(sent.body["input"].as_array().unwrap().len(), 3);
    assert_eq!(sent.body["input"][0], user_message("one"));
    assert_eq!(sent.body["input"][1]["content"][0]["type"], "input_text");
    assert_eq!(sent.body["input"][2], user_message("two"));

    let updated = server
        .http
        .post(server.url(&format!("/v1/conversations/{id}")))
        .bearer_auth(KEY)
        .json(&json!({"metadata": {"topic": "updated"}}))
        .send()
        .await
        .unwrap();
    assert_eq!(updated.status(), StatusCode::OK);
    let updated: Value = updated.json().await.unwrap();
    assert_eq!(updated["metadata"]["topic"], "updated");

    let added = server
        .http
        .post(server.url(&format!("/v1/conversations/{id}/items")))
        .bearer_auth(KEY)
        .json(&json!({"item": {"id": "manual", "type": "message", "role": "user", "content": "manual"}}))
        .send()
        .await
        .unwrap();
    assert_eq!(added.status(), StatusCode::OK);
    let duplicate = server
        .post(
            &format!("/v1/conversations/{id}/items"),
            &json!({"item": {"id": "manual", "type": "message", "role": "user", "content": "manual"}}),
        )
        .await;
    assert_eq!(duplicate.status(), StatusCode::CONFLICT);
    let empty = server
        .post(
            &format!("/v1/conversations/{id}/items"),
            &json!({"item": {"id": "", "type": "message"}}),
        )
        .await;
    assert_eq!(empty.status(), StatusCode::BAD_REQUEST);
    let deleted = server
        .http
        .delete(server.url(&format!("/v1/conversations/{id}/items/manual")))
        .bearer_auth(KEY)
        .send()
        .await
        .unwrap();
    assert_eq!(deleted.status(), StatusCode::OK);
    let deleted_item: Value = deleted.json().await.unwrap();
    assert_eq!(deleted_item["id"], id);
    assert_eq!(deleted_item["object"], "conversation");
    assert!(deleted_item.get("deleted").is_none());
    let deleted = server
        .http
        .delete(server.url(&format!("/v1/conversations/{id}")))
        .bearer_auth(KEY)
        .send()
        .await
        .unwrap();
    assert_eq!(deleted.status(), StatusCode::OK);
    let deleted_conversation: Value = deleted.json().await.unwrap();
    assert_eq!(deleted_conversation["id"], id);
    assert_eq!(deleted_conversation["object"], "conversation.deleted");
    assert_eq!(deleted_conversation["deleted"], true);
    assert_eq!(
        server
            .get(&format!("/v1/conversations/{id}"))
            .await
            .status(),
        StatusCode::NOT_FOUND
    );
}

#[allow(clippy::too_many_lines)]
#[tokio::test]
async fn conversation_official_payloads_validate_and_return_lists() {
    let server = TestServer::start(|_| {}).await;
    let created = server
        .post(
            "/v1/conversations",
            &json!({
                "metadata": null,
                "safety_identifier": "safety-1",
                "items": [
                    {
                        "type": "message",
                        "role": "user",
                        "content": [{"type": "input_text", "text": "hello"}]
                    },
                    {
                        "type": "message",
                        "role": "user",
                        "content": "second"
                    }
                ]
            }),
        )
        .await;
    assert_eq!(created.status(), StatusCode::OK);
    let created: Value = created.json().await.unwrap();
    assert_eq!(created["object"], "conversation");
    assert_eq!(created["metadata"], json!({}));
    let id = created["id"].as_str().unwrap().to_owned();

    let initial =
        management_json(&server, &format!("/v1/conversations/{id}/items?order=asc")).await;
    assert_eq!(initial["object"], "list");
    assert_eq!(initial["data"].as_array().unwrap().len(), 2);
    assert_eq!(initial["first_id"], initial["data"][0]["id"]);
    assert_eq!(initial["last_id"], initial["data"][1]["id"]);
    assert_eq!(initial["has_more"], false);
    assert!(initial["data"].as_array().unwrap().iter().all(|item| {
        item["id"]
            .as_str()
            .is_some_and(|item_id| !item_id.is_empty())
    }));

    let appended = server
        .post(
            &format!("/v1/conversations/{id}/items"),
            &json!({
                "items": [
                    {"id": "manual", "type": "message", "role": "user", "content": "third"},
                    {"type": "message", "role": "user", "content": "fourth"}
                ]
            }),
        )
        .await;
    assert_eq!(appended.status(), StatusCode::OK);
    let appended: Value = appended.json().await.unwrap();
    assert_eq!(appended["object"], "list");
    assert_eq!(appended["data"].as_array().unwrap().len(), 2);
    assert_eq!(appended["data"][0]["id"], "manual");
    assert!(
        appended["data"][1]["id"]
            .as_str()
            .is_some_and(|item_id| !item_id.is_empty())
    );
    assert_eq!(appended["first_id"], "manual");
    assert_eq!(appended["last_id"], appended["data"][1]["id"]);
    assert_eq!(appended["has_more"], false);

    let too_many: Vec<Value> = (0..21)
        .map(|position| json!({"type": "message", "role": "user", "content": position.to_string()}))
        .collect();
    for body in [
        json!({}),
        json!({"items": null}),
        json!({"items": {}}),
        json!({"items": [1]}),
        json!({"items": [{"id": "", "type": "message"}]}),
        json!({"items": [{"id": "manual", "type": "message", "role": "user", "content": "manual"}]}),
        json!({"items": [
            {"id": "duplicate", "type": "message"},
            {"id": "duplicate", "type": "message"}
        ]}),
        json!({"items": too_many}),
    ] {
        let response = server
            .post(&format!("/v1/conversations/{id}/items"), &body)
            .await;
        assert_eq!(response.status(), StatusCode::BAD_REQUEST, "{body}");
    }
    let all = management_json(&server, &format!("/v1/conversations/{id}/items?order=asc")).await;
    assert_eq!(all["data"].as_array().unwrap().len(), 4);
    assert!(
        all["data"]
            .as_array()
            .unwrap()
            .iter()
            .all(|item| { item.get("items").is_none() })
    );

    for body in [json!({}), json!({"metadata": null})] {
        let response = server.post(&format!("/v1/conversations/{id}"), &body).await;
        assert_eq!(response.status(), StatusCode::BAD_REQUEST, "{body}");
    }
    let null_created = server
        .post(
            "/v1/conversations",
            &json!({"metadata": null, "safety_identifier": null, "items": null}),
        )
        .await;
    assert_eq!(null_created.status(), StatusCode::OK);
    let bad_safety = server
        .post("/v1/conversations", &json!({"safety_identifier": 7}))
        .await;
    assert_eq!(bad_safety.status(), StatusCode::BAD_REQUEST);
    let long_safety = server
        .post(
            "/v1/conversations",
            &json!({"safety_identifier": "x".repeat(129)}),
        )
        .await;
    assert_eq!(long_safety.status(), StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn conversation_initial_items_are_replayed() {
    let mock = Mock::start().await;
    let server = with_responses_backends([&mock; 3]).await;
    let created = server
        .post(
            "/v1/conversations",
            &json!({
                "items": [{
                    "type": "message",
                    "role": "user",
                    "content": "initial"
                }]
            }),
        )
        .await;
    assert_eq!(created.status(), StatusCode::OK);
    let created: Value = created.json().await.unwrap();
    let id = created["id"].as_str().unwrap().to_owned();
    let mut request = response_request("model-a", false);
    request["store"] = json!(true);
    request["conversation"] = json!(id);
    request["input"] = json!("next");
    let response = server.post("/v1/responses", &request).await;
    assert_eq!(response.status(), StatusCode::OK);
    response.json::<Value>().await.unwrap();
    let seen = mock.requests().pop().unwrap();
    assert_eq!(seen.body["input"].as_array().unwrap().len(), 2);
    assert_eq!(seen.body["input"][0]["content"], "initial");
    assert_eq!(seen.body["input"][1], user_message("next"));
}

#[tokio::test]
async fn conversation_replays_stored_audio_and_hosted_items_directly() {
    let mock = Mock::start().await;
    let server = TestServer::start(|c| {
        for backend in &mut c.backends {
            backend.base_url = mock.url();
            backend.api.push(Api::Responses);
            backend.input = [Modality::Text, Modality::Audio].into();
        }
    })
    .await;
    let audio = json!({
        "id": "audio-1",
        "type": "message",
        "role": "user",
        "content": [{
            "type": "input_audio",
            "audio_url": "data:audio/wav;base64,UklGRg==",
            "format": {"type": "audio/wav"}
        }]
    });
    let hosted = json!({
        "id": "search-1",
        "type": "web_search_call",
        "status": "completed",
        "action": {"type": "search", "query": "rust"}
    });
    add_conversation_items(
        &server,
        "conv_replayable_items",
        &[("audio-1", audio.clone()), ("search-1", hosted.clone())],
    )
    .await;
    let request = json!({
        "model": "model-a",
        "input": "next",
        "conversation": "conv_replayable_items",
        "store": true
    });
    let response = server.post("/v1/responses", &request).await;
    assert_eq!(response.status(), StatusCode::OK);
    response.json::<Value>().await.unwrap();
    let seen = mock.requests().pop().unwrap();
    let input = seen.body["input"].as_array().unwrap();
    assert_eq!(input[0], audio);
    assert_eq!(input[1], hosted);
    assert_eq!(input[2], user_message("next"));
}

#[tokio::test]
async fn conversation_item_pages_follow_cursors_in_both_orders() {
    let server = TestServer::start(|_| {}).await;
    add_conversation_items(
        &server,
        "conv_pages",
        &[
            ("item-0", json!({"value": 0})),
            ("item-1", json!({"id": "json-one", "value": 1})),
            ("item-2", json!({"value": 2})),
            ("item-3", json!({"value": 3})),
            ("item-4", json!({"value": 4})),
        ],
    )
    .await;
    let values = |page: &Value| {
        page["data"]
            .as_array()
            .unwrap()
            .iter()
            .map(|item| item["value"].as_i64().unwrap())
            .collect::<Vec<_>>()
    };

    let page = management_json(&server, "/v1/conversations/conv_pages/items").await;
    assert_eq!(values(&page), [4, 3, 2, 1, 0]);
    assert_eq!(page["first_id"], "item-4");
    assert_eq!(page["last_id"], "item-0");
    assert_eq!(page["has_more"], false);

    let page = management_json(
        &server,
        "/v1/conversations/conv_pages/items?order=asc&limit=2",
    )
    .await;
    assert_eq!(values(&page), [0, 1]);
    assert_eq!(page["first_id"], "item-0");
    assert_eq!(page["last_id"], "item-1");
    assert_eq!(page["has_more"], true);

    let page = management_json(
        &server,
        "/v1/conversations/conv_pages/items?order=asc&limit=2&after=item-1",
    )
    .await;
    assert_eq!(values(&page), [2, 3]);
    assert_eq!(page["first_id"], "item-2");
    assert_eq!(page["last_id"], "item-3");
    assert_eq!(page["has_more"], true);

    let page = management_json(
        &server,
        "/v1/conversations/conv_pages/items?order=asc&limit=2&after=item-3",
    )
    .await;
    assert_eq!(values(&page), [4]);
    assert_eq!(page["has_more"], false);

    let page = management_json(&server, "/v1/conversations/conv_pages/items?limit=2").await;
    assert_eq!(values(&page), [4, 3]);
    assert_eq!(page["first_id"], "item-4");
    assert_eq!(page["last_id"], "item-3");
    assert_eq!(page["has_more"], true);

    let page = management_json(
        &server,
        "/v1/conversations/conv_pages/items?limit=2&after=item-3",
    )
    .await;
    assert_eq!(values(&page), [2, 1]);
    assert_eq!(page["first_id"], "item-2");
    assert_eq!(page["last_id"], "item-1");
    assert_eq!(page["has_more"], true);

    let page = management_json(
        &server,
        "/v1/conversations/conv_pages/items?limit=2&after=item-1",
    )
    .await;
    assert_eq!(values(&page), [0]);
    assert_eq!(page["has_more"], false);
}

#[tokio::test]
async fn conversation_list_pages_through_the_conversations_of_the_calling_key() {
    let server = TestServer::start(|config| {
        let mut other = config.api_keys[0].clone();
        other.id = "phone".into();
        other.key_sha256 = crate::auth::api_key::hash("other");
        config.api_keys.push(other);
    })
    .await;
    let empty = json!({
        "object": "list", "data": [], "first_id": null, "last_id": null, "has_more": false,
    });
    assert_eq!(management_json(&server, "/v1/conversations").await, empty);

    for n in 0..5 {
        let body = json!({"metadata": {"title": format!("chat {n}")}});
        let response = server.post("/v1/conversations", &body).await;
        assert_eq!(response.status(), StatusCode::OK);
    }
    let foreign = NewConversation::new("phone", "conv_foreign");
    server.app.db.insert_conversation(&foreign).await.unwrap();

    let ids = |page: &Value| -> Vec<String> {
        let data = page["data"].as_array().unwrap().iter();
        data.map(|row| row["id"].as_str().unwrap().to_owned())
            .collect()
    };
    let all = management_json(&server, "/v1/conversations?order=asc").await;
    let mut expected = ids(&all);
    assert_eq!(expected.len(), 5);
    for row in all["data"].as_array().unwrap() {
        assert_eq!(row["object"], "conversation");
        assert!(row["metadata"]["title"].is_string());
        assert!(row["created_at"].is_i64());
        assert!(row["updated_at"].as_i64() >= row["created_at"].as_i64());
        assert_eq!(row["model"], Value::Null);
    }

    for order in ["asc", "desc"] {
        let mut seen = Vec::new();
        let mut cursor = String::new();
        for size in [2, 2, 1] {
            let path = format!("/v1/conversations?order={order}&limit=2{cursor}");
            let page = management_json(&server, &path).await;
            let part = ids(&page);
            assert_eq!(part.len(), size, "{path}");
            assert_eq!(page["first_id"], part[0]);
            assert_eq!(page["last_id"], part[size - 1]);
            assert_eq!(page["has_more"], size == 2, "{path}");
            cursor = format!("&after={}", part[size - 1]);
            seen.extend(part);
        }
        assert_eq!(seen, expected, "{order}");
        expected.reverse();
    }

    let response = server
        .http
        .get(server.url("/v1/conversations"))
        .bearer_auth("other")
        .send()
        .await
        .unwrap();
    let page: Value = response.json().await.unwrap();
    assert_eq!(ids(&page), ["conv_foreign"]);

    let deleted = expected.remove(0);
    let response = server
        .http
        .delete(server.url(&format!("/v1/conversations/{deleted}")))
        .bearer_auth(KEY)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let page = management_json(&server, "/v1/conversations?order=asc").await;
    assert_eq!(ids(&page), expected);

    for query in [
        "limit=0",
        "limit=101",
        "limit=nope",
        "order=sideways",
        "after=",
        "after=missing",
        "after=conv_foreign",
        &format!("after={deleted}"),
        "before=x",
        "item_type=message",
    ] {
        let response = server.get(&format!("/v1/conversations?{query}")).await;
        assert_eq!(response.status(), StatusCode::BAD_REQUEST, "{query}");
        let body: Value = response.json().await.unwrap();
        assert_eq!(body["error"]["type"], "invalid_request_error", "{query}");
    }
    let response = server.get("/v1/conversations?unknown=1").await;
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn response_input_pages_hide_output_and_keep_fallback_ids() {
    let server = TestServer::start(|_| {}).await;
    let input = json!([
        {"type": "message", "value": "zero"},
        {"id": "msg-one", "type": "message", "value": "one"},
        "raw two",
        {"id": "msg-three", "value": "three"},
        {"value": "four"}
    ]);
    let output = json!([
        {"id": "output-five", "value": "output five"},
        {"id": "output-six", "value": "output six"}
    ]);
    add_response_state(&server, "resp_pages", input, output).await;

    let page = management_json(&server, "/v1/responses/resp_pages/input_items?limit=2").await;
    assert_eq!(
        page["data"],
        json!([{"id": "item_4", "value": "four"}, {"id": "msg-three", "value": "three"}])
    );
    assert_eq!(page["first_id"], "item_4");
    assert_eq!(page["last_id"], "msg-three");
    assert_eq!(page["has_more"], true);
    assert!(page["data"].as_array().unwrap().iter().all(|item| {
        !item["id"]
            .as_str()
            .is_some_and(|id| id.starts_with("output"))
    }));
    assert!(
        page["data"]
            .as_array()
            .unwrap()
            .iter()
            .all(|item| item["id"].is_string())
    );
    let cursor = page["data"].as_array().unwrap().last().unwrap()["id"]
        .as_str()
        .unwrap()
        .to_owned();
    assert_eq!(cursor, "msg-three");

    let page = management_json(
        &server,
        "/v1/responses/resp_pages/input_items?order=asc&limit=2",
    )
    .await;
    assert_eq!(
        page["data"],
        json!([
            {"id": "item_0", "type": "message", "value": "zero"},
            {"id": "msg-one", "type": "message", "value": "one"}
        ])
    );
    assert_eq!(page["first_id"], "item_0");
    assert_eq!(page["last_id"], "msg-one");
    assert_eq!(page["has_more"], true);

    let page = management_json(
        &server,
        "/v1/responses/resp_pages/input_items?order=asc&limit=2&after=item_0",
    )
    .await;
    assert_eq!(
        page["data"],
        json!([
            {"id": "msg-one", "type": "message", "value": "one"},
            {"id": "item_2", "role": "user", "content": "raw two"}
        ])
    );
    assert_eq!(page["first_id"], "msg-one");
    assert_eq!(page["last_id"], "item_2");
    assert_eq!(page["has_more"], true);

    let page = management_json(
        &server,
        &format!("/v1/responses/resp_pages/input_items?limit=2&after={cursor}"),
    )
    .await;
    assert_eq!(
        page["data"],
        json!([
            {"id": "item_2", "role": "user", "content": "raw two"},
            {"id": "msg-one", "type": "message", "value": "one"}
        ])
    );
    assert_eq!(page["first_id"], "item_2");
    assert_eq!(page["last_id"], "msg-one");
    assert_eq!(page["has_more"], true);

    let page = management_json(
        &server,
        "/v1/responses/resp_pages/input_items?order=asc&after=msg-three",
    )
    .await;
    assert_eq!(page["data"], json!([{"id": "item_4", "value": "four"}]));
    assert_eq!(page["first_id"], "item_4");
    assert_eq!(page["last_id"], "item_4");
    assert_eq!(page["has_more"], false);

    let response = server
        .get("/v1/responses/resp_pages/input_items?after=output-five")
        .await;
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn management_pages_enforce_default_max_and_invalid_parameters() {
    let server = TestServer::start(|_| {}).await;
    let items: Vec<(String, Value)> = (0..25)
        .map(|value| (format!("item-{value}"), json!({"value": value})))
        .collect();
    add_conversation_items(&server, "conv_limits", &items).await;

    let page = management_json(&server, "/v1/conversations/conv_limits/items").await;
    assert_eq!(page["data"].as_array().unwrap().len(), 20);
    assert_eq!(page["first_id"], "item-24");
    assert_eq!(page["last_id"], "item-5");
    assert_eq!(page["has_more"], true);

    let page = management_json(
        &server,
        "/v1/conversations/conv_limits/items?order=asc&limit=100",
    )
    .await;
    assert_eq!(page["data"].as_array().unwrap().len(), 25);
    assert_eq!(page["first_id"], "item-0");
    assert_eq!(page["last_id"], "item-24");
    assert_eq!(page["has_more"], false);

    for query in [
        "limit=0",
        "limit=101",
        "limit=nope",
        "limit=-1",
        "order=sideways",
        "after=",
        "after=missing",
    ] {
        let response = server
            .get(&format!("/v1/conversations/conv_limits/items?{query}"))
            .await;
        assert_eq!(response.status(), StatusCode::BAD_REQUEST, "{query}");
        let body: Value = response.json().await.unwrap();
        assert_eq!(body["error"]["type"], "invalid_request_error", "{query}");
    }
}

#[tokio::test]
async fn conversation_item_retrieval_and_management_routes_are_owner_scoped() {
    let server = TestServer::start(|config| {
        let mut other = config.api_keys[0].clone();
        other.id = "phone".into();
        other.key_sha256 = crate::auth::api_key::hash("other");
        config.api_keys.push(other);
    })
    .await;
    add_conversation_items(
        &server,
        "conv_single",
        &[
            ("item-0", json!({"value": 0})),
            ("item-1", json!({"id": "json-one", "value": 1})),
        ],
    )
    .await;
    add_response_state(&server, "resp_single", json!(["secret"]), json!([])).await;

    let item = management_json(&server, "/v1/conversations/conv_single/items/item-1").await;
    assert_eq!(item, json!({"id": "json-one", "value": 1}));
    assert_eq!(
        server
            .get("/v1/conversations/conv_single/items/json-one")
            .await
            .status(),
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        server
            .get("/v1/conversations/conv_single/items/missing")
            .await
            .status(),
        StatusCode::NOT_FOUND
    );

    for path in [
        "/v1/conversations/conv_single/items",
        "/v1/conversations/conv_single/items/item-1",
        "/v1/responses/resp_single/input_items",
    ] {
        let response = server
            .http
            .get(server.url(path))
            .bearer_auth("other")
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::NOT_FOUND, "{path}");
    }

    let foreign_append = server
        .http
        .post(server.url("/v1/conversations/conv_single/items"))
        .bearer_auth("other")
        .json(&json!({"items": [{"type": "message"}]}))
        .send()
        .await
        .unwrap();
    assert_eq!(foreign_append.status(), StatusCode::NOT_FOUND);
    let foreign_delete_item = server
        .http
        .delete(server.url("/v1/conversations/conv_single/items/item-1"))
        .bearer_auth("other")
        .send()
        .await
        .unwrap();
    assert_eq!(foreign_delete_item.status(), StatusCode::NOT_FOUND);
    let foreign_delete = server
        .http
        .delete(server.url("/v1/conversations/conv_single"))
        .bearer_auth("other")
        .send()
        .await
        .unwrap();
    assert_eq!(foreign_delete.status(), StatusCode::NOT_FOUND);
    assert_eq!(
        server.get("/v1/conversations/conv_single").await.status(),
        StatusCode::OK
    );
    assert_eq!(
        management_json(&server, "/v1/conversations/conv_single/items").await["data"]
            .as_array()
            .unwrap()
            .len(),
        2
    );
}

#[tokio::test]
async fn streams_both_formats() {
    let mock = Mock::start().await;
    let server = with_backends([&mock; 3]).await;
    for (path, last) in [
        ("/v1/chat/completions", "data: [DONE]"),
        ("/v1/completions", "data: [DONE]"),
        ("/v1/messages", "data: {\"type\":\"message_stop\"}"),
    ] {
        let response = server.post(path, &chat("model-a", true)).await;
        assert_eq!(response.headers()["x-accel-buffering"], "no");
        assert_eq!(response.headers()["cache-control"], "no-cache");
        let text = response.text().await.unwrap();
        assert!(text.contains("t0 ") && text.contains("t2 "), "{text}");
        assert!(text.trim_end().ends_with(last), "{text}");
    }
    assert_eq!(server.in_flight(), 0);
}

#[tokio::test]
async fn streams_responses_without_chat_usage_injection() {
    let mock = Mock::start().await;
    let server = with_responses_backends([&mock; 3]).await;
    let response = server
        .post("/v1/responses", &response_request("model-a", true))
        .await;
    assert_eq!(response.status(), StatusCode::OK);
    let text = response.text().await.unwrap();
    assert!(text.contains("response.output_text.delta"), "{text}");
    assert!(text.contains("response.completed"), "{text}");
    assert!(text.contains("input_tokens"), "{text}");
    assert!(!text.contains("stream_options"), "{text}");
    assert!(
        sse_events(&text)
            .iter()
            .filter(|event| event.get("response").is_some())
            .all(|event| event["response"]["id"] == "resp_mock")
    );
    assert_eq!(server.in_flight(), 0);
    assert!(
        server
            .app
            .db
            .load_response("laptop", "resp_mock")
            .await
            .unwrap()
            .is_none()
    );

    let seen = mock.requests().pop().unwrap();
    assert_eq!(seen.path, "/v1/responses");
    assert_eq!(seen.body["stream"], true);
    assert_eq!(seen.body["store"], false);
    assert!(seen.body.get("stream_options").is_none());
}

#[tokio::test]
async fn an_expired_older_response_does_not_block_a_live_conversation() {
    let mock = Mock::start().await;
    let server = with_responses_backends([&mock; 3]).await;
    let conversation_id = "conv_expiry_history";
    server
        .app
        .db
        .insert_conversation(&NewConversation::new("laptop", conversation_id))
        .await
        .unwrap();
    for (id, expires_at) in [
        ("resp_expired", Some(crate::db::now_ms() - 1)),
        ("resp_live", None),
    ] {
        let mut row = NewResponse::new("laptop", id, "model-a", json!({"input": []}), json!([]));
        row.status = "completed".into();
        row.response = Some(json!({"id": id, "status": "completed", "output": []}));
        row.conversation_id = Some(conversation_id.into());
        row.backend_id = Some("a1".into());
        row.backend_base_url = Some(mock.url());
        row.upstream_model = Some("model-a".into());
        row.expires_at = expires_at;
        server.app.db.insert_response(&row).await.unwrap();
        let mut item = NewConversationItem::new_append(
            "laptop",
            conversation_id,
            format!("item_{id}"),
            user_message(id),
        );
        item.response_id = Some(id.into());
        server.app.db.insert_conversation_item(&item).await.unwrap();
    }

    let request = json!({
        "model": "model-a",
        "input": "next",
        "conversation": conversation_id,
        "store": true
    });
    let response = server.post("/v1/responses", &request).await;
    assert_eq!(response.status(), StatusCode::OK);
    response.json::<Value>().await.unwrap();
    assert_eq!(mock.requests().len(), 1);
}

#[tokio::test]
async fn conversation_generation_fences_reservation_and_terminal_save() {
    let (db, _dir) = crate::db::testing::temp_db().await;
    let conversation_id = "conv_generation_recreate";
    db.insert_conversation(&NewConversation::new("laptop", conversation_id))
        .await
        .unwrap();
    let before = db
        .load_conversation("laptop", conversation_id)
        .await
        .unwrap()
        .unwrap();
    assert!(
        db.delete_conversation("laptop", conversation_id)
            .await
            .unwrap()
    );
    db.insert_conversation(&NewConversation::new("laptop", conversation_id))
        .await
        .unwrap();
    let after = db
        .load_conversation("laptop", conversation_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(before.version, after.version);
    assert_ne!(before.generation, after.generation);

    let mut reserved = NewResponse::new(
        "laptop",
        "resp_stale_reservation",
        "model-a",
        json!({"input": []}),
        json!([]),
    );
    reserved.conversation_id = Some(conversation_id.into());
    reserved.status = "in_progress".into();
    assert!(
        !db.insert_response_reserved(
            &reserved,
            Some(before.version),
            Some(before.generation.as_str()),
        )
        .await
        .unwrap()
    );
    assert!(
        db.insert_response_reserved(
            &reserved,
            Some(after.version),
            Some(after.generation.as_str()),
        )
        .await
        .unwrap()
    );

    let mut terminal = NewResponse::new(
        "laptop",
        "resp_stale_terminal",
        "model-a",
        json!({"input": []}),
        json!([]),
    );
    terminal.conversation_id = Some(conversation_id.into());
    db.insert_response(&terminal).await.unwrap();
    terminal.status = "completed".into();
    terminal.response = Some(json!({"id": "resp_stale_terminal", "output": []}));
    assert!(
        !db.save_response_batch(
            &terminal,
            &[],
            &[],
            Some(after.version),
            Some(before.generation.as_str()),
            false,
            30,
        )
        .await
        .unwrap()
    );
    assert_eq!(
        db.load_response("laptop", "resp_stale_terminal")
            .await
            .unwrap()
            .unwrap()
            .status,
        "pending"
    );
}

#[tokio::test]
async fn expired_parent_cannot_be_reserved_after_preparation() {
    let (db, _dir) = crate::db::testing::temp_db().await;
    let conversation_id = "conv_parent_expiry";
    db.insert_conversation(&NewConversation::new("laptop", conversation_id))
        .await
        .unwrap();
    let conversation = db
        .load_conversation("laptop", conversation_id)
        .await
        .unwrap()
        .unwrap();
    let mut parent = NewResponse::new(
        "laptop",
        "resp_parent_expiry",
        "model-a",
        json!({"input": []}),
        json!([]),
    );
    parent.conversation_id = Some(conversation_id.into());
    parent.status = "completed".into();
    parent.response = Some(json!({"id": "resp_parent_expiry", "output": []}));
    parent.expires_at = Some(crate::db::now_ms() + 50);
    db.insert_response(&parent).await.unwrap();
    assert!(
        db.load_response("laptop", "resp_parent_expiry")
            .await
            .unwrap()
            .is_some()
    );
    tokio::time::sleep(Duration::from_millis(80)).await;

    let mut child = NewResponse::new(
        "laptop",
        "resp_expired_parent_child",
        "model-a",
        json!({"input": []}),
        json!([]),
    );
    child.parent_response_id = Some("resp_parent_expiry".into());
    child.conversation_id = Some(conversation_id.into());
    child.status = "in_progress".into();
    assert!(
        !db.insert_response_reserved(
            &child,
            Some(conversation.version),
            Some(conversation.generation.as_str()),
        )
        .await
        .unwrap()
    );
    assert!(
        db.load_response("laptop", "resp_expired_parent_child")
            .await
            .unwrap()
            .is_none()
    );
}

#[tokio::test]
async fn expired_active_rows_do_not_block_safe_deletes() {
    let (db, _dir) = crate::db::testing::temp_db().await;
    let mut parent = NewResponse::new(
        "laptop",
        "resp_expired_child_parent",
        "model-a",
        json!({"input": []}),
        json!([]),
    );
    parent.status = "completed".into();
    parent.response = Some(json!({"id": "resp_expired_child_parent", "output": []}));
    db.insert_response(&parent).await.unwrap();
    let mut child = NewResponse::new(
        "laptop",
        "resp_expired_child",
        "model-a",
        json!({"input": []}),
        json!([]),
    );
    child.parent_response_id = Some(parent.id.clone());
    child.status = "in_progress".into();
    child.expires_at = Some(crate::db::now_ms() - 1);
    db.insert_response(&child).await.unwrap();
    assert!(
        db.delete_response_if_safe("laptop", &parent.id)
            .await
            .unwrap()
    );

    let conversation_id = "conv_expired_active_delete";
    db.insert_conversation(&NewConversation::new("laptop", conversation_id))
        .await
        .unwrap();
    let mut active = NewResponse::new(
        "laptop",
        "resp_expired_conversation_active",
        "model-a",
        json!({"input": []}),
        json!([]),
    );
    active.conversation_id = Some(conversation_id.into());
    active.status = "in_progress".into();
    active.expires_at = Some(crate::db::now_ms() - 1);
    db.insert_response(&active).await.unwrap();
    assert_eq!(
        db.delete_conversation_if_idle("laptop", conversation_id)
            .await
            .unwrap(),
        Some(true)
    );
}

#[tokio::test]
async fn non_stored_continuations_replay_without_persisting() {
    let mock = Mock::start().await;
    let server = with_responses_backends([&mock; 3]).await;
    for selector in [
        json!({"previous_response_id": "resp_missing"}),
        json!({"conversation": "conv_missing"}),
    ] {
        let mut request = response_request("model-a", false);
        request["store"] = json!(false);
        request["input"] = json!("next");
        for (key, value) in selector.as_object().unwrap() {
            request[key] = value.clone();
        }
        let response = server.post("/v1/responses", &request).await;
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
    }
    assert!(mock.requests().is_empty());

    let mut first = response_request("model-a", false);
    first["store"] = json!(true);
    first["input"] = json!("first");
    let response = server.post("/v1/responses", &first).await;
    assert_eq!(response.status(), StatusCode::OK);
    let first: Value = response.json().await.unwrap();
    let first_id = first["id"].as_str().unwrap().to_owned();

    let continuation = json!({
        "model": "model-a",
        "input": "next",
        "previous_response_id": first_id,
        "store": false
    });
    let response = server.post("/v1/responses", &continuation).await;
    assert_eq!(response.status(), StatusCode::OK);
    let second: Value = response.json().await.unwrap();
    assert_eq!(second["id"], "resp_mock");
    assert!(
        server
            .app
            .db
            .load_response("laptop", "resp_mock")
            .await
            .unwrap()
            .is_none()
    );
    let requests = mock.requests();
    assert_eq!(requests.len(), 2);
    assert_eq!(requests[1].body["input"].as_array().unwrap().len(), 3);
}

#[tokio::test]
async fn stateful_sse_accepts_null_terminal_and_item_statuses() {
    let created = json!({
        "type": "response.created",
        "response": {"id": "resp_upstream", "status": "in_progress", "output": []}
    });
    let item = json!({
        "id": "msg_null",
        "type": "message",
        "role": "assistant",
        "status": null,
        "content": [{
            "type": "output_text",
            "text": "ok",
            "annotations": [],
            "logprobs": []
        }]
    });
    let done = json!({
        "type": "response.output_item.done",
        "output_index": 0,
        "item": item
    });
    let completed = json!({
        "type": "response.completed",
        "response": {"id": "resp_upstream", "status": null, "output": []}
    });
    let upstream = RawUpstream::start(
        "text/event-stream",
        vec![sse_event(&created), sse_event(&done), sse_event(&completed)],
    )
    .await;
    let server = with_raw_responses_backend(&upstream).await;
    let mut request = response_request("model-a", true);
    request["store"] = json!(true);
    let response = server.post("/v1/responses", &request).await;
    assert_eq!(response.status(), StatusCode::OK);
    let text = response.text().await.unwrap();
    assert!(text.contains("response.completed"), "{text}");
    assert!(!text.contains("response.failed"), "{text}");
    let events = sse_events(&text);
    let terminal = events
        .iter()
        .find(|event| event["type"] == "response.completed")
        .unwrap();
    let id = terminal["response"]["id"].as_str().unwrap();
    assert_eq!(terminal["response"]["status"], "completed");
    let stored = server
        .app
        .db
        .load_response("laptop", id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(stored.status, "completed");
}

#[tokio::test]
async fn stateful_streams_rewrite_ids_persist_and_continue() {
    let mock = Mock::start().await;
    let server = with_responses_backends([&mock; 3]).await;
    let mut first = response_request("model-a", true);
    first["store"] = json!(true);
    first["input"] = json!("first");
    let response = server.post("/v1/responses", &first).await;
    assert_eq!(response.status(), StatusCode::OK);
    let text = response.text().await.unwrap();
    let events = sse_events(&text);
    let snapshots: Vec<_> = events
        .iter()
        .filter(|event| event.get("response").is_some())
        .collect();
    assert!(snapshots.len() >= 3, "{text}");
    let first_id = snapshots[0]["response"]["id"].as_str().unwrap().to_owned();
    assert!(first_id.starts_with("resp_"));
    assert_ne!(first_id, "resp_mock");
    assert!(
        snapshots
            .iter()
            .all(|event| event["response"]["id"].as_str() == Some(first_id.as_str()))
    );
    assert!(
        events
            .iter()
            .any(|event| event["type"] == "response.completed")
    );

    // Terminal persistence is acknowledged before the terminal chunk is relayed.
    let stored = server
        .app
        .db
        .load_response("laptop", &first_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(stored.status, "completed");
    assert_eq!(
        stored.response.as_ref().unwrap()["id"].as_str(),
        Some(first_id.as_str())
    );
    assert_eq!(stored.original_request["stream"], true);
    assert_eq!(
        server
            .app
            .db
            .list_response_items("laptop", &first_id)
            .await
            .unwrap()
            .len(),
        2
    );
    let seen = mock.requests().pop().unwrap();
    assert_eq!(seen.body["stream"], true);
    assert_eq!(seen.body["store"], false);
    assert_eq!(seen.body["background"], false);

    let mut second = response_request("model-a", true);
    second["store"] = json!(true);
    second["input"] = json!("second");
    second["previous_response_id"] = json!(first_id);
    let response = server.post("/v1/responses", &second).await;
    assert_eq!(response.status(), StatusCode::OK);
    let text = response.text().await.unwrap();
    let events = sse_events(&text);
    let second_id = events
        .iter()
        .find(|event| event["type"] == "response.completed")
        .unwrap()["response"]["id"]
        .as_str()
        .unwrap()
        .to_owned();
    assert_ne!(second_id, first_id);
    assert_ne!(second_id, "resp_mock");
    let requests = mock.requests();
    assert_eq!(requests.len(), 2);
    let sent = &requests[1].body;
    assert_eq!(sent["stream"], true);
    assert_eq!(sent["input"].as_array().unwrap().len(), 3);
    assert_eq!(sent["input"][0], user_message("first"));
    assert_eq!(sent["input"][1]["content"][0]["type"], "input_text");
    assert_eq!(sent["input"][2], user_message("second"));
    eventually(|| server.in_flight() == 0).await;
}

#[tokio::test]
async fn a_failed_streamed_persistence_is_not_acknowledged_as_completed() {
    let mock = Mock::start().await;
    mock.hold(true);
    let server = with_responses_backends([&mock; 3]).await;
    let conversation_id = "conv_stream_persistence_failure";
    server
        .app
        .db
        .insert_conversation(&NewConversation::new("laptop", conversation_id))
        .await
        .unwrap();
    let request = json!({
        "model": "model-a",
        "input": "first",
        "stream": true,
        "store": true,
        "conversation": conversation_id
    });
    let response = server.post("/v1/responses", &request).await;
    assert_eq!(response.status(), StatusCode::OK);
    let mut chunks = response.bytes_stream();
    let first = chunks.next().await.unwrap().unwrap();
    let mut text = String::from_utf8_lossy(&first).into_owned();

    // Removing the conversation makes the terminal batch fail after the
    // upstream has produced its terminal event.
    assert!(
        server
            .app
            .db
            .delete_conversation("laptop", conversation_id)
            .await
            .unwrap()
    );
    mock.hold(false);
    while let Some(chunk) = chunks.next().await {
        text.push_str(&String::from_utf8_lossy(&chunk.unwrap()));
    }

    let events = sse_events(&text);
    assert!(
        !events
            .iter()
            .any(|event| event["type"] == "response.completed"),
        "{text}"
    );
    let failed = events
        .iter()
        .find(|event| event["type"] == "response.failed")
        .unwrap_or_else(|| panic!("missing failed terminal event: {text}"));
    let id = failed["response"]["id"].as_str().unwrap();
    assert_eq!(failed["response"]["status"], "failed");
    let stored = server
        .app
        .db
        .load_response("laptop", id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(stored.status, "failed");
}

#[tokio::test]
async fn streamed_cleanup_retries_after_transient_database_failure() {
    let mock = Mock::start().await;
    mock.hold(true);
    let server = with_responses_backends([&mock; 3]).await;
    let mut request = response_request("model-a", true);
    request["store"] = json!(true);
    let response = server.post("/v1/responses", &request).await;
    assert_eq!(response.status(), StatusCode::OK);
    let mut chunks = response.bytes_stream();
    let first = chunks.next().await.unwrap().unwrap();
    let id = sse_events(&String::from_utf8_lossy(&first))
        .iter()
        .find_map(|event| event["response"]["id"].as_str())
        .unwrap()
        .to_owned();

    inject_terminal_update_failure(&server).await;
    mock.hold(false);
    while let Some(chunk) = chunks.next().await {
        chunk.unwrap();
    }
    // The trigger blocked both the completed save and the first failed update.
    // Removing it lets the armed retry guard finish the cleanup.
    remove_terminal_update_failure(&server).await;
    assert!(wait_for_failure_cleanup(&server, &id).await);
    let stored = server
        .app
        .db
        .load_response("laptop", &id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(stored.status, "failed");
}

#[tokio::test]
async fn malformed_stateful_stream_fails_closed() {
    let created = json!({
        "type": "response.created",
        "response_id": "resp_upstream",
        "previous_response_id": "resp_upstream_parent",
        "conversation_id": "conv_upstream",
        "store": false,
        "background": true,
        "response": {
            "id": "resp_upstream",
            "status": "in_progress",
            "output": [],
            "store": false,
            "background": true,
            "previous_response_id": "resp_upstream_parent",
            "conversation": {"id": "conv_upstream"}
        }
    });
    let completed = json!({
        "type": "response.completed",
        "response": {"id": "resp_upstream", "status": "completed", "output": []}
    });
    let upstream = RawUpstream::start(
        "text/event-stream",
        vec![
            sse_event(&created),
            b"data: {not-json}\n\n".to_vec(),
            sse_event(&completed),
        ],
    )
    .await;
    let server = with_raw_responses_backend(&upstream).await;
    let mut request = response_request("model-a", true);
    request["store"] = json!(true);
    let response = server.post("/v1/responses", &request).await;
    assert_eq!(response.status(), StatusCode::OK);
    let text = response.text().await.unwrap();
    let events = sse_events(&text);
    let created = events
        .iter()
        .find(|event| event["type"] == "response.created")
        .unwrap();
    assert_ne!(created["response_id"], "resp_upstream");
    assert!(created.get("previous_response_id").is_none());
    assert!(created.get("conversation_id").is_none());
    assert_eq!(created["store"], true);
    assert_eq!(created["background"], false);
    assert!(!text.contains("not-json"), "{text}");
    assert!(
        !events
            .iter()
            .any(|event| event["type"] == "response.completed"),
        "{text}"
    );
    let failed = events
        .iter()
        .find(|event| event["type"] == "response.failed")
        .unwrap_or_else(|| panic!("missing failed event: {text}"));
    let id = failed["response"]["id"].as_str().unwrap();
    assert_eq!(failed["response"]["status"], "failed");
    assert_eq!(failed["response"]["error"]["code"], "server_error");
    assert!(failed["response"].get("last_error").is_none());
    assert_eq!(failed["response"]["store"], true);
    assert_eq!(failed["response"]["background"], false);
    assert!(failed["response"].get("previous_response_id").is_none());
    assert!(failed["response"].get("conversation").is_none());
    assert!(wait_for_failure_cleanup(&server, id).await);
    if let Some(stored) = server.app.db.load_response("laptop", id).await.unwrap() {
        assert_eq!(stored.status, "failed");
        assert_eq!(
            stored.response.as_ref().unwrap()["error"]["code"],
            "server_error"
        );
    }
}

#[tokio::test]
async fn stateful_stream_canonicalizes_a_mismatched_nonterminal_event_name() {
    let created = json!({
        "type": "response.created",
        "response": {"id": "resp_upstream", "status": "in_progress", "output": []}
    });
    let completed = json!({
        "type": "response.completed",
        "response": {"id": "resp_upstream", "status": "completed", "output": []}
    });
    let mut raw = b"event: response.completed\nid: keep\n".to_vec();
    raw.extend_from_slice(format!("data: {created}\n\n").as_bytes());
    raw.extend_from_slice(&sse_event(&completed));
    let upstream = RawUpstream::start("text/event-stream", vec![raw]).await;
    let server = with_raw_responses_backend(&upstream).await;
    let mut request = response_request("model-a", true);
    request["store"] = json!(true);
    let text = server
        .post("/v1/responses", &request)
        .await
        .text()
        .await
        .unwrap();

    assert!(text.contains("id: keep"), "{text}");
    assert_eq!(
        text.matches("event: response.completed").count(),
        1,
        "{text}"
    );
    let created = text.find("event: response.created").unwrap();
    let completed = text.find("event: response.completed").unwrap();
    assert!(created < completed, "{text}");
    let events = sse_events(&text);
    assert!(
        events
            .iter()
            .any(|event| event["type"] == "response.created")
    );
    assert!(
        events
            .iter()
            .any(|event| event["type"] == "response.completed")
    );
}

#[tokio::test]
async fn stateful_stream_preserves_metadata_empty_data_and_mixed_boundaries() {
    let created = json!({
        "type": "response.created",
        "response": {"id": "resp_upstream", "status": "in_progress", "output": []}
    });
    let completed = json!({
        "type": "response.completed",
        "response": {"id": "resp_upstream", "status": "completed", "output": []}
    });
    let mut raw = sse_event(&created);
    // Each frame ends with a different valid LF/CRLF mixture. The metadata
    // frame has no data field and the second frame has an empty data field.
    raw.extend_from_slice(b"id: keep\r\nretry: 100\n\r\n");
    raw.extend_from_slice(b"data:\n\r\n");
    raw.extend_from_slice(
        format!("event: response.completed\r\ndata: {completed}\r\n\n").as_bytes(),
    );
    let upstream = RawUpstream::start(
        "text/event-stream",
        raw.chunks(1).map(<[u8]>::to_vec).collect(),
    )
    .await;
    let server = with_raw_responses_backend(&upstream).await;
    let mut request = response_request("model-a", true);
    request["store"] = json!(true);
    let text = server
        .post("/v1/responses", &request)
        .await
        .text()
        .await
        .unwrap();

    assert!(text.contains("id: keep\r\nretry: 100\n\r\n"), "{text:?}");
    assert!(text.contains("data:\n\r\n"), "{text:?}");
    let events = sse_events(&text);
    assert!(
        events
            .iter()
            .any(|event| event["type"] == "response.completed"),
        "{text:?}"
    );
    assert!(
        !events
            .iter()
            .any(|event| event["type"] == "response.failed"),
        "{text:?}"
    );
    let completed = events
        .iter()
        .find(|event| event["type"] == "response.completed")
        .unwrap();
    let stored = server
        .app
        .db
        .load_response("laptop", completed["response"]["id"].as_str().unwrap())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(stored.status, "completed");
}

#[tokio::test]
async fn stateful_stream_rejects_bare_cr_field_injection() {
    let delta = json!({"type": "response.output_text.delta", "delta": "x"});
    let completed = json!({
        "type": "response.completed",
        "response": {"id": "resp_upstream", "status": "completed", "output": []}
    });
    let mut raw = b"event: response.created\revent: response.completed\n".to_vec();
    raw.extend_from_slice(format!("data: {delta}\n\n").as_bytes());
    let upstream = RawUpstream::start("text/event-stream", vec![raw, sse_event(&completed)]).await;
    let server = with_raw_responses_backend(&upstream).await;
    let mut request = response_request("model-a", true);
    request["store"] = json!(true);
    let text = server
        .post("/v1/responses", &request)
        .await
        .text()
        .await
        .unwrap();

    assert!(!text.contains("event: response.completed"), "{text}");
    assert!(!text.contains("response.output_text.delta"), "{text}");
    let events = sse_events(&text);
    let failed = events
        .iter()
        .find(|event| event["type"] == "response.failed")
        .unwrap_or_else(|| panic!("missing failed event: {text}"));
    assert!(wait_for_failure_cleanup(&server, failed["response"]["id"].as_str().unwrap()).await);
}

#[tokio::test]
async fn terminal_encoding_failure_cannot_commit_a_completed_response() {
    let terminal = json!({
        "type": "response.completed",
        "response": {"id": "resp_upstream", "status": "completed", "output": []}
    });
    // The JSON and event boundary are valid, but the event field contains a
    // bare carriage return. Re-encoding must reject it before terminal save.
    let mut raw = b"event: bad\revent: response.completed\n".to_vec();
    raw.extend_from_slice(format!("data: {terminal}\n\n").as_bytes());
    let upstream = RawUpstream::start("text/event-stream", vec![raw]).await;
    let server = with_raw_responses_backend(&upstream).await;
    let mut request = response_request("model-a", true);
    request["store"] = json!(true);
    let text = server
        .post("/v1/responses", &request)
        .await
        .text()
        .await
        .unwrap();
    let events = sse_events(&text);
    assert!(
        !events
            .iter()
            .any(|event| event["type"] == "response.completed"),
        "{text}"
    );
    let failed = events
        .iter()
        .find(|event| event["type"] == "response.failed")
        .unwrap_or_else(|| panic!("missing failed event: {text}"));
    let id = failed["response"]["id"].as_str().unwrap();
    assert_eq!(failed["response"]["status"], "failed");
    assert!(wait_for_failure_cleanup(&server, id).await);
    let stored = server
        .app
        .db
        .load_response("laptop", id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(stored.status, "failed");
}

#[tokio::test]
async fn unsuccessful_streams_keep_non_replayable_terminal_output() {
    for status in ["failed", "cancelled", "incomplete"] {
        let output = json!([non_replayable_partial_item()]);
        let created = json!({
            "type": "response.created",
            "response": {"id": "resp_upstream", "status": "in_progress", "output": []}
        });
        let partial = json!({
            "type": "response.output_item.done",
            "output_index": 0,
            "item": non_replayable_partial_item()
        });
        let mut terminal_response = json!({
            "id": "resp_upstream",
            "status": status,
            "output": output.clone()
        });
        if status == "failed" {
            terminal_response["error"] = json!({"code": "backend_error", "message": "raw failure"});
        }
        let terminal = json!({
            "type": format!("response.{status}"),
            "response": terminal_response
        });
        let upstream = RawUpstream::start(
            "text/event-stream",
            vec![
                sse_event(&created),
                sse_event(&partial),
                sse_event(&terminal),
            ],
        )
        .await;
        let server = with_raw_responses_backend(&upstream).await;
        let conversation_id = format!("conv_unsuccessful_stream_{status}");
        server
            .app
            .db
            .insert_conversation(&NewConversation::new("laptop", &conversation_id))
            .await
            .unwrap();
        let mut request = response_request("model-a", true);
        request["store"] = json!(true);
        request["conversation"] = json!(conversation_id);
        let text = server
            .post("/v1/responses", &request)
            .await
            .text()
            .await
            .unwrap();
        let events = sse_events(&text);
        let terminal = events
            .iter()
            .find(|event| event["type"] == format!("response.{status}"))
            .unwrap_or_else(|| panic!("missing {status} terminal: {text}"));
        assert_eq!(terminal["response"]["status"], status);
        assert_eq!(terminal["response"]["output"], output);
        if status != "failed" {
            assert!(
                !events
                    .iter()
                    .any(|event| event["type"] == "response.failed"),
                "{text}"
            );
        }
        let stored = server
            .app
            .db
            .load_response("laptop", terminal["response"]["id"].as_str().unwrap())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(stored.status, status);
        assert_eq!(stored.response.as_ref().unwrap()["output"], output);
    }
}

#[tokio::test]
async fn response_error_is_a_terminal_failure() {
    let upstream = RawUpstream::start(
        "text/event-stream",
        vec![
            sse_event(&json!({
                "type": "response.error",
                "response": {
                    "id": "resp_upstream",
                    "status": "failed",
                    "error": {"code": "backend_error", "message": "failed"}
                }
            })),
            sse_event(&json!({
                "type": "response.completed",
                "response": {"id": "resp_upstream", "status": "completed", "output": []}
            })),
        ],
    )
    .await;
    let server = with_raw_responses_backend(&upstream).await;
    let mut request = response_request("model-a", true);
    request["store"] = json!(true);
    let text = server
        .post("/v1/responses", &request)
        .await
        .text()
        .await
        .unwrap();
    let events = sse_events(&text);
    assert!(
        !events
            .iter()
            .any(|event| event["type"] == "response.completed")
    );
    let failed = events
        .iter()
        .find(|event| event["type"] == "response.failed")
        .unwrap();
    assert_eq!(failed["response"]["error"]["code"], "backend_error");
    assert!(wait_for_failure_cleanup(&server, failed["response"]["id"].as_str().unwrap()).await);
}

#[tokio::test]
async fn terminal_eof_remainder_is_parsed_and_persisted() {
    let terminal = json!({
        "type": "response.completed",
        "response": {"id": "resp_upstream", "status": "completed", "output": []}
    });
    // Deliberately omit the final blank line.
    let raw = format!("event: response.completed\ndata: {terminal}").into_bytes();
    let upstream = RawUpstream::start("text/event-stream", vec![raw]).await;
    let server = with_raw_responses_backend(&upstream).await;
    let mut request = response_request("model-a", true);
    request["store"] = json!(true);
    let text = server
        .post("/v1/responses", &request)
        .await
        .text()
        .await
        .unwrap();
    // A real event-framing pass must see one complete event and no remainder.
    let mut splitter = crate::metrics::Splitter::default();
    let framed = splitter.push(text.as_bytes());
    assert_eq!(framed, vec![text.as_bytes().to_vec()], "{text:?}");
    assert_eq!(splitter.finish(), Vec::<u8>::new());
    let events = sse_events(&text);
    let completed = events
        .iter()
        .find(|event| event["type"] == "response.completed")
        .unwrap();
    assert!(
        !events
            .iter()
            .any(|event| event["type"] == "response.failed")
    );
    let stored = server
        .app
        .db
        .load_response("laptop", completed["response"]["id"].as_str().unwrap())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(stored.status, "completed");
}

#[tokio::test]
async fn eof_without_a_terminal_event_fails_and_cleans_up() {
    let upstream = RawUpstream::start(
        "text/event-stream",
        vec![
            sse_event(&json!({
                "type": "response.created",
                "response": {"id": "resp_upstream", "status": "in_progress", "output": []}
            })),
            b"data: {\"type\":\"response.output_text.delta\",\"delta\":\"x\"}".to_vec(),
        ],
    )
    .await;
    let server = with_raw_responses_backend(&upstream).await;
    let mut request = response_request("model-a", true);
    request["store"] = json!(true);
    let text = server
        .post("/v1/responses", &request)
        .await
        .text()
        .await
        .unwrap();
    let events = sse_events(&text);
    let failed = events
        .iter()
        .find(|event| event["type"] == "response.failed")
        .unwrap();
    assert!(
        !events
            .iter()
            .any(|event| event["type"] == "response.completed")
    );
    assert!(wait_for_failure_cleanup(&server, failed["response"]["id"].as_str().unwrap()).await);
}

#[tokio::test]
async fn oversized_chunked_stateful_whole_response_is_rejected() {
    let chunk = vec![b'x'; 1 << 20];
    let mut chunks = (0..32).map(|_| chunk.clone()).collect::<Vec<_>>();
    chunks.push(vec![b'x']);
    let upstream = RawUpstream::start("application/json", chunks).await;
    let server = with_raw_responses_backend(&upstream).await;
    let mut request = response_request("model-a", false);
    request["store"] = json!(true);
    let response = server.post("/v1/responses", &request).await;
    assert_eq!(response.status(), StatusCode::BAD_GATEWAY);
}

#[tokio::test]
async fn foreground_active_whole_response_is_rejected() {
    let upstream = RawUpstream::start(
        "application/json",
        vec![
            serde_json::to_vec(&json!({
                "id": "resp_upstream",
                "status": "in_progress",
                "output": []
            }))
            .unwrap(),
        ],
    )
    .await;
    let server = with_raw_responses_backend(&upstream).await;
    let mut request = response_request("model-a", false);
    request["store"] = json!(true);
    let response = server.post("/v1/responses", &request).await;
    assert_eq!(response.status(), StatusCode::BAD_GATEWAY);
}

#[tokio::test]
async fn an_interrupted_stateful_stream_is_finalized() {
    let mock = Mock::start().await;
    mock.hold(true);
    let server = with_responses_backends([&mock; 3]).await;
    let mut request = response_request("model-a", true);
    request["store"] = json!(true);
    let response = server.post("/v1/responses", &request).await;
    assert_eq!(response.status(), StatusCode::OK);
    let mut chunks = response.bytes_stream();
    let first = chunks.next().await.unwrap().unwrap();
    let events = sse_events(&String::from_utf8_lossy(&first));
    let id = events
        .iter()
        .find_map(|event| event["response"]["id"].as_str())
        .unwrap()
        .to_owned();
    drop(chunks);

    assert!(wait_for_failure_cleanup(&server, &id).await);
    eventually(|| server.in_flight() == 0).await;
}

#[tokio::test]
async fn upstream_error_finalizes_stateful_stream() {
    let mock = Mock::start().await;
    mock.break_off(true);
    let server = with_responses_backends([&mock; 3]).await;
    let mut request = response_request("model-a", true);
    request["store"] = json!(true);
    let response = server.post("/v1/responses", &request).await;
    assert_eq!(response.status(), StatusCode::OK);
    let mut chunks = response.bytes_stream();
    let mut text = String::new();
    let mut saw_error = false;
    while let Some(chunk) = chunks.next().await {
        if let Ok(chunk) = chunk {
            text.push_str(&String::from_utf8_lossy(&chunk));
        } else {
            saw_error = true;
            break;
        }
    }
    assert!(saw_error);
    let id = sse_events(&text)
        .iter()
        .find_map(|event| event["response"]["id"].as_str())
        .unwrap()
        .to_owned();
    assert!(wait_for_failure_cleanup(&server, &id).await);
    eventually(|| server.in_flight() == 0).await;
}

#[tokio::test]
async fn strata_serves_chat_and_messages_but_not_raw_completions() {
    let mock = Mock::start().await;
    let url = mock.url();
    let server = TestServer::start(|c| {
        c.routing.model_fallback = false;
        c.routing.openrouter_fallback = false;
        for backend in &mut c.backends {
            backend.base_url = url.clone();
            backend.engine = crate::config::Engine::Strata;
        }
    })
    .await;

    for path in ["/v1/chat/completions", "/v1/messages"] {
        let response = server.post(path, &chat("model-a", false)).await;
        assert_eq!(response.status(), StatusCode::OK, "{path}");
        response.text().await.unwrap();
    }
    let response = server
        .post("/v1/completions", &chat("model-a", false))
        .await;
    assert_eq!(response.status(), StatusCode::BAD_GATEWAY);
    assert!(
        mock.requests()
            .iter()
            .all(|request| request.path != "/v1/completions")
    );
}

#[tokio::test]
async fn forwards_only_the_headers_an_engine_needs() {
    let mock = Mock::start().await;
    let urls = mock.url();
    let server = TestServer::start(|c| {
        c.backends[0].base_url = urls;
        c.backends[0].api_key = None;
        c.backends[0].upstream_model = Some("qwen".into());
    })
    .await;
    let request = server
        .http
        .post(server.url("/v1/messages?beta=true"))
        .header("x-api-key", KEY)
        .header("anthropic-version", "2023-06-01")
        .header("anthropic-beta", "some-beta")
        .header("cookie", "a=b")
        .json(&chat("model-a", false));
    assert_eq!(request.send().await.unwrap().status(), StatusCode::OK);
    let seen = mock.requests().remove(0);
    assert_eq!(seen.body["model"], "qwen");
    assert_eq!(seen.headers["anthropic-version"], "2023-06-01");
    assert_eq!(seen.headers["anthropic-beta"], "some-beta");
    for name in ["x-api-key", "authorization", "cookie"] {
        assert!(!seen.headers.contains_key(name), "{name}");
    }
}

#[tokio::test]
async fn chunks_arrive_before_the_answer_is_complete() {
    let mock = Mock::start().await;
    mock.hold(true);
    let server = with_backends([&mock; 3]).await;
    let response = server
        .post("/v1/chat/completions", &chat("model-a", true))
        .await;
    let mut chunks = response.bytes_stream();
    let first = chunks.next().await.unwrap().unwrap();
    assert!(String::from_utf8_lossy(&first).contains("t0 "));
    assert_eq!(server.in_flight(), 1);
    mock.hold(false);
    while chunks.next().await.is_some() {}
    eventually(|| server.in_flight() == 0).await;
}

#[tokio::test]
async fn a_client_that_disconnects_frees_its_slot() {
    let mock = Mock::start().await;
    mock.hold(true);
    let server = with_backends([&mock; 3]).await;

    // In the middle of a stream.
    let response = server.post("/v1/messages", &chat("model-a", true)).await;
    assert_eq!(server.in_flight(), 1);
    drop(response);
    eventually(|| server.in_flight() == 0).await;

    // While waiting for an answer that is not streamed.
    let body = chat("model-a", false);
    let waiting = server.post("/v1/messages", &body);
    let _ = tokio::time::timeout(Duration::from_millis(100), waiting).await;
    eventually(|| mock.requests().len() == 2).await;
    eventually(|| server.in_flight() == 0).await;
}

#[tokio::test]
async fn answers_429_when_all_slots_are_taken() {
    let mock = Mock::start().await;
    mock.hold(true);
    let url = mock.url();
    let server = TestServer::start(|c| {
        c.routing.model_fallback = false;
        c.routing.openrouter_fallback = false;
        c.backends[2].base_url = url;
    })
    .await;
    let mut running = Vec::new();
    for _ in 0..4 {
        running.push(server.post("/v1/messages", &chat("model-b", true)).await);
    }
    let response = server.post("/v1/messages", &chat("model-b", true)).await;
    assert_eq!(response.status(), StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(response.headers()["retry-after"], "1");
    let body: Value = response.json().await.unwrap();
    assert_eq!(body["error"]["type"], "rate_limit_error");

    // Counting tokens needs no slot.
    let response = server
        .post("/v1/messages/count_tokens", &chat("model-b", false))
        .await;
    let body: Value = response.json().await.unwrap();
    assert_eq!(body["input_tokens"], 10);
    drop(running);
}

#[tokio::test]
async fn max_slots_refuses_a_second_request_without_openrouter_fallback() {
    let mock = Mock::start().await;
    mock.hold(true);
    let url = mock.url();
    let server = TestServer::start(move |c| {
        c.routing.model_fallback = false;
        c.api_keys[0].max_slots = Some(1);
        c.api_keys[0].openrouter_fallback = false;
        for backend in &mut c.backends {
            backend.base_url = url.clone();
        }
    })
    .await;
    let first = server
        .post("/v1/chat/completions", &chat("model-a", true))
        .await;
    assert_eq!(first.status(), StatusCode::OK);
    assert_eq!(first.headers()["x-llama-lb-target"], "a1");
    assert_eq!(first.headers()["x-llama-lb-route"], "primary");
    eventually(|| server.in_flight() == 1).await;
    assert_eq!(mock.requests().len(), 1);

    let second = server
        .post("/v1/chat/completions", &chat("model-a", true))
        .await;
    assert_eq!(second.status(), StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(second.headers()["retry-after"], "1");
    let body: Value = second.json().await.unwrap();
    assert_eq!(body["error"]["type"], "rate_limit_error");
    // The refused request took no local slot.
    assert_eq!(server.in_flight(), 1);
    assert_eq!(mock.requests().len(), 1);

    mock.hold(false);
    first.text().await.unwrap();
    eventually(|| server.in_flight() == 0).await;
    let third = server
        .post("/v1/chat/completions", &chat("model-a", false))
        .await;
    assert_eq!(third.status(), StatusCode::OK);
    assert_eq!(third.headers()["x-llama-lb-target"], "a1");
}

#[tokio::test]
async fn max_slots_falls_back_to_openrouter_at_the_limit() {
    let engine = Mock::start().await;
    engine.hold(true);
    let cloud = Mock::start().await;
    let (engine_url, cloud_url) = (engine.url(), cloud.url());
    let server = TestServer::start(move |c| {
        c.routing.model_fallback = false;
        c.api_keys[0].max_slots = Some(1);
        for backend in &mut c.backends {
            backend.base_url = engine_url.clone();
        }
        c.openrouter.base_url = format!("{cloud_url}/v1");
    })
    .await;
    let first = server
        .post("/v1/chat/completions", &chat("model-a", true))
        .await;
    assert_eq!(first.status(), StatusCode::OK);
    assert_eq!(first.headers()["x-llama-lb-target"], "a1");
    eventually(|| server.in_flight() == 1).await;
    assert_eq!(engine.requests().len(), 1);

    let second = server
        .post("/v1/chat/completions", &chat("model-a", false))
        .await;
    assert_eq!(second.status(), StatusCode::OK);
    assert_eq!(second.headers()["x-llama-lb-target"], "openrouter:personal");
    assert_eq!(second.headers()["x-llama-lb-route"], "openrouter");
    second.json::<Value>().await.unwrap();
    // It took no local slot.
    assert_eq!(server.in_flight(), 1);
    assert_eq!(engine.requests().len(), 1);
    let seen = cloud.requests().remove(0);
    assert_eq!(seen.path, "/v1/chat/completions");
    assert_eq!(seen.body["model"], "some/model");

    engine.hold(false);
    first.text().await.unwrap();
    eventually(|| server.in_flight() == 0).await;
}

#[tokio::test]
async fn tries_the_next_backend_when_one_is_down_or_not_ready() {
    let good = Mock::start().await;
    let starting = Mock::start().await;
    starting.status(503);
    for bad in [dead_url().await, starting.url()] {
        let url = good.url();
        let server = TestServer::start(|c| {
            c.backends[0].base_url = bad;
            c.backends[1].base_url = url;
        })
        .await;
        let response = server
            .post("/v1/chat/completions", &chat("model-a", false))
            .await;
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(response.headers()["x-llama-lb-target"], "a2");
        eventually(|| server.in_flight() == 0).await;
    }
}

#[tokio::test]
async fn gives_up_after_max_attempts() {
    let mock = Mock::start().await;
    mock.status(502);
    let url = mock.url();
    let server = TestServer::start(|c| {
        c.routing.max_attempts = 1;
        c.routing.openrouter_fallback = false;
        c.backends[2].enabled = false;
        c.backends[0].base_url.clone_from(&url);
        c.backends[1].base_url = url;
    })
    .await;
    let response = server
        .post("/v1/chat/completions", &chat("model-a", false))
        .await;
    assert_eq!(response.status(), StatusCode::BAD_GATEWAY);
    assert_eq!(mock.requests().len(), 1);
    let text = response.text().await.unwrap();
    assert!(
        !text.contains("a1") && !text.contains("127.0.0.1"),
        "{text}"
    );
    assert_eq!(server.in_flight(), 0);
}

/// Clients would take the 401 of a backend for a problem with their own key.
#[tokio::test]
async fn a_refused_backend_key_is_no_401_for_the_client() {
    let (wrong, right) = (Mock::start().await, Mock::start().await);
    wrong.status(401);
    let urls = [wrong.url(), right.url()];
    let server = TestServer::start(|c| {
        c.routing.openrouter_fallback = false;
        c.routing.model_fallback = false;
        for (backend, url) in c.backends.iter_mut().zip(urls) {
            backend.base_url = url;
            backend.api.push(Api::Responses);
        }
        c.backends[2].enabled = false;
    })
    .await;
    let requests = [
        ("/v1/chat/completions", chat("model-a", false)),
        ("/v1/chat/completions", chat("model-a", true)),
        ("/v1/messages", chat("model-a", false)),
        ("/v1/responses", response_request("model-a", false)),
    ];
    // The next backend has the right key.
    for (path, body) in &requests {
        let response = server.post(path, body).await;
        assert_eq!(response.status(), StatusCode::OK, "{path}");
        assert_eq!(response.headers()["x-llama-lb-target"], "a2", "{path}");
    }
    right.status(401);
    for (path, body) in &requests {
        let response = server.post(path, body).await;
        assert_eq!(response.status(), StatusCode::BAD_GATEWAY, "{path}");
        let text = response.text().await.unwrap();
        assert!(!text.contains("mock error"), "{text}");
    }

    let server = only_openrouter(&wrong, |_| {}).await;
    let body = chat("model-a", false);
    let response = server.post("/v1/chat/completions", &body).await;
    assert_eq!(response.status(), StatusCode::BAD_GATEWAY);
}

#[tokio::test]
async fn a_client_error_is_passed_on_and_not_retried() {
    let mock = Mock::start().await;
    mock.status(400);
    let server = with_backends([&mock; 3]).await;
    let response = server
        .post("/v1/chat/completions", &chat("model-a", false))
        .await;
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    assert_eq!(response.text().await.unwrap(), "mock error");
    assert_eq!(mock.requests().len(), 1);
}

#[tokio::test]
async fn a_rejected_effort_is_replaced_by_the_nearest_accepted_one() {
    let mock = Mock::start().await;
    mock.efforts(&["low", "high", "xhigh"]);
    let server = with_backends([&mock; 3]).await;
    // `none` takes one more try in the Anthropic format, which can also switch thinking off.
    for (requested, used, tries) in [
        ("low", None, [1, 1]),
        ("medium", Some("high"), [2, 2]),
        ("max", Some("xhigh"), [2, 2]),
        ("none", Some("low"), [3, 4]),
    ] {
        for (path, fields, tries) in [
            (
                "/v1/chat/completions",
                json!({"reasoning_effort": requested}),
                tries[0],
            ),
            (
                "/v1/messages",
                json!({"output_config": {"effort": requested}}),
                tries[1],
            ),
        ] {
            // The second time, the refusals are known.
            for (stream, tries) in [(false, tries), (true, 1)] {
                let before = mock.requests().len();
                let mut body = chat("model-a", stream);
                let fields = fields.as_object().unwrap().clone();
                body.as_object_mut().unwrap().extend(fields);
                let response = server.post(path, &body).await;
                assert_eq!(response.status(), StatusCode::OK);
                let header = response.headers().get("x-llama-lb-effort");
                assert_eq!(header.map(|value| value.to_str().unwrap()), used);
                assert!(response.text().await.unwrap().contains("t2 "));
                assert_eq!(mock.requests().len() - before, tries, "{requested}");
            }
        }
    }
    eventually(|| server.in_flight() == 0).await;
}

#[tokio::test]
async fn no_effort_becomes_disabled_thinking_in_the_anthropic_format() {
    let mock = Mock::start().await;
    mock.efforts(&["low", "disabled"]);
    let server = with_backends([&mock; 3]).await;
    let mut body = chat("model-a", false);
    body["output_config"] = json!({"effort": "none", "format": {}});
    for tries in [2, 1] {
        let before = mock.requests().len();
        let response = server.post("/v1/messages", &body).await;
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(response.headers()["x-llama-lb-effort"], "none");
        let requests = mock.requests();
        assert_eq!(requests.len() - before, tries);
        let sent = &requests.last().unwrap().body;
        assert_eq!(sent["thinking"], json!({"type": "disabled"}));
        assert_eq!(sent["output_config"], json!({"format": {}}));
    }
}

#[tokio::test]
async fn an_effort_in_two_fields_is_replaced_in_both() {
    let mock = Mock::start().await;
    mock.efforts(&["low", "high"]);
    let server = with_backends([&mock; 3]).await;
    let mut body = chat("model-a", false);
    body["reasoning_effort"] = "medium".into();
    body["chat_template_kwargs"] = json!({"reasoning_effort": "medium"});
    let response = server.post("/v1/chat/completions", &body).await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.headers()["x-llama-lb-effort"], "high");
    let sent = &mock.requests()[1].body;
    assert_eq!(sent["reasoning_effort"], "high");
    assert_eq!(sent["chat_template_kwargs"]["reasoning_effort"], "high");
}

#[tokio::test]
async fn a_changed_engine_does_not_fail_because_of_old_refusals() {
    let mock = Mock::start().await;
    mock.efforts(&["high"]);
    let server = with_backends([&mock; 3]).await;
    let mut body = chat("model-a", false);
    body["reasoning_effort"] = "medium".into();
    let post = async || server.post("/v1/chat/completions", &body).await;
    assert_eq!(post().await.headers()["x-llama-lb-effort"], "high");
    mock.efforts(&["medium"]);
    for _ in 0..2 {
        let response = post().await;
        assert_eq!(response.status(), StatusCode::OK);
        assert!(!response.headers().contains_key("x-llama-lb-effort"));
    }
    // Two at first, all seven to find the change, and then one.
    assert_eq!(mock.requests().len(), 2 + 7 + 1);
}

#[tokio::test]
async fn the_first_error_is_passed_on_when_no_effort_is_accepted() {
    let mock = Mock::start().await;
    mock.efforts(&[]);
    let server = with_backends([&mock; 3]).await;
    let mut body = chat("model-a", false);
    body["reasoning_effort"] = "high".into();
    let response = server.post("/v1/chat/completions", &body).await;
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    assert!(!response.headers().contains_key("x-llama-lb-effort"));
    assert!(response.text().await.unwrap().contains("'high'"));
    assert_eq!(mock.requests().len(), 7);

    // A level that is not known is the client's mistake.
    body["reasoning_effort"] = "extreme".into();
    let response = server.post("/v1/chat/completions", &body).await;
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    assert_eq!(mock.requests().len(), 8);
}

#[tokio::test]
async fn another_backend_gets_the_requested_effort_again() {
    // Fails on the second effort, because it is gone by then.
    let failing = Mock::start().await;
    failing.efforts(&[]);
    failing.fail_after(1);
    let good = Mock::start().await;
    good.efforts(&["medium"]);
    let server = with_backends([&failing, &good, &good]).await;
    let mut body = chat("model-a", false);
    body["reasoning_effort"] = "medium".into();
    let response = server.post("/v1/chat/completions", &body).await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.headers()["x-llama-lb-target"], "a2");
    assert_eq!(failing.requests()[1].body["reasoning_effort"], "high");
    assert_eq!(good.requests()[0].body["reasoning_effort"], "medium");
}

#[tokio::test]
async fn an_answer_that_breaks_off_is_not_retried() {
    let mock = Mock::start().await;
    mock.break_off(true);
    let server = with_backends([&mock; 3]).await;
    let response = server
        .post("/v1/chat/completions", &chat("model-a", true))
        .await;
    assert_eq!(response.status(), StatusCode::OK);
    // The client can tell that the answer is not complete.
    assert!(response.text().await.is_err());
    assert_eq!(mock.requests().len(), 1);
    eventually(|| server.in_flight() == 0).await;
}

#[tokio::test]
async fn a_silent_backend_times_out() {
    let mock = Mock::start().await;
    mock.hold(true);
    let url = mock.url();
    let server = TestServer::start(|c| {
        c.server.request_timeout_secs = 1;
        c.backends[0].base_url = url;
    })
    .await;
    let response = server
        .post("/v1/chat/completions", &chat("model-a", false))
        .await;
    assert_eq!(response.status(), StatusCode::BAD_GATEWAY);
    assert!(response.text().await.unwrap().contains("in time"));
}

#[tokio::test]
async fn rejects_requests_it_cannot_route() {
    let server = TestServer::start(|c| {
        c.server.max_body_mb = 1;
        c.api_keys[0].models = vec!["model-a".into()];
        c.api_keys[0].openrouter_fallback = false;
        c.backends[0].enabled = false;
        c.backends[1].enabled = false;
    })
    .await;
    for (body, status) in [
        (json!([]), StatusCode::BAD_REQUEST),
        (json!({"messages": []}), StatusCode::BAD_REQUEST),
        (chat("nope", false), StatusCode::NOT_FOUND),
        (chat("model-b", false), StatusCode::NOT_FOUND),
        (chat("model-a", false), StatusCode::BAD_GATEWAY),
        (
            json!({"model": "a".repeat(2 << 20)}),
            StatusCode::PAYLOAD_TOO_LARGE,
        ),
    ] {
        let response = server.post("/v1/messages", &body).await;
        assert_eq!(response.status(), status);
        let answer: Value = response.json().await.unwrap();
        assert_eq!(answer["type"], "error");
    }
    let anonymous = server
        .http
        .post(server.url("/v1/messages"))
        .json(&chat("model-a", false));
    assert_eq!(
        anonymous.send().await.unwrap().status(),
        StatusCode::UNAUTHORIZED
    );
}

#[tokio::test]
async fn falls_back_to_another_model() {
    let mock = Mock::start().await;
    let url = mock.url();
    let dead = dead_url().await;
    let server = TestServer::start(|c| {
        c.backends[0].base_url.clone_from(&dead);
        c.backends[1].base_url = dead;
        c.backends[2].base_url = url;
    })
    .await;
    let response = server
        .post("/v1/chat/completions", &chat("model-a", false))
        .await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.headers()["x-llama-lb-target"], "b1");
    assert_eq!(response.headers()["x-llama-lb-route"], "model_fallback");
    assert_eq!(mock.requests()[0].body["model"], "model-b");

    // Another model would count differently.
    let response = server
        .post("/v1/messages/count_tokens", &chat("model-a", false))
        .await;
    assert_eq!(response.status(), StatusCode::BAD_GATEWAY);
}

/// No local backend is available, and OpenRouter is the mock.
async fn only_openrouter(mock: &Mock, edit: impl FnOnce(&mut Config)) -> TestServer {
    let url = mock.url();
    TestServer::start(|c| {
        c.backends.iter_mut().for_each(|b| b.enabled = false);
        c.openrouter.base_url = format!("{url}/v1");
        c.openrouter.accounts.push(OpenRouterAccount {
            id: "work".into(),
            api_key: Some(Secret::new("sk-work")),
            default_model: "work/model".into(),
        });
        edit(c);
    })
    .await
}

#[tokio::test]
async fn uses_openrouter_when_no_slot_is_free() {
    let engine = Mock::start().await;
    engine.hold(true);
    let cloud = Mock::start().await;
    let (engine_url, cloud_url) = (engine.url(), cloud.url());
    let server = TestServer::start(|c| {
        for backend in &mut c.backends {
            backend.base_url.clone_from(&engine_url);
            backend.slots = 1;
        }
        c.openrouter.base_url = format!("{cloud_url}/v1");
    })
    .await;
    let mut running = Vec::new();
    for expected in ["primary", "primary", "model_fallback", "openrouter"] {
        let response = server.post("/v1/messages", &chat("model-a", true)).await;
        assert_eq!(response.headers()["x-llama-lb-route"], expected);
        running.push(response);
    }
    let last = running.pop().unwrap();
    assert_eq!(last.headers()["x-llama-lb-target"], "openrouter:personal");
    assert!(last.text().await.unwrap().contains("message_stop"));
    // It took no local slot.
    assert_eq!(server.in_flight(), 3);
    drop(running);

    let seen = cloud.requests().remove(0);
    assert_eq!(seen.path, "/v1/messages");
    assert_eq!(seen.body["model"], "some/model");
    assert_eq!(
        seen.headers["authorization"],
        "Bearer sk-or-v1-0123456789abcdef"
    );
}

#[tokio::test]
async fn stateless_and_stored_responses_use_openrouter() {
    let cloud = Mock::start().await;
    let server = only_openrouter(&cloud, |_| {}).await;
    for stream in [false, true] {
        let response = server
            .post("/v1/responses", &response_request("model-a", stream))
            .await;
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(response.headers()["x-llama-lb-route"], "openrouter");
        response.text().await.unwrap();

        let mut request = response_request("model-a", stream);
        request["store"] = json!(true);
        let response = server.post("/v1/responses", &request).await;
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(response.headers()["x-llama-lb-route"], "openrouter");
        let body = response.text().await.unwrap();
        let id = if stream {
            let start = body.find("resp_").unwrap();
            let rest = &body[start..];
            rest[..rest.find('"').unwrap()].to_owned()
        } else {
            let body: Value = serde_json::from_str(&body).unwrap();
            body["id"].as_str().unwrap().to_owned()
        };
        let stored = server
            .app
            .db
            .load_response("laptop", &id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(stored.status, "completed");
        assert_eq!(stored.backend_id.as_deref(), Some("openrouter:personal"));
        assert_eq!(stored.upstream_model.as_deref(), Some("some/model"));

        let next = json!({"input": "next", "previous_response_id": id, "stream": stream});
        let response = server.post("/v1/responses", &next).await;
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(response.headers()["x-llama-lb-route"], "openrouter");
        response.text().await.unwrap();
    }
    for seen in cloud.requests() {
        assert_eq!(seen.path, "/v1/responses");
        assert_eq!(seen.body["model"], "some/model");
        assert_eq!(seen.body["store"], false);
        assert!(seen.body.get("previous_response_id").is_none());
    }
}

#[tokio::test]
async fn a_stored_conversation_moves_to_openrouter_and_back() {
    let engine = Mock::start().await;
    let cloud = Mock::start().await;
    let (engine_url, cloud_url) = (engine.url(), cloud.url());
    let server = TestServer::start(|c| {
        c.routing.affinity_wait_ms = 0;
        c.routing.model_fallback = false;
        for backend in &mut c.backends {
            backend.base_url.clone_from(&engine_url);
            backend.slots = 1;
            backend.api.push(Api::Responses);
        }
        c.openrouter.base_url = format!("{cloud_url}/v1");
    })
    .await;
    let reasoning = |items: &Value| -> Vec<String> {
        items
            .as_array()
            .unwrap()
            .iter()
            .filter(|item| item["type"] == "reasoning")
            .map(|item| item["id"].as_str().unwrap().to_owned())
            .collect()
    };
    let fill = async || {
        engine.hold(true);
        let mut running = Vec::new();
        for _ in 0..2 {
            running.push(server.post("/v1/messages", &chat("model-a", true)).await);
        }
        running
    };
    let ask = async |body: Value, target_is_cloud: bool| -> String {
        let response = server.post("/v1/responses", &body).await;
        assert_eq!(response.status(), StatusCode::OK);
        let route = response.headers()["x-llama-lb-route"].clone();
        assert_eq!(route == "openrouter", target_is_cloud, "{route:?}");
        let body: Value = response.json().await.unwrap();
        body["id"].as_str().unwrap().to_owned()
    };

    let running = fill().await;
    let input = json!([
        {"type": "reasoning", "id": "rs_cloud", "summary": [], "encrypted_content": "sealed"},
        {"type": "reasoning", "id": "rs_plain", "summary": []},
        {"type": "message", "role": "user", "content": "first"},
    ]);
    let first = ask(
        json!({"model": "model-a", "input": input, "store": true}),
        true,
    )
    .await;
    // The client's own items are passed on as they are.
    let seen = cloud.requests().pop().unwrap();
    assert_eq!(reasoning(&seen.body["input"]), ["rs_cloud", "rs_plain"]);
    drop(running);
    engine.hold(false);
    while server.in_flight() > 0 {
        tokio::task::yield_now().await;
    }

    let second = ask(
        json!({"input": "second", "previous_response_id": first}),
        false,
    )
    .await;
    let seen = engine.requests().pop().unwrap();
    assert_eq!(reasoning(&seen.body["input"]), ["rs_plain"]);

    // Its backend is full now, so the pinned continuation leaves it.
    let running = fill().await;
    ask(
        json!({"input": "third", "previous_response_id": second}),
        true,
    )
    .await;
    let seen = cloud.requests().pop().unwrap();
    assert_eq!(reasoning(&seen.body["input"]), [] as [String; 0]);
    let last = seen.body["input"].as_array().unwrap().last().unwrap();
    assert!(last.to_string().contains("third"), "{last}");
    drop(running);
}

#[tokio::test]
async fn background_responses_use_openrouter() {
    let cloud = Mock::start().await;
    let server = only_openrouter(&cloud, |_| {}).await;
    let response = server
        .post(
            "/v1/responses",
            &json!({"model": "model-a", "input": "hi", "background": true}),
        )
        .await;
    assert_eq!(response.status(), StatusCode::OK);
    let body: Value = response.json().await.unwrap();
    let id = body["id"].as_str().unwrap().to_owned();
    for _ in 0..200 {
        let stored = server.app.db.load_response("laptop", &id).await.unwrap();
        let stored = stored.unwrap();
        if stored.status == "completed" {
            assert_eq!(stored.backend_id.as_deref(), Some("openrouter:personal"));
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("the background response did not complete");
}

#[tokio::test]
async fn responses_respect_the_openrouter_switches_and_compact_stays_local() {
    let cloud = Mock::start().await;
    let edits: [fn(&mut Config); 3] = [
        |c| c.routing.openrouter_fallback = false,
        |c| c.api_keys[0].openrouter_fallback = false,
        |c| c.openrouter.default_account = None,
    ];
    for edit in edits {
        let server = only_openrouter(&cloud, edit).await;
        let response = server
            .post("/v1/responses", &response_request("model-a", false))
            .await;
        assert_eq!(response.status(), StatusCode::BAD_GATEWAY);
    }
    let server = only_openrouter(&cloud, |_| {}).await;
    let response = forward_operation(
        &server,
        "/v1/responses/compact",
        EndpointKind::ResponsesCompact,
        true,
        &json!({"model": "model-a", "input": "hi"}),
    )
    .await;
    assert_eq!(response.status(), StatusCode::BAD_GATEWAY);
    assert!(cloud.requests().is_empty());
}

#[tokio::test]
async fn an_api_key_can_have_its_own_account_and_model() {
    let mock = Mock::start().await;
    let edits: [fn(&mut Config); 3] = [
        |c| c.api_keys[0].openrouter_account = Some("work".into()),
        |c| c.api_keys[0].openrouter_model = Some("own/model".into()),
        |c| c.openrouter.default_account = Some("work".into()),
    ];
    let expected = [
        ("Bearer sk-work", "work/model"),
        ("Bearer sk-or-v1-0123456789abcdef", "own/model"),
        ("Bearer sk-work", "work/model"),
    ];
    for (edit, (key, model)) in edits.into_iter().zip(expected) {
        let server = only_openrouter(&mock, edit).await;
        let response = server
            .post("/v1/chat/completions", &chat("model-a", false))
            .await;
        assert_eq!(response.status(), StatusCode::OK);
        let seen = mock.requests().pop().unwrap();
        assert_eq!(seen.headers["authorization"], key);
        assert_eq!(seen.body["model"], model);
    }
}

#[tokio::test]
async fn openrouter_can_be_switched_off() {
    let mock = Mock::start().await;
    let edits: [fn(&mut Config); 3] = [
        |c| c.routing.openrouter_fallback = false,
        |c| c.api_keys[0].openrouter_fallback = false,
        |c| c.openrouter.default_account = None,
    ];
    for edit in edits {
        let server = only_openrouter(&mock, edit).await;
        let response = server
            .post("/v1/chat/completions", &chat("model-a", false))
            .await;
        assert_eq!(response.status(), StatusCode::BAD_GATEWAY);
    }
    assert_eq!(mock.requests().len(), 0);
}

#[tokio::test]
async fn an_error_of_openrouter_reaches_the_client() {
    let mock = Mock::start().await;
    let server = only_openrouter(&mock, |_| {}).await;
    // No credit left: the client should see that.
    mock.status(402);
    let response = server
        .post("/v1/chat/completions", &chat("model-a", false))
        .await;
    assert_eq!(response.status(), StatusCode::PAYMENT_REQUIRED);
    mock.status(503);
    let response = server
        .post("/v1/chat/completions", &chat("model-a", false))
        .await;
    assert_eq!(response.status(), StatusCode::BAD_GATEWAY);
}

#[tokio::test]
async fn measures_streams_in_both_formats() {
    let mock = Mock::start().await;
    mock.delays(Duration::from_millis(100), Duration::from_millis(50));
    let server = with_backends([&mock; 3]).await;
    for path in ["/v1/chat/completions", "/v1/messages"] {
        let response = server.post(path, &chat("default", true)).await;
        response.text().await.unwrap();
        let record = server.app.metrics.recent("a1").pop().unwrap();
        assert_eq!(record.api_key_id, "laptop");
        assert_eq!(record.requested_model, "default");
        assert_eq!(record.served_model.as_deref(), Some("model-a"));
        assert_eq!(
            (record.status, record.attempts, record.stream),
            (200, 1, true)
        );
        let sample = record.sample;
        assert_eq!(
            (sample.prompt_tokens, sample.completion_tokens),
            (Some(10), Some(3))
        );
        // 10 tokens in 100 ms and 2 in 100 ms. A busy machine can only be slower.
        let (prefill, tg) = (sample.prefill_tps.unwrap(), sample.tg_tps.unwrap());
        assert!((40.0..=101.0).contains(&prefill), "{prefill}");
        assert!((8.0..=21.0).contains(&tg), "{tg}");
        assert!(record.duration_ms >= 200);
    }
}

#[tokio::test]
async fn measures_responses_streams_and_whole_answers() {
    let mock = Mock::start().await;
    mock.delays(Duration::from_millis(100), Duration::from_millis(50));
    let server = with_responses_backends([&mock; 3]).await;

    let response = server
        .post("/v1/responses", &response_request("model-a", true))
        .await;
    response.text().await.unwrap();
    let record = server.app.metrics.recent("a1").pop().unwrap();
    assert_eq!(record.api, Api::Responses);
    assert_eq!(
        (record.sample.prompt_tokens, record.sample.completion_tokens),
        (Some(10), Some(3))
    );
    assert!(record.sample.ttft_ms.is_some());
    assert!(record.sample.prefill_tps.is_some());
    assert!(record.sample.tg_tps.is_some());

    let response = server
        .post("/v1/responses", &response_request("model-a", false))
        .await;
    response.json::<Value>().await.unwrap();
    eventually(|| server.in_flight() == 0).await;
    let record = server.app.metrics.recent("a1").pop().unwrap();
    assert_eq!(record.api, Api::Responses);
    assert_eq!(
        (record.sample.prompt_tokens, record.sample.completion_tokens),
        (Some(10), Some(3))
    );
    assert_eq!(server.in_flight(), 0);
}

#[tokio::test]
async fn hides_the_usage_event_unless_the_client_asked_for_it() {
    let mock = Mock::start().await;
    let server = with_backends([&mock; 3]).await;
    for (options, visible) in [
        (Value::Null, false),
        (json!({"include_usage": false}), false),
        (json!({"include_usage": true}), true),
    ] {
        let mut body = chat("model-a", true);
        body["stream_options"] = options;
        let text = server
            .post("/v1/chat/completions", &body)
            .await
            .text()
            .await
            .unwrap();
        assert_eq!(text.contains("prompt_tokens"), visible, "{text}");
        assert!(text.contains("t2 ") && text.contains("[DONE]"));
        let seen = mock.requests().pop().unwrap();
        assert_eq!(seen.body["stream_options"]["include_usage"], true);
    }
    // Only streams have this option.
    server
        .post("/v1/chat/completions", &chat("model-a", false))
        .await;
    assert!(
        mock.requests()
            .pop()
            .unwrap()
            .body
            .get("stream_options")
            .is_none()
    );
}

#[tokio::test]
async fn asks_supported_engines_for_prompt_progress_on_streams_only() {
    use crate::config::Engine;
    async fn start(url: String, engine: Engine) -> TestServer {
        TestServer::start(|c| {
            c.routing.model_fallback = false;
            c.routing.openrouter_fallback = false;
            for backend in &mut c.backends {
                backend.base_url = url.clone();
                backend.engine = engine;
            }
        })
        .await
    }
    let mock = Mock::start().await;
    let url = mock.url();
    // The engines whose chat/completions streams answer `return_progress`.
    for engine in [
        Engine::Radiance,
        Engine::Basalt,
        Engine::Strata,
        Engine::LlamaCpp,
    ] {
        let server = start(url.clone(), engine).await;
        let mut body = chat("model-a", true);
        body["return_progress"] = json!(false);
        server
            .post("/v1/chat/completions", &body)
            .await
            .text()
            .await
            .unwrap();
        assert_eq!(
            mock.requests().pop().unwrap().body["return_progress"],
            true,
            "{engine:?}"
        );
        // Whole answers have no progress to report.
        server
            .post("/v1/chat/completions", &chat("model-a", false))
            .await
            .text()
            .await
            .unwrap();
        assert!(
            mock.requests()
                .pop()
                .unwrap()
                .body
                .get("return_progress")
                .is_none(),
            "{engine:?}"
        );
        // Anthropic reports its prompt in `message_start` instead.
        server
            .post("/v1/messages", &chat("model-a", true))
            .await
            .text()
            .await
            .unwrap();
        assert!(
            mock.requests()
                .pop()
                .unwrap()
                .body
                .get("return_progress")
                .is_none(),
            "{engine:?}"
        );
    }
    // Other engines may reject an unknown field, so they are never asked.
    for engine in [Engine::Vllm, Engine::SgLang, Engine::Generic] {
        let server = start(url.clone(), engine).await;
        server
            .post("/v1/chat/completions", &chat("model-a", true))
            .await
            .text()
            .await
            .unwrap();
        assert!(
            mock.requests()
                .pop()
                .unwrap()
                .body
                .get("return_progress")
                .is_none(),
            "{engine:?}"
        );
    }
}

#[tokio::test]
async fn prompt_progress_is_hidden_unless_the_client_asked_for_it() {
    let upstream = ProgressUpstream::start().await;
    let server = with_progress_backend(&upstream).await;
    for (client_value, visible) in [
        (Some(json!(false)), false),
        (None, false),
        (Some(json!(true)), true),
    ] {
        let mut body = chat("model-a", true);
        if let Some(value) = client_value {
            body["return_progress"] = value;
        }
        let text = server
            .post("/v1/chat/completions", &body)
            .await
            .text()
            .await
            .unwrap();
        assert_eq!(text.contains("prompt_progress"), visible, "{text}");
        assert!(text.contains("hi") && text.contains("[DONE]"), "{text}");
        // The gateway always asks the supported engine, whatever the client said.
        assert_eq!(upstream.requests().pop().unwrap()["return_progress"], true);
    }
}

#[tokio::test]
async fn return_progress_is_restored_before_a_retry_on_a_generic_backend() {
    use crate::config::Engine;
    let generic = Mock::start().await;
    let (dead, generic_url) = (dead_url().await, generic.url());
    let server = TestServer::start(move |c| {
        c.backends[0].base_url = dead;
        c.backends[0].engine = Engine::Radiance;
        c.backends[1].base_url = generic_url;
        c.backends[1].engine = Engine::Generic;
        c.backends[2].enabled = false;
        c.routing.openrouter_fallback = false;
    })
    .await;
    // Client said no: the retry must see `false`, not the gateway's `true`.
    let mut body = chat("model-a", true);
    body["return_progress"] = json!(false);
    let text = server
        .post("/v1/chat/completions", &body)
        .await
        .text()
        .await
        .unwrap();
    assert!(text.contains("t0 "), "{text}");
    assert_eq!(
        generic.requests().pop().unwrap().body["return_progress"],
        false
    );
    // Client said nothing: the retry must see no field at all.
    let text = server
        .post("/v1/chat/completions", &chat("model-a", true))
        .await
        .text()
        .await
        .unwrap();
    assert!(text.contains("t0 "), "{text}");
    assert!(
        generic
            .requests()
            .pop()
            .unwrap()
            .body
            .get("return_progress")
            .is_none()
    );
}

#[tokio::test]
async fn return_progress_is_restored_before_an_openrouter_fallback() {
    use crate::config::Engine;
    let cloud = Mock::start().await;
    let (dead, cloud_url) = (dead_url().await, cloud.url());
    let server = TestServer::start(move |c| {
        c.backends[0].base_url = dead;
        c.backends[0].engine = Engine::Radiance;
        c.backends[1].enabled = false;
        c.backends[2].enabled = false;
        c.openrouter.base_url = format!("{cloud_url}/v1");
    })
    .await;
    let mut body = chat("model-a", true);
    body["return_progress"] = json!(false);
    let text = server
        .post("/v1/chat/completions", &body)
        .await
        .text()
        .await
        .unwrap();
    assert!(text.contains("t0 "), "{text}");
    assert_eq!(
        cloud.requests().pop().unwrap().body["return_progress"],
        false
    );
    let text = server
        .post("/v1/chat/completions", &chat("model-a", true))
        .await
        .text()
        .await
        .unwrap();
    assert!(text.contains("t0 "), "{text}");
    assert!(
        cloud
            .requests()
            .pop()
            .unwrap()
            .body
            .get("return_progress")
            .is_none()
    );
}

#[tokio::test]
async fn prompt_progress_reports_the_slot_prompt_while_the_stream_is_held() {
    let upstream = ProgressUpstream::start().await;
    upstream.hold(true);
    let server = with_progress_backend(&upstream).await;
    // Log in as admin so the overview can be read over HTTP.
    server
        .app
        .db
        .add_user("viliam", "", crate::db::Role::Admin)
        .await
        .unwrap();
    let admin = server.app.db.user_by_name("viliam").await.unwrap();
    let token = server.app.sessions.issue(&admin.unwrap(), 60).unwrap();
    let mut body = chat("model-a", true);
    body["return_progress"] = json!(false);
    let client = server.http.clone();
    let url = server.url("/v1/chat/completions");
    let request = tokio::spawn(async move {
        client
            .post(url)
            .bearer_auth(KEY)
            .json(&body)
            .send()
            .await
            .unwrap()
    });
    // Wait until the held progress chunk has been measured, then read the
    // overview while the answer chunk is still held back.
    let mut overview = Value::Null;
    for _ in 0..500 {
        let response = server
            .http
            .get(server.url("/admin/api/overview"))
            .bearer_auth(&token)
            .send()
            .await
            .unwrap();
        overview = response.json().await.unwrap();
        if overview["slot_prompts"]
            .as_array()
            .is_some_and(|prompts| prompts.iter().any(|p| p["prompt_tokens"] == json!(1234)))
        {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(server.in_flight(), 1);
    assert_eq!(overview["slot_prompts"][0]["backend_id"], "a1");
    assert_eq!(overview["slot_prompts"][0]["prompt_tokens"], 1234);
    upstream.hold(false);
    let response = request.await.unwrap();
    let text = response.text().await.unwrap();
    assert!(!text.contains("prompt_progress"), "{text}");
    assert!(text.contains("hi"), "{text}");
    eventually(|| server.in_flight() == 0).await;
}

#[tokio::test]
async fn prompt_progress_prefill_failure_fails_over_to_the_next_backend() {
    use crate::config::Engine;
    let dying = ProgressUpstream::start().await;
    dying.break_off(true);
    let good = ProgressUpstream::start().await;
    let (dying_url, good_url) = (dying.url.clone(), good.url.clone());
    let server = TestServer::start(move |c| {
        c.backends[0].base_url = dying_url;
        c.backends[0].engine = Engine::Radiance;
        c.backends[1].base_url = good_url;
        c.backends[1].engine = Engine::Radiance;
        c.backends[2].enabled = false;
        c.routing.openrouter_fallback = false;
    })
    .await;
    let mut body = chat("model-a", true);
    body["return_progress"] = json!(false);
    let response = server.post("/v1/chat/completions", &body).await;
    assert_eq!(response.status(), StatusCode::OK);
    let text = response.text().await.unwrap();
    assert!(text.contains("hi"), "{text}");
    assert!(!text.contains("prompt_progress"), "{text}");
    assert_eq!(dying.requests().len(), 1);
    assert_eq!(good.requests().len(), 1);
}

#[tokio::test]
async fn records_disconnects_and_broken_answers() {
    let mock = Mock::start().await;
    let server = with_backends([&mock; 3]).await;
    mock.hold(true);
    let response = server.post("/v1/messages", &chat("model-b", true)).await;
    drop(response);
    eventually(|| server.app.metrics.recent("b1").len() == 1).await;
    mock.hold(false);
    mock.break_off(true);
    let response = server.post("/v1/messages", &chat("model-b", true)).await;
    assert!(response.text().await.is_err());
    eventually(|| server.app.metrics.recent("b1").len() == 2).await;
    let records = server.app.metrics.recent("b1");
    assert_eq!(records[0].status, 499);
    assert!(records[1].error.as_ref().unwrap().starts_with("cut off"));
}

#[tokio::test]
async fn logs_served_and_refused_requests() {
    let mock = Mock::start().await;
    let server = with_backends([&mock; 3]).await;
    server.post("/v1/messages", &chat("model-a", false)).await;
    server.post("/v1/messages", &chat("nope", false)).await;
    // Neither a generation nor a client that is known.
    server
        .post("/v1/messages/count_tokens", &chat("model-a", false))
        .await;
    let anonymous = server
        .http
        .post(server.url("/v1/messages"))
        .json(&json!({}));
    anonymous.send().await.unwrap();
    while server.app.db.count_requests().await < 2 {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(server.app.db.count_requests().await, 2);
}

#[tokio::test]
async fn slot_usage_belongs_to_the_api_key_and_the_serving_model() {
    let mock = Mock::start().await;
    mock.hold(true);
    let url = mock.url();
    let server = TestServer::start(|c| {
        c.backends[0].enabled = false;
        c.backends[1].enabled = false;
        c.backends[2].base_url = url;
        let mut other = c.api_keys[0].clone();
        other.id = "phone".into();
        other.key_sha256 = crate::auth::api_key::hash("other");
        c.api_keys.push(other);
    })
    .await;
    // Asks for model-a, but model-b serves it.
    let first = server.post("/v1/messages", &chat("model-a", true)).await;
    let second = server.post("/v1/messages", &chat("model-b", true)).await;
    let request = server
        .http
        .post(server.url("/v1/messages"))
        .bearer_auth("other");
    let third = request.json(&chat("model-b", true)).send().await.unwrap();

    let snapshot = server.app.live.snapshot();
    let usage = &snapshot.pools().usage;
    let live: Vec<_> = usage
        .live()
        .into_iter()
        .map(|(holder, slots)| (holder.api_key_id, holder.backend_id, holder.model, slots))
        .collect();
    let row = |key: &str, slots| (key.to_owned(), "b1".to_owned(), "model-b".to_owned(), slots);
    assert_eq!(live, [row("laptop", 2), row("phone", 1)]);
    assert_eq!(server.in_flight(), 3);

    drop((first, second, third));
    eventually(|| server.in_flight() == 0).await;
    assert_eq!(usage.live(), []);
    crate::metrics::save_slot_usage(&server.app, true).await;
    let saved = server.app.db.slot_minutes(0, i64::MAX).await.unwrap();
    assert_eq!(saved.iter().map(|m| m.requests).sum::<i64>(), 3);
}

#[tokio::test]
async fn records_an_answer_that_is_not_streamed() {
    let mock = Mock::start().await;
    let server = with_backends([&mock; 3]).await;
    for path in ["/v1/chat/completions", "/v1/messages"] {
        let response = server.post(path, &chat("model-b", false)).await;
        assert!(response.headers().contains_key("content-length"));
        response.json::<Value>().await.unwrap();
        eventually(|| server.in_flight() == 0).await;
        let record = server.app.metrics.recent("b1").pop().unwrap();
        assert_eq!((record.status, record.error), (200, None), "{path}");
        assert!(record.sample.completion_tokens.is_some(), "{path}");
    }
}

/// The mock as a1 and b1, which make vectors, and as a2 if model A also `chats`. It has one slot for
/// vectors, and `cloud` is OpenRouter.
async fn with_embeddings(mock: &Mock, cloud: &Mock, chats: bool) -> TestServer {
    let (url, cloud_url) = (mock.url(), cloud.url());
    TestServer::start(|c| {
        for (backend, api) in c.backends.iter_mut().zip([
            vec![Api::Embeddings],
            vec![Api::OpenAi],
            vec![Api::OpenAi, Api::Embeddings],
        ]) {
            backend.base_url.clone_from(&url);
            backend.api = api;
        }
        c.backends[0].slots = 1;
        c.backends[1].enabled = chats;
        // Not even a model that is named for it stands in.
        c.models[0].fallback_order = vec!["model-b".into()];
        c.openrouter.base_url = format!("{cloud_url}/v1");
    })
    .await
}

fn texts(model: &str) -> Value {
    json!({"model": model, "input": ["one", "two"], "dimensions": 2, "encoding_format": "float"})
}

#[tokio::test]
async fn embeddings_are_passed_on_and_measured() {
    let (mock, cloud) = (Mock::start().await, Mock::start().await);
    let server = with_embeddings(&mock, &cloud, true).await;
    let response = server.post("/v1/embeddings", &texts("model-a")).await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.headers()["x-llama-lb-target"], "a1");
    let body: Value = response.json().await.unwrap();
    assert_eq!(body["data"][0]["embedding"], json!([0.6, 0.8]));

    let seen = mock.requests().pop().unwrap();
    assert_eq!(seen.path, "/v1/embeddings");
    assert_eq!(seen.body["input"], json!(["one", "two"]));
    assert_eq!(seen.body["dimensions"], 2);
    assert!(seen.body.get("stream_options").is_none(), "{:?}", seen.body);

    eventually(|| server.in_flight() == 0).await;
    let record = server.app.metrics.recent("a1").pop().unwrap();
    assert_eq!((record.api, record.status), (Api::Embeddings, 200));
    assert_eq!(record.sample.prompt_tokens, Some(7));
    assert_eq!(record.sample.completion_tokens, None);
}

#[tokio::test]
async fn embeddings_never_come_from_another_model() {
    let (mock, cloud) = (Mock::start().await, Mock::start().await);
    let server = with_embeddings(&mock, &cloud, true).await;
    mock.hold(true);
    let url = server.url("/v1/embeddings");
    let request = server.http.post(url).bearer_auth(KEY);
    let first = tokio::spawn(request.json(&texts("model-a")).send());
    eventually(|| server.in_flight() == 1).await;

    let second = server.post("/v1/embeddings", &texts("model-a")).await;
    assert_eq!(second.status(), StatusCode::TOO_MANY_REQUESTS);
    mock.hold(false);
    assert_eq!(first.await.unwrap().unwrap().status(), StatusCode::OK);

    // A failure is no reason either.
    mock.fail_after(0);
    let failed = server.post("/v1/embeddings", &texts("model-a")).await;
    assert_eq!(failed.status(), StatusCode::BAD_GATEWAY);
    let body: Value = failed.json().await.unwrap();
    assert_eq!(body["error"]["type"], "server_error");
    let models = mock
        .requests()
        .into_iter()
        .map(|seen| seen.body["model"].clone());
    let models: Vec<_> = models.collect();
    assert_eq!(models, vec![models[0].clone(); 2]);
    assert_eq!(cloud.requests().len(), 0);
}

/// Asks for embeddings, and returns the status and the model that OpenRouter was asked for.
async fn embeddings_from_openrouter(
    model: &str,
    edit: impl FnOnce(&mut Config),
) -> (u16, Option<Value>) {
    let (mock, cloud) = (Mock::start().await, Mock::start().await);
    let (url, cloud_url) = (mock.url(), cloud.url());
    let server = TestServer::start(|c| {
        for backend in &mut c.backends {
            backend.base_url.clone_from(&url);
        }
        // Model A has a backend for them, and model B has none.
        c.backends[0].api = vec![Api::Embeddings];
        c.openrouter.base_url = format!("{cloud_url}/v1");
        // It is for chats.
        c.api_keys[0].openrouter_model = Some("some/chat".into());
        edit(c);
    })
    .await;
    let response = server.post("/v1/embeddings", &texts(model)).await;
    let status = response.status().as_u16();
    let route = response.headers().get("x-llama-lb-route").cloned();
    response.bytes().await.unwrap();
    assert_eq!(server.in_flight(), 0);
    let mut seen = cloud.requests();
    assert!(seen.len() < 2);
    let seen = seen.pop();
    if let Some(seen) = &seen {
        assert_eq!(route.unwrap(), "openrouter");
        assert_eq!(seen.path, "/v1/embeddings");
        assert_eq!(seen.body["input"], json!(["one", "two"]));
        assert_eq!(mock.requests().len(), 0);
        let record = server.app.metrics.recent("openrouter:personal").pop();
        let record = record.unwrap();
        assert_eq!(record.requested_model, model);
        assert_eq!(record.sample.prompt_tokens, Some(7));
    }
    (status, seen.map(|seen| seen.body["model"].clone()))
}

#[tokio::test]
async fn openrouter_makes_embeddings_only_for_models_without_an_own_backend() {
    let bge = Some(json!("baai/bge-m3"));
    for model in ["model-b", "text-embedding-3-small"] {
        let answer = embeddings_from_openrouter(model, |_| {}).await;
        assert_eq!(answer, (200, bge.clone()), "{model}");
    }
    let named = |c: &mut Config| c.openrouter.embedding_model = Some("qwen/other".into());
    let answer = embeddings_from_openrouter("model-b", named).await;
    assert_eq!(answer, (200, Some(json!("qwen/other"))));

    // An own backend, also by an alias of the model, and also when it is disabled or down.
    for model in ["model-a", "default"] {
        assert_eq!(embeddings_from_openrouter(model, |_| {}).await, (200, None));
    }
    let disabled = |c: &mut Config| c.backends[0].enabled = false;
    let answer = embeddings_from_openrouter("model-a", disabled).await;
    assert_eq!(answer, (502, None));
    let dead = dead_url().await;
    let down = |c: &mut Config| c.backends[0].base_url = dead;
    let answer = embeddings_from_openrouter("model-a", down).await;
    assert_eq!(answer, (502, None));
}

type Edit = fn(&mut Config);

#[tokio::test]
async fn embeddings_go_to_openrouter_only_if_the_key_may_use_it() {
    // With the answers for a model without a backend for them, and for an unknown one.
    let cases: [(&str, Edit, u16, u16); 7] = [
        (
            "no model set",
            |c| c.openrouter.embedding_model = None,
            502,
            404,
        ),
        ("off", |c| c.routing.openrouter_fallback = false, 502, 404),
        (
            "off for the key",
            |c| c.api_keys[0].openrouter_fallback = false,
            502,
            404,
        ),
        (
            "no account",
            |c| c.openrouter.default_account = None,
            502,
            404,
        ),
        (
            "limited key",
            |c| c.api_keys[0].models = vec!["model-b".into()],
            200,
            404,
        ),
        (
            "other key",
            |c| c.api_keys[0].models = vec!["model-a".into()],
            404,
            404,
        ),
        ("disabled model", |c| c.models[1].enabled = false, 404, 200),
    ];
    for (case, edit, known, unknown) in cases {
        for (model, expected) in [("model-b", known), ("nope", unknown)] {
            let (status, asked) = embeddings_from_openrouter(model, edit).await;
            assert_eq!(status, expected, "{case}, {model}");
            assert_eq!(asked.is_some(), expected == 200, "{case}, {model}");
        }
    }
}

#[tokio::test]
async fn an_error_of_openrouter_for_embeddings_names_the_requested_model() {
    let (mock, cloud) = (Mock::start().await, Mock::start().await);
    cloud.status(503);
    let server = with_embeddings(&mock, &cloud, true).await;
    let response = server.post("/v1/embeddings", &texts("nope")).await;
    assert_eq!(response.status(), StatusCode::BAD_GATEWAY);
    let body: Value = response.json().await.unwrap();
    assert_eq!(body["error"]["message"], "no backend for nope is available");

    // Requests without a model are still wrong.
    let response = server.post("/v1/embeddings", &json!({"input": "x"})).await;
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn models_that_only_make_embeddings_are_listed_as_such() {
    let (mock, cloud) = (Mock::start().await, Mock::start().await);
    let server = with_embeddings(&mock, &cloud, true).await;
    let list: Value = server.get("/v1/models").await.json().await.unwrap();
    assert_eq!(
        list["data"][0]["api"],
        json!(["openai", "responses", "embeddings"])
    );

    let server = with_embeddings(&mock, &cloud, false).await;
    let list: Value = server.get("/v1/models").await.json().await.unwrap();
    assert_eq!(list["data"][0]["api"], json!(["embeddings"]));
    assert_eq!(list["data"][0]["output_modalities"], json!([]));
    // Chats go elsewhere.
    let response = server
        .post("/v1/chat/completions", &chat("model-a", false))
        .await;
    assert_eq!(response.headers()["x-llama-lb-target"], "b1");
}

/// Sends a request of a session and returns the backend that served it.
async fn session_target(server: &TestServer, header: Option<(&str, &str)>, body: &Value) -> String {
    let mut request = server.http.post(server.url("/v1/chat/completions"));
    if let Some((name, value)) = header {
        request = request.header(name, value);
    }
    let response = request.bearer_auth(KEY).json(body).send().await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let target = response.headers()["x-llama-lb-target"].to_str().unwrap();
    let target = target.to_owned();
    response.bytes().await.unwrap();
    target
}

#[tokio::test]
async fn finds_the_session_in_headers_and_body() {
    let mock = Mock::start().await;
    let server = with_backends([&mock; 3]).await;
    let plain = chat("model-a", false);
    let sessions = || {
        let pools = server.app.live.snapshot();
        let sessions = pools.pools().affinity.sessions(tokio::time::Instant::now());
        sessions.values().sum::<u32>()
    };
    let long = "x".repeat(257);
    for header in [None, Some(("session-id", "")), Some(("session-id", &long))] {
        session_target(&server, header, &plain).await;
        assert_eq!(sessions(), 0);
    }
    let mut expected = 0;
    for name in [
        "x-session-affinity",
        "x-claude-code-session-id",
        "x-session-id",
        "session-id",
        "session_id",
    ] {
        expected += 1;
        let home = session_target(&server, Some((name, name)), &plain).await;
        for _ in 0..3 {
            let next = session_target(&server, Some((name, name)), &plain).await;
            assert_eq!(next, home, "{name}");
        }
        assert_eq!(sessions(), expected, "{name}");
        assert!(!mock.requests().last().unwrap().headers.contains_key(name));
    }
    let mut body = plain;
    body["prompt_cache_key"] = "body".into();
    let home = session_target(&server, None, &body).await;
    assert_eq!(session_target(&server, None, &body).await, home);
    assert_eq!(sessions(), expected + 1);
    // A header comes first.
    session_target(&server, Some(("session-id", "session-id")), &body).await;
    assert_eq!(sessions(), expected + 1);
}

#[tokio::test]
async fn a_session_moves_for_good_when_its_backend_refuses_the_connection() {
    let mock = Mock::start().await;
    let (dead, url) = (dead_url().await, mock.url());
    let server = TestServer::start(|c| {
        c.backends[0].base_url = dead;
        c.backends[1].base_url = url;
    })
    .await;
    let session = Some(("x-session-affinity", "s"));
    let body = chat("model-a", false);
    assert_eq!(session_target(&server, session, &body).await, "a2");
    let snapshot = server.app.live.snapshot();
    let (_, pool) = snapshot.backends().next().unwrap();
    assert!(pool.health.is_down());
    pool.health.set(&Ok(()));
    assert_eq!(session_target(&server, session, &body).await, "a2");
}

fn picture_chat(model: &str) -> Value {
    json!({"model": model, "messages": [{"role": "user", "content": [
        {"type": "image_url", "image_url": {"url": "data:image/png;base64,AAAA"}},
    ]}]})
}

fn sound_chat(model: &str) -> Value {
    json!({"model": model, "messages": [{"role": "user", "content": [
        {"type": "input_audio", "input_audio": {"data": "AAAA", "format": "wav"}},
    ]}]})
}

#[tokio::test]
async fn requests_go_only_to_backends_tagged_for_their_content() {
    let (first, second) = (Mock::start().await, Mock::start().await);
    let server = TestServer::start(|c| {
        c.routing.openrouter_fallback = false;
        c.backends[0].base_url = first.url();
        c.backends[0].input = [Modality::Text].into();
        c.backends[1].base_url = second.url();
        c.backends[2].input = [Modality::Text].into();
    })
    .await;
    for _ in 0..3 {
        let response = server
            .post("/v1/chat/completions", &picture_chat("model-a"))
            .await;
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(response.headers()["x-llama-lb-target"], "a2");
    }
    assert!(first.requests().is_empty());

    // Another model stands in only if it can take the content.
    let response = server
        .post("/v1/chat/completions", &picture_chat("model-b"))
        .await;
    assert_eq!(response.headers()["x-llama-lb-target"], "a2");

    let response = server
        .post("/v1/chat/completions", &sound_chat("model-a"))
        .await;
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    let body: Value = response.json().await.unwrap();
    assert_eq!(
        body["error"]["message"],
        "no backend of \"model-a\" accepts audio input"
    );
}

#[tokio::test]
async fn backends_without_tags_have_those_of_their_model() {
    let (first, second) = (Mock::start().await, Mock::start().await);
    let server = TestServer::start(|c| {
        c.routing.openrouter_fallback = false;
        c.routing.model_fallback = false;
        c.models[0].input = [Modality::Text, Modality::Image, Modality::Audio].into();
        c.backends[0].base_url = first.url();
        c.backends[0].input = [Modality::Text].into();
        c.backends[1].base_url = second.url();
    })
    .await;
    for body in [picture_chat("model-a"), sound_chat("model-a")] {
        for _ in 0..3 {
            let response = server.post("/v1/chat/completions", &body).await;
            assert_eq!(response.status(), StatusCode::OK);
            assert_eq!(response.headers()["x-llama-lb-target"], "a2");
        }
    }
    assert!(first.requests().is_empty());
    let response = server
        .post("/v1/chat/completions", &sound_chat("model-b"))
        .await;
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn lists_the_tags_of_the_backends_and_not_the_defaults_of_the_model() {
    let server = TestServer::start(|c| {
        c.models[0].input = [Modality::Text, Modality::Video].into();
        c.backends[0].input = [Modality::Text].into();
        c.backends[1].input = [Modality::Audio].into();
    })
    .await;
    let body: Value = server.get("/v1/models").await.json().await.unwrap();
    assert_eq!(
        body["data"][0]["input_modalities"],
        json!(["text", "audio"])
    );
}

#[tokio::test]
async fn lists_what_the_backends_of_a_model_take_and_make() {
    let server = TestServer::start(|c| {
        c.backends[1].input = [Modality::Audio].into();
    })
    .await;
    let body: Value = server.get("/v1/models").await.json().await.unwrap();
    let data = &body["data"];
    assert_eq!(
        data[0]["input_modalities"],
        json!(["text", "image", "audio"])
    );
    assert_eq!(data[0]["output_modalities"], json!(["text"]));
    assert_eq!(data[2]["input_modalities"], json!(["text", "image"]));
}

#[tokio::test]
async fn lists_the_formats_that_the_enabled_backends_of_a_model_take() {
    let server = TestServer::start(|c| {
        c.backends[0].api = vec![Api::Responses, Api::OpenAi];
        c.backends[1].api = vec![Api::Anthropic];
        c.backends[2].api = vec![Api::OpenAi];
        let mut disabled = c.backends[2].clone();
        disabled.id = "off".into();
        disabled.api = vec![Api::Responses];
        disabled.enabled = false;
        c.backends.push(disabled);
    })
    .await;
    let body: Value = server.get("/v1/models").await.json().await.unwrap();
    let of = |id: &str| {
        let models = body["data"].as_array().unwrap();
        models.iter().find(|m| m["id"] == id).unwrap()["api"].clone()
    };
    assert_eq!(of("model-a"), json!(["openai", "anthropic", "responses"]));
    // Its responses are made of chats.
    assert_eq!(of("model-b"), json!(["openai", "responses"]));
}

#[tokio::test]
async fn lists_the_reasoning_efforts_of_a_model() {
    let server = TestServer::start(|c| {
        c.models[0].reasoning_efforts = vec!["none".into(), "high".into()];
        c.models[0].default_reasoning_effort = Some("high".into());
    })
    .await;
    let body: Value = server.get("/v1/models").await.json().await.unwrap();
    // The second one is an alias of the first.
    for model in &body["data"].as_array().unwrap()[..2] {
        assert_eq!(model["reasoning_efforts"], json!(["none", "high"]));
        assert_eq!(model["default_reasoning_effort"], "high");
    }
    let other = body["data"][2].as_object().unwrap();
    assert!(!other.contains_key("reasoning_efforts"));
    assert!(!other.contains_key("default_reasoning_effort"));
}

/// The JSON events of a Responses stream.
async fn response_events(response: reqwest::Response) -> Vec<Value> {
    assert_eq!(response.status(), StatusCode::OK);
    let text = response.text().await.unwrap();
    let data = text.lines().filter_map(|line| line.strip_prefix("data: "));
    data.map(|data| serde_json::from_str(data).unwrap())
        .collect()
}

#[tokio::test]
async fn answers_responses_with_a_chat() {
    let mock = Mock::start().await;
    let server = with_backends([&mock; 3]).await;
    let mut body = response_request("model-a", false);
    body["instructions"] = "Be brief.".into();
    let response = server.post("/v1/responses", &body).await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.headers()["x-llama-lb-target"], "a1");
    assert_eq!(response.headers()["x-llama-lb-route"], "primary");
    let answer: Value = response.json().await.unwrap();
    assert_eq!(answer["object"], "response");
    assert_eq!(answer["status"], "completed");
    assert_eq!(answer["instructions"], "Be brief.");
    assert_eq!(answer["output"][0]["content"][0]["text"], "t0 t1 t2 ");

    body["stream"] = true.into();
    let events = response_events(server.post("/v1/responses", &body).await).await;
    assert_eq!(events[0]["type"], "response.created");
    let last = events.last().unwrap();
    assert_eq!(last["type"], "response.completed");
    assert_eq!(
        last["response"]["output"][0]["content"][0]["text"],
        "t0 t1 t2 "
    );
    eventually(|| server.in_flight() == 0).await;

    for (seen, stream) in mock.requests().iter().zip([false, true]) {
        assert_eq!(seen.path, "/v1/chat/completions");
        assert_eq!(seen.body["model"], "model-a");
        assert_eq!(seen.body["stream"], stream);
        assert_eq!(
            seen.body["messages"],
            json!([{"role": "system", "content": "Be brief."}, {"role": "user", "content": "hi"}])
        );
        assert!(seen.body.get("input").is_none());
    }
    let records = server.app.metrics.recent("a1");
    let records = [records, server.app.metrics.recent("a2")].concat();
    assert_eq!(records.len(), 2);
    for record in records {
        assert_eq!(record.api, Api::Responses);
        assert_eq!(
            (record.sample.prompt_tokens, record.sample.completion_tokens),
            (Some(10), Some(3))
        );
        assert_eq!(record.sample.ttft_ms.is_some(), record.stream);
    }
}

#[tokio::test]
async fn stored_responses_and_conversations_work_with_chats() {
    let mock = Mock::start().await;
    let server = with_backends([&mock; 3]).await;
    let conversation = json!({"items": [{"role": "user", "content": "one"}]});
    let conversation = server.post("/v1/conversations", &conversation).await;
    let conversation: Value = conversation.json().await.unwrap();
    for (field, id) in [
        ("previous_response_id", Value::Null),
        ("conversation", conversation["id"].clone()),
    ] {
        let mut body = json!({"model": "model-a", "input": "two", "store": true});
        if !id.is_null() {
            body[field] = id.clone();
        }
        let first: Value = server
            .post("/v1/responses", &body)
            .await
            .json()
            .await
            .unwrap();
        assert_eq!(first["status"], "completed", "{first}");
        assert_eq!(first["store"], true);
        let mut body = json!({"input": "three", "store": true, "stream": true});
        body[field] = if id.is_null() {
            first["id"].clone()
        } else {
            id.clone()
        };
        let events = response_events(server.post("/v1/responses", &body).await).await;
        let last = &events.last().unwrap()["response"];
        assert_eq!(last["status"], "completed", "{last}");
        assert_eq!(events[0]["response"]["id"], last["id"]);
        let path = format!("/v1/responses/{}", last["id"].as_str().unwrap());
        let stored: Value = server.get(&path).await.json().await.unwrap();
        assert_eq!(stored["output"], last["output"]);

        let seen = mock.requests().pop().unwrap();
        assert_eq!(seen.path, "/v1/chat/completions");
        let mut expected = vec![
            json!({"role": "user", "content": "two"}),
            json!({"role": "assistant", "content": "t0 t1 t2 "}),
            json!({"role": "user", "content": "three"}),
        ];
        if !id.is_null() {
            expected.insert(0, json!({"role": "user", "content": "one"}));
        }
        assert_eq!(seen.body["messages"], json!(expected));
    }
}

#[tokio::test]
async fn background_responses_work_with_chats() {
    let mock = Mock::start().await;
    let server = with_backends([&mock; 3]).await;
    let body = json!({"model": "model-a", "input": "hi", "background": true, "store": true});
    let queued: Value = server
        .post("/v1/responses", &body)
        .await
        .json()
        .await
        .unwrap();
    assert_eq!(queued["status"], "queued");
    eventually(|| server.in_flight() == 0 && !mock.requests().is_empty()).await;
    let path = format!("/v1/responses/{}", queued["id"].as_str().unwrap());
    let done: Value = server.get(&path).await.json().await.unwrap();
    assert_eq!(done["status"], "completed", "{done}");
    assert_eq!(done["output"][0]["content"][0]["text"], "t0 t1 t2 ");
}

#[tokio::test]
async fn a_retry_sends_each_backend_its_own_format() {
    let (native, chats) = (Mock::start().await, Mock::start().await);
    native.status(503);
    let server = TestServer::start(|c| {
        c.backends[0].base_url = native.url();
        c.backends[0].api.push(Api::Responses);
        c.backends[1].base_url = chats.url();
    })
    .await;
    let body = json!({"model": "model-a", "input": "hi", "reasoning": {"effort": "low"}});
    let response = server.post("/v1/responses", &body).await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.headers()["x-llama-lb-target"], "a2");
    let answer: Value = response.json().await.unwrap();
    assert_eq!(answer["reasoning"]["effort"], "low");
    let seen = native.requests().remove(0);
    assert_eq!(
        (seen.path.as_str(), &seen.body["input"]),
        ("/v1/responses", &json!("hi"))
    );
    let seen = chats.requests().remove(0);
    assert_eq!(seen.path, "/v1/chat/completions");
    assert_eq!(seen.body["reasoning_effort"], "low");
}

#[tokio::test]
async fn openrouter_gets_the_original_request_after_a_chat_failed() {
    let (local, cloud) = (Mock::start().await, Mock::start().await);
    local.status(503);
    let (local_url, cloud_url) = (local.url(), cloud.url());
    let server = TestServer::start(|c| {
        for backend in &mut c.backends {
            local_url.clone_into(&mut backend.base_url);
        }
        c.openrouter.base_url = format!("{cloud_url}/v1");
    })
    .await;
    let response = server
        .post("/v1/responses", &response_request("model-a", false))
        .await;
    assert_eq!(response.headers()["x-llama-lb-route"], "openrouter");
    assert_eq!(local.requests()[0].path, "/v1/chat/completions");
    let seen = cloud.requests().remove(0);
    assert_eq!(
        (seen.path.as_str(), &seen.body["input"]),
        ("/v1/responses", &json!("hi"))
    );
}

#[tokio::test]
async fn what_a_chat_cannot_do_needs_another_target() {
    let (chats, other) = (Mock::start().await, Mock::start().await);
    let mut body = response_request("model-a", false);
    body["tools"] = json!([{"type": "file_search", "vector_store_ids": []}]);

    let chats_url = chats.url();
    let server = TestServer::start(|c| {
        c.routing.openrouter_fallback = false;
        for backend in &mut c.backends {
            backend.base_url.clone_from(&chats_url);
        }
    })
    .await;
    for background in [false, true] {
        let mut body = body.clone();
        body["background"] = background.into();
        body["store"] = background.into();
        let response = server.post("/v1/responses", &body).await;
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        let error: Value = response.json().await.unwrap();
        let message = error["error"]["message"].as_str().unwrap();
        assert!(message.contains("tools[0]"), "{message}");
    }

    let other_url = other.url();
    let server = TestServer::start(|c| {
        c.backends[0].base_url.clone_from(&chats_url);
        c.backends[1].base_url.clone_from(&other_url);
        c.backends[1].api.push(Api::Responses);
    })
    .await;
    let response = server.post("/v1/responses", &body).await;
    assert_eq!(response.headers()["x-llama-lb-target"], "a2");
    assert!(chats.requests().is_empty());

    // An engine that is down is not the client's mistake.
    let dead = dead_url().await;
    let server = TestServer::start(|c| {
        c.routing.openrouter_fallback = false;
        c.backends[1].base_url = dead;
        c.backends[1].api.push(Api::Responses);
    })
    .await;
    let response = server.post("/v1/responses", &body).await;
    assert_eq!(response.status(), StatusCode::BAD_GATEWAY);
}

#[tokio::test]
async fn operations_need_a_backend_with_the_responses_api() {
    let mock = Mock::start().await;
    let server = with_backends([&mock; 3]).await;
    for path in ["/v1/responses/input_tokens", "/v1/responses/compact"] {
        let body = json!({"model": "model-a", "input": "hi"});
        let response = server.post(path, &body).await;
        assert_eq!(response.status(), StatusCode::BAD_REQUEST, "{path}");
    }
    assert!(mock.requests().is_empty());
}

#[tokio::test]
async fn an_answer_that_is_no_chat_is_tried_elsewhere() {
    let path = "/v1/chat/completions";
    let odd = RawUpstream::start_at(path, "application/json", vec![b"{}".to_vec()]).await;
    let mock = Mock::start().await;
    let server = TestServer::start(|c| {
        c.backends[0].base_url.clone_from(&odd.url);
        c.backends[1].base_url = mock.url();
    })
    .await;
    let response = server
        .post("/v1/responses", &response_request("model-a", false))
        .await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.headers()["x-llama-lb-target"], "a2");
}

#[tokio::test]
async fn a_translated_stream_can_break_or_lose_its_client() {
    let mock = Mock::start().await;
    let server = with_backends([&mock; 3]).await;
    mock.break_off(true);
    let mut body = json!({"model": "model-a", "input": "hi", "stream": true, "store": true});
    let response = server.post("/v1/responses", &body).await;
    assert!(response.text().await.is_err());
    eventually(|| server.in_flight() == 0).await;

    mock.break_off(false);
    mock.hold(true);
    body["store"] = false.into();
    let mut response = server.post("/v1/responses", &body).await;
    assert!(response.chunk().await.unwrap().is_some());
    assert_eq!(server.in_flight(), 1);
    drop(response);
    eventually(|| server.in_flight() == 0).await;
}

#[tokio::test]
async fn an_error_of_a_chat_reaches_the_client() {
    let mock = Mock::start().await;
    let server = with_backends([&mock; 3]).await;
    mock.status(400);
    let response = server
        .post("/v1/responses", &response_request("model-a", true))
        .await;
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    assert_eq!(response.text().await.unwrap(), "mock error");
}

#[tokio::test]
async fn a_translated_request_finds_an_effort_too() {
    let mock = Mock::start().await;
    mock.efforts(&["high"]);
    let server = with_backends([&mock; 3]).await;
    let body = json!({"model": "model-a", "input": "hi", "reasoning": {"effort": "medium"}});
    let response = server.post("/v1/responses", &body).await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.headers()["x-llama-lb-effort"], "high");
}

/// llama-lb with the engine as the only backend, whose key may search the web.
async fn with_search(
    engine: &Searcher,
    web: &SearXng,
    edit: impl FnOnce(&mut Config),
) -> TestServer {
    let (engine, web) = (engine.url(), web.url());
    TestServer::start(|c| {
        c.routing.openrouter_fallback = false;
        c.routing.model_fallback = false;
        c.backends.truncate(1);
        c.backends[0].base_url = engine;
        c.web_search.url = Some(web);
        c.api_keys[0].web_search = true;
        edit(c);
    })
    .await
}

fn weather(more: &Value) -> Value {
    let mut body = json!({"model": "model-a", "input": "How is it in Paris?", "tools": [{"type": "web_search"}]});
    let more = more.as_object().unwrap().clone();
    body.as_object_mut().unwrap().extend(more);
    body
}

/// The kinds of the items, after a check that the answer has a citation.
fn kinds_of_items(response: &Value) -> Vec<&str> {
    let output = response["output"].as_array().unwrap();
    let annotations = &output.last().unwrap()["content"][0]["annotations"];
    assert_eq!(
        annotations[0]["url"], "https://weather.example/paris",
        "{response}"
    );
    let kinds = output.iter().map(|item| item["type"].as_str().unwrap());
    kinds.collect()
}

#[tokio::test]
async fn searches_the_web_for_a_response() {
    let (engine, web) = (Searcher::start().await, SearXng::start().await);
    let server = with_search(&engine, &web, |_| {}).await;
    let body = weather(&json!({"store": false}));
    let response = server.post("/v1/responses", &body).await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.headers()["x-llama-lb-target"], "a1");
    let whole: Value = response.json().await.unwrap();
    assert_eq!(kinds_of_items(&whole), ["web_search_call", "message"]);
    assert_eq!(whole["usage"]["input_tokens"], 20);

    let body = weather(&json!({"store": false, "stream": true}));
    let events = response_events(server.post("/v1/responses", &body).await).await;
    let last = events.last().unwrap();
    assert_eq!(last["type"], "response.completed");
    assert_eq!(
        kinds_of_items(&last["response"]),
        ["web_search_call", "message"]
    );
    eventually(|| server.in_flight() == 0).await;

    let requests = engine.requests();
    assert_eq!(requests.len(), 4);
    for (path, body) in &requests {
        assert_eq!(*path, "/v1/chat/completions");
        assert_eq!(body["model"], "model-a");
    }
    let result = requests[3].1["messages"]
        .as_array()
        .unwrap()
        .last()
        .unwrap();
    assert!(result["content"].as_str().unwrap().contains("17 degrees"));

    // The search engine learns nothing but the query.
    let searches = web.searches();
    assert_eq!(searches.len(), 2);
    for (query, headers) in searches {
        assert_eq!(query.len(), 2);
        assert_eq!(
            (&*query["q"], &*query["format"]),
            ("weather in Paris", "json")
        );
        let names: Vec<_> = headers.keys().map(header::HeaderName::as_str).collect();
        assert_eq!(names, ["accept", "host"]);
    }
    let record = server.app.metrics.recent("a1").pop().unwrap();
    assert_eq!(
        (record.sample.prompt_tokens, record.sample.completion_tokens),
        (Some(20), Some(6))
    );
}

#[tokio::test]
async fn the_next_request_knows_what_was_found() {
    let (engine, web) = (Searcher::start().await, SearXng::start().await);
    // Its own Responses API knows no searches either.
    for has_responses in [false, true] {
        let server = with_search(&engine, &web, |c| {
            if has_responses {
                c.backends[0].api.push(Api::Responses);
            }
        })
        .await;
        for store in [true, false] {
            let body = weather(&json!({"store": store}));
            let first = server.post("/v1/responses", &body).await;
            let first: Value = first.json().await.unwrap();
            // Without the tool, there is still the history.
            let mut body = json!({"model": "model-a", "input": "And tomorrow?", "store": store});
            if store {
                body["previous_response_id"] = first["id"].clone();
            } else {
                let mut input = first["output"].as_array().unwrap().clone();
                input.push(json!({"role": "user", "content": "And tomorrow?"}));
                body["input"] = input.into();
            }
            let response = server.post("/v1/responses", &body).await;
            assert_eq!(response.status(), StatusCode::OK);
            let second: Value = response.json().await.unwrap();
            assert_eq!(kinds_of_items(&second), ["message"]);
            let (path, body) = engine.requests().pop().unwrap();
            assert_eq!(path, "/v1/chat/completions");
            let messages = body["messages"].as_array().unwrap();
            let result = messages.iter().find(|m| m["role"] == "tool").unwrap();
            assert!(result["content"].as_str().unwrap().contains("17 degrees"));
            assert_eq!(messages.last().unwrap()["content"], "And tomorrow?");
        }
    }
}

#[tokio::test]
async fn searches_only_if_it_is_set_up_and_allowed() {
    let (engine, web) = (Searcher::start().await, SearXng::start().await);
    for (is_set_up, expected) in [(false, "search engine"), (true, "API key")] {
        let forbid = |c: &mut Config| {
            c.api_keys[0].web_search = !is_set_up;
            if !is_set_up {
                c.web_search.url = None;
            }
        };
        let server = with_search(&engine, &web, forbid).await;
        let response = server.post("/v1/responses", &weather(&json!({}))).await;
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        let error: Value = response.json().await.unwrap();
        let message = error["error"]["message"].as_str().unwrap();
        assert!(message.contains(expected), "{message}");
        assert_eq!(engine.requests().len(), 0);
    }
    // An engine with a Responses API may have a search of its own.
    let server = with_search(&engine, &web, |c| {
        c.api_keys[0].web_search = false;
        c.backends[0].api.push(Api::Responses);
    })
    .await;
    let body = weather(&json!({"store": false}));
    let response = server.post("/v1/responses", &body).await;
    assert_eq!(response.status(), StatusCode::OK);
    let (path, body) = engine.requests().pop().unwrap();
    assert_eq!(path, "/v1/responses");
    assert_eq!(body["tools"], json!([{"type": "web_search"}]));
    assert_eq!(web.searches().len(), 0);
}

#[tokio::test]
async fn a_failed_search_does_not_fail_the_response() {
    let (engine, web) = (Searcher::start().await, SearXng::start().await);
    let server = with_search(&engine, &web, |c| c.web_search.timeout_secs = 1).await;
    for is_silent in [false, true] {
        web.status(StatusCode::FORBIDDEN);
        web.hold(is_silent);
        let response = server.post("/v1/responses", &weather(&json!({}))).await;
        let response: Value = response.json().await.unwrap();
        assert_eq!(response["status"], "completed");
        assert_eq!(response["output"][0]["status"], "failed");
        assert_eq!(response["output"][1]["type"], "message");
    }
}

#[tokio::test]
async fn a_search_keeps_its_slot_until_it_is_over() {
    let (engine, web) = (Searcher::start().await, SearXng::start().await);
    let server = with_search(&engine, &web, |_| {}).await;
    web.hold(true);
    let body = weather(&json!({"stream": true}));
    let mut response = server.post("/v1/responses", &body).await;
    assert!(response.chunk().await.unwrap().is_some());
    eventually(|| web.searches().len() == 1).await;
    assert_eq!(server.in_flight(), 1);
    // The client leaves.
    drop(response);
    eventually(|| server.in_flight() == 0).await;

    let body = weather(&json!({"background": true, "store": true}));
    let post = async |path: &str, body: &Value| -> Value {
        server.post(path, body).await.json().await.unwrap()
    };
    let queued = post("/v1/responses", &body).await;
    let path = format!("/v1/responses/{}", queued["id"].as_str().unwrap());
    eventually(|| web.searches().len() == 2).await;
    let cancelled = post(&format!("{path}/cancel"), &json!({})).await;
    assert_eq!(cancelled["status"], "cancelled");
    eventually(|| server.in_flight() == 0).await;
    assert_eq!(engine.requests().len(), 2);

    web.hold(false);
    let queued = post("/v1/responses", &body).await;
    let path = format!("/v1/responses/{}", queued["id"].as_str().unwrap());
    eventually(|| engine.requests().len() == 4 && server.in_flight() == 0).await;
    let done: Value = server.get(&path).await.json().await.unwrap();
    assert_eq!(kinds_of_items(&done), ["web_search_call", "message"]);
}

/// The beginning of a PNG, in base64, and its length.
fn png(length: usize) -> String {
    let mut data = b"\x89PNG\r\n\x1a\n".to_vec();
    data.resize(length, b'x');
    STANDARD.encode(data)
}

/// llama-lb with the engine as the only text backend, and a painter for pictures.
async fn with_painter(
    engine: &Searcher,
    painter: &Mock,
    edit: impl FnOnce(&mut Config),
) -> TestServer {
    let (engine, painter) = (engine.url(), painter.url());
    TestServer::start(|c| {
        c.routing.openrouter_fallback = false;
        c.routing.model_fallback = false;
        c.backends.remove(1);
        c.backends[0].base_url = engine;
        c.backends[1].base_url = painter;
        c.backends[1].api = vec![Api::Images];
        edit(c);
    })
    .await
}

fn painting(more: &Value) -> Value {
    let mut body =
        json!({"model": "model-a", "input": "Paint one.", "tools": [{"type": "image_generation"}]});
    let more = more.as_object().unwrap().clone();
    body.as_object_mut().unwrap().extend(more);
    body
}

#[tokio::test]
async fn makes_a_picture_for_a_response_and_changes_it() {
    let (engine, painter) = (Searcher::start().await, Mock::start().await);
    // Large ones have to get through the stream and the storage.
    let picture = png(2 << 20);
    painter.picture(picture.clone());
    // Its own Responses API does not know the tool either.
    let server = with_painter(&engine, &painter, |c| {
        c.backends[0].api.push(Api::Responses);
        c.api_keys[0].max_slots = Some(2);
    })
    .await;
    for (store, stream) in [(true, true), (true, false), (false, true), (false, false)] {
        let answer = async |body: Value| -> Value {
            let response = server.post("/v1/responses", &body).await;
            assert_eq!(response.status(), StatusCode::OK);
            let mut response: Value = if stream {
                response_events(response).await.pop().unwrap()["response"].take()
            } else {
                response.json().await.unwrap()
            };
            assert_eq!(response["status"], "completed");
            assert_eq!(response["output"][0]["result"], *picture);
            assert_eq!(response["output"][0]["output_format"], "png");
            assert_eq!(response["output"][1]["type"], "message");
            response.take()
        };
        let mut body = painting(&json!({"store": store, "stream": stream}));
        let first = answer(body.clone()).await;
        let made = painter.requests().pop().unwrap();
        assert_eq!(made.path, "/v1/images/generations");
        assert_eq!(
            made.body,
            json!({"output_format": "jpeg", "prompt": "a lighthouse", "n": 1, "model": "model-b"})
        );

        if store {
            body["previous_response_id"] = first["id"].clone();
            body["input"] = "Change image_1.".into();
        } else {
            let mut input = first["output"].as_array().unwrap().clone();
            input.push(json!({"role": "user", "content": "Change image_1."}));
            body["input"] = input.into();
        }
        let second = answer(body).await;
        assert_eq!(second["output"][0]["action"], "edit");
        let edited = painter.requests().pop().unwrap();
        assert_eq!(edited.path, "/v1/images/edits");
        let parts = edited.body.as_array().unwrap();
        let part = |name: &str| parts.iter().find(|part| part["name"] == name).unwrap();
        assert_eq!(part("image")["type"], "image/png");
        assert_eq!(part("image")["data"].as_array().unwrap().len(), 2 << 20);
        assert_eq!(part("prompt")["data"], json!(b"at night"));
        if store {
            let path = format!("/v1/responses/{}", second["id"].as_str().unwrap());
            let stored: Value = server.get(&path).await.json().await.unwrap();
            assert_eq!(stored["output"], second["output"]);
        }
    }
    eventually(|| server.in_flight() == 0).await;
    for (path, body) in engine.requests() {
        assert_eq!(path, "/v1/chat/completions");
        assert!(body.to_string().len() < 10_000);
    }
    // Each picture has an entry of its own in the log.
    let logged = |id: &str| server.app.metrics.recent(id).len();
    assert_eq!((logged("a1"), logged("b1")), (8, 8));
}

#[tokio::test]
async fn makes_pictures_only_if_it_can() {
    let (engine, painter) = (Searcher::start().await, Mock::start().await);
    let no_scope = |c: &mut Config| c.api_keys[0].scopes = vec![Scope::Responses];
    for expected in ["scope `images`", "no model for this", "dall-e-9"] {
        let mut body = painting(&json!({"store": false}));
        let server = with_painter(&engine, &painter, |c| match expected {
            "scope `images`" => no_scope(c),
            "no model for this" => c.backends[1].enabled = false,
            name => body["tools"][0]["model"] = name.into(),
        })
        .await;
        let response = server.post("/v1/responses", &body).await;
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        let error: Value = response.json().await.unwrap();
        let message = error["error"]["message"].as_str().unwrap();
        assert!(message.contains(expected), "{message}");
        assert_eq!(engine.requests().len(), 0);
    }
    // An engine with a Responses API may make pictures of its own.
    let server = with_painter(&engine, &painter, |c| {
        no_scope(c);
        c.backends[0].api.push(Api::Responses);
    })
    .await;
    let body = painting(&json!({"store": false}));
    let response = server.post("/v1/responses", &body).await;
    assert_eq!(response.status(), StatusCode::OK);
    let (path, body) = engine.requests().pop().unwrap();
    assert_eq!(path, "/v1/responses");
    assert_eq!(body["tools"], json!([{"type": "image_generation"}]));
    assert_eq!(painter.requests().len(), 0);
}

#[tokio::test]
async fn a_failed_picture_does_not_fail_the_response() {
    let (engine, painter) = (Searcher::start().await, Mock::start().await);
    painter.status(400);
    for (max_slots, expected) in [(1, "only use one slot"), (2, "mock error")] {
        let server = with_painter(&engine, &painter, |c| {
            c.api_keys[0].max_slots = Some(max_slots);
        })
        .await;
        let response = server.post("/v1/responses", &painting(&json!({}))).await;
        let response: Value = response.json().await.unwrap();
        assert_eq!(response["status"], "completed");
        assert_eq!(response["output"][0]["status"], "failed");
        let message = response["output"][0]["error"]["message"].as_str().unwrap();
        assert!(message.contains(expected), "{message}");
        assert_eq!(response["output"][1]["type"], "message");
    }
}

#[tokio::test]
async fn a_picture_is_given_up_with_its_response() {
    let (engine, painter) = (Searcher::start().await, Mock::start().await);
    let server = with_painter(&engine, &painter, |_| {}).await;
    painter.hold(true);
    let body = painting(&json!({"stream": true}));
    let mut response = server.post("/v1/responses", &body).await;
    assert!(response.chunk().await.unwrap().is_some());
    eventually(|| painter.requests().len() == 1).await;
    // That of the text model is kept.
    assert_eq!(server.in_flight(), 2);
    drop(response);
    eventually(|| server.in_flight() == 0).await;

    let body = painting(&json!({"background": true, "store": true}));
    let queued = server.post("/v1/responses", &body).await;
    let queued: Value = queued.json().await.unwrap();
    eventually(|| painter.requests().len() == 2).await;
    let path = format!("/v1/responses/{}/cancel", queued["id"].as_str().unwrap());
    let cancelled = server.post(&path, &json!({})).await;
    let cancelled: Value = cancelled.json().await.unwrap();
    assert_eq!(cancelled["status"], "cancelled");
    eventually(|| server.in_flight() == 0).await;
    assert_eq!(engine.requests().len(), 2);
}

/// llama-lb with the engine as the only text backend, and an MCP server named `wiki`.
async fn with_wiki(
    engine: &Searcher,
    mcp: &McpStandIn,
    edit: impl FnOnce(&mut Config),
) -> TestServer {
    let (engine, wiki) = (engine.url(), mcp.server());
    TestServer::start(|c| {
        c.routing.openrouter_fallback = false;
        c.routing.model_fallback = false;
        c.backends.truncate(1);
        c.backends[0].base_url = engine;
        c.mcp_servers = vec![wiki];
        c.api_keys[0].mcp_servers = vec!["wiki".to_owned()];
        edit(c);
    })
    .await
}

fn asking(input: &str, tool: &Value, more: &Value) -> Value {
    let mut wiki = json!({"type": "mcp", "server_label": "wiki"});
    let object = |value: &Value| value.as_object().unwrap().clone();
    wiki.as_object_mut().unwrap().extend(object(tool));
    let mut body = json!({"model": "model-a", "input": input, "tools": [wiki]});
    body.as_object_mut().unwrap().extend(object(more));
    body
}

fn types(response: &Value) -> Vec<&str> {
    let output = response["output"].as_array().unwrap().iter();
    output.map(|item| item["type"].as_str().unwrap()).collect()
}

async fn response_to(server: &TestServer, body: &Value) -> Value {
    let response = server.post("/v1/responses", body).await;
    assert_eq!(response.status(), StatusCode::OK);
    if body["stream"] == true {
        response_events(response).await.pop().unwrap()["response"].take()
    } else {
        response.json().await.unwrap()
    }
}

#[tokio::test]
async fn calls_a_tool_after_the_user_has_approved_it() {
    let (engine, mcp) = (Searcher::start().await, McpStandIn::start().await);
    // Its own Responses API knows nothing about it.
    let server = with_wiki(&engine, &mcp, |c| c.backends[0].api.push(Api::Responses)).await;
    for (round, (store, stream)) in [(true, true), (true, false), (false, true), (false, false)]
        .into_iter()
        .enumerate()
    {
        let more = json!({"store": store, "stream": stream});
        let mut body = asking("Use write_page.", &json!({}), &more);
        let first = response_to(&server, &body).await;
        assert_eq!(types(&first), ["mcp_list_tools", "mcp_approval_request"]);
        assert_eq!(mcp.calls().len(), round);
        let listed = mcp.headers().len();

        // As clients send it, without the `request_id` of the schema.
        let id = &first["output"][1]["id"];
        let approval =
            json!({"type": "mcp_approval_response", "approval_request_id": id, "approve": true});
        if store {
            body["previous_response_id"] = first["id"].clone();
            body["input"] = json!([approval]);
        } else {
            let mut input = vec![json!({"role": "user", "content": "Use write_page."})];
            input.extend(first["output"].as_array().unwrap().iter().cloned());
            input.push(approval);
            body["input"] = input.into();
        }
        let mut second = response_to(&server, &body).await;
        assert_eq!(second["status"], "completed", "{second}");
        assert_eq!(types(&second), ["mcp_call", "message"]);
        assert_eq!(second["output"][0]["output"], "Saved.");
        assert_eq!(second["output"][0]["approval_request_id"], *id);
        assert_eq!(mcp.calls().len(), round + 1);
        // Only connecting and the call, but not another list.
        assert!(mcp.headers().len() - listed <= 5);

        // The approval counts once.
        if store {
            let path = format!("/v1/responses/{}", second["id"].as_str().unwrap());
            let stored: Value = server.get(&path).await.json().await.unwrap();
            assert_eq!(stored["output"], second["output"]);
            body["previous_response_id"] = second["id"].clone();
            body["input"] = "Thanks.".into();
        } else {
            let input = body["input"].as_array_mut().unwrap();
            input.append(second["output"].as_array_mut().unwrap());
            input.push(json!({"role": "user", "content": "Thanks."}));
        }
        let third = response_to(&server, &body).await;
        assert_eq!(types(&third), ["message"]);
        assert_eq!(mcp.calls().len(), round + 1);
    }
    for (path, _) in engine.requests() {
        assert_eq!(path, "/v1/chat/completions");
    }
    eventually(|| server.in_flight() == 0).await;
}

#[tokio::test]
async fn finds_mcp_servers_by_their_address_or_label() {
    let (engine, mcp) = (Searcher::start().await, McpStandIn::start().await);
    let server = with_wiki(&engine, &mcp, |c| {
        c.mcp_servers[0].allowed_tools = vec!["read_page".to_owned()];
    })
    .await;
    let url = mcp.server().url;
    for (tool, has_call) in [
        (json!({}), true),
        (json!({"server_label": "docs", "server_url": url}), true),
        (json!({"server_label": "docs"}), false),
        (json!({"server_url": format!("{url}/")}), false),
        (json!({"server_url": "http://10.0.0.5/mcp"}), false),
        (json!({"connector_id": "connector_gmail"}), false),
        (json!({"headers": {"Host": "elsewhere"}}), false),
    ] {
        let mut tool = tool;
        tool["require_approval"] = "never".into();
        let body = asking("Use read_page.", &tool, &json!({}));
        if has_call {
            let response = response_to(&server, &body).await;
            assert_eq!(types(&response), ["mcp_list_tools", "mcp_call", "message"]);
            let listed = response["output"][0]["tools"].as_array().unwrap();
            assert_eq!(listed.len(), 1);
            assert_eq!(listed[0]["annotations"]["readOnlyHint"], true);
            assert_eq!(response["output"][1]["output"], "The page Rust.");
        } else {
            let before = (mcp.headers().len(), engine.requests().len());
            let response = server.post("/v1/responses", &body).await;
            assert_eq!(response.status(), StatusCode::BAD_REQUEST, "{body}");
            assert_eq!((mcp.headers().len(), engine.requests().len()), before);
        }
    }

    // A client can make up a list, but not get around the config.
    let made_up = json!({
        "id": "mcpl_1", "type": "mcp_list_tools", "server_label": "wiki",
        "tools": [{"name": "write_page", "input_schema": {}}],
    });
    let mut body = asking("", &json!({"require_approval": "never"}), &json!({}));
    body["input"] = json!([made_up, {"role": "user", "content": "Use write_page."}]);
    let response = response_to(&server, &body).await;
    assert_eq!(response["output"][0]["status"], "failed");
    assert!(!mcp.calls().iter().any(|(tool, _)| tool == "write_page"));
}

#[tokio::test]
async fn calls_tools_only_with_permission() {
    let (engine, mcp) = (Searcher::start().await, McpStandIn::start().await);
    let forbid = |c: &mut Config| c.api_keys[0].mcp_servers = Vec::new();
    let disable = |c: &mut Config| c.mcp_servers[0].enabled = false;
    let remove = |c: &mut Config| c.mcp_servers = Vec::new();
    let body = asking("Use read_page.", &json!({}), &json!({"store": false}));
    let edits: [fn(&mut Config); 3] = [forbid, disable, remove];
    let mut messages = Vec::new();
    for edit in edits {
        let server = with_wiki(&engine, &mcp, edit).await;
        let response = server.post("/v1/responses", &body).await;
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        let error: Value = response.json().await.unwrap();
        messages.push(error["error"]["message"].as_str().unwrap().to_owned());

        // An engine with a Responses API may know the server itself.
        let server = with_wiki(&engine, &mcp, |c| {
            edit(c);
            c.backends[0].api.push(Api::Responses);
        })
        .await;
        response_to(&server, &body).await;
        let (path, asked) = engine.requests().pop().unwrap();
        assert_eq!((path, &asked["tools"]), ("/v1/responses", &body["tools"]));
    }
    // They do not tell whether there is such a server.
    assert!(messages[0].contains("wiki"), "{messages:?}");
    assert!(messages.iter().all(|message| *message == messages[0]));
    assert_eq!(mcp.headers().len(), 0);
}

#[tokio::test]
async fn a_server_that_cannot_list_its_tools_fails_the_request() {
    let (engine, mcp) = (Searcher::start().await, McpStandIn::start().await);
    let server = with_wiki(&engine, &mcp, |_| {}).await;
    mcp.status(StatusCode::INTERNAL_SERVER_ERROR);
    let body = asking("Use read_page.", &json!({}), &json!({}));
    let response = server.post("/v1/responses", &body).await;
    assert_eq!(response.status(), StatusCode::BAD_GATEWAY);
    let error: Value = response.json().await.unwrap();
    let message = error["error"]["message"].as_str().unwrap();
    assert!(
        message.contains("\"wiki\"") && !message.contains("127.0.0.1"),
        "{message}"
    );
    assert_eq!(engine.requests().len(), 0);
    eventually(|| server.in_flight() == 0).await;
}

#[tokio::test]
async fn credentials_for_mcp_servers_are_used_but_not_kept() {
    let (engine, mcp) = (Searcher::start().await, McpStandIn::start().await);
    let tool = json!({
        "require_approval": "never", "authorization": "secret-token-of-bob",
        "headers": {"X-Account": "secret-account-of-bob"},
    });
    for is_native in [false, true] {
        let server = with_wiki(&engine, &mcp, |c| {
            if is_native {
                c.backends[0].api.push(Api::Responses);
                c.api_keys[0].mcp_servers = Vec::new();
            }
        })
        .await;
        for more in [
            json!({"store": true}),
            json!({"store": true, "stream": !is_native}),
            json!({"store": true, "background": true}),
        ] {
            let body = asking("Use read_page.", &tool, &more);
            let mut response = response_to(&server, &body).await;
            let path = format!("/v1/responses/{}", response["id"].as_str().unwrap());
            while ["queued", "in_progress"].contains(&response["status"].as_str().unwrap()) {
                tokio::time::sleep(Duration::from_millis(10)).await;
                response = server.get(&path).await.json().await.unwrap();
            }
            assert_eq!(response["status"], "completed", "{response}");
            assert!(!response.to_string().contains("-of-bob"));
        }
        let stored = String::from_utf8_lossy(&server.stored()).into_owned();
        assert!(stored.contains("Use read_page.") && !stored.contains("-of-bob"));
    }
    assert_eq!(mcp.calls().len(), 3);
    for headers in mcp.headers() {
        assert_eq!(headers["authorization"], "Bearer secret-token-of-bob");
        assert_eq!(headers["x-account"], "secret-account-of-bob");
    }
}

#[tokio::test]
async fn a_tool_is_not_called_again_by_another_backend() {
    let (engine, mcp) = (Searcher::start().await, McpStandIn::start().await);
    let url = engine.url();
    // The second answer breaks off, for all backends.
    let server = with_wiki(&engine, &mcp, |c| {
        c.routing.openrouter_fallback = true;
        c.routing.max_attempts = 3;
        let mut other = c.backends[0].clone();
        "a2".clone_into(&mut other.id);
        other.base_url = url;
        c.backends.push(other);
    })
    .await;
    engine.break_after(1);
    let tool = json!({"require_approval": "never"});
    let body = asking("Use write_page.", &tool, &json!({"stream": false}));
    let response = server.post("/v1/responses", &body).await;
    assert_eq!(response.status(), StatusCode::BAD_GATEWAY);
    assert_eq!(mcp.calls().len(), 1);
    assert_eq!(engine.requests().len(), 2);

    // An approved call is not repeated either, but another backend can get its result.
    engine.break_after(0);
    let request = json!({"id": "r1", "type": "mcp_approval_request", "server_label": "wiki", "name": "write_page", "arguments": "{\"title\": \"A\"}"});
    let approval =
        json!({"type": "mcp_approval_response", "approval_request_id": "r1", "approve": true});
    let mut body = asking("", &json!({}), &json!({"stream": false}));
    body["input"] = json!([{"role": "user", "content": "Use write_page."}, request, approval]);
    let response = server.post("/v1/responses", &body).await;
    assert_eq!(response.status(), StatusCode::BAD_GATEWAY);
    assert_eq!(mcp.calls().len(), 2);
    let requests = engine.requests();
    assert_eq!(requests.len(), 4);
    for (_, body) in &requests[2..] {
        assert!(body["messages"].to_string().contains("Saved."));
    }
}

#[tokio::test]
async fn a_call_ends_when_the_client_leaves() {
    let (engine, mcp) = (Searcher::start().await, McpStandIn::start().await);
    let server = with_wiki(&engine, &mcp, |_| {}).await;
    let tool = json!({"require_approval": "never"});
    let body = asking("Use wait.", &tool, &json!({"stream": true}));
    let mut response = server.post("/v1/responses", &body).await;
    assert!(response.chunk().await.unwrap().is_some());
    eventually(|| mcp.calls().len() == 1).await;
    assert_eq!(server.in_flight(), 1);
    drop(response);
    eventually(|| server.in_flight() == 0).await;
    assert_eq!(engine.requests().len(), 1);
}

#[tokio::test]
async fn uses_the_computer_of_the_client() {
    let (engine, blind) = (Searcher::start().await, Searcher::start().await);
    let (url, blind_url) = (engine.url(), blind.url());
    let server = TestServer::start(|c| {
        c.routing.openrouter_fallback = false;
        c.routing.model_fallback = false;
        c.backends.truncate(2);
        c.backends[0].base_url = url;
        // Its own Responses API knows nothing about it.
        c.backends[0].api.push(Api::Responses);
        c.backends[0].input = [Modality::Text, Modality::Image].into();
        // It has more free slots, but cannot see.
        c.backends[1].base_url = blind_url;
        c.backends[1].input = [Modality::Text].into();
        c.backends[1].slots = 100;
    })
    .await;
    let tools = [
        json!({"type": "computer"}),
        json!({
            "type": "computer_use_preview", "environment": "linux",
            "display_width": 1000, "display_height": 600,
        }),
    ];
    for (tool, store, stream) in [
        (0, true, true),
        (0, false, false),
        (1, true, false),
        (1, false, true),
    ] {
        let mut body = json!({
            "model": "model-a", "input": [{"role": "user", "content": "Pay."}],
            "tools": [tools[tool]], "store": store, "stream": stream,
        });
        let click = json!({"type": "click", "x": 750, "y": 300, "button": "left"});
        for expected in [json!({"type": "screenshot"}), click] {
            let mut response = response_to(&server, &body).await;
            assert_eq!(response["status"], "completed", "{response}");
            let call = response["output"][0].take();
            assert_eq!(call["type"], "computer_call");
            if tool == 0 {
                assert_eq!(call["actions"], json!([expected]));
            } else {
                assert_eq!(call["action"], expected);
            }
            let output = json!({
                "type": "computer_call_output", "call_id": call["call_id"],
                "output": {"type": "computer_screenshot", "image_url": screenshot(1000, 600)},
            });
            if store {
                body["previous_response_id"] = response["id"].clone();
                body["input"] = json!([output]);
            } else {
                let input = body["input"].as_array_mut().unwrap();
                input.extend([call, output]);
            }
        }
        let response = response_to(&server, &body).await;
        assert_eq!(types(&response), ["message"]);
    }
    let requests = engine.requests();
    assert_eq!(requests.len(), 12);
    assert!(
        requests
            .iter()
            .all(|(path, _)| *path == "/v1/chat/completions")
    );
    assert_eq!(blind.requests().len(), 0);
}

#[tokio::test]
async fn leaves_the_computer_to_backends_that_only_have_responses() {
    let engine = Searcher::start().await;
    let url = engine.url();
    let server = TestServer::start(|c| {
        c.routing.openrouter_fallback = false;
        c.backends.truncate(1);
        c.backends[0].base_url = url;
        c.backends[0].api = vec![Api::Responses];
        c.backends[0].input = [Modality::Text, Modality::Image].into();
    })
    .await;
    let body = json!({"model": "model-a", "input": "Pay.", "tools": [{"type": "computer"}]});
    response_to(&server, &body).await;
    let (path, asked) = engine.requests().remove(0);
    assert_eq!((path, &asked["tools"]), ("/v1/responses", &body["tools"]));
}
