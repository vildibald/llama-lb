//! The `OpenAPI` document and its Swagger UI, both embedded into the binary.
//!
//! The document is hand-authored in `openapi/openapi.json`; client bodies follow the
//! upstream OpenAI and Anthropic specifications, linked from the operations.
//!
//! Some routes are left out on purpose: the web UI and the files of Swagger UI, other methods for
//! custom nodes of `ComfyUI`, and the copies below `server.public_base_path`. `info.description`
//! tells readers of the document so; keep it complete.

use std::sync::Arc;

use axum::{
    Router,
    extract::State,
    http::{StatusCode, header},
    response::{IntoResponse, Response},
    routing::get,
};

use crate::{
    api::{AdminPublic, Server, admin_public_routes},
    state::App,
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

// Some answers need no waiting, but the stubs are async.
#[allow(clippy::unused_async_trait_impl)]
impl AdminPublic for Server {
    type Context = ();

    async fn openapi_document(_: State<Arc<App>>, (): ()) -> Response {
        asset(SPEC, "application/json; charset=utf-8")
    }

    async fn swagger_ui(_: State<Arc<App>>, (): ()) -> Response {
        asset(PAGE, "text/html; charset=utf-8")
    }
}

pub fn routes() -> Router<Arc<App>> {
    admin_public_routes::<Server>()
        .route("/docs", get(|| async { redirect() }))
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
    use std::collections::BTreeSet;

    use serde::{Serialize, de::DeserializeOwned};
    use serde_json::Value;

    use super::*;
    use crate::{
        config::{OpenRouterAccount, testing::config},
        testing::TestServer,
    };

    const MCP_FILES_PATH: &str = "/mcp/files/{token}";

    /// One expected parameter: (name, location, required).
    type ParamExpectation<'a> = (&'a str, &'a str, bool);
    /// One expected operation parameter set: (method, path, parameters).
    type OperationParams<'a> = (&'a str, &'a str, &'a [ParamExpectation<'a>]);

    fn resolve_parameter<'a>(spec: &'a Value, entry: &'a Value) -> &'a Value {
        entry
            .get("$ref")
            .and_then(Value::as_str)
            .map_or(entry, |reference| {
                let name = reference
                    .strip_prefix("#/components/parameters/")
                    .expect("parameter $ref must point at components/parameters");
                &spec["components"]["parameters"][name]
            })
    }

    fn check_generation_errors(paths: &serde_json::Map<String, Value>) {
        // Generation endpoints also surface the proxy's client errors
        // (bad request, unknown model, oversized body, unreachable backend),
        // not just success, auth and busy. An upstream 502 or 503 is
        // intercepted by `send_request` and retried, and a timeout becomes
        // `ApiError::Unavailable`, so the gateway itself only ever emits 502;
        // a 504 reaches the client only forwarded verbatim from a backend,
        // with the backend's own body.
        for path in [
            "/v1/chat/completions",
            "/v1/completions",
            "/v1/embeddings",
            "/v1/images/generations",
            "/v1/images/edits",
            "/v1/images/mask",
            "/v1/videos",
            "/v1/messages",
            "/v1/messages/count_tokens",
            "/v1/responses",
            "/v1/responses/input_tokens",
            "/v1/responses/compact",
        ] {
            let responses = &paths[path]["post"]["responses"];
            for status in ["400", "404", "413", "502", "504"] {
                assert!(
                    responses.get(status).is_some(),
                    "{path} does not document {status}"
                );
            }
            assert!(
                responses.get("503").is_none(),
                "{path} documents 503, which the gateway never emits"
            );
            let forwarded = &responses["504"];
            let description = forwarded["description"].as_str().unwrap_or_default();
            // WanGP synthesizes gateway errors for generations, edits and
            // videos only; masks are rejected before any upstream call.
            let is_media = matches!(
                path,
                "/v1/images/generations" | "/v1/images/edits" | "/v1/videos"
            );
            assert!(
                description.starts_with("Forwarded from the backend")
                    && description.contains("WanGP") == is_media,
                "{path} 504 must be documented as forwarded from the backend, with the WanGP exception only on media endpoints"
            );
            assert!(
                forwarded.get("content").is_none(),
                "{path} 504 must not claim a gateway error body"
            );
            let bad_gateway = if path.starts_with("/v1/messages") {
                "ClientBadGatewayAnthropic"
            } else {
                "ClientBadGateway"
            };
            assert_eq!(
                responses["502"]["$ref"],
                format!("#/components/responses/{bad_gateway}"),
                "{path} 502 must use the gateway error component"
            );
        }
    }

    /// Every client route that needs a scope says what happens without it.
    fn check_scope_errors(paths: &serde_json::Map<String, Value>) {
        let scoped = |path: &str| {
            (path.starts_with("/v1/") && path != "/v1/models")
                || path.starts_with("/comfyui/")
                || path == "/mcp"
        };
        for (path, item) in paths.iter().filter(|(path, _)| scoped(path)) {
            for (method, operation) in item.as_object().unwrap() {
                assert!(
                    operation["responses"].get("403").is_some(),
                    "{path} {method} does not document 403"
                );
            }
        }
    }

    fn check_security(paths: &serde_json::Map<String, Value>) {
        // Every operation states its security exactly: both API-key forms
        // for client operations, both session forms for the admin API,
        // Basic for the usage API, `[]` for the public operations, and no
        // `security` key at all for the capability-token mcp/files routes.
        let public = [
            "/healthz",
            "/admin/api/login",
            "/admin/api/login-options",
            "/admin/api/oidc-login",
            "/admin/api/oidc-callback",
            "/admin/api/oidc-token",
            "/openapi.json",
            "/docs/",
        ];
        for (path, item) in paths {
            for (method, operation) in item.as_object().unwrap() {
                let expected: Value = if path == MCP_FILES_PATH {
                    assert!(
                        operation.get("security").is_none(),
                        "{path} {method} must not declare security; the token is the credential"
                    );
                    continue;
                } else if public.contains(&path.as_str()) {
                    serde_json::json!([])
                } else if path.starts_with("/install/") {
                    // No key returns the keyless bootstrap, a key the script.
                    serde_json::json!([{}, {"ApiKeyAuth": []}, {"ApiKeyHeader": []}])
                } else if path.starts_with("/v1/")
                    || path.starts_with("/comfyui/")
                    || path == "/mcp"
                {
                    serde_json::json!([{"ApiKeyAuth": []}, {"ApiKeyHeader": []}])
                } else if path.starts_with("/usage/") {
                    serde_json::json!([{"UsageBasic": []}])
                } else if path.starts_with("/admin/api/") {
                    serde_json::json!([{"AdminBearer": []}, {"AdminCookie": []}])
                } else {
                    panic!("unclassified path {path}");
                };
                assert_eq!(operation["security"], expected, "{path} {method} security");
            }
        }
        // The mcp/files token parameter is the credential: a required path
        // parameter documented as an encrypted, expiring link.
        for method in ["get", "put"] {
            let operation = &paths[MCP_FILES_PATH][method];
            let token = operation["parameters"]
                .as_array()
                .unwrap()
                .iter()
                .find(|parameter| parameter["name"] == "token")
                .unwrap_or_else(|| panic!("mcp/files {method} documents no token parameter"));
            assert_eq!(token["in"], "path");
            assert_eq!(token["required"], true);
            let description = token["description"].as_str().unwrap_or_default();
            assert!(
                description.contains("encrypted") && description.contains("expires"),
                "mcp/files {method} token parameter must document the expiring credential"
            );
        }
    }

    const PAGINATION_PARAMS: &[ParamExpectation<'static>] = &[
        ("after", "query", false),
        ("limit", "query", false),
        ("order", "query", false),
    ];
    const EXPECTED_PARAMS: &[OperationParams<'static>] = &[
        ("get", "/v1/videos", PAGINATION_PARAMS),
        ("get", "/v1/videos/{id}", &[("id", "path", true)]),
        ("delete", "/v1/videos/{id}", &[("id", "path", true)]),
        (
            "get",
            "/v1/videos/{id}/content",
            &[("id", "path", true), ("variant", "query", false)],
        ),
        ("get", "/v1/loras", &[("model", "query", true)]),
        ("get", "/v1/responses/{id}", &[("id", "path", true)]),
        ("delete", "/v1/responses/{id}", &[("id", "path", true)]),
        (
            "get",
            "/v1/responses/{id}/input_items",
            &[
                ("id", "path", true),
                ("after", "query", false),
                ("limit", "query", false),
                ("order", "query", false),
            ],
        ),
        ("post", "/v1/responses/{id}/cancel", &[("id", "path", true)]),
        (
            "get",
            "/v1/files",
            &[
                ("after", "query", false),
                ("limit", "query", false),
                ("order", "query", false),
                ("purpose", "query", false),
            ],
        ),
        ("get", "/v1/files/{id}", &[("id", "path", true)]),
        ("delete", "/v1/files/{id}", &[("id", "path", true)]),
        ("get", "/v1/files/{id}/content", &[("id", "path", true)]),
        ("get", "/v1/containers", PAGINATION_PARAMS),
        ("get", "/v1/containers/{id}", &[("id", "path", true)]),
        ("delete", "/v1/containers/{id}", &[("id", "path", true)]),
        (
            "get",
            "/v1/containers/{id}/files",
            &[
                ("id", "path", true),
                ("after", "query", false),
                ("limit", "query", false),
                ("order", "query", false),
            ],
        ),
        ("post", "/v1/containers/{id}/files", &[("id", "path", true)]),
        (
            "get",
            "/v1/containers/{id}/files/{file_id}",
            &[("id", "path", true), ("file_id", "path", true)],
        ),
        (
            "delete",
            "/v1/containers/{id}/files/{file_id}",
            &[("id", "path", true), ("file_id", "path", true)],
        ),
        (
            "get",
            "/v1/containers/{id}/files/{file_id}/content",
            &[("id", "path", true), ("file_id", "path", true)],
        ),
        ("get", "/v1/vector_stores", PAGINATION_PARAMS),
        ("get", "/v1/vector_stores/{id}", &[("id", "path", true)]),
        ("post", "/v1/vector_stores/{id}", &[("id", "path", true)]),
        ("delete", "/v1/vector_stores/{id}", &[("id", "path", true)]),
        (
            "post",
            "/v1/vector_stores/{id}/search",
            &[("id", "path", true)],
        ),
        (
            "get",
            "/v1/vector_stores/{id}/files",
            &[
                ("id", "path", true),
                ("after", "query", false),
                ("limit", "query", false),
                ("order", "query", false),
                ("filter", "query", false),
            ],
        ),
        (
            "post",
            "/v1/vector_stores/{id}/files",
            &[("id", "path", true)],
        ),
        (
            "get",
            "/v1/vector_stores/{id}/files/{file_id}",
            &[("id", "path", true), ("file_id", "path", true)],
        ),
        (
            "post",
            "/v1/vector_stores/{id}/files/{file_id}",
            &[("id", "path", true), ("file_id", "path", true)],
        ),
        (
            "delete",
            "/v1/vector_stores/{id}/files/{file_id}",
            &[("id", "path", true), ("file_id", "path", true)],
        ),
        (
            "get",
            "/v1/vector_stores/{id}/files/{file_id}/content",
            &[("id", "path", true), ("file_id", "path", true)],
        ),
        (
            "post",
            "/v1/vector_stores/{id}/file_batches",
            &[("id", "path", true)],
        ),
        (
            "get",
            "/v1/vector_stores/{id}/file_batches/{batch_id}",
            &[("id", "path", true), ("batch_id", "path", true)],
        ),
        (
            "post",
            "/v1/vector_stores/{id}/file_batches/{batch_id}/cancel",
            &[("id", "path", true), ("batch_id", "path", true)],
        ),
        (
            "get",
            "/v1/vector_stores/{id}/file_batches/{batch_id}/files",
            &[
                ("id", "path", true),
                ("batch_id", "path", true),
                ("after", "query", false),
                ("limit", "query", false),
                ("order", "query", false),
                ("filter", "query", false),
            ],
        ),
        ("get", "/v1/conversations", PAGINATION_PARAMS),
        ("get", "/v1/conversations/{id}", &[("id", "path", true)]),
        ("post", "/v1/conversations/{id}", &[("id", "path", true)]),
        ("delete", "/v1/conversations/{id}", &[("id", "path", true)]),
        (
            "get",
            "/v1/conversations/{id}/items",
            &[
                ("id", "path", true),
                ("after", "query", false),
                ("limit", "query", false),
                ("order", "query", false),
            ],
        ),
        (
            "post",
            "/v1/conversations/{id}/items",
            &[("id", "path", true)],
        ),
        (
            "get",
            "/v1/conversations/{id}/items/{item_id}",
            &[("id", "path", true), ("item_id", "path", true)],
        ),
        (
            "delete",
            "/v1/conversations/{id}/items/{item_id}",
            &[("id", "path", true), ("item_id", "path", true)],
        ),
    ];

    fn check_parameters(spec: &Value, paths: &serde_json::Map<String, Value>) {
        // Parameters, resolved through `$ref`s: every `{placeholder}` in a
        // path is a required path parameter, and the `/v1/*` operations
        // document exactly the parameters their handlers accept. The
        // expected sets below are (name, location, required); losing
        // `limit` or `after` on a list endpoint fails here.
        for (path, item) in paths {
            for (method, operation) in item.as_object().unwrap() {
                let parameters: Vec<&Value> = operation["parameters"]
                    .as_array()
                    .map(|entries| {
                        entries
                            .iter()
                            .map(|entry| resolve_parameter(spec, entry))
                            .collect()
                    })
                    .unwrap_or_default();
                // Path parameters come from the placeholders, for every route.
                let placeholders: Vec<&str> = path
                    .split('/')
                    .filter_map(|segment| {
                        segment
                            .strip_prefix('{')
                            .and_then(|rest| rest.strip_suffix('}'))
                    })
                    .collect();
                for placeholder in &placeholders {
                    assert!(
                        parameters.iter().any(|parameter| {
                            parameter["name"] == *placeholder
                                && parameter["in"] == "path"
                                && parameter["required"].as_bool().unwrap_or(false)
                        }),
                        "{path} {method} does not document required path parameter {placeholder}"
                    );
                }
                if !path.starts_with("/v1/") {
                    continue;
                }
                let expected: &[ParamExpectation<'_>] = EXPECTED_PARAMS
                    .iter()
                    .find(|(expected_method, expected_path, _)| {
                        *expected_method == method && *expected_path == path.as_str()
                    })
                    .map_or(&[], |entry| entry.2);
                let mut actual: Vec<(&str, &str, bool)> = parameters
                    .iter()
                    .map(|parameter| {
                        (
                            parameter["name"].as_str().unwrap_or_default(),
                            parameter["in"].as_str().unwrap_or_default(),
                            parameter["required"].as_bool().unwrap_or(false),
                        )
                    })
                    .collect();
                actual.sort_unstable();
                let mut wanted: Vec<(&str, &str, bool)> = expected.to_vec();
                wanted.sort_unstable();
                assert_eq!(actual, wanted, "{path} {method} parameters");
            }
        }
    }

    fn check_pagination_bounds(spec: &Value, paths: &serde_json::Map<String, Value>) {
        // The paginated lists share the same bounds, not just names.
        for (method, path) in [
            ("get", "/v1/videos"),
            ("get", "/v1/responses/{id}/input_items"),
            ("get", "/v1/conversations"),
            ("get", "/v1/conversations/{id}/items"),
        ] {
            let parameters = paths[path][method]["parameters"].as_array().unwrap();
            let by_name = |name: &str| {
                parameters
                    .iter()
                    .map(|entry| resolve_parameter(spec, entry))
                    .find(|parameter| parameter["name"] == name)
                    .unwrap_or_else(|| panic!("{path} {method} documents no {name}"))
            };
            let limit = &by_name("limit")["schema"];
            assert_eq!(limit["minimum"], 1, "{path} limit minimum");
            assert_eq!(limit["maximum"], 100, "{path} limit maximum");
            assert_eq!(limit["default"], 20, "{path} limit default");
            let order = &by_name("order")["schema"];
            assert_eq!(order["enum"], serde_json::json!(["asc", "desc"]));
            assert_eq!(order["default"], "desc", "{path} order default");
            let bad = &paths[path][method]["responses"]["400"];
            assert!(
                bad["content"]["text/plain"]["schema"]["type"] == "string"
                    && bad["content"]["application/json"]["schema"]["$ref"]
                        == "#/components/schemas/ClientErrorOpenAi",
                "{path} 400 must document both the plain-text extractor and JSON error bodies"
            );
        }
        assert_eq!(
            paths["/v1/conversations"]["get"]["responses"]["200"]["content"]["application/json"]["schema"]
                ["$ref"],
            "#/components/schemas/ConversationPage"
        );
        // The documented variants are video and thumbnail; the handler forwards any value upstream.
        let parameters = paths["/v1/videos/{id}/content"]["get"]["parameters"]
            .as_array()
            .unwrap();
        let variant = parameters
            .iter()
            .map(|entry| resolve_parameter(spec, entry))
            .find(|parameter| parameter["name"] == "variant")
            .expect("video content documents no variant");
        assert_eq!(
            variant["schema"]["enum"],
            serde_json::json!(["video", "thumbnail"])
        );
        assert_eq!(variant["schema"]["default"], "video");
    }

    fn check_family_schemas(spec: &Value, paths: &serde_json::Map<String, Value>) {
        // The named families no longer use the PassThrough stub: their
        // request and 200 JSON bodies name real schemas with required fields.
        for (path, request, response) in [
            (
                "/v1/chat/completions",
                "ChatCompletionRequest",
                "ChatCompletionResponse",
            ),
            ("/v1/completions", "CompletionRequest", "CompletionResponse"),
            ("/v1/embeddings", "EmbeddingRequest", "EmbeddingResponse"),
            (
                "/v1/images/generations",
                "ImageGenerationRequest",
                "ImageGenerationResponse",
            ),
            (
                "/v1/images/edits",
                "ImageEditRequest",
                "ImageGenerationResponse",
            ),
            (
                "/v1/images/mask",
                "ImageMaskRequest",
                "ImageGenerationResponse",
            ),
            ("/v1/videos", "VideoGenerationRequest", "VideoJob"),
            ("/v1/responses", "ResponsesRequest", "ResponsesResponse"),
            (
                "/v1/responses/compact",
                "ResponsesRequest",
                "CompactionResponse",
            ),
            (
                "/v1/responses/input_tokens",
                "InputTokensRequest",
                "InputTokensResponse",
            ),
        ] {
            let operation = &paths[path]["post"];
            assert_eq!(
                operation["requestBody"]["content"]["application/json"]["schema"]["$ref"],
                format!("#/components/schemas/{request}"),
                "{path} requestBody"
            );
            assert_eq!(
                operation["responses"]["200"]["content"]["application/json"]["schema"]["$ref"],
                format!("#/components/schemas/{response}"),
                "{path} 200"
            );
        }
        // Required fields are pinned exactly, not merely non-empty.
        for (schema, required) in [
            ("ChatCompletionRequest", &["model", "messages"][..]),
            ("CompletionRequest", &["model", "prompt"][..]),
            ("ImageGenerationRequest", &["model", "prompt"][..]),
            ("ImageEditRequest", &["model"][..]),
            ("ImageMaskRequest", &["model", "image"][..]),
            ("VideoGenerationRequest", &["model", "prompt"][..]),
            ("VideoJob", &["id", "model"][..]),
        ] {
            assert_eq!(
                spec["components"]["schemas"][schema]["required"],
                serde_json::json!(required),
                "{schema} required fields"
            );
        }
    }

    fn check_schema_details(spec: &Value) {
        // Continuations may omit `model` (inherited) and `input` (empty),
        // so both responses request schemas declare no required fields.
        for schema in ["ResponsesRequest", "InputTokensRequest"] {
            assert!(
                spec["components"]["schemas"][schema]
                    .get("required")
                    .is_none(),
                "{schema} must not require model or input"
            );
        }
        // A stored response starts as `pending`; a background one as `queued`.
        for status in ["pending", "queued"] {
            assert!(
                spec["components"]["schemas"]["ResponsesResponse"]["properties"]["status"]["enum"]
                    .as_array()
                    .unwrap()
                    .contains(&serde_json::json!(status)),
                "ResponsesResponse status must include {status}"
            );
        }
        // WanGP writes missing prompt/size/seconds as null.
        for field in ["prompt", "size", "seconds"] {
            assert!(
                spec["components"]["schemas"]["VideoJob"]["properties"][field]["type"]
                    .as_array()
                    .unwrap()
                    .contains(&serde_json::json!("null")),
                "VideoJob {field} must be nullable"
            );
        }
        // Assistant messages with tool_calls may omit content.
        assert_eq!(
            spec["components"]["schemas"]["ChatCompletionRequest"]["properties"]["messages"]["items"]
                ["required"],
            serde_json::json!(["role"])
        );
        // Stateful fields accept null, and `store` has no spec default: the
        // gateway makes initial requests stateless unless they opt in.
        let request = &spec["components"]["schemas"]["ResponsesRequest"];
        for field in ["stream", "store", "background", "previous_response_id"] {
            assert!(
                request["properties"][field]["type"]
                    .as_array()
                    .unwrap()
                    .contains(&serde_json::json!("null")),
                "ResponsesRequest {field} must be nullable"
            );
        }
        assert!(
            request["properties"]["store"].get("default").is_none(),
            "ResponsesRequest store must not document a default"
        );
        // The compaction body is normalized by the handler.
        let compaction = &spec["components"]["schemas"]["CompactionResponse"];
        assert_eq!(
            compaction["required"],
            serde_json::json!(["object", "output", "usage"])
        );
        assert_eq!(
            spec["components"]["schemas"]["InputTokensResponse"]["required"],
            serde_json::json!(["object", "input_tokens"])
        );
        assert_eq!(
            compaction["properties"]["usage"]["required"],
            serde_json::json!(["input_tokens", "output_tokens", "total_tokens"])
        );
        assert_eq!(
            compaction["properties"]["object"]["enum"],
            serde_json::json!(["response.compaction"])
        );
    }

    fn check_media_field_details(spec: &Value) {
        // Roles are not checked by the gateway, so the schema must not
        // enumerate them; edit streams and video frames are documented.
        let role = &spec["components"]["schemas"]["ChatCompletionRequest"]["properties"]["messages"]
            ["items"]["properties"]["role"];
        assert_eq!(role["type"], "string");
        assert!(role.get("enum").is_none(), "role must not be an enum");
        assert!(
            spec["components"]["schemas"]["ImageEditRequest"]["properties"]
                .get("stream")
                .is_some(),
            "ImageEditRequest must document stream"
        );
        assert!(
            spec["components"]["schemas"]["ImageEditForm"]["properties"]
                .get("stream")
                .is_some(),
            "ImageEditForm must document stream"
        );
        assert_eq!(
            spec["components"]["schemas"]["ImageMaskRequest"]["properties"]["stream"]["type"],
            "boolean"
        );
        assert_eq!(
            spec["components"]["schemas"]["ImageMaskForm"]["properties"]["stream"]["type"],
            "string"
        );
        // A continuation treats a null model like a missing one.
        for schema in ["ResponsesRequest", "InputTokensRequest"] {
            assert!(
                spec["components"]["schemas"][schema]["properties"]["model"]["type"]
                    .as_array()
                    .unwrap()
                    .contains(&serde_json::json!("null")),
                "{schema} model must be nullable"
            );
        }
        for field in ["first_frame", "last_frame"] {
            assert!(
                spec["components"]["schemas"]["VideoGenerationForm"]["properties"]
                    .get(field)
                    .is_some(),
                "VideoGenerationForm must document {field}"
            );
        }
        // Multipart form required sets: the gateway enforces only `model`;
        // `image` for masks and `prompt` for videos are backend expectations.
        for (schema, required) in [
            ("ImageEditForm", &["model"][..]),
            ("ImageMaskForm", &["model", "image"][..]),
            ("VideoGenerationForm", &["model", "prompt"][..]),
        ] {
            assert_eq!(
                spec["components"]["schemas"][schema]["required"],
                serde_json::json!(required),
                "{schema} required fields"
            );
        }
        // Video `seconds` accepts numbers and numeric strings.
        for schema in ["VideoGenerationRequest", "VideoGenerationForm"] {
            assert_eq!(
                spec["components"]["schemas"][schema]["properties"]["seconds"]["type"],
                serde_json::json!(["number", "string"]),
                "{schema} seconds type"
            );
        }
    }

    fn check_forwarded_video_errors(paths: &serde_json::Map<String, Value>) {
        // DELETE and content bypass `send_request` and pass the backend's
        // answer on verbatim, so forwarded 503/504 are possible here. A 502
        // is also generated by llama-lb when the backend cannot be reached,
        // the job cannot be looked up, or (for DELETE) the local record
        // cannot be removed, so no status claims a fixed error body.
        for (path, method) in [
            ("/v1/videos/{id}", "delete"),
            ("/v1/videos/{id}/content", "get"),
        ] {
            let forwarded = &paths[path][method]["responses"]["503"];
            assert!(
                forwarded["description"].as_str().is_some_and(
                    |description| description.starts_with("Forwarded from the backend")
                ),
                "{path} {method} 503 must be documented as forwarded"
            );
            assert!(
                !forwarded["description"]
                    .as_str()
                    .unwrap_or_default()
                    .contains("generated by llama-lb"),
                "{path} {method} 503 must be forwarded only"
            );
            assert!(
                forwarded.get("content").is_none(),
                "{path} {method} 503 must not claim a gateway error body"
            );
            let timeout = &paths[path][method]["responses"]["504"];
            assert!(
                timeout["description"].as_str().is_some_and(
                    |description| description.starts_with("Forwarded from the backend")
                ) && !timeout["description"]
                    .as_str()
                    .unwrap_or_default()
                    .contains("generated by llama-lb")
                    && timeout.get("content").is_none(),
                "{path} {method} 504 must be documented as forwarded only"
            );
            let server_error = &paths[path][method]["responses"]["500"];
            assert!(
                server_error["description"].as_str().is_some_and(
                    |description| description.starts_with("Forwarded from the backend")
                ) && !server_error["description"]
                    .as_str()
                    .unwrap_or_default()
                    .contains("generated by llama-lb")
                    && server_error.get("content").is_none(),
                "{path} {method} 500 must be documented as forwarded only"
            );
            let gateway = &paths[path][method]["responses"]["502"];
            let description = gateway["description"].as_str().unwrap_or_default();
            assert!(
                description.contains("Forwarded from the backend")
                    && description.contains("generated by llama-lb"),
                "{path} {method} 502 must be documented as forwarded or gateway-generated"
            );
            assert!(
                description.contains("database"),
                "{path} {method} 502 must mention the local database lookup"
            );
            assert!(
                description.contains("local record") == (method == "delete"),
                "{path} {method} 502 must mention the local record only for DELETE"
            );
            assert!(
                gateway.get("content").is_none(),
                "{path} {method} 502 must not claim a fixed error body"
            );
        }
    }

    fn check_refs_resolve(spec: &Value) {
        fn visit(value: &Value, spec: &Value) {
            match value {
                Value::Object(entries) => {
                    for (key, entry) in entries {
                        if key == "$ref" {
                            let reference = entry.as_str().unwrap();
                            assert!(
                                reference.starts_with("#/"),
                                "only local $refs are expected: {reference}"
                            );
                            let mut current: Option<&Value> = Some(spec);
                            for segment in reference[2..].split('/') {
                                let segment = segment.replace("~1", "/").replace("~0", "~");
                                current = current.and_then(|target| target.get(&segment));
                            }
                            assert!(
                                current.is_some_and(|target| !target.is_null()),
                                "dangling $ref {reference}"
                            );
                        }
                        visit(entry, spec);
                    }
                }
                Value::Array(entries) => entries.iter().for_each(|entry| visit(entry, spec)),
                _ => {}
            }
        }
        visit(spec, spec);
    }

    fn check_family_bodies(paths: &serde_json::Map<String, Value>) {
        // Multipart forms, SSE streams, and the non-POST 200s of the same
        // families use their own schemas, not the JSON request/response pair
        // and not a deletion stub documented as a full response.
        for (path, method, content_type, schema) in [
            (
                "/v1/images/edits",
                "post",
                "multipart/form-data",
                "ImageEditForm",
            ),
            (
                "/v1/images/mask",
                "post",
                "multipart/form-data",
                "ImageMaskForm",
            ),
            (
                "/v1/videos",
                "post",
                "multipart/form-data",
                "VideoGenerationForm",
            ),
            (
                "/v1/images/generations",
                "post",
                "text/event-stream",
                "ImageGenerationEvent",
            ),
            (
                "/v1/images/edits",
                "post",
                "text/event-stream",
                "ImageGenerationEvent",
            ),
            (
                "/v1/images/mask",
                "post",
                "text/event-stream",
                "ImageGenerationEvent",
            ),
            (
                "/v1/chat/completions",
                "post",
                "text/event-stream",
                "ChatCompletionChunk",
            ),
            (
                "/v1/responses",
                "post",
                "text/event-stream",
                "ResponseStreamEvent",
            ),
            ("/v1/videos", "get", "application/json", "VideoPage"),
            ("/v1/videos/{id}", "get", "application/json", "VideoJob"),
            (
                "/v1/videos/{id}",
                "delete",
                "application/json",
                "VideoDeleted",
            ),
            (
                "/v1/responses/{id}",
                "get",
                "application/json",
                "ResponsesResponse",
            ),
            (
                "/v1/responses/{id}",
                "delete",
                "application/json",
                "ResponseDeleted",
            ),
            (
                "/v1/responses/{id}/cancel",
                "post",
                "application/json",
                "ResponsesResponse",
            ),
            (
                "/v1/responses/{id}/input_items",
                "get",
                "application/json",
                "ItemPage",
            ),
            (
                "/v1/conversations/{id}/items",
                "get",
                "application/json",
                "ItemPage",
            ),
        ] {
            let operation = &paths[path][method];
            let body = if content_type == "multipart/form-data" {
                &operation["requestBody"]["content"][content_type]
            } else {
                &operation["responses"]["200"]["content"][content_type]
            };
            assert_eq!(
                body["schema"]["$ref"],
                format!("#/components/schemas/{schema}"),
                "{path} {method} {content_type}"
            );
        }
    }

    fn check_mcp_files_errors(paths: &serde_json::Map<String, Value>) {
        // Video links use job_of + download, like the content route: 502
        // can be forwarded or gateway-generated, and 400/503/504 are
        // forwarded unchanged.
        let responses = &paths[MCP_FILES_PATH]["get"]["responses"];
        let gateway = &responses["502"];
        let description = gateway["description"].as_str().unwrap_or_default();
        assert!(
            description.contains("Forwarded from the backend")
                && description.contains("generated by llama-lb")
                && gateway.get("content").is_none(),
            "mcp/files 502 must be documented as forwarded or gateway-generated"
        );
        for status in ["400", "500", "503", "504"] {
            let forwarded = &responses[status];
            assert!(
                forwarded["description"].as_str().is_some_and(
                    |description| description.starts_with("Forwarded from the backend")
                ) && forwarded.get("content").is_none(),
                "mcp/files {status} must be documented as forwarded only"
            );
        }
    }

    fn check_family_streams_and_files(paths: &serde_json::Map<String, Value>) {
        // The legacy completions stream and the binary video file are
        // pinned too: the stream reuses the JSON response shape, and the
        // file is a binary string, not an object.
        assert_eq!(
            paths["/v1/completions"]["post"]["responses"]["200"]["content"]["text/event-stream"]["schema"]
                ["$ref"],
            "#/components/schemas/CompletionResponse"
        );
        let content = &paths["/v1/videos/{id}/content"]["get"]["responses"]["200"]["content"];
        // `list_loras` goes through `send_request`, so a backend 504 is
        // forwarded there too.
        let loras_timeout = &paths["/v1/loras"]["get"]["responses"]["504"];
        assert!(
            loras_timeout["description"]
                .as_str()
                .is_some_and(|description| description.starts_with("Forwarded from the backend"))
                && loras_timeout.get("content").is_none(),
            "loras 504 must be documented as forwarded only"
        );
        // Thumbnails come back as any image type; the video itself is mp4.
        for media in ["video/mp4", "image/*"] {
            let file = &content[media]["schema"];
            assert_eq!(file["type"], "string", "{media}");
            assert_eq!(file["format"], "binary", "{media}");
        }
    }

    /// Operations that need the database.
    const WITH_STORAGE: &[(&str, &str)] = &[
        ("/v1/responses/{id}", "get"),
        ("/v1/responses/{id}", "delete"),
        ("/v1/responses/{id}/cancel", "post"),
        ("/v1/conversations", "post"),
        ("/v1/conversations", "get"),
        ("/v1/conversations/{id}", "get"),
        ("/v1/conversations/{id}", "post"),
        ("/v1/conversations/{id}", "delete"),
        ("/v1/conversations/{id}/items", "get"),
        ("/v1/conversations/{id}/items", "post"),
        ("/v1/conversations/{id}/items/{item_id}", "get"),
        ("/v1/conversations/{id}/items/{item_id}", "delete"),
        ("/v1/files", "get"),
        ("/v1/files", "post"),
        ("/v1/files/{id}", "get"),
        ("/v1/files/{id}", "delete"),
        ("/v1/files/{id}/content", "get"),
        ("/v1/containers", "get"),
        ("/v1/containers", "post"),
        ("/v1/containers/{id}", "get"),
        ("/v1/containers/{id}", "delete"),
        ("/v1/containers/{id}/files", "get"),
        ("/v1/containers/{id}/files", "post"),
        ("/v1/containers/{id}/files/{file_id}", "get"),
        ("/v1/containers/{id}/files/{file_id}", "delete"),
        ("/v1/containers/{id}/files/{file_id}/content", "get"),
        ("/v1/vector_stores", "get"),
        ("/v1/vector_stores", "post"),
        ("/v1/vector_stores/{id}", "get"),
        ("/v1/vector_stores/{id}", "post"),
        ("/v1/vector_stores/{id}", "delete"),
        ("/v1/vector_stores/{id}/search", "post"),
        ("/v1/vector_stores/{id}/files", "get"),
        ("/v1/vector_stores/{id}/files", "post"),
        ("/v1/vector_stores/{id}/files/{file_id}", "get"),
        ("/v1/vector_stores/{id}/files/{file_id}", "post"),
        ("/v1/vector_stores/{id}/files/{file_id}", "delete"),
        ("/v1/vector_stores/{id}/files/{file_id}/content", "get"),
        ("/v1/vector_stores/{id}/file_batches", "post"),
        ("/v1/vector_stores/{id}/file_batches/{batch_id}", "get"),
        (
            "/v1/vector_stores/{id}/file_batches/{batch_id}/cancel",
            "post",
        ),
        (
            "/v1/vector_stores/{id}/file_batches/{batch_id}/files",
            "get",
        ),
    ];

    fn check_management_errors(paths: &serde_json::Map<String, Value>) {
        // Every stored-state operation maps a database error through
        // `internal()` to 502; the body-taking ones also return 400 and
        // 413 from `read_body` and validation.
        for &(path, method) in WITH_STORAGE {
            assert_eq!(
                paths[path][method]["responses"]["502"]["$ref"],
                "#/components/responses/ClientBadGateway",
                "{path} {method} must document 502 for database failures"
            );
        }
        for (path, method) in [
            ("/v1/conversations", "post"),
            ("/v1/conversations/{id}", "post"),
            ("/v1/conversations/{id}/items", "post"),
            ("/v1/files", "post"),
            ("/v1/containers", "post"),
            ("/v1/containers/{id}/files", "post"),
            ("/v1/vector_stores", "post"),
            ("/v1/vector_stores/{id}", "post"),
            ("/v1/vector_stores/{id}/search", "post"),
            ("/v1/vector_stores/{id}/files", "post"),
            ("/v1/vector_stores/{id}/files/{file_id}", "post"),
            ("/v1/vector_stores/{id}/file_batches", "post"),
        ] {
            assert_eq!(
                paths[path][method]["responses"]["400"]["$ref"],
                "#/components/responses/ClientBadRequest",
                "{path} {method} must document 400"
            );
            assert_eq!(
                paths[path][method]["responses"]["413"]["$ref"],
                "#/components/responses/ClientPayloadTooLarge",
                "{path} {method} must document 413"
            );
        }
        // Failed WanGP jobs and unfetchable stills pictures are
        // gateway-generated 500s on the image and video endpoints
        // (a forwarded backend 500 is also possible on each).
        for path in [
            "/v1/images/generations",
            "/v1/images/edits",
            "/v1/images/mask",
            "/v1/videos",
        ] {
            assert_eq!(
                paths[path]["post"]["responses"]["500"]["$ref"],
                "#/components/responses/ClientInternalError",
                "{path} must document the gateway-generated 500"
            );
        }
        // The content 400 comes from the backend, not the gateway.
        let bad = &paths["/v1/videos/{id}/content"]["get"]["responses"]["400"];
        assert!(
            bad["description"]
                .as_str()
                .is_some_and(|description| description.starts_with("Forwarded from the backend"))
                && bad.get("content").is_none(),
            "video content 400 must be documented as forwarded"
        );
    }

    /// Path and schema of the entities that admins write, and the field with their id.
    const WRITTEN: [(&str, &str, &str); 5] = [
        ("backends", "Backend", "id"),
        ("models", "Model", "name"),
        ("openrouter", "OpenRouterAccount", "id"),
        ("mcp-servers", "McpServer", "id"),
        ("keys", "ApiKey", "id"),
    ];

    /// Every admin body that changes the configuration names the fields it takes.
    fn check_write_schemas(spec: &Value, paths: &serde_json::Map<String, Value>) {
        let schemas = &spec["components"]["schemas"];
        let check_body = |path: &str, method: &str, schema: &str| {
            assert_eq!(
                paths[path][method]["requestBody"]["content"]["application/json"]["schema"]["$ref"],
                format!("#/components/schemas/{schema}"),
                "{path} {method}"
            );
        };
        let check_closed = |schema: &Value, name: &str| {
            assert_eq!(schema["additionalProperties"], false, "{name}");
        };
        for (path, entity, id_field) in WRITTEN {
            let (create, update) = (format!("{entity}Create"), format!("{entity}Update"));
            check_body(&format!("/admin/api/{path}"), "post", &create);
            check_body(&format!("/admin/api/{path}/{{id}}"), "patch", &update);
            check_closed(&schemas[&create], &create);
            check_closed(&schemas[&update], &update);
            assert!(schemas[&update].get("required").is_none(), "{update}");
            let fields = schemas[&update]["properties"].as_object().unwrap();
            assert!(!fields.contains_key(id_field), "{update}");
        }
        check_body("/admin/api/my/keys", "post", "OwnApiKey");
        check_body("/admin/api/my/keys/{id}", "patch", "OwnApiKey");

        check_body("/admin/api/settings", "patch", "SettingsUpdate");
        let settings = &schemas["SettingsUpdate"];
        check_closed(settings, "SettingsUpdate");
        for (name, section) in settings["properties"].as_object().unwrap() {
            check_closed(section, name);
        }
        assert!(schemas.get("Patch").is_none(), "Patch allows any field");
    }

    /// Compares a schema with the type that its values end up in: the names of the fields, which
    /// of them may be null and, for a new entity, which of them it needs.
    fn check_fields<T: Serialize + DeserializeOwned>(
        name: &str,
        schema: &Value,
        example: &T,
        left_out: &[&str],
        is_valid: impl Fn(&T) -> bool,
    ) {
        let Value::Object(example) = serde_json::json!(example) else {
            panic!("{name} is not an object");
        };
        let accepts = |fields: serde_json::Map<String, Value>| {
            serde_json::from_value(fields.into()).is_ok_and(|value| is_valid(&value))
        };
        assert!(accepts(example.clone()), "{name}");
        let fields = schema["properties"].as_object().unwrap();
        let documented: BTreeSet<&str> = fields.keys().map(String::as_str).collect();
        let known: BTreeSet<&str> = example
            .keys()
            .map(String::as_str)
            .filter(|field| !left_out.contains(field))
            .collect();
        assert_eq!(documented, known, "{name}");
        for (field, schema) in fields {
            let mut with_null = example.clone();
            with_null.insert(field.clone(), Value::Null);
            let nullable = schema["type"]
                .as_array()
                .is_some_and(|types| types.contains(&"null".into()));
            assert_eq!(nullable, accepts(with_null), "{name}.{field} may be null");
        }
        if let Some(required) = schema["required"].as_array() {
            for field in fields.keys() {
                let mut without = example.clone();
                without.shift_remove(field);
                let is_required = required.contains(&field.as_str().into());
                assert_eq!(is_required, !accepts(without), "{name}.{field} is required");
            }
        }
    }

    #[test]
    fn schemas_of_mcp_servers_match_the_config() {
        let spec: Value = serde_json::from_str(SPEC).unwrap();
        let schemas = &spec["components"]["schemas"];
        let server = &config().mcp_servers[0];
        let schema = &schemas["McpServerCreate"];
        check_fields("McpServerCreate", schema, server, &[], |_| true);
        let schema = &schemas["McpServerUpdate"];
        check_fields("McpServerUpdate", schema, server, &["id"], |_| true);
    }

    #[test]
    fn write_schemas_match_the_config() {
        let spec: Value = serde_json::from_str(SPEC).unwrap();
        let mut schemas = spec["components"]["schemas"].clone();
        let config = config();

        let backend = &config.backends[0];
        check_fields(
            "BackendCreate",
            &schemas["BackendCreate"],
            backend,
            &[],
            |_| true,
        );
        check_fields(
            "BackendUpdate",
            &schemas["BackendUpdate"],
            backend,
            &["id"],
            |_| true,
        );

        let model = &config.models[0];
        check_fields("ModelCreate", &schemas["ModelCreate"], model, &[], |_| true);
        check_fields(
            "ModelUpdate",
            &schemas["ModelUpdate"],
            model,
            &["name"],
            |_| true,
        );

        // The validation of the config refuses accounts without a key.
        let account = &config.openrouter.accounts[0];
        let has_key = |account: &OpenRouterAccount| account.api_key.is_some();
        let schema = &schemas["OpenRouterAccountCreate"];
        check_fields("OpenRouterAccountCreate", schema, account, &[], has_key);
        let schema = &schemas["OpenRouterAccountUpdate"];
        check_fields("OpenRouterAccountUpdate", schema, account, &["id"], has_key);

        for name in ["ApiKeyCreate", "ApiKeyUpdate"] {
            let schema = &mut schemas[name];
            // Stored apart from the other fields of the key.
            let user = schema["properties"]
                .as_object_mut()
                .unwrap()
                .shift_remove("user");
            assert_eq!(user.unwrap()["type"], serde_json::json!(["string", "null"]));
            // Keys in the YAML file need no name, but new ones get their id from it.
            let required = schema.as_object_mut().unwrap().shift_remove("required");
            let expected = (name == "ApiKeyCreate").then(|| serde_json::json!(["name"]));
            assert_eq!(required, expected, "{name}");
            check_fields(
                name,
                schema,
                &config.api_keys[0],
                &["id", "key_sha256"],
                |_| true,
            );
        }

        let sections = &schemas["SettingsUpdate"]["properties"];
        let names: Vec<&String> = sections.as_object().unwrap().keys().collect();
        assert_eq!(
            names,
            [
                "routing",
                "health",
                "retention",
                "clients",
                "web_search",
                "files",
                "file_search",
                "code_interpreter",
                "openrouter"
            ]
        );
        check_fields(
            "routing",
            &sections["routing"],
            &config.routing,
            &[],
            |_| true,
        );
        check_fields("health", &sections["health"], &config.health, &[], |_| true);
        let schema = &sections["retention"];
        check_fields("retention", schema, &config.retention, &[], |_| true);
        check_fields(
            "clients",
            &sections["clients"],
            &config.clients,
            &[],
            |_| true,
        );
        let schema = &sections["web_search"];
        check_fields("web_search", schema, &config.web_search, &[], |_| true);
        check_fields("files", &sections["files"], &config.files, &[], |_| true);
        let schema = &sections["file_search"];
        check_fields("file_search", schema, &config.file_search, &[], |_| true);
        let schema = &sections["code_interpreter"];
        let section = &config.code_interpreter;
        check_fields("code_interpreter", schema, section, &[], |_| true);
        let schema = &sections["openrouter"];
        check_fields(
            "openrouter",
            schema,
            &config.openrouter,
            &["accounts"],
            |_| true,
        );
    }

    #[test]
    fn the_spec_documents_every_route() {
        let spec: Value = serde_json::from_str(SPEC).unwrap();
        assert_eq!(spec["openapi"], "3.1.0");
        assert_eq!(
            spec["info"]["version"],
            env!("CARGO_PKG_VERSION"),
            "info.version must track the crate version"
        );
        let paths = spec["paths"].as_object().unwrap();
        for (path, item) in paths {
            let item = item
                .as_object()
                .unwrap_or_else(|| panic!("{path} is not an object"));
            assert!(!item.is_empty(), "{path} documents no methods");
            for (method, operation) in item {
                assert!(
                    operation["responses"]
                        .as_object()
                        .is_some_and(|responses| !responses.is_empty()),
                    "{path} {method} documents no responses"
                );
            }
        }
        // No root security: public operations declare `security: []`
        // themselves, and the mcp/files token operations declare none at all.
        assert!(
            spec.get("security").is_none(),
            "the spec must not carry a root security entry"
        );
        check_generation_errors(paths);
        check_security(paths);
        check_parameters(&spec, paths);
        check_pagination_bounds(&spec, paths);
        check_family_schemas(&spec, paths);
        check_schema_details(&spec);
        check_media_field_details(&spec);
        check_family_bodies(paths);
        check_family_streams_and_files(paths);
        check_management_errors(paths);
        check_mcp_files_errors(paths);
        check_forwarded_video_errors(paths);
        check_refs_resolve(&spec);
        check_write_schemas(&spec, paths);
        // ApiKey documents the per-key slot limit, the overview the new fields.
        let api_key = &spec["components"]["schemas"]["ApiKey"]["properties"]["max_slots"];
        assert_eq!(api_key["type"], serde_json::json!(["integer", "null"]));
        for schema in ["ApiKey", "OwnApiKey"] {
            let fields = &spec["components"]["schemas"][schema]["properties"];
            assert_eq!(
                fields["expires_at"]["type"],
                serde_json::json!(["integer", "null"])
            );
            assert_eq!(
                fields["scopes"]["items"]["$ref"],
                "#/components/schemas/Scope"
            );
        }
        check_scope_errors(paths);
        // Model's setup-script fields are serialized as null when unset, so
        // they must stay nullable in the spec, efforts with the full enum.
        let model = &spec["components"]["schemas"]["Model"]["properties"];
        for field in ["context_window", "max_output_tokens"] {
            assert_eq!(
                model[field]["type"],
                serde_json::json!(["integer", "null"]),
                "{field}"
            );
        }
        assert_eq!(
            model["default_reasoning_effort"]["type"],
            serde_json::json!(["string", "null"])
        );
        assert_eq!(
            model["default_reasoning_effort"]["enum"],
            serde_json::json!([
                "none", "minimal", "low", "medium", "high", "xhigh", "max", null
            ])
        );
        assert_eq!(
            model["reasoning_efforts"]["items"]["enum"],
            serde_json::json!(["none", "minimal", "low", "medium", "high", "xhigh", "max"])
        );
        for field in ["aggregate", "slot_prompts"] {
            assert!(
                spec["components"]["schemas"]["Overview"]["properties"]
                    .get(field)
                    .is_some(),
                "{field}"
            );
        }
    }

    /// Every documented operation is served, and only the public ones without a login or key.
    #[tokio::test]
    async fn serves_every_operation_and_guards_it() {
        let server = TestServer::start(|_| {}).await;
        let spec: Value = serde_json::from_str(SPEC).unwrap();
        for (path, item) in spec["paths"].as_object().unwrap() {
            let url = path
                .split('/')
                .map(|part| if part.starts_with('{') { "1" } else { part })
                .collect::<Vec<_>>()
                .join("/");
            for (method, operation) in item.as_object().unwrap() {
                let method: reqwest::Method = method.to_uppercase().parse().unwrap();
                let request = server.http.request(method.clone(), server.url(&url));
                let status = request.send().await.unwrap().status().as_u16();
                assert_ne!(status, 405, "{method} {path}");
                let security = &operation["security"];
                let is_guarded = security
                    .as_array()
                    .is_some_and(|ways| !ways.is_empty() && !ways.contains(&serde_json::json!({})));
                if is_guarded && path.starts_with("/admin/api/") || path.starts_with("/usage/") {
                    assert_eq!(status, 401, "{method} {path}");
                }
            }
        }
        // Not documented: other methods, for custom nodes.
        let custom = server.http.delete(server.url("/comfyui/1/api/x"));
        assert_eq!(custom.send().await.unwrap().status(), 401);
        // Not taken for a path of the catch-all, which would ask for a key first.
        assert_eq!(server.get("/comfyui/1/api/ws").await.status(), 400);
    }

    #[test]
    fn the_spec_tells_what_it_leaves_out() {
        let spec: Value = serde_json::from_str(SPEC).unwrap();
        let description = spec["info"]["description"].as_str().unwrap();
        for part in [
            "left out of this document on purpose",
            "web UI",
            "Swagger UI",
            "`comfyui.allowed_paths`",
            "`server.public_base_path`: they",
        ] {
            assert!(description.contains(part), "{part}");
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
