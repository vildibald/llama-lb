//! Image generation, and what it shares with video generation. Requests are JSON, or forms with
//! pictures.

use std::{convert::Infallible, sync::Arc};

use axum::{
    body::{Body, Bytes, to_bytes},
    extract::{Query, State},
    http::{HeaderMap, header},
    response::Response,
};
use futures::stream;
use http_body_util::LengthLimitError;
use reqwest::multipart;
use serde::Deserialize;
use serde_json::{Map, Value};
use tokio::sync::watch;

use super::{
    comfyui::openai as workflows,
    forward::{
        Endpoint, SendError, Target, head, model_named, send_request, shutdown_error, unavailable,
    },
    modality,
    relay::{self, Format},
    stills, wan2gp,
};
use crate::{
    config::{Api, Backend, Engine, Model, Scope},
    error::ApiError,
    health,
    live::Snapshot,
    metrics::Recording,
    router::{self, EndpointKind, Plan, RouteKind, SlotGuard},
    state::{App, Caller},
};

pub const fn image_endpoint(path: &'static str, takes_slot: bool) -> Endpoint {
    Endpoint {
        path,
        api: Api::Images,
        kind: EndpointKind::Images,
        takes_slot,
    }
}

pub async fn images(
    State(app): State<Arc<App>>,
    path: &'static str,
    headers: HeaderMap,
    body: Body,
) -> Response {
    let endpoint = image_endpoint(path, true);
    if *app.shutdown.borrow() {
        return shutdown_error().response(endpoint.api);
    }
    forward(&app, endpoint, &headers, body)
        .await
        .unwrap_or_else(|error| error.response(endpoint.api))
}

/// What the engines say about a model that makes pictures or videos.
pub fn capabilities(snapshot: &Snapshot, model: &Model) -> Option<Value> {
    let backends: Vec<_> = snapshot
        .backends()
        .filter(|(backend, _)| {
            backend.enabled && backend.model == model.name && backend.serves_media()
        })
        .collect();
    let card = backends
        .iter()
        .find_map(|(backend, pool)| pool.card(&health::card_url(backend)?));
    card.map(|card| card.capabilities.clone())
        .or_else(|| workflows::capabilities(backends.into_iter().map(|(backend, _)| backend)))
}

/// The whole body, up to the configured size.
pub async fn read_bytes(caller: &Caller, body: Body) -> Result<Bytes, ApiError> {
    read_limited(caller.snapshot.config().server.max_body_mb << 20, body).await
}

async fn read_limited(limit: usize, body: Body) -> Result<Bytes, ApiError> {
    to_bytes(body, limit).await.map_err(|error| {
        if error.into_inner().is::<LengthLimitError>() {
            ApiError::BodyTooLarge
        } else {
            ApiError::BadRequest("the request body was cut off".to_owned())
        }
    })
}

/// One field or file of a form.
#[derive(Debug, Clone)]
pub struct Part {
    name: String,
    file_name: Option<String>,
    content_type: Option<String>,
    data: Bytes,
}

/// A request body, of which only the model's name is changed.
#[derive(Debug)]
pub enum MediaBody {
    Json(Map<String, Value>),
    Form(Vec<Part>),
}

impl Part {
    pub fn text(name: String, value: String) -> Self {
        Self {
            name,
            file_name: None,
            content_type: None,
            data: value.into(),
        }
    }

    pub const fn file(name: String, file_name: String, content_type: String, data: Bytes) -> Self {
        Self {
            name,
            file_name: Some(file_name),
            content_type: Some(content_type),
            data,
        }
    }

    pub fn name(&self) -> &str {
        &self.name
    }

    pub fn file_name(&self) -> Option<&str> {
        self.file_name.as_deref()
    }

    pub const fn is_file(&self) -> bool {
        self.file_name.is_some()
    }

    pub const fn data(&self) -> &Bytes {
        &self.data
    }
}

impl MediaBody {
    pub async fn read(caller: &Caller, headers: &HeaderMap, body: Body) -> Result<Self, ApiError> {
        let limit = caller.snapshot.config().server.max_body_mb << 20;
        Self::read_up_to(limit, headers, body).await
    }

    pub async fn read_up_to(
        limit: usize,
        headers: &HeaderMap,
        body: Body,
    ) -> Result<Self, ApiError> {
        let bytes = read_limited(limit, body).await?;
        let content_type = headers
            .get(header::CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .unwrap_or_default();
        if let Ok(boundary) = multer::parse_boundary(content_type) {
            return Self::read_form(bytes, boundary)
                .await
                .map_err(|error| ApiError::BadRequest(format!("the form is not valid: {error}")));
        }
        serde_json::from_slice(&bytes)
            .map(Self::Json)
            .map_err(|error| {
                ApiError::BadRequest(format!(
                    "the body is neither a JSON object nor a form: {error}"
                ))
            })
    }

    async fn read_form(bytes: Bytes, boundary: String) -> Result<Self, multer::Error> {
        let bytes = stream::iter([Ok::<_, Infallible>(bytes)]);
        let mut form = multer::Multipart::new(bytes, boundary);
        let mut parts = Vec::new();
        while let Some(field) = form.next_field().await? {
            parts.push(Part {
                name: field.name().unwrap_or_default().to_owned(),
                file_name: field.file_name().map(str::to_owned),
                content_type: field.content_type().map(ToString::to_string),
                data: field.bytes().await?,
            });
        }
        Ok(Self::Form(parts))
    }

    /// The value of a text field.
    pub fn text(&self, name: &str) -> Option<&str> {
        match self {
            Self::Json(body) => body.get(name)?.as_str(),
            Self::Form(parts) => {
                let is_field = |part: &&Part| part.name == name && part.file_name.is_none();
                std::str::from_utf8(&parts.iter().find(is_field)?.data).ok()
            }
        }
    }

    /// The name and the content of a file.
    pub fn file(&self, name: &str) -> Option<(&str, &Bytes)> {
        let Self::Form(parts) = self else {
            return None;
        };
        let mut files = parts.iter().filter(|part| part.name == name);
        files.find_map(|part| Some((part.file_name.as_deref()?, &part.data)))
    }

    /// The content types of the attached files and data URLs.
    pub fn media_types(&self) -> impl Iterator<Item = &str> {
        let mut types = Vec::new();
        match self {
            Self::Json(body) => body.values().for_each(|v| data_url_types(v, &mut types)),
            Self::Form(parts) => {
                for part in parts {
                    match &part.content_type {
                        Some(content_type) if part.file_name.is_some() => {
                            types.push(content_type.as_str());
                        }
                        _ => types.extend(std::str::from_utf8(&part.data).ok().and_then(data_url)),
                    }
                }
            }
        }
        types.into_iter()
    }

    fn is_streamed(&self) -> bool {
        match self {
            Self::Json(body) => body.get("stream") == Some(&Value::Bool(true)),
            Self::Form(_) => self.text("stream") == Some("true"),
        }
    }

    pub fn set_model(&mut self, model: &str) {
        match self {
            Self::Json(body) => {
                body.insert("model".to_owned(), model.into());
            }
            Self::Form(parts) => {
                for part in parts {
                    if part.name == "model" && part.file_name.is_none() {
                        part.data = Bytes::copy_from_slice(model.as_bytes());
                    }
                }
            }
        }
    }

    pub fn attach(
        &self,
        request: reqwest::RequestBuilder,
    ) -> Result<reqwest::RequestBuilder, ApiError> {
        let parts = match self {
            Self::Json(body) => return Ok(request.json(body)),
            Self::Form(parts) => parts,
        };
        // Names go out as they came in, instead of percent-encoded.
        let mut form = multipart::Form::new().percent_encode_noop();
        for part in parts {
            let length = u64::try_from(part.data.len()).unwrap_or(u64::MAX);
            // A copy shares the bytes.
            let mut new = multipart::Part::stream_with_length(part.data.clone(), length);
            if let Some(file_name) = &part.file_name {
                new = new.file_name(file_name.clone());
            }
            if let Some(content_type) = &part.content_type {
                new = new.mime_str(content_type).map_err(|_| {
                    ApiError::BadRequest(format!("{content_type:?} is not a content type"))
                })?;
            }
            form = form.part(part.name.clone(), new);
        }
        Ok(request.multipart(form))
    }
}

async fn forward(
    app: &App,
    endpoint: Endpoint,
    headers: &HeaderMap,
    body: Body,
) -> Result<Response, ApiError> {
    let caller = app.authenticate(headers, &[endpoint.kind.scope()])?;
    let body = MediaBody::read(&caller, headers, body).await?;
    send(app, &caller, endpoint, headers, body).await
}

pub async fn send(
    app: &App,
    caller: &Caller,
    endpoint: Endpoint,
    headers: &HeaderMap,
    body: MediaBody,
) -> Result<Response, ApiError> {
    let mut recording = Recording::new(&app.metrics, &caller.key.id, endpoint.api);
    recording.record.stream = body.is_streamed();
    if let Some(name) = body.text("model") {
        recording.requested_model(name);
    }
    match generate(app, caller, endpoint, headers, body, &mut recording, None).await {
        Ok((upstream, slot, _)) => Ok(respond(upstream, slot, recording)),
        Err(error) => Err(refused(recording, error)),
    }
}

/// The content type of a `data:` URL.
fn data_url(text: &str) -> Option<&str> {
    text.strip_prefix("data:")?.split([';', ',']).next()
}

fn data_url_types<'a>(value: &'a Value, types: &mut Vec<&'a str>) {
    match value {
        Value::String(text) => types.extend(data_url(text)),
        Value::Array(items) => items.iter().for_each(|v| data_url_types(v, types)),
        Value::Object(fields) => fields.values().for_each(|v| data_url_types(v, types)),
        _ => {}
    }
}

/// Records why a request got no answer from a backend.
pub fn refused(mut recording: Recording, error: ApiError) -> ApiError {
    recording.record.status = error.status().as_u16();
    recording.finish(Some(error.message()));
    error
}

/// Its sender is dropped when the client leaves.
pub type Client = watch::Receiver<()>;

pub async fn gone(client: &mut Option<Client>) {
    match client {
        // Nothing is ever sent.
        Some(client) => while client.changed().await.is_ok() {},
        None => std::future::pending().await,
    }
}

/// Finds a backend that answers. There is no `OpenRouter` fallback, whose accounts name a text model.
///
/// `client` is for requests that start a job and are handled apart from the connection: they are
/// given up only while they wait for a slot, and not sent twice once a backend may have the job.
pub async fn generate(
    app: &App,
    caller: &Caller,
    endpoint: Endpoint,
    headers: &HeaderMap,
    mut body: MediaBody,
    recording: &mut Recording,
    mut client: Option<Client>,
) -> Result<(reqwest::Response, SlotGuard, Backend), ApiError> {
    let model = model_named(caller, body.text("model"))?;
    let config = caller.snapshot.config();
    let max_attempts = config.routing.max_attempts as usize;
    let mut plan = Plan::new(
        &caller.snapshot,
        &caller.key,
        model,
        endpoint.api,
        endpoint.kind,
        None,
    )
    .requiring(modality::of_media(endpoint, &body));
    let (mut failure, mut refusal) = (None, None);
    while plan.tried.len() < max_attempts {
        let choice = tokio::select! {
            biased;
            () = gone(&mut client) => {
                return Err(ApiError::BadRequest("the client disconnected".to_owned()));
            }
            choice = plan.next() => choice,
        };
        let Some(choice) = choice else {
            break;
        };
        let mut job = None;
        if choice.backend.engine == Engine::ComfyUi {
            match workflows::translate(choice.backend, endpoint, &body) {
                Ok(translated) => job = Some(translated),
                Err(error) => {
                    // Other backends may still take it, now or when they have a free slot.
                    plan.leave_out(choice.backend);
                    refusal = Some(error);
                    continue;
                }
            }
        }
        let target = Target::local(choice.backend, endpoint);
        recording.sent_to(&target.name, target.model, choice.route);
        let sent = if let Some(job) = job {
            Box::pin(workflows::generate(app, choice.backend, endpoint, job)).await?
        } else if choice.backend.engine == Engine::Wan2gp {
            wan2gp::generate(app, choice.backend, endpoint, &body).await?
        } else if endpoint.api == Api::Images && choice.backend.makes_stills() {
            stills::generate(app, &choice, headers, &body).await?
        } else {
            body.set_model(target.model);
            let request = body.attach(app.http.post(&target.url))?;
            send_request(request, &target, headers).await
        };
        let error = match sent {
            Ok(response) => return Ok((response, choice.slot, choice.backend.clone())),
            Err(error) => error,
        };
        tracing::warn!(to = target.name, "request failed: {error}");
        if let SendError::Connect(reason) = &error
            && config.health.mark_dead_on_connect_error
        {
            health::report(app, choice.slot.pool(), &Err(reason.clone())).await;
        }
        let is_final = match error {
            SendError::TimedOut => true,
            SendError::Lost(_) => client.is_some(),
            SendError::Connect(_) | SendError::Status(_) => false,
        };
        failure = Some(error);
        if is_final {
            break;
        }
        plan.tried.push(choice.backend.id.clone());
    }
    Err(match failure {
        Some(error) => error.for_client(model),
        None if plan.is_only_full() => ApiError::Busy,
        None => refusal
            .or_else(|| plan.unsupported())
            .unwrap_or_else(|| unavailable(model)),
    })
}

pub fn respond(upstream: reqwest::Response, slot: SlotGuard, mut recording: Recording) -> Response {
    let record = &mut recording.record;
    record.status = upstream.status().as_u16();
    record.error = upstream
        .extensions()
        .get::<wan2gp::Refusal>()
        .map(|refusal| refusal.0.clone());
    let mut response = head(
        &upstream,
        record.target.as_deref().unwrap_or_default(),
        record.route.unwrap_or(RouteKind::Primary),
    );
    *response.body_mut() = relay::body(
        upstream.bytes_stream(),
        Format::opaque(),
        recording,
        Some(slot),
    );
    response
}

#[derive(Deserialize)]
pub struct LorasQuery {
    model: Option<String>,
}

/// Lists the adapters of a model, which needs no slot.
pub async fn loras(
    State(app): State<Arc<App>>,
    Query(query): Query<LorasQuery>,
    headers: HeaderMap,
) -> Response {
    let endpoint = image_endpoint("/v1/loras", false);
    list_loras(&app, endpoint, &headers, query.model.as_deref())
        .await
        .unwrap_or_else(|error| error.response(endpoint.api))
}

async fn list_loras(
    app: &App,
    endpoint: Endpoint,
    headers: &HeaderMap,
    model: Option<&str>,
) -> Result<Response, ApiError> {
    let caller = app.authenticate(headers, &[Scope::Images, Scope::Videos])?;
    let model = model_named(&caller, model)?;
    let mut result = Err(unavailable(model));
    let backends = [Api::Images, Api::Videos]
        .into_iter()
        .flat_map(|api| router::candidates(&caller.snapshot, &model.name, api, endpoint.kind, &[]));
    for (backend, _) in backends {
        if matches!(backend.engine, Engine::Wan2gp | Engine::ComfyUi) {
            let message = "the LoRAs of this model cannot be listed";
            result = Err(ApiError::BadRequest(message.to_owned()));
            continue;
        }
        let target = Target::local(backend, endpoint);
        let request = app.http.get(&target.url).query(&[("model", target.model)]);
        match send_request(request, &target, headers).await {
            Ok(upstream) => {
                let mut response = head(&upstream, &target.name, RouteKind::Primary);
                *response.body_mut() = Body::from_stream(upstream.bytes_stream());
                return Ok(response);
            }
            Err(error) => result = Err(error.for_client(model)),
        }
    }
    result
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::config::Config;
    use crate::testing::{KEY, Mock, PICTURE, TestServer, chat, dead_url, eventually};

    /// a1 and a2 make pictures for model-a, b1 answers chats for model-b. Fallback is open to all.
    async fn server(urls: [String; 3]) -> TestServer {
        server_with(urls, |_| {}).await
    }

    async fn server_with(urls: [String; 3], edit: impl FnOnce(&mut Config)) -> TestServer {
        TestServer::start(|c| {
            edit(c);
            for (backend, url) in c.backends.iter_mut().zip(urls) {
                backend.base_url = url;
            }
            for backend in &mut c.backends[..2] {
                backend.api = vec![Api::Images];
                backend.engine = Engine::Radiance;
                backend.slots = 1;
                backend.upstream_model = Some("org/upstream".into());
            }
            c.models[0].fallback_order.clear();
        })
        .await
    }

    fn prompt() -> Value {
        json!({"model": "default", "prompt": "a lighthouse", "size": "64x64"})
    }

    const GENERATIONS: &str = "/v1/images/generations";

    #[tokio::test]
    async fn an_image_request_reaches_its_backend_and_is_logged() {
        let (mock, chats) = (Mock::start().await, Mock::start().await);
        let server = server([mock.url(), mock.url(), chats.url()]).await;
        let response = server.post(GENERATIONS, &prompt()).await;
        assert_eq!(response.status(), 200);
        assert_eq!(response.headers()["x-llama-lb-route"], "primary");
        let target = response.headers()["x-llama-lb-target"]
            .to_str()
            .unwrap()
            .to_owned();
        let body: Value = response.json().await.unwrap();
        assert_eq!(body["data"][0]["b64_json"], PICTURE);
        let seen = &mock.requests()[0];
        assert_eq!(seen.path, GENERATIONS);
        assert_eq!(
            seen.body,
            json!({"model": "org/upstream", "prompt": "a lighthouse", "size": "64x64"})
        );
        eventually(|| !server.app.metrics.recent(&target).is_empty()).await;
        let record = &server.app.metrics.recent(&target)[0];
        assert_eq!((record.api, record.status), (Api::Images, 200));
        assert_eq!(record.requested_model, "default");
        assert_eq!(server.in_flight(), 0);
    }

    #[tokio::test]
    async fn a_stream_is_passed_on_unchanged() {
        let mock = Mock::start().await;
        let server = server([mock.url(), mock.url(), dead_url().await]).await;
        let mut body = prompt();
        body["stream"] = true.into();
        let response = server.post(GENERATIONS, &body).await;
        assert_eq!(response.headers()["content-type"], "text/event-stream");
        let text = response.text().await.unwrap();
        assert!(
            text.starts_with("event: image_generation.completed\ndata: {"),
            "{text}"
        );
        assert!(text.contains(PICTURE) && text.ends_with("\n\n"), "{text}");
    }

    #[tokio::test]
    async fn pictures_and_text_never_mix() {
        let (pictures, chats) = (Mock::start().await, Mock::start().await);
        let cloud = Mock::start().await;
        let urls = [pictures.url(), pictures.url(), chats.url()];
        let server = server_with(urls, |c| {
            c.openrouter.base_url = format!("{}/v1", cloud.url());
        });
        let server = server.await;
        // All image slots are taken, and only a text model and OpenRouter are left.
        pictures.hold(true);
        let http = &server;
        let first = async { http.post(GENERATIONS, &prompt()).await.status() };
        let second = async { http.post(GENERATIONS, &prompt()).await.status() };
        let third = async {
            eventually(|| server.in_flight() == 2).await;
            let status = server.post(GENERATIONS, &prompt()).await.status();
            pictures.hold(false);
            status
        };
        let (first, second, third) = tokio::join!(first, second, third);
        assert_eq!((first.as_u16(), second.as_u16()), (200, 200));
        assert_eq!(third.as_u16(), 429);
        assert_eq!(chats.requests().len(), 0);
        assert_eq!(cloud.requests().len(), 0);

        // The text model makes no pictures.
        let mut body = prompt();
        body["model"] = "model-b".into();
        assert_eq!(server.post(GENERATIONS, &body).await.status(), 502);
        // And chats for it do not end up at an image model.
        drop(chats);
        let before = pictures.requests().len();
        let body = chat("model-b", false);
        let answer = server.post("/v1/chat/completions", &body).await;
        assert_eq!(answer.headers()["x-llama-lb-target"], "openrouter:personal");
        assert_eq!(pictures.requests().len(), before);
        assert_eq!(cloud.requests().len(), 1);
    }

    #[tokio::test]
    async fn a_named_fallback_model_is_used() {
        let mock = Mock::start().await;
        let (url, dead) = (mock.url(), dead_url().await);
        let server = TestServer::start(|c| {
            for backend in &mut c.backends {
                backend.base_url.clone_from(&dead);
                backend.api = vec![Api::Images];
            }
            c.backends[2].base_url = url;
        })
        .await;
        let response = server.post(GENERATIONS, &prompt()).await;
        assert_eq!(response.status(), 200);
        assert_eq!(response.headers()["x-llama-lb-route"], "model_fallback");
    }

    #[tokio::test]
    async fn a_form_arrives_unchanged_after_a_retry() {
        let (broken, working) = (Mock::start().await, Mock::start().await);
        broken.status(503);
        let server = server([broken.url(), working.url(), dead_url().await]).await;
        let picture: Vec<u8> = (0..=255).cycle().take(3 << 20).collect();
        // Whichever backend comes first, one of two requests meets the broken one.
        for _ in 0..2 {
            let file = |name: &str| {
                multipart::Part::bytes(picture.clone())
                    .file_name(name.to_owned())
                    .mime_str("image/png")
                    .unwrap()
            };
            let form = multipart::Form::new()
                .text("model", "model-a")
                .part("image[]", file("first.png"))
                .part("image[]", file("second one.png"))
                .text("prompt", "größer");
            let request = server.http.post(server.url("/v1/images/edits"));
            let response = request.bearer_auth(KEY).multipart(form).send().await;
            assert_eq!(response.unwrap().status(), 200);
        }
        assert!(!broken.requests().is_empty());
        for seen in broken.requests().iter().chain(&working.requests()) {
            assert_eq!(seen.path, "/v1/images/edits");
            let expected = json!([
                {"name": "model", "file": null, "type": null, "data": b"org/upstream"},
                {"name": "image[]", "file": "first.png", "type": "image/png", "data": picture},
                {"name": "image[]", "file": "second one.png", "type": "image/png", "data": picture},
                {"name": "prompt", "file": null, "type": null, "data": "größer".as_bytes()},
            ]);
            assert!(seen.body == expected, "the form was changed");
        }
    }

    #[tokio::test]
    async fn bad_requests_are_refused_in_the_openai_format() {
        let mock = Mock::start().await;
        let server = server([mock.url(), mock.url(), mock.url()]).await;
        for (body, status) in [
            (json!({"prompt": "x"}), 400),
            (json!({"model": "nope"}), 404),
            (json!([]), 400),
        ] {
            let response = server.post(GENERATIONS, &body).await;
            assert_eq!(response.status(), status, "{body}");
            let error: Value = response.json().await.unwrap();
            assert_eq!(error["error"]["type"], "invalid_request_error");
        }
        let form = multipart::Form::new().text("prompt", "x");
        let request = server.http.post(server.url("/v1/images/edits"));
        let response = request.bearer_auth(KEY).multipart(form).send().await;
        assert_eq!(response.unwrap().status(), 400);
        assert_eq!(mock.requests().len(), 0);
    }

    #[tokio::test]
    async fn the_slot_is_free_after_the_client_leaves() {
        let mock = Mock::start().await;
        let server = server([mock.url(), mock.url(), dead_url().await]).await;
        mock.hold(true);
        let body = prompt();
        tokio::select! {
            _ = server.post(GENERATIONS, &body) => panic!("the mock was held"),
            () = eventually(|| server.in_flight() == 1) => {}
        }
        eventually(|| server.in_flight() == 0).await;
    }

    #[tokio::test]
    async fn models_are_listed_with_what_they_can_do() {
        let mock = Mock::start().await;
        let server = server([mock.url(), mock.url(), mock.url()]).await;
        let snapshot = server.app.live.snapshot();
        for (backend, pool) in snapshot.backends() {
            health::check(&server.app, backend, pool).await;
        }
        let list: Value = server.get("/v1/models").await.json().await.unwrap();
        let of = |id: &str| {
            let data = list["data"].as_array().unwrap();
            data.iter().find(|entry| entry["id"] == id).unwrap()
        };
        for name in ["model-a", "default"] {
            assert_eq!(of(name)["capabilities"]["described"], "org/upstream");
        }
        assert!(of("model-b").get("capabilities").is_none());
    }

    #[tokio::test]
    async fn adapters_are_listed_under_the_name_of_the_engine() {
        let mock = Mock::start().await;
        let server = server([mock.url(), mock.url(), mock.url()]).await;
        let response = server.get("/v1/loras?model=model-a").await;
        assert_eq!(response.status(), 200);
        let body: Value = response.json().await.unwrap();
        assert_eq!(body["query"], "model=org%2Fupstream");
        assert_eq!(server.get("/v1/loras").await.status(), 400);
        assert_eq!(server.get("/v1/loras?model=nope").await.status(), 404);
        assert_eq!(server.in_flight(), 0);
    }
}
