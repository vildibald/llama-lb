//! Passes a request to a target and streams the answer back.

use std::sync::Arc;

use axum::{
    body::{Body, to_bytes},
    http::{HeaderMap, HeaderName, HeaderValue, header},
    response::Response,
};
use futures::StreamExt;
use http_body_util::LengthLimitError;
use serde_json::{Map, Value};

use crate::{
    config::{Api, Backend, Model},
    error::ApiError,
    router::{self, Plan, RouteKind, SlotGuard},
    state::{App, Caller},
};

const TARGET_HEADER: HeaderName = HeaderName::from_static("x-llama-lb-target");
const ROUTE_HEADER: HeaderName = HeaderName::from_static("x-llama-lb-route");

/// Client headers that mean something to an engine. Everything else, credentials above all, stays
/// here; without `accept-encoding`, answers arrive uncompressed.
const FORWARDED_HEADERS: [HeaderName; 3] = [
    header::ACCEPT,
    HeaderName::from_static("anthropic-version"),
    HeaderName::from_static("anthropic-beta"),
];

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
    let model = requested_model(&caller, &body)?;

    if !endpoint.takes_slot {
        return count(app, &caller, model, endpoint, headers, body).await;
    }

    let max_attempts = caller.snapshot.config().routing.max_attempts as usize;
    let mut plan = Plan::new(&caller.snapshot, &caller.key, model, endpoint.api);
    let mut failure = None;
    while plan.tried.len() < max_attempts {
        let Some(choice) = plan.next().await else {
            break;
        };
        match send(app, choice.backend, endpoint, headers, &mut body).await {
            Ok(response) => {
                let id = &choice.backend.id;
                return Ok(respond(response, id, choice.route, Some(choice.slot)));
            }
            Err(error) => {
                failure = Some(error);
                if matches!(failure, Some(SendError::TimedOut)) {
                    // The client has waited long enough, and another try could take as long again.
                    break;
                }
                plan.tried.push(choice.backend.id.clone());
            }
        }
    }
    Err(match failure {
        Some(error) => error.for_client(model),
        None if plan.is_only_full() => ApiError::Busy,
        None => unavailable(model),
    })
}

/// Counts tokens on a backend of the requested model. This needs no slot, and no other model could
/// stand in, because it may count differently.
async fn count(
    app: &App,
    caller: &Caller,
    model: &Model,
    endpoint: Endpoint,
    headers: &HeaderMap,
    mut body: Map<String, Value>,
) -> Result<Response, ApiError> {
    let mut result = Err(unavailable(model));
    for (backend, _) in router::candidates(&caller.snapshot, &model.name, endpoint.api, &[]) {
        match send(app, backend, endpoint, headers, &mut body).await {
            Ok(response) => return Ok(respond(response, &backend.id, RouteKind::Primary, None)),
            Err(error) => result = Err(error.for_client(model)),
        }
    }
    result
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
    #[error("cannot connect: {0:?}")]
    Connect(reqwest::Error),
    #[error("no answer in time")]
    TimedOut,
    #[error("connection lost: {0:?}")]
    Lost(reqwest::Error),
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

async fn send(
    app: &App,
    backend: &Backend,
    endpoint: Endpoint,
    headers: &HeaderMap,
    body: &mut Map<String, Value>,
) -> Result<reqwest::Response, SendError> {
    let name = backend.upstream_model.as_ref().unwrap_or(&backend.model);
    body.insert("model".to_owned(), name.as_str().into());
    let result = try_send(app, backend, endpoint, headers, body).await;
    if let Err(error) = &result {
        tracing::warn!(backend = backend.id, "request failed: {error}");
    }
    result
}

async fn try_send(
    app: &App,
    backend: &Backend,
    endpoint: Endpoint,
    headers: &HeaderMap,
    body: &Map<String, Value>,
) -> Result<reqwest::Response, SendError> {
    let url = format!(
        "{}{}",
        backend.base_url.trim_end_matches('/'),
        endpoint.path
    );
    let mut request = app.http.post(url).json(body);
    for name in &FORWARDED_HEADERS {
        if let Some(value) = headers.get(name) {
            request = request.header(name, value);
        }
    }
    if let Some(key) = &backend.api_key {
        request = request.bearer_auth(key.expose());
    }
    let response = request.send().await.map_err(|error| {
        if error.is_connect() {
            SendError::Connect(error)
        } else if error.is_timeout() {
            SendError::TimedOut
        } else {
            SendError::Lost(error)
        }
    })?;
    // The answers of an engine that is starting or stopping, and of a proxy in front of a dead one.
    if matches!(response.status().as_u16(), 502 | 503) {
        return Err(SendError::Status(response.status()));
    }
    Ok(response)
}

/// Turns the upstream's answer into ours. The slot is held until the body has been sent or the
/// client is gone.
fn respond(
    upstream: reqwest::Response,
    target: &str,
    route: RouteKind,
    slot: Option<SlotGuard>,
) -> Response {
    let status = upstream.status();
    let mut headers = upstream.headers().clone();
    for name in &HOP_HEADERS {
        headers.remove(name);
    }
    let is_sse = headers
        .get(header::CONTENT_TYPE)
        .is_some_and(|value| value.as_bytes().starts_with(b"text/event-stream"));
    if is_sse {
        headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-cache"));
        // nginx would otherwise collect the stream before passing it on.
        headers.insert("x-accel-buffering", HeaderValue::from_static("no"));
    }
    if let Ok(target) = HeaderValue::from_str(target) {
        headers.insert(TARGET_HEADER, target);
    }
    headers.insert(ROUTE_HEADER, HeaderValue::from_static(route.as_str()));

    let body = upstream.bytes_stream().map(move |chunk| {
        let _held = &slot;
        chunk.map_err(|error| {
            tracing::warn!("answer cut off: {error:?}");
            error
        })
    });
    let mut response = Response::new(Body::from_stream(body));
    *response.status_mut() = status;
    *response.headers_mut() = headers;
    response
}
