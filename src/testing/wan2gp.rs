//! A stand-in for `WanGP` with the plugin from `integrations/wan2gp`.

use std::{
    collections::HashMap,
    sync::{Arc, Mutex, MutexGuard},
};

use axum::{
    Json, Router,
    body::Bytes,
    extract::{Path, RawQuery, Request, State},
    http::{StatusCode, header},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::{get, put},
};
use serde_json::{Value, json};
use tokio::{net::TcpListener, task::JoinHandle};

#[derive(Debug, Clone)]
pub struct Job {
    pub id: String,
    /// The request it was made with.
    pub body: Value,
    pub status: &'static str,
}

#[derive(Default)]
struct Shared {
    /// Ends jobs at once.
    automatic: bool,
    files: HashMap<String, Bytes>,
    jobs: Vec<Job>,
    refusal: Option<(StatusCode, &'static str)>,
}

type Mock = State<Arc<Mutex<Shared>>>;

pub struct Wan2gpMock {
    url: String,
    shared: Arc<Mutex<Shared>>,
    task: JoinHandle<()>,
}

impl Wan2gpMock {
    pub async fn start() -> Self {
        let shared = Arc::new(Mutex::new(Shared::default()));
        let app = Router::new()
            .route("/health", get(async || Json(json!({"status": "ok"}))))
            .route("/models/{*name}", get(model))
            .route("/files/{id}", put(add_file))
            .route("/jobs/{id}", get(job).put(add_job).delete(remove))
            .route("/jobs/{id}/files/{index}", get(file))
            .layer(middleware::from_fn(check_key))
            .with_state(Arc::clone(&shared));
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        Self { url, shared, task }
    }

    fn lock(&self) -> MutexGuard<'_, Shared> {
        self.shared.lock().unwrap()
    }

    pub fn url(&self) -> String {
        self.url.clone()
    }

    /// Whether jobs are completed at once.
    pub fn automatic(&self, automatic: bool) {
        self.lock().automatic = automatic;
    }

    /// Answers new jobs with an error.
    pub fn refuse(&self, status: u16, message: &'static str) {
        self.lock().refusal = Some((StatusCode::from_u16(status).unwrap(), message));
    }

    pub fn jobs(&self) -> Vec<Job> {
        self.lock().jobs.clone()
    }

    /// The uploaded file that a job uses.
    pub fn input(&self, job: &Job, name: &str, index: usize) -> Bytes {
        let id = job.body["files"][name][index].as_str().unwrap();
        self.lock().files[id].clone()
    }

    /// Changes the status of all jobs that have not ended.
    pub fn change(&self, to: &'static str) {
        for job in &mut self.lock().jobs {
            if matches!(job.status, "queued" | "in_progress") {
                job.status = to;
            }
        }
    }
}

impl Drop for Wan2gpMock {
    fn drop(&mut self) {
        self.task.abort();
    }
}

/// The key of the first backend in the test config.
async fn check_key(request: Request, next: Next) -> Response {
    let key = request.headers().get(header::AUTHORIZATION);
    if key.is_some_and(|key| key == "Bearer backend-key-0123456789") {
        next.run(request).await
    } else {
        error(StatusCode::UNAUTHORIZED, "the key is wrong")
    }
}

fn error(status: StatusCode, message: &str) -> Response {
    (status, Json(json!({"error": {"message": message}}))).into_response()
}

async fn model(Path(name): Path<String>) -> Json<Value> {
    Json(json!({"id": name, "capabilities": {
        "image_generation": true,
        "image_edit": true,
        "image_to_image": true,
        "video_generation": true,
        "first_frame": true,
        "fps": 24,
        "default_steps": 8,
        "default_size": "832x480",
    }, "loras": ["style.safetensors"]}))
}

async fn add_file(State(shared): Mock, Path(id): Path<String>, body: Bytes) -> Json<Value> {
    let answer = json!({"id": id});
    shared.lock().unwrap().files.insert(id, body);
    Json(answer)
}

fn describe(job: &Job) -> Value {
    let files = match job.status {
        "completed" if job.body["kind"] == "video" => vec!["out.mp4".to_owned()],
        "completed" => {
            let count = job.body["settings"]["batch_size"].as_u64().unwrap_or(1);
            (0..count).map(|index| format!("{index}.png")).collect()
        }
        _ => Vec::new(),
    };
    let error = (job.status == "failed").then(|| json!({"message": "out of memory"}));
    let is_running = job.status == "in_progress";
    json!({
        "id": job.id,
        "status": job.status,
        "progress": if is_running { 40 } else { 0 },
        "phase": is_running.then_some("Denoising"),
        "error": error,
        "files": files,
    })
}

async fn add_job(State(shared): Mock, Path(id): Path<String>, Json(body): Json<Value>) -> Response {
    let mut shared = shared.lock().unwrap();
    if let Some((status, message)) = shared.refusal {
        return error(status, message);
    }
    let status = if shared.automatic {
        "completed"
    } else {
        "queued"
    };
    let job = Job { id, body, status };
    let answer = describe(&job);
    shared.jobs.push(job);
    drop(shared);
    (StatusCode::ACCEPTED, Json(answer)).into_response()
}

async fn job(State(shared): Mock, Path(id): Path<String>) -> Response {
    let shared = shared.lock().unwrap();
    shared.jobs.iter().find(|job| job.id == id).map_or_else(
        || error(StatusCode::NOT_FOUND, "there is no such job"),
        |job| Json(describe(job)).into_response(),
    )
}

async fn remove(State(shared): Mock, Path(id): Path<String>) -> Response {
    if !forget(&mut shared.lock().unwrap().jobs, &id) {
        return error(StatusCode::NOT_FOUND, "there is no such job");
    }
    Json(json!({"id": id})).into_response()
}

/// Cancels a job or, if it has ended, removes it. Returns whether it was known.
fn forget(jobs: &mut Vec<Job>, id: &str) -> bool {
    let Some(index) = jobs.iter().position(|job| job.id == id) else {
        return false;
    };
    if matches!(jobs[index].status, "queued" | "in_progress") {
        jobs[index].status = "cancelled";
    } else {
        jobs.remove(index);
    }
    true
}

/// Answers with the index and the query.
async fn file(
    Path((_, index)): Path<(String, String)>,
    RawQuery(query): RawQuery,
) -> impl IntoResponse {
    let content_type = [(header::CONTENT_TYPE, "application/x-test")];
    (
        content_type,
        format!("{index}?{}", query.unwrap_or_default()),
    )
}
