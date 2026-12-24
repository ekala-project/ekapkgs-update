//! API error responses: `{"error": "<message>", "status": <code>}`.

use axum::Json;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};

use crate::review::github::ApiError;

/// Error returned by API handlers.
#[derive(Debug)]
pub enum AppError {
    /// 400: the request makes no sense (shown).
    BadRequest(String),
    /// 401: log in first (shown, with a login link by the frontend).
    Unauthorized(String),
    /// 403: logged in, but not allowed (shown).
    Forbidden(String),
    /// 404 with a human explanation (shown by the frontend).
    NotFound(String),
    /// 409: the PR is not in a state for this (shown).
    Conflict(String),
    /// 502: GitHub refused or failed (shown).
    Upstream(String),
    /// 500, typically a database error. The message is logged, not shown.
    Internal(String),
}

impl From<sqlx::Error> for AppError {
    fn from(e: sqlx::Error) -> Self {
        Self::Internal(e.to_string())
    }
}

impl AppError {
    /// A failed GitHub request, in the reviewer's terms.
    pub fn github(context: &str, err: &anyhow::Error) -> Self {
        tracing::warn!("{context}: {err:#}");
        match ApiError::find(err) {
            Some(api) if api.rate_limited => Self::Upstream(format!(
                "{context}: GitHub is rate limiting requests; try again in a few minutes."
            )),
            Some(api) => Self::Upstream(format!("{context}: {}", api.message)),
            None => Self::Upstream(format!("{context}: GitHub could not be reached.")),
        }
    }

    fn status(&self) -> StatusCode {
        match self {
            Self::BadRequest(_) => StatusCode::BAD_REQUEST,
            Self::Unauthorized(_) => StatusCode::UNAUTHORIZED,
            Self::Forbidden(_) => StatusCode::FORBIDDEN,
            Self::NotFound(_) => StatusCode::NOT_FOUND,
            Self::Conflict(_) => StatusCode::CONFLICT,
            Self::Upstream(_) => StatusCode::BAD_GATEWAY,
            Self::Internal(_) => StatusCode::INTERNAL_SERVER_ERROR,
        }
    }

    fn public_message(&self) -> String {
        match self {
            Self::BadRequest(msg)
            | Self::Unauthorized(msg)
            | Self::Forbidden(msg)
            | Self::NotFound(msg)
            | Self::Conflict(msg)
            | Self::Upstream(msg) => msg.clone(),
            Self::Internal(_) => "The dashboard could not read the database. The error has been \
                                  logged; check the server logs for details."
                .to_owned(),
        }
    }
}

impl IntoResponse for AppError {
    fn into_response(self) -> Response {
        if let Self::Internal(msg) = &self {
            tracing::error!("request failed: {msg}");
        }
        let status = self.status();
        (
            status,
            Json(serde_json::json!({ "error": self.public_message(), "status": status.as_u16() })),
        )
            .into_response()
    }
}

pub type ApiResult<T> = Result<T, AppError>;
