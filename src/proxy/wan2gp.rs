//! `WanGP` servers with the plugin from `integrations/wan2gp`.
//!
//! The plugin knows only jobs with settings of `WanGP`. Requests are translated into them, and the
//! results into answers in the format of `OpenAI`, so the rest of llama-lb treats them like those of
//! other engines.

use std::{fmt::Display, time::Duration};

use axum::{
    body::Bytes,
    http::{self, HeaderMap, StatusCode, header},
};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use reqwest::{Method, RequestBuilder, Response};
use serde_json::{Map, Value, json};
use tokio::{
    runtime::Handle,
    time::{Instant, sleep},
};

use super::{
    forward::{Endpoint, SendError, Target, new_id, send_request},
    media::{MediaBody, Part},
};
use crate::{
    config::{Api, Backend},
    db::now_ms,
    error::ApiError,
    jobs::{self, LOST_AFTER, POLL_INTERVAL, POLL_TIMEOUT},
    state::App,
};

/// Fields that ask for nothing, or for something that has no effect on the result.
pub const IGNORED: [&str; 3] = ["model", "user", "partial_images"];
/// The same fields in both.
const SETTINGS: [&str; 5] = [
    "prompt",
    "negative_prompt",
    "seed",
    "num_inference_steps",
    "guidance_scale",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Image,
    Video,
}

/// Something for `WanGP` to make.
#[derive(Debug)]
pub struct Task {
    pub kind: Kind,
    pub settings: Map<String, Value>,
    /// Pictures, by the input of `WanGP` they are for.
    pub files: Vec<(&'static str, Bytes)>,
}

impl Task {
    pub fn new(kind: Kind) -> Self {
        Self {
            kind,
            settings: Map::new(),
            files: Vec::new(),
        }
    }

    pub fn set(&mut self, name: &str, value: impl Into<Value>) {
        self.settings.insert(name.to_owned(), value.into());
    }
}

/// How the client wants its pictures.
#[derive(Debug)]
pub struct Output {
    pub format: String,
    stream: bool,
    /// `image_generation` or `image_edit`.
    event: &'static str,
}

impl Output {
    pub fn new(event: &'static str) -> Self {
        Self {
            format: "png".to_owned(),
            stream: false,
            event,
        }
    }

    /// Reads a field of a request, and returns whether it is one about the output.
    pub fn read(&mut self, name: &str, value: &Value) -> Result<bool, ApiError> {
        match name {
            "output_format" => {
                let format = value.as_str().unwrap_or_default();
                if !matches!(format, "png" | "jpeg" | "webp") {
                    return Err(invalid("\"output_format\" must be png, jpeg or webp"));
                }
                format.clone_into(&mut self.format);
            }
            "response_format" => {
                if value != "b64_json" {
                    return Err(invalid(
                        "this model can only answer with \"response_format\": \"b64_json\"",
                    ));
                }
            }
            "stream" => self.stream = value == true || value == "true",
            _ => return Ok(false),
        }
        Ok(true)
    }
}

/// A number, which forms have as text.
pub fn number(value: &Value) -> Option<f64> {
    value
        .as_f64()
        .or_else(|| value.as_str()?.trim().parse().ok())
}

/// The value of `n`.
pub fn count(value: &Value) -> Result<f64, ApiError> {
    number(value)
        .filter(|n| *n >= 1.0 && n.fract() == 0.0)
        .ok_or_else(|| invalid("\"n\" must be a whole number of at least 1"))
}

pub fn invalid(message: impl Into<String>) -> ApiError {
    ApiError::BadRequest(message.into())
}

/// Translates a request for pictures or a video.
fn translate(endpoint: Endpoint, body: &MediaBody) -> Result<(Task, Output), ApiError> {
    let is_video = endpoint.api == Api::Videos;
    let is_edit = endpoint.path == "/v1/images/edits";
    if !is_video && !is_edit && endpoint.path != "/v1/images/generations" {
        return Err(invalid("this model makes no masks"));
    }
    let mut task = Task::new(if is_video { Kind::Video } else { Kind::Image });
    let mut output = Output::new(if is_edit {
        "image_edit"
    } else {
        "image_generation"
    });
    let mut add = |name: &str, value: Value| add_field(&mut task, &mut output, name, value);
    match body {
        MediaBody::Json(fields) => {
            for (name, value) in fields {
                add(name, value.clone())?;
            }
        }
        MediaBody::Form(parts) => {
            for part in parts.iter().filter(|part| !part.is_file()) {
                let text = std::str::from_utf8(part.data())
                    .map_err(|_| invalid(format!("{:?} is not a text", part.name())))?;
                add(part.name(), text.into())?;
            }
            for part in parts.iter().filter(|part| part.is_file()) {
                add_file(&mut task, is_edit, part)?;
            }
        }
    }
    if is_edit && task.files.is_empty() {
        return Err(invalid("\"image\" is missing, which must be a file"));
    }
    Ok((task, output))
}

fn add_field(
    task: &mut Task,
    output: &mut Output,
    name: &str,
    value: Value,
) -> Result<(), ApiError> {
    if value.is_null() || IGNORED.contains(&name) {
        return Ok(());
    }
    let is_video = task.kind == Kind::Video;
    if !is_video && output.read(name, &value)? {
        return Ok(());
    }
    match name {
        _ if SETTINGS.contains(&name) => task.set(name, value),
        "size" | "quality" | "background" | "moderation" if value == "auto" => {}
        "size" => task.set("resolution", value),
        "loras" => {
            let list = value.as_str().map(serde_json::from_str);
            let list = list.unwrap_or(Ok(value));
            task.set(name, list.map_err(|_| invalid("\"loras\" is not JSON"))?);
        }
        "seconds" if is_video => {
            let seconds = number(&value).filter(|n| *n > 0.0 && n.is_finite());
            let seconds = seconds.ok_or_else(|| invalid("\"seconds\" must be a number above 0"))?;
            task.set("video_length", format!("{seconds}s"));
        }
        "n" if !is_video => {
            count(&value)?;
            task.set("batch_size", value);
        }
        "image" | "image[]" | "mask" | "first_frame" | "last_frame" | "input_reference" => {
            return Err(invalid(format!("{name:?} must be a file in a form")));
        }
        _ => return Err(invalid(format!("this model has no field {name:?}"))),
    }
    Ok(())
}

fn add_file(task: &mut Task, is_edit: bool, part: &Part) -> Result<(), ApiError> {
    let input = match (part.name(), task.kind) {
        ("image" | "image[]", Kind::Image) if is_edit => "image_refs",
        ("first_frame" | "input_reference", Kind::Video) => "image_start",
        ("last_frame", Kind::Video) => "image_end",
        ("mask", Kind::Image) => return Err(invalid("this model takes no masks")),
        (name, _) => return Err(invalid(format!("this model takes no file {name:?}"))),
    };
    if input != "image_refs" && task.files.iter().any(|(known, _)| *known == input) {
        return Err(invalid(format!("{:?} is one file too many", part.name())));
    }
    task.files.push((input, part.data().clone()));
    Ok(())
}

/// The connection to the plugin of a backend.
struct Plugin<'a> {
    app: &'a App,
    backend: &'a Backend,
    target: Target<'a>,
}

impl<'a> Plugin<'a> {
    fn new(app: &'a App, backend: &'a Backend, endpoint: Endpoint) -> Self {
        Self {
            app,
            backend,
            target: Target::local(backend, endpoint),
        }
    }

    fn request(&self, method: Method, path: impl Display) -> RequestBuilder {
        let base = self.backend.base_url.trim_end_matches('/');
        self.app.http.request(method, format!("{base}{path}"))
    }

    async fn send(&self, request: RequestBuilder) -> Result<Response, SendError> {
        send_request(request, &self.target, &HeaderMap::new()).await
    }
}

/// Removes a job when dropped, whether it is running or has ended.
pub struct Cancel(Option<RequestBuilder>);

impl Cancel {
    /// `request` removes the job.
    pub const fn new(request: RequestBuilder) -> Self {
        Self(Some(request))
    }

    /// Leaves the job alone.
    pub fn disarm(mut self) {
        self.0 = None;
    }
}

impl Drop for Cancel {
    fn drop(&mut self) {
        let (Some(request), Ok(runtime)) = (self.0.take(), Handle::try_current()) else {
            return;
        };
        runtime.spawn(async move {
            // The job may still be on its way there.
            for _ in 0..3 {
                let Some(request) = request.try_clone() else {
                    return;
                };
                let answer = request.timeout(POLL_TIMEOUT).send().await;
                if answer.is_ok_and(|answer| answer.status() != StatusCode::NOT_FOUND) {
                    return;
                }
                sleep(Duration::from_secs(1)).await;
            }
        });
    }
}

/// Uploads the files of a task and queues it. An answer without success is the plugin's refusal.
pub async fn queue(
    app: &App,
    backend: &Backend,
    endpoint: Endpoint,
    id: &str,
    task: &Task,
) -> Result<(Response, Cancel), SendError> {
    let plugin = Plugin::new(app, backend, endpoint);
    let mut files: Map<String, Value> = Map::new();
    for (index, (input, data)) in task.files.iter().enumerate() {
        let file = format!("{id}-{index}");
        let request = plugin.request(Method::PUT, format_args!("/files/{file}"));
        let response = plugin.send(request.body(data.clone())).await?;
        if !response.status().is_success() {
            return Ok((response, Cancel(None)));
        }
        let ids = files.entry(*input).or_insert_with(|| json!([]));
        if let Some(ids) = ids.as_array_mut() {
            ids.push(file.into());
        }
    }
    let body = json!({
        "model": plugin.target.model,
        "kind": match task.kind {
            Kind::Image => "image",
            Kind::Video => "video",
        },
        "settings": task.settings,
        "files": files,
    });
    let path = format!("/jobs/{id}");
    let mut cancel = plugin.request(Method::DELETE, &path);
    if let Some(key) = &backend.api_key {
        cancel = cancel.bearer_auth(key.expose());
    }
    let mut cancel = Cancel::new(cancel);
    let request = plugin.request(Method::PUT, &path).json(&body);
    let response = plugin.send(request).await?;
    if !response.status().is_success() {
        cancel.0 = None;
    }
    Ok((response, cancel))
}

/// Makes pictures, or starts a video. The answer is in the format of `OpenAI`.
pub async fn generate(
    app: &App,
    backend: &Backend,
    endpoint: Endpoint,
    body: &MediaBody,
) -> Result<Result<Response, SendError>, ApiError> {
    let (task, output) = translate(endpoint, body)?;
    Ok(run(app, backend, endpoint, &task, &output).await)
}

async fn run(
    app: &App,
    backend: &Backend,
    endpoint: Endpoint,
    task: &Task,
    output: &Output,
) -> Result<Response, SendError> {
    let id = new_id(match task.kind {
        Kind::Image => "image_",
        Kind::Video => "video_",
    });
    let (response, cancel) = queue(app, backend, endpoint, &id, task).await?;
    let status = response.status();
    if !status.is_success() {
        return Ok(failure(status, &message(response).await));
    }
    if task.kind == Kind::Video {
        // From here on, the caller follows it.
        cancel.disarm();
        let setting = |name: &str| task.settings.get(name);
        let seconds = setting("video_length").and_then(Value::as_str);
        let seconds = seconds.map(|seconds| seconds.trim_end_matches('s').into());
        let video = video(
            &id,
            setting("prompt"),
            setting("resolution"),
            seconds.as_ref(),
        );
        return Ok(answer(StatusCode::OK, &video));
    }
    let plugin = Plugin::new(app, backend, endpoint);
    let path = format!("/jobs/{id}");
    let ask = || plugin.send(plugin.request(Method::GET, &path).timeout(POLL_TIMEOUT));
    let end = wait(&id, ask).await?;
    if end["status"] != "completed" {
        let message = end["error"]["message"].as_str();
        let message = message.unwrap_or("the job was cancelled in WanGP");
        return Ok(failure(StatusCode::INTERNAL_SERVER_ERROR, message));
    }
    let mut pictures = Vec::new();
    for index in 0..end["files"].as_array().map_or(0, Vec::len) {
        let path = format!("/jobs/{id}/files/{index}?format={}", output.format);
        let response = plugin.send(plugin.request(Method::GET, path)).await?;
        let status = response.status();
        if !status.is_success() {
            return Ok(failure(
                StatusCode::INTERNAL_SERVER_ERROR,
                &message(response).await,
            ));
        }
        let data = response.bytes().await;
        let data = data.map_err(|error| SendError::Lost(error.without_url().to_string()))?;
        pictures.push(STANDARD.encode(data));
    }
    drop(cancel);
    Ok(show(pictures, output))
}

/// Asks for the state of a job until it has ended.
pub async fn wait<F>(id: &str, ask: impl Fn() -> F + Send) -> Result<Value, SendError>
where
    F: Future<Output = Result<Response, SendError>> + Send,
{
    let mut last_contact = Instant::now();
    loop {
        match ask().await {
            Ok(response) if response.status() == StatusCode::NOT_FOUND => {
                return Err(SendError::Lost("it no longer knows the job".to_owned()));
            }
            Ok(response) if response.status().is_success() => {
                if let Ok(state) = response.json::<Value>().await {
                    last_contact = Instant::now();
                    if jobs::has_ended(&state) {
                        return Ok(state);
                    }
                }
            }
            Ok(_) => {}
            Err(error) => tracing::debug!(id, "job status: {error}"),
        }
        if last_contact.elapsed() >= LOST_AFTER {
            return Err(SendError::TimedOut);
        }
        sleep(POLL_INTERVAL).await;
    }
}

/// The answer with the encoded pictures.
pub fn show(pictures: Vec<String>, output: &Output) -> Response {
    let created = now_ms() / 1000;
    if !output.stream {
        let data: Vec<_> = pictures
            .into_iter()
            .map(|picture| json!({"b64_json": picture}))
            .collect();
        let body = json!({"created": created, "data": data, "output_format": output.format});
        return answer(StatusCode::OK, &body);
    }
    let kind = format!("{}.completed", output.event);
    let mut events = String::new();
    for picture in pictures {
        let data = json!({
            "type": kind,
            "b64_json": picture,
            "created_at": created,
            "output_format": output.format,
        });
        for text in ["event: ", &kind, "\ndata: ", &data.to_string(), "\n\n"] {
            events.push_str(text);
        }
    }
    response(StatusCode::OK, "text/event-stream", events)
}

/// The description of a new video.
pub fn video(
    id: &str,
    prompt: Option<&Value>,
    size: Option<&Value>,
    seconds: Option<&Value>,
) -> Value {
    json!({
        "id": id,
        "object": "video",
        "created_at": now_ms() / 1000,
        "status": "queued",
        "progress": 0,
        "prompt": prompt,
        "size": size,
        "seconds": seconds,
    })
}

/// Why the plugin refused something.
pub async fn message(response: Response) -> String {
    let status = response.status();
    let body: Value = response.json().await.unwrap_or_default();
    let message = body["error"]["message"].as_str();
    message.map_or_else(|| format!("WanGP answered {status}"), str::to_owned)
}

pub fn failure(status: StatusCode, message: &str) -> Response {
    let kind = if status.is_client_error() {
        "invalid_request_error"
    } else {
        "server_error"
    };
    let error = json!({"message": message, "type": kind, "param": null, "code": null});
    answer(status, &json!({"error": error}))
}

/// Why a request was refused, for the request log. It is kept with the answer, whose body is only
/// passed on.
#[derive(Debug, Clone)]
pub struct Refusal(pub String);

pub fn answer(status: StatusCode, body: &Value) -> Response {
    let mut response = response(status, "application/json", body.to_string());
    if let Some(message) = body["error"]["message"]
        .as_str()
        .filter(|_| !status.is_success())
    {
        response
            .extensions_mut()
            .insert(Refusal(message.to_owned()));
    }
    response
}

fn response(status: StatusCode, content_type: &'static str, body: String) -> Response {
    let mut response = http::Response::new(body);
    *response.status_mut() = status;
    let content_type = http::HeaderValue::from_static(content_type);
    response
        .headers_mut()
        .insert(header::CONTENT_TYPE, content_type);
    response.into()
}

#[cfg(test)]
mod tests {
    use reqwest::multipart::{Form, Part as FormPart};

    use super::*;
    use crate::{
        config::Engine,
        health, jobs,
        testing::{KEY, TestServer, Wan2gpMock, dead_url, eventually},
    };

    const GENERATIONS: &str = "/v1/images/generations";
    const EDITS: &str = "/v1/images/edits";

    /// Only a1 makes pictures and videos, one at a time.
    async fn server(url: String) -> TestServer {
        TestServer::start(|c| {
            let backend = &mut c.backends[0];
            backend.base_url = url;
            backend.engine = Engine::Wan2gp;
            backend.api = vec![Api::Images, Api::Videos];
            backend.slots = 1;
            backend.upstream_model = Some("ltx2_22B".into());
        })
        .await
    }

    async fn json(response: Response) -> Value {
        response.json().await.unwrap()
    }

    async fn form(server: &TestServer, path: &str, form: Form) -> Response {
        let request = server.http.post(server.url(path)).bearer_auth(KEY);
        request.multipart(form).send().await.unwrap()
    }

    fn file(data: &'static [u8]) -> FormPart {
        FormPart::bytes(data).file_name("a.png")
    }

    async fn delete(server: &TestServer, path: &str) -> u16 {
        let request = server.http.delete(server.url(path)).bearer_auth(KEY);
        request.send().await.unwrap().status().as_u16()
    }

    #[tokio::test]
    async fn pictures_are_made_with_the_settings_of_wangp() {
        let mock = Wan2gpMock::start().await;
        mock.automatic(true);
        let server = server(mock.url()).await;
        let body = json!({
            "model": "default", "prompt": "a lighthouse", "negative_prompt": "fog", "n": 2,
            "size": "1024x768", "seed": 7, "num_inference_steps": 4, "guidance_scale": 1.5,
            "loras": [{"name": "style.safetensors", "scale": 0.5}], "output_format": "webp",
            "quality": "auto", "user": "me", "response_format": "b64_json",
        });
        let response = server.post(GENERATIONS, &body).await;
        assert_eq!(response.status(), 200);
        assert_eq!(response.headers()["x-llama-lb-target"], "a1");
        let answer = json(response).await;
        let picture = |index: u32| STANDARD.encode(format!("{index}?format=webp"));
        assert_eq!(
            answer["data"],
            json!([{"b64_json": picture(0)}, {"b64_json": picture(1)}])
        );
        eventually(|| server.in_flight() == 0).await;
        eventually(|| !server.app.metrics.recent("a1").is_empty()).await;
        assert_eq!(server.app.metrics.recent("a1")[0].status, 200);
        // Nobody can ask for them again.
        eventually(|| mock.jobs().is_empty()).await;

        mock.automatic(false);
        let answer = async { server.post(GENERATIONS, &body).await };
        let look = async {
            eventually(|| mock.jobs().len() == 1).await;
            assert_eq!(server.in_flight(), 1);
            let seen = mock.jobs().remove(0).body;
            assert_eq!(
                seen,
                json!({"model": "ltx2_22B", "kind": "image", "files": {}, "settings": {
                    "prompt": "a lighthouse", "negative_prompt": "fog", "batch_size": 2,
                    "resolution": "1024x768", "seed": 7, "num_inference_steps": 4,
                    "guidance_scale": 1.5, "loras": [{"name": "style.safetensors", "scale": 0.5}],
                }})
            );
            mock.change("failed");
        };
        let (answer, ()) = tokio::join!(answer, look);
        assert_eq!(answer.status(), 500);
        assert_eq!(json(answer).await["error"]["message"], "out of memory");
    }

    #[tokio::test]
    async fn edits_upload_their_pictures() {
        let mock = Wan2gpMock::start().await;
        let server = server(mock.url()).await;
        let body = Form::new()
            .text("model", "model-a")
            .part("image[]", file(b"first"))
            .part("image[]", file(b"second"))
            .text("prompt", "größer")
            .text("n", "1")
            .text("loras", r#"[{"name": "x"}]"#)
            .text("stream", "true");
        let look = async {
            eventually(|| mock.jobs().len() == 1).await;
            let job = mock.jobs().remove(0);
            assert_eq!(job.body["settings"]["prompt"], "größer");
            assert_eq!(job.body["settings"]["loras"], json!([{"name": "x"}]));
            assert_eq!(mock.input(&job, "image_refs", 0), "first");
            assert_eq!(mock.input(&job, "image_refs", 1), "second");
            mock.change("completed");
        };
        let (response, ()) = tokio::join!(form(&server, EDITS, body), look);
        assert_eq!(response.headers()["content-type"], "text/event-stream");
        let text = response.text().await.unwrap();
        assert!(
            text.starts_with("event: image_edit.completed\ndata: {"),
            "{text}"
        );
        assert!(text.contains(&STANDARD.encode("0?format=png")), "{text}");
    }

    #[tokio::test]
    async fn what_wangp_cannot_do_is_refused_by_name() {
        let mock = Wan2gpMock::start().await;
        let server = server(mock.url()).await;
        for (path, field, value) in [
            (GENERATIONS, "strength", json!(1)),
            (GENERATIONS, "seconds", json!(5)),
            (GENERATIONS, "n", json!(1.5)),
            (GENERATIONS, "response_format", json!("url")),
            (GENERATIONS, "output_format", json!("gif")),
            (GENERATIONS, "quality", json!("high")),
            (EDITS, "image", json!("data:image/png;base64,AAAA")),
            (EDITS, "image", json!(null)),
            ("/v1/videos", "n", json!(2)),
            ("/v1/videos", "seconds", json!("long")),
            ("/v1/videos", "first_frame", json!("/etc/passwd")),
        ] {
            let body = json!({"model": "default", "prompt": "x", field: value});
            let response = server.post(path, &body).await;
            assert_eq!(response.status(), 400, "{path} {body}");
            let error = json(response).await["error"]["message"].to_string();
            assert!(error.contains(field), "{error}");
        }
        for (path, name) in [
            (EDITS, "mask"),
            (GENERATIONS, "image"),
            ("/v1/videos", "image"),
        ] {
            let body = Form::new()
                .text("model", "default")
                .part(name, file(b"picture"));
            assert_eq!(form(&server, path, body).await.status(), 400, "{path}");
        }
        let body = json!({"model": "default"});
        assert_eq!(server.post("/v1/images/mask", &body).await.status(), 400);
        assert_eq!(server.get("/v1/loras?model=default").await.status(), 400);
        assert_eq!(mock.jobs().len(), 0);
        assert_eq!(server.in_flight(), 0);

        // The plugin knows the limits of the models.
        mock.refuse(400, "this model has no LoRAs");
        for path in [GENERATIONS, "/v1/videos"] {
            let response = server.post(path, &body).await;
            assert_eq!(response.status(), 400);
            let error = json(response).await;
            assert_eq!(error["error"]["message"], "this model has no LoRAs");
            assert_eq!(error["error"]["type"], "invalid_request_error");
        }
        let reason = Some("this model has no LoRAs");
        let logged = || server.app.metrics.recent("a1").into_iter();
        eventually(|| logged().filter(|r| r.error.as_deref() == reason).count() == 2).await;
        // It is not the key of the client that is wrong.
        mock.refuse(401, "the key is wrong");
        assert_eq!(server.post(GENERATIONS, &body).await.status(), 502);
    }

    #[tokio::test]
    async fn pictures_nobody_waits_for_are_cancelled() {
        let mock = Wan2gpMock::start().await;
        let server = server(mock.url()).await;
        let body = json!({"model": "default", "prompt": "x"});
        tokio::select! {
            _ = server.post(GENERATIONS, &body) => panic!("the job has not ended"),
            () = eventually(|| mock.jobs().len() == 1) => {}
        }
        eventually(|| mock.jobs()[0].status == "cancelled").await;
        eventually(|| server.in_flight() == 0).await;
    }

    #[tokio::test]
    async fn a_lost_server_ends_the_wait_for_pictures() {
        let mock = Wan2gpMock::start().await;
        let backend = server(mock.url()).await;
        let body = json!({"model": "default", "prompt": "x"});
        let stop = async {
            eventually(|| mock.jobs().len() == 1).await;
            drop(mock);
        };
        let (response, ()) = tokio::join!(backend.post(GENERATIONS, &body), stop);
        assert_eq!(response.status(), 502);
        let dead = server(dead_url().await).await;
        assert_eq!(dead.post(GENERATIONS, &body).await.status(), 502);
    }

    #[tokio::test]
    async fn a_video_is_followed_until_its_end() {
        let mock = Wan2gpMock::start().await;
        let server = server(mock.url()).await;
        let body = Form::new()
            .text("model", "default")
            .text("prompt", "waves")
            .text("size", "832x480")
            .text("seconds", "2.5")
            .part("input_reference", file(b"start"))
            .part("last_frame", file(b"end"));
        let response = form(&server, "/v1/videos", body).await;
        assert_eq!(response.status(), 200);
        let video = json(response).await;
        assert_eq!(
            (&video["model"], &video["status"], &video["seconds"]),
            (&json!("default"), &json!("queued"), &json!("2.5"))
        );
        let job = mock.jobs().remove(0);
        assert_eq!(video["id"], job.id);
        assert_eq!(job.body["kind"], "video");
        assert_eq!(job.body["settings"]["video_length"], "2.5s");
        assert_eq!(mock.input(&job, "image_start", 0), "start");
        assert_eq!(mock.input(&job, "image_end", 0), "end");

        let path = format!("/v1/videos/{}", job.id);
        mock.change("in_progress");
        while json(server.get(&path).await).await["progress"] != 40 {
            sleep(POLL_INTERVAL).await;
        }
        assert_eq!(server.in_flight(), 1);

        // What a shutdown does: the job stays unfinished.
        server.app.shutdown.send_replace(true);
        eventually(|| server.in_flight() == 0).await;
        server.app.shutdown.send_replace(false);
        jobs::resume(&server.app).await.unwrap();
        assert_eq!(server.in_flight(), 1);

        mock.change("completed");
        eventually(|| server.in_flight() == 0).await;
        let done = json(server.get(&path).await).await;
        assert_eq!(
            (&done["status"], &done["model"], &done["object"]),
            (&json!("completed"), &json!("default"), &json!("video"))
        );
        assert!(done["completed_at"].is_i64());
        for (query, expected) in [
            ("", "0?"),
            ("?variant=video", "0?"),
            ("?variant=thumbnail", "0?variant=thumbnail"),
        ] {
            let content = server.get(&format!("{path}/content{query}")).await;
            assert_eq!(content.text().await.unwrap(), expected);
        }
        assert_eq!(delete(&server, &path).await, 200);
        assert_eq!(mock.jobs().len(), 0);
        assert_eq!(server.get(&path).await.status(), 404);
    }

    #[tokio::test]
    async fn videos_fail_and_are_cancelled() {
        let mock = Wan2gpMock::start().await;
        let server = server(mock.url()).await;
        let body = json!({"model": "default", "prompt": "waves"});
        let video = json(server.post("/v1/videos", &body).await).await;
        mock.change("failed");
        eventually(|| server.in_flight() == 0).await;
        let path = format!("/v1/videos/{}", video["id"].as_str().unwrap());
        let failed = json(server.get(&path).await).await;
        assert_eq!(failed["status"], "failed");
        assert_eq!(failed["error"]["message"], "out of memory");

        let video = json(server.post("/v1/videos", &body).await).await;
        let path = format!("/v1/videos/{}", video["id"].as_str().unwrap());
        assert_eq!(delete(&server, &path).await, 200);
        assert_eq!(mock.jobs()[1].status, "cancelled");
        eventually(|| server.in_flight() == 0).await;
    }

    #[tokio::test]
    async fn the_abilities_of_a_model_are_read() {
        let mock = Wan2gpMock::start().await;
        let server = server(mock.url()).await;
        let snapshot = server.app.live.snapshot();
        let (backend, pool) = snapshot.backends().next().unwrap();
        health::check(&server.app, backend, pool).await;
        let models = json(server.get("/v1/models").await).await;
        let models = models["data"].as_array().unwrap();
        let model = models.iter().find(|m| m["id"] == "model-a").unwrap();
        assert_eq!(model["capabilities"]["fps"], 24);
    }
}
