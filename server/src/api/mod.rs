//! HTTP API layer (spec §11): the bearer-authenticated v1 endpoints plus
//! the dev-only token bootstrap (see [`auth`]).
//!
//! Errors use standard status codes with a `{error, detail}` JSON body —
//! see [`ApiError`].

pub mod auth;
pub mod devices;

use std::sync::Arc;

use axum::{
    Json, Router,
    http::StatusCode,
    response::{IntoResponse, Response},
    routing::post,
};
use serde_json::json;
use sqlx::SqlitePool;

use self::devices::TokenEnvValidator;

/// Shared application state: the SQLite pool plus the pluggable APNs
/// token/environment validator (real APNs lookup lands in Task 6).
#[derive(Clone)]
pub struct AppState {
    pub pool: SqlitePool,
    pub env_validator: Arc<dyn TokenEnvValidator>,
}

impl AppState {
    pub fn new(pool: SqlitePool, env_validator: Arc<dyn TokenEnvValidator>) -> Self {
        Self {
            pool,
            env_validator,
        }
    }
}

/// The v1 API router (spec §11 paths plus the dev-only token route), with
/// `state` attached.
pub fn router(state: AppState) -> Router {
    Router::new()
        .route("/v1/devices/register", post(devices::register))
        .route("/v1/devices/ack", post(devices::ack))
        .route("/v1/devices/unregister", post(devices::unregister))
        .route("/v1/dev/token", post(auth::dev_token))
        .with_state(state)
}

/// Standard §11 error: a matching status code with a `{error, detail}` JSON
/// body.
#[derive(Debug)]
pub struct ApiError {
    status: StatusCode,
    error: &'static str,
    detail: String,
}

impl ApiError {
    /// `401 {error:"unauthorized"}` — missing/malformed/unknown bearer token.
    pub fn unauthorized(detail: impl Into<String>) -> Self {
        Self {
            status: StatusCode::UNAUTHORIZED,
            error: "unauthorized",
            detail: detail.into(),
        }
    }

    /// `403 {error:"forbidden"}` — §11.1 ownership check failed.
    pub fn forbidden(detail: impl Into<String>) -> Self {
        Self {
            status: StatusCode::FORBIDDEN,
            error: "forbidden",
            detail: detail.into(),
        }
    }

    /// `400 {error:"env_mismatch"}` — APNs token/env mismatch (AC-SEC-4).
    pub fn env_mismatch(detail: impl Into<String>) -> Self {
        Self {
            status: StatusCode::BAD_REQUEST,
            error: "env_mismatch",
            detail: detail.into(),
        }
    }

    /// `500 {error:"internal"}` — unexpected store/DB failure. The
    /// underlying error is logged, never leaked into the response body.
    pub fn internal(err: impl std::fmt::Display) -> Self {
        tracing::error!(error = %err, "internal api error");
        Self {
            status: StatusCode::INTERNAL_SERVER_ERROR,
            error: "internal",
            detail: "internal server error".to_owned(),
        }
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        (
            self.status,
            Json(json!({ "error": self.error, "detail": self.detail })),
        )
            .into_response()
    }
}
