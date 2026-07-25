//! HTTP API layer (spec §11): the bearer-authenticated v1 endpoints plus
//! the dev-only token bootstrap (see [`auth`], registered only when the
//! `dev_endpoints` gate is on).
//!
//! Errors use standard status codes with a `{error, detail}` JSON body —
//! see [`ApiError`]. The convention also covers request-body rejections:
//! the module's own [`Json`] extractor maps axum's `JsonRejection` into an
//! [`ApiError`] instead of axum's plain-text default.

pub mod auth;
pub mod conversations;
pub mod devices;
pub mod messages;
pub mod sync;

use std::sync::Arc;

use axum::{
    Router,
    extract::{FromRequest, Request, rejection::JsonRejection},
    http::StatusCode,
    response::{IntoResponse, Response},
    routing::{get, post},
};
use serde::{Serialize, de::DeserializeOwned};
use serde_json::json;
use sqlx::SqlitePool;

use self::devices::TokenEnvValidator;
use crate::apns::PushSender;
use crate::worker::reaper::RetryPolicy;

/// Shared application state: the SQLite pool plus the pluggable APNs
/// token/environment validator, the push sender behind the message send path
/// (wired in `main.rs`: the real `ApnsPushSender` when APNs is configured,
/// or the fake only for explicit dev mode), and the push
/// retry policy the send path applies inline (Task 6,
/// [`crate::worker::reaper`]).
#[derive(Clone)]
pub struct AppState {
    pub pool: SqlitePool,
    pub env_validator: Arc<dyn TokenEnvValidator>,
    pub push_sender: Arc<dyn PushSender>,
    /// Backoff schedule for transient push failures, applied inline by the
    /// send path ([`crate::worker::reaper::send_with_retries`]). Production
    /// default; tests override with zero delays via
    /// [`AppState::with_retry_policy`].
    pub retry_policy: RetryPolicy,
    /// Runtime gate for the dev-only bootstrap endpoints
    /// (`POST /v1/dev/token`): those routes are registered ONLY when this
    /// is true. Off by default in production (see `main.rs` —
    /// `IMESSAGE_DEV_ENDPOINTS`); tests opt in explicitly.
    pub dev_endpoints: bool,
}

impl AppState {
    pub fn new(
        pool: SqlitePool,
        env_validator: Arc<dyn TokenEnvValidator>,
        push_sender: Arc<dyn PushSender>,
        dev_endpoints: bool,
    ) -> Self {
        Self {
            pool,
            env_validator,
            push_sender,
            retry_policy: RetryPolicy::production(),
            dev_endpoints,
        }
    }

    /// Builder override for the push retry policy — the test seam that
    /// makes retry tests instant and deterministic (zero-delay backoff).
    pub fn with_retry_policy(mut self, retry_policy: RetryPolicy) -> Self {
        self.retry_policy = retry_policy;
        self
    }
}

/// The v1 API router (spec §11 paths plus, when gated on, the dev-only
/// token route), with `state` attached.
pub fn router(state: AppState) -> Router {
    let mut router = Router::new()
        .route(
            "/v1/conversations",
            post(conversations::create).get(conversations::list),
        )
        .route("/v1/devices/register", post(devices::register))
        .route("/v1/devices/ack", post(devices::ack))
        .route("/v1/devices/unregister", post(devices::unregister))
        .route("/v1/messages", post(messages::send))
        .route("/v1/sync", get(sync::sync));
    if state.dev_endpoints {
        // Dev-only bootstrap (see [`auth::dev_token`]): exists only when the
        // operator opted in — it must never ship beyond dev.
        router = router.route("/v1/dev/token", post(auth::dev_token));
    }
    router.with_state(state)
}

/// JSON request-body extractor (and response wrapper) that keeps the §11
/// error convention: unlike `axum::Json`, extraction rejections — malformed
/// JSON, a missing JSON content-type, an unknown enum value — are mapped
/// into [`ApiError`]'s `{error, detail}` JSON body instead of axum's
/// plain-text default. Every request body in this module is extracted
/// through this newtype.
pub struct Json<T>(pub T);

impl<T> FromRequest<AppState> for Json<T>
where
    T: DeserializeOwned,
{
    type Rejection = ApiError;

    async fn from_request(req: Request, state: &AppState) -> Result<Self, Self::Rejection> {
        match <axum::Json<T> as FromRequest<AppState>>::from_request(req, state).await {
            Ok(axum::Json(value)) => Ok(Self(value)),
            Err(rejection) => Err(ApiError::from_json_rejection(rejection)),
        }
    }
}

impl<T> IntoResponse for Json<T>
where
    T: Serialize,
{
    fn into_response(self) -> Response {
        axum::Json(self.0).into_response()
    }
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

    /// `409 {error:"registration_conflict"}` — the binding changed after
    /// this request's optimistic pre-read and was not overwritten.
    pub fn conflict(detail: impl Into<String>) -> Self {
        Self {
            status: StatusCode::CONFLICT,
            error: "registration_conflict",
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

    /// `400 {error:"invalid_apns_token"}` — APNs rejected the token as
    /// malformed, stale, or otherwise invalid. APNs cannot distinguish those
    /// cases from a wrong-environment token in `BadDeviceToken`.
    pub fn invalid_apns_token(detail: impl Into<String>) -> Self {
        Self {
            status: StatusCode::BAD_REQUEST,
            error: "invalid_apns_token",
            detail: detail.into(),
        }
    }

    /// `503 {error:"service_unavailable"}` — environment validation could
    /// not be completed; registration is not persisted.
    pub fn service_unavailable() -> Self {
        Self {
            status: StatusCode::SERVICE_UNAVAILABLE,
            error: "service_unavailable",
            detail: "APNs environment validation unavailable".to_owned(),
        }
    }

    /// `400 {error:"unknown_handle"}` — a requested conversation member
    /// does not exist.
    pub fn unknown_handle(detail: impl Into<String>) -> Self {
        Self {
            status: StatusCode::BAD_REQUEST,
            error: "unknown_handle",
            detail: detail.into(),
        }
    }

    /// `400 {error:"bad_request"}` — malformed request body (e.g. invalid
    /// JSON syntax).
    pub fn bad_request(detail: impl Into<String>) -> Self {
        Self {
            status: StatusCode::BAD_REQUEST,
            error: "bad_request",
            detail: detail.into(),
        }
    }

    /// `415 {error:"unsupported_media_type"}` — request body wasn't
    /// `application/json`.
    pub fn unsupported_media_type(detail: impl Into<String>) -> Self {
        Self {
            status: StatusCode::UNSUPPORTED_MEDIA_TYPE,
            error: "unsupported_media_type",
            detail: detail.into(),
        }
    }

    /// `422 {error:"unprocessable_entity"}` — well-formed JSON that doesn't
    /// fit the endpoint's schema (wrong field type, unknown enum value).
    pub fn unprocessable_entity(detail: impl Into<String>) -> Self {
        Self {
            status: StatusCode::UNPROCESSABLE_ENTITY,
            error: "unprocessable_entity",
            detail: detail.into(),
        }
    }

    /// Map an axum [`JsonRejection`] onto the §11 error shape, keeping
    /// axum's status-code mapping (400 syntax / 415 content-type / 422
    /// data) so only the body changes, never the status semantics.
    fn from_json_rejection(rejection: JsonRejection) -> Self {
        let status = rejection.status();
        let detail = rejection.body_text();
        match status {
            StatusCode::UNSUPPORTED_MEDIA_TYPE => Self::unsupported_media_type(detail),
            StatusCode::UNPROCESSABLE_ENTITY => Self::unprocessable_entity(detail),
            _ => Self {
                status,
                error: "bad_request",
                detail,
            },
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
