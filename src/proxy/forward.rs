//! Passes a request to a target and streams the answer back.

use std::{sync::Arc, time::Instant};

use axum::{
    body::{Body, to_bytes},
    http::{HeaderMap, HeaderName, HeaderValue, header},
    response::Response,
};
use http_body_util::LengthLimitError;
use serde_json::{Map, Value};

use super::{
    effort::{self, Effort, Step},
    relay::{self, Format},
};
use crate::{
    config::{Api, Backend, Model, Secret},
    error::ApiError,
    health,
    metrics::{Recording, Splitter},
    router::{self, EndpointKind, Plan, RouteKind, SlotGuard},
    state::{App, Caller},
};

const TARGET_HEADER: HeaderName = HeaderName::from_static("x-llama-lb-target");
const ROUTE_HEADER: HeaderName = HeaderName::from_static("x-llama-lb-route");
/// The effort that was used, when the model rejected the requested one.
const EFFORT_HEADER: HeaderName = HeaderName::from_static("x-llama-lb-effort");

/// Client headers that mean something to an engine. Everything else, credentials above all, stays
/// here; without `accept-encoding`, answers arrive uncompressed.
const FORWARDED_HEADERS: [HeaderName; 3] = [
    header::ACCEPT,
    HeaderName::from_static("anthropic-version"),
    HeaderName::from_static("anthropic-beta"),
];

/// Client headers with an id of the conversation, best first. Without one, `prompt_cache_key` in the
/// body is used.
const SESSION_HEADERS: [HeaderName; 5] = [
    HeaderName::from_static("x-session-affinity"),
    HeaderName::from_static("x-claude-code-session-id"),
    HeaderName::from_static("x-session-id"),
    HeaderName::from_static("session-id"),
    HeaderName::from_static("session_id"),
];
/// Longer ids are ignored, because they are kept in memory.
const MAX_SESSION_ID: usize = 256;

/// Headers about the connection to the upstream rather than about its answer.
const HOP_HEADERS: [HeaderName; 4] = [
    header::CONNECTION,
    header::TRANSFER_ENCODING,
    header::UPGRADE,
    HeaderName::from_static("keep-alive"),
];

/// An endpoint of the client API.
#[derive(Debug, Clone, Copy)]
pub struct Endpoint {
    pub path: &'static str,
    pub api: Api,
    pub kind: EndpointKind,
    /// Whether the engine generates, which needs a slot.
    pub takes_slot: bool,
}

pub async fn handle(
    app: &Arc<App>,
    endpoint: Endpoint,
    headers: &HeaderMap,
    body: Body,
) -> Response {
    match forward(app, endpoint, headers, body).await {
        Ok(response) => response,
        Err(error) => error.response(endpoint.api),
    }
}

async fn forward(
    app: &Arc<App>,
    endpoint: Endpoint,
    headers: &HeaderMap,
    body: Body,
) -> Result<Response, ApiError> {
    let caller = app.authenticate(headers)?;
    let limit = caller.snapshot.config().server.max_body_mb << 20;
    let body = to_bytes(body, limit).await.map_err(|error| {
        if error.into_inner().is::<LengthLimitError>() {
            ApiError::BodyTooLarge
        } else {
            ApiError::BadRequest("the request body was cut off".to_owned())
        }
    })?;
    let mut body: Map<String, Value> = serde_json::from_slice(&body)
        .map_err(|error| ApiError::BadRequest(format!("the body is not a JSON object: {error}")))?;
    validate_responses_body(endpoint, &mut body)?;
    if !endpoint.takes_slot {
        return count(app, &caller, endpoint, headers, body).await;
    }

    let mut recording = Recording::new(&app.metrics, &caller.key.id, endpoint.api);
    recording.record.stream = body.get("stream") == Some(&Value::Bool(true));
    if let Some(Value::String(name)) = body.get("model") {
        recording.requested_model(name);
    }
    let result = generate(app, &caller, endpoint, headers, body, &mut recording).await;
    match result {
        Ok((upstream, slot, hide_usage)) => Ok(respond(upstream, slot, hide_usage, recording)),
        Err(error) => {
            recording.record.status = error.status().as_u16();
            recording.finish(Some(error.message()));
            Err(error)
        }
    }
}

type Answer = (reqwest::Response, Option<SlotGuard>, bool);

/// Finds a target that answers. Also returns the slot, and whether to hide the usage event.
async fn generate(
    app: &App,
    caller: &Caller,
    endpoint: Endpoint,
    headers: &HeaderMap,
    mut body: Map<String, Value>,
    recording: &mut Recording,
) -> Result<Answer, ApiError> {
    let model = requested_model(caller, &body)?;
    let hide_usage =
        endpoint.api == Api::OpenAi && recording.record.stream && ask_for_usage(&mut body);
    let max_attempts = caller.snapshot.config().routing.max_attempts as usize;
    let session = session_id(headers, &body);
    let mut plan = Plan::new(
        &caller.snapshot,
        &caller.key,
        model,
        endpoint.api,
        endpoint.kind,
        session,
    );
    let mut failure = None;
    while plan.tried.len() < max_attempts {
        let Some(choice) = plan.next().await else {
            break;
        };
        let target = Target::local(choice.backend, endpoint);
        recording.sent_to(&target.name, &choice.backend.model, choice.route);
        match send(app, &target, headers, &mut body).await {
            Ok(response) => return Ok((response, Some(choice.slot), hide_usage)),
            Err(error) => {
                if let SendError::Connect(reason) = &error
                    && caller.snapshot.config().health.mark_dead_on_connect_error
                {
                    health::report(app, choice.slot.pool(), &Err(reason.clone())).await;
                }
                failure = Some(error);
                if matches!(failure, Some(SendError::TimedOut)) {
                    // The client has waited long enough, and another try could take as long again.
                    break;
                }
                plan.tried.push(choice.backend.id.clone());
            }
        }
    }
    if !matches!(failure, Some(SendError::TimedOut))
        && let Some(target) = Target::openrouter(caller, endpoint)
    {
        recording.sent_to(&target.name, target.model, RouteKind::OpenRouter);
        return match send(app, &target, headers, &mut body).await {
            Ok(response) => Ok((response, None, hide_usage)),
            Err(error) => Err(error.for_client(model)),
        };
    }
    Err(match failure {
        Some(error) => error.for_client(model),
        None if plan.is_only_full() => ApiError::Busy,
        None => unavailable(model),
    })
}

/// The client's id of the conversation.
fn session_id<'a>(headers: &'a HeaderMap, body: &'a Map<String, Value>) -> Option<&'a str> {
    SESSION_HEADERS
        .iter()
        .filter_map(|name| headers.get(name)?.to_str().ok())
        .chain(body.get("prompt_cache_key").and_then(Value::as_str))
        .find(|id| !id.is_empty() && id.len() <= MAX_SESSION_ID)
}

/// Makes a stream end with its token counts. Returns whether that was our wish and not the client's.
fn ask_for_usage(body: &mut Map<String, Value>) -> bool {
    let options = body
        .entry("stream_options")
        .or_insert_with(|| Value::Object(Map::new()));
    if options.is_null() {
        *options = Value::Object(Map::new());
    }
    // Anything else is the client's mistake, which the engine will report.
    let Some(options) = options.as_object_mut() else {
        return false;
    };
    options.insert("include_usage".to_owned(), true.into()) != Some(Value::Bool(true))
}

/// Counts tokens on a backend of the requested model. This needs no slot, and no other model could
/// stand in, because it may count differently.
async fn count(
    app: &App,
    caller: &Caller,
    endpoint: Endpoint,
    headers: &HeaderMap,
    mut body: Map<String, Value>,
) -> Result<Response, ApiError> {
    let model = requested_model(caller, &body)?;
    let mut result = Err(unavailable(model));
    for (backend, _) in router::candidates(
        &caller.snapshot,
        &model.name,
        endpoint.api,
        endpoint.kind,
        &[],
    ) {
        let target = Target::local(backend, endpoint);
        match send(app, &target, headers, &mut body).await {
            Ok(upstream) => {
                let mut response = head(&upstream, &backend.id, RouteKind::Primary);
                *response.body_mut() = Body::from_stream(upstream.bytes_stream());
                return Ok(response);
            }
            Err(error) => result = Err(error.for_client(model)),
        }
    }
    result
}

/// The gateway deliberately exposes only stateless Responses requests.
fn validate_responses_body(
    endpoint: Endpoint,
    body: &mut Map<String, Value>,
) -> Result<(), ApiError> {
    if endpoint.api != Api::Responses {
        return Ok(());
    }
    for field in ["previous_response_id", "conversation", "prompt"] {
        if body.get(field).is_some_and(|value| !value.is_null()) {
            return Err(ApiError::BadRequest(format!(
                "\"{field}\" is not supported by the stateless Responses route"
            )));
        }
    }
    for field in ["store", "background"] {
        match body.get(field).cloned() {
            None | Some(Value::Null) => {
                body.insert(field.to_owned(), Value::Bool(false));
            }
            Some(Value::Bool(false)) => {}
            _ => {
                return Err(ApiError::BadRequest(format!(
                    "\"{field}\" must be false or null for the stateless Responses route"
                )));
            }
        }
    }
    Ok(())
}

fn unavailable(model: &Model) -> ApiError {
    ApiError::Unavailable(format!("no backend for {} is available", model.name))
}

/// The model the request names, if it exists and the key may use it.
fn requested_model<'a>(
    caller: &'a Caller,
    body: &Map<String, Value>,
) -> Result<&'a Model, ApiError> {
    let name = body
        .get("model")
        .and_then(Value::as_str)
        .ok_or_else(|| ApiError::BadRequest("\"model\" is missing".to_owned()))?;
    caller
        .snapshot
        .model(name)
        .filter(|model| caller.key.allows(&model.name))
        .ok_or_else(|| ApiError::ModelNotFound(name.to_owned()))
}

/// Why an attempt failed before anything reached the client.
#[derive(Debug, thiserror::Error)]
enum SendError {
    #[error("cannot connect: {0}")]
    Connect(String),
    #[error("no answer in time")]
    TimedOut,
    #[error("connection lost: {0}")]
    Lost(String),
    #[error("answered {0}")]
    Status(reqwest::StatusCode),
}

impl SendError {
    /// Says nothing about the backend, since not every client should know the machines.
    fn for_client(&self, model: &Model) -> ApiError {
        match self {
            Self::TimedOut => ApiError::Unavailable(format!(
                "the backend for {} did not answer in time",
                model.name
            )),
            _ => unavailable(model),
        }
    }
}

/// Where a request is sent.
struct Target<'a> {
    /// The backend's id, or `openrouter:` and the account.
    name: String,
    url: String,
    api_key: Option<&'a Secret>,
    /// The name of the model there.
    model: &'a str,
}

impl<'a> Target<'a> {
    fn local(backend: &'a Backend, endpoint: Endpoint) -> Self {
        Self {
            name: backend.id.clone(),
            url: format!(
                "{}{}",
                backend.base_url.trim_end_matches('/'),
                endpoint.path
            ),
            api_key: backend.api_key.as_ref(),
            model: backend.upstream_model.as_ref().unwrap_or(&backend.model),
        }
    }

    /// The account and model for this API key, if it may use OpenRouter at all.
    ///
    /// OpenRouter accepts these wire formats, so requests need no translation.
    fn openrouter(caller: &'a Caller, endpoint: Endpoint) -> Option<Self> {
        // Responses is opt-in and local-only; never forward it to a cloud account implicitly.
        if endpoint.api == Api::Responses {
            return None;
        }
        let (config, key) = (caller.snapshot.config(), &caller.key);
        if !config.routing.openrouter_fallback || !key.openrouter_fallback {
            return None;
        }
        let openrouter = &config.openrouter;
        let id = key
            .openrouter_account
            .as_ref()
            .or(openrouter.default_account.as_ref())?;
        let account = openrouter.accounts.iter().find(|a| a.id == *id)?;
        // The configured URL already ends with the version.
        let path = endpoint.path.trim_start_matches("/v1");
        Some(Self {
            name: format!("openrouter:{id}"),
            url: format!("{}{path}", openrouter.base_url.trim_end_matches('/')),
            api_key: account.api_key.as_ref(),
            model: key
                .openrouter_model
                .as_ref()
                .unwrap_or(&account.default_model),
        })
    }
}

async fn send(
    app: &App,
    target: &Target<'_>,
    headers: &HeaderMap,
    body: &mut Map<String, Value>,
) -> Result<reqwest::Response, SendError> {
    body.insert("model".to_owned(), target.model.into());
    let result = match Effort::of(body) {
        Some(effort) => {
            let result = send_with_effort(app, target, headers, body, &effort).await;
            // Another target may accept what this one did not.
            effort.restore(body);
            result
        }
        None => try_send(app, target, headers, body).await,
    };
    if let Err(error) = &result {
        tracing::warn!(to = target.name, "request failed: {error}");
    }
    result
}

/// Tries other efforts when the model rejects the requested one. If it accepts none, the client
/// gets the error for the one it requested.
async fn send_with_effort(
    app: &App,
    target: &Target<'_>,
    headers: &HeaderMap,
    body: &mut Map<String, Value>,
    effort: &Effort,
) -> Result<reqwest::Response, SendError> {
    let id = (target.url.as_str(), target.model);
    let mut refused = Vec::new();
    let mut answer = None;
    for step in app.refusals.order(id, effort, Instant::now()) {
        effort.apply(body, step);
        let response = try_send(app, target, headers, body).await?;
        let (mut response, is_rejected) = check_effort(response, step).await?;
        if !is_rejected {
            // Another error does not show that the model accepts this step.
            if response.status().is_success() {
                app.refusals
                    .learn(id, effort, &refused, step, Instant::now());
            }
            if step != effort.requested() {
                let level = HeaderValue::from_static(step.name());
                response.headers_mut().insert(EFFORT_HEADER, level);
            }
            return Ok(response);
        }
        refused.push(step);
        if step == effort.requested() {
            answer = Some(response);
        }
    }
    answer.ok_or_else(|| SendError::Lost("no effort was tried".to_owned()))
}

/// Whether the answer rejects the effort. Returns the answer too, since looking at it consumes it.
async fn check_effort(
    response: reqwest::Response,
    step: Step,
) -> Result<(reqwest::Response, bool), SendError> {
    if !effort::may_be_rejection(response.status()) {
        return Ok((response, false));
    }
    let mut copy = Response::new(());
    *copy.status_mut() = response.status();
    *copy.headers_mut() = response.headers().clone();
    let body = response.bytes().await.map_err(send_error)?;
    let is_rejected = effort::is_rejection(&body, step);
    Ok((copy.map(|()| body).into(), is_rejected))
}

async fn try_send(
    app: &App,
    target: &Target<'_>,
    headers: &HeaderMap,
    body: &Map<String, Value>,
) -> Result<reqwest::Response, SendError> {
    let mut request = app.http.post(&target.url).json(body);
    for name in &FORWARDED_HEADERS {
        if let Some(value) = headers.get(name) {
            request = request.header(name, value);
        }
    }
    if let Some(key) = target.api_key {
        request = request.bearer_auth(key.expose());
    }
    let response = request.send().await.map_err(send_error)?;
    // The answers of an engine that is starting or stopping, and of a proxy in front of a dead one.
    if matches!(response.status().as_u16(), 502 | 503) {
        return Err(SendError::Status(response.status()));
    }
    Ok(response)
}

fn send_error(error: reqwest::Error) -> SendError {
    // With its causes, which say what actually went wrong.
    let reason = |error| format!("{:#}", anyhow::Error::from(error));
    if error.is_connect() {
        SendError::Connect(reason(error.without_url()))
    } else if error.is_timeout() {
        SendError::TimedOut
    } else {
        SendError::Lost(reason(error.without_url()))
    }
}

/// Passes the answer on. The slot is held until the body has been sent or the client is gone.
fn respond(
    upstream: reqwest::Response,
    slot: Option<SlotGuard>,
    hide_usage: bool,
    mut recording: Recording,
) -> Response {
    let record = &mut recording.record;
    record.status = upstream.status().as_u16();
    let route = record.route.unwrap_or(RouteKind::Primary);
    let mut response = head(
        &upstream,
        record.target.as_deref().unwrap_or_default(),
        route,
    );
    let format = if is_sse(upstream.headers()) {
        Format::Events {
            splitter: Splitter::default(),
            hide_usage,
        }
    } else {
        Format::whole()
    };
    *response.body_mut() = relay::body(upstream.bytes_stream(), format, recording, slot);
    response
}

/// Status and headers of the answer, with an empty body.
fn head(upstream: &reqwest::Response, target: &str, route: RouteKind) -> Response {
    let mut headers = upstream.headers().clone();
    for name in &HOP_HEADERS {
        headers.remove(name);
    }
    if is_sse(&headers) {
        // Events can be left out, so an announced length may be wrong.
        headers.remove(header::CONTENT_LENGTH);
        headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-cache"));
        // nginx would otherwise collect the stream before passing it on.
        headers.insert("x-accel-buffering", HeaderValue::from_static("no"));
    }
    if let Ok(target) = HeaderValue::from_str(target) {
        headers.insert(TARGET_HEADER, target);
    }
    headers.insert(ROUTE_HEADER, HeaderValue::from_static(route.as_str()));
    let mut response = Response::default();
    *response.status_mut() = upstream.status();
    *response.headers_mut() = headers;
    response
}

fn is_sse(headers: &HeaderMap) -> bool {
    headers
        .get(header::CONTENT_TYPE)
        .is_some_and(|value| value.as_bytes().starts_with(b"text/event-stream"))
}
