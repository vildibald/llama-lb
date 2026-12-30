//! Errors for API clients, in the format of the API they use.

use axum::{
    Json,
    http::{HeaderValue, StatusCode, header},
    response::{IntoResponse, Response},
};
use serde_json::json;

use crate::config::Api;

/// Why a request was not served.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ApiError {
    /// No, an unknown, a disabled, or an expired API key.
    Unauthorized,
    /// The model does not exist or the key may not use it. Which one is not told.
    ModelNotFound(String),
    BadRequest(String),
    BodyTooLarge,
    /// No free slot anywhere.
    Busy,
    /// No target could be reached.
    Unavailable(String),
    /// A stored response or conversation does not exist for this API key.
    ResponseNotFound,
    /// The video does not exist or belongs to another API key.
    VideoNotFound(String),
    /// The uploaded file does not exist or belongs to another API key.
    FileNotFound(String),
    /// Something else with a name that does not exist or belongs to another API key.
    Missing(String),
    /// The gateway does not offer this path of a backend, or the API key lacks the scope.
    Forbidden(String),
    /// The stored state cannot accept this operation.
    ResponseConflict(String),
    /// Saved prompt templates are no longer accepted by the Responses API.
    SavedPromptsDeprecated,
}

impl ApiError {
    /// Token counting and compaction exist in the Responses API only.
    pub fn no_responses_operation(model: &str) -> Self {
        Self::BadRequest(format!(
            "no backend of {model:?} has a Responses API of its own, which this endpoint needs"
        ))
    }

    pub const fn status(&self) -> StatusCode {
        match self {
            Self::Unauthorized => StatusCode::UNAUTHORIZED,
            Self::ModelNotFound(_)
            | Self::ResponseNotFound
            | Self::VideoNotFound(_)
            | Self::FileNotFound(_)
            | Self::Missing(_) => StatusCode::NOT_FOUND,
            Self::BadRequest(_) | Self::SavedPromptsDeprecated => StatusCode::BAD_REQUEST,
            Self::Forbidden(_) => StatusCode::FORBIDDEN,
            Self::BodyTooLarge => StatusCode::PAYLOAD_TOO_LARGE,
            Self::Busy => StatusCode::TOO_MANY_REQUESTS,
            Self::Unavailable(_) => StatusCode::BAD_GATEWAY,
            Self::ResponseConflict(_) => StatusCode::CONFLICT,
        }
    }

    pub fn message(&self) -> String {
        match self {
            Self::Unauthorized => "invalid API key".to_owned(),
            Self::ModelNotFound(model) => {
                format!("the model {model:?} does not exist or this API key may not use it")
            }
            Self::BadRequest(message)
            | Self::Forbidden(message)
            | Self::Unavailable(message)
            | Self::ResponseConflict(message) => message.clone(),
            Self::SavedPromptsDeprecated => {
                "saved prompts are deprecated; move the prompt into your application".to_owned()
            }
            Self::BodyTooLarge => "the request body is too large".to_owned(),
            Self::Busy => "all slots are in use, try again shortly".to_owned(),
            Self::VideoNotFound(id) => format!("there is no video {id:?}"),
            Self::FileNotFound(id) => format!("there is no file {id:?}"),
            Self::Missing(what) => format!("there is no {what}"),
            Self::ResponseNotFound => "the response or conversation was not found".to_owned(),
        }
    }

    pub fn response(&self, api: Api) -> Response {
        let message = self.message();
        let body = match api {
            Api::OpenAi | Api::Responses | Api::Embeddings | Api::Images | Api::Videos => {
                let (kind, code) = match self {
                    Self::Unauthorized => ("invalid_request_error", Some("invalid_api_key")),
                    Self::ModelNotFound(_) => ("invalid_request_error", Some("model_not_found")),
                    Self::BadRequest(_) | Self::Forbidden(_) | Self::BodyTooLarge => {
                        ("invalid_request_error", None)
                    }
                    Self::SavedPromptsDeprecated => {
                        ("invalid_request_error", Some("saved_prompts_deprecated"))
                    }
                    Self::Busy => ("rate_limit_error", Some("no_free_slot")),
                    Self::Unavailable(_) => ("server_error", None),
                    Self::ResponseNotFound
                    | Self::VideoNotFound(_)
                    | Self::FileNotFound(_)
                    | Self::Missing(_) => ("invalid_request_error", Some("resource_not_found")),
                    Self::ResponseConflict(_) => ("invalid_request_error", Some("conflict")),
                };
                let param = matches!(self, Self::SavedPromptsDeprecated).then_some("prompt");
                json!({"error": {"message": message, "type": kind, "param": param, "code": code}})
            }
            Api::ComfyUi => json!({
                "error": {"type": "gateway_error", "message": message, "details": "", "extra_info": {}},
                "node_errors": {},
            }),
            Api::Anthropic => {
                let kind = match self {
                    Self::Unauthorized => "authentication_error",
                    Self::ModelNotFound(_)
                    | Self::ResponseNotFound
                    | Self::VideoNotFound(_)
                    | Self::FileNotFound(_)
                    | Self::Missing(_) => "not_found_error",
                    Self::BadRequest(_)
                    | Self::ResponseConflict(_)
                    | Self::SavedPromptsDeprecated => "invalid_request_error",
                    Self::Forbidden(_) => "permission_error",
                    Self::BodyTooLarge => "request_too_large",
                    Self::Busy => "rate_limit_error",
                    Self::Unavailable(_) => "api_error",
                };
                json!({"type": "error", "error": {"type": kind, "message": message}})
            }
        };
        let mut response = (self.status(), Json(body)).into_response();
        if *self == Self::Busy {
            response
                .headers_mut()
                .insert(header::RETRY_AFTER, HeaderValue::from_static("1"));
        }
        response
    }
}

#[cfg(test)]
mod tests {
    use axum::body::to_bytes;
    use serde_json::Value;

    use super::*;

    async fn body(error: &ApiError, api: Api) -> Value {
        let response = error.response(api);
        assert_eq!(response.status(), error.status());
        let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        serde_json::from_slice(&bytes).unwrap()
    }

    #[tokio::test]
    async fn every_error_has_the_expected_formats() {
        for (error, status, openai, anthropic) in [
            (
                ApiError::Unauthorized,
                401,
                "invalid_request_error",
                "authentication_error",
            ),
            (
                ApiError::ModelNotFound("m".into()),
                404,
                "invalid_request_error",
                "not_found_error",
            ),
            (
                ApiError::BadRequest("m".into()),
                400,
                "invalid_request_error",
                "invalid_request_error",
            ),
            (
                ApiError::Forbidden("m".into()),
                403,
                "invalid_request_error",
                "permission_error",
            ),
            (
                ApiError::BodyTooLarge,
                413,
                "invalid_request_error",
                "request_too_large",
            ),
            (ApiError::Busy, 429, "rate_limit_error", "rate_limit_error"),
            (
                ApiError::Unavailable("m".into()),
                502,
                "server_error",
                "api_error",
            ),
            (
                ApiError::ResponseNotFound,
                404,
                "invalid_request_error",
                "not_found_error",
            ),
            (
                ApiError::ResponseConflict("m".into()),
                409,
                "invalid_request_error",
                "invalid_request_error",
            ),
            (
                ApiError::SavedPromptsDeprecated,
                400,
                "invalid_request_error",
                "invalid_request_error",
            ),
        ] {
            assert_eq!(error.status(), status);
            let body_openai = body(&error, Api::OpenAi).await;
            assert_eq!(body_openai["error"]["type"], openai);
            assert_eq!(body_openai["error"]["message"], error.message());
            let body_responses = body(&error, Api::Responses).await;
            assert_eq!(body_responses, body_openai);
            let body_anthropic = body(&error, Api::Anthropic).await;
            assert_eq!(body_anthropic["type"], "error");
            assert_eq!(body_anthropic["error"]["type"], anthropic);
        }
    }

    #[tokio::test]
    async fn saved_prompt_errors_identify_the_deprecated_field() {
        let body = body(&ApiError::SavedPromptsDeprecated, Api::Responses).await;
        assert_eq!(body["error"]["code"], "saved_prompts_deprecated");
        assert_eq!(body["error"]["param"], "prompt");
    }

    #[test]
    fn a_busy_answer_says_when_to_retry() {
        let response = ApiError::Busy.response(Api::OpenAi);
        assert_eq!(response.headers()["retry-after"], "1");
    }
}
