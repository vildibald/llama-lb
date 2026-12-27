//! `ComfyUI` servers, for clients of `ComfyUI`'s own API.
//!
//! `ComfyUI` knows no users: queue, history and files are shared by everyone. So every session of an
//! API key stays on one server, where its uploads and results are, and sees only its own prompts.

mod emulated;
mod nodes;
pub(super) mod openai;
pub mod template;
mod workflow;

use std::{collections::HashSet, sync::Arc};

use axum::{
    Json, Router,
    body::{Body, Bytes, to_bytes},
    extract::{
        OriginalUri, Path, State,
        ws::{self, WebSocket, WebSocketUpgrade},
    },
    http::{HeaderMap, HeaderName, HeaderValue, Method, StatusCode, header},
    response::{IntoResponse, Response},
    routing::any,
};
use futures::{SinkExt, StreamExt};
use reqwest::Url;
use serde_json::{Map, Value, json};
use tokio::{net::TcpStream, sync::watch, time::Instant};
use tokio_tungstenite::{
    MaybeTlsStream, WebSocketStream, connect_async,
    tungstenite::{self, client::IntoClientRequest},
};

use super::{
    forward::{
        Endpoint, MAX_SESSION_ID, SESSION_HEADERS, Target, head, model_named, new_id, send_request,
        shutdown_error, unavailable,
    },
    media::{self, Client, read_bytes},
    videos::is_plain,
};
use crate::{
    config::{Api, Backend, Engine, Model, Scope},
    db::{COMFYUI, MediaJob, now_ms},
    error::ApiError,
    jobs,
    live::Snapshot,
    metrics::Recording,
    router::{self, EndpointKind, Plan, RouteKind, Session},
    state::{App, Caller},
};

const ENDPOINT: Endpoint = Endpoint {
    path: "/api/prompt",
    api: Api::ComfyUi,
    kind: EndpointKind::ComfyUi,
    takes_slot: true,
};
/// Workflows in the history can contain a lot of text.
const MAX_ANSWER: usize = 256 << 20;
/// Request headers besides those every backend gets.
const FORWARDED_HEADERS: [HeaderName; 2] = [header::CONTENT_TYPE, header::RANGE];

/// What the `OpenAPI` document leaves out: methods other than GET and POST, for custom nodes.
pub fn more_routes() -> Router<Arc<App>> {
    Router::new().route("/comfyui/{model}/{*path}", any(handle))
}

/// Whether a model is only a name for `ComfyUI` servers, which clients of other APIs cannot use.
pub fn is_pool(snapshot: &Snapshot, model: &Model) -> bool {
    let mut backends = snapshot
        .backends()
        .filter(|(backend, _)| backend.model == model.name)
        .peekable();
    backends.peek().is_some() && backends.all(|(backend, _)| backend.formats().next().is_none())
}

/// A client on the server its session belongs to.
struct Visit {
    app: Arc<App>,
    caller: Caller,
    /// The configured name of the model.
    model: String,
    session: String,
    home: Backend,
}

impl Visit {
    async fn new(app: &Arc<App>, headers: &HeaderMap, model: &str) -> Result<Self, ApiError> {
        let caller = app.authenticate(headers, &[Scope::ComfyUi])?;
        let model = model_named(&caller, Some(model))?.clone();
        let session = SESSION_HEADERS
            .iter()
            .filter_map(|name| headers.get(name)?.to_str().ok())
            .find(|id| id.len() <= MAX_SESSION_ID)
            .unwrap_or_default()
            .to_owned();
        let home = home(app, &caller, &model, &session)
            .await?
            .ok_or_else(|| unavailable(&model))?;
        Ok(Self {
            app: Arc::clone(app),
            caller,
            model: model.name,
            session,
            home,
        })
    }

    /// Whether llama-lb plays the server, because `WanGP` does the work.
    fn is_emulated(&self) -> bool {
        self.home.engine == Engine::Wan2gp
    }

    /// Sends a request to the home server.
    async fn send(
        &self,
        method: Method,
        path: &str,
        change: impl FnOnce(reqwest::RequestBuilder) -> reqwest::RequestBuilder + Send,
    ) -> Result<reqwest::Response, ApiError> {
        let target = Target::local(&self.home, ENDPOINT);
        let request = self.app.http.request(method, url(&self.home, path)?);
        send_request(change(request), &target, &HeaderMap::new())
            .await
            .map_err(|error| {
                tracing::warn!(to = target.name, "request failed: {error}");
                unreachable()
            })
    }

    /// Reads a JSON answer of the home server.
    async fn read(&self, path: &str, query: &[(String, String)]) -> Result<Value, ApiError> {
        let response = self.send(Method::GET, path, |r| r.query(query)).await?;
        if !response.status().is_success() {
            return Err(unreachable());
        }
        let bytes = to_bytes(Body::from_stream(response.bytes_stream()), MAX_ANSWER).await;
        let bytes = bytes.map_err(|_| unreachable())?;
        serde_json::from_slice(&bytes).map_err(|_| unreachable())
    }

    /// Those of the given prompts that are the caller's.
    async fn own(&self, ids: &[String]) -> Result<Vec<MediaJob>, ApiError> {
        if ids.is_empty() {
            return Ok(Vec::new());
        }
        let jobs = self
            .app
            .db
            .own_media_jobs(&self.caller.key.id, COMFYUI, ids);
        jobs.await.map_err(|error| database(&error))
    }

    async fn own_ids(&self, ids: &[String]) -> Result<HashSet<String>, ApiError> {
        Ok(self.own(ids).await?.into_iter().map(|job| job.id).collect())
    }

    async fn own_job(&self, id: &str) -> Result<Option<MediaJob>, ApiError> {
        Ok(self.own(&[id.to_owned()]).await?.pop())
    }

    /// The caller's prompts in one part of the queue, such as `queue_running`.
    async fn queued(&self, part: &str) -> Result<Vec<MediaJob>, ApiError> {
        let queue = self.read("/api/queue", &[]).await?;
        self.own(&queue_ids(&queue[part])).await
    }
}

/// Finds the server of a session, or chooses one.
async fn home(
    app: &App,
    caller: &Caller,
    model: &Model,
    session: &str,
) -> Result<Option<Backend>, ApiError> {
    let snapshot = &caller.snapshot;
    let affinity = &snapshot.pools().affinity;
    let (api, kind) = (ENDPOINT.api, ENDPOINT.kind);
    let usable = |id: &str| {
        router::usable(snapshot, &model.name, api, kind, &[])
            .find(|(backend, _)| backend.id == id)
            .map(|(backend, _)| backend.clone())
    };
    let key = Session {
        api_key_id: caller.key.id.clone(),
        model: model.name.clone(),
        id: session.to_owned(),
    };
    let known = affinity.home(&key, Instant::now());
    // Its files are still there after a restart of llama-lb.
    let known = match known {
        Some(id) => Some(id),
        None => app
            .db
            .last_media_backend(&caller.key.id, COMFYUI, &model.name, session)
            .await
            .map_err(|error| database(&error))?,
    };
    if let Some(backend) = known.as_deref().and_then(usable) {
        affinity.settle(&key, &backend.id, |id| usable(id).is_some(), Instant::now());
        return Ok(Some(backend));
    }
    let sessions = affinity.sessions(Instant::now());
    let candidates = router::candidates(snapshot, &model.name, api, kind, &[]);
    // The first is the least loaded one. Sessions decide between equals, because one that has just
    // begun has no prompt yet.
    let chosen = candidates.into_iter().min_by(|(a, a_pool), (b, b_pool)| {
        let load = |pool: &router::Pool| u64::from(pool.in_flight());
        let size = |pool: &router::Pool| u64::from(pool.capacity());
        let count = |backend: &Backend| sessions.get(&backend.id).copied().unwrap_or_default();
        (load(a_pool) * size(b_pool))
            .cmp(&(load(b_pool) * size(a_pool)))
            .then(count(a).cmp(&count(b)))
    });
    let chosen = chosen.map(|(backend, _)| backend.clone());
    if let Some(backend) = &chosen {
        affinity.settle(&key, &backend.id, |id| usable(id).is_some(), Instant::now());
    }
    Ok(chosen)
}

fn unreachable() -> ApiError {
    ApiError::Unavailable("the ComfyUI server does not answer as expected".to_owned())
}

fn database(error: &anyhow::Error) -> ApiError {
    tracing::error!("{error:#}");
    ApiError::Unavailable("the prompts are temporarily unavailable".to_owned())
}

/// The address of a path. It is encoded again, so it means the same as the one that was checked.
fn url(backend: &Backend, path: &str) -> Result<Url, ApiError> {
    let base = backend.base_url.trim_end_matches('/');
    let mut url = Url::parse(base).map_err(|_| unreachable())?;
    url.path_segments_mut()
        .map_err(|()| unreachable())?
        .pop_if_empty()
        .extend(path.trim_start_matches('/').split('/'));
    Ok(url)
}

/// What a client may do.
#[derive(Debug, PartialEq, Eq)]
enum Action<'a> {
    /// Passed to the home server as it is.
    Pass,
    Prompt,
    Queue,
    ChangeQueue,
    Interrupt,
    History,
    ChangeHistory,
    HistoryOf(&'a str),
    Jobs,
    Job(&'a str),
    CancelJob(&'a str),
    CancelJobs,
}

/// `path` starts with a slash. Everything that is not known here is refused, since custom nodes can
/// add routes that install software or read files.
fn action<'a>(method: &Method, path: &'a str, allowed: &[String]) -> Option<Action<'a>> {
    let is_tricky = |segment: &str| matches!(segment, "." | "..") || segment.contains('\\');
    if path.split('/').any(is_tricky) {
        return None;
    }
    let is_get = method == Method::GET;
    let is_post = method == Method::POST;
    let segments: Vec<_> = path.trim_start_matches('/').split('/').collect();
    let known = match segments.strip_prefix(&["api"]).unwrap_or(&segments) {
        [
            "prompt" | "view" | "object_info" | "models" | "embeddings" | "system_stats"
            | "features",
        ]
        | ["object_info" | "models" | "view_metadata", _]
            if is_get =>
        {
            Some(Action::Pass)
        }
        ["upload", "image" | "mask"] if is_post => Some(Action::Pass),
        ["prompt"] if is_post => Some(Action::Prompt),
        ["queue"] if is_get => Some(Action::Queue),
        ["queue"] if is_post => Some(Action::ChangeQueue),
        ["interrupt"] if is_post => Some(Action::Interrupt),
        ["history"] if is_get => Some(Action::History),
        ["history"] if is_post => Some(Action::ChangeHistory),
        ["history", id] if is_get => Some(Action::HistoryOf(id)),
        ["jobs"] if is_get => Some(Action::Jobs),
        ["jobs", "cancel"] if is_post => Some(Action::CancelJobs),
        ["jobs", id] if is_get => Some(Action::Job(id)),
        ["jobs", id, "cancel"] if is_post => Some(Action::CancelJob(id)),
        _ => None,
    };
    known.or_else(|| {
        let is_allowed = allowed.iter().any(|start| path.starts_with(start.as_str()));
        is_allowed.then_some(Action::Pass)
    })
}

pub async fn handle(
    State(app): State<Arc<App>>,
    Path((model, path)): Path<(String, String)>,
    OriginalUri(uri): OriginalUri,
    method: Method,
    headers: HeaderMap,
    body: Body,
) -> Response {
    let result = async {
        let visit = Visit::new(&app, &headers, &model).await?;
        let path = format!("/{path}");
        // Those are for custom nodes of real servers.
        let allowed = if visit.is_emulated() {
            &[][..]
        } else {
            &visit.caller.snapshot.config().comfyui.allowed_paths
        };
        let action = action(&method, &path, allowed).ok_or_else(|| {
            ApiError::Forbidden(format!("{method} {path} is not available through llama-lb"))
        })?;
        let body = read_bytes(&visit.caller, body).await?;
        let query = uri.query();
        if visit.is_emulated() && action != Action::Prompt {
            return emulated::handle(&visit, action, &path, query, &headers, body).await;
        }
        match action {
            Action::Pass => pass(&visit, method, &path, query, &headers, body).await,
            Action::Prompt => prompt(visit, &body).await,
            Action::Queue => queue(&visit).await,
            Action::ChangeQueue => change_queue(&visit, &object(&body)?).await,
            // The body is optional here.
            Action::Interrupt => interrupt(&visit, &object(&body).unwrap_or_default()).await,
            Action::History => history(&visit, query).await,
            Action::ChangeHistory => change_history(&visit, &object(&body)?).await,
            Action::HistoryOf(id) => match visit.own_job(id).await? {
                Some(job) => {
                    ask(&app, &job, Method::GET, &format!("/api/history/{id}"), None).await
                }
                None => Ok(Json(json!({})).into_response()),
            },
            Action::Jobs => list_jobs(&visit, query).await,
            Action::Job(id) => {
                let Some(job) = visit.own_job(id).await? else {
                    let error = json!({"error": "Job not found"});
                    return Ok((StatusCode::NOT_FOUND, Json(error)).into_response());
                };
                ask(&app, &job, Method::GET, &format!("/api/jobs/{id}"), None).await
            }
            Action::CancelJob(id) => cancel_jobs(&visit, &[id.to_owned()]).await,
            Action::CancelJobs => cancel_jobs(&visit, &strings(&object(&body)?, "job_ids")).await,
        }
    };
    result
        .await
        .unwrap_or_else(|error: ApiError| error.response(Api::ComfyUi))
}

fn object(body: &[u8]) -> Result<Map<String, Value>, ApiError> {
    serde_json::from_slice(body)
        .map_err(|error| ApiError::BadRequest(format!("the body is not a JSON object: {error}")))
}

fn strings(body: &Map<String, Value>, field: &str) -> Vec<String> {
    let values = body.get(field).and_then(Value::as_array);
    values
        .into_iter()
        .flatten()
        .filter_map(|value| value.as_str().map(str::to_owned))
        .collect()
}

async fn pass(
    visit: &Visit,
    method: Method,
    path: &str,
    query: Option<&str>,
    headers: &HeaderMap,
    body: Bytes,
) -> Result<Response, ApiError> {
    let query: Vec<_> = pairs(query);
    let upstream = visit
        .send(method, path, |mut request| {
            for name in &FORWARDED_HEADERS {
                if let Some(value) = headers.get(name) {
                    request = request.header(name, value);
                }
            }
            if !query.is_empty() {
                request = request.query(&query);
            }
            if body.is_empty() {
                request
            } else {
                request.body(body)
            }
        })
        .await?;
    passed_on(upstream, &visit.home.id)
}

fn pairs(query: Option<&str>) -> Vec<(String, String)> {
    url::form_urlencoded::parse(query.unwrap_or_default().as_bytes())
        .into_owned()
        .collect()
}

fn passed_on(upstream: reqwest::Response, backend_id: &str) -> Result<Response, ApiError> {
    if upstream.status() == StatusCode::UNAUTHORIZED {
        // The key in the config is wrong, not that of the client.
        tracing::warn!(to = backend_id, "the key was refused");
        return Err(unreachable());
    }
    let mut response = head(&upstream, backend_id, RouteKind::Primary);
    *response.body_mut() = Body::from_stream(upstream.bytes_stream());
    Ok(response)
}

/// Sends a request about a prompt to the server that has it.
async fn ask(
    app: &App,
    job: &MediaJob,
    method: Method,
    path: &str,
    body: Option<Value>,
) -> Result<Response, ApiError> {
    let mut request = jobs::upstream(app, job, method, path);
    if let Some(body) = body {
        request = request.json(&body);
    }
    let upstream = request.send().await.map_err(|error| {
        tracing::warn!("ComfyUI: {}", error.without_url());
        unreachable()
    })?;
    passed_on(upstream, &job.backend_id)
}

/// Queues a prompt. It holds a slot until it was executed.
async fn prompt(visit: Visit, body: &[u8]) -> Result<Response, ApiError> {
    if *visit.app.shutdown.borrow() {
        return Err(shutdown_error());
    }
    let mut body = object(body)?;
    // They would put the prompt before those of others.
    body.remove("front");
    body.remove("number");
    // The events of a prompt without a client go to everyone who is connected.
    let has_client = body
        .get("client_id")
        .and_then(Value::as_str)
        .is_some_and(|id| !id.is_empty());
    if !has_client {
        body.insert("client_id".to_owned(), new_id("llama-lb-").into());
    }
    if let Some(id) = body.get("prompt_id").and_then(Value::as_str) {
        let is_taken = visit.app.db.is_media_job(id).await;
        if is_taken.map_err(|error| database(&error))? {
            return Err(ApiError::BadRequest(
                "this prompt_id was already used".into(),
            ));
        }
    }
    // As for videos: once it is sent, it has to be noted, also when the client has left.
    let (_connected, client) = watch::channel(());
    let task = tokio::spawn(start(visit, body, client));
    task.await.unwrap_or_else(|error| {
        tracing::error!("queueing a prompt: {error}");
        Err(ApiError::Unavailable(
            "the prompt could not be queued".into(),
        ))
    })
}

async fn start(
    visit: Visit,
    body: Map<String, Value>,
    client: Client,
) -> Result<Response, ApiError> {
    let Visit {
        app, caller, home, ..
    } = &visit;
    let mut recording = Recording::new(&app.metrics, &caller.key.id, ENDPOINT.api);
    recording.requested_model(&visit.model);
    let model = model_named(caller, Some(&visit.model))?;
    let plan = Plan::new(
        &caller.snapshot,
        &caller.key,
        model,
        ENDPOINT.api,
        ENDPOINT.kind,
        None,
    )
    .with_pinned_backend(home.id.clone())
    .waiting_like_a_session();
    let mut client = Some(client);
    let choice = tokio::select! {
        biased;
        () = media::gone(&mut client) => {
            // Unfinished, it is recorded as a client that left.
            drop(recording);
            return Err(ApiError::BadRequest("the client disconnected".to_owned()));
        }
        choice = plan.next() => choice,
    };
    let Some(choice) = choice else {
        let error = if plan.is_only_full() {
            ApiError::Busy
        } else {
            unavailable(model)
        };
        return Err(media::refused(recording, error));
    };
    recording.sent_to(&home.id, &visit.model, RouteKind::Primary);
    let sent = if visit.is_emulated() {
        emulated::queue(&visit, &body).await
    } else {
        let sent = visit.send(Method::POST, "/api/prompt", |r| r.json(&body));
        sent.await.map(|sent| (sent, json!({"status": "pending"})))
    };
    let (upstream, state) = match sent {
        Ok((upstream, state)) if upstream.status().is_success() => (upstream, state),
        // Usually the workflow is not valid, and the answer says why.
        Ok((upstream, _)) => return Ok(media::respond(upstream, choice.slot, recording)),
        Err(error) => return Err(media::refused(recording, error)),
    };
    recording.record.status = upstream.status().as_u16();
    let mut response = head(&upstream, &home.id, RouteKind::Primary);
    let bytes = to_bytes(Body::from_stream(upstream.bytes_stream()), MAX_ANSWER)
        .await
        .unwrap_or_default();
    let answer: Value = serde_json::from_slice(&bytes).unwrap_or_default();
    let Some(id) = answer["prompt_id"].as_str().filter(|id| is_plain(id)) else {
        return Err(media::refused(recording, unreachable()));
    };
    let job = MediaJob {
        id: id.to_owned(),
        kind: COMFYUI.to_owned(),
        api_key_id: caller.key.id.clone(),
        backend_id: home.id.clone(),
        backend_base_url: home.base_url.clone(),
        requested_model: visit.model.clone(),
        session: visit.session.clone(),
        job: state.into(),
        created_at: now_ms(),
        finished_at: None,
        engine: home.engine.as_str().to_owned(),
    };
    if let Err(error) = app.db.add_media_job(&job).await {
        let error = database(&error);
        // Nobody could ask for it.
        let _ = cancel(app, &job).await;
        return Err(media::refused(recording, error));
    }
    *response.body_mut() = Body::from(bytes);
    jobs::track(app, job, Some(choice.slot), recording);
    Ok(response)
}

/// The ids of queue entries, which are lists with the id in second place.
fn queue_ids(entries: &Value) -> Vec<String> {
    let entries = entries.as_array().into_iter().flatten();
    entries
        .filter_map(|entry| entry[1].as_str().map(str::to_owned))
        .collect()
}

async fn queue(visit: &Visit) -> Result<Response, ApiError> {
    let mut queue = visit.read("/api/queue", &[]).await?;
    for part in ["queue_running", "queue_pending"] {
        let own = visit.own_ids(&queue_ids(&queue[part])).await?;
        if let Some(entries) = queue[part].as_array_mut() {
            entries.retain(|entry| entry[1].as_str().is_some_and(|id| own.contains(id)));
        }
    }
    Ok(Json(queue).into_response())
}

/// Asks the servers of all given prompts, and answers as `ComfyUI` does. `removed_as` is how a prompt
/// ended that is unknown afterwards.
async fn for_each(
    visit: &Visit,
    jobs: Vec<MediaJob>,
    path: &str,
    removed_as: Option<&'static str>,
    body: impl Fn(&str) -> Value + Send + Sync,
) -> Result<Response, ApiError> {
    for job in jobs {
        if let Some(status) = removed_as {
            visit.app.jobs.removing(&job.id, status);
        }
        ask(&visit.app, &job, Method::POST, path, Some(body(&job.id))).await?;
    }
    Ok(StatusCode::OK.into_response())
}

/// The prompts named in `delete`, and with `clear` all of the caller that `all` finds.
async fn selected(
    visit: &Visit,
    body: &Map<String, Value>,
    all: impl Future<Output = Result<Vec<MediaJob>, ApiError>> + Send,
) -> Result<Vec<MediaJob>, ApiError> {
    let mut jobs = visit.own(&strings(body, "delete")).await?;
    if body.get("clear") == Some(&Value::Bool(true)) {
        jobs.extend(all.await?);
    }
    Ok(jobs)
}

async fn change_queue(visit: &Visit, body: &Map<String, Value>) -> Result<Response, ApiError> {
    let jobs = selected(visit, body, visit.queued("queue_pending")).await?;
    for_each(
        visit,
        jobs,
        "/api/queue",
        Some("cancelled"),
        |id| json!({"delete": [id]}),
    )
    .await
}

async fn interrupt(visit: &Visit, body: &Map<String, Value>) -> Result<Response, ApiError> {
    let jobs = match body.get("prompt_id").and_then(Value::as_str) {
        Some(id) => visit.own(&[id.to_owned()]).await?,
        None => visit.queued("queue_running").await?,
    };
    for_each(
        visit,
        jobs,
        "/api/interrupt",
        None,
        |id| json!({"prompt_id": id}),
    )
    .await
}

async fn change_history(visit: &Visit, body: &Map<String, Value>) -> Result<Response, ApiError> {
    let all = async {
        let history = visit.read("/api/history", &[]).await?;
        visit.own(&keys(&history)).await
    };
    let jobs = selected(visit, body, all).await?;
    for_each(
        visit,
        jobs,
        "/api/history",
        Some("completed"),
        |id| json!({"delete": [id]}),
    )
    .await
}

fn keys(object: &Value) -> Vec<String> {
    let object = object.as_object().into_iter().flatten();
    object.map(|(key, _)| key.clone()).collect()
}

/// A number in a query. Clients leave out what they do not need.
fn number(query: &[(String, String)], name: &str) -> Option<usize> {
    let (_, value) = query.iter().find(|(key, _)| key == name)?;
    value.parse().ok()
}

async fn history(visit: &Visit, query: Option<&str>) -> Result<Response, ApiError> {
    // Limits apply to what is left after the prompts of others were taken out.
    let history = visit.read("/api/history", &[]).await?;
    let own = visit.own_ids(&keys(&history)).await?;
    let Value::Object(mut history) = history else {
        return Err(unreachable());
    };
    history.retain(|id, _| own.contains(id));
    let query = pairs(query);
    let max = number(&query, "max_items").unwrap_or(usize::MAX);
    // Without an offset, ComfyUI gives the newest, which are last.
    let offset = number(&query, "offset").unwrap_or_else(|| history.len().saturating_sub(max));
    let page: Map<_, _> = history.into_iter().skip(offset).take(max).collect();
    Ok(Json(page).into_response())
}

async fn list_jobs(visit: &Visit, query: Option<&str>) -> Result<Response, ApiError> {
    let query = pairs(query);
    let is_page = |name: &str| matches!(name, "limit" | "offset");
    let filter: Vec<_> = query
        .iter()
        .filter(|(name, _)| !is_page(name))
        .cloned()
        .collect();
    let mut answer = visit.read("/api/jobs", &filter).await?;
    let Some(jobs) = answer["jobs"].as_array_mut() else {
        return Err(unreachable());
    };
    let id = |job: &Value| job["id"].as_str().map(str::to_owned);
    let own = visit
        .own_ids(&jobs.iter().filter_map(id).collect::<Vec<_>>())
        .await?;
    jobs.retain(|job| id(job).is_some_and(|id| own.contains(&id)));
    let total = jobs.len();
    let offset = number(&query, "offset").unwrap_or(0);
    let limit = number(&query, "limit");
    let page: Vec<_> = std::mem::take(jobs)
        .into_iter()
        .skip(offset)
        .take(limit.unwrap_or(usize::MAX))
        .collect();
    let has_more = offset + page.len() < total;
    Ok(Json(json!({
        "jobs": page,
        "pagination": {"offset": offset, "limit": limit, "total": total, "has_more": has_more},
    }))
    .into_response())
}

async fn cancel(app: &App, job: &MediaJob) -> Result<bool, ApiError> {
    if jobs::is_wan2gp(job) {
        return emulated::cancel(app, job).await;
    }
    let path = format!("/api/jobs/{}/cancel", job.id);
    app.jobs.removing(&job.id, "cancelled");
    let response = ask(app, job, Method::POST, &path, None).await?;
    let bytes = to_bytes(response.into_body(), MAX_ANSWER).await;
    let answer: Value = serde_json::from_slice(&bytes.unwrap_or_default()).unwrap_or_default();
    Ok(answer["cancelled"] == true)
}

/// Prompts of others are treated like unknown ones, which are no error for `ComfyUI`.
async fn cancel_jobs(visit: &Visit, ids: &[String]) -> Result<Response, ApiError> {
    let mut cancelled = false;
    for job in visit.own(ids).await? {
        cancelled |= cancel(&visit.app, &job).await?;
    }
    Ok(Json(json!({"cancelled": cancelled})).into_response())
}

type Upstream = WebSocketStream<MaybeTlsStream<TcpStream>>;

/// Progress and previews of a client's prompts.
pub async fn socket(
    State(app): State<Arc<App>>,
    Path(model): Path<String>,
    OriginalUri(uri): OriginalUri,
    headers: HeaderMap,
    upgrade: WebSocketUpgrade,
) -> Response {
    let result = async {
        let visit = Visit::new(&app, &headers, &model).await?;
        let shutdown = app.shutdown.subscribe();
        if visit.is_emulated() {
            let mut query = pairs(uri.query()).into_iter();
            let id = query.find(|(name, id)| name == "clientId" && !id.is_empty());
            let id = id.map(|(_, id)| id);
            return Ok(
                upgrade.on_upgrade(move |client| emulated::events(client, visit, id, shutdown))
            );
        }
        let upstream = connect(&visit.home, uri.query()).await?;
        Ok(upgrade.on_upgrade(move |client| relay(client, upstream, shutdown)))
    };
    result
        .await
        .unwrap_or_else(|error: ApiError| error.response(Api::ComfyUi))
}

async fn connect(home: &Backend, query: Option<&str>) -> Result<Upstream, ApiError> {
    let mut url = url(home, "/ws")?;
    url.set_query(query);
    // http becomes ws, and https becomes wss.
    let url = url.as_str().replacen("http", "ws", 1);
    let failed = |error: tungstenite::Error| {
        tracing::warn!(to = home.id, "WebSocket: {error}");
        unreachable()
    };
    let mut request = url.into_client_request().map_err(failed)?;
    if let Some(key) = &home.api_key {
        let value = HeaderValue::from_str(&format!("Bearer {}", key.expose()));
        let value = value.map_err(|_| unreachable())?;
        request.headers_mut().insert(header::AUTHORIZATION, value);
    }
    let connected =
        tokio::time::timeout(std::time::Duration::from_secs(10), connect_async(request));
    let connected = connected.await.map_err(|_| unreachable())?;
    Ok(connected.map_err(failed)?.0)
}

/// Passes messages on until one side ends. The client connects again then, if needed to another
/// server.
async fn relay(mut client: WebSocket, mut upstream: Upstream, mut shutdown: watch::Receiver<bool>) {
    loop {
        tokio::select! {
            message = client.recv() => {
                let message = match message {
                    Some(Ok(ws::Message::Text(text))) => tungstenite::Message::text(text.as_str()),
                    Some(Ok(ws::Message::Binary(bytes))) => tungstenite::Message::Binary(bytes),
                    // Each side answers its own pings.
                    Some(Ok(ws::Message::Ping(_) | ws::Message::Pong(_))) => continue,
                    Some(Ok(ws::Message::Close(_)) | Err(_)) | None => break,
                };
                if upstream.send(message).await.is_err() {
                    break;
                }
            }
            message = upstream.next() => {
                let message = match message {
                    Some(Ok(tungstenite::Message::Text(text))) => {
                        ws::Message::Text(text.as_str().into())
                    }
                    Some(Ok(tungstenite::Message::Binary(bytes))) => ws::Message::Binary(bytes),
                    Some(Ok(tungstenite::Message::Close(_)) | Err(_)) | None => break,
                    Some(Ok(_)) => continue,
                };
                if client.send(message).await.is_err() {
                    break;
                }
            }
            () = async { let _ = shutdown.wait_for(|stop| *stop).await; } => break,
        }
    }
    let _ = client.send(ws::Message::Close(None)).await;
    let _ = upstream.close(None).await;
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;
    use crate::{
        auth::api_key,
        config::{Config, Engine},
        testing::{ComfyMock, KEY, Mock, TestServer, eventually},
    };

    const OTHER: &str = "other";
    const PREFIX: &str = "/comfyui/default";

    /// a1 and a2 are `ComfyUI` servers for two API keys.
    async fn server(urls: [String; 2], edit: impl FnOnce(&mut Config)) -> TestServer {
        TestServer::start(|c| {
            for (backend, url) in c.backends.iter_mut().zip(urls) {
                backend.base_url = url;
                backend.engine = Engine::ComfyUi;
                backend.slots = 4;
            }
            let mut other = c.api_keys[0].clone();
            other.id = OTHER.into();
            other.key_sha256 = api_key::hash(OTHER);
            c.api_keys.push(other);
            edit(c);
        })
        .await
    }

    /// One `ComfyUI` server, which both keys share.
    async fn shared(edit: impl FnOnce(&mut Config)) -> (ComfyMock, TestServer) {
        let mock = ComfyMock::start().await;
        let urls = [mock.url(), mock.url()];
        let server = server(urls, |c| {
            c.backends.remove(1);
            edit(c);
        });
        let server = server.await;
        (mock, server)
    }

    async fn send(server: &TestServer, key: &str, line: &str, body: Value) -> reqwest::Response {
        let (method, path) = line.split_once(' ').unwrap();
        let url = server.url(&format!("{PREFIX}{path}"));
        let request = server.http.request(method.parse().unwrap(), url);
        let request = if body.is_null() {
            request
        } else {
            request.json(&body)
        };
        request.bearer_auth(key).send().await.unwrap()
    }

    async fn read(server: &TestServer, key: &str, path: &str) -> Value {
        let response = send(server, key, &format!("GET {path}"), Value::Null).await;
        assert_eq!(response.status(), 200, "{path}");
        response.json().await.unwrap()
    }

    async fn prompt(server: &TestServer, key: &str) -> String {
        let body = json!({"prompt": {}, "client_id": key});
        let response = send(server, key, "POST /prompt", body).await;
        assert_eq!(response.status(), 200);
        let answer: Value = response.json().await.unwrap();
        answer["prompt_id"].as_str().unwrap().to_owned()
    }

    fn queued(queue: &Value) -> (Vec<String>, Vec<String>) {
        (
            queue_ids(&queue["queue_running"]),
            queue_ids(&queue["queue_pending"]),
        )
    }

    #[tokio::test]
    async fn a_prompt_holds_a_slot_until_it_was_executed() {
        let (mock, server) = shared(|_| {}).await;
        for (end, status, error) in [
            ("completed", 200, None),
            ("failed", 500, Some("out of memory")),
        ] {
            let id = prompt(&server, KEY).await;
            tokio::time::sleep(Duration::from_millis(60)).await;
            assert_eq!(server.in_flight(), 1);
            mock.change(&id, end);
            eventually(|| server.in_flight() == 0).await;
            eventually(|| server.app.jobs.latest(&id).is_none()).await;
            let record = server.app.metrics.recent("a1").pop().unwrap();
            assert_eq!((record.api, record.status), (Api::ComfyUi, status));
            assert_eq!(record.error.as_deref(), error);
        }
    }

    #[tokio::test]
    async fn a_wrong_workflow_is_answered_by_comfyui() {
        let (_mock, server) = shared(|_| {}).await;
        let response = send(&server, KEY, "POST /api/prompt", json!({"x": 1})).await;
        assert_eq!(response.status(), 400);
        let answer: Value = response.json().await.unwrap();
        assert_eq!(answer["error"]["type"], "no_prompt");
        eventually(|| server.in_flight() == 0).await;
        let response = send(&server, KEY, "POST /prompt", json!([])).await;
        assert_eq!(response.status(), 400);
        let answer: Value = response.json().await.unwrap();
        assert_eq!(answer["node_errors"], json!({}));
    }

    #[tokio::test]
    async fn prompts_cannot_jump_the_queue_or_reuse_an_id() {
        let (mock, server) = shared(|_| {}).await;
        let id = "0b0f3c4e-7a3e-4c43-9d2a-0d7a1f1f6d11";
        let body = json!({"prompt": {}, "prompt_id": id, "front": true, "number": -5});
        let first = send(&server, KEY, "POST /prompt", body.clone()).await;
        assert_eq!(first.status(), 200);
        let seen: Value = serde_json::from_slice(&mock.requests()[0].body).unwrap();
        assert_eq!(seen["front"], Value::Null);
        assert_eq!(seen["number"], Value::Null);
        assert!(seen["client_id"].as_str().unwrap().starts_with("llama-lb-"));
        let second = send(&server, OTHER, "POST /prompt", body).await;
        assert_eq!(second.status(), 400);
        assert_eq!(mock.prompts().len(), 1);
    }

    #[tokio::test]
    async fn prompts_of_other_keys_are_hidden() {
        let (mock, server) = shared(|_| {}).await;
        let mine = prompt(&server, KEY).await;
        let foreign = prompt(&server, OTHER).await;
        let queue = read(&server, KEY, "/queue").await;
        assert_eq!(queued(&queue), (vec![], vec![mine.clone()]));
        let jobs = read(&server, KEY, "/api/jobs?limit=1").await;
        assert_eq!(jobs["jobs"], json!([{"id": mine, "status": "pending"}]));
        assert_eq!(jobs["pagination"]["total"], 1);
        assert_eq!(jobs["pagination"]["has_more"], false);
        let own = read(&server, KEY, &format!("/api/jobs/{mine}")).await;
        assert_eq!(own["id"], json!(mine));
        let path = format!("GET /api/jobs/{foreign}");
        assert_eq!(send(&server, KEY, &path, Value::Null).await.status(), 404);

        mock.change(&mine, "completed");
        mock.change(&foreign, "completed");
        let history = read(&server, KEY, "/history?max_items=1").await;
        assert_eq!(keys(&history), std::slice::from_ref(&mine));
        let history = read(&server, KEY, &format!("/history/{mine}")).await;
        assert_eq!(keys(&history), std::slice::from_ref(&mine));
        let history = read(&server, KEY, &format!("/history/{foreign}")).await;
        assert_eq!(history, json!({}));

        send(&server, KEY, "POST /history", json!({"clear": true})).await;
        assert_eq!(mock.prompts(), [(foreign, "completed")]);
    }

    #[tokio::test]
    async fn prompts_of_other_keys_cannot_be_stopped() {
        let (mock, server) = shared(|_| {}).await;
        let foreign = [prompt(&server, OTHER).await, prompt(&server, OTHER).await];
        mock.change(&foreign[0], "in_progress");
        let all = mock.prompts();
        for (line, body) in [
            ("POST /interrupt", json!({})),
            ("POST /interrupt", Value::Null),
            ("POST /interrupt", json!({"prompt_id": foreign[0]})),
            ("POST /queue", json!({"clear": true, "delete": foreign})),
            ("POST /api/jobs/cancel", json!({"job_ids": foreign})),
            (
                &format!("POST /api/jobs/{}/cancel", foreign[1]),
                Value::Null,
            ),
        ] {
            let response = send(&server, KEY, line, body).await;
            assert_eq!(response.status(), 200, "{line}");
            assert_eq!(mock.prompts(), all, "{line}");
        }
    }

    #[tokio::test]
    async fn own_prompts_can_be_stopped() {
        let (mock, server) = shared(|_| {}).await;
        for (status, line, body) in [
            ("in_progress", "POST /interrupt", json!({})),
            ("pending", "POST /queue", json!({"clear": true})),
            ("pending", "POST /api/jobs/ID/cancel", Value::Null),
        ] {
            let id = prompt(&server, KEY).await;
            mock.change(&id, status);
            let line = line.replace("ID", &id);
            assert_eq!(send(&server, KEY, &line, body).await.status(), 200);
            eventually(|| server.in_flight() == 0).await;
            eventually(|| server.app.jobs.latest(&id).is_none()).await;
            let record = server.app.metrics.recent("a1").pop().unwrap();
            assert_eq!(record.status, 499, "{line}");
            assert_eq!(record.error.as_deref(), Some("the job was cancelled"));
        }
    }

    #[tokio::test]
    async fn a_session_stays_on_one_server() {
        let mocks = [ComfyMock::start().await, ComfyMock::start().await];
        let server = server([mocks[0].url(), mocks[1].url()], |_| {}).await;
        let upload = async |key: &str| {
            let response = send(&server, key, "POST /upload/image", json!("picture")).await;
            assert_eq!(response.status(), 200);
            assert_eq!(response.headers()["content-type"], "image/png");
            assert_eq!(response.text().await.unwrap(), "\"picture\"");
        };
        let uploads = || {
            let count = |mock: &ComfyMock| {
                let requests = mock.requests();
                let uploads = requests.iter().filter(|r| r.line == "POST /upload/image");
                uploads.count()
            };
            [count(&mocks[0]), count(&mocks[1])]
        };
        for key in [KEY, KEY, OTHER, KEY, OTHER] {
            upload(key).await;
        }
        let mut counts = uploads();
        // The second key took the other server.
        let mine = usize::from(counts[1] == 3);
        counts.sort_unstable();
        assert_eq!(counts, [2, 3]);
        let id = prompt(&server, KEY).await;
        assert_eq!(mocks[mine].prompts()[0].0, id);
    }

    #[tokio::test]
    async fn a_session_returns_to_its_server_after_a_restart() {
        let mocks = [ComfyMock::start().await, ComfyMock::start().await];
        let server = server([mocks[0].url(), mocks[1].url()], |_| {}).await;
        // Without this prompt from before the restart, it would be a1.
        let api_key_id = server.app.live.snapshot().config().api_keys[0].id.clone();
        let job = MediaJob {
            id: "before".into(),
            kind: COMFYUI.into(),
            api_key_id,
            backend_id: "a2".into(),
            backend_base_url: mocks[1].url(),
            requested_model: "model-a".into(),
            session: String::new(),
            job: json!({"status": "completed"}).into(),
            created_at: now_ms(),
            finished_at: Some(now_ms()),
            engine: String::new(),
        };
        server.app.db.add_media_job(&job).await.unwrap();
        prompt(&server, OTHER).await;
        prompt(&server, KEY).await;
        assert_eq!(mocks[0].prompts().len(), 1);
        assert_eq!(mocks[1].prompts().len(), 1);
    }

    #[tokio::test]
    async fn unknown_paths_are_refused() {
        let (mock, server) = shared(|c| c.comfyui.allowed_paths = vec!["/api/etn/".into()]).await;
        for line in [
            "POST /free",
            "GET /",
            "GET /internal/logs",
            "GET /userdata/x",
            "POST /api/manager/queue/install",
            "GET /customnode/getlist",
            "DELETE /queue",
            "GET /api/etn/%2e%2e/free",
            "GET /api/etn/..%2f..%2ffree",
            "GET /object_info/..",
            "GET /object_info/a%2fb",
        ] {
            let status = send(&server, KEY, line, Value::Null).await.status();
            assert!(status == 403 || status == 404, "{line}: {status}");
        }
        assert_eq!(mock.requests().len(), 0);
        for line in [
            "GET /api/etn/model_info/x",
            "PUT /api/etn/image/1",
            "GET /object_info/KSampler",
            "GET /system_stats",
            "GET /view?filename=a%20b.png&type=output",
        ] {
            assert_eq!(send(&server, KEY, line, Value::Null).await.status(), 200);
        }
        let lines: Vec<_> = mock.requests().into_iter().map(|r| r.line).collect();
        assert_eq!(lines[1], "PUT /etn/image/1");
        assert_eq!(lines[4], "GET /view?filename=a+b.png&type=output");
        // The client's key is not for the backend, which has its own.
        let sent = &mock.requests()[0].headers["authorization"];
        assert_eq!(sent, "Bearer backend-key-0123456789");
    }

    #[tokio::test]
    async fn messages_are_relayed_both_ways() {
        let (mock, server) = shared(|_| {}).await;
        let address = |key: &str| {
            let url = server.url(&format!("{PREFIX}/ws?clientId=c1"));
            url.replacen("http://", &format!("ws://comfy:{key}@"), 1)
        };
        let connect = async |key: &str| {
            let url = Url::parse(&address(key)).unwrap();
            let mut request = url.as_str().into_client_request().unwrap();
            let value = HeaderValue::from_str(&format!("Bearer {key}")).unwrap();
            request.headers_mut().insert(header::AUTHORIZATION, value);
            connect_async(request).await
        };
        assert!(connect("wrong").await.is_err());
        let (mut socket, _) = connect(KEY).await.unwrap();
        let hello = socket.next().await.unwrap().unwrap();
        assert_eq!(hello.to_text().unwrap(), "clientId=c1");
        for message in [
            tungstenite::Message::text("flags"),
            tungstenite::Message::binary(vec![0, 1, 255]),
        ] {
            socket.send(message.clone()).await.unwrap();
            assert_eq!(socket.next().await.unwrap().unwrap(), message);
        }
        let sent = &mock.requests()[0].headers["authorization"];
        assert_eq!(sent, "Bearer backend-key-0123456789");
        server.app.shutdown.send_replace(true);
        let end = socket.next().await.unwrap().unwrap();
        assert!(end.is_close(), "{end:?}");
    }

    #[tokio::test]
    async fn the_name_is_not_listed_as_a_model() {
        let cloud = Mock::start().await;
        let url = cloud.url();
        let (_mock, server) = shared(|c| c.openrouter.base_url = format!("{url}/v1")).await;
        let models: Value = server.get("/v1/models").await.json().await.unwrap();
        assert!(!models.to_string().contains("model-a"), "{models}");
        let body = json!({"model": "default", "messages": []});
        let chat = server.post("/v1/chat/completions", &body).await;
        assert_eq!(chat.headers()["x-llama-lb-target"], "openrouter:personal");
    }
}
