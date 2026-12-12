//! The error shape of the API: an HTTP status and a JSON body `{"detail": ...}` (`backend/app/errors.py`).

use axum::Json;
use axum::http::{HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use serde_json::{Map, Value, json};

#[derive(Debug)]
pub struct ApiError {
    status: StatusCode,
    body: Value,
    retry_after_s: Option<u32>,
}

impl ApiError {
    pub fn new(status: StatusCode, detail: impl Into<String>) -> Self {
        Self { status, body: json!({ "detail": detail.into() }), retry_after_s: None }
    }

    pub fn not_found() -> Self {
        Self::new(StatusCode::NOT_FOUND, "Not Found")
    }

    pub fn method_not_allowed() -> Self {
        Self::new(StatusCode::METHOD_NOT_ALLOWED, "Method Not Allowed")
    }

    pub fn forbidden(detail: impl Into<String>) -> Self {
        Self::new(StatusCode::FORBIDDEN, detail)
    }

    /// Unexpected failures: the cause goes to the log, never to the client.
    pub fn internal() -> Self {
        Self::new(StatusCode::INTERNAL_SERVER_ERROR, "Internal server error")
    }

    /// Invalid input: `detail` is the list of what is wrong, like FastAPI answers (see `validation`).
    pub fn validation(detail: Vec<Value>) -> Self {
        Self { status: StatusCode::UNPROCESSABLE_ENTITY, body: json!({ "detail": detail }), retry_after_s: None }
    }

    /// An upstream system failed: the body is the readable description of what (see the connection test).
    pub fn bad_gateway(body: Value) -> Self {
        Self { status: StatusCode::BAD_GATEWAY, body, retry_after_s: None }
    }

    /// The database is busy: try again shortly.
    pub fn busy(detail: impl Into<String>) -> Self {
        Self { retry_after_s: Some(5), ..Self::new(StatusCode::SERVICE_UNAVAILABLE, detail) }
    }

    /// A conflict with extra fields next to `detail` (for example the id of the running fetch job).
    pub fn conflict(detail: impl Into<String>, extra: Map<String, Value>) -> Self {
        let mut error = Self::new(StatusCode::CONFLICT, detail);
        if let Value::Object(body) = &mut error.body {
            body.extend(extra);
        }
        error
    }

    pub fn status(&self) -> StatusCode {
        self.status
    }
}

impl From<crate::db::DbError> for ApiError {
    /// A busy database is the caller's to retry; anything else is a bug or a failure to log, not to show.
    fn from(error: crate::db::DbError) -> Self {
        match error {
            crate::db::DbError::Busy(detail) => Self::busy(detail),
            other => {
                tracing::error!(target: "cpi", "database error: {other}");
                Self::internal()
            }
        }
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        let mut response = (self.status, Json(self.body)).into_response();
        if let Some(seconds) = self.retry_after_s {
            response.headers_mut().insert(header::RETRY_AFTER, HeaderValue::from(seconds));
        }
        response
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use http_body_util::BodyExt;

    async fn parts(error: ApiError) -> (StatusCode, Option<String>, Value) {
        let response = error.into_response();
        let status = response.status();
        let retry = response.headers().get(header::RETRY_AFTER).map(|v| v.to_str().unwrap().to_owned());
        let content_type = response.headers().get(header::CONTENT_TYPE).unwrap().to_str().unwrap().to_owned();
        assert_eq!(content_type, "application/json");
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        (status, retry, serde_json::from_slice(&bytes).unwrap())
    }

    #[tokio::test]
    async fn an_error_is_a_status_and_a_detail() {
        let (status, retry, body) = parts(ApiError::not_found()).await;
        assert_eq!((status, retry, body), (StatusCode::NOT_FOUND, None, json!({"detail": "Not Found"})));
        let (status, _, body) = parts(ApiError::method_not_allowed()).await;
        assert_eq!((status, body), (StatusCode::METHOD_NOT_ALLOWED, json!({"detail": "Method Not Allowed"})));
        let (status, _, body) = parts(ApiError::forbidden("nope")).await;
        assert_eq!((status, body), (StatusCode::FORBIDDEN, json!({"detail": "nope"})));
    }

    #[tokio::test]
    async fn invalid_input_lists_what_is_wrong() {
        let (status, _, body) = parts(ApiError::validation(vec![json!({"loc": ["body", "id"], "msg": "bad"})])).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
        assert_eq!(body, json!({"detail": [{"loc": ["body", "id"], "msg": "bad"}]}));
    }

    #[tokio::test]
    async fn database_errors_become_503_or_a_plain_500() {
        let busy = ApiError::from(crate::db::DbError::Busy("database busy: x".into()));
        assert_eq!(
            parts(busy).await,
            (StatusCode::SERVICE_UNAVAILABLE, Some("5".into()), json!({"detail": "database busy: x"}))
        );
        for error in [crate::db::DbError::Closed, crate::db::DbError::Duckdb(duckdb::Error::QueryReturnedNoRows)] {
            let (status, retry, body) = parts(ApiError::from(error)).await;
            assert_eq!(
                (status, retry, body),
                (StatusCode::INTERNAL_SERVER_ERROR, None, json!({"detail": "Internal server error"}))
            );
        }
    }

    #[tokio::test]
    async fn unexpected_errors_reveal_nothing() {
        let (status, _, body) = parts(ApiError::internal()).await;
        assert_eq!((status, body), (StatusCode::INTERNAL_SERVER_ERROR, json!({"detail": "Internal server error"})));
    }

    #[tokio::test]
    async fn a_busy_database_asks_to_retry_in_five_seconds() {
        let (status, retry, body) = parts(ApiError::busy("The database is busy.")).await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(retry.as_deref(), Some("5"));
        assert_eq!(body, json!({"detail": "The database is busy."}));
    }

    #[tokio::test]
    async fn a_bad_gateway_carries_the_body_it_is_given() {
        let (status, retry, body) = parts(ApiError::bad_gateway(json!({"detail": "x", "kind": "tls"}))).await;
        assert_eq!((status, retry, body), (StatusCode::BAD_GATEWAY, None, json!({"detail": "x", "kind": "tls"})));
    }

    #[tokio::test]
    async fn a_conflict_can_carry_extra_fields() {
        let mut extra = Map::new();
        extra.insert("job_id".into(), json!("abc"));
        let error = ApiError::conflict("A fetch is already running.", extra);
        assert_eq!(error.status(), StatusCode::CONFLICT);
        let (_, _, body) = parts(error).await;
        assert_eq!(body, json!({"detail": "A fetch is already running.", "job_id": "abc"}));
    }
}
