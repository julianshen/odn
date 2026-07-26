//! Bearer-token auth (spec §11.1: the bearer token authenticates the *user*).
//!
//! This module also carries the **DEV-ONLY** `POST /v1/dev/token` bootstrap
//! endpoint — see [`dev_token`]. Every other endpoint in the v1 API requires
//! `Authorization: Bearer <token>` resolving to a persisted `auth_tokens`
//! row (migration `0002_auth_tokens.sql`).

use axum::{
    extract::{FromRequestParts, State},
    http::{header, request::Parts},
};
use serde::{Deserialize, Serialize};
use time::OffsetDateTime;
use uuid::Uuid;

use super::{ApiError, AppState, Json};

/// Authenticated user id, resolved from the `Authorization: Bearer <token>`
/// header against the persisted `auth_tokens` table. Rejects with
/// `401 {error:"unauthorized"}` when the header is missing, malformed, or
/// names a token that was never issued.
pub struct AuthenticatedUser(pub Uuid);

impl FromRequestParts<AppState> for AuthenticatedUser {
    type Rejection = ApiError;

    async fn from_request_parts(
        parts: &mut Parts,
        state: &AppState,
    ) -> Result<Self, Self::Rejection> {
        let authorization = parts
            .headers
            .get(header::AUTHORIZATION)
            .and_then(|value| value.to_str().ok())
            .ok_or_else(|| ApiError::unauthorized("missing Authorization header"))?;
        // RFC 7235: the auth scheme is case-insensitive (`Bearer`, `bearer`,
        // `BEARER`, ...).
        let token = match authorization.split_once(' ') {
            Some((scheme, token)) if scheme.eq_ignore_ascii_case("bearer") => token,
            _ => {
                return Err(ApiError::unauthorized(
                    "malformed Authorization header (expected `Bearer <token>`)",
                ));
            }
        };

        let row: Option<(Uuid,)> =
            sqlx::query_as("SELECT user_id FROM auth_tokens WHERE token = ?")
                .bind(token)
                .fetch_optional(&state.pool)
                .await
                .map_err(ApiError::internal)?;
        let (user_id,) = row.ok_or_else(|| ApiError::unauthorized("unknown bearer token"))?;
        Ok(AuthenticatedUser(user_id))
    }
}

/// Request body for [`dev_token`].
#[derive(Debug, Deserialize)]
pub struct DevTokenRequest {
    pub handle: String,
}

/// Response body for [`dev_token`].
#[derive(Debug, Serialize)]
pub struct DevTokenResponse {
    pub user_id: Uuid,
    pub token: String,
}

/// **DEV-ONLY — gated behind `AppState::dev_endpoints`, flagged for removal
/// before release** (tracked in tGD TASKS.md (imessage-replica) Risks —
/// dev-only, removal task planned).
///
/// `POST /v1/dev/token` is a bootstrap extension that is NOT part of spec
/// §11: it finds or creates the `users` row for `handle`, then issues and
/// persists a bearer token for it. It exists so this personal build can
/// obtain a usable token without a real identity provider — it hands a
/// token to anyone who asks, and therefore must never ship beyond dev.
pub async fn dev_token(
    State(state): State<AppState>,
    Json(body): Json<DevTokenRequest>,
) -> Result<Json<DevTokenResponse>, ApiError> {
    let mut tx = state.pool.begin().await.map_err(ApiError::internal)?;

    // Find-or-create the user atomically: two concurrent calls for the same
    // handle both succeed (one INSERT wins, the other is a no-op) instead
    // of losing a UNIQUE(handle) race → 500.
    sqlx::query(
        "INSERT INTO users (user_id, handle, created_at) VALUES (?, ?, ?)
         ON CONFLICT(handle) DO NOTHING",
    )
    .bind(Uuid::new_v4())
    .bind(&body.handle)
    .bind(OffsetDateTime::now_utc())
    .execute(&mut *tx)
    .await
    .map_err(ApiError::internal)?;
    let (user_id,): (Uuid,) = sqlx::query_as("SELECT user_id FROM users WHERE handle = ?")
        .bind(&body.handle)
        .fetch_one(&mut *tx)
        .await
        .map_err(ApiError::internal)?;

    let token = Uuid::new_v4().to_string();
    sqlx::query("INSERT INTO auth_tokens (token, user_id, created_at) VALUES (?, ?, ?)")
        .bind(&token)
        .bind(user_id)
        .bind(OffsetDateTime::now_utc())
        .execute(&mut *tx)
        .await
        .map_err(ApiError::internal)?;
    tx.commit().await.map_err(ApiError::internal)?;

    Ok(Json(DevTokenResponse { user_id, token }))
}
