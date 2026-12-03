use axum::http::{StatusCode, header};
use axum::response::{IntoResponse, Response};

/// Request error. `message` is the only text sent to the client; `detail` (which may contain
/// upstream URLs or local paths) only goes to the server log.
#[derive(Debug, thiserror::Error)]
#[error("{status} {message}: {detail}")]
pub struct AppError {
    pub status: StatusCode,
    pub message: &'static str,
    pub detail: String,
}

impl AppError {
    pub fn new(status: StatusCode, message: &'static str, detail: impl Into<String>) -> Self {
        Self {
            status,
            message,
            detail: detail.into(),
        }
    }

    pub fn bad_request(message: &'static str, detail: impl Into<String>) -> Self {
        Self::new(StatusCode::BAD_REQUEST, message, detail)
    }

    pub fn unauthorized() -> Self {
        Self::new(StatusCode::UNAUTHORIZED, "missing token", "missing token")
    }

    pub fn forbidden(message: &'static str) -> Self {
        Self::new(StatusCode::FORBIDDEN, message, message)
    }

    pub fn not_found(message: &'static str, detail: impl Into<String>) -> Self {
        Self::new(StatusCode::NOT_FOUND, message, detail)
    }

    pub fn internal(message: &'static str, detail: impl Into<String>) -> Self {
        Self::new(StatusCode::INTERNAL_SERVER_ERROR, message, detail)
    }

    pub fn bad_gateway(detail: impl Into<String>) -> Self {
        Self::new(StatusCode::BAD_GATEWAY, "upstream error", detail)
    }
}

impl IntoResponse for AppError {
    fn into_response(self) -> Response {
        if self.status.is_server_error() {
            tracing::error!(
                status = self.status.as_u16(),
                "{}: {}",
                self.message,
                self.detail
            );
        } else {
            tracing::warn!(
                status = self.status.as_u16(),
                "{}: {}",
                self.message,
                self.detail
            );
        }
        (
            self.status,
            [(header::CONTENT_TYPE, "text/plain; charset=utf-8")],
            self.message,
        )
            .into_response()
    }
}
