//! A stand-in for a `ComfyUI` server, which executes prompts only when told to.

use std::sync::{Arc, Mutex};

use axum::{
    Json, Router,
    body::{Body, Bytes},
    extract::{OriginalUri, Path, RawQuery, State, WebSocketUpgrade, ws::Message},
    http::{HeaderMap, Method, StatusCode, header},
    response::{IntoResponse, Response},
    routing::{any, get, post},
};
use serde_json::{Map, Value, json};
use tokio::{net::TcpListener, task::JoinHandle};

/// A request without the prefix `/api`.
#[derive(Debug, Clone)]
pub struct Request {
    pub line: String,
    pub headers: HeaderMap,
    pub body: Bytes,
}

#[derive(Debug, Clone)]
struct Prompt {
    id: String,
    status: &'static str,
}

#[derive(Default)]
struct Shared {
    seen: Mutex<Vec<Request>>,
    /// Oldest first.
    prompts: Mutex<Vec<Prompt>>,
    /// What every completed prompt has saved.
    outputs: Mutex<Value>,
    /// The content of all files. Without one, `/view` answers like any other path.
    file: Mutex<Option<Vec<u8>>>,
    /// Whether prompts are completed at once.
    is_automatic: Mutex<bool>,
    /// The answer to every prompt, instead of queueing it.
    refusal: Mutex<Option<Value>>,
}

impl Shared {
    fn with(&self, statuses: &[&str]) -> Vec<Prompt> {
        let mut prompts = self.prompts.lock().unwrap().clone();
        prompts.retain(|prompt| statuses.contains(&prompt.status));
        prompts
    }

    fn remove(&self, id: &str, statuses: &[&str]) {
        let is_it = |prompt: &Prompt| prompt.id == id && statuses.contains(&prompt.status);
        self.prompts.lock().unwrap().retain(|p| !is_it(p));
    }

    fn change(&self, id: &str, to: &'static str) {
        for prompt in self.prompts.lock().unwrap().iter_mut() {
            if prompt.id == id {
                prompt.status = to;
            }
        }
    }
}

const QUEUED: [&str; 1] = ["pending"];
const ENDED: [&str; 3] = ["completed", "failed", "cancelled"];

pub struct ComfyMock {
    url: String,
    shared: Arc<Shared>,
    task: JoinHandle<()>,
}

impl ComfyMock {
    pub async fn start() -> Self {
        let shared = Arc::new(Shared::default());
        let api = Router::new()
            .route("/prompt", post(prompt))
            .route("/queue", get(queue).post(change_queue))
            .route("/history", get(history).post(change_history))
            .route("/history/{id}", get(history_of))
            .route("/interrupt", post(interrupt))
            .route("/{*path}", any(other));
        let app = Router::new()
            .route("/ws", get(socket))
            .route("/api/jobs", get(jobs))
            .route("/api/jobs/{id}", get(job))
            .route("/api/jobs/{id}/cancel", post(cancel))
            .nest("/api", api.clone())
            .merge(api)
            .with_state(Arc::clone(&shared));
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        Self { url, shared, task }
    }

    pub fn url(&self) -> String {
        self.url.clone()
    }

    /// The requests that change nothing in the queue or history.
    pub fn requests(&self) -> Vec<Request> {
        self.shared.seen.lock().unwrap().clone()
    }

    /// The prompts it has, with their status.
    pub fn prompts(&self) -> Vec<(String, &'static str)> {
        let prompts = self.shared.prompts.lock().unwrap();
        prompts.iter().map(|p| (p.id.clone(), p.status)).collect()
    }

    pub fn change(&self, id: &str, to: &'static str) {
        self.shared.change(id, to);
    }

    /// From now on, prompts save files of this content.
    pub fn makes(&self, outputs: Value, file: &[u8]) {
        *self.shared.outputs.lock().unwrap() = outputs;
        *self.shared.file.lock().unwrap() = Some(file.to_vec());
    }

    pub fn automatic(&self, is_automatic: bool) {
        *self.shared.is_automatic.lock().unwrap() = is_automatic;
    }

    pub fn refuse(&self, answer: Value) {
        *self.shared.refusal.lock().unwrap() = Some(answer);
    }

    /// The bodies of the prompts it was sent.
    pub fn bodies(&self) -> Vec<Value> {
        let requests = self.requests().into_iter();
        requests
            .filter(|request| request.line == "POST /prompt")
            .map(|request| serde_json::from_slice(&request.body).unwrap())
            .collect()
    }
}

impl Drop for ComfyMock {
    fn drop(&mut self) {
        self.task.abort();
    }
}

type Mock = State<Arc<Shared>>;

/// The strings in a list.
fn ids(value: &Value) -> Vec<String> {
    let values = value.as_array().into_iter().flatten();
    values.map(|v| v.as_str().unwrap().to_owned()).collect()
}

fn note(shared: &Shared, method: &Method, uri: &OriginalUri, headers: HeaderMap, body: Bytes) {
    let target = uri.path_and_query().unwrap().as_str();
    let target = target.strip_prefix("/api").unwrap_or(target);
    shared.seen.lock().unwrap().push(Request {
        line: format!("{method} {target}"),
        headers,
        body,
    });
}

async fn prompt(
    State(shared): Mock,
    uri: OriginalUri,
    headers: HeaderMap,
    bytes: Bytes,
) -> Response {
    let body: Value = serde_json::from_slice(&bytes).unwrap();
    note(&shared, &Method::POST, &uri, headers, bytes);
    if body["prompt"].is_null() {
        let error = json!({"error": {"type": "no_prompt"}, "node_errors": {}});
        return (StatusCode::BAD_REQUEST, Json(error)).into_response();
    }
    let refusal = shared.refusal.lock().unwrap().clone();
    if let Some(refusal) = refusal {
        return (StatusCode::BAD_REQUEST, Json(refusal)).into_response();
    }
    let is_automatic = *shared.is_automatic.lock().unwrap();
    let id = body["prompt_id"]
        .as_str()
        .map_or_else(|| format!("{:032x}", rand::random::<u128>()), str::to_owned);
    shared.prompts.lock().unwrap().push(Prompt {
        id: id.clone(),
        status: if is_automatic { "completed" } else { "pending" },
    });
    Json(json!({"prompt_id": id, "number": 1, "node_errors": {}})).into_response()
}

async fn queue(State(shared): Mock) -> Json<Value> {
    let entries = |status| -> Vec<_> {
        let prompts = shared.with(&[status]).into_iter();
        prompts.map(|p| json!([1, p.id, {}, {}, []])).collect()
    };
    Json(json!({"queue_running": entries("in_progress"), "queue_pending": entries("pending")}))
}

async fn change_queue(State(shared): Mock, Json(body): Json<Value>) {
    // llama-lb must never ask for this.
    assert_eq!(body["clear"], Value::Null);
    for id in ids(&body["delete"]) {
        shared.remove(&id, &QUEUED);
    }
}

async fn history(State(shared): Mock) -> Json<Map<String, Value>> {
    let prompts = shared.with(&ENDED).into_iter();
    Json(prompts.map(|p| (p.id, json!({"outputs": {}}))).collect())
}

async fn history_of(State(shared): Mock, Path(id): Path<String>) -> Json<Map<String, Value>> {
    let Json(mut history) = history(State(shared)).await;
    history.retain(|key, _| *key == id);
    Json(history)
}

async fn change_history(State(shared): Mock, Json(body): Json<Value>) {
    assert_eq!(body["clear"], Value::Null);
    for id in ids(&body["delete"]) {
        shared.remove(&id, &ENDED);
    }
}

async fn interrupt(State(shared): Mock, Json(body): Json<Value>) {
    shared.change(body["prompt_id"].as_str().unwrap(), "cancelled");
}

async fn jobs(State(shared): Mock) -> Json<Value> {
    let prompts = shared.prompts.lock().unwrap().clone();
    let jobs: Vec<_> = prompts
        .iter()
        .map(|p| json!({"id": p.id, "status": p.status}))
        .collect();
    Json(json!({"jobs": jobs, "pagination": {}}))
}

async fn job(State(shared): Mock, Path(id): Path<String>) -> Response {
    let prompts = shared.prompts.lock().unwrap().clone();
    let Some(prompt) = prompts.into_iter().find(|p| p.id == id) else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let error = (prompt.status == "failed").then(|| json!({"exception_message": "out of memory"}));
    let outputs = if prompt.status == "completed" {
        shared.outputs.lock().unwrap().clone()
    } else {
        json!({})
    };
    Json(json!({
        "id": id, "status": prompt.status, "execution_error": error, "outputs": outputs,
    }))
    .into_response()
}

async fn cancel(State(shared): Mock, Path(id): Path<String>) -> Json<Value> {
    let active = shared.with(&["pending", "in_progress"]);
    let is_active = active.iter().any(|p| p.id == id);
    shared.remove(&id, &QUEUED);
    if is_active {
        shared.change(&id, "cancelled");
    }
    Json(json!({"cancelled": is_active}))
}

/// Answers with the body it got, unless it is asked for a file or gets one in a form.
async fn other(
    State(shared): Mock,
    method: Method,
    uri: OriginalUri,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    note(&shared, &method, &uri, headers.clone(), body.clone());
    let file = shared.file.lock().unwrap().clone();
    if uri.path().ends_with("/view")
        && let Some(file) = file
    {
        return ([(header::CONTENT_TYPE, "video/mp4")], file).into_response();
    }
    let is_form = headers
        .get(header::CONTENT_TYPE)
        .is_some_and(|kind| kind.as_bytes().starts_with(b"multipart/"));
    if is_form {
        return Json(json!({"name": "a.png", "subfolder": "", "type": "input"})).into_response();
    }
    ([(header::CONTENT_TYPE, "image/png")], Body::from(body)).into_response()
}

/// Says the query, and then repeats what it hears.
async fn socket(
    State(shared): Mock,
    uri: OriginalUri,
    RawQuery(query): RawQuery,
    headers: HeaderMap,
    upgrade: WebSocketUpgrade,
) -> Response {
    note(&shared, &Method::GET, &uri, headers, Bytes::new());
    upgrade.on_upgrade(async move |mut socket| {
        let hello = Message::text(query.unwrap_or_default());
        socket.send(hello).await.unwrap();
        while let Some(Ok(message)) = socket.recv().await {
            if matches!(message, Message::Text(_) | Message::Binary(_)) {
                socket.send(message).await.unwrap();
            }
        }
    })
}
