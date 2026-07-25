//! Task 3 — device registration API tests (spec §5 registration lifecycle,
//! §11 API shapes, §11.1 auth + idempotency + env-mismatch).
//!
//! Each test runs the in-process app on an ephemeral port against its own
//! temp-file SQLite database (the build_app + ephemeral-port pattern from
//! tests/health.rs), with a stub `TokenEnvValidator` so the env-mismatch
//! rejection path remains deterministic without contacting APNs.

use std::future::Future;
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};

use imessage_server::{
    api::{
        AppState,
        devices::{ConfiguredEnvValidator, TokenEnvError, TokenEnvValidator, TokenEnvVerdict},
    },
    apns::FakePushSender,
    build_app_with_state, build_pool,
    store::DeviceEnv,
};
use serde_json::{Value, json};
use sqlx::SqlitePool;
use uuid::Uuid;

struct UnavailableEnvValidator;

/// Stub env validator: token strings prefixed `sandbox-` count as sandbox
/// tokens, everything else as production — so a test chooses the verdict via
/// the token string and AC-3.3 can drive the rejection path deterministically.
struct StubEnvValidator;

impl TokenEnvValidator for UnavailableEnvValidator {
    fn validate<'a>(
        &'a self,
        _apns_token: &'a str,
        _env: DeviceEnv,
    ) -> Pin<Box<dyn Future<Output = Result<TokenEnvVerdict, TokenEnvError>> + Send + 'a>> {
        Box::pin(async { Err(TokenEnvError::Authentication) })
    }
}

impl TokenEnvValidator for StubEnvValidator {
    fn validate<'a>(
        &'a self,
        apns_token: &'a str,
        env: DeviceEnv,
    ) -> Pin<Box<dyn Future<Output = Result<TokenEnvVerdict, TokenEnvError>> + Send + 'a>> {
        let actual = if apns_token.starts_with("sandbox-") {
            DeviceEnv::Sandbox
        } else {
            DeviceEnv::Production
        };
        let verdict = if actual == env {
            TokenEnvVerdict::Valid
        } else {
            TokenEnvVerdict::Mismatch
        };
        Box::pin(async move { Ok(verdict) })
    }
}

struct CountingEnvValidator {
    calls: Arc<AtomicUsize>,
}

impl TokenEnvValidator for CountingEnvValidator {
    fn validate<'a>(
        &'a self,
        _apns_token: &'a str,
        _env: DeviceEnv,
    ) -> Pin<Box<dyn Future<Output = Result<TokenEnvVerdict, TokenEnvError>> + Send + 'a>> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        Box::pin(async { Ok(TokenEnvVerdict::Valid) })
    }
}

struct InvalidTokenEnvValidator;

impl TokenEnvValidator for InvalidTokenEnvValidator {
    fn validate<'a>(
        &'a self,
        _apns_token: &'a str,
        _env: DeviceEnv,
    ) -> Pin<Box<dyn Future<Output = Result<TokenEnvVerdict, TokenEnvError>> + Send + 'a>> {
        Box::pin(async { Ok(TokenEnvVerdict::InvalidToken) })
    }
}

/// A running in-process server plus its database pool for direct assertions.
struct TestServer {
    addr: SocketAddr,
    pool: SqlitePool,
    // Kept so the temp directory (and the db file in it) lives until the
    // test ends.
    _dir: tempfile::TempDir,
}

async fn spawn_test_server() -> TestServer {
    // Tests exercise the dev token bootstrap, so they opt the gate in
    // explicitly (production default is OFF — see main.rs).
    spawn_test_server_with_dev_endpoints(true).await
}

async fn spawn_test_server_with_dev_endpoints(dev_endpoints: bool) -> TestServer {
    spawn_test_server_with_validator(Arc::new(StubEnvValidator), dev_endpoints).await
}

async fn spawn_test_server_with_validator(
    env_validator: Arc<dyn TokenEnvValidator>,
    dev_endpoints: bool,
) -> TestServer {
    let dir = tempfile::tempdir().expect("tempdir");
    let url = format!("sqlite:{}", dir.path().join("test.db").display());
    let pool = build_pool(&url).await.expect("build_pool");
    let state = AppState::new(
        pool.clone(),
        env_validator,
        Arc::new(FakePushSender::default()),
        dev_endpoints,
    );
    let app = build_app_with_state(state);

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind ephemeral port");
    let addr = listener.local_addr().expect("local addr");
    tokio::spawn(async move {
        axum::serve(listener, app).await.expect("serve app");
    });

    TestServer {
        addr,
        pool,
        _dir: dir,
    }
}

/// Helper: issue a persisted bearer token for `handle` via the dev-only
/// bootstrap endpoint (creating the user on first call).
async fn issue_dev_token(addr: SocketAddr, handle: &str) -> (Uuid, String) {
    let resp = reqwest::Client::new()
        .post(format!("http://{addr}/v1/dev/token"))
        .json(&json!({"handle": handle}))
        .send()
        .await
        .expect("POST /v1/dev/token");
    assert_eq!(
        resp.status(),
        reqwest::StatusCode::OK,
        "dev token endpoint issues a token"
    );
    let body: Value = resp.json().await.expect("dev token response body");
    let user_id = Uuid::parse_str(body["user_id"].as_str().expect("user_id is a string"))
        .expect("user_id is a uuid");
    let token = body["token"]
        .as_str()
        .expect("token is a string")
        .to_owned();
    (user_id, token)
}

/// Helper: `POST /v1/devices/register` as the bearer token's user.
async fn register_device(
    addr: SocketAddr,
    token: &str,
    device_id: Uuid,
    apns_token: &str,
    env: &str,
) -> reqwest::Response {
    reqwest::Client::new()
        .post(format!("http://{addr}/v1/devices/register"))
        .bearer_auth(token)
        .json(&json!({"device_id": device_id, "apns_token": apns_token, "env": env}))
        .send()
        .await
        .expect("POST /v1/devices/register")
}

/// Helper: `POST /v1/devices/ack` as the bearer token's user.
async fn ack_device(
    addr: SocketAddr,
    token: &str,
    device_id: Uuid,
    last_seen_seq: i64,
) -> reqwest::Response {
    reqwest::Client::new()
        .post(format!("http://{addr}/v1/devices/ack"))
        .bearer_auth(token)
        .json(&json!({"device_id": device_id, "last_seen_seq": last_seen_seq}))
        .send()
        .await
        .expect("POST /v1/devices/ack")
}

async fn device_count(pool: &SqlitePool) -> i64 {
    let (count,): (i64,) = sqlx::query_as("SELECT COUNT(*) FROM devices")
        .fetch_one(pool)
        .await
        .expect("count devices");
    count
}

/// (user_id, apns_token, token_state, last_seen_seq) for one device.
async fn device_row(pool: &SqlitePool, device_id: Uuid) -> (Uuid, Option<String>, String, i64) {
    sqlx::query_as(
        "SELECT user_id, apns_token, token_state, last_seen_seq FROM devices WHERE device_id = ?",
    )
    .bind(device_id)
    .fetch_one(pool)
    .await
    .expect("fetch device row")
}

/// A validator outage is surfaced as 503 and cannot create a device row.
#[tokio::test]
async fn registration_validator_unavailable_returns_503_without_device_row() {
    let srv = spawn_test_server_with_validator(Arc::new(UnavailableEnvValidator), true).await;
    let (_user_id, token) = issue_dev_token(srv.addr, "alice@example.com").await;
    let device_id = Uuid::new_v4();

    let response = register_device(srv.addr, &token, device_id, "sandbox-token", "sandbox").await;
    assert_eq!(response.status(), reqwest::StatusCode::SERVICE_UNAVAILABLE);
    let body: Value = response.json().await.expect("error response body");
    assert_eq!(body["error"], "service_unavailable");
    assert_eq!(body["detail"], "APNs environment validation unavailable");
    assert_eq!(device_count(&srv.pool).await, 0);
}

/// An APNs outage during token rotation leaves the existing binding intact.
#[tokio::test]
async fn registration_validator_unavailable_rolls_back_token_rotation() {
    let srv = spawn_test_server_with_validator(Arc::new(UnavailableEnvValidator), true).await;
    let (user_id, token) = issue_dev_token(srv.addr, "alice@example.com").await;
    let device_id = Uuid::new_v4();
    sqlx::query(
        "INSERT INTO devices
           (device_id, user_id, apns_token, token_state, env, last_registered_at, last_seen_seq)
         VALUES (?, ?, ?, 'active', 'sandbox', ?, 7)",
    )
    .bind(device_id)
    .bind(user_id)
    .bind("old-token")
    .bind(time::OffsetDateTime::now_utc())
    .execute(&srv.pool)
    .await
    .expect("insert existing binding");

    let response = register_device(srv.addr, &token, device_id, "new-token", "sandbox").await;
    assert_eq!(response.status(), reqwest::StatusCode::SERVICE_UNAVAILABLE);
    let row = device_row(&srv.pool, device_id).await;
    assert_eq!(row.1.as_deref(), Some("old-token"));
    assert_eq!(row.2, "active");
    assert_eq!(row.3, 7);
}

/// AC-3.1 — Given an authenticated user with no device, when
/// `POST /v1/devices/register` with `{device_id, apns_token, env:"sandbox"}`,
/// then a `devices` row binds user_id↔device_id↔apns_token with
/// `token_state='active'` and the response returns `last_seen_seq`
/// (maps AC-REG-1).
#[tokio::test]
async fn ac_3_1_initial_registration() {
    let srv = spawn_test_server().await;
    let (user_id, token) = issue_dev_token(srv.addr, "alice@example.com").await;
    let device_id = Uuid::new_v4();

    let resp = register_device(srv.addr, &token, device_id, "sandbox-token-a", "sandbox").await;
    assert_eq!(resp.status(), reqwest::StatusCode::OK);
    let body: Value = resp.json().await.expect("register response body");
    assert_eq!(
        body,
        json!({"last_seen_seq": 0}),
        "response returns the device's current last_seen_seq"
    );

    let (stored_user, stored_token, token_state, last_seen_seq) =
        device_row(&srv.pool, device_id).await;
    assert_eq!(stored_user, user_id, "row binds device to the user");
    assert_eq!(
        stored_token.as_deref(),
        Some("sandbox-token-a"),
        "row binds device to the APNs token"
    );
    assert_eq!(token_state, "active", "token_state is active");
    assert_eq!(last_seen_seq, 0);
}

/// AC-3.2 — Given a registered device, when it re-registers with the same
/// `device_id` and unchanged token, then server state is unchanged (no
/// duplicate row, no seq disruption) and the call returns 200
/// (maps AC-REG-3 idempotent cold-launch re-registration).
#[tokio::test]
async fn ac_3_2_reregistration_idempotent() {
    let srv = spawn_test_server().await;
    let (_user_id, token) = issue_dev_token(srv.addr, "alice@example.com").await;
    let device_id = Uuid::new_v4();

    let resp = register_device(srv.addr, &token, device_id, "sandbox-token-a", "sandbox").await;
    assert_eq!(resp.status(), reqwest::StatusCode::OK);
    let before_same_registration: (String, i64) = sqlx::query_as(
        "SELECT last_registered_at, binding_generation FROM devices WHERE device_id = ?",
    )
    .bind(device_id)
    .fetch_one(&srv.pool)
    .await
    .expect("read initial registration state");

    // Give the device observable seq state that re-registration must not
    // disturb: the client has acknowledged up to seq 7.
    let resp = ack_device(srv.addr, &token, device_id, 7).await;
    assert_eq!(resp.status(), reqwest::StatusCode::OK);

    // Cold-launch re-registration, unchanged token.
    let resp = register_device(srv.addr, &token, device_id, "sandbox-token-a", "sandbox").await;
    assert_eq!(
        resp.status(),
        reqwest::StatusCode::OK,
        "re-registration succeeds"
    );
    let body: Value = resp.json().await.expect("re-register response body");
    assert_eq!(
        body,
        json!({"last_seen_seq": 7}),
        "response returns the preserved last_seen_seq"
    );

    assert_eq!(device_count(&srv.pool).await, 1, "no duplicate device row");
    let (_stored_user, stored_token, token_state, last_seen_seq) =
        device_row(&srv.pool, device_id).await;
    assert_eq!(stored_token.as_deref(), Some("sandbox-token-a"));
    assert_eq!(token_state, "active");
    assert_eq!(last_seen_seq, 7, "seq state unchanged by re-registration");
    let after_same_registration: (String, i64) = sqlx::query_as(
        "SELECT last_registered_at, binding_generation FROM devices WHERE device_id = ?",
    )
    .bind(device_id)
    .fetch_one(&srv.pool)
    .await
    .expect("read unchanged registration state");
    assert_eq!(after_same_registration, before_same_registration);
}

/// Active same-token re-registration performs only the local configured
/// environment check; stale same-token re-registration is rejected, while a
/// changed token can reactivate the binding.
#[tokio::test]
async fn registration_state_semantics_do_not_probe_or_reactivate_dead_tokens() {
    let calls = Arc::new(AtomicUsize::new(0));
    let srv = spawn_test_server_with_validator(
        Arc::new(CountingEnvValidator {
            calls: calls.clone(),
        }),
        true,
    )
    .await;
    let (_user_id, token) = issue_dev_token(srv.addr, "alice@example.com").await;
    let device_id = Uuid::new_v4();

    assert_eq!(
        register_device(srv.addr, &token, device_id, "token-a", "sandbox")
            .await
            .status(),
        reqwest::StatusCode::OK
    );
    assert_eq!(calls.load(Ordering::SeqCst), 1);

    assert_eq!(
        register_device(srv.addr, &token, device_id, "token-a", "sandbox")
            .await
            .status(),
        reqwest::StatusCode::OK
    );
    assert_eq!(
        calls.load(Ordering::SeqCst),
        2,
        "configured environment validation runs before unchanged active fast path"
    );

    sqlx::query("UPDATE devices SET token_state = 'stale' WHERE device_id = ?")
        .bind(device_id)
        .execute(&srv.pool)
        .await
        .expect("mark device stale");
    let stale_response = register_device(srv.addr, &token, device_id, "token-a", "sandbox").await;
    assert_eq!(stale_response.status(), reqwest::StatusCode::BAD_REQUEST);
    let stale_body: Value = stale_response.json().await.expect("stale error body");
    assert_eq!(stale_body["error"], "invalid_apns_token");
    assert_eq!(
        calls.load(Ordering::SeqCst),
        3,
        "unchanged stale token is rejected after configured environment validation"
    );
    let (_user, stored_token, token_state, _seq) = device_row(&srv.pool, device_id).await;
    assert_eq!(stored_token.as_deref(), Some("token-a"));
    assert_eq!(token_state, "stale", "dead token is not reactivated");

    assert_eq!(
        register_device(srv.addr, &token, device_id, "token-b", "sandbox")
            .await
            .status(),
        reqwest::StatusCode::OK
    );
    assert_eq!(
        calls.load(Ordering::SeqCst),
        4,
        "changed token is validated and reactivates the binding"
    );
    let generation: i64 =
        sqlx::query_scalar("SELECT binding_generation FROM devices WHERE device_id = ?")
            .bind(device_id)
            .fetch_one(&srv.pool)
            .await
            .expect("read binding generation");
    assert_eq!(generation, 1, "token rotation advances generation once");

    sqlx::query("UPDATE devices SET token_state = 'revoked' WHERE device_id = ?")
        .bind(device_id)
        .execute(&srv.pool)
        .await
        .expect("revoke device");
    let revoked_response = register_device(srv.addr, &token, device_id, "token-b", "sandbox").await;
    assert_eq!(revoked_response.status(), reqwest::StatusCode::BAD_REQUEST);
    assert_eq!(
        revoked_response
            .json::<Value>()
            .await
            .expect("revoked error body")["error"],
        "invalid_apns_token"
    );
    assert_eq!(
        calls.load(Ordering::SeqCst),
        5,
        "unchanged revoked token is checked by the configured validator"
    );
    let revoked_state: String =
        sqlx::query_scalar("SELECT token_state FROM devices WHERE device_id = ?")
            .bind(device_id)
            .fetch_one(&srv.pool)
            .await
            .expect("read revoked state");
    assert_eq!(revoked_state, "revoked");
}

/// The server-owned environment check runs before the unchanged-active fast
/// path, even when the stored binding itself is otherwise unchanged.
#[tokio::test]
async fn configured_env_validator_runs_before_active_fast_path() {
    let srv = spawn_test_server_with_validator(
        Arc::new(ConfiguredEnvValidator::new(DeviceEnv::Production)),
        true,
    )
    .await;
    let (user_id, token) = issue_dev_token(srv.addr, "alice@example.com").await;
    let device_id = Uuid::new_v4();
    sqlx::query(
        "INSERT INTO devices
           (device_id, user_id, apns_token, token_state, env, last_registered_at, last_seen_seq)
         VALUES (?, ?, ?, 'active', 'sandbox', ?, 6)",
    )
    .bind(device_id)
    .bind(user_id)
    .bind("sandbox-token-a")
    .bind(time::OffsetDateTime::now_utc())
    .execute(&srv.pool)
    .await
    .expect("insert active binding");

    let response = register_device(srv.addr, &token, device_id, "sandbox-token-a", "sandbox").await;
    assert_eq!(response.status(), reqwest::StatusCode::BAD_REQUEST);
    let body: Value = response.json().await.expect("error body");
    assert_eq!(body["error"], "env_mismatch");
    let (stored_token, token_state, last_seen_seq): (String, String, i64) = sqlx::query_as(
        "SELECT apns_token, token_state, last_seen_seq FROM devices WHERE device_id = ?",
    )
    .bind(device_id)
    .fetch_one(&srv.pool)
    .await
    .expect("read unchanged binding");
    assert_eq!(
        (stored_token, token_state, last_seen_seq),
        ("sandbox-token-a".to_owned(), "active".to_owned(), 6)
    );
}

/// The stored APNs environment is immutable after first registration.
#[tokio::test]
async fn registration_rejects_environment_change_without_mutating_binding() {
    let srv = spawn_test_server().await;
    let (_user_id, token) = issue_dev_token(srv.addr, "alice@example.com").await;
    let device_id = Uuid::new_v4();

    assert_eq!(
        register_device(srv.addr, &token, device_id, "sandbox-token-a", "sandbox")
            .await
            .status(),
        reqwest::StatusCode::OK
    );
    let response =
        register_device(srv.addr, &token, device_id, "sandbox-token-b", "production").await;
    assert_eq!(response.status(), reqwest::StatusCode::BAD_REQUEST);
    assert_eq!(
        response.json::<Value>().await.expect("error body")["error"],
        "env_mismatch"
    );

    let row: (String, String) =
        sqlx::query_as("SELECT apns_token, env FROM devices WHERE device_id = ?")
            .bind(device_id)
            .fetch_one(&srv.pool)
            .await
            .expect("read immutable binding");
    assert_eq!(row, ("sandbox-token-a".to_owned(), "sandbox".to_owned()));
}

/// Invalid APNs tokens are distinguished from an environment mismatch.
#[tokio::test]
async fn invalid_apns_token_returns_distinct_json_error() {
    let srv = spawn_test_server_with_validator(Arc::new(InvalidTokenEnvValidator), true).await;
    let (_user_id, token) = issue_dev_token(srv.addr, "alice@example.com").await;

    let response =
        register_device(srv.addr, &token, Uuid::new_v4(), "invalid-token", "sandbox").await;
    assert_eq!(response.status(), reqwest::StatusCode::BAD_REQUEST);
    let body: Value = response.json().await.expect("error response body");
    assert_eq!(body["error"], "invalid_apns_token");
    assert_eq!(body["detail"], "APNs rejected the device token as invalid");
}

/// AC-3.3 — Given a sandbox APNs token, when registration is attempted with
/// `env:"production"`, then the server rejects with
/// `400 {error:"env_mismatch"}` and no device row is created (maps AC-SEC-4).
#[tokio::test]
async fn ac_3_3_env_mismatch_rejected() {
    let srv = spawn_test_server().await;
    let (_user_id, token) = issue_dev_token(srv.addr, "alice@example.com").await;
    let device_id = Uuid::new_v4();

    // "sandbox-token-x" is a sandbox token per the stub validator, but the
    // client claims the production environment.
    let resp = register_device(srv.addr, &token, device_id, "sandbox-token-x", "production").await;
    assert_eq!(resp.status(), reqwest::StatusCode::BAD_REQUEST);
    let body: Value = resp.json().await.expect("error response body");
    assert_eq!(body["error"], "env_mismatch", "standard error body shape");
    assert!(
        body["detail"].is_string(),
        "error body carries a detail string"
    );

    assert_eq!(
        device_count(&srv.pool).await,
        0,
        "no device row created on env mismatch"
    );
}

/// AC-3.4 — Given device D belongs to user A, when user B calls
/// `/v1/devices/ack` for D, then the server returns `403 {error:"forbidden"}`
/// and state is unchanged (§11.1 per-call ownership check).
#[tokio::test]
async fn ac_3_4_cross_user_device_forbidden() {
    let srv = spawn_test_server().await;
    let (_user_a, token_a) = issue_dev_token(srv.addr, "alice@example.com").await;
    let (_user_b, token_b) = issue_dev_token(srv.addr, "bob@example.com").await;
    let device_id = Uuid::new_v4();

    let resp = register_device(srv.addr, &token_a, device_id, "sandbox-token-a", "sandbox").await;
    assert_eq!(resp.status(), reqwest::StatusCode::OK);
    let resp = ack_device(srv.addr, &token_a, device_id, 5).await;
    assert_eq!(resp.status(), reqwest::StatusCode::OK);

    // User B tries to ack user A's device.
    let resp = ack_device(srv.addr, &token_b, device_id, 10).await;
    assert_eq!(resp.status(), reqwest::StatusCode::FORBIDDEN);
    let body: Value = resp.json().await.expect("error response body");
    assert_eq!(body["error"], "forbidden");

    let (_u, _t, _s, last_seen_seq) = device_row(&srv.pool, device_id).await;
    assert_eq!(last_seen_seq, 5, "state unchanged by the forbidden ack");
}

/// Supporting test: §11 requires the bearer token on every endpoint — a
/// missing or unknown token is rejected `401 {error:"unauthorized"}` before
/// any state change.
#[tokio::test]
async fn missing_or_unknown_bearer_token_is_unauthorized() {
    let srv = spawn_test_server().await;
    let device_id = Uuid::new_v4();

    // No Authorization header at all.
    let resp = reqwest::Client::new()
        .post(format!("http://{}/v1/devices/register", srv.addr))
        .json(&json!({"device_id": device_id, "apns_token": "sandbox-token-a", "env": "sandbox"}))
        .send()
        .await
        .expect("POST /v1/devices/register without auth");
    assert_eq!(resp.status(), reqwest::StatusCode::UNAUTHORIZED);
    let body: Value = resp.json().await.expect("error response body");
    assert_eq!(body["error"], "unauthorized");

    // Token that was never issued.
    let resp = register_device(
        srv.addr,
        "not-a-real-token",
        device_id,
        "sandbox-token-a",
        "sandbox",
    )
    .await;
    assert_eq!(resp.status(), reqwest::StatusCode::UNAUTHORIZED);

    assert_eq!(device_count(&srv.pool).await, 0, "no state change");
}

/// Supporting test: ack is monotonic — a lower `last_seen_seq` than the
/// stored one is a harmless no-op, never a decrease (spec §6 step 6).
#[tokio::test]
async fn ack_never_decreases_last_seen_seq() {
    let srv = spawn_test_server().await;
    let (_user_id, token) = issue_dev_token(srv.addr, "alice@example.com").await;
    let device_id = Uuid::new_v4();

    let resp = register_device(srv.addr, &token, device_id, "sandbox-token-a", "sandbox").await;
    assert_eq!(resp.status(), reqwest::StatusCode::OK);

    let resp = ack_device(srv.addr, &token, device_id, 10).await;
    assert_eq!(resp.status(), reqwest::StatusCode::OK);
    assert_eq!(resp.json::<Value>().await.expect("ack body"), json!({}));

    // Stale / duplicated ack with a lower value: still 200, state unchanged.
    let resp = ack_device(srv.addr, &token, device_id, 5).await;
    assert_eq!(resp.status(), reqwest::StatusCode::OK);

    let (_u, _t, _s, last_seen_seq) = device_row(&srv.pool, device_id).await;
    assert_eq!(last_seen_seq, 10, "last_seen_seq never decreases");
}

/// Supporting test: `POST /v1/devices/unregister` marks the device
/// `token_state='revoked'` (spec §5.3 sign-out) and returns `200 {}`.
#[tokio::test]
async fn unregister_marks_token_revoked() {
    let srv = spawn_test_server().await;
    let (_user_id, token) = issue_dev_token(srv.addr, "alice@example.com").await;
    let device_id = Uuid::new_v4();

    let resp = register_device(srv.addr, &token, device_id, "sandbox-token-a", "sandbox").await;
    assert_eq!(resp.status(), reqwest::StatusCode::OK);

    let resp = reqwest::Client::new()
        .post(format!("http://{}/v1/devices/unregister", srv.addr))
        .bearer_auth(&token)
        .json(&json!({"device_id": device_id}))
        .send()
        .await
        .expect("POST /v1/devices/unregister");
    assert_eq!(resp.status(), reqwest::StatusCode::OK);
    assert_eq!(
        resp.json::<Value>().await.expect("unregister body"),
        json!({})
    );

    let (_u, _t, token_state, _s) = device_row(&srv.pool, device_id).await;
    assert_eq!(token_state, "revoked", "sign-out revokes the token");
}

// ---------------------------------------------------------------------------
// Review-fix pins (Task 3 code review): §11 error shape for JSON rejections,
// the dev-endpoint gate, register atomicity under concurrency, security
// paths, and the RFC 7235 bearer-scheme nit.
// ---------------------------------------------------------------------------

/// §11 error shape: a malformed JSON body is rejected with the standard
/// `{error, detail}` JSON body (`400 bad_request`), not axum's plain-text
/// default.
#[tokio::test]
async fn malformed_json_body_returns_json_error() {
    let srv = spawn_test_server().await;
    let (_u, token) = issue_dev_token(srv.addr, "alice@example.com").await;

    let resp = reqwest::Client::new()
        .post(format!("http://{}/v1/devices/register", srv.addr))
        .bearer_auth(&token)
        .header(reqwest::header::CONTENT_TYPE, "application/json")
        .body("{not json")
        .send()
        .await
        .expect("POST /v1/devices/register with malformed JSON");
    assert_eq!(resp.status(), reqwest::StatusCode::BAD_REQUEST);
    let body: Value = resp
        .json()
        .await
        .expect("error body is JSON, not plain text");
    assert_eq!(body["error"], "bad_request");
    assert!(body["detail"].is_string(), "error body carries a detail");
}

/// §11 error shape: well-formed JSON that fails deserialization (an unknown
/// `env` enum value) is rejected `422` with the standard JSON error body,
/// not plain text.
#[tokio::test]
async fn invalid_env_value_returns_json_error() {
    let srv = spawn_test_server().await;
    let (_u, token) = issue_dev_token(srv.addr, "alice@example.com").await;

    let resp = register_device(
        srv.addr,
        &token,
        Uuid::new_v4(),
        "sandbox-token-a",
        "staging",
    )
    .await;
    assert_eq!(resp.status(), reqwest::StatusCode::UNPROCESSABLE_ENTITY);
    let body: Value = resp
        .json()
        .await
        .expect("error body is JSON, not plain text");
    assert_eq!(body["error"], "unprocessable_entity");
    assert!(body["detail"].is_string(), "error body carries a detail");
    assert_eq!(device_count(&srv.pool).await, 0, "no device row created");
}

/// §11 error shape: a request body without an `application/json`
/// content-type is rejected `415` with the standard JSON error body.
#[tokio::test]
async fn missing_json_content_type_returns_json_error() {
    let srv = spawn_test_server().await;
    let (_u, token) = issue_dev_token(srv.addr, "alice@example.com").await;

    let resp = reqwest::Client::new()
        .post(format!("http://{}/v1/devices/register", srv.addr))
        .bearer_auth(&token)
        .body("plain text, not json")
        .send()
        .await
        .expect("POST /v1/devices/register without JSON content-type");
    assert_eq!(resp.status(), reqwest::StatusCode::UNSUPPORTED_MEDIA_TYPE);
    let body: Value = resp
        .json()
        .await
        .expect("error body is JSON, not plain text");
    assert_eq!(body["error"], "unsupported_media_type");
    assert!(body["detail"].is_string(), "error body carries a detail");
}

/// Dev-endpoint gate: with `dev_endpoints` off, the dev-only bootstrap route
/// is not registered at all (`404`) — the API surface carries no token-issuing
/// endpoint unless the operator opts in via config.
#[tokio::test]
async fn dev_token_endpoint_absent_when_gate_off() {
    let srv = spawn_test_server_with_dev_endpoints(false).await;

    let resp = reqwest::Client::new()
        .post(format!("http://{}/v1/dev/token", srv.addr))
        .json(&json!({"handle": "alice@example.com"}))
        .send()
        .await
        .expect("POST /v1/dev/token with gate off");
    assert_eq!(resp.status(), reqwest::StatusCode::NOT_FOUND);
}

/// §11.1 ownership: a `device_id` already bound to user A cannot be
/// re-registered by user B — `403 {error:"forbidden"}` and the existing
/// binding is untouched.
#[tokio::test]
async fn register_cross_user_reregistration_forbidden() {
    let srv = spawn_test_server().await;
    let (user_a, token_a) = issue_dev_token(srv.addr, "alice@example.com").await;
    let (_user_b, token_b) = issue_dev_token(srv.addr, "bob@example.com").await;
    let device_id = Uuid::new_v4();

    let resp = register_device(srv.addr, &token_a, device_id, "sandbox-token-a", "sandbox").await;
    assert_eq!(resp.status(), reqwest::StatusCode::OK);

    let resp = register_device(srv.addr, &token_b, device_id, "sandbox-token-b", "sandbox").await;
    assert_eq!(resp.status(), reqwest::StatusCode::FORBIDDEN);
    let body: Value = resp.json().await.expect("error response body");
    assert_eq!(body["error"], "forbidden");

    let (owner, stored_token, token_state, _seq) = device_row(&srv.pool, device_id).await;
    assert_eq!(owner, user_a, "binding still belongs to user A");
    assert_eq!(
        stored_token.as_deref(),
        Some("sandbox-token-a"),
        "binding unchanged by the forbidden attempt"
    );
    assert_eq!(token_state, "active");
}

/// §11.1 ownership: ack on a device that was never registered is
/// `403 {error:"forbidden"}`.
#[tokio::test]
async fn ack_unknown_device_forbidden() {
    let srv = spawn_test_server().await;
    let (_u, token) = issue_dev_token(srv.addr, "alice@example.com").await;

    let resp = ack_device(srv.addr, &token, Uuid::new_v4(), 1).await;
    assert_eq!(resp.status(), reqwest::StatusCode::FORBIDDEN);
    let body: Value = resp.json().await.expect("error response body");
    assert_eq!(body["error"], "forbidden");
}

/// §11.1 ownership: unregister on a device that was never registered is
/// `403 {error:"forbidden"}`.
#[tokio::test]
async fn unregister_unknown_device_forbidden() {
    let srv = spawn_test_server().await;
    let (_u, token) = issue_dev_token(srv.addr, "alice@example.com").await;

    let resp = reqwest::Client::new()
        .post(format!("http://{}/v1/devices/unregister", srv.addr))
        .bearer_auth(&token)
        .json(&json!({"device_id": Uuid::new_v4()}))
        .send()
        .await
        .expect("POST /v1/devices/unregister for unknown device");
    assert_eq!(resp.status(), reqwest::StatusCode::FORBIDDEN);
    let body: Value = resp.json().await.expect("error response body");
    assert_eq!(body["error"], "forbidden");
}

/// §11.1 auth: a malformed Authorization scheme (`Token ...` instead of
/// `Bearer ...`) is rejected `401 {error:"unauthorized"}` before any state
/// change.
#[tokio::test]
async fn malformed_authorization_scheme_unauthorized() {
    let srv = spawn_test_server().await;
    let (_u, token) = issue_dev_token(srv.addr, "alice@example.com").await;

    let resp = reqwest::Client::new()
        .post(format!("http://{}/v1/devices/register", srv.addr))
        .header(reqwest::header::AUTHORIZATION, format!("Token {token}"))
        .json(&json!({"device_id": Uuid::new_v4(), "apns_token": "sandbox-token-a", "env": "sandbox"}))
        .send()
        .await
        .expect("POST /v1/devices/register with malformed scheme");
    assert_eq!(resp.status(), reqwest::StatusCode::UNAUTHORIZED);
    let body: Value = resp.json().await.expect("error response body");
    assert_eq!(body["error"], "unauthorized");
    assert_eq!(device_count(&srv.pool).await, 0, "no state change");
}

/// RFC 7235: the bearer auth scheme is case-insensitive — `bearer` / `BEARER`
/// must authenticate exactly like `Bearer`.
#[tokio::test]
async fn bearer_scheme_is_case_insensitive() {
    let srv = spawn_test_server().await;
    let (_u, token) = issue_dev_token(srv.addr, "alice@example.com").await;
    let device_id = Uuid::new_v4();

    for scheme in ["Bearer", "bearer", "BEARER"] {
        let resp = reqwest::Client::new()
            .post(format!("http://{}/v1/devices/register", srv.addr))
            .header(reqwest::header::AUTHORIZATION, format!("{scheme} {token}"))
            .json(
                &json!({"device_id": device_id, "apns_token": "sandbox-token-a", "env": "sandbox"}),
            )
            .send()
            .await
            .expect("POST /v1/devices/register with alternate scheme case");
        assert_eq!(
            resp.status(),
            reqwest::StatusCode::OK,
            "scheme {scheme:?} is accepted"
        );
    }
}

/// Register atomicity: two concurrent registrations for the same `device_id`
/// by the SAME user both succeed idempotently — the ownership-checked upsert
/// is a single statement, so the race can never surface SQLITE_BUSY as a 500.
#[tokio::test]
async fn concurrent_register_same_device_same_user_both_succeed() {
    let srv = spawn_test_server().await;
    let (user_id, token) = issue_dev_token(srv.addr, "alice@example.com").await;

    // Several rounds raise the chance the two requests genuinely overlap.
    for _ in 0..4 {
        let device_id = Uuid::new_v4();
        let (resp_a, resp_b) = tokio::join!(
            register_device(srv.addr, &token, device_id, "sandbox-token-a", "sandbox"),
            register_device(srv.addr, &token, device_id, "sandbox-token-a", "sandbox"),
        );
        assert_eq!(
            resp_a.status(),
            reqwest::StatusCode::OK,
            "same-user race: both succeed, never a 500"
        );
        assert_eq!(
            resp_b.status(),
            reqwest::StatusCode::OK,
            "same-user race: both succeed, never a 500"
        );
        let (owner, ..) = device_row(&srv.pool, device_id).await;
        assert_eq!(owner, user_id, "exactly one binding, owned by the user");
    }
}

/// Register atomicity: two concurrent registrations for the same `device_id`
/// by DIFFERENT users resolve to exactly one `200` (the winner owns the
/// binding) and one `403` — never a 500.
#[tokio::test]
async fn concurrent_register_same_device_different_users_one_forbidden() {
    let srv = spawn_test_server().await;
    let (user_a, token_a) = issue_dev_token(srv.addr, "alice@example.com").await;
    let (user_b, token_b) = issue_dev_token(srv.addr, "bob@example.com").await;

    for _ in 0..4 {
        let device_id = Uuid::new_v4();
        let (resp_a, resp_b) = tokio::join!(
            register_device(srv.addr, &token_a, device_id, "sandbox-token-a", "sandbox"),
            register_device(srv.addr, &token_b, device_id, "sandbox-token-b", "sandbox"),
        );
        let status_a = resp_a.status();
        let status_b = resp_b.status();
        for status in [status_a, status_b] {
            assert_ne!(
                status,
                reqwest::StatusCode::INTERNAL_SERVER_ERROR,
                "cross-user race never surfaces a 500"
            );
        }
        let ok_count = [status_a, status_b]
            .iter()
            .filter(|s| **s == reqwest::StatusCode::OK)
            .count();
        let forbidden_count = [status_a, status_b]
            .iter()
            .filter(|s| **s == reqwest::StatusCode::FORBIDDEN)
            .count();
        assert_eq!(
            (ok_count, forbidden_count),
            (1, 1),
            "exactly one winner (200) and one loser (403); got {status_a} and {status_b}"
        );
        let winner = if status_a == reqwest::StatusCode::OK {
            user_a
        } else {
            user_b
        };
        let (owner, ..) = device_row(&srv.pool, device_id).await;
        assert_eq!(owner, winner, "the 200 winner owns the binding");
    }
}

/// Dev-token race: concurrent `POST /v1/dev/token` calls for the same handle
/// both succeed and resolve to ONE user row (each call issuing its own
/// token) instead of losing the `UNIQUE(handle)` race to a 500.
#[tokio::test]
async fn dev_token_same_handle_concurrent_requests_share_user() {
    let srv = spawn_test_server().await;
    let client = reqwest::Client::new();
    let request = || {
        client
            .post(format!("http://{}/v1/dev/token", srv.addr))
            .json(&json!({"handle": "shared@example.com"}))
            .send()
    };

    let mut first_user: Option<Uuid> = None;
    for _ in 0..4 {
        let (resp_a, resp_b) = tokio::join!(request(), request());
        let resp_a = resp_a.expect("first dev token request");
        let resp_b = resp_b.expect("second dev token request");
        assert_eq!(
            resp_a.status(),
            reqwest::StatusCode::OK,
            "same-handle race: both succeed, never a 500"
        );
        assert_eq!(
            resp_b.status(),
            reqwest::StatusCode::OK,
            "same-handle race: both succeed, never a 500"
        );
        let body_a: Value = resp_a.json().await.expect("first response body");
        let body_b: Value = resp_b.json().await.expect("second response body");
        assert_eq!(
            body_a["user_id"], body_b["user_id"],
            "one user row per handle"
        );
        assert_ne!(
            body_a["token"], body_b["token"],
            "each call issues its own token"
        );
        let user_id = Uuid::parse_str(body_a["user_id"].as_str().expect("user_id is a string"))
            .expect("user_id is a uuid");
        if let Some(first) = first_user {
            assert_eq!(first, user_id, "handle keeps its user across calls");
        } else {
            first_user = Some(user_id);
        }
    }
}
