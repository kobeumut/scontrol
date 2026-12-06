use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::Json;
use panel_core::error::CoreError;
use serde_json::json;

#[derive(Debug, thiserror::Error)]
pub enum ApiError {
    #[error(transparent)]
    Core(#[from] CoreError),
    #[error("database error")]
    Db(#[from] sqlx::Error),
    #[error("unauthorized")]
    Unauthorized,
    #[error("forbidden")]
    Forbidden,
    #[error("bad request: {0}")]
    BadRequest(String),
    #[error("not found: {0}")]
    NotFound(String),
    #[error("conflict: {0}")]
    Conflict(String),
    #[error(transparent)]
    Internal(#[from] anyhow::Error),
}

/// The message of a rule the database enforces for every code path: the
/// quota, pool, capacity and account rules of migration 0026 raise SQLSTATE
/// `SC4xx` with a message that is safe to show.
pub fn allocation_refusal(error: &sqlx::Error) -> Option<String> {
    let error = error.as_database_error()?;
    error
        .code()
        .is_some_and(|code| code.starts_with("SC4"))
        .then(|| error.message().to_string())
}

impl ApiError {
    fn refusal(&self) -> Option<String> {
        match self {
            ApiError::Db(error) => allocation_refusal(error),
            ApiError::Internal(error) => error
                .chain()
                .find_map(|cause| cause.downcast_ref::<sqlx::Error>())
                .and_then(allocation_refusal),
            _ => None,
        }
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        if let Some(message) = self.refusal() {
            return (StatusCode::CONFLICT, Json(json!({ "error": message }))).into_response();
        }
        let (status, message) = match &self {
            ApiError::Core(CoreError::Validation(m)) => (StatusCode::BAD_REQUEST, m.clone()),
            ApiError::Core(CoreError::NotFound(m)) => (StatusCode::NOT_FOUND, m.clone()),
            ApiError::Core(CoreError::AlreadyExists(m)) => (StatusCode::CONFLICT, m.clone()),
            ApiError::Core(CoreError::PermissionDenied(m)) => (StatusCode::FORBIDDEN, m.clone()),
            ApiError::Core(CoreError::Cancelled(m)) => (StatusCode::CONFLICT, m.clone()),
            ApiError::Core(CoreError::Io(m)) | ApiError::Core(CoreError::External(m)) => {
                tracing::error!(error = %m, "internal error");
                (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "internal server error".to_string(),
                )
            }
            ApiError::Db(e) => {
                tracing::error!(error = %e, "database error");
                (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "internal server error".to_string(),
                )
            }
            ApiError::Unauthorized => (StatusCode::UNAUTHORIZED, "unauthorized".to_string()),
            ApiError::Forbidden => (StatusCode::FORBIDDEN, "forbidden".to_string()),
            ApiError::BadRequest(m) => (StatusCode::BAD_REQUEST, m.clone()),
            ApiError::NotFound(m) => (StatusCode::NOT_FOUND, m.clone()),
            ApiError::Conflict(m) => (StatusCode::CONFLICT, m.clone()),
            ApiError::Internal(e) => {
                tracing::error!(error = %e, "internal error");
                (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "internal server error".to_string(),
                )
            }
        };
        (status, Json(json!({ "error": message }))).into_response()
    }
}

pub type ApiResult<T> = Result<T, ApiError>;

/// Whether a delete was refused because other rows still reference the row.
/// PostgreSQL reports that as `foreign_key_violation` (23503), and since
/// version 18 as `restrict_violation` (23001) for `ON DELETE RESTRICT`.
pub fn is_still_referenced(error: &sqlx::Error) -> bool {
    error
        .as_database_error()
        .is_some_and(|e| e.is_foreign_key_violation() || e.code().as_deref() == Some("23001"))
}
