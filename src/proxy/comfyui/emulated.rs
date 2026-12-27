//! A `ComfyUI` server that does not exist: `WanGP` executes the workflows, and llama-lb answers for
//! the rest of the API from what it knows about the jobs.

use std::collections::{HashMap, HashSet};

use axum::{
    Json,
    body::{Body, Bytes},
    extract::ws::{Message, WebSocket},
    http::{HeaderMap, Method, StatusCode, header},
    response::{IntoResponse, Response},
};
use serde_json::{Map, Value, json};
use tokio::sync::{broadcast::error::RecvError, watch};

use super::{
    Action, ENDPOINT, Visit, cancel_jobs, database,
    nodes::{self, Names},
    number, object, pairs, passed_on, strings, unreachable,
    workflow::{self, Server},
};
use crate::{
    db::{COMFYUI, JobPage, MediaJob, now_ms},
    error::ApiError,
    jobs,
    proxy::{
        mcp::{Picture, content_type},
        media::MediaBody,
        videos::{is_plain, state},
        wan2gp,
    },
    state::App,
};

/// The version of `ComfyUI` whose API this is.
const VERSION: &str = "0.6.0";
/// The longest id the plugin takes, with room for the numbers of the files.
const MAX_ID: usize = 90;
/// How many prompts of a key the history has, as many as fit into an answer.
const MAX_HISTORY: u32 = 200;
/// The folders of model files. Each has the one model, or its `LoRA`s.
const FOLDERS: [&str; 7] = [
    "checkpoints",
    "diffusion_models",
    "unet",
    "text_encoders",
    "clip",
    "vae",
    "loras",
];

pub async fn handle(
    visit: &Visit,
    action: Action<'_>,
    path: &str,
    query: Option<&str>,
    headers: &HeaderMap,
    body: Bytes,
) -> Result<Response, ApiError> {
    let query = pairs(query);
    let answer = match action {
        Action::Pass => return other(visit, path, &query, headers, body).await,
        // Handled together with those for real servers.
        Action::Prompt => return Err(unreachable()),
        Action::Queue => {
            let states = states(visit).await?;
            let entries = |status: &str| -> Vec<_> {
                let states = states.iter().filter(|state| status_of(state) == status);
                states.map(entry).collect()
            };
            json!({"queue_running": entries("in_progress"), "queue_pending": entries("pending")})
        }
        Action::ChangeQueue => {
            cancel_selected(visit, &object(&body)?, "pending").await?;
            return Ok(StatusCode::OK.into_response());
        }
        Action::Interrupt => {
            let body = object(&body).unwrap_or_default();
            let wanted = body
                .get("prompt_id")
                .map_or_else(|| json!({"clear": true}), |id| json!({"delete": [id]}));
            let wanted = wanted.as_object().cloned().unwrap_or_default();
            cancel_selected(visit, &wanted, "in_progress").await?;
            return Ok(StatusCode::OK.into_response());
        }
        Action::History => history(visit, &query).await?,
        Action::HistoryOf(id) => {
            let state = own_state(visit, id).await?.filter(jobs::has_ended);
            let entry = state.map(|state| (id.to_owned(), history_entry(&state)));
            entry.into_iter().collect::<Map<_, _>>().into()
        }
        Action::ChangeHistory => {
            change_history(visit, &object(&body)?).await?;
            return Ok(StatusCode::OK.into_response());
        }
        Action::Jobs => list(visit, &query).await?,
        Action::Job(id) => {
            let Some(state) = own_state(visit, id).await? else {
                let error = json!({"error": "Job not found"});
                return Ok((StatusCode::NOT_FOUND, Json(error)).into_response());
            };
            let mut job = describe(&state);
            job["outputs"] = outputs(&state);
            job["workflow"] = json!({"prompt": state["prompt"], "extra_data": {}});
            job
        }
        Action::CancelJob(id) => return cancel_jobs(visit, &[id.to_owned()]).await,
        Action::CancelJobs => {
            return cancel_jobs(visit, &strings(&object(&body)?, "job_ids")).await;
        }
    };
    Ok(Json(answer).into_response())
}

/// What needs no prompt.
async fn other(
    visit: &Visit,
    path: &str,
    query: &[(String, String)],
    headers: &HeaderMap,
    body: Bytes,
) -> Result<Response, ApiError> {
    let segments: Vec<_> = path.trim_start_matches('/').split('/').collect();
    let answer = match segments.strip_prefix(&["api"]).unwrap_or(&segments) {
        ["prompt"] => json!({"exec_info": {"queue_remaining": remaining(visit)}}),
        ["object_info"] => nodes::describe_all(&card(visit).await?.0).into(),
        ["object_info", name] => {
            let names = card(visit).await?.0;
            let node = nodes::find(name).map(|node| ((*name).to_owned(), node.describe(&names)));
            node.into_iter().collect::<Map<_, _>>().into()
        }
        ["models"] => json!(FOLDERS),
        ["models", "loras"] => json!(card(visit).await?.0.loras),
        ["models", folder] if FOLDERS.contains(folder) => json!([model_name(visit)]),
        ["embeddings"] => json!([]),
        ["system_stats"] => json!({
            "system": {
                "os": "posix",
                "comfyui_version": VERSION,
                "python_version": "",
                "pytorch_version": "",
                "embedded_python": false,
                "argv": [],
            },
            "devices": [],
        }),
        ["features"] => json!({
            "supports_preview_metadata": false,
            "max_upload_size": visit.caller.snapshot.config().server.max_body_mb << 20,
        }),
        ["view"] => return view(visit, query, headers).await,
        ["upload", "image"] => return upload(visit, headers, body).await,
        ["upload", "mask"] => {
            return Err(ApiError::BadRequest("WanGP takes no masks here".to_owned()));
        }
        _ => return Ok(StatusCode::NOT_FOUND.into_response()),
    };
    Ok(Json(answer).into_response())
}

fn model_name(visit: &Visit) -> &str {
    let home = &visit.home;
    home.upstream_model.as_ref().unwrap_or(&home.model)
}

/// The names of the model and its `LoRA`s, and what it can do.
async fn card(visit: &Visit) -> Result<(Names, Value), ApiError> {
    let model = model_name(visit);
    let card = visit.read(&format!("/models/{model}"), &[]).await;
    let mut card = card.map_err(|_| {
        ApiError::Unavailable("WanGP does not answer, or does not have the model".to_owned())
    })?;
    let loras = card["loras"].as_array().into_iter().flatten();
    let names = Names {
        model: model.to_owned(),
        loras: loras
            .filter_map(|name| name.as_str().map(str::to_owned))
            .collect(),
    };
    Ok((names, card["capabilities"].take()))
}

/// Queues a prompt. Returns the answer for the client, and how the job is noted.
pub async fn queue(
    visit: &Visit,
    body: &Map<String, Value>,
) -> Result<(reqwest::Response, Value), ApiError> {
    let id = match body.get("prompt_id") {
        None | Some(Value::Null) => new_id(),
        Some(id) => id
            .as_str()
            .filter(|id| is_plain(id) && id.len() <= MAX_ID)
            .map(str::to_owned)
            .ok_or_else(|| ApiError::BadRequest("the prompt_id is not a UUID".to_owned()))?,
    };
    let (names, capabilities) = card(visit).await?;
    let picture = |name: &str| input(visit, name).map(|picture| picture.data);
    let server = Server {
        names,
        capabilities,
        picture: &picture,
    };
    let prompt = body.get("prompt").unwrap_or(&Value::Null);
    let workflow = match workflow::translate(prompt, &server) {
        Ok(workflow) => workflow,
        Err(refusal) => {
            return Ok((
                wan2gp::answer(StatusCode::BAD_REQUEST, &refusal),
                Value::Null,
            ));
        }
    };
    let sent = wan2gp::queue(&visit.app, &visit.home, ENDPOINT, &id, &workflow.task).await;
    let (response, cancel) = sent.map_err(|error| {
        tracing::warn!(to = visit.home.id, "request failed: {error}");
        unreachable()
    })?;
    let status = response.status();
    if !status.is_success() {
        let message = wan2gp::message(response).await;
        let refusal = json!({
            "error": {"type": "invalid_prompt", "message": message, "details": "", "extra_info": {}},
            "node_errors": {},
        });
        return Ok((wan2gp::answer(status, &refusal), Value::Null));
    }
    // From here on, the caller follows it.
    cancel.disarm();
    let number = now_ms();
    let state = json!({
        "status": "queued",
        "id": id,
        "api_key_id": visit.caller.key.id,
        "model": visit.model,
        "client_id": body.get("client_id"),
        "number": number,
        "prompt": prompt,
        "nodes": workflow.nodes,
        "sampler": workflow.sampler,
    });
    let answer = json!({"prompt_id": id, "number": number, "node_errors": {}});
    Ok((wan2gp::answer(StatusCode::OK, &answer), state))
}

/// A UUID, which clients expect.
/// An id as `ComfyUI` makes and accepts them.
pub fn new_id() -> String {
    let id = format!("{:032x}", rand::random::<u128>());
    let parts = [&id[..8], &id[8..12], &id[12..16], &id[16..20], &id[20..]];
    parts.join("-")
}

/// Stops a job. Returns whether it was still running.
pub async fn cancel(app: &App, job: &MediaJob) -> Result<bool, ApiError> {
    if jobs::has_ended(&state(app, job.clone()).await?) {
        return Ok(false);
    }
    remove(app, job).await
}

/// Cancels a job in the plugin, or makes it forget one that has ended.
async fn remove(app: &App, job: &MediaJob) -> Result<bool, ApiError> {
    let request = jobs::upstream(app, job, Method::DELETE, &format!("/jobs/{}", job.id));
    let answer = request.send().await.map_err(|error| {
        tracing::warn!("WanGP: {}", error.without_url());
        unreachable()
    })?;
    Ok(answer.status().is_success())
}

/// The caller's prompts for this model, oldest first.
async fn own_jobs(visit: &Visit) -> Result<Vec<MediaJob>, ApiError> {
    let page = JobPage {
        after: None,
        oldest_first: false,
        limit: MAX_HISTORY,
    };
    let jobs = visit
        .app
        .db
        .media_jobs(&visit.caller.key.id, COMFYUI, page)
        .await;
    let mut jobs = jobs.map_err(|error| database(&error))?;
    jobs.retain(|job| jobs::is_wan2gp(job) && job.requested_model == visit.model);
    jobs.reverse();
    Ok(jobs)
}

async fn states(visit: &Visit) -> Result<Vec<Value>, ApiError> {
    let mut states = Vec::new();
    for job in own_jobs(visit).await? {
        states.push(state(&visit.app, job).await?);
    }
    Ok(states)
}

async fn own_state(visit: &Visit, id: &str) -> Result<Option<Value>, ApiError> {
    match visit.own_job(id).await?.filter(jobs::is_wan2gp) {
        Some(job) => Ok(Some(state(&visit.app, job).await?)),
        None => Ok(None),
    }
}

/// How many prompts of the caller have not ended.
fn remaining(visit: &Visit) -> usize {
    let is_own = |state: &Value| belongs_to(state, &visit.caller.key.id, &visit.model);
    let states = visit.app.jobs.states(is_own);
    states
        .iter()
        .filter(|state| !jobs::has_ended(state))
        .count()
}

fn belongs_to(state: &Value, api_key_id: &str, model: &str) -> bool {
    state["api_key_id"] == api_key_id && state["model"] == model
}

/// The status in the words of `ComfyUI`.
fn status_of(state: &Value) -> &str {
    match state["status"].as_str() {
        Some("queued") | None => "pending",
        Some(status) => status,
    }
}

/// Cancels the prompts named in `delete`, and with `clear` all with the given status.
async fn cancel_selected(
    visit: &Visit,
    body: &Map<String, Value>,
    status: &str,
) -> Result<(), ApiError> {
    let named: HashSet<_> = strings(body, "delete").into_iter().collect();
    let all = body.get("clear") == Some(&Value::Bool(true));
    for job in own_jobs(visit).await? {
        let has_status = status_of(&state(&visit.app, job.clone()).await?) == status;
        if has_status && (all || named.contains(&job.id)) {
            remove(&visit.app, &job).await?;
        }
    }
    Ok(())
}

async fn change_history(visit: &Visit, body: &Map<String, Value>) -> Result<(), ApiError> {
    let named: HashSet<_> = strings(body, "delete").into_iter().collect();
    let all = body.get("clear") == Some(&Value::Bool(true));
    for job in own_jobs(visit).await? {
        let has_ended = jobs::has_ended(&state(&visit.app, job.clone()).await?);
        if has_ended && (all || named.contains(&job.id)) {
            // It forgets them by itself later.
            let _ = remove(&visit.app, &job).await;
            let deleted = visit.app.db.delete_media_job(&job.id).await;
            deleted.map_err(|error| database(&error))?;
        }
    }
    Ok(())
}

async fn history(visit: &Visit, query: &[(String, String)]) -> Result<Value, ApiError> {
    let mut states = states(visit).await?;
    states.retain(jobs::has_ended);
    let max = number(query, "max_items").unwrap_or(usize::MAX);
    // Without an offset, ComfyUI gives the newest, which are last.
    let offset = number(query, "offset").unwrap_or_else(|| states.len().saturating_sub(max));
    let page = states.iter().skip(offset).take(max);
    let page: Map<_, _> = page
        .map(|state| (id_of(state).to_owned(), history_entry(state)))
        .collect();
    Ok(page.into())
}

fn id_of(state: &Value) -> &str {
    state["id"].as_str().unwrap_or_default()
}

/// A prompt as in the queue.
fn entry(state: &Value) -> Value {
    json!([
        state["number"],
        state["id"],
        state["prompt"],
        {"client_id": state["client_id"]},
        [output_node(state)],
    ])
}

fn output_node(state: &Value) -> &str {
    let nodes = state["nodes"].as_array();
    let last = nodes.and_then(|nodes| nodes.last()?.as_str());
    last.unwrap_or_default()
}

fn class_of<'a>(state: &'a Value, node: &str) -> &'a str {
    let class = state["prompt"][node]["class_type"].as_str();
    class.unwrap_or_default()
}

/// The files of a prompt, by the node that saved them.
fn outputs(state: &Value) -> Value {
    let files = state["files"].as_array().into_iter().flatten();
    let node = output_node(state);
    let class = class_of(state, node);
    let folder = if class == "PreviewImage" {
        "temp"
    } else {
        "output"
    };
    let files: Vec<_> = files
        .enumerate()
        .map(|(index, name)| {
            // The names of WanGP contain parts of the prompt. These say where the file is.
            let extension = name.as_str().and_then(|name| name.rsplit_once('.'));
            let extension = extension.map_or("bin", |(_, extension)| extension);
            let name = format!("{}_{index}.{extension}", id_of(state));
            json!({"filename": name, "subfolder": "", "type": folder})
        })
        .collect();
    if files.is_empty() {
        return json!({});
    }
    let mut output = json!({"images": files});
    if class == "SaveVideo" {
        output["animated"] = json!([true]);
    }
    json!({node: output})
}

fn history_entry(state: &Value) -> Value {
    let started = json!({"prompt_id": state["id"], "timestamp": state["number"]});
    let mut messages = vec![json!(["execution_start", started])];
    let end = end_of(state);
    messages.push(json!([end["type"], end["data"]]));
    let is_success = state["status"] == "completed";
    json!({
        "prompt": entry(state),
        "outputs": outputs(state),
        "status": {
            "status_str": if is_success { "success" } else { "error" },
            "completed": is_success,
            "messages": messages,
        },
        "meta": {},
    })
}

/// The event with which a prompt ends.
fn end_of(state: &Value) -> Value {
    let time = state["completed_at"].as_i64().unwrap_or_default() * 1000;
    let sampler = state["sampler"].as_str().unwrap_or_default();
    let mut data = json!({"prompt_id": state["id"], "timestamp": time});
    let kind = match state["status"].as_str() {
        Some("completed") => "execution_success",
        status => {
            data["node_id"] = sampler.into();
            data["node_type"] = class_of(state, sampler).into();
            data["executed"] = json!([]);
            if status == Some("cancelled") {
                "execution_interrupted"
            } else {
                let message = state["error"]["message"].as_str();
                data["exception_message"] = message.unwrap_or("the job failed").into();
                data["exception_type"] = "WanGP".into();
                data["traceback"] = json!([]);
                "execution_error"
            }
        }
    };
    json!({"type": kind, "data": data})
}

/// A prompt as in the list of jobs.
fn describe(state: &Value) -> Value {
    let outputs = outputs(state);
    let files = &outputs[output_node(state)]["images"];
    let error = (state["status"] == "failed").then(|| end_of(state)["data"].take());
    let ended = state["completed_at"].as_i64().map(|time| time * 1000);
    json!({
        "id": state["id"],
        "status": status_of(state),
        "priority": state["number"],
        "create_time": state["number"],
        "execution_start_time": null,
        "execution_end_time": ended,
        "execution_error": error,
        "outputs_count": files.as_array().map_or(0, Vec::len),
        "preview_output": files[0],
        "workflow_id": null,
    })
}

async fn list(visit: &Visit, query: &[(String, String)]) -> Result<Value, ApiError> {
    let text = |name: &str| {
        let pair = query.iter().find(|(key, _)| key == name);
        pair.map(|(_, value)| value.as_str())
    };
    let mut states = states(visit).await?;
    if let Some(wanted) = text("status").filter(|wanted| !wanted.is_empty()) {
        states.retain(|state| wanted.split(',').any(|status| status == status_of(state)));
    }
    if text("sort_order") != Some("asc") {
        states.reverse();
    }
    let total = states.len();
    let offset = number(query, "offset").unwrap_or(0);
    let limit = number(query, "limit");
    let page = states.iter().skip(offset).take(limit.unwrap_or(usize::MAX));
    let page: Vec<_> = page.map(describe).collect();
    let has_more = offset.saturating_add(page.len()) < total;
    Ok(json!({
        "jobs": page,
        "pagination": {"offset": offset, "limit": limit, "total": total, "has_more": has_more},
    }))
}

/// Uploads are kept with the pictures of the MCP tools, under a name that contains their owner.
fn picture_id(visit: &Visit, name: &str) -> String {
    json!([
        "comfyui",
        visit.caller.key.id,
        visit.model,
        visit.session,
        name
    ])
    .to_string()
}

/// An upload of the caller. Workflows can name the folder too.
fn input(visit: &Visit, name: &str) -> Option<Picture> {
    let name = name.trim_end_matches(" [input]");
    let id = picture_id(visit, name);
    let pictures = &visit.app.pictures;
    pictures.get(&id, &visit.caller.key.id, now_ms())
}

async fn upload(visit: &Visit, headers: &HeaderMap, body: Bytes) -> Result<Response, ApiError> {
    let invalid = |message: &str| ApiError::BadRequest(message.to_owned());
    let body = MediaBody::read(&visit.caller, headers, Body::from(body)).await?;
    let MediaBody::Form(parts) = &body else {
        return Err(invalid("the picture must be sent as a form"));
    };
    let file = parts.iter().find(|part| part.name() == "image");
    let (name, data) = file
        .and_then(|part| Some((part.file_name()?, part.data().clone())))
        .ok_or_else(|| invalid("the form has no file \"image\""))?;
    let subfolder = body.text("subfolder").unwrap_or_default().trim_matches('/');
    let is_tricky = |text: &str| text.contains('\\') || text.split('/').any(|part| part == "..");
    if name.is_empty() || name.contains('/') || is_tricky(name) || is_tricky(subfolder) {
        return Err(invalid("this file name is not possible"));
    }
    let content_type = content_type(&data)
        .ok_or_else(|| invalid("the file is not a PNG, JPEG or WebP picture"))?;
    let overwrite = matches!(body.text("overwrite"), Some("true" | "1"));
    let full = |name: &str| {
        if subfolder.is_empty() {
            name.to_owned()
        } else {
            format!("{subfolder}/{name}")
        }
    };
    // Like ComfyUI, which gives another name to a different file.
    let (stem, extension) = name.rsplit_once('.').unwrap_or((name, ""));
    let mut chosen = name.to_owned();
    let mut count = 0;
    while !overwrite && input(visit, &full(&chosen)).is_some_and(|known| known.data != data) {
        count += 1;
        chosen = format!("{stem} ({count}).{extension}");
    }
    let id = picture_id(visit, &full(&chosen));
    let picture = Picture { content_type, data };
    let (pictures, key) = (&visit.app.pictures, &visit.caller.key.id);
    pictures.replace(&id, key, picture, now_ms());
    let answer = json!({"name": chosen, "subfolder": subfolder, "type": "input"});
    Ok(Json(answer).into_response())
}

/// Shows an upload or a result of the caller.
async fn view(
    visit: &Visit,
    query: &[(String, String)],
    headers: &HeaderMap,
) -> Result<Response, ApiError> {
    let text = |name: &str| {
        let pair = query.iter().find(|(key, _)| key == name);
        pair.map_or("", |(_, value)| value.as_str())
    };
    let missing = || Ok(StatusCode::NOT_FOUND.into_response());
    let name = text("filename");
    if text("type") == "input" {
        let folder = text("subfolder").trim_matches('/');
        let picture = if folder.is_empty() {
            input(visit, name)
        } else {
            input(visit, &format!("{folder}/{name}"))
        };
        return picture.map_or_else(missing, |picture| {
            let content_type = [(header::CONTENT_TYPE, picture.content_type)];
            Ok((content_type, picture.data).into_response())
        });
    }
    let place = name.rsplit_once('.').and_then(|(name, _)| {
        let (id, index) = name.rsplit_once('_')?;
        Some((id, index.parse::<usize>().ok()?))
    });
    let Some((id, index)) = place else {
        return missing();
    };
    let Some(job) = visit.own_job(id).await?.filter(jobs::is_wan2gp) else {
        return missing();
    };
    let path = format!("/jobs/{id}/files/{index}");
    let mut request = jobs::upstream(&visit.app, &job, Method::GET, &path);
    // Such as "webp;90", for a smaller copy.
    if let Some(format @ ("webp" | "jpeg")) = text("preview").split(';').next() {
        request = request.query(&[("format", format)]);
    }
    if let Some(range) = headers.get(header::RANGE) {
        request = request.header(header::RANGE, range);
    }
    let answer = request.send().await.map_err(|error| {
        tracing::warn!("WanGP: {}", error.without_url());
        unreachable()
    })?;
    passed_on(answer, &job.backend_id)
}

/// Tells a client how its prompts are doing, in the messages of `ComfyUI`.
pub async fn events(
    mut socket: WebSocket,
    visit: Visit,
    client_id: Option<String>,
    mut shutdown: watch::Receiver<bool>,
) {
    let client_id = client_id.unwrap_or_else(new_id);
    let key = &visit.caller.key.id;
    let is_own = |state: &Value| belongs_to(state, key, &visit.model);
    // Before the look at the current state, so nothing is missed in between.
    let mut news = visit.app.jobs.subscribe();
    let mut told = HashMap::new();
    let mut count = remaining(&visit);
    let mut messages = vec![queue_status(count, Some(&client_id))];
    for state in visit.app.jobs.states(is_own) {
        if state["client_id"] == client_id.as_str() {
            messages.extend(changes(&state, &mut told));
        }
    }
    loop {
        for message in std::mem::take(&mut messages) {
            let message = Message::text(message.to_string());
            if socket.send(message).await.is_err() {
                return;
            }
        }
        tokio::select! {
            message = socket.recv() => match message {
                None | Some(Err(_) | Ok(Message::Close(_))) => return,
                // Clients say what they support, which changes nothing here.
                Some(Ok(_)) => {}
            },
            state = news.recv() => match state {
                Ok(state) if is_own(&state) => {
                    if state["client_id"] == client_id.as_str() {
                        messages.extend(changes(&state, &mut told));
                    }
                    let now = remaining(&visit);
                    if now != count {
                        count = now;
                        messages.push(queue_status(count, None));
                    }
                }
                Ok(_) | Err(RecvError::Lagged(_)) => {}
                Err(RecvError::Closed) => return,
            },
            () = async { let _ = shutdown.wait_for(|stop| *stop).await; } => {
                let _ = socket.send(Message::Close(None)).await;
                return;
            }
        }
    }
}

fn queue_status(remaining: usize, sid: Option<&str>) -> Value {
    let mut data = json!({"status": {"exec_info": {"queue_remaining": remaining}}});
    if let Some(sid) = sid {
        data["sid"] = sid.into();
    }
    json!({"type": "status", "data": data})
}

/// What a client was told about a prompt.
#[derive(Debug, Default)]
struct Told {
    started: bool,
    progress: u64,
    ended: bool,
}

/// The messages about what is new in the state of a prompt.
fn changes(state: &Value, told: &mut HashMap<String, Told>) -> Vec<Value> {
    let told = told.entry(id_of(state).to_owned()).or_default();
    let has_ended = jobs::has_ended(state);
    if told.ended || (status_of(state) == "pending" && !has_ended) {
        return Vec::new();
    }
    let id = &state["id"];
    let executing = |node: Value| {
        json!({
            "type": "executing",
            "data": {"node": node, "display_node": node, "prompt_id": id},
        })
    };
    let nodes: Vec<_> = state["nodes"].as_array().into_iter().flatten().collect();
    let sampler = &state["sampler"];
    let position = nodes.iter().position(|node| *node == sampler);
    // Everything up to the sampler takes no time that WanGP would tell.
    let (before, after) = nodes.split_at(position.map_or(0, |position| position + 1));
    let mut messages = Vec::new();
    if !told.started {
        told.started = true;
        let start = json!({"prompt_id": id, "timestamp": now_ms()});
        messages.push(json!({"type": "execution_start", "data": start}));
        let cached = json!({"nodes": [], "prompt_id": id, "timestamp": now_ms()});
        messages.push(json!({"type": "execution_cached", "data": cached}));
        messages.extend(before.iter().map(|node| executing((*node).clone())));
    }
    let progress = if state["status"] == "completed" {
        100
    } else {
        state["progress"].as_u64().unwrap_or_default()
    };
    if progress > told.progress {
        told.progress = progress;
        let data = json!({"value": progress, "max": 100, "prompt_id": id, "node": sampler});
        messages.push(json!({"type": "progress", "data": data}));
    }
    if has_ended {
        told.ended = true;
        if state["status"] == "completed" {
            messages.extend(after.iter().map(|node| executing((*node).clone())));
            let node = output_node(state);
            let output = outputs(state)[node].take();
            let data =
                json!({"node": node, "display_node": node, "output": output, "prompt_id": id});
            messages.push(json!({"type": "executed", "data": data}));
        }
        messages.push(end_of(state));
        messages.push(executing(Value::Null));
    }
    messages
}

#[cfg(test)]
mod tests {
    use futures::StreamExt;
    use reqwest::multipart::{Form, Part};
    use tokio_tungstenite::{
        connect_async,
        tungstenite::{Message as WsMessage, client::IntoClientRequest},
    };

    use super::*;
    use crate::{
        auth::api_key,
        config::{Api, Engine},
        testing::{KEY, TestServer, Wan2gpMock, eventually},
    };

    const OTHER: &str = "other";
    const PNG: &[u8] = b"\x89PNG\r\n\x1a\nrest";

    /// a1 is `WanGP`, for two API keys.
    async fn server(mock: &Wan2gpMock) -> TestServer {
        let url = mock.url();
        TestServer::start(|c| {
            c.backends.remove(1);
            let backend = &mut c.backends[0];
            backend.base_url = url;
            backend.engine = Engine::Wan2gp;
            backend.api = vec![Api::ComfyUi];
            backend.upstream_model = Some("wan".into());
            c.comfyui.allowed_paths = vec!["/files".into()];
            let mut other = c.api_keys[0].clone();
            other.id = OTHER.into();
            other.key_sha256 = api_key::hash(OTHER);
            c.api_keys.push(other);
        })
        .await
    }

    async fn send(server: &TestServer, key: &str, line: &str, body: Value) -> reqwest::Response {
        let (method, path) = line.split_once(' ').unwrap();
        let url = server.url(&format!("/comfyui/default{path}"));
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

    fn workflow() -> Value {
        json!({
            "3": {"class_type": "KSampler", "inputs": {
                "model": ["4", 0], "seed": 7, "steps": 8, "cfg": 1.5, "sampler_name": "euler",
                "scheduler": "simple", "positive": ["6", 0], "negative": ["6", 0],
                "latent_image": ["5", 0], "denoise": 1,
            }},
            "4": {"class_type": "CheckpointLoaderSimple", "inputs": {"ckpt_name": "wan"}},
            "5": {"class_type": "EmptyLatentImage", "inputs": {
                "width": 64, "height": 64, "batch_size": 2,
            }},
            "6": {"class_type": "CLIPTextEncode", "inputs": {"text": "a cat", "clip": ["4", 1]}},
            "8": {"class_type": "VAEDecode", "inputs": {"samples": ["3", 0], "vae": ["4", 2]}},
            "9": {"class_type": "SaveImage", "inputs": {
                "images": ["8", 0], "filename_prefix": "x",
            }},
        })
    }

    async fn prompt(server: &TestServer, key: &str) -> String {
        let body = json!({"prompt": workflow(), "client_id": "c1"});
        let response = send(server, key, "POST /prompt", body).await;
        assert_eq!(response.status(), 200);
        assert_eq!(response.headers()["x-llama-lb-target"], "a1");
        let answer: Value = response.json().await.unwrap();
        assert_eq!(answer["node_errors"], json!({}));
        answer["prompt_id"].as_str().unwrap().to_owned()
    }

    async fn upload(server: &TestServer, key: &str, name: &str, data: &'static [u8]) -> Value {
        let form = Form::new().part("image", Part::bytes(data).file_name(name.to_owned()));
        let url = server.url("/comfyui/default/upload/image");
        let request = server.http.post(url).bearer_auth(key).multipart(form);
        let response = request.send().await.unwrap();
        let status = response.status().as_u16();
        let mut answer: Value = response.json().await.unwrap();
        answer["http"] = status.into();
        answer
    }

    fn keys(object: &Value) -> Vec<&String> {
        object.as_object().unwrap().keys().collect()
    }

    #[tokio::test]
    async fn a_workflow_is_executed_by_wangp() {
        let mock = Wan2gpMock::start().await;
        let server = server(&mock).await;
        let id = prompt(&server, KEY).await;
        assert_eq!(server.in_flight(), 1);
        let job = mock.jobs().remove(0);
        assert_eq!(job.id, id);
        assert_eq!(job.body["model"], "wan");
        assert_eq!(job.body["settings"]["prompt"], "a cat");
        let queue = read(&server, KEY, "/queue").await;
        assert_eq!(queue["queue_pending"][0][1], json!(id));
        assert_eq!(queue["queue_pending"][0][4], json!(["9"]));
        let waiting = read(&server, KEY, "/prompt").await;
        assert_eq!(waiting["exec_info"]["queue_remaining"], 1);
        let path = format!("/history/{id}");
        assert_eq!(read(&server, KEY, &path).await, json!({}));

        mock.change("completed");
        eventually(|| server.in_flight() == 0).await;
        let history = read(&server, KEY, &path).await;
        let entry = &history[&id];
        assert_eq!(entry["status"]["status_str"], "success");
        let files = &entry["outputs"]["9"]["images"];
        assert_eq!(files.as_array().unwrap().len(), 2);
        let name = files[1]["filename"].as_str().unwrap();
        assert_eq!(name, format!("{id}_1.png"));
        let line = format!("GET /view?filename={name}&type=output&subfolder=");
        let file = send(&server, KEY, &line, Value::Null).await;
        assert_eq!(file.text().await.unwrap(), "1?");
        let smaller = format!("{line}&preview=webp;90");
        let file = send(&server, KEY, &smaller, Value::Null).await;
        assert_eq!(file.text().await.unwrap(), "1?format=webp");
        let job = read(&server, KEY, &format!("/api/jobs/{id}")).await;
        assert_eq!(
            (&job["status"], &job["outputs_count"]),
            (&json!("completed"), &json!(2))
        );

        // Another key sees nothing of it.
        assert_eq!(send(&server, OTHER, &line, Value::Null).await.status(), 404);
        assert_eq!(read(&server, OTHER, &path).await, json!({}));
        assert_eq!(read(&server, OTHER, "/history").await, json!({}));
        assert_eq!(read(&server, OTHER, "/api/jobs").await["jobs"], json!([]));
        send(&server, OTHER, "POST /history", json!({"delete": [id]})).await;
        assert_eq!(keys(&read(&server, KEY, "/history").await), [&id]);
        send(&server, KEY, "POST /history", json!({"clear": true})).await;
        assert_eq!(read(&server, KEY, "/history").await, json!({}));
        assert_eq!(mock.jobs().len(), 0);
    }

    #[tokio::test]
    async fn prompts_can_be_stopped_by_their_owner() {
        let mock = Wan2gpMock::start().await;
        let server = server(&mock).await;
        for (status, line, body) in [
            ("in_progress", "POST /interrupt", json!({})),
            ("in_progress", "POST /interrupt", Value::Null),
            ("queued", "POST /queue", json!({"clear": true})),
            ("queued", "POST /queue", json!({"delete": ["ID"]})),
            ("queued", "POST /api/jobs/ID/cancel", Value::Null),
        ] {
            let id = prompt(&server, KEY).await;
            mock.change(status);
            let wanted = if status == "queued" {
                "queued"
            } else {
                "in_progress"
            };
            eventually(|| server.app.jobs.latest(&id).unwrap()["status"] == wanted).await;
            let line = line.replace("ID", &id);
            let body: Value = serde_json::from_str(&body.to_string().replace("ID", &id)).unwrap();
            assert_eq!(
                send(&server, OTHER, &line, body.clone()).await.status(),
                200
            );
            assert_eq!(mock.jobs().last().unwrap().status, status, "{line}");
            assert_eq!(send(&server, KEY, &line, body).await.status(), 200);
            assert_eq!(mock.jobs().last().unwrap().status, "cancelled", "{line}");
            eventually(|| server.in_flight() == 0).await;
            let history = read(&server, KEY, &format!("/history/{id}")).await;
            let messages = &history[&id]["status"]["messages"];
            assert_eq!(messages[1][0], "execution_interrupted");
        }
        let list = read(&server, KEY, "/api/jobs?status=cancelled&limit=2").await;
        assert_eq!(list["pagination"]["total"], 5);
        assert_eq!(list["jobs"].as_array().unwrap().len(), 2);
    }

    #[tokio::test]
    async fn refused_workflows_start_nothing() {
        let mock = Wan2gpMock::start().await;
        let server = server(&mock).await;
        let mut wrong = workflow();
        wrong["4"]["inputs"]["ckpt_name"] = "sdxl.safetensors".into();
        let body = json!({"prompt": wrong});
        let response = send(&server, KEY, "POST /prompt", body).await;
        assert_eq!(response.status(), 400);
        let answer: Value = response.json().await.unwrap();
        assert_eq!(keys(&answer["node_errors"]), ["4"]);
        for id in [json!("../x"), json!(5)] {
            let body = json!({"prompt": workflow(), "prompt_id": id});
            let response = send(&server, KEY, "POST /prompt", body).await;
            assert_eq!(response.status(), 400);
        }
        mock.refuse(400, "too large");
        let body = json!({"prompt": workflow()});
        let response = send(&server, KEY, "POST /prompt", body).await;
        assert_eq!(response.status(), 400);
        let answer: Value = response.json().await.unwrap();
        assert_eq!(answer["error"]["message"], "too large");
        let logged = || {
            server
                .app
                .metrics
                .recent(&server.app.live.snapshot().config().backends[0].id)
        };
        eventually(|| {
            logged()
                .iter()
                .any(|r| r.error.as_deref() == Some("too large"))
        })
        .await;
        assert_eq!(mock.jobs().len(), 0);
        assert_eq!(server.in_flight(), 0);
    }

    #[tokio::test]
    async fn uploads_belong_to_their_key() {
        let mock = Wan2gpMock::start().await;
        let server = server(&mock).await;
        let first = upload(&server, KEY, "a.png", PNG).await;
        assert_eq!(
            first,
            json!({"name": "a.png", "subfolder": "", "type": "input", "http": 200})
        );
        assert_eq!(upload(&server, KEY, "a.png", PNG).await["name"], "a.png");
        let other = upload(&server, KEY, "a.png", b"\x89PNG\r\n\x1a\nother").await;
        assert_eq!(other["name"], "a (1).png");
        assert_eq!(upload(&server, KEY, "a.txt", b"text").await["http"], 400);
        assert_eq!(upload(&server, KEY, "../a.png", PNG).await["http"], 400);
        let line = "GET /view?filename=a.png&type=input";
        let file = send(&server, KEY, line, Value::Null).await;
        assert_eq!(file.headers()["content-type"], "image/png");
        assert_eq!(file.bytes().await.unwrap(), PNG);
        assert_eq!(send(&server, OTHER, line, Value::Null).await.status(), 404);

        let mut from_picture = workflow();
        from_picture["5"] = json!({"class_type": "VAEEncode", "inputs": {
            "pixels": ["1", 0], "vae": ["4", 2],
        }});
        from_picture["1"] = json!({"class_type": "LoadImage", "inputs": {"image": "a.png"}});
        let body = json!({"prompt": from_picture});
        let refused = send(&server, OTHER, "POST /prompt", body.clone()).await;
        assert_eq!(refused.status(), 400);
        assert_eq!(send(&server, KEY, "POST /prompt", body).await.status(), 200);
        let job = mock.jobs().remove(0);
        assert_eq!(mock.input(&job, "image_guide", 0), PNG);
    }

    #[tokio::test]
    async fn clients_can_look_around() {
        let mock = Wan2gpMock::start().await;
        let server = server(&mock).await;
        let nodes = read(&server, KEY, "/object_info").await;
        let choices = |node: &str, input: &str| nodes[node]["input"]["required"][input][0].clone();
        assert_eq!(choices("UNETLoader", "unet_name"), json!(["wan"]));
        assert_eq!(
            choices("LoraLoaderModelOnly", "lora_name"),
            json!(["style.safetensors"])
        );
        let one = read(&server, KEY, "/api/object_info/KSampler").await;
        assert_eq!(one["KSampler"], nodes["KSampler"]);
        assert_eq!(read(&server, KEY, "/object_info/Nope").await, json!({}));
        assert_eq!(read(&server, KEY, "/models/vae").await, json!(["wan"]));
        assert!(read(&server, KEY, "/system_stats").await["system"]["comfyui_version"].is_string());
        // What the config allows is meant for real servers.
        for line in ["PUT /files/x", "POST /free", "GET /internal/logs"] {
            assert_eq!(send(&server, KEY, line, Value::Null).await.status(), 403);
        }
    }

    #[tokio::test]
    async fn a_client_hears_of_its_own_prompts() {
        let mock = Wan2gpMock::start().await;
        let server = server(&mock).await;
        let url = server.url("/comfyui/default/ws?clientId=c1");
        let connect = async |key: &str| {
            let mut request = url.replacen("http", "ws", 1).into_client_request().unwrap();
            let value = format!("Bearer {key}").parse().unwrap();
            request.headers_mut().insert(header::AUTHORIZATION, value);
            connect_async(request).await.unwrap().0
        };
        let (mut socket, mut foreign) = (connect(KEY).await, connect(OTHER).await);
        let hello = |message: WsMessage| -> Value {
            serde_json::from_str(message.to_text().unwrap()).unwrap()
        };
        for socket in [&mut socket, &mut foreign] {
            let first = hello(socket.next().await.unwrap().unwrap());
            assert_eq!(first["data"]["sid"], "c1");
        }
        for (end, expected) in [
            (
                "completed",
                "status execution_start execution_cached 4 6 5 3 40 100 8 9 executed \
                 execution_success null status",
            ),
            (
                "failed",
                "status execution_start execution_cached 4 6 5 3 40 execution_error null status",
            ),
        ] {
            let id = prompt(&server, KEY).await;
            let mut seen = Vec::new();
            mock.change("in_progress");
            while seen.iter().filter(|text| *text == "status").count() < 2 {
                let message = hello(socket.next().await.unwrap().unwrap());
                let data = &message["data"];
                seen.push(match message["type"].as_str().unwrap() {
                    "executing" => data["node"].to_string().replace('"', ""),
                    "progress" => data["value"].to_string(),
                    kind => kind.to_owned(),
                });
                if message["type"] == "executed" {
                    let name = &data["output"]["images"][0]["filename"];
                    assert_eq!(*name, json!(format!("{id}_0.png")));
                }
                if message["type"] == "execution_error" {
                    assert_eq!(data["exception_message"], "out of memory");
                }
                if seen.last().unwrap() == "40" {
                    mock.change(end);
                }
            }
            assert_eq!(seen.join(" "), expected);
        }
        server.app.shutdown.send_replace(true);
        // Nothing but the end has reached the other key.
        assert!(foreign.next().await.unwrap().unwrap().is_close());
    }
}
