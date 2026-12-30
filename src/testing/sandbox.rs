//! A stand-in for the sandbox. It knows a few words instead of Python.

use std::{
    collections::{BTreeMap, HashMap},
    sync::{Arc, Mutex, MutexGuard},
};

use axum::{
    Json, Router,
    body::Bytes,
    extract::{Path, Request, State},
    http::StatusCode,
    middleware::{Next, from_fn},
    response::{IntoResponse, Response},
    routing::{delete, get, post},
};
use serde_json::{Value, json};
use tokio::{net::UnixListener, sync::watch};

use super::Served;

pub const SANDBOX_TOKEN: &str = "sandbox-token-of-tests";
/// A PNG with nothing after its head.
pub const PLOT: &str = "iVBORw0KGgo=";

#[derive(Default)]
struct Container {
    files: BTreeMap<String, Vec<u8>>,
    /// What `set` has kept.
    variable: String,
    memory_mb: u64,
    idle_secs: u64,
}

struct Shared {
    containers: Mutex<HashMap<String, Container>>,
    /// All code, in the order in which it came.
    codes: Mutex<Vec<String>>,
    max: Mutex<usize>,
    /// What unknown code prints.
    answer: Mutex<Option<String>>,
    /// While true, code does not end.
    hold: watch::Sender<bool>,
}

type Access = State<Arc<Shared>>;

/// Runs one of these for each line: `print a`, `set a`, `get`, `write path|text`, `read path`,
/// `plot`, `wait`, `slow`, `crash`.
pub struct SandboxMock {
    served: Option<Served>,
    shared: Arc<Shared>,
}

fn app(shared: &Arc<Shared>) -> Router {
    Router::new()
        .route("/containers", post(create))
        .route("/containers/{id}", delete(end))
        .route("/containers/{id}/run", post(run))
        .route("/containers/{id}/files", get(files))
        .route(
            "/containers/{id}/files/{*path}",
            get(read).put(write).delete(remove),
        )
        .layer(from_fn(check))
        .layer(axum::extract::DefaultBodyLimit::disable())
        .with_state(Arc::clone(shared))
}

fn shared() -> Arc<Shared> {
    Arc::new(Shared {
        containers: Mutex::default(),
        codes: Mutex::default(),
        max: Mutex::new(8),
        answer: Mutex::default(),
        hold: watch::Sender::new(false),
    })
}

impl SandboxMock {
    pub async fn start() -> Self {
        let shared = shared();
        Self {
            served: Some(Served::start(app(&shared)).await),
            shared,
        }
    }

    /// Listens on a socket file until the test is over.
    pub fn at(path: &std::path::Path) -> Self {
        let shared = shared();
        let listener = UnixListener::bind(path).unwrap();
        let app = app(&shared);
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        Self {
            served: None,
            shared,
        }
    }

    pub fn url(&self) -> String {
        self.served.as_ref().unwrap().url.clone()
    }

    fn containers(&self) -> MutexGuard<'_, HashMap<String, Container>> {
        self.shared.containers.lock().unwrap()
    }

    pub fn ids(&self) -> Vec<String> {
        self.containers().keys().cloned().collect()
    }

    /// The memory and the time without use of a container.
    pub fn limits(&self, id: &str) -> (u64, u64) {
        let containers = self.containers();
        (containers[id].memory_mb, containers[id].idle_secs)
    }

    /// What a restart does.
    pub fn forget(&self) {
        self.containers().clear();
    }

    pub fn max(&self, containers: usize) {
        *self.shared.max.lock().unwrap() = containers;
    }

    /// Lets any other code print this.
    pub fn answer(&self, logs: &str) {
        *self.shared.answer.lock().unwrap() = Some(logs.to_owned());
    }

    pub fn hold(&self, hold: bool) {
        self.shared.hold.send_replace(hold);
    }

    pub fn codes(&self) -> Vec<String> {
        self.shared.codes.lock().unwrap().clone()
    }
}

fn failure(status: StatusCode, error: &str) -> Response {
    (status, Json(json!({"error": error}))).into_response()
}

fn gone() -> Response {
    failure(StatusCode::GONE, "there is no such sandbox")
}

async fn check(request: Request, next: Next) -> Response {
    let token = request.headers().get("authorization");
    if token.is_none_or(|token| token != &format!("Bearer {SANDBOX_TOKEN}")) {
        return failure(StatusCode::UNAUTHORIZED, "wrong token");
    }
    next.run(request).await
}

async fn create(State(shared): Access, Json(body): Json<Value>) -> Response {
    let mut containers = shared.containers.lock().unwrap();
    if containers.len() >= *shared.max.lock().unwrap() {
        return failure(StatusCode::SERVICE_UNAVAILABLE, "all sandboxes are in use");
    }
    let container = Container {
        memory_mb: body["memory_mb"].as_u64().unwrap(),
        idle_secs: body["idle_secs"].as_u64().unwrap(),
        ..Container::default()
    };
    containers.insert(body["id"].as_str().unwrap().to_owned(), container);
    drop(containers);
    (StatusCode::CREATED, "{}").into_response()
}

async fn end(State(shared): Access, Path(id): Path<String>) -> &'static str {
    shared.containers.lock().unwrap().remove(&id);
    "{}"
}

async fn run(State(shared): Access, Path(id): Path<String>, Json(body): Json<Value>) -> Response {
    let code = body["code"].as_str().unwrap();
    assert!(body["timeout_secs"].is_u64());
    let mut hold = shared.hold.subscribe();
    if shared.containers.lock().unwrap().contains_key(&id) {
        shared.codes.lock().unwrap().push(code.to_owned());
        hold.wait_for(|hold| !hold).await.unwrap();
    }
    let mut containers = shared.containers.lock().unwrap();
    let Some(container) = containers.get_mut(&id) else {
        return gone();
    };
    let (mut status, mut logs) = ("completed", String::new());
    let (mut images, mut files) = (Vec::new(), Vec::new());
    for line in code.lines() {
        let (word, rest) = line.split_once(' ').unwrap_or((line, ""));
        match word {
            "print" => logs.push_str(rest),
            "set" => rest.clone_into(&mut container.variable),
            "get" => logs.push_str(&container.variable),
            "write" => {
                let (path, text) = rest.split_once('|').unwrap();
                files.push(json!({"path": path, "bytes": text.len()}));
                container.files.insert(path.to_owned(), text.into());
            }
            "read" => {
                if let Some(data) = container.files.get(rest) {
                    logs.push_str(&String::from_utf8_lossy(data));
                } else {
                    status = "failed";
                    logs.push_str("FileNotFoundError");
                }
            }
            // The second one is a lie of the code.
            "plot" => images.extend([PLOT, "PHN2Zz4="]),
            "slow" => status = "timeout",
            "crash" => {
                containers.remove(&id);
                return failure(StatusCode::INTERNAL_SERVER_ERROR, "it took too much memory");
            }
            _ => {
                let answer = shared.answer.lock().unwrap().clone();
                logs = answer.unwrap_or_else(|| panic!("unknown code {line:?}"));
            }
        }
    }
    drop(containers);
    let answer = json!({
        "status": status, "logs": logs, "images": images, "files": files, "lost_state": false,
    });
    Json(answer).into_response()
}

async fn files(State(shared): Access, Path(id): Path<String>) -> Response {
    let containers = shared.containers.lock().unwrap();
    let Some(container) = containers.get(&id) else {
        return gone();
    };
    let files = container.files.iter();
    let files: Vec<_> = files
        .map(|(path, data)| json!({"path": path, "bytes": data.len()}))
        .collect();
    drop(containers);
    Json(json!({"files": files})).into_response()
}

/// Does something with the files of a container.
fn with_files(
    shared: &Shared,
    id: &str,
    f: impl FnOnce(&mut BTreeMap<String, Vec<u8>>) -> Option<Vec<u8>>,
) -> Response {
    let mut containers = shared.containers.lock().unwrap();
    let Some(container) = containers.get_mut(id) else {
        return gone();
    };
    let found = f(&mut container.files);
    drop(containers);
    found.map_or_else(
        || failure(StatusCode::NOT_FOUND, "there is no such file"),
        IntoResponse::into_response,
    )
}

async fn read(State(shared): Access, Path((id, path)): Path<(String, String)>) -> Response {
    with_files(&shared, &id, |files| files.get(&path).cloned())
}

async fn write(
    State(shared): Access,
    Path((id, path)): Path<(String, String)>,
    body: Bytes,
) -> Response {
    with_files(&shared, &id, |files| {
        files.insert(path, body.to_vec());
        Some(b"{}".to_vec())
    })
}

async fn remove(State(shared): Access, Path((id, path)): Path<(String, String)>) -> Response {
    with_files(&shared, &id, |files| files.remove(&path))
}
