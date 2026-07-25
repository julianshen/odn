//! Device registration endpoints (spec §5 registration lifecycle, §11 API
//! shapes verbatim, §11.1 per-call ownership check + env-mismatch
//! rejection).

use axum::extract::State;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use time::OffsetDateTime;
use uuid::Uuid;

use super::{ApiError, AppState, Json, auth::AuthenticatedUser};
use crate::store::DeviceEnv;

/// Verdict of [`TokenEnvValidator::validate`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TokenEnvVerdict {
    /// The token belongs to the claimed APNs environment.
    Valid,
    /// The token belongs to the other APNs environment.
    Mismatch,
}

/// Checks that an APNs device token really belongs to the environment the
/// client claims (spec §11.1, AC-SEC-4): a sandbox token registered with
/// `env:"production"` (or vice versa) must be rejected at registration
/// rather than failing silently at push time.
///
/// The real implementation — an APNs-backed lookup over the Task 6 HTTP
/// client — lands with Task 6 and may need to become async then. Until
/// then, production wires [`PlaceholderEnvValidator`] and tests drive the
/// rejection path with a stub implementation.
pub trait TokenEnvValidator: Send + Sync {
    fn validate(&self, apns_token: &str, env: DeviceEnv) -> TokenEnvVerdict;
}

/// Conservative production [`TokenEnvValidator`] placeholder: accepts every
/// token/env pair. Used until Task 6 wires the real APNs lookup — rejecting
/// anything without a real lookup would brick registration, so the
/// placeholder fails open and the rejection path is covered by tests via a
/// stub validator.
pub struct PlaceholderEnvValidator;

impl TokenEnvValidator for PlaceholderEnvValidator {
    fn validate(&self, _apns_token: &str, _env: DeviceEnv) -> TokenEnvVerdict {
        TokenEnvVerdict::Valid
    }
}

/// Request body for [`register`] (spec §11 shape verbatim).
#[derive(Debug, Deserialize)]
pub struct RegisterRequest {
    pub device_id: Uuid,
    pub apns_token: String,
    pub env: DeviceEnv,
}

/// Response body for [`register`] (spec §11 shape verbatim).
#[derive(Debug, Serialize)]
pub struct RegisterResponse {
    pub last_seen_seq: i64,
}

/// `POST /v1/devices/register` — create/update the device↔token binding.
/// Idempotent on `device_id` (same conflict-update shape as
/// [`store::upsert_device_binding`](crate::store::upsert_device_binding))
/// and returns the device's current `last_seen_seq` so the client can
/// immediately trigger a catch-up sync (spec §5.1).
///
/// §11.1 checks, with ownership folded into the upsert so check-and-write
/// is ONE atomic statement (a concurrent cross-user race resolves to
/// 200-vs-403, never SQLITE_BUSY → 500):
/// - ownership: the `ON CONFLICT` update carries
///   `WHERE devices.user_id = excluded.user_id`, so a `device_id` already
///   bound to a *different* user makes the statement a no-op; the
///   in-transaction follow-up SELECT then rejects `403 {error:"forbidden"}`;
/// - environment (AC-SEC-4): a token/env mismatch is rejected
///   `400 {error:"env_mismatch"}` and the upsert is rolled back — no
///   device row survives a rejected registration.
pub async fn register(
    State(state): State<AppState>,
    user: AuthenticatedUser,
    Json(body): Json<RegisterRequest>,
) -> Result<Json<RegisterResponse>, ApiError> {
    let mut tx = state.pool.begin().await.map_err(ApiError::internal)?;

    // §11.1 ownership, folded into the upsert: the conflict update lands
    // only when the existing row belongs to this user, so the check and the
    // write cannot be split by a concurrent registration. The upsert is the
    // transaction's first statement (no prior read holds a SHARED lock), so
    // a contender waits on busy_timeout instead of hitting a lock-upgrade
    // deadlock → SQLITE_BUSY.
    let result = sqlx::query(
        "INSERT INTO devices
           (device_id, user_id, apns_token, token_state, env, last_registered_at, last_seen_seq)
         VALUES (?, ?, ?, 'active', ?, ?, 0)
         ON CONFLICT(device_id) DO UPDATE SET
           apns_token = excluded.apns_token,
           last_registered_at = excluded.last_registered_at,
           token_state = 'active'
         WHERE devices.user_id = excluded.user_id",
    )
    .bind(body.device_id)
    .bind(user.0)
    .bind(&body.apns_token)
    .bind(body.env)
    .bind(OffsetDateTime::now_utc())
    .execute(&mut *tx)
    .await
    .map_err(ApiError::internal)?;

    if result.rows_affected() == 0 {
        // The statement was a no-op: a row with this device_id exists but
        // the WHERE clause rejected the update, i.e. it belongs to a
        // different user. Disambiguate (in the same tx) to return 403.
        let owner: Option<(Uuid,)> =
            sqlx::query_as("SELECT user_id FROM devices WHERE device_id = ?")
                .bind(body.device_id)
                .fetch_optional(&mut *tx)
                .await
                .map_err(ApiError::internal)?;
        return match owner {
            Some((owner,)) if owner != user.0 => Err(ApiError::forbidden(
                "device_id is bound to a different user",
            )),
            // Unreachable under SQLite's transaction isolation (the row the
            // upsert conflicted with cannot vanish mid-tx) — fail safe.
            _ => Err(ApiError::internal(
                "device upsert affected no rows but no conflicting owner exists",
            )),
        };
    }

    // AC-SEC-4 / §11.1: reject a token/env mismatch before committing.
    // Returning here drops `tx`, rolling the upsert back — no device row
    // survives a rejected registration.
    //
    // TODO(Task 6): move validation before pool.begin() when validator
    // becomes async (network I/O must not run inside the tx).
    if state.env_validator.validate(&body.apns_token, body.env) == TokenEnvVerdict::Mismatch {
        return Err(ApiError::env_mismatch(
            "apns_token does not belong to the claimed APNs environment",
        ));
    }

    let (last_seen_seq,): (i64,) =
        sqlx::query_as("SELECT last_seen_seq FROM devices WHERE device_id = ?")
            .bind(body.device_id)
            .fetch_one(&mut *tx)
            .await
            .map_err(ApiError::internal)?;
    tx.commit().await.map_err(ApiError::internal)?;

    Ok(Json(RegisterResponse { last_seen_seq }))
}

/// Request body for [`ack`] (spec §11 shape verbatim).
#[derive(Debug, Deserialize)]
pub struct AckRequest {
    pub device_id: Uuid,
    pub last_seen_seq: i64,
}

/// `POST /v1/devices/ack` — advance the device's acknowledged sequence
/// (spec §6 step 6). Monotonic: the UPDATE lands only when the new value
/// exceeds the stored one, so a stale or duplicated ack is a harmless
/// no-op, never a decrease. Ownership (§11.1): an unknown device or one
/// bound to another user is `403 {error:"forbidden"}` with state unchanged.
pub async fn ack(
    State(state): State<AppState>,
    user: AuthenticatedUser,
    Json(body): Json<AckRequest>,
) -> Result<Json<Value>, ApiError> {
    let owner: Option<(Uuid,)> = sqlx::query_as("SELECT user_id FROM devices WHERE device_id = ?")
        .bind(body.device_id)
        .fetch_optional(&state.pool)
        .await
        .map_err(ApiError::internal)?;
    match owner {
        Some((owner,)) if owner == user.0 => {}
        _ => {
            return Err(ApiError::forbidden(
                "device_id is not registered to the authenticated user",
            ));
        }
    }

    sqlx::query("UPDATE devices SET last_seen_seq = ? WHERE device_id = ? AND last_seen_seq < ?")
        .bind(body.last_seen_seq)
        .bind(body.device_id)
        .bind(body.last_seen_seq)
        .execute(&state.pool)
        .await
        .map_err(ApiError::internal)?;

    Ok(Json(json!({})))
}

/// Request body for [`unregister`] (spec §11 shape verbatim).
#[derive(Debug, Deserialize)]
pub struct UnregisterRequest {
    pub device_id: Uuid,
}

/// `POST /v1/devices/unregister` — sign-out: marks the device
/// `token_state='revoked'` so pushes stop and its delivery rows become
/// prunable (spec §5.3). Ownership (§11.1): an unknown device or one bound
/// to another user is `403 {error:"forbidden"}` with state unchanged.
pub async fn unregister(
    State(state): State<AppState>,
    user: AuthenticatedUser,
    Json(body): Json<UnregisterRequest>,
) -> Result<Json<Value>, ApiError> {
    let result = sqlx::query(
        "UPDATE devices SET token_state = 'revoked' WHERE device_id = ? AND user_id = ?",
    )
    .bind(body.device_id)
    .bind(user.0)
    .execute(&state.pool)
    .await
    .map_err(ApiError::internal)?;
    if result.rows_affected() == 0 {
        return Err(ApiError::forbidden(
            "device_id is not registered to the authenticated user",
        ));
    }

    Ok(Json(json!({})))
}
