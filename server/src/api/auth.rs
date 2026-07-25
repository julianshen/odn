//! Bearer-token auth (spec §11.1: the bearer token authenticates the *user*).
//!
//! This module also carries the **DEV-ONLY** `POST /v1/dev/token` bootstrap
//! endpoint — see [`dev_token`]. Every other endpoint in the v1 API requires
//! `Authorization: Bearer <token>` resolving to a persisted `auth_tokens`
//! row (migration `0002_auth_tokens.sql`).

use axum::{
    Json,
    extract::{FromRequestParts, State},
    http::{header, request::Parts},
};
use serde::{Deserialize, Serialize};
use time::OffsetDateTime;
use uuid::Uuid;

use super::{ApiError, AppState};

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
        let token = authorization.strip_prefix("Bearer ").ok_or_else(|| {
            ApiError::unauthorized("malformed Authorization header (expected `Bearer <token>`)")
        })?;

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

/// **DEV-ONLY — flagged for removal before release** (TASKS.md Risks table:
/// "Dev-only token endpoint (Task 3) ships beyond dev").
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

    let existing: Option<(Uuid,)> = sqlx::query_as("SELECT user_id FROM users WHERE handle = ?")
        .bind(&body.handle)
        .fetch_optional(&mut *tx)
        .await
        .map_err(ApiError::internal)?;
    let user_id = match existing {
        Some((user_id,)) => user_id,
        None => {
            let user_id = Uuid::new_v4();
            sqlx::query("INSERT INTO users (user_id, handle, created_at) VALUES (?, ?, ?)")
                .bind(user_id)
                .bind(&body.handle)
                .bind(OffsetDateTime::now_utc())
                .execute(&mut *tx)
                .await
                .map_err(ApiError::internal)?;
            user_id
        }
    };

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
