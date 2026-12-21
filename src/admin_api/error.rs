use axum::{
    Json,
    http::StatusCode,
    response::{IntoResponse, Response},
};
use serde_json::json;

use crate::live::ChangeError;

/// An error answer of the admin API: `{"error": message}`.
#[derive(Debug)]
pub struct AdminError {
    pub status: StatusCode,
    pub message: String,
    /// For an invalid config: each problem on its own, starting with the field.
    pub problems: Vec<String>,
}

impl AdminError {
    pub fn new(status: StatusCode, message: impl Into<String>) -> Self {
        Self {
            status,
            message: message.into(),
            problems: Vec::new(),
        }
    }

    pub fn bad_request(message: impl Into<String>) -> Self {
        Self::new(StatusCode::BAD_REQUEST, message)
    }

    pub fn not_found(what: &str) -> Self {
        Self::new(StatusCode::NOT_FOUND, format!("{what} does not exist"))
    }
}

impl From<anyhow::Error> for AdminError {
    fn from(error: anyhow::Error) -> Self {
        tracing::error!("admin request failed: {error:#}");
        Self::new(
            StatusCode::INTERNAL_SERVER_ERROR,
            "internal error, see the server log",
        )
    }
}

impl From<ChangeError> for AdminError {
    fn from(error: ChangeError) -> Self {
        match error {
            ChangeError::Invalid(problems) => Self {
                status: StatusCode::UNPROCESSABLE_ENTITY,
                message: "the configuration would be invalid".to_owned(),
                problems,
            },
            ChangeError::BadRequest(_) => Self::bad_request(error.to_string()),
            ChangeError::NotFound(_) => Self::new(StatusCode::NOT_FOUND, error.to_string()),
            ChangeError::Exists(_) => Self::new(StatusCode::CONFLICT, error.to_string()),
            ChangeError::Other(error) => error.into(),
        }
    }
}

impl IntoResponse for AdminError {
    fn into_response(self) -> Response {
        let mut body = json!({"error": self.message});
        if !self.problems.is_empty() {
            body["problems"] = json!(self.problems);
        }
        (self.status, Json(body)).into_response()
    }
}
