//! Requests in the format of `OpenAI`, for which a `ComfyUI` server executes a configured workflow.

use std::{
    collections::{HashMap, HashSet},
    io::Cursor,
};

use axum::{
    body::Bytes,
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response as Answer},
};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use image::ImageFormat;
use reqwest::{
    Method, RequestBuilder, Response,
    multipart::{Form, Part as FormPart},
};
use serde_json::{Map, Value, json};

use super::{
    emulated::new_id,
    template::{self, Graph},
    url,
};
use crate::{
    config::{Api, Backend, Purpose},
    db::MediaJob,
    error::ApiError,
    jobs::{self, POLL_TIMEOUT},
    proxy::{
        forward::{Endpoint, SendError, Target, send_request},
        media::{MediaBody, Part},
        stills, videos,
        wan2gp::{self, Cancel, IGNORED, Output, count, invalid, number},
    },
    state::App,
};

/// Endings of the files that nodes save as videos.
const VIDEOS: [&str; 5] = [".mp4", ".webm", ".mkv", ".mov", ".gif"];

/// A request that `ComfyUI` can execute.
#[derive(Debug)]
pub struct Job {
    purpose: Purpose,
    workflow: Graph,
    /// Pictures, by the names that the workflow uses for them.
    files: Vec<(String, Bytes)>,
    output: Output,
    /// How a video is described to the client.
    shown: Map<String, Value>,
}

/// What the workflows of these backends can do together, if nothing else makes media for a model.
pub fn capabilities<'a>(backends: impl Iterator<Item = &'a Backend>) -> Option<Value> {
    let backends: Vec<_> = backends.collect();
    let is_ours = |backend: &&Backend| backend.workflows != crate::config::Workflows::default();
    if backends.is_empty() || !backends.iter().all(is_ours) {
        return None;
    }
    let workflows = |purpose| {
        backends
            .iter()
            .filter_map(move |b| b.workflows.get(purpose))
    };
    let has = |purpose| workflows(purpose).next().is_some();
    let takes = |purpose, name: &str| {
        workflows(purpose).any(|workflow| {
            template::placeholders(workflow)
                .iter()
                .any(|p| p.name == name)
        })
    };
    let references = |workflow| {
        let placeholders = template::placeholders(workflow);
        let names = placeholders.iter().map(|p| p.name);
        let names: HashSet<_> = names.filter(|name| template::is_reference(name)).collect();
        names.len()
    };
    let references = workflows(Purpose::Edits).map(references).max();
    Some(json!({
        "image_generation": has(Purpose::Generations),
        "image_edit": has(Purpose::Edits),
        "max_reference_images": references.unwrap_or(0),
        "mask": takes(Purpose::Edits, "mask"),
        "video_generation": has(Purpose::Videos),
        "first_frame": takes(Purpose::Videos, "first_frame"),
        "last_frame": takes(Purpose::Videos, "last_frame"),
    }))
}

/// Collects the values for the placeholders of a workflow.
struct Reader<'a> {
    purpose: Purpose,
    placeholders: Vec<template::Placeholder<'a>>,
    values: HashMap<String, Value>,
    files: Vec<(String, Bytes)>,
    output: Output,
    shown: Map<String, Value>,
}

/// Fills the workflow for a request.
pub fn translate(backend: &Backend, endpoint: Endpoint, body: &MediaBody) -> Result<Job, ApiError> {
    let (purpose, event) = match (endpoint.api, endpoint.path) {
        (Api::Videos, _) => (Purpose::Videos, ""),
        (_, "/v1/images/generations") => (Purpose::Generations, "image_generation"),
        (_, "/v1/images/edits") => (Purpose::Edits, "image_edit"),
        _ => return Err(invalid("this model makes no masks")),
    };
    let workflow = backend.workflows.get(purpose).ok_or_else(|| {
        invalid(format!(
            "this model has no workflow for {}",
            purpose.as_str()
        ))
    })?;
    let mut reader = Reader {
        purpose,
        placeholders: template::placeholders(workflow),
        values: HashMap::new(),
        files: Vec::new(),
        output: Output::new(event),
        shown: Map::new(),
    };
    match body {
        MediaBody::Json(fields) => {
            for (name, value) in fields {
                reader.field(name, value)?;
            }
        }
        MediaBody::Form(parts) => {
            for part in parts {
                if part.is_file() {
                    reader.file(part)?;
                    continue;
                }
                let text = std::str::from_utf8(part.data())
                    .map_err(|_| invalid(format!("{:?} is not a text", part.name())))?;
                let is_prose = matches!(part.name(), "prompt" | "negative_prompt");
                let value = if is_prose {
                    text.into()
                } else {
                    template::typed(text)
                };
                reader.field(part.name(), &value)?;
            }
        }
    }
    reader.finish(backend, workflow)
}

impl Reader<'_> {
    fn has(&self, name: &str) -> bool {
        self.placeholders.iter().any(|p| p.name == name)
    }

    fn set(&mut self, name: &str, value: impl Into<Value>) {
        self.values.insert(name.to_owned(), value.into());
    }

    fn field(&mut self, name: &str, value: &Value) -> Result<(), ApiError> {
        if value.is_null() || IGNORED.contains(&name) {
            return Ok(());
        }
        let is_video = self.purpose == Purpose::Videos;
        if !is_video && self.output.read(name, value)? {
            return Ok(());
        }
        match name {
            // A name of a file on the server would show what others have uploaded.
            "image[]" | "input_reference" => return Err(not_a_file(name)),
            _ if template::is_file(name) => return Err(not_a_file(name)),
            "size" | "quality" | "background" | "moderation" if value == "auto" => return Ok(()),
            "size" if self.has("width") && self.has("height") => {
                let sides = value.as_str().and_then(|size| size.split_once('x'));
                let side = |text: &str| text.parse::<u32>().ok().filter(|side| *side > 0);
                let sides = sides.and_then(|(w, h)| Some((side(w)?, side(h)?)));
                let (width, height) =
                    sides.ok_or_else(|| invalid("\"size\" must look like 1024x768"))?;
                self.set("width", width);
                self.set("height", height);
            }
            "seconds" if is_video && (self.has("frames") || self.has("seconds")) => {
                let seconds = number(value).filter(|n| *n > 0.0 && n.is_finite());
                let seconds =
                    seconds.ok_or_else(|| invalid("\"seconds\" must be a number above 0"))?;
                self.set(name, seconds);
            }
            "n" if !is_video => {
                let wanted = count(value)?;
                if self.has(name) {
                    self.set(
                        name,
                        whole(wanted).ok_or_else(|| invalid("\"n\" is too large"))?,
                    );
                } else if wanted > 1.0 {
                    return Err(invalid(
                        "this model makes one picture at a time, so \"n\" must be 1",
                    ));
                }
            }
            "prompt" | "negative_prompt" if !value.is_string() => {
                return Err(invalid(format!("{name:?} must be a text")));
            }
            _ if !self.has(name) => {
                return Err(invalid(format!("this model has no field {name:?}")));
            }
            // A list would be a link to another node.
            _ if value.is_array() || value.is_object() => {
                return Err(invalid(format!("{name:?} must be a text or a number")));
            }
            _ => self.set(name, value.clone()),
        }
        if matches!(name, "prompt" | "size" | "seconds") {
            let text = value
                .as_str()
                .map_or_else(|| value.to_string(), str::to_owned);
            self.shown.insert(name.to_owned(), text.into());
        }
        Ok(())
    }

    fn file(&mut self, part: &Part) -> Result<(), ApiError> {
        let name = match (self.purpose, part.name()) {
            (Purpose::Edits, "image" | "image[]") => {
                let is_image = |(name, _): &&(String, Bytes)| name.starts_with("image");
                match self.files.iter().filter(is_image).count() {
                    0 => "image".to_owned(),
                    others => format!("image_{}", others + 1),
                }
            }
            (Purpose::Videos, "input_reference") => "first_frame".to_owned(),
            (_, name) => name.to_owned(),
        };
        if !template::is_file(&name) || !self.has(&name) {
            let name = part.name();
            return Err(invalid(format!(
                "this model takes no file {name:?}, or fewer of them"
            )));
        }
        if self.files.iter().any(|(known, _)| *known == name) {
            return Err(invalid(format!("{:?} is one file too many", part.name())));
        }
        self.files.push((name, part.data().clone()));
        Ok(())
    }

    fn finish(mut self, backend: &Backend, workflow: &Graph) -> Result<Job, ApiError> {
        if let Some(seconds) = self.values.get("seconds").and_then(Value::as_f64) {
            let default = self.placeholders.iter().find(|p| p.name == "fps");
            let default = default.and_then(|p| p.default).map(template::typed);
            let fps = self.values.get("fps").cloned().or(default);
            if self.has("frames") {
                let frames = fps
                    .as_ref()
                    .and_then(number)
                    .map(|fps| (seconds * fps).round() + 1.0);
                let frames = frames.and_then(whole);
                let frames = frames.ok_or_else(|| invalid("\"seconds\" is too large"))?;
                self.set("frames", frames);
            }
        }
        for (name, value) in [
            ("seed", rand::random::<u32>().into()),
            ("n", 1.into()),
            ("negative_prompt", "".into()),
        ] {
            // A default of the workflow is better.
            let has_default = self
                .placeholders
                .iter()
                .any(|p| p.name == name && p.default.is_some());
            if !has_default {
                self.values.entry(name.to_owned()).or_insert(value);
            }
        }
        let model = backend.upstream_model.as_ref().unwrap_or(&backend.model);
        self.set("model", model.as_str());
        // Everybody shares one folder, so the names must not be guessed.
        let id = new_id();
        let mut files = Vec::new();
        for (index, (name, data)) in std::mem::take(&mut self.files).into_iter().enumerate() {
            let extension = image::guess_format(&data)
                .ok()
                .and_then(|format| format.extensions_str().first())
                .unwrap_or(&"png");
            let file = format!("llama-lb-{id}-{index}.{extension}");
            self.set(&name, file.as_str());
            files.push((file, data));
        }
        let workflow = template::fill(workflow, &self.values).map_err(|name| {
            if template::is_file(&name) {
                invalid(format!("{name:?} is missing, which must be a file"))
            } else {
                invalid(format!("{name:?} is missing"))
            }
        })?;
        Ok(Job {
            purpose: self.purpose,
            workflow,
            files,
            output: self.output,
            shown: self.shown,
        })
    }
}

fn not_a_file(name: &str) -> ApiError {
    invalid(format!("{name:?} must be a file in a form"))
}

/// A whole number, if it is not absurdly large.
fn whole(number: f64) -> Option<u32> {
    format!("{number:.0}").parse().ok()
}

/// Requests to the server of a backend.
#[derive(Clone)]
struct Server {
    http: reqwest::Client,
    backend: Backend,
    endpoint: Endpoint,
}

impl Server {
    fn request(&self, method: Method, path: &str) -> Result<RequestBuilder, ApiError> {
        Ok(self.http.request(method, url(&self.backend, path)?))
    }

    async fn send(&self, request: RequestBuilder) -> Result<Response, SendError> {
        let target = Target::local(&self.backend, self.endpoint);
        send_request(request, &target, &HeaderMap::new()).await
    }

    /// The request that stops a job.
    fn cancel(&self, id: &str) -> Result<RequestBuilder, ApiError> {
        let request = self.request(Method::POST, &format!("/api/jobs/{id}/cancel"))?;
        Ok(match &self.backend.api_key {
            Some(key) => request.bearer_auth(key.expose()),
            None => request,
        })
    }

    /// Uploads the files and queues the workflow. The inner error is a refusal, as an answer for the
    /// client.
    async fn start(&self, id: &str, job: Job) -> Result<Result<(), Response>, Failure> {
        for (name, data) in job.files {
            let picture = FormPart::stream(data).file_name(name);
            let form = Form::new().part("image", picture).text("overwrite", "true");
            let request = self.request(Method::POST, "/api/upload/image")?;
            let response = self.send(request.multipart(form)).await?;
            let status = response.status();
            if !status.is_success() {
                return Ok(Err(wan2gp::failure(
                    status,
                    "ComfyUI did not take a picture",
                )));
            }
        }
        let body = json!({
            "prompt": job.workflow,
            "prompt_id": id,
            // Without one, everybody who is connected would hear of it.
            "client_id": format!("llama-lb-{id}"),
        });
        let request = self.request(Method::POST, "/api/prompt")?.json(&body);
        let response = self.send(request).await?;
        let status = response.status();
        let answer: Value = response.json().await.unwrap_or_default();
        if !status.is_success() {
            return Ok(Err(wan2gp::failure(status, &refusal(status, &answer))));
        }
        if answer["prompt_id"] != id {
            return Err(SendError::Lost("it did not queue the prompt under its id".into()).into());
        }
        Ok(Ok(()))
    }

    async fn pictures(&self, end: &Value, format: &str) -> Result<Vec<String>, Failure> {
        let mut pictures = Vec::new();
        for file in files(&end["outputs"], |name| !is_video(name)) {
            let request = self.request(Method::GET, "/api/view")?.query(&query(file));
            let response = self.send(request).await?;
            if !response.status().is_success() {
                return Err(Failure::Broken(
                    "ComfyUI did not hand out its picture".into(),
                ));
            }
            let data = response.bytes().await;
            let data = data.map_err(|error| SendError::Lost(error.without_url().to_string()))?;
            let format = format.to_owned();
            let picture = tokio::task::spawn_blocking(move || convert(&data, &format)).await;
            let picture = picture
                .map_err(anyhow::Error::from)
                .flatten()
                .map_err(|error| {
                    tracing::warn!(
                        backend = self.backend.id,
                        "picture of a workflow: {error:#}"
                    );
                    Failure::Broken("the workflow made a picture that cannot be read".into())
                })?;
            pictures.push(STANDARD.encode(picture));
        }
        if pictures.is_empty() {
            return Err(Failure::Broken("the workflow made no picture".into()));
        }
        Ok(pictures)
    }
}

/// Why there is no result.
enum Failure {
    Send(SendError),
    Api(ApiError),
    /// `ComfyUI` works, but the workflow does not.
    Broken(String),
}

impl From<SendError> for Failure {
    fn from(error: SendError) -> Self {
        Self::Send(error)
    }
}

impl From<ApiError> for Failure {
    fn from(error: ApiError) -> Self {
        Self::Api(error)
    }
}

/// Makes pictures, or starts a video. The answer is in the format of `OpenAI`.
pub(in crate::proxy) async fn generate(
    app: &App,
    backend: &Backend,
    endpoint: Endpoint,
    job: Job,
) -> Result<Result<Response, SendError>, ApiError> {
    let server = Server {
        http: app.http.clone(),
        backend: backend.clone(),
        endpoint,
    };
    match run(&server, job).await {
        Ok(response) => Ok(Ok(response)),
        Err(Failure::Send(error)) => Ok(Err(error)),
        Err(Failure::Api(error)) => Err(error),
        Err(Failure::Broken(message)) => Ok(Ok(wan2gp::failure(
            StatusCode::INTERNAL_SERVER_ERROR,
            &message,
        ))),
    }
}

async fn run(server: &Server, mut job: Job) -> Result<Response, Failure> {
    let id = new_id();
    let (purpose, shown) = (job.purpose, std::mem::take(&mut job.shown));
    let output = std::mem::replace(&mut job.output, Output::new(""));
    // Goes on when the client leaves, or nobody could cancel the job.
    let start = tokio::spawn({
        let (server, id) = (server.clone(), id.clone());
        async move {
            let started = server.start(&id, job).await?;
            let cancel = Cancel::new(server.cancel(&id)?);
            if started.is_err() {
                cancel.disarm();
                return Ok(started.map(|()| None));
            }
            Ok::<_, Failure>(Ok(Some(cancel)))
        }
    });
    let started = start.await;
    let started = started.map_err(|error| SendError::Lost(error.to_string()))??;
    let cancel = match started {
        Ok(cancel) => cancel,
        Err(refusal) => return Ok(refusal),
    };
    if purpose == Purpose::Videos {
        // From here on, the caller follows it.
        if let Some(cancel) = cancel {
            cancel.disarm();
        }
        let get = |name: &str| shown.get(name);
        let video = wan2gp::video(&id, get("prompt"), get("size"), get("seconds"));
        return Ok(wan2gp::answer(StatusCode::OK, &video));
    }
    let path = format!("/api/jobs/{id}");
    let request = server.request(Method::GET, &path)?.timeout(POLL_TIMEOUT);
    let ask = || async {
        let request = request.try_clone();
        let request = request.ok_or_else(|| SendError::Lost("no request".to_owned()))?;
        server.send(request).await
    };
    let end = wan2gp::wait(&id, ask).await?;
    let pictures = if end["status"] == "completed" {
        server.pictures(&end, &output.format).await
    } else {
        let message = end["execution_error"]["exception_message"].as_str();
        let message = message.unwrap_or("the job was cancelled in ComfyUI").trim();
        Err(Failure::Broken(message.to_owned()))
    };
    // Nobody can ask for it again.
    let forget = server.request(Method::POST, "/api/history")?;
    let forget = forget.json(&json!({"delete": [id]})).timeout(POLL_TIMEOUT);
    if let Err(error) = server.send(forget).await {
        tracing::debug!(id, "history of ComfyUI: {error}");
    }
    if let Some(cancel) = cancel {
        cancel.disarm();
    }
    Ok(wan2gp::show(pictures?, &output))
}

/// Why `ComfyUI` does not execute a workflow, with the reasons of the nodes.
fn refusal(status: StatusCode, answer: &Value) -> String {
    let describe = |error: &Value| {
        let part = |name: &str| error[name].as_str().filter(|text| !text.is_empty());
        let parts: Vec<_> = [part("message"), part("details")]
            .into_iter()
            .flatten()
            .collect();
        (!parts.is_empty()).then(|| parts.join(": "))
    };
    let nodes = answer["node_errors"].as_object().into_iter().flatten();
    let of_nodes: Vec<_> = nodes
        .flat_map(|(_, node)| node["errors"].as_array().into_iter().flatten())
        .filter_map(describe)
        .collect();
    if !of_nodes.is_empty() {
        return format!("ComfyUI refused the workflow: {}", of_nodes.join("; "));
    }
    describe(&answer["error"]).map_or_else(
        || format!("ComfyUI answered {status}"),
        |reason| format!("ComfyUI refused the workflow: {reason}"),
    )
}

/// The wanted files among the outputs of the nodes. Previews count only if nothing was saved.
fn files(outputs: &Value, is_wanted: impl Fn(&str) -> bool) -> Vec<&Value> {
    let lists = outputs.as_object().into_iter().flatten();
    let all: Vec<_> = lists
        .filter_map(|(_, node)| node.as_object())
        .flat_map(Map::values)
        .filter_map(Value::as_array)
        .flatten()
        .filter(|file| file["filename"].as_str().is_some_and(&is_wanted))
        .collect();
    let saved: Vec<_> = all
        .iter()
        .copied()
        .filter(|f| f["type"] == "output")
        .collect();
    if saved.is_empty() { all } else { saved }
}

fn is_video(name: &str) -> bool {
    let name = name.to_ascii_lowercase();
    VIDEOS.iter().any(|ending| name.ends_with(ending))
}

/// How `/view` finds a file.
fn query(file: &Value) -> [(&'static str, String); 3] {
    ["filename", "subfolder", "type"].map(|name| {
        let value = file[name].as_str().unwrap_or_default();
        (name, value.to_owned())
    })
}

/// Encodes a picture anew, because `ComfyUI` writes the whole workflow into its files.
fn convert(data: &[u8], format: &str) -> anyhow::Result<Vec<u8>> {
    let picture = image::load_from_memory(data)?;
    if format != "png" {
        return stills::encode(&picture, format);
    }
    // With its transparency.
    let mut png = Vec::new();
    picture.write_to(&mut Cursor::new(&mut png), ImageFormat::Png)?;
    Ok(png)
}

/// Stops a video, or makes `ComfyUI` forget a finished one. Its file stays there.
pub async fn discard(app: &App, job: &MediaJob) -> reqwest::Result<Response> {
    let path = format!("/api/jobs/{}/cancel", job.id);
    let cancelled = jobs::upstream(app, job, Method::POST, &path).send().await?;
    if !cancelled.status().is_success() {
        return Ok(cancelled);
    }
    let forget = jobs::upstream(app, job, Method::POST, "/api/history");
    forget.json(&json!({"delete": [job.id]})).send().await
}

/// The file of a video, or its first frame.
pub async fn download(
    app: &App,
    job: &MediaJob,
    variant: Option<&str>,
) -> Result<Answer, ApiError> {
    let is_thumbnail = match variant {
        None | Some("video") => false,
        Some("thumbnail") => true,
        Some(other) => return Err(invalid(format!("this video has no variant {other:?}"))),
    };
    let ask = |path: &str| jobs::upstream(app, job, Method::GET, path);
    let state = ask(&format!("/api/jobs/{}", job.id)).send().await;
    let state = state.map_err(videos::unreachable)?;
    if state.status() == StatusCode::NOT_FOUND {
        // It forgets everything with a restart.
        return Err(ApiError::VideoNotFound(job.id.clone()));
    }
    if !state.status().is_success() {
        return videos::passed_on(state, job);
    }
    let state: Value = state.json().await.map_err(videos::unreachable)?;
    if state["status"] != "completed" {
        return Err(invalid("the video is not completed"));
    }
    let found = files(&state["outputs"], is_video);
    let file = found
        .first()
        .ok_or_else(|| ApiError::Unavailable("the workflow made no video".to_owned()))?;
    let upstream = ask("/api/view").query(&query(file)).send().await;
    let upstream = upstream.map_err(videos::unreachable)?;
    if !is_thumbnail || !upstream.status().is_success() {
        return videos::passed_on(upstream, job);
    }
    let data = upstream.bytes().await.map_err(videos::unreachable)?;
    let picture = tokio::task::spawn_blocking(move || {
        let frame = stills::frames(&data, 1)?.pop();
        let frame = frame.ok_or_else(|| anyhow::anyhow!("no frames"))?;
        stills::encode(&frame.into(), "webp")
    });
    let picture = picture.await.map_err(anyhow::Error::from).flatten();
    let picture = picture.map_err(|error| {
        tracing::warn!(backend = job.backend_id, "thumbnail: {error:#}");
        ApiError::Unavailable("only MP4 videos with H.264 have a thumbnail".to_owned())
    })?;
    Ok(([(axum::http::header::CONTENT_TYPE, "image/webp")], picture).into_response())
}

#[cfg(test)]
mod tests {
    use image::{DynamicImage, Rgba, RgbaImage};

    use super::*;
    use crate::{
        auth::api_key,
        config::{Config, Engine, Workflows},
        jobs,
        testing::{ComfyMock, KEY, Mock, TestServer, dead_url, eventually},
    };

    const GENERATIONS: &str = "/v1/images/generations";
    const EDITS: &str = "/v1/images/edits";
    const VIDEOS: &str = "/v1/videos";
    const OTHER: &str = "other";
    const CLIP: &[u8] = include_bytes!("../../../tests/fixtures/frames.mp4");

    fn workflow(inputs: &Value) -> Option<Graph> {
        let graph = json!({"1": {"class_type": "Node", "inputs": inputs}});
        graph.as_object().cloned()
    }

    fn workflows() -> Workflows {
        Workflows {
            generations: workflow(&json!({
                "text": "photo of {{prompt}}", "not": "{{negative_prompt}}", "seed": "{{seed}}",
                "steps": "{{num_inference_steps=20}}", "w": "{{width=512}}", "h": "{{height=512}}",
                "n": "{{n}}", "model": "{{model}}", "clip": ["4", 1],
            })),
            edits: workflow(&json!({
                "a": "{{image}}", "b": "{{image_2=none.png}}", "mask": "{{mask=none.png}}",
                "text": "{{prompt}}",
            })),
            videos: workflow(&json!({
                "text": "{{prompt}}", "length": "{{frames=9}}", "fps": "{{fps=8}}",
                "start": "{{first_frame=none.png}}",
            })),
        }
    }

    /// a1 is a `ComfyUI` server with one slot, and no other backend is there.
    async fn server(url: String, edit: impl FnOnce(&mut Config)) -> TestServer {
        TestServer::start(|c| {
            c.backends.truncate(1);
            let backend = &mut c.backends[0];
            backend.base_url = url;
            backend.engine = Engine::ComfyUi;
            backend.slots = 1;
            backend.upstream_model = Some("sd15.safetensors".into());
            backend.workflows = workflows();
            let mut other = c.api_keys[0].clone();
            other.id = OTHER.into();
            other.key_sha256 = api_key::hash(OTHER);
            c.api_keys.push(other);
            edit(c);
        })
        .await
    }

    /// A half transparent picture with a text in it, as `ComfyUI` writes its workflows.
    fn picture() -> Vec<u8> {
        let picture = RgbaImage::from_pixel(8, 8, Rgba([200, 10, 10, 128]));
        let mut png = Cursor::new(Vec::new());
        DynamicImage::from(picture)
            .write_to(&mut png, ImageFormat::Png)
            .unwrap();
        let mut png = png.into_inner();
        // A chunk behind the header, whose checksum decoders do not look at.
        let text = b"tEXtprompt\0the workflow";
        let mut chunk = u32::try_from(text.len() - 4)
            .unwrap()
            .to_be_bytes()
            .to_vec();
        chunk.extend(text);
        chunk.extend([0; 4]);
        png.splice(33..33, chunk);
        png
    }

    fn saved(names: &[&str]) -> Value {
        let files: Vec<_> = names
            .iter()
            .map(|name| json!({"filename": name, "subfolder": "x", "type": "output"}))
            .collect();
        let preview = json!([{"filename": "p.png", "subfolder": "", "type": "temp"}]);
        json!({"8": {"images": preview}, "9": {"images": files, "animated": [true]}})
    }

    async fn json(response: Response, status: u16) -> Value {
        let got = response.status();
        let text = response.text().await.unwrap();
        assert_eq!(got, status, "{text}");
        serde_json::from_str(&text).unwrap()
    }

    async fn form(server: &TestServer, path: &str, form: Form) -> Response {
        let request = server.http.post(server.url(path)).bearer_auth(KEY);
        request.multipart(form).send().await.unwrap()
    }

    fn file(data: &'static [u8]) -> FormPart {
        FormPart::bytes(data).file_name("a.png")
    }

    fn inputs(mock: &ComfyMock) -> Value {
        mock.bodies().pop().unwrap()["prompt"]["1"]["inputs"].take()
    }

    fn body() -> Value {
        json!({"model": "default", "prompt": "a lighthouse"})
    }

    #[tokio::test]
    async fn pictures_come_from_the_filled_workflow() {
        let mock = ComfyMock::start().await;
        mock.automatic(true);
        mock.makes(saved(&["a.png", "b.png"]), &picture());
        let server = server(mock.url(), |_| {}).await;
        for (format, expected) in [
            ("png", ImageFormat::Png),
            ("jpeg", ImageFormat::Jpeg),
            ("webp", ImageFormat::WebP),
        ] {
            let body = json!({
                "model": "default", "prompt": "a {{seed}}", "seed": 7, "n": 2, "size": "64x32",
                "num_inference_steps": 4, "output_format": format, "quality": "auto", "user": "me",
            });
            let response = server.post(GENERATIONS, &body).await;
            assert_eq!(response.headers()["x-llama-lb-target"], "a1");
            assert_eq!(response.headers()["x-llama-lb-route"], "primary");
            let answer = json(response, 200).await;
            // Not the preview.
            assert_eq!(answer["data"].as_array().unwrap().len(), 2);
            let data = answer["data"][0]["b64_json"].as_str().unwrap();
            let data = STANDARD.decode(data).unwrap();
            assert_eq!(image::guess_format(&data).unwrap(), expected);
            let has_workflow = data.windows(8).any(|part| part == b"workflow");
            assert!(!has_workflow);
            let alpha = image::load_from_memory(&data).unwrap().to_rgba8()[(0, 0)][3];
            assert_eq!(alpha, if format == "png" { 128 } else { 255 });
        }
        assert_eq!(
            inputs(&mock),
            json!({
                "text": "photo of a {{seed}}", "not": "", "seed": 7, "steps": 4, "w": 64, "h": 32,
                "n": 2, "model": "sd15.safetensors", "clip": ["4", 1],
            })
        );
        let lines: Vec<_> = mock.requests().into_iter().map(|r| r.line).collect();
        assert!(lines.contains(&"GET /view?filename=b.png&subfolder=x&type=output".into()));
        // The history does not keep them.
        assert_eq!(mock.prompts(), []);
        eventually(|| server.app.metrics.recent("a1").len() == 3).await;
        let record = &server.app.metrics.recent("a1")[0];
        assert_eq!((record.api, record.status), (Api::Images, 200));

        // Defaults, and another seed each time.
        let mut seeds = Vec::new();
        for _ in 0..2 {
            json(server.post(GENERATIONS, &body()).await, 200).await;
            let inputs = inputs(&mock);
            assert_eq!((&inputs["w"], &inputs["n"]), (&json!(512), &json!(1)));
            assert_eq!(inputs["steps"], 20);
            seeds.push(inputs["seed"].as_u64().unwrap());
        }
        assert_ne!(seeds[0], seeds[1]);
    }

    #[tokio::test]
    async fn edits_upload_their_pictures_under_new_names() {
        let mock = ComfyMock::start().await;
        mock.automatic(true);
        mock.makes(saved(&["a.png"]), &picture());
        let server = server(mock.url(), |_| {}).await;
        let edit = Form::new()
            .text("model", "default")
            .text("prompt", "123")
            .text("stream", "true")
            .part("image[]", file(b"first"))
            .part("image[]", file(b"second"))
            .part("mask", file(b"third"));
        let response = form(&server, EDITS, edit).await;
        assert_eq!(response.headers()["content-type"], "text/event-stream");
        let text = response.text().await.unwrap();
        assert!(text.starts_with("event: image_edit.completed\n"), "{text}");
        let inputs = inputs(&mock);
        assert_eq!(inputs["text"], "123");
        let uploads: Vec<_> = mock.requests().into_iter().collect();
        let uploads = uploads.iter().filter(|r| r.line == "POST /upload/image");
        let uploads: Vec<_> = uploads.map(|r| String::from_utf8_lossy(&r.body)).collect();
        assert_eq!(uploads.len(), 3);
        for (upload, (input, data)) in
            uploads
                .iter()
                .zip([("a", "first"), ("b", "second"), ("mask", "third")])
        {
            let name = inputs[input].as_str().unwrap();
            assert!(name.starts_with("llama-lb-"), "{name}");
            assert!(upload.contains(name) && upload.contains(data), "{upload}");
        }

        for (names, expected) in [
            (vec![], "\"image\" is missing"),
            (vec!["image", "image", "image"], "no file \"image\""),
            (vec!["image", "mask", "mask"], "one file too many"),
            (vec!["first_frame"], "no file \"first_frame\""),
        ] {
            let mut edit = Form::new().text("model", "default").text("prompt", "x");
            for name in names {
                edit = edit.part(name, file(b"x"));
            }
            let answer = json(form(&server, EDITS, edit).await, 400).await;
            let message = answer["error"]["message"].as_str().unwrap();
            assert!(message.contains(expected), "{message}");
        }
    }

    #[tokio::test]
    async fn what_the_workflow_does_not_take_is_refused_by_name() {
        let mock = ComfyMock::start().await;
        let server = server(mock.url(), |_| {}).await;
        for (path, field, value) in [
            (GENERATIONS, "strength", json!(1)),
            (GENERATIONS, "seconds", json!(5)),
            (GENERATIONS, "size", json!("wide")),
            (GENERATIONS, "size", json!("0x64")),
            (GENERATIONS, "n", json!(1.5)),
            (GENERATIONS, "n", json!(1e30)),
            // It would be a link.
            (GENERATIONS, "seed", json!(["4", 0])),
            (GENERATIONS, "prompt", json!(["4", 0])),
            (GENERATIONS, "prompt", json!(null)),
            (GENERATIONS, "response_format", json!("url")),
            (EDITS, "image", json!("someone-elses.png")),
            (EDITS, "mask", json!("someone-elses.png")),
            (EDITS, "n", json!(2)),
            (VIDEOS, "first_frame", json!("someone-elses.png")),
            (VIDEOS, "input_reference", json!("someone-elses.png")),
            (VIDEOS, "seconds", json!(1e30)),
            (VIDEOS, "seconds", json!(-1)),
        ] {
            let mut body = body();
            body[field] = value;
            let answer = json(server.post(path, &body).await, 400).await;
            let message = answer["error"]["message"].as_str().unwrap();
            assert!(message.contains(&format!("{field:?}")), "{path}: {message}");
        }
        assert_eq!(server.post("/v1/images/mask", &body()).await.status(), 400);
        assert_eq!(server.get("/v1/loras?model=default").await.status(), 400);
        assert_eq!(mock.requests().len(), 0);

        mock.refuse(json!({
            "error": {"type": "x", "message": "Prompt outputs failed validation", "details": ""},
            "node_errors": {"4": {"errors": [
                {"message": "Value not in list", "details": "ckpt_name: 'x' not in ['y']"},
            ]}},
        }));
        for path in [GENERATIONS, VIDEOS] {
            let answer = json(server.post(path, &body()).await, 400).await;
            assert_eq!(answer["error"]["type"], "invalid_request_error");
            assert_eq!(
                answer["error"]["message"],
                "ComfyUI refused the workflow: Value not in list: ckpt_name: 'x' not in ['y']"
            );
        }
        eventually(|| server.in_flight() == 0).await;
    }

    #[tokio::test]
    async fn failures_and_lost_servers_are_errors() {
        let mock = ComfyMock::start().await;
        let backend = server(mock.url(), |_| {}).await;
        let body = body();
        let fail = async {
            eventually(|| mock.prompts().len() == 1).await;
            assert_eq!(backend.in_flight(), 1);
            mock.change(&mock.prompts()[0].0, "failed");
        };
        let (response, ()) = tokio::join!(backend.post(GENERATIONS, &body), fail);
        let answer = json(response, 500).await;
        assert_eq!(answer["error"]["message"], "out of memory");

        mock.automatic(true);
        for (outputs, expected) in [
            (json!({}), "no picture"),
            (saved(&["a.png"]), "cannot be read"),
        ] {
            mock.makes(outputs, b"nonsense");
            let answer = json(backend.post(GENERATIONS, &body).await, 500).await;
            assert!(answer.to_string().contains(expected), "{answer}");
        }

        mock.automatic(false);
        let stop = async {
            eventually(|| mock.prompts().len() == 1).await;
            drop(mock);
        };
        let (response, ()) = tokio::join!(backend.post(GENERATIONS, &body), stop);
        assert_eq!(response.status(), 502);
        let dead = server(dead_url().await, |_| {}).await;
        for path in [GENERATIONS, VIDEOS] {
            assert_eq!(dead.post(path, &body).await.status(), 502);
        }
    }

    #[tokio::test]
    async fn pictures_nobody_waits_for_are_cancelled() {
        let mock = ComfyMock::start().await;
        let server = server(mock.url(), |_| {}).await;
        let body = body();
        tokio::select! {
            _ = server.post(GENERATIONS, &body) => panic!("the job has not ended"),
            () = eventually(|| mock.prompts().len() == 1) => {}
        }
        // The mock forgets waiting prompts, like ComfyUI.
        eventually(|| mock.prompts().is_empty()).await;
        eventually(|| server.in_flight() == 0).await;
    }

    #[tokio::test]
    async fn a_video_is_followed_until_its_end() {
        let mock = ComfyMock::start().await;
        mock.makes(saved(&["frame.png", "a.mp4"]), CLIP);
        let server = server(mock.url(), |_| {}).await;
        let start = Form::new()
            .text("model", "default")
            .text("prompt", "waves")
            .text("seconds", "2")
            .part("input_reference", file(b"start"));
        let video = json(form(&server, VIDEOS, start).await, 200).await;
        assert_eq!(
            (&video["model"], &video["status"], &video["seconds"]),
            (&json!("default"), &json!("queued"), &json!("2"))
        );
        let sent = inputs(&mock);
        assert_eq!((&sent["length"], &sent["fps"]), (&json!(17), &json!(8)));
        assert!(sent["start"].as_str().unwrap().starts_with("llama-lb-"));

        let id = video["id"].as_str().unwrap().to_owned();
        let path = format!("{VIDEOS}/{id}");
        let get = async |path: String| json(server.get(&path).await, 200).await;
        assert_eq!(get(path.clone()).await["status"], "queued");
        assert_eq!(server.get(&format!("{path}/content")).await.status(), 400);
        mock.change(&id, "in_progress");
        while get(path.clone()).await["status"] != "in_progress" {
            tokio::time::sleep(jobs::POLL_INTERVAL).await;
        }
        assert_eq!(server.in_flight(), 1);

        // Clients of ComfyUI's API do not see it, not even with the same key.
        let queue = get("/comfyui/default/queue".into()).await;
        assert_eq!(queue, json!({"queue_running": [], "queue_pending": []}));
        let other = server.http.get(server.url(&path)).bearer_auth(OTHER);
        assert_eq!(other.send().await.unwrap().status(), 404);

        // What a shutdown does: the job stays unfinished.
        server.app.shutdown.send_replace(true);
        eventually(|| server.in_flight() == 0).await;
        server.app.shutdown.send_replace(false);
        jobs::resume(&server.app).await.unwrap();
        assert_eq!(server.in_flight(), 1);

        mock.change(&id, "completed");
        eventually(|| server.in_flight() == 0).await;
        let done = get(path.clone()).await;
        assert_eq!(
            (&done["status"], &done["progress"], &done["prompt"]),
            (&json!("completed"), &json!(100), &json!("waves"))
        );
        assert!(done["completed_at"].is_i64());
        // Where it is on the server is nobody's business.
        assert!(!done.to_string().contains("a.mp4"), "{done}");
        assert_eq!(get(VIDEOS.into()).await["data"][0]["id"], json!(id));
        for query in ["", "?variant=video"] {
            let content = server.get(&format!("{path}/content{query}")).await;
            assert_eq!(content.headers()["content-type"], "video/mp4");
            assert_eq!(content.bytes().await.unwrap(), CLIP);
        }
        let last = mock.requests().pop().unwrap().line;
        assert!(last.contains("filename=a.mp4"), "{last}");
        let content = async |variant: &str| {
            let path = format!("{path}/content?variant={variant}");
            server.get(&path).await
        };
        let thumbnail = content("thumbnail").await.bytes().await.unwrap();
        let thumbnail = image::load_from_memory(&thumbnail).unwrap();
        assert_eq!((thumbnail.width(), thumbnail.height()), (64, 32));
        assert_eq!(content("spritesheet").await.status(), 400);
        mock.makes(saved(&["a.webm"]), b"no video");
        assert_eq!(content("thumbnail").await.status(), 502);

        let delete = server.http.delete(server.url(&path)).bearer_auth(KEY);
        assert_eq!(delete.send().await.unwrap().status(), 200);
        assert_eq!(mock.prompts(), []);
        assert_eq!(server.get(&path).await.status(), 404);
    }

    #[tokio::test]
    async fn videos_fail_are_cancelled_and_forgotten() {
        let mock = ComfyMock::start().await;
        let server = server(mock.url(), |_| {}).await;
        let video = json(server.post(VIDEOS, &body()).await, 200).await;
        mock.change(video["id"].as_str().unwrap(), "failed");
        eventually(|| server.in_flight() == 0).await;
        let path = format!("{VIDEOS}/{}", video["id"].as_str().unwrap());
        let failed = json(server.get(&path).await, 200).await;
        assert_eq!(failed["status"], "failed");
        assert_eq!(failed["error"]["message"], "out of memory");

        let video = json(server.post(VIDEOS, &body()).await, 200).await;
        let id = video["id"].as_str().unwrap();
        mock.change(id, "in_progress");
        let delete = server.http.delete(server.url(&format!("{VIDEOS}/{id}")));
        assert_eq!(delete.bearer_auth(KEY).send().await.unwrap().status(), 200);
        assert!(mock.prompts().iter().all(|(known, _)| known != id));
        eventually(|| server.in_flight() == 0).await;
        assert_eq!(server.app.metrics.recent("a1").len(), 2);
    }

    /// a1 is a native engine with one slot, and a2 a `ComfyUI` server.
    async fn mixed(native: String, comfy: String, edit: impl FnOnce(&mut Config)) -> TestServer {
        server(native, |c| {
            let mut second = c.backends[0].clone();
            second.id = "a2".into();
            second.base_url = comfy;
            second.slots = 4;
            c.backends.push(second);
            let first = &mut c.backends[0];
            first.engine = Engine::Generic;
            first.api = vec![Api::Images, Api::Videos];
            first.workflows = Workflows::default();
            edit(c);
        })
        .await
    }

    #[tokio::test]
    async fn comfyui_stands_in_when_native_engines_are_full_or_down() {
        let (native, comfy) = (Mock::start().await, ComfyMock::start().await);
        comfy.automatic(true);
        comfy.makes(saved(&["a.png"]), &picture());
        let server = mixed(native.url(), comfy.url(), |_| {}).await;
        let target = async |body: &Value| {
            let response = server.post(GENERATIONS, body).await;
            let status = response.status().as_u16();
            let target = response.headers().get("x-llama-lb-target").cloned();
            (status, target.map(|t| t.to_str().unwrap().to_owned()))
        };
        // Although it has more free slots.
        for _ in 0..3 {
            assert_eq!(target(&body()).await, (200, Some("a1".into())));
        }
        native.hold(true);
        let http = &server;
        let first = async { http.post(GENERATIONS, &body()).await.status() };
        let rest = async {
            eventually(|| server.in_flight() == 1).await;
            assert_eq!(target(&body()).await, (200, Some("a2".into())));
            // The native engine might take this, so it is no mistake of the client.
            let mut body = body();
            body["strength"] = 1.into();
            assert_eq!(target(&body).await, (429, None));
            native.hold(false);
        };
        let (first, ()) = tokio::join!(first, rest);
        assert_eq!(first, 200);

        drop(native);
        assert_eq!(target(&body()).await, (200, Some("a2".into())));
    }

    #[tokio::test]
    async fn only_backends_with_the_workflow_get_the_request() {
        let (native, comfy) = (Mock::start().await, ComfyMock::start().await);
        let server = mixed(native.url(), comfy.url(), |c| {
            c.backends[0].enabled = false;
            c.backends[1].workflows.edits = None;
            c.backends[1].workflows.videos = None;
        })
        .await;
        let edit = Form::new()
            .text("model", "default")
            .part("image", file(b"x"));
        let answer = json(form(&server, EDITS, edit).await, 400).await;
        assert!(answer.to_string().contains("edits pictures"), "{answer}");
        assert_eq!(server.post(VIDEOS, &body()).await.status(), 502);
        assert_eq!(comfy.requests().len(), 0);

        let models = json(server.get("/v1/models").await, 200).await;
        let models = models["data"].as_array().unwrap();
        let model = models.iter().find(|m| m["id"] == "model-a").unwrap();
        assert_eq!(model["output_modalities"], json!(["image"]));
        assert_eq!(model["capabilities"]["image_generation"], true);
        assert_eq!(model["capabilities"]["image_edit"], false);
        assert_eq!(model["capabilities"]["mask"], false);
    }

    #[tokio::test]
    async fn models_tell_which_files_they_take() {
        let without = workflow(&json!({"a": "{{image}}", "text": "{{prompt}}"}));
        for (edits, takes_one, references) in [(workflows().edits, true, 2), (without, false, 1)] {
            let comfy = ComfyMock::start().await;
            let server = server(comfy.url(), |c| c.backends[0].workflows.edits = edits).await;
            let models = json(server.get("/v1/models").await, 200).await;
            let mut models = models["data"].as_array().unwrap().iter();
            let model = models.find(|m| m["id"] == "model-a").unwrap();
            assert_eq!(model["capabilities"]["image_edit"], true);
            assert_eq!(model["capabilities"]["mask"], takes_one);
            assert_eq!(model["capabilities"]["max_reference_images"], references);
        }
    }
}
