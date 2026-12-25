//! The `OpenAPI` document and its Swagger UI, both embedded into the binary.
//!
//! The document is hand-authored in `openapi/openapi.json`; client bodies follow the
//! upstream OpenAI and Anthropic specifications, linked from the operations.

use axum::{
    Router,
    http::{StatusCode, header},
    response::{IntoResponse, Response},
    routing::get,
};

const SPEC: &str = include_str!("../openapi/openapi.json");
const BUNDLE_JS: &str = include_str!("../openapi/swagger-ui-bundle.js");
const PRESET_JS: &str = include_str!("../openapi/swagger-ui-standalone-preset.js");
const STYLES_CSS: &str = include_str!("../openapi/swagger-ui.css");

const PAGE: &str = r##"<!doctype html>
<html lang="en">
<head>
  <meta charset="utf-8">
  <meta name="viewport" content="width=device-width, initial-scale=1">
  <title>llama-lb API</title>
  <link rel="stylesheet" href="swagger-ui.css">
</head>
<body>
  <div id="swagger-ui"></div>
  <script src="swagger-ui-bundle.js"></script>
  <script src="swagger-ui-standalone-preset.js"></script>
  <script>
    window.ui = SwaggerUIBundle({
      url: "../openapi.json",
      dom_id: "#swagger-ui",
      presets: [SwaggerUIBundle.presets.apis, SwaggerUIStandalonePreset],
      layout: "StandaloneLayout",
      // The spec stays on this server; nothing is sent to a validator.
      validatorUrl: null,
    });
  </script>
</body>
</html>
"##;

pub fn routes<S: Clone + Send + Sync + 'static>() -> Router<S> {
    Router::new()
        .route("/openapi.json", get(spec))
        .route("/docs", get(|| async { redirect() }))
        .route("/docs/", get(page))
        .route(
            "/docs/swagger-ui-bundle.js",
            get(|| async { asset(BUNDLE_JS, "text/javascript; charset=utf-8") }),
        )
        .route(
            "/docs/swagger-ui-standalone-preset.js",
            get(|| async { asset(PRESET_JS, "text/javascript; charset=utf-8") }),
        )
        .route(
            "/docs/swagger-ui.css",
            get(|| async { asset(STYLES_CSS, "text/css; charset=utf-8") }),
        )
}

fn redirect() -> Response {
    (
        StatusCode::PERMANENT_REDIRECT,
        [(header::LOCATION, "docs/")],
    )
        .into_response()
}

async fn page() -> Response {
    asset(PAGE, "text/html; charset=utf-8")
}

async fn spec() -> Response {
    asset(SPEC, "application/json; charset=utf-8")
}

fn asset(body: &'static str, content_type: &'static str) -> Response {
    // The page uses an inline script, so script/style need 'unsafe-inline';
    // everything else stays on this server.
    const CSP: &str = "default-src 'self'; base-uri 'none'; form-action 'self'; frame-ancestors 'none'; object-src 'none'; script-src 'self' 'unsafe-inline'; style-src 'self' 'unsafe-inline'; img-src 'self' data:";
    (
        [
            (header::CONTENT_TYPE, content_type),
            (header::CACHE_CONTROL, "no-cache"),
            (header::CONTENT_SECURITY_POLICY, CSP),
            (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
            (header::REFERRER_POLICY, "no-referrer"),
        ],
        body,
    )
        .into_response()
}

#[cfg(test)]
mod tests {
    use serde_json::Value;

    use super::*;
    use crate::testing::TestServer;

    /// Every route the server serves, with the HTTP methods it accepts.
    ///
    /// Axum offers no route-introspection API, so this table mirrors the routers
    /// (`proxy`, `admin_api`, `usage_page`, `server` and `openapi`) by hand; the test
    /// fails if the spec's path set or any path's methods drift from it.
    const METHODS: &[(&str, &[&str])] = &[
        ("/healthz", &["get"]),
        ("/v1/models", &["get"]),
        ("/v1/chat/completions", &["post"]),
        ("/v1/completions", &["post"]),
        ("/v1/images/generations", &["post"]),
        ("/v1/images/edits", &["post"]),
        ("/v1/images/mask", &["post"]),
        ("/v1/videos", &["get", "post"]),
        ("/v1/videos/{id}", &["get", "delete"]),
        ("/v1/videos/{id}/content", &["get"]),
        ("/v1/loras", &["get"]),
        ("/comfyui/{model}/{path}", &["get", "post"]),
        ("/comfyui/{model}/ws", &["get"]),
        ("/mcp", &["post"]),
        ("/mcp/files/{token}", &["get", "put"]),
        ("/v1/messages", &["post"]),
        ("/v1/messages/count_tokens", &["post"]),
        ("/v1/responses", &["post"]),
        ("/v1/responses/input_tokens", &["post"]),
        ("/v1/responses/compact", &["post"]),
        ("/v1/responses/{id}", &["get", "delete"]),
        ("/v1/responses/{id}/input_items", &["get"]),
        ("/v1/responses/{id}/cancel", &["post"]),
        ("/v1/conversations", &["post"]),
        ("/v1/conversations/{id}", &["get", "post", "delete"]),
        ("/v1/conversations/{id}/items", &["get", "post"]),
        ("/v1/conversations/{id}/items/{item_id}", &["get", "delete"]),
        ("/admin/api/login", &["post"]),
        ("/admin/api/login-options", &["get"]),
        ("/admin/api/oidc-login", &["get"]),
        ("/admin/api/oidc-callback", &["get"]),
        ("/admin/api/me", &["get"]),
        ("/admin/api/password", &["post"]),
        ("/admin/api/move", &["post"]),
        ("/admin/api/logout", &["post"]),
        ("/admin/api/backends", &["get", "post"]),
        ("/admin/api/backends/{id}", &["patch", "delete"]),
        ("/admin/api/backends/{id}/reset", &["post"]),
        ("/admin/api/backends/{id}/check", &["post"]),
        ("/admin/api/models", &["get", "post"]),
        ("/admin/api/models/{id}", &["patch", "delete"]),
        ("/admin/api/models/{id}/reset", &["post"]),
        ("/admin/api/openrouter", &["get", "post"]),
        ("/admin/api/openrouter/{id}", &["patch", "delete"]),
        ("/admin/api/openrouter/{id}/reset", &["post"]),
        ("/admin/api/openrouter/{id}/test", &["post"]),
        ("/admin/api/keys", &["get", "post"]),
        ("/admin/api/keys/{id}", &["patch", "delete"]),
        ("/admin/api/keys/{id}/reset", &["post"]),
        ("/admin/api/users", &["get", "post"]),
        ("/admin/api/users/sync", &["post"]),
        ("/admin/api/users/import", &["post"]),
        ("/admin/api/users/{id}", &["patch", "delete"]),
        ("/admin/api/users/{id}/password", &["post"]),
        ("/admin/api/my/keys", &["get", "post"]),
        ("/admin/api/my/keys/{id}", &["patch", "delete"]),
        ("/admin/api/my/usage/models", &["get"]),
        ("/admin/api/my/usage/performance", &["get"]),
        ("/admin/api/settings", &["get", "patch"]),
        ("/admin/api/settings/reset", &["post"]),
        ("/admin/api/config/effective", &["get"]),
        ("/admin/api/config/diff", &["get"]),
        ("/admin/api/overview", &["get"]),
        ("/admin/api/events", &["get"]),
        ("/admin/api/stats", &["get"]),
        ("/admin/api/throughput", &["get"]),
        ("/admin/api/slot-usage", &["get"]),
        ("/admin/api/slot-usage/live", &["get"]),
        ("/admin/api/logs", &["get"]),
        ("/admin/api/logs/stream", &["get"]),
        ("/admin/api/backend-events", &["get"]),
        ("/usage/api/models", &["get"]),
        ("/usage/api/performance", &["get"]),
        ("/openapi.json", &["get"]),
        ("/docs/", &["get"]),
    ];

    #[test]
    fn the_spec_documents_every_route() {
        let spec: Value = serde_json::from_str(SPEC).unwrap();
        assert_eq!(spec["openapi"], "3.1.0");
        let paths = spec["paths"].as_object().unwrap();
        assert_eq!(paths.len(), METHODS.len(), "undocumented or extra paths");
        for (path, expected) in METHODS {
            let item = paths.get(*path).unwrap_or_else(|| panic!("missing {path}"));
            let item = item
                .as_object()
                .unwrap_or_else(|| panic!("{path} is not an object"));
            assert!(!item.is_empty(), "{path} documents no methods");
            let mut actual: Vec<&str> = item.keys().map(String::as_str).collect();
            actual.sort_unstable();
            let mut expected: Vec<&str> = expected.to_vec();
            expected.sort_unstable();
            assert_eq!(actual, expected, "{path} methods");
            for (method, operation) in item {
                assert!(
                    operation["responses"]
                        .as_object()
                        .is_some_and(|responses| !responses.is_empty()),
                    "{path} {method} documents no responses"
                );
            }
        }
        // Generation endpoints also surface the proxy's client errors
        // (bad request, unknown model, oversized body, unreachable backend),
        // not just success, auth and busy.
        for path in [
            "/v1/chat/completions",
            "/v1/completions",
            "/v1/images/generations",
            "/v1/images/edits",
            "/v1/images/mask",
            "/v1/videos",
            "/v1/messages",
            "/v1/responses",
            "/v1/responses/compact",
        ] {
            let responses = &paths[path]["post"]["responses"];
            for status in ["400", "404", "413", "502", "503", "504"] {
                assert!(
                    responses.get(status).is_some(),
                    "{path} does not document {status}"
                );
            }
        }
        // Client operations document both API-key headers.
        for (path, item) in paths.iter().filter(|(path, _)| path.starts_with("/v1/")) {
            for (method, operation) in item.as_object().unwrap() {
                assert!(
                    operation["security"].is_array(),
                    "{path} {method} has no security"
                );
            }
        }
        // ApiKey documents the per-key slot limit, the overview the new fields.
        let api_key = &spec["components"]["schemas"]["ApiKey"]["properties"]["max_slots"];
        assert_eq!(api_key["type"], serde_json::json!(["integer", "null"]));
        for field in ["aggregate", "slot_prompts"] {
            assert!(
                spec["components"]["schemas"]["Overview"]["properties"]
                    .get(field)
                    .is_some(),
                "{field}"
            );
        }
    }

    #[tokio::test]
    async fn serves_the_spec_and_the_ui() {
        let server = TestServer::start(|_| {}).await;
        let spec = server.get("/openapi.json").await;
        assert_eq!(spec.status(), 200);
        assert_eq!(
            spec.headers()["content-type"],
            "application/json; charset=utf-8"
        );
        assert!(serde_json::from_str::<Value>(&spec.text().await.unwrap()).is_ok());

        let page = server.get("/docs/").await;
        assert_eq!(page.status(), 200);
        assert!(page.text().await.unwrap().contains("SwaggerUIBundle"));
        for asset in [
            "/docs/swagger-ui-bundle.js",
            "/docs/swagger-ui-standalone-preset.js",
            "/docs/swagger-ui.css",
        ] {
            assert_eq!(server.get(asset).await.status(), 200, "{asset}");
        }
    }
}
