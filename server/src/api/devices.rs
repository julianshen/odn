//! Device registration endpoints (spec §5 registration lifecycle, §11 API
//! shapes verbatim, §11.1 per-call ownership check + env-mismatch
//! rejection).

use std::future::Future;
use std::pin::Pin;

use axum::extract::State;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use time::OffsetDateTime;
use uuid::Uuid;

use super::{ApiError, AppState, Json, auth::AuthenticatedUser};
use crate::store::{Device, DeviceEnv, TokenState};

/// Verdict of [`TokenEnvValidator::validate`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TokenEnvVerdict {
    /// The requested environment matches the server configuration.
    Valid,
    /// The requested environment is not the server-configured environment.
    Mismatch,
    /// A send-time APNs response established that the token is unusable.
    InvalidToken,
}

/// Errors retained for the dyn-safe validator seam used by tests and dev
/// wiring. Production registration does not contact APNs and therefore never
/// constructs a network error.
#[derive(Debug)]
pub enum TokenEnvError {
    Authentication,
    Request(reqwest::Error),
    UnexpectedResponse(reqwest::StatusCode),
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

/// Async dyn-safe seam retained for test validators and explicit dev wiring.
/// The production implementation is [`ConfiguredEnvValidator`].
pub trait TokenEnvValidator: Send + Sync {
    fn validate<'a>(
        &'a self,
        apns_token: &'a str,
        env: DeviceEnv,
    ) -> Pin<Box<dyn Future<Output = Result<TokenEnvVerdict, TokenEnvError>> + Send + 'a>>;
}

/// Server-owned APNs environment validator. It only compares the request to
/// `APNS_ENV`; APNs token validity is learned when a push is sent.
pub struct ConfiguredEnvValidator {
    configured_env: DeviceEnv,
}

impl ConfiguredEnvValidator {
    pub fn new(configured_env: DeviceEnv) -> Self {
        Self { configured_env }
    }

    pub fn configured_env(&self) -> DeviceEnv {
        self.configured_env
    }
}

impl TokenEnvValidator for ConfiguredEnvValidator {
    fn validate<'a>(
        &'a self,
        _apns_token: &'a str,
        env: DeviceEnv,
    ) -> Pin<Box<dyn Future<Output = Result<TokenEnvVerdict, TokenEnvError>> + Send + 'a>> {
        let verdict = if env == self.configured_env {
            TokenEnvVerdict::Valid
        } else {
            TokenEnvVerdict::Mismatch
        };
        Box::pin(async move { Ok(verdict) })
    }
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
/// Registration is idempotent on `device_id`, while existing bindings use
/// optimistic snapshot- and generation-checked writes so a delayed request
/// cannot overwrite a newer token. It returns the device's current
/// `last_seen_seq` so the client can immediately trigger a catch-up sync
/// (spec §5.1).
///
/// §11.1 ownership is checked before the server-owned environment validator;
/// all APNs validation here is local configuration only. New-row conflicts
/// never overwrite the winner, and stale existing snapshots return
/// `409 {error:"registration_conflict"}`.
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
    // This snapshot is the optimistic-write precondition. Every value that
    // can change the binding is carried into the conditional UPDATE below.
    let existing: Option<Device> = sqlx::query_as(
        "SELECT device_id, user_id, apns_token, token_state, env,
                last_registered_at, last_seen_seq, binding_generation
         FROM devices WHERE device_id = ?",
    )
    .bind(body.device_id)
    .fetch_optional(&state.pool)
    .await
    .map_err(ApiError::internal)?;

    // Ownership is checked before validation so a caller cannot learn anything
    // about another user's binding through this endpoint.
    if existing
        .as_ref()
        .is_some_and(|device| device.user_id != user.0)
    {
        return Err(ApiError::forbidden(
            "device_id is bound to a different user",
        ));
    }

    after_pre_read().await;

    // This is a local configuration check only. It never contacts APNs and
    // must run before every registration fast path, including unchanged
    // active and unchanged stale/revoked tokens.
    match state
        .env_validator
        .validate(&body.apns_token, body.env)
        .await
        .map_err(|_| ApiError::service_unavailable())?
    {
        TokenEnvVerdict::Valid => {}
        TokenEnvVerdict::Mismatch => {
            return Err(ApiError::env_mismatch(
                "requested APNs environment is not configured on this server",
            ));
        }
        TokenEnvVerdict::InvalidToken => {
            return Err(ApiError::invalid_apns_token(
                "APNs rejected the device token as invalid",
            ));
        }
    }

    if existing
        .as_ref()
        .is_some_and(|device| device.env != body.env)
    {
        return Err(ApiError::env_mismatch(
            "device environment is immutable once registered",
        ));
    }

    if existing.as_ref().is_some_and(|device| {
        device.apns_token.as_deref() == Some(body.apns_token.as_str())
            && device.token_state != TokenState::Active
    }) {
        return Err(ApiError::invalid_apns_token(
            "APNs token is already stale or revoked",
        ));
    }

    let mut tx = state.pool.begin().await.map_err(ApiError::internal)?;

    let Some(device) = existing else {
        // A concurrent insert wins without being overwritten. Only an active
        // same-user binding that exactly satisfies this request is accepted as
        // the winner; all other same-user outcomes are explicit conflicts.
        let inserted = sqlx::query(
            "INSERT INTO devices
               (device_id, user_id, apns_token, token_state, env, last_registered_at, last_seen_seq)
             VALUES (?, ?, ?, 'active', ?, ?, 0)
             ON CONFLICT(device_id) DO NOTHING",
        )
        .bind(body.device_id)
        .bind(user.0)
        .bind(&body.apns_token)
        .bind(body.env)
        .bind(OffsetDateTime::now_utc())
        .execute(&mut *tx)
        .await
        .map_err(ApiError::internal)?;

        if inserted.rows_affected() == 0 {
            let winner: Option<Device> = sqlx::query_as(
                "SELECT device_id, user_id, apns_token, token_state, env,
                        last_registered_at, last_seen_seq, binding_generation
                 FROM devices WHERE device_id = ?",
            )
            .bind(body.device_id)
            .fetch_optional(&mut *tx)
            .await
            .map_err(ApiError::internal)?;
            match winner {
                Some(winner) if winner.user_id != user.0 => {
                    tx.rollback().await.map_err(ApiError::internal)?;
                    return Err(ApiError::forbidden(
                        "device_id is bound to a different user",
                    ));
                }
                Some(winner)
                    if winner.env == body.env
                        && winner.apns_token.as_deref() == Some(body.apns_token.as_str())
                        && winner.token_state == TokenState::Active =>
                {
                    let last_seen_seq = winner.last_seen_seq;
                    tx.commit().await.map_err(ApiError::internal)?;
                    return Ok(Json(RegisterResponse { last_seen_seq }));
                }
                Some(_) => {
                    tx.rollback().await.map_err(ApiError::internal)?;
                    return Err(ApiError::conflict(
                        "registration raced with another binding",
                    ));
                }
                None => {
                    tx.rollback().await.map_err(ApiError::internal)?;
                    return Err(ApiError::conflict(
                        "registration raced with another binding",
                    ));
                }
            }
        }

        tx.commit().await.map_err(ApiError::internal)?;
        return Ok(Json(RegisterResponse { last_seen_seq: 0 }));
    };

    let same_active_token = device.user_id == user.0
        && device.env == body.env
        && device.apns_token.as_deref() == Some(body.apns_token.as_str())
        && device.token_state == TokenState::Active;
    let result = if same_active_token {
        // Conditional no-op: a concurrent reaper/rotation invalidates the
        // snapshot and must produce a conflict, never a stale success.
        sqlx::query(
            "UPDATE devices SET last_seen_seq = last_seen_seq
             WHERE device_id = ? AND user_id = ? AND env = ?
               AND apns_token IS ? AND token_state = ?
               AND binding_generation = ?",
        )
        .bind(device.device_id)
        .bind(device.user_id)
        .bind(device.env)
        .bind(&device.apns_token)
        .bind(device.token_state)
        .bind(device.binding_generation)
        .execute(&mut *tx)
        .await
        .map_err(ApiError::internal)?
    } else {
        // Rotation/reactivation is guarded by every observed binding field.
        // In particular, a delayed registration cannot overwrite a newer
        // token that advanced binding_generation after this pre-read.
        sqlx::query(
            "UPDATE devices SET apns_token = ?, token_state = 'active',
                    last_registered_at = ?,
                    binding_generation = binding_generation + 1
             WHERE device_id = ? AND user_id = ? AND env = ?
               AND apns_token IS ? AND token_state = ?
               AND binding_generation = ?",
        )
        .bind(&body.apns_token)
        .bind(OffsetDateTime::now_utc())
        .bind(device.device_id)
        .bind(device.user_id)
        .bind(device.env)
        .bind(&device.apns_token)
        .bind(device.token_state)
        .bind(device.binding_generation)
        .execute(&mut *tx)
        .await
        .map_err(ApiError::internal)?
    };

    if result.rows_affected() == 0 {
        tx.rollback().await.map_err(ApiError::internal)?;
        return Err(ApiError::conflict(
            "registration snapshot is no longer current",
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
    async fn stale_registration_snapshot_cannot_revert_newer_token() {
        let dir = tempfile::tempdir().expect("tempdir");
        let url = format!("sqlite:{}", dir.path().join("test.db").display());
        let pool = crate::build_pool(&url).await.expect("build_pool");
        let user_id = Uuid::new_v4();
        let device_id = Uuid::new_v4();
        let state = AppState::new(
            pool.clone(),
            Arc::new(ConfiguredEnvValidator::new(DeviceEnv::Sandbox)),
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
             VALUES (?, ?, ?, 'active', 'sandbox', ?, 4)",
        )
        .bind(device_id)
        .bind(user_id)
        .bind("token-old")
        .bind(OffsetDateTime::now_utc())
        .execute(&pool)
        .await
        .expect("insert active device");

        let (snapshot_ready_tx, snapshot_ready_rx) = tokio::sync::oneshot::channel();
        let (winner_done_tx, winner_done_rx) = tokio::sync::oneshot::channel();
        let stale_registration = register_inner(
            &state,
            AuthenticatedUser(user_id),
            RegisterRequest {
                device_id,
                apns_token: "token-stale-snapshot".to_owned(),
                env: DeviceEnv::Sandbox,
            },
            move || async move {
                snapshot_ready_tx.send(()).expect("signal stale snapshot");
                winner_done_rx.await.expect("winner registration");
            },
        );
        let winner_state = state.clone();
        let winner_registration = async move {
            snapshot_ready_rx.await.expect("stale snapshot");
            let result = register_inner(
                &winner_state,
                AuthenticatedUser(user_id),
                RegisterRequest {
                    device_id,
                    apns_token: "token-newer".to_owned(),
                    env: DeviceEnv::Sandbox,
                },
                || async {},
            )
            .await;
            winner_done_tx.send(()).expect("signal winner registration");
            result
        };

        let (stale_result, winner_result) = tokio::join!(stale_registration, winner_registration);
        assert!(winner_result.is_ok(), "newer registration succeeds");
        let error = match stale_result {
            Ok(_) => panic!("stale registration conflicts"),
            Err(error) => error,
        };
        assert_eq!(error.status, axum::http::StatusCode::CONFLICT);
        assert_eq!(error.error, "registration_conflict");

        let (token, generation): (String, i64) = sqlx::query_as(
            "SELECT apns_token, binding_generation FROM devices WHERE device_id = ?",
        )
        .bind(device_id)
        .fetch_one(&pool)
        .await
        .expect("fetch winning binding");
        assert_eq!(token, "token-newer");
        assert_eq!(generation, 1);
    }

    #[tokio::test]
    async fn reaper_transition_after_pre_read_rejects_unchanged_dead_token() {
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
        let result = register_inner(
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
        .await;

        assert!(result.is_err(), "concurrent stale transition rejects token");
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        let (token_state, last_seen_seq): (String, i64) =
            sqlx::query_as("SELECT token_state, last_seen_seq FROM devices WHERE device_id = ?")
                .bind(device_id)
                .fetch_one(&pool)
                .await
                .expect("fetch device state");
        assert_eq!(token_state, "stale");
        assert_eq!(last_seen_seq, 9);
    }
}
