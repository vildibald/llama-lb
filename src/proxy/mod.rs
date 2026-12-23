//! The API for clients.

pub mod effort;
mod forward;
mod relay;
#[cfg(test)]
mod tests;

use std::sync::Arc;

use axum::{
    Json, Router,
    body::Body,
    extract::State,
    http::HeaderMap,
    response::{IntoResponse, Response},
    routing::{MethodRouter, get, post},
};
use serde_json::json;

use self::forward::Endpoint;
use crate::{config::Api, router::EndpointKind, state::App};

pub fn routes() -> Router<Arc<App>> {
    Router::new()
        .route("/v1/models", get(models))
        .route(
            "/v1/chat/completions",
            endpoint(
                "/v1/chat/completions",
                Api::OpenAi,
                true,
                EndpointKind::ChatCompletions,
            ),
        )
        .route(
            "/v1/completions",
            endpoint(
                "/v1/completions",
                Api::OpenAi,
                true,
                EndpointKind::Completions,
            ),
        )
        .route(
            "/v1/responses",
            endpoint(
                "/v1/responses",
                Api::Responses,
                true,
                EndpointKind::Responses,
            ),
        )
        .route(
            "/v1/messages",
            endpoint("/v1/messages", Api::Anthropic, true, EndpointKind::Messages),
        )
        .route(
            "/v1/messages/count_tokens",
            endpoint(
                "/v1/messages/count_tokens",
                Api::Anthropic,
                false,
                EndpointKind::CountTokens,
            ),
        )
}

fn endpoint(
    path: &'static str,
    api: Api,
    takes_slot: bool,
    kind: EndpointKind,
) -> MethodRouter<Arc<App>> {
    let endpoint = Endpoint {
        path,
        api,
        kind,
        takes_slot,
    };
    post(
        async move |State(app): State<Arc<App>>, headers: HeaderMap, body: Body| {
            forward::handle(&app, endpoint, &headers, body).await
        },
    )
}

/// Lists the models and aliases the key may use.
async fn models(State(app): State<Arc<App>>, headers: HeaderMap) -> Response {
    let caller = match app.authenticate(&headers) {
        Ok(caller) => caller,
        Err(error) => return error.response(Api::OpenAi),
    };
    let data: Vec<_> = caller
        .snapshot
        .config()
        .models
        .iter()
        .filter(|model| caller.key.allows(&model.name))
        .flat_map(|model| std::iter::once(&model.name).chain(&model.aliases))
        .map(|id| json!({"id": id, "object": "model", "created": 0, "owned_by": "llama-lb"}))
        .collect();
    Json(json!({"object": "list", "data": data})).into_response()
}
