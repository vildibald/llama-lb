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
    /// The reason in a form for programs, where they need to tell one from another.
    pub code: Option<&'static str>,
}

impl AdminError {
    pub fn new(status: StatusCode, message: impl Into<String>) -> Self {
        Self {
            status,
            message: message.into(),
            problems: Vec::new(),
            code: None,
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
                code: None,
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
        if let Some(code) = self.code {
            body["code"] = json!(code);
        }
        (self.status, Json(body)).into_response()
    }
}

#[cfg(test)]
mod tests {
    use axum::body::to_bytes;
    use serde_json::Value;

    use super::*;

    async fn body(error: AdminError) -> (StatusCode, Value) {
        let response = error.into_response();
        let status = response.status();
        let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        (status, serde_json::from_slice(&bytes).unwrap())
    }

    #[test]
    fn constructors_keep_the_status_and_message() {
        let error = AdminError::new(StatusCode::UNAUTHORIZED, "not logged in");
        assert_eq!(error.status, StatusCode::UNAUTHORIZED);
        assert_eq!(error.message, "not logged in");
        assert_eq!(error.problems, Vec::<String>::new());

        let error = AdminError::new(StatusCode::FORBIDDEN, String::from("no entry"));
        assert_eq!(error.status, StatusCode::FORBIDDEN);
        assert_eq!(error.message, "no entry");

        let error = AdminError::bad_request("the period has no complete minute");
        assert_eq!(error.status, StatusCode::BAD_REQUEST);
        assert_eq!(error.message, "the period has no complete minute");

        let error = AdminError::not_found("the user");
        assert_eq!(error.status, StatusCode::NOT_FOUND);
        assert_eq!(error.message, "the user does not exist");
    }

    #[test]
    fn anyhow_errors_do_not_leak_their_message() {
        let error = AdminError::from(anyhow::anyhow!("database exploded"));
        assert_eq!(error.status, StatusCode::INTERNAL_SERVER_ERROR);
        assert_eq!(error.message, "internal error, see the server log");
        assert_eq!(error.problems, Vec::<String>::new());
    }

    #[test]
    fn change_errors_map_to_their_status_and_message() {
        for (error, status, message) in [
            (
                ChangeError::BadRequest("slots must be positive".into()),
                StatusCode::BAD_REQUEST,
                "slots must be positive",
            ),
            (
                ChangeError::NotFound("backend a1".into()),
                StatusCode::NOT_FOUND,
                "backend a1 does not exist",
            ),
            (
                ChangeError::Exists("backend a1".into()),
                StatusCode::CONFLICT,
                "backend a1 already exists",
            ),
        ] {
            let error = AdminError::from(error);
            assert_eq!(error.status, status);
            assert_eq!(error.message, message);
            assert_eq!(error.problems, Vec::<String>::new());
        }
    }

    #[test]
    fn invalid_configs_keep_each_problem_separate() {
        let problems = vec![
            "backends.a1.slots: must be positive".to_owned(),
            "models.model-a: unknown model".to_owned(),
        ];
        let error = AdminError::from(ChangeError::Invalid(problems.clone()));
        assert_eq!(error.status, StatusCode::UNPROCESSABLE_ENTITY);
        assert_eq!(error.message, "the configuration would be invalid");
        assert_eq!(error.problems, problems);
    }

    #[test]
    fn other_change_errors_are_generic_internal_errors() {
        let error = AdminError::from(ChangeError::Other(anyhow::anyhow!("disk gone")));
        assert_eq!(error.status, StatusCode::INTERNAL_SERVER_ERROR);
        assert_eq!(error.message, "internal error, see the server log");
        assert_eq!(error.problems, Vec::<String>::new());
    }

    #[tokio::test]
    async fn responses_carry_the_error_and_problems_only_when_there_are_some() {
        assert_eq!(
            body(AdminError::new(StatusCode::UNAUTHORIZED, "not logged in")).await,
            (StatusCode::UNAUTHORIZED, json!({"error": "not logged in"}))
        );
        assert_eq!(
            body(AdminError::from(ChangeError::Invalid(vec![
                "backends.a1.slots: must be positive".into(),
            ])))
            .await,
            (
                StatusCode::UNPROCESSABLE_ENTITY,
                json!({
                    "error": "the configuration would be invalid",
                    "problems": ["backends.a1.slots: must be positive"],
                })
            )
        );
    }
}
