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
use crate::apns::{
    ApnsProvider, DEFAULT_PRODUCTION_BASE_URL, DEFAULT_SANDBOX_BASE_URL, build_client,
};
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
    pub fn with_provider(provider: std::sync::Arc<ApnsProvider>) -> Self {
        Self { provider }
    }

    /// Full constructor and local-HTTP test seam.
    pub fn with_parts(
        auth: ApnsAuth,
        topic: impl Into<String>,
        client: reqwest::Client,
        sandbox_base_url: impl Into<String>,
        production_base_url: impl Into<String>,
    ) -> Self {
        Self::with_provider(std::sync::Arc::new(ApnsProvider::new(
            std::sync::Arc::new(auth),
            client,
            topic,
            sandbox_base_url,
            production_base_url,
        )))
    }

    /// Shared-provider identity, exposed for wiring tests and diagnostics.
    pub fn provider(&self) -> std::sync::Arc<ApnsProvider> {
        self.provider.clone()
    }

    fn base_url_for(&self, env: DeviceEnv) -> &str {
        self.provider.base_url_for(env)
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
            .header("apns-topic", self.provider.topic())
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
/// Idempotent on `device_id`. Unlike the lower-level fixture/store helper,
/// this validated API path updates `env` when a token rotates between APNs
/// environments. It returns the device's current `last_seen_seq` so the
/// client can immediately trigger a catch-up sync (spec §5.1).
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
    register_inner(&state, user, body, || async {}).await
}

async fn register_inner<F, Fut>(
    state: &AppState,
    user: AuthenticatedUser,
    body: RegisterRequest,
    after_pre_read: F,
) -> Result<Json<RegisterResponse>, ApiError>
where
    F: FnOnce() -> Fut,
    Fut: Future<Output = ()>,
{
    // This pre-read only chooses the path. In particular, reject an already
    // known cross-user binding before any APNs network I/O.
    let existing: Option<Device> = sqlx::query_as(
        "SELECT device_id, user_id, apns_token, token_state, env,
                last_registered_at, last_seen_seq
         FROM devices WHERE device_id = ?",
    )
    .bind(body.device_id)
    .fetch_optional(&state.pool)
    .await
    .map_err(ApiError::internal)?;
    if existing
        .as_ref()
        .is_some_and(|device| device.user_id != user.0)
    {
        return Err(ApiError::forbidden(
            "device_id is bound to a different user",
        ));
    }

    let apparently_unchanged_active = matches!(
        existing.as_ref(),
        Some(device)
            if device.user_id == user.0
                && device.apns_token.as_deref() == Some(body.apns_token.as_str())
                && device.env == body.env
                && device.token_state == TokenState::Active
    );
    after_pre_read().await;

    if apparently_unchanged_active {
        // Re-check the unchanged binding atomically. A reaper can transition
        // the row to stale after the pre-read; the conditional UPDATE then
        // affects zero rows and forces validation instead of resurrecting the
        // stale token without an APNs probe. No network I/O is performed in
        // this transaction.
        let mut tx = state.pool.begin().await.map_err(ApiError::internal)?;
        let fast_path = sqlx::query(
            "UPDATE devices SET last_seen_seq = last_seen_seq
             WHERE device_id = ? AND user_id = ? AND apns_token = ?
               AND env = ? AND token_state = 'active'",
        )
        .bind(body.device_id)
        .bind(user.0)
        .bind(&body.apns_token)
        .bind(body.env)
        .execute(&mut *tx)
        .await
        .map_err(ApiError::internal)?;

        if fast_path.rows_affected() == 1 {
            let (last_seen_seq,): (i64,) =
                sqlx::query_as("SELECT last_seen_seq FROM devices WHERE device_id = ?")
                    .bind(body.device_id)
                    .fetch_one(&mut *tx)
                    .await
                    .map_err(ApiError::internal)?;
            tx.commit().await.map_err(ApiError::internal)?;
            return Ok(Json(RegisterResponse { last_seen_seq }));
        }
        tx.rollback().await.map_err(ApiError::internal)?;
    }

    // APNs validation is deliberately outside the transaction. A stale row,
    // changed token, or new binding must be validated before the ownership-
    // checked upsert below can reactivate or create it.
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
           env = excluded.env,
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

    if existing.is_none() {
        // A genuinely new installation needs a complete per-device stream,
        // including messages that predate the device. Assign a deterministic
        // fresh sequence in canonical receive order. INSERT OR IGNORE makes
        // this safe if two same-user registration requests raced after the
        // pre-read; SQLite serializes their write transactions.
        sqlx::query(
            "INSERT OR IGNORE INTO deliveries (message_id, recipient_device_id, seq)
             SELECT m.message_id, ?,
                    ROW_NUMBER() OVER (ORDER BY m.received_at ASC, m.message_id ASC)
             FROM messages m
             JOIN conversation_members cm
               ON cm.conversation_id = m.conversation_id
             WHERE cm.user_id = ?
               AND NOT EXISTS (
                 SELECT 1 FROM deliveries d
                 WHERE d.message_id = m.message_id
                   AND d.recipient_device_id = ?
               )",
        )
        .bind(body.device_id)
        .bind(user.0)
        .bind(body.device_id)
        .execute(&mut *tx)
        .await
        .map_err(ApiError::internal)?;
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::apns::FakePushSender;
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };

    struct CountingValidator {
        calls: Arc<AtomicUsize>,
        pool: sqlx::SqlitePool,
        device_id: Uuid,
    }

    impl TokenEnvValidator for CountingValidator {
        fn validate<'a>(
            &'a self,
            _apns_token: &'a str,
            _env: DeviceEnv,
        ) -> Pin<Box<dyn Future<Output = Result<TokenEnvVerdict, TokenEnvError>> + Send + 'a>>
        {
            let calls = self.calls.clone();
            let pool = self.pool.clone();
            let device_id = self.device_id;
            Box::pin(async move {
                calls.fetch_add(1, Ordering::SeqCst);
                let token_state: String =
                    sqlx::query_scalar("SELECT token_state FROM devices WHERE device_id = ?")
                        .bind(device_id)
                        .fetch_one(&pool)
                        .await
                        .expect("read state during validation");
                assert_eq!(token_state, "stale", "validation precedes reactivation");
                Ok(TokenEnvVerdict::Valid)
            })
        }
    }

    #[tokio::test]
    async fn reaper_transition_after_pre_read_forces_validation_before_reactivation() {
        let dir = tempfile::tempdir().expect("tempdir");
        let url = format!("sqlite:{}", dir.path().join("test.db").display());
        let pool = crate::build_pool(&url).await.expect("build_pool");
        let calls = Arc::new(AtomicUsize::new(0));
        let user_id = Uuid::new_v4();
        let device_id = Uuid::new_v4();
        let state = AppState::new(
            pool.clone(),
            Arc::new(CountingValidator {
                calls: calls.clone(),
                pool: pool.clone(),
                device_id,
            }),
            Arc::new(FakePushSender::default()),
            true,
        );
        sqlx::query("INSERT INTO users (user_id, handle, created_at) VALUES (?, ?, ?)")
            .bind(user_id)
            .bind("alice@example.com")
            .bind(OffsetDateTime::now_utc())
            .execute(&pool)
            .await
            .expect("insert user");
        sqlx::query(
            "INSERT INTO devices
               (device_id, user_id, apns_token, token_state, env, last_registered_at, last_seen_seq)
             VALUES (?, ?, ?, 'active', 'sandbox', ?, 9)",
        )
        .bind(device_id)
        .bind(user_id)
        .bind("token-a")
        .bind(OffsetDateTime::now_utc())
        .execute(&pool)
        .await
        .expect("insert active device");

        let pool_for_hook = pool.clone();
        let response = register_inner(
            &state,
            AuthenticatedUser(user_id),
            RegisterRequest {
                device_id,
                apns_token: "token-a".to_owned(),
                env: DeviceEnv::Sandbox,
            },
            move || async move {
                sqlx::query("UPDATE devices SET token_state = 'stale' WHERE device_id = ?")
                    .bind(device_id)
                    .execute(&pool_for_hook)
                    .await
                    .expect("reaper transition");
            },
        )
        .await
        .expect("registration succeeds after validation");

        assert_eq!(response.0.last_seen_seq, 9);
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        let (token_state, last_seen_seq): (String, i64) =
            sqlx::query_as("SELECT token_state, last_seen_seq FROM devices WHERE device_id = ?")
                .bind(device_id)
                .fetch_one(&pool)
                .await
                .expect("fetch device state");
        assert_eq!(token_state, "active");
        assert_eq!(last_seen_seq, 9);
    }
}
