//! Follows jobs that a backend works on after it has answered, and holds their slots meanwhile.

use std::{
    collections::HashMap,
    sync::{Arc, Mutex, PoisonError},
    time::Duration,
};

use anyhow::Result;
use reqwest::{Method, StatusCode};
use serde_json::{Value, json};
use tokio::{
    sync::{broadcast, oneshot},
    time::{Instant, sleep},
};

use crate::{
    config::{Api, Engine},
    db::{COMFYUI, MediaJob, now_ms},
    metrics::Recording,
    router::{Claim, RouteKind, SlotGuard},
    state::App,
};

pub const POLL_INTERVAL: Duration = if cfg!(test) {
    Duration::from_millis(20)
} else {
    Duration::from_secs(2)
};
pub const POLL_TIMEOUT: Duration = Duration::from_secs(10);
/// How long a backend may be out of reach before its jobs count as lost.
pub const LOST_AFTER: Duration = if cfg!(test) {
    Duration::from_millis(200)
} else {
    Duration::from_mins(5)
};

/// How many states a slow listener can be behind.
const NEWS: usize = 256;

/// The jobs being followed.
#[derive(Debug)]
pub struct Jobs {
    running: Mutex<HashMap<String, Running>>,
    /// Every new state of a job.
    news: broadcast::Sender<Arc<Value>>,
}

impl Default for Jobs {
    fn default() -> Self {
        Self {
            running: Mutex::default(),
            news: broadcast::channel(NEWS).0,
        }
    }
}

#[derive(Debug)]
struct Running {
    /// The job as the backend last described it.
    latest: Value,
    /// How it ended if the backend does not know it any more, since a client removed it there.
    removed_as: Option<&'static str>,
    /// Ends the tracking when dropped.
    _stop: oneshot::Sender<()>,
}

impl Jobs {
    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<String, Running>> {
        self.running.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The current state of a running job.
    pub fn latest(&self, id: &str) -> Option<Value> {
        self.lock().get(id).map(|job| job.latest.clone())
    }

    fn add(&self, id: &str, job: Running) {
        let news = Arc::new(job.latest.clone());
        self.lock().insert(id.to_owned(), job);
        // Usually nobody listens.
        let _ = self.news.send(news);
    }

    fn update(&self, id: &str, latest: Value) {
        let news = Arc::new(latest.clone());
        if let Some(job) = self.lock().get_mut(id) {
            job.latest = latest;
        }
        let _ = self.news.send(news);
    }

    /// Hears of every new state of any job.
    pub fn subscribe(&self) -> broadcast::Receiver<Arc<Value>> {
        self.news.subscribe()
    }

    /// The states of the running jobs that are wanted.
    pub fn states(&self, is_wanted: impl Fn(&Value) -> bool) -> Vec<Value> {
        self.lock()
            .values()
            .map(|job| &job.latest)
            .filter(|state| is_wanted(state))
            .cloned()
            .collect()
    }

    /// Call this before a client's wish to remove a job is passed on to the backend, which then
    /// says no more about it than after a restart.
    pub fn removing(&self, id: &str, status: &'static str) {
        if let Some(job) = self.lock().get_mut(id) {
            job.removed_as = Some(status);
        }
    }

    fn removed_as(&self, id: &str) -> Option<&'static str> {
        self.lock().get(id)?.removed_as
    }

    /// Stops following a job and gives back its slot.
    pub fn stop(&self, id: &str) {
        self.lock().remove(id);
    }
}

/// A request about a job, to the backend that has it.
pub fn upstream(app: &App, job: &MediaJob, method: Method, path: &str) -> reqwest::RequestBuilder {
    let url = format!("{}{path}", job.backend_base_url.trim_end_matches('/'));
    let request = app.http.request(method, url);
    let snapshot = app.live.snapshot();
    // The key is not sent to a machine it was not configured for.
    let key = snapshot
        .config()
        .backends
        .iter()
        .find(|backend| backend.id == job.backend_id && backend.base_url == job.backend_base_url)
        .and_then(|backend| backend.api_key.as_ref());
    match key {
        Some(key) => request.bearer_auth(key.expose()),
        None => request,
    }
}

/// Follows a job until it ends. The slot is held and the request counts as running until then.
pub fn track(app: &Arc<App>, job: MediaJob, slot: Option<SlotGuard>, recording: Recording) {
    let (stop, stopped) = oneshot::channel();
    let running = Running {
        latest: job.job.0.clone(),
        removed_as: None,
        _stop: stop,
    };
    app.jobs.add(&job.id, running);
    let app = Arc::clone(app);
    tokio::spawn(async move {
        let mut recording = recording;
        let mut shutdown = app.shutdown.subscribe();
        tokio::select! {
            end = follow(&app, &job) => {
                drop(slot);
                finish(&app, &job, end, recording).await;
            }
            _ = stopped => {
                drop(slot);
                // The same as when a client disconnects.
                recording.record.status = 499;
                recording.finish(Some("cancelled by the client".to_owned()));
            }
            // The job goes on, and is followed again after the restart.
            () = async { let _ = shutdown.wait_for(|stop| *stop).await; } => recording.discard(),
        }
    });
}

/// Continues with the jobs that were running when the server stopped. Call it before new requests
/// can take the slots.
pub async fn resume(app: &Arc<App>) -> Result<()> {
    let snapshot = app.live.snapshot();
    for job in app.db.unfinished_media_jobs().await? {
        let mut keys = snapshot.config().api_keys.iter();
        let key = keys.find(|key| key.id == job.api_key_id);
        // It has its slot already, so no limit can refuse it.
        let claim = Claim {
            api_key_id: &job.api_key_id,
            max_slots: None,
            user: key.and_then(|key| Some((key.user.as_ref()?.id, None))),
        };
        let slot = snapshot
            .backends()
            .find(|(backend, _)| backend.id == job.backend_id)
            .and_then(|(backend, pool)| pool.try_acquire(claim, &backend.model));
        let api = if job.kind == COMFYUI {
            Api::ComfyUi
        } else {
            Api::Videos
        };
        let mut recording = Recording::new(&app.metrics, &job.api_key_id, api);
        recording.requested_model(&job.requested_model);
        recording.sent_to(&job.backend_id, &job.requested_model, RouteKind::Primary);
        recording.record.status = StatusCode::OK.as_u16();
        recording.started_at(job.created_at);
        tracing::info!(
            id = job.id,
            backend = job.backend_id,
            "following a job again"
        );
        track(app, job, slot, recording);
    }
    Ok(())
}

/// Asks the backend until the job has ended, and returns its last state.
async fn follow(app: &App, job: &MediaJob) -> Value {
    let path = if is_wan2gp(job) {
        format!("/jobs/{}", job.id)
    } else if job.kind == COMFYUI || is_comfyui(job) {
        format!("/api/jobs/{}", job.id)
    } else {
        format!("/v1/videos/{}", job.id)
    };
    let mut last_contact = Instant::now();
    loop {
        let request = upstream(app, job, Method::GET, &path).timeout(POLL_TIMEOUT);
        match request.send().await {
            Ok(response) if response.status() == StatusCode::NOT_FOUND => {
                if let Some(status) = app.jobs.removed_as(&job.id) {
                    return json!({"status": status});
                }
                return lost(app, job, "the backend no longer knows this job");
            }
            Ok(response) if response.status().is_success() => {
                if let Ok(mut state) = response.json::<Value>().await {
                    last_contact = Instant::now();
                    for_client(&mut state, job);
                    if has_ended(&state) {
                        return state;
                    }
                    app.jobs.update(&job.id, state);
                }
            }
            Ok(response) => {
                tracing::debug!(id = job.id, "job status answered {}", response.status());
            }
            Err(error) => {
                tracing::debug!(id = job.id, "job status: {}", error.without_url());
            }
        }
        if last_contact.elapsed() >= LOST_AFTER {
            return lost(app, job, "the backend of this job cannot be reached");
        }
        sleep(POLL_INTERVAL).await;
    }
}

/// Whether the backend of a job is `WanGP`, which speaks none of the formats of the clients.
pub fn is_wan2gp(job: &MediaJob) -> bool {
    job.engine == Engine::Wan2gp.as_str()
}

/// Whether a `ComfyUI` server makes a video for a client of another API.
pub fn is_comfyui(job: &MediaJob) -> bool {
    job.kind != COMFYUI && job.engine == Engine::ComfyUi.as_str()
}

/// Shows a job under the name of the model the client asked for.
fn for_client(state: &mut Value, job: &MediaJob) {
    if is_wan2gp(job) {
        let news = std::mem::replace(state, job.job.0.clone());
        for field in ["status", "progress", "phase"] {
            state[field] = news[field].clone();
        }
        if job.kind == COMFYUI {
            state["files"] = news["files"].clone();
        }
        if has_ended(state) {
            state["completed_at"] = (now_ms() / 1000).into();
        }
        if let Some(message) = news["error"]["message"].as_str() {
            state["error"] = json!({"code": "generation_failed", "message": message});
        }
        return;
    }
    if is_comfyui(job) {
        let news = std::mem::replace(state, job.job.0.clone());
        state["status"] = match news["status"].as_str() {
            Some("pending") => "queued".into(),
            _ => news["status"].clone(),
        };
        if has_ended(state) {
            state["completed_at"] = (now_ms() / 1000).into();
        }
        if state["status"] == "completed" {
            state["progress"] = 100.into();
        }
        if let Some(message) = news["execution_error"]["exception_message"].as_str() {
            state["error"] = json!({"code": "generation_failed", "message": message.trim()});
        }
        return;
    }
    if job.kind == COMFYUI {
        // Clients read it from ComfyUI, and with the whole workflow it is large.
        let message = &state["execution_error"]["exception_message"];
        *state = json!({"status": state["status"], "error": {"message": message}});
        return;
    }
    if let Some(state) = state.as_object_mut() {
        state.insert("model".to_owned(), job.requested_model.clone().into());
    }
}

/// Whether the backend will not work on the job any more.
pub fn has_ended(state: &Value) -> bool {
    matches!(
        state["status"].as_str(),
        Some("completed" | "failed" | "cancelled")
    )
}

/// The state of a job that will never report its end.
fn lost(app: &App, job: &MediaJob, message: &str) -> Value {
    let mut state = app
        .jobs
        .latest(&job.id)
        .unwrap_or_else(|| job.job.0.clone());
    state["status"] = "failed".into();
    state["completed_at"] = (now_ms() / 1000).into();
    state["error"] = json!({"code": "backend_lost", "message": message});
    state
}

async fn finish(app: &App, job: &MediaJob, end: Value, mut recording: Recording) {
    let error = (end["status"] != "completed").then(|| {
        let fallback = if end["status"] == "cancelled" {
            "the job was cancelled"
        } else {
            "the job failed"
        };
        let message = end["error"]["message"].as_str();
        message.unwrap_or(fallback).to_owned()
    });
    if end["status"] == "cancelled" {
        // The same as when a client disconnects.
        recording.record.status = 499;
    } else if let Some(error) = &error {
        tracing::warn!(id = job.id, backend = job.backend_id, "job failed: {error}");
        // The client was told that the job was accepted, but the log is about how it ended.
        recording.record.status = StatusCode::INTERNAL_SERVER_ERROR.as_u16();
    }
    recording.finish(error);
    // Shown from memory until it is saved.
    app.jobs.update(&job.id, end.clone());
    while let Err(error) = app.db.finish_media_job(&job.id, &end, now_ms()).await {
        tracing::error!("{error:#}");
        if *app.shutdown.borrow() {
            break;
        }
        sleep(POLL_INTERVAL).await;
    }
    app.jobs.stop(&job.id);
}
