//! Device registration endpoints (spec §5 registration lifecycle, §11 API
//! shapes verbatim, §11.1 per-call ownership check + env-mismatch
//! rejection).

use std::future::Future;
use std::pin::Pin;

use axum::extract::State;
use reqwest::StatusCode as ReqwestStatusCode;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use time::OffsetDateTime;
use uuid::Uuid;

use super::{ApiError, AppState, Json, auth::AuthenticatedUser};
use crate::apns::auth::ApnsAuth;
use crate::apns::sender::{DEFAULT_PRODUCTION_BASE_URL, DEFAULT_SANDBOX_BASE_URL};
use crate::apns::{ApnsProvider, build_client};
use crate::store::{Device, DeviceEnv, TokenState};

/// Verdict of [`TokenEnvValidator::validate`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TokenEnvVerdict {
    /// The token belongs to the claimed APNs environment.
    Valid,
    /// APNs rejected the token/topic for the claimed environment.
    Mismatch,
    /// APNs rejected the token as malformed, stale, or otherwise invalid.
    /// APNs cannot distinguish those cases from a wrong-environment token in
    /// `BadDeviceToken`, so the API reports this conservatively as invalid.
    InvalidToken,
}

/// Errors while asking APNs to validate a token/environment claim. The
/// variants deliberately do not retain response bodies or request URLs.
#[derive(Debug)]
pub enum TokenEnvError {
    /// The provider JWT could not be created.
    Authentication,
    /// The request could not be completed. The reqwest error has had its URL
    /// removed before it is retained, because the URL contains the token.
    Request(reqwest::Error),
    /// APNs returned a status/reason combination that is not a token mismatch.
    UnexpectedResponse(ReqwestStatusCode),
    /// APNs returned a response body that could not be decoded safely.
    MalformedResponse,
}

impl std::fmt::Display for TokenEnvError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Authentication => f.write_str("APNs authentication unavailable"),
            Self::Request(_) => f.write_str("APNs request unavailable"),
            Self::UnexpectedResponse(status) => {
                write!(f, "APNs returned unexpected status {status}")
            }
            Self::MalformedResponse => f.write_str("APNs returned a malformed response"),
        }
    }
}

impl std::error::Error for TokenEnvError {}

/// Checks that an APNs device token really belongs to the environment the
/// client claims (spec §11.1, AC-SEC-4). APNs has no token-environment lookup
/// endpoint, so implementations probe the claimed provider environment.
pub trait TokenEnvValidator: Send + Sync {
    fn validate<'a>(
        &'a self,
        apns_token: &'a str,
        env: DeviceEnv,
    ) -> Pin<Box<dyn Future<Output = Result<TokenEnvVerdict, TokenEnvError>> + Send + 'a>>;
}

/// APNs-backed token/environment validator. A successful silent validation
/// probe uses a background push with `content-available:1`, priority 5, and
/// expiration 0. APNs has no side-effect-free token lookup, so this probe can
/// wake the app, so it has observable side effects.
pub struct ApnsTokenEnvValidator {
    provider: std::sync::Arc<ApnsProvider>,
    topic: String,
    sandbox_base_url: String,
    production_base_url: String,
}

impl ApnsTokenEnvValidator {
    /// Construct a validator using Apple's sandbox and production hosts.
    pub fn new(auth: ApnsAuth, topic: impl Into<String>) -> Self {
        let client = build_client().expect("build bounded APNs HTTP client");
        Self::with_parts(
            auth,
            topic,
            client,
            DEFAULT_SANDBOX_BASE_URL,
            DEFAULT_PRODUCTION_BASE_URL,
        )
    }

    /// Shared production constructor used by `main`.
    pub fn with_provider(provider: std::sync::Arc<ApnsProvider>, topic: impl Into<String>) -> Self {
        Self::with_provider_and_bases(
            provider,
            topic,
            DEFAULT_SANDBOX_BASE_URL,
            DEFAULT_PRODUCTION_BASE_URL,
        )
    }

    /// Shared-provider constructor with configurable endpoints for tests.
    pub fn with_provider_and_bases(
        provider: std::sync::Arc<ApnsProvider>,
        topic: impl Into<String>,
        sandbox_base_url: impl Into<String>,
        production_base_url: impl Into<String>,
    ) -> Self {
        Self {
            provider,
            topic: topic.into(),
            sandbox_base_url: sandbox_base_url.into().trim_end_matches('/').to_owned(),
            production_base_url: production_base_url.into().trim_end_matches('/').to_owned(),
        }
    }

    /// Full constructor and local-HTTP test seam.
    pub fn with_parts(
        auth: ApnsAuth,
        topic: impl Into<String>,
        client: reqwest::Client,
        sandbox_base_url: impl Into<String>,
        production_base_url: impl Into<String>,
    ) -> Self {
        Self::with_provider_and_bases(
            std::sync::Arc::new(ApnsProvider::new(
                std::sync::Arc::new(auth),
                std::sync::Arc::new(client),
            )),
            topic,
            sandbox_base_url,
            production_base_url,
        )
    }

    /// Shared-provider identity, exposed for wiring tests and diagnostics.
    pub fn provider(&self) -> std::sync::Arc<ApnsProvider> {
        self.provider.clone()
    }

    fn base_url_for(&self, env: DeviceEnv) -> &str {
        match env {
            DeviceEnv::Sandbox => &self.sandbox_base_url,
            DeviceEnv::Production => &self.production_base_url,
        }
    }

    async fn validate_request(
        &self,
        apns_token: &str,
        env: DeviceEnv,
    ) -> Result<TokenEnvVerdict, TokenEnvError> {
        let jwt = self
            .provider
            .auth()
            .provider_jwt()
            .map_err(|_| TokenEnvError::Authentication)?;
        let url = format!("{}/3/device/{apns_token}", self.base_url_for(env));
        let response = self
            .provider
            .client()
            .post(url)
            .bearer_auth(jwt)
            .header("apns-topic", &self.topic)
            .header("apns-push-type", "background")
            .header("apns-priority", "5")
            .header("apns-expiration", "0")
            .json(&json!({"aps": {"content-available": 1}}))
            .send()
            .await
            .map_err(|err| TokenEnvError::Request(err.without_url()))?;

        if response.status() == ReqwestStatusCode::OK {
            return Ok(TokenEnvVerdict::Valid);
        }

        let status = response.status();
        let body = response
            .json::<ApnsErrorResponse>()
            .await
            .map_err(|_| TokenEnvError::MalformedResponse)?;
        if matches!(status.as_u16(), 400 | 404 | 410) {
            return match body.reason.as_str() {
                "DeviceTokenNotForTopic" => Ok(TokenEnvVerdict::Mismatch),
                "BadDeviceToken" | "Unregistered" => Ok(TokenEnvVerdict::InvalidToken),
                _ => Err(TokenEnvError::UnexpectedResponse(status)),
            };
        }
        Err(TokenEnvError::UnexpectedResponse(status))
    }
}

impl TokenEnvValidator for ApnsTokenEnvValidator {
    fn validate<'a>(
        &'a self,
        apns_token: &'a str,
        env: DeviceEnv,
    ) -> Pin<Box<dyn Future<Output = Result<TokenEnvVerdict, TokenEnvError>> + Send + 'a>> {
        Box::pin(self.validate_request(apns_token, env))
    }
}

#[derive(Debug, Deserialize)]
struct ApnsErrorResponse {
    reason: String,
}

/// Test/dev-only validator. Production startup permits it only with the
/// explicit `IMESSAGE_DEV_ENDPOINTS=1` opt-in.
pub struct DevAllowAllEnvValidator;

impl TokenEnvValidator for DevAllowAllEnvValidator {
    fn validate<'a>(
        &'a self,
        _apns_token: &'a str,
        _env: DeviceEnv,
    ) -> Pin<Box<dyn Future<Output = Result<TokenEnvVerdict, TokenEnvError>> + Send + 'a>> {
        Box::pin(async { Ok(TokenEnvVerdict::Valid) })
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
/// - environment (AC-SEC-4): a token/env mismatch is rejected before the
///   SQLite transaction with `400 {error:"env_mismatch"}`; no device row is
///   created by a rejected registration.
pub async fn register(
    State(state): State<AppState>,
    user: AuthenticatedUser,
    Json(body): Json<RegisterRequest>,
) -> Result<Json<RegisterResponse>, ApiError> {
    // Read before opening a transaction. An unchanged active binding is
    // already validated, so suppress only that redundant silent probe.
    // Network I/O remains outside the transaction in every other case.
    let existing: Option<Device> = sqlx::query_as(
        "SELECT device_id, user_id, apns_token, token_state, env,
                last_registered_at, last_seen_seq
         FROM devices WHERE device_id = ?",
    )
    .bind(body.device_id)
    .fetch_optional(&state.pool)
    .await
    .map_err(ApiError::internal)?;
    let needs_validation = !matches!(
        existing.as_ref(),
        Some(device)
            if device.user_id == user.0
                && device.apns_token.as_deref() == Some(body.apns_token.as_str())
                && device.env == body.env
                && device.token_state == TokenState::Active
    );

    if needs_validation {
        match state
            .env_validator
            .validate(&body.apns_token, body.env)
            .await
            .map_err(|_| ApiError::service_unavailable())?
        {
            TokenEnvVerdict::Valid => {}
            TokenEnvVerdict::Mismatch => {
                return Err(ApiError::env_mismatch(
                    "apns_token does not belong to the claimed APNs environment",
                ));
            }
            TokenEnvVerdict::InvalidToken => {
                return Err(ApiError::invalid_apns_token(
                    "APNs rejected the device token as invalid",
                ));
            }
        }
    }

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
