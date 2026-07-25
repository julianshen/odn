//! Task 3 — device registration API tests (spec §5 registration lifecycle,
//! §11 API shapes, §11.1 auth + idempotency + env-mismatch).
//!
//! Each test runs the in-process app on an ephemeral port against its own
//! temp-file SQLite database (the build_app + ephemeral-port pattern from
//! tests/health.rs), with a stub `TokenEnvValidator` so the env-mismatch
//! rejection path is deterministic (the real APNs-backed validator lands in
//! Task 6).

use std::net::SocketAddr;
use std::sync::Arc;

use imessage_server::{
    api::{
        AppState,
        devices::{TokenEnvValidator, TokenEnvVerdict},
    },
    build_app_with_state, build_pool,
    store::DeviceEnv,
};
use serde_json::{Value, json};
use sqlx::SqlitePool;
use uuid::Uuid;

/// Stub env validator: token strings prefixed `sandbox-` count as sandbox
/// tokens, everything else as production — so a test chooses the verdict via
/// the token string and AC-3.3 can drive the rejection path deterministically.
struct StubEnvValidator;

impl TokenEnvValidator for StubEnvValidator {
    fn validate(&self, apns_token: &str, env: DeviceEnv) -> TokenEnvVerdict {
        let actual = if apns_token.starts_with("sandbox-") {
            DeviceEnv::Sandbox
        } else {
            DeviceEnv::Production
        };
        if actual == env {
            TokenEnvVerdict::Valid
        } else {
            TokenEnvVerdict::Mismatch
        }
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
    let dir = tempfile::tempdir().expect("tempdir");
    let url = format!("sqlite:{}", dir.path().join("test.db").display());
    let pool = build_pool(&url).await.expect("build_pool");
    let state = AppState::new(pool.clone(), Arc::new(StubEnvValidator));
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
