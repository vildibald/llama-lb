//! `/v1/containers`: sandboxes in which models run code, and the files in them.

mod session;

use std::{
    collections::HashMap,
    sync::{Arc, LazyLock, Mutex as StdMutex, PoisonError},
};

use axum::{
    Json,
    body::Body,
    extract::{Path, Query, State},
    http::HeaderMap,
    response::Response,
};
use serde_json::{Map, Value, json};
use tokio::sync::Mutex;

pub use self::session::{Attached, Session};
use super::{
    ListItemsQuery,
    files::{self, FORM_BYTES, clean_name, respond},
    forward::new_id,
    internal, list_json,
    media::MediaBody,
    read_body, responses_chat,
    sandbox::{Error, Sandbox},
};
use crate::{
    config::{CodeInterpreter, Scope},
    db::{Container, ContainerFile, now_ms},
    error::ApiError,
    state::{App, Caller},
};

/// Why no code can run.
const NO_SANDBOX: &str = "`code_interpreter` needs a sandbox in the gateway's settings";
const NOT_ALLOWED: &str = "the API key may not use `code_interpreter`";
/// Where the files are in a container.
const DATA: &str = "/mnt/data/";
/// What the sandbox takes at most.
const MAX_FILE: usize = 64 << 20;
/// What clients get if they do not say, as at `OpenAI`.
const MEMORY_MB: u32 = 1024;
const EXPIRES_MINUTES: u32 = 20;
const MAX_NAME: usize = 256;

/// Makes sure that a key does not get more containers by asking at the same time.
static COUNTING: Mutex<()> = Mutex::const_new(());

/// The containers that responses in progress use, which must not end to make space for others.
static IN_USE: LazyLock<StdMutex<HashMap<String, usize>>> = LazyLock::new(StdMutex::default);

/// Keeps a container while it exists.
struct InUse(String);

impl InUse {
    fn new(id: &str) -> Self {
        let mut used = IN_USE.lock().unwrap_or_else(PoisonError::into_inner);
        *used.entry(id.to_owned()).or_default() += 1;
        drop(used);
        Self(id.to_owned())
    }

    fn has(id: &str) -> bool {
        let used = IN_USE.lock().unwrap_or_else(PoisonError::into_inner);
        used.contains_key(id)
    }
}

impl Drop for InUse {
    fn drop(&mut self) {
        let mut used = IN_USE.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(count) = used.get_mut(&self.0) {
            *count -= 1;
            if *count == 0 {
                used.remove(&self.0);
            }
        }
    }
}

fn config(caller: &Caller) -> &CodeInterpreter {
    &caller.snapshot.config().code_interpreter
}

/// Whether the caller can run code here.
fn check_caller(caller: &Caller) -> Result<(), String> {
    if config(caller).url.is_none() {
        Err(NO_SANDBOX.to_owned())
    } else if caller.key.may_run_code() {
        Ok(())
    } else {
        Err(NOT_ALLOWED.to_owned())
    }
}

/// Whether code of a request runs here, unless its container is not known.
pub fn is_usable(caller: &Caller, request: &Map<String, Value>) -> bool {
    responses_chat::code_tool(request).is_some() && check_caller(caller).is_ok()
}

/// Whether a request names something for its code that only the gateway has.
pub fn has_own_data(request: &Map<String, Value>) -> bool {
    responses_chat::code_tool(request).is_some_and(|tool| {
        let container = &tool["container"];
        container.is_string() || !file_ids(container).is_empty()
    })
}

fn file_ids(container: &Value) -> Vec<&str> {
    let ids = container["file_ids"].as_array().into_iter().flatten();
    ids.filter_map(Value::as_str).collect()
}

/// Whether the caller can run the code of a request, or why it does not run here. It does not tell
/// whether somebody else has a container.
///
/// # Errors
///
/// If nobody else can run it either.
pub async fn check(
    app: &App,
    caller: &Caller,
    request: &Map<String, Value>,
) -> Result<Result<(), String>, ApiError> {
    if let Err(why) = check_caller(caller) {
        return Ok(Err(why));
    }
    let Some(tool) = responses_chat::code_tool(request) else {
        return Ok(Ok(()));
    };
    let container = &tool["container"];
    if let Some(id) = container.as_str() {
        return match find(app, caller, id).await {
            Ok(container) if container.is_running(now_ms()) => Ok(Ok(())),
            Ok(_) => Err(ApiError::BadRequest(format!(
                "the container {id:?} has expired"
            ))),
            Err(error @ ApiError::Missing(_)) => Ok(Err(error.message())),
            Err(error) => Err(error),
        };
    }
    if container["type"] != "auto" {
        return Ok(Err(
            "`container` must be an id or have the type \"auto\"".to_owned()
        ));
    }
    let policy = &container["network_policy"];
    if !policy.is_null() && policy["type"] != "disabled" {
        return Ok(Err("containers have no network here".to_owned()));
    }
    memory_mb(caller, &container["memory_limit"])?;
    let ids = file_ids(container);
    if !ids.is_empty()
        && let Err(error) = files::check_permission(caller)
    {
        return Ok(Err(error.message()));
    }
    for id in ids {
        if files::find(app, caller, id).await?.is_none() {
            return Ok(Err(ApiError::FileNotFound(id.to_owned()).message()));
        }
    }
    Ok(Ok(()))
}

/// How much memory a client wants for a container.
fn memory_mb(caller: &Caller, wanted: &Value) -> Result<u32, ApiError> {
    let max = config(caller).max_memory_mb;
    let wanted = match wanted.as_str() {
        None if wanted.is_null() => return Ok(MEMORY_MB.min(max)),
        Some("1g") => 1,
        Some("4g") => 4,
        Some("16g") => 16,
        Some("64g") => 64,
        _ => {
            return Err(ApiError::BadRequest(
                "\"memory_limit\" must be 1g, 4g, 16g or 64g".to_owned(),
            ));
        }
    };
    let wanted = wanted * 1024;
    if wanted > max {
        return Err(ApiError::BadRequest(format!(
            "\"memory_limit\" can be at most {} here",
            memory(max)
        )));
    }
    Ok(wanted)
}

fn memory(mb: u32) -> String {
    if mb.is_multiple_of(1024) {
        format!("{}g", mb / 1024)
    } else {
        format!("{mb}m")
    }
}

/// The caller and the sandbox, if they may work with containers.
fn access(app: &Arc<App>, headers: &HeaderMap) -> Result<(Caller, Sandbox), ApiError> {
    let caller = app.authenticate(headers, &[Scope::Responses])?;
    if !caller.key.may_run_code() {
        return Err(ApiError::Forbidden(NOT_ALLOWED.to_owned()));
    }
    let sandbox = Sandbox::new(config(&caller));
    let sandbox = sandbox.ok_or_else(|| ApiError::Unavailable(NO_SANDBOX.to_owned()))?;
    Ok((caller, sandbox))
}

async fn find(app: &App, caller: &Caller, id: &str) -> Result<Container, ApiError> {
    let container = app.db.container(&caller.key.id, id).await;
    let container = container.map_err(|error| internal(&error))?;
    container.ok_or_else(|| ApiError::Missing(format!("container {id:?}")))
}

fn not_running(id: &str) -> ApiError {
    ApiError::Missing(format!("running container {id:?}"))
}

/// The container, if its files are still there.
async fn running(app: &App, caller: &Caller, id: &str) -> Result<Container, ApiError> {
    let container = find(app, caller, id).await?;
    if container.is_running(now_ms()) {
        Ok(container)
    } else {
        Err(not_running(id))
    }
}

/// Takes note of what the sandbox did, and tells the client what went wrong.
async fn answered<T>(app: &App, id: &str, result: Result<T, Error>) -> Result<T, ApiError> {
    let noted = match &result {
        Err(Error::Gone | Error::Ended(_)) => app.db.lose_container(id).await,
        _ => app.db.touch_container(id, now_ms()).await,
    };
    noted.map_err(|error| internal(&error))?;
    result.map_err(|error| match error {
        Error::Gone => not_running(id),
        Error::NoFile => ApiError::Missing("such file in the container".to_owned()),
        Error::Refused(why) => ApiError::BadRequest(why),
        Error::Ended(_) | Error::Full(_) | Error::Failed => {
            ApiError::Unavailable(error.to_string())
        }
    })
}

/// Starts a container, and ends the one of the key that was not used for the longest time if there
/// are too many. Only those that were made for a response end that way.
async fn start(
    app: &App,
    caller: &Caller,
    sandbox: &Sandbox,
    container: &Container,
) -> Result<(), Error> {
    let failed = |error: anyhow::Error| {
        tracing::error!("{error:#}");
        Error::Failed
    };
    let counting = COUNTING.lock().await;
    let mut running = app.db.containers(&caller.key.id).await.map_err(failed)?;
    running.retain(|container| container.is_running(now_ms()));
    let max = config(caller).max_containers as usize;
    while running.len() >= max {
        let Some(place) = longest_idle(&running) else {
            return Err(Error::Full(format!(
                "the API key has {} containers already; delete one or wait until one expires",
                running.len()
            )));
        };
        end(app, sandbox, &running.remove(place)).await?;
    }
    app.db.add_container(container).await.map_err(failed)?;
    drop(counting);
    let (id, memory_mb, minutes) = (
        &container.id[..],
        container.memory_mb,
        container.expires_minutes,
    );
    let mut started = sandbox.create(id, memory_mb, minutes).await;
    // The sandbox can be full with containers of all keys.
    if matches!(started, Err(Error::Full(_)))
        && let Some(place) = longest_idle(&running)
    {
        end(app, sandbox, &running[place]).await?;
        started = sandbox.create(id, memory_mb, minutes).await;
    }
    if started.is_err() {
        let deleted = app.db.delete_container(&caller.key.id, id).await;
        deleted.map_err(failed)?;
        // It could have started after all.
        if matches!(started, Err(Error::Failed)) {
            let _ = sandbox.delete(id).await;
        }
    }
    started
}

fn longest_idle(containers: &[Container]) -> Option<usize> {
    let containers = containers.iter().enumerate();
    let idle =
        containers.filter(|(_, container)| container.is_automatic && !InUse::has(&container.id));
    let longest = idle.min_by_key(|(_, container)| container.last_active_at);
    longest.map(|(place, _)| place)
}

async fn end(app: &App, sandbox: &Sandbox, container: &Container) -> Result<(), Error> {
    sandbox.delete(&container.id).await?;
    let lost = app.db.lose_container(&container.id).await;
    lost.map_err(|error| {
        tracing::error!("{error:#}");
        Error::Failed
    })
}

fn container_json(container: &Container) -> Value {
    let status = if container.is_running(now_ms()) {
        "running"
    } else {
        "expired"
    };
    json!({
        "id": container.id, "object": "container", "created_at": container.created_at / 1000,
        "name": container.name, "status": status,
        "last_active_at": container.last_active_at / 1000,
        "expires_after": {"anchor": "last_active_at", "minutes": container.expires_minutes},
        "memory_limit": memory(container.memory_mb),
    })
}

fn file_json(file: &ContainerFile) -> Value {
    json!({
        "id": file.id, "object": "container.file", "container_id": file.container_id,
        "created_at": file.created_at / 1000, "bytes": file.bytes,
        "path": format!("{DATA}{}", file.path),
        "source": if file.by_user { "user" } else { "assistant" },
    })
}

/// One page of what there is, which comes with the oldest first.
fn page<T>(
    mut all: Vec<T>,
    query: ListItemsQuery,
    id: impl Fn(&T) -> &str,
    to_json: impl Fn(&T) -> Value,
) -> Result<Json<Value>, ApiError> {
    let page = query.page()?;
    if page.descending {
        all.reverse();
    }
    if let Some(after) = &page.after {
        let place = all.iter().position(|one| id(one) == after);
        let place = place.ok_or_else(|| {
            ApiError::BadRequest("the pagination cursor was not found".to_owned())
        })?;
        all.drain(..=place);
    }
    let limit = page.limit as usize;
    let has_more = all.len() > limit;
    all.truncate(limit);
    let ids: Vec<_> = all.iter().map(|one| id(one).to_owned()).collect();
    let data: Vec<_> = all.iter().map(to_json).collect();
    Ok(Json(list_json(&data, &ids, has_more)))
}

pub async fn list(
    app: State<Arc<App>>,
    headers: HeaderMap,
    Query(query): Query<ListItemsQuery>,
) -> Response {
    let list = async {
        let (caller, _) = access(&app, &headers)?;
        let containers = app.db.containers(&caller.key.id).await;
        let containers = containers.map_err(|error| internal(&error))?;
        page(containers, query, |c| &c.id, container_json)
    };
    respond(list.await)
}

pub async fn create(app: State<Arc<App>>, headers: HeaderMap, body: Body) -> Response {
    let create = async {
        let (caller, sandbox) = access(&app, &headers)?;
        let body = Value::from(read_body(&caller, body).await?);
        let name = body["name"].as_str().unwrap_or_default();
        if name.is_empty() || name.chars().count() > MAX_NAME {
            return Err(ApiError::BadRequest(format!(
                "\"name\" must have 1 to {MAX_NAME} characters"
            )));
        }
        let container = Container {
            name: name.to_owned(),
            is_automatic: false,
            memory_mb: memory_mb(&caller, &body["memory_limit"])?,
            expires_minutes: expires_minutes(&body["expires_after"])?,
            ..new_container(&caller)
        };
        let mut uploads = Vec::new();
        for id in file_ids(&body) {
            uploads.push(uploaded(&app, &caller, id).await?);
        }
        start(&app, &caller, &sandbox, &container)
            .await
            .map_err(|error| ApiError::Unavailable(error.to_string()))?;
        for (name, data) in uploads {
            put(&app, &sandbox, &container.id, name, data).await?;
        }
        Ok(Json(container_json(&container)))
    };
    respond(create.await)
}

/// One for a response, with what clients get if they do not say.
fn new_container(caller: &Caller) -> Container {
    let now = now_ms();
    Container {
        id: new_id("cntr_"),
        api_key_id: caller.key.id.clone(),
        name: "auto".to_owned(),
        is_automatic: true,
        memory_mb: MEMORY_MB.min(config(caller).max_memory_mb),
        expires_minutes: EXPIRES_MINUTES,
        created_at: now,
        last_active_at: now,
        is_lost: false,
    }
}

fn expires_minutes(expires: &Value) -> Result<u32, ApiError> {
    if expires.is_null() {
        return Ok(EXPIRES_MINUTES);
    }
    let minutes = expires["minutes"].as_u64();
    let minutes = minutes.and_then(|minutes| u32::try_from(minutes).ok());
    minutes
        .filter(|minutes| (1..=EXPIRES_MINUTES).contains(minutes))
        .filter(|_| expires["anchor"] == "last_active_at")
        .ok_or_else(|| {
            ApiError::BadRequest(format!(
                "\"expires_after\" must have the anchor \"last_active_at\" and 1 to \
                 {EXPIRES_MINUTES} \"minutes\""
            ))
        })
}

/// The name and the content of an uploaded file.
async fn uploaded(app: &App, caller: &Caller, id: &str) -> Result<(String, Vec<u8>), ApiError> {
    files::check_permission(caller)?;
    let missing = || ApiError::FileNotFound(id.to_owned());
    let file = files::find(app, caller, id).await?.ok_or_else(missing)?;
    let data = files::content(app, &file).await?.ok_or_else(missing)?;
    Ok((file.name, data))
}

/// Puts a file of the user into a container.
async fn put(
    app: &App,
    sandbox: &Sandbox,
    container: &str,
    path: String,
    data: Vec<u8>,
) -> Result<ContainerFile, ApiError> {
    if data.len() > MAX_FILE {
        return Err(ApiError::BodyTooLarge);
    }
    let file = ContainerFile {
        id: new_id("cfile_"),
        container_id: container.to_owned(),
        bytes: i64::try_from(data.len()).unwrap_or(i64::MAX),
        by_user: true,
        created_at: now_ms(),
        path,
    };
    let done = sandbox.put(container, &file.path, data).await;
    answered(app, container, done).await?;
    let saved = app
        .db
        .put_container_files(std::slice::from_ref(&file))
        .await;
    let mut saved = saved.map_err(|error| internal(&error))?;
    Ok(saved.pop().unwrap_or(file))
}

pub async fn get(app: State<Arc<App>>, headers: HeaderMap, Path(id): Path<String>) -> Response {
    let get = async {
        let (caller, _) = access(&app, &headers)?;
        let container = find(&app, &caller, &id).await?;
        Ok(Json(container_json(&container)))
    };
    respond(get.await)
}

pub async fn delete(app: State<Arc<App>>, headers: HeaderMap, Path(id): Path<String>) -> Response {
    let delete = async {
        let (caller, sandbox) = access(&app, &headers)?;
        find(&app, &caller, &id).await?;
        let ended = sandbox.delete(&id).await;
        ended.map_err(|error| ApiError::Unavailable(error.to_string()))?;
        let deleted = app.db.delete_container(&caller.key.id, &id).await;
        deleted.map_err(|error| internal(&error))?;
        Ok(Json(
            json!({"id": id, "object": "container.deleted", "deleted": true}),
        ))
    };
    respond(delete.await)
}

/// The files that are in a container now. The code can have changed them in the background too.
async fn current(
    app: &App,
    sandbox: &Sandbox,
    container: &str,
) -> Result<Vec<ContainerFile>, ApiError> {
    let found = sandbox.files(container).await;
    let found = answered(app, container, found).await?;
    let known = app.db.container_files(container).await;
    let known = known.map_err(|error| internal(&error))?;
    for file in &known {
        if !found.iter().any(|entry| entry.path == file.path) {
            let deleted = app.db.delete_container_file(&file.id).await;
            deleted.map_err(|error| internal(&error))?;
        }
    }
    let mut changed = Vec::new();
    for entry in found {
        let old = known.iter().find(|file| file.path == entry.path);
        if old.is_none_or(|file| file.bytes != entry.bytes) {
            changed.push(ContainerFile {
                id: new_id("cfile_"),
                container_id: container.to_owned(),
                path: entry.path,
                bytes: entry.bytes,
                by_user: false,
                created_at: now_ms(),
            });
        }
    }
    let saved = app.db.put_container_files(&changed).await;
    saved.map_err(|error| internal(&error))?;
    let files = app.db.container_files(container).await;
    files.map_err(|error| internal(&error))
}

pub async fn list_files(
    app: State<Arc<App>>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Query(query): Query<ListItemsQuery>,
) -> Response {
    let list = async {
        let (caller, sandbox) = access(&app, &headers)?;
        running(&app, &caller, &id).await?;
        let files = current(&app, &sandbox, &id).await?;
        page(files, query, |file| &file.id, file_json)
    };
    respond(list.await)
}

pub async fn create_file(
    app: State<Arc<App>>,
    headers: HeaderMap,
    Path(id): Path<String>,
    body: Body,
) -> Response {
    let create = async {
        let (caller, sandbox) = access(&app, &headers)?;
        running(&app, &caller, &id).await?;
        let form = MediaBody::read_up_to(MAX_FILE + FORM_BYTES, &headers, body).await?;
        let (name, data) = if let Some((name, data)) = form.file("file") {
            (clean_name(name), data.to_vec())
        } else if let Some(file) = form.text("file_id") {
            uploaded(&app, &caller, file).await?
        } else {
            return Err(ApiError::BadRequest(
                "the body must be a form with the file in \"file\", or have a \"file_id\""
                    .to_owned(),
            ));
        };
        let file = put(&app, &sandbox, &id, name, data).await?;
        Ok(Json(file_json(&file)))
    };
    respond(create.await)
}

/// A file of a running container, as it was seen last.
async fn known_file(
    app: &App,
    caller: &Caller,
    container: &str,
    id: &str,
) -> Result<ContainerFile, ApiError> {
    running(app, caller, container).await?;
    let files = app.db.container_files(container).await;
    let files = files.map_err(|error| internal(&error))?;
    let file = files.into_iter().find(|file| file.id == id);
    file.ok_or_else(|| ApiError::Missing(format!("file {id:?} in the container")))
}

pub async fn get_file(
    app: State<Arc<App>>,
    headers: HeaderMap,
    Path((id, file)): Path<(String, String)>,
) -> Response {
    let get = async {
        let (caller, _) = access(&app, &headers)?;
        let file = known_file(&app, &caller, &id, &file).await?;
        Ok(Json(file_json(&file)))
    };
    respond(get.await)
}

pub async fn delete_file(
    app: State<Arc<App>>,
    headers: HeaderMap,
    Path((id, file)): Path<(String, String)>,
) -> Response {
    let delete = async {
        let (caller, sandbox) = access(&app, &headers)?;
        let file = known_file(&app, &caller, &id, &file).await?;
        let removed = match sandbox.remove(&id, &file.path).await {
            // The code was faster.
            Err(Error::NoFile) => Ok(()),
            removed => removed,
        };
        answered(&app, &id, removed).await?;
        let deleted = app.db.delete_container_file(&file.id).await;
        deleted.map_err(|error| internal(&error))?;
        Ok(Json(
            json!({"id": file.id, "object": "container.file.deleted", "deleted": true}),
        ))
    };
    respond(delete.await)
}

pub async fn download(
    app: State<Arc<App>>,
    headers: HeaderMap,
    Path((id, file)): Path<(String, String)>,
) -> Response {
    let download = async {
        let (caller, sandbox) = access(&app, &headers)?;
        let file = known_file(&app, &caller, &id, &file).await?;
        let data = sandbox.get(&id, &file.path).await;
        let data = answered(&app, &id, data).await?;
        let name = file.path.rsplit('/').next().unwrap_or_default();
        Ok((files::download_headers(name), data))
    };
    respond(download.await)
}
