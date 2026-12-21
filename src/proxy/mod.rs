//! The API for clients.

use std::sync::Arc;

use axum::{
    Json, Router,
    extract::State,
    http::HeaderMap,
    response::{IntoResponse, Response},
    routing::get,
};
use serde_json::json;

use crate::{config::Api, error::ApiError, state::App};

pub fn routes() -> Router<Arc<App>> {
    Router::new().route("/v1/models", get(models))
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

#[cfg(test)]
mod tests {
    use reqwest::StatusCode;
    use serde_json::Value;

    use crate::testing::{KEY, TestServer};

    async fn ids(server: &TestServer) -> Vec<String> {
        let body: Value = server.get("/v1/models").await.json().await.unwrap();
        let data = body["data"].as_array().unwrap();
        data.iter()
            .map(|m| m["id"].as_str().unwrap().to_owned())
            .collect()
    }

    #[tokio::test]
    async fn lists_only_the_models_of_the_key() {
        let server = TestServer::start(|_| {}).await;
        assert_eq!(ids(&server).await, ["model-a", "default", "model-b"]);
        let server = TestServer::start(|c| c.api_keys[0].models = vec!["model-b".into()]).await;
        assert_eq!(ids(&server).await, ["model-b"]);
    }

    #[tokio::test]
    async fn accepts_the_key_in_both_headers_only_when_valid() {
        let server = TestServer::start(|_| {}).await;
        for (name, value, expected) in [
            ("authorization", format!("Bearer {KEY}"), StatusCode::OK),
            ("authorization", format!("bearer {KEY}"), StatusCode::OK),
            ("x-api-key", KEY.to_owned(), StatusCode::OK),
            ("x-api-key", format!("{KEY}x"), StatusCode::UNAUTHORIZED),
            (
                "authorization",
                format!("Basic {KEY}"),
                StatusCode::UNAUTHORIZED,
            ),
            ("x-other", KEY.to_owned(), StatusCode::UNAUTHORIZED),
        ] {
            let request = server.http.get(server.url("/v1/models"));
            let response = request.header(name, &value).send().await.unwrap();
            assert_eq!(response.status(), expected, "{name}: {value}");
        }
    }

    #[tokio::test]
    async fn rejects_a_disabled_key() {
        let server = TestServer::start(|c| c.api_keys[0].enabled = false).await;
        let response = server.get("/v1/models").await;
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
        let body: Value = response.json().await.unwrap();
        assert_eq!(body["error"]["code"], "invalid_api_key");
    }

    #[tokio::test]
    async fn records_the_last_use_without_reloading_the_config_each_time() {
        let server = TestServer::start(|_| {}).await;
        server.get("/v1/models").await;
        let used = async || {
            let stored = server.app.db.stored_config().await.unwrap();
            stored.api_keys.first().and_then(|row| row.last_used_at)
        };
        while used().await.is_none() {
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        let version = server.app.db.config_version().await.unwrap();
        server.app.db.touch_api_key("laptop").await.unwrap();
        assert_eq!(server.app.db.config_version().await.unwrap(), version);
    }
}
