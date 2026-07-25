//! Task 6 — APNs sender and retry/reaper worker tests (spec §3.1, §5.3,
//! §7.2–7.5, §10, §16.1 AC-REG-4, §16.5 AC-SEC-4).
//!
//! * `ac_6_1_410_marks_stale_keeps_rows` — a `410 Unregistered` retires the
//!   device to `stale`, retains its `deliveries` rows, and excludes it from
//!   future fan-out pushes (maps AC-REG-4). Regression: Yes [R].
//! * `ac_6_2_payload_shape_and_collapse_id` — the §7.5 hybrid payload
//!   carries `mutable-content: 1`, the custom `m` coordinates, a `sound`,
//!   and `apns-collapse-id == conversation_id` (§10 backpressure).
//!   Regression: Yes [R].
//! * `ac_6_3_retry_backoff_and_cap` — `429`×2 then `200` ends
//!   `apns_status='delivered'`; persistent `500`s stop at the retry cap and
//!   end `apns_status='failed'` with the row retained. Regression: Yes [R].
//! * `payload_truncates_at_4kb_boundary` — the deterministic §8.2 truncation
//!   hook at exactly/over the 4 KB APNs limit.
//! * `ac_sec_4_env_routing_matches_device_env` — each device token is pushed
//!   to the APNs host matching its registered `env` (spec §7.2).
//!
//! Test seam (documented in `apns::sender`): the production sender speaks
//! HTTP/2 to APNs over TLS negotiated via ALPN. The stub here is a local
//! axum server on cleartext HTTP/1.1 — `ApnsPushSender::with_parts` takes a
//! prebuilt `reqwest::Client` and per-env base URLs, so tests point both
//! environments at the stub without any TLS/h2 dance. The provider JWT is
//! signed with a throwaway P-256 key generated per run (same pattern as
//! tests/apns_auth.rs); no key material is ever committed.

use std::collections::VecDeque;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use axum::{
    Json, Router,
    extract::State,
    http::{HeaderMap, StatusCode},
    routing::any,
};
use imessage_server::{
    api::{AppState, devices::DevAllowAllEnvValidator},
    apns::{
        PushOutcome, PushSender,
        auth::ApnsAuth,
        payload::{APNS_PAYLOAD_LIMIT, build_payload},
        sender::ApnsPushSender,
    },
    build_app_with_state, build_pool,
    store::{self, Delivery, DeviceEnv, Message},
    worker::reaper::RetryPolicy,
};
use p256::SecretKey;
use p256::pkcs8::{EncodePrivateKey, LineEnding};
use serde_json::{Value, json};
use sqlx::SqlitePool;
use time::OffsetDateTime;
use uuid::Uuid;

const TEST_TOPIC: &str = "com.example.imessage-replica";
const TEST_KEY_ID: &str = "TESTKEYID1";
const TEST_TEAM_ID: &str = "TEAMID12345";

// ── Throwaway ES256 key (same pattern as tests/apns_auth.rs) ─────────────

fn generate_test_key_pem() -> String {
    let secret = SecretKey::random(&mut rand::rngs::OsRng);
    secret
        .to_pkcs8_pem(LineEnding::LF)
        .expect("pkcs8 pem encode")
        .to_string()
}

// ── Stub APNs server ──────────────────────────────────────────────────────

/// One request the stub captured, verbatim.
#[derive(Clone)]
struct CapturedRequest {
    path: String,
    headers: HeaderMap,
    body: Value,
}

/// A scripted fake APNs: records every request and answers with the next
/// scripted `(status, body)`; once the script is exhausted it answers
/// `200 {}` (the default).
#[derive(Clone, Default)]
struct StubApns {
    captured: Arc<Mutex<Vec<CapturedRequest>>>,
    script: Arc<Mutex<VecDeque<(u16, Value)>>>,
}

impl StubApns {
    fn request_count(&self) -> usize {
        self.captured.lock().expect("captured mutex").len()
    }

    fn captured(&self) -> Vec<CapturedRequest> {
        self.captured.lock().expect("captured mutex").clone()
    }
}

async fn stub_handler(
    State(stub): State<StubApns>,
    request: axum::extract::Request,
) -> (StatusCode, Json<Value>) {
    let (parts, body) = request.into_parts();
    let bytes = axum::body::to_bytes(body, 1 << 20)
        .await
        .expect("read request body");
    let body_json: Value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    stub.captured
        .lock()
        .expect("captured mutex")
        .push(CapturedRequest {
            path: parts.uri.path().to_owned(),
            headers: parts.headers,
            body: body_json,
        });
    let (status, body) = stub
        .script
        .lock()
        .expect("script mutex")
        .pop_front()
        .unwrap_or((200, json!({})));
    (
        StatusCode::from_u16(status).expect("scripted status is valid"),
        Json(body),
    )
}

/// Spawn the stub on an ephemeral port; returns its address and the shared
/// capture/script handle.
async fn spawn_stub(script: Vec<(u16, Value)>) -> (SocketAddr, StubApns) {
    let stub = StubApns {
        captured: Arc::new(Mutex::new(Vec::new())),
        script: Arc::new(Mutex::new(VecDeque::from(script))),
    };
    let app = Router::new()
        .fallback(any(stub_handler))
        .with_state(stub.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind ephemeral port");
    let addr = listener.local_addr().expect("local addr");
    tokio::spawn(async move {
        axum::serve(listener, app).await.expect("serve stub apns");
    });
    (addr, stub)
}

// ── App server wired to the real sender ───────────────────────────────────

/// The in-process app under test (per-test temp-file SQLite, real
/// [`ApnsPushSender`] pointed at the stub).
struct TestServer {
    addr: SocketAddr,
    pool: SqlitePool,
    // Keeps the temp directory (and the db file in it) alive until drop.
    _dir: tempfile::TempDir,
}

async fn spawn_test_server(
    key_pem: &str,
    sandbox_base_url: &str,
    production_base_url: &str,
    retry: RetryPolicy,
) -> TestServer {
    let dir = tempfile::tempdir().expect("tempdir");
    let url = format!("sqlite:{}", dir.path().join("test.db").display());
    let pool = build_pool(&url).await.expect("build_pool");
    let auth =
        ApnsAuth::new(key_pem.as_bytes(), TEST_KEY_ID, TEST_TEAM_ID).expect("throwaway key parses");
    let sender = ApnsPushSender::with_parts(
        auth,
        pool.clone(),
        TEST_TOPIC,
        // Cleartext HTTP/1.1 client for the local stub (the documented test
        // seam — production's `new` builds the default TLS client instead).
        reqwest::Client::new(),
        sandbox_base_url,
        production_base_url,
    );
    // The dev token bootstrap is exercised by the fixtures, so the gate is
    // opted in explicitly (production default is OFF — see main.rs). The
    // retry policy is injected with zero delays so retry tests run fast.
    let state = AppState::new(
        pool.clone(),
        Arc::new(DevAllowAllEnvValidator),
        Arc::new(sender),
        true,
    )
    .with_retry_policy(retry);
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

// ── Fixtures (same pattern as tests/api_messages.rs) ──────────────────────

async fn issue_dev_token(addr: SocketAddr, handle: &str) -> (Uuid, String) {
    let resp = reqwest::Client::new()
        .post(format!("http://{addr}/v1/dev/token"))
        .json(&json!({"handle": handle}))
        .send()
        .await
        .expect("POST /v1/dev/token");
    assert_eq!(resp.status(), reqwest::StatusCode::OK);
    let body: Value = resp.json().await.expect("dev token response body");
    let user_id = Uuid::parse_str(body["user_id"].as_str().expect("user_id is a string"))
        .expect("user_id is a uuid");
    let token = body["token"]
        .as_str()
        .expect("token is a string")
        .to_owned();
    (user_id, token)
}

async fn register_device(
    addr: SocketAddr,
    token: &str,
    device_id: Uuid,
    apns_token: &str,
    env: &str,
) {
    let resp = reqwest::Client::new()
        .post(format!("http://{addr}/v1/devices/register"))
        .bearer_auth(token)
        .json(&json!({"device_id": device_id, "apns_token": apns_token, "env": env}))
        .send()
        .await
        .expect("POST /v1/devices/register");
    assert_eq!(resp.status(), reqwest::StatusCode::OK);
}

async fn send_message(
    addr: SocketAddr,
    token: &str,
    message_id: Uuid,
    conversation_id: Uuid,
    body: &str,
) -> reqwest::Response {
    reqwest::Client::new()
        .post(format!("http://{addr}/v1/messages"))
        .bearer_auth(token)
        .json(&json!({
            "message_id": message_id,
            "conversation_id": conversation_id,
            "body": body,
            "sent_at": "2025-01-01T12:00:00Z",
        }))
        .send()
        .await
        .expect("POST /v1/messages")
}

async fn create_conversation(pool: &SqlitePool, conversation_id: Uuid, member_ids: &[Uuid]) {
    sqlx::query("INSERT INTO conversations (conversation_id, created_at) VALUES (?, ?)")
        .bind(conversation_id)
        .bind(OffsetDateTime::now_utc())
        .execute(pool)
        .await
        .expect("insert conversation");
    for member_id in member_ids {
        sqlx::query("INSERT INTO conversation_members (conversation_id, user_id) VALUES (?, ?)")
            .bind(conversation_id)
            .bind(member_id)
            .execute(pool)
            .await
            .expect("insert conversation member");
    }
}

/// `(recipient_device_id, seq, apns_status)` for one message's deliveries.
async fn deliveries_of(pool: &SqlitePool, message_id: Uuid) -> Vec<(Uuid, i64, Option<String>)> {
    sqlx::query_as(
        "SELECT recipient_device_id, seq, apns_status FROM deliveries WHERE message_id = ?",
    )
    .bind(message_id)
    .fetch_all(pool)
    .await
    .expect("fetch deliveries")
}

async fn token_state_of(pool: &SqlitePool, device_id: Uuid) -> String {
    sqlx::query_scalar("SELECT token_state FROM devices WHERE device_id = ?")
        .bind(device_id)
        .fetch_one(pool)
        .await
        .expect("fetch token_state")
}

// ── AC-6.1 ────────────────────────────────────────────────────────────────

/// AC-6.1 — *Given* a device with `token_state='active'` and a stub APNs
/// returning `410 Unregistered`, *when* a push is attempted, *then* the
/// device becomes `token_state='stale'`, its `deliveries` rows are
/// retained, and no further pushes are attempted to it (maps §16.1
/// AC-REG-4). Regression: Yes [R].
#[tokio::test]
async fn ac_6_1_410_marks_stale_keeps_rows() {
    let key_pem = generate_test_key_pem();
    let (stub_addr, stub) = spawn_stub(vec![(410, json!({"reason": "Unregistered"}))]).await;
    let base = format!("http://{stub_addr}");
    let srv = spawn_test_server(&key_pem, &base, &base, RetryPolicy::without_delays(5)).await;

    let (user, token) = issue_dev_token(srv.addr, "alice@example.com").await;
    let device = Uuid::new_v4();
    register_device(srv.addr, &token, device, "sandbox-token-a", "sandbox").await;
    let conversation_id = Uuid::new_v4();
    create_conversation(&srv.pool, conversation_id, &[user]).await;

    // First send → the push hits the stub → 410 Unregistered.
    let first_id = Uuid::new_v4();
    let resp = send_message(srv.addr, &token, first_id, conversation_id, "hello").await;
    assert_eq!(resp.status(), reqwest::StatusCode::ACCEPTED);
    assert_eq!(
        stub.request_count(),
        1,
        "exactly one push attempt (410 is terminal — no retry)"
    );

    // The device is retired to stale (spec §5.3)...
    assert_eq!(
        token_state_of(&srv.pool, device).await,
        "stale",
        "410 Unregistered marks the device stale"
    );
    // ...its delivery row is RETAINED (AC-DEL-2 backstop) and records the
    // outcome...
    assert_eq!(
        deliveries_of(&srv.pool, first_id).await,
        vec![(device, 1, Some("unregistered".to_owned()))],
        "deliveries row retained with the unregistered outcome"
    );

    // ...and a subsequent message attempts no push to the stale device,
    // though its fan-out row is still created for catch-up sync.
    let second_id = Uuid::new_v4();
    let resp = send_message(srv.addr, &token, second_id, conversation_id, "again").await;
    assert_eq!(resp.status(), reqwest::StatusCode::ACCEPTED);
    assert_eq!(
        stub.request_count(),
        1,
        "no push attempted to the stale device (AC-REG-4)"
    );
    assert_eq!(
        deliveries_of(&srv.pool, second_id).await,
        vec![(device, 2, None)],
        "stale device still gets its delivery row; no push outcome recorded"
    );
}

// ── AC-6.2 ────────────────────────────────────────────────────────────────

/// AC-6.2 — *Given* a message in conversation C, *when* the payload is
/// built and sent, *then* it contains `mutable-content:1`,
/// `m.message_id`/`m.conversation_id`/`m.seq`, a `sound` value, and
/// `apns-collapse-id == C` — captured at the stub. Regression: Yes [R].
#[tokio::test]
async fn ac_6_2_payload_shape_and_collapse_id() {
    let key_pem = generate_test_key_pem();
    let (stub_addr, stub) = spawn_stub(vec![]).await; // default 200 {}
    let base = format!("http://{stub_addr}");
    let srv = spawn_test_server(&key_pem, &base, &base, RetryPolicy::without_delays(5)).await;

    let (user, token) = issue_dev_token(srv.addr, "alice@example.com").await;
    let device = Uuid::new_v4();
    register_device(srv.addr, &token, device, "sandbox-token-a", "sandbox").await;
    let conversation_id = Uuid::new_v4();
    create_conversation(&srv.pool, conversation_id, &[user]).await;

    let message_id = Uuid::new_v4();
    let resp = send_message(
        srv.addr,
        &token,
        message_id,
        conversation_id,
        "See you at 6",
    )
    .await;
    assert_eq!(resp.status(), reqwest::StatusCode::ACCEPTED);

    let captured = stub.captured();
    assert_eq!(captured.len(), 1, "one push reached the stub");
    let req = &captured[0];

    // Request line + headers (spec §7.3).
    assert_eq!(req.path, "/3/device/sandbox-token-a");
    let header = |name: &str| {
        req.headers
            .get(name)
            .unwrap_or_else(|| panic!("{name} header present"))
            .to_str()
            .expect("header is ascii")
            .to_owned()
    };
    assert_eq!(
        header("apns-collapse-id"),
        conversation_id.to_string(),
        "collapse id groups the burst by conversation (§10 backpressure)"
    );
    // reqwest canonicalizes the scheme as "Bearer"; §7.1's "bearer" is the
    // same scheme — HTTP auth schemes are case-insensitive.
    assert!(
        header("authorization")
            .to_ascii_lowercase()
            .starts_with("bearer "),
        "provider JWT bearer header present"
    );
    assert_eq!(header("apns-topic"), TEST_TOPIC);
    assert_eq!(header("apns-push-type"), "alert");
    assert_eq!(header("apns-priority"), "10");
    assert_eq!(header("apns-id"), message_id.to_string());
    let expiration: u64 = header("apns-expiration")
        .parse()
        .expect("apns-expiration is a unix timestamp");
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("system clock before epoch")
        .as_secs();
    assert!(
        expiration > now && expiration <= now + 25 * 3600,
        "apns-expiration is a real near-future deadline (got {expiration}, now {now})"
    );

    // Payload body (spec §7.5 hybrid).
    let body = &req.body;
    assert_eq!(body["aps"]["mutable-content"], json!(1));
    assert_eq!(body["aps"]["sound"], json!("default"));
    assert_eq!(body["aps"]["alert"]["title"], json!("alice@example.com"));
    assert_eq!(body["aps"]["alert"]["body"], json!("See you at 6"));
    assert_eq!(body["m"]["message_id"], json!(message_id.to_string()));
    assert_eq!(
        body["m"]["conversation_id"],
        json!(conversation_id.to_string())
    );
    assert_eq!(body["m"]["seq"], json!(1));
    assert_eq!(body["m"]["sender_handle"], json!("alice@example.com"));
    assert_eq!(body["m"]["truncated"], json!(false));

    assert_eq!(
        deliveries_of(&srv.pool, message_id).await,
        vec![(device, 1, Some("delivered".to_owned()))],
        "200 maps to apns_status='delivered'"
    );
}

// ── AC-6.3 ────────────────────────────────────────────────────────────────

/// AC-6.3 — *Given* the stub returns `429` twice then `200`, *when* the
/// sender runs, *then* it retries with backoff and the delivery ends
/// `apns_status='delivered'`; *given* persistent `500`s, *then* retries
/// stop at the cap (5 attempts) and the delivery ends `apns_status='failed'`
/// with the row retained. Regression: Yes [R]. (Backoff delays are injected
/// as zero via `RetryPolicy::without_delays` — the policy itself is
/// exercised in `worker::reaper` unit tests.)
#[tokio::test]
async fn ac_6_3_retry_backoff_and_cap() {
    let key_pem = generate_test_key_pem();

    // Case 1: 429, 429, 200 → delivered on the third attempt.
    let (stub_addr, stub) = spawn_stub(vec![
        (429, json!({"reason": "TooManyRequests"})),
        (429, json!({"reason": "TooManyRequests"})),
        (200, json!({})),
    ])
    .await;
    let base = format!("http://{stub_addr}");
    let srv = spawn_test_server(&key_pem, &base, &base, RetryPolicy::without_delays(5)).await;
    let (user, token) = issue_dev_token(srv.addr, "alice@example.com").await;
    let device = Uuid::new_v4();
    register_device(srv.addr, &token, device, "sandbox-token-a", "sandbox").await;
    let conversation_id = Uuid::new_v4();
    create_conversation(&srv.pool, conversation_id, &[user]).await;

    let message_id = Uuid::new_v4();
    let resp = send_message(srv.addr, &token, message_id, conversation_id, "retry me").await;
    assert_eq!(resp.status(), reqwest::StatusCode::ACCEPTED);
    assert_eq!(
        stub.request_count(),
        3,
        "transient failures are retried until the 200"
    );
    assert_eq!(
        deliveries_of(&srv.pool, message_id).await,
        vec![(device, 1, Some("delivered".to_owned()))],
        "final outcome after retries is delivered"
    );

    // Case 2: persistent 500 → exactly 5 attempts, apns_status='failed',
    // delivery row retained.
    let (stub_addr2, stub2) = spawn_stub(vec![
        (500, json!({"reason": "InternalServerError"})),
        (500, json!({"reason": "InternalServerError"})),
        (500, json!({"reason": "InternalServerError"})),
        (500, json!({"reason": "InternalServerError"})),
        (500, json!({"reason": "InternalServerError"})),
    ])
    .await;
    let base2 = format!("http://{stub_addr2}");
    let srv2 = spawn_test_server(&key_pem, &base2, &base2, RetryPolicy::without_delays(5)).await;
    let (user2, token2) = issue_dev_token(srv2.addr, "alice@example.com").await;
    let device2 = Uuid::new_v4();
    register_device(srv2.addr, &token2, device2, "sandbox-token-b", "sandbox").await;
    let conversation_id2 = Uuid::new_v4();
    create_conversation(&srv2.pool, conversation_id2, &[user2]).await;

    let message_id2 = Uuid::new_v4();
    let resp = send_message(
        srv2.addr,
        &token2,
        message_id2,
        conversation_id2,
        "never delivered",
    )
    .await;
    assert_eq!(resp.status(), reqwest::StatusCode::ACCEPTED);
    // If a 6th attempt happened it would hit the stub's default 200 and
    // flip the status to delivered — count and status together pin the cap.
    assert_eq!(
        stub2.request_count(),
        5,
        "retries stop at the cap (max 5 attempts)"
    );
    assert_eq!(
        deliveries_of(&srv2.pool, message_id2).await,
        vec![(device2, 1, Some("failed".to_owned()))],
        "exhausted retries end apns_status='failed'; the row is retained"
    );
}

// ── Truncation boundary (spec §7.5 4 KB limit, §8.2 hook) ─────────────────

/// The deterministic truncation function: a payload serialized to exactly
/// 4096 bytes is sent whole; at exactly 4097 `m.truncated` flips AND the
/// alert body is a strictly shorter preview (even though flipping
/// `truncated` alone would have saved the one overflowing byte —
/// `truncated: true` must always mean content was dropped, §8.2). Multibyte
/// UTF-8 at the cut point is never split.
#[test]
fn payload_truncates_at_4kb_boundary() {
    let message_id = Uuid::new_v4();
    let conversation_id = Uuid::new_v4();
    let sender_user_id = Uuid::new_v4();
    let handle = "alice@example.com";
    let fixtures = |body: String| {
        let delivery = Delivery {
            message_id,
            recipient_device_id: Uuid::new_v4(),
            seq: 42,
            apns_status: None,
            delivered_at: None,
            read_at: None,
        };
        let now = OffsetDateTime::now_utc();
        let message = Message {
            message_id,
            conversation_id,
            sender_user_id,
            body,
            sent_at: now,
            received_at: now,
        };
        (delivery, message)
    };

    // Measure the fixed serialized overhead (everything except the alert
    // body) with an empty body; 'a' serializes to exactly one byte.
    let (d0, m0) = fixtures(String::new());
    let probe = build_payload(&d0, &m0, handle, None);
    let overhead = serde_json::to_vec(&probe).expect("serialize probe").len();
    let exact = APNS_PAYLOAD_LIMIT - overhead;

    // Exactly 4096 bytes: fits, NOT truncated.
    let (d1, m1) = fixtures("a".repeat(exact));
    let fit = build_payload(&d1, &m1, handle, None);
    assert!(!fit.m.truncated, "a payload at exactly 4 KB is sent whole");
    assert_eq!(
        serde_json::to_vec(&fit).expect("serialize fit").len(),
        APNS_PAYLOAD_LIMIT
    );
    assert_eq!(fit.aps.alert.body.len(), exact);

    // Exactly 4097 bytes — one over: truncated, and the alert body is a
    // STRICTLY shorter preview even though flipping `truncated` (false →
    // true saves one serialized byte) would alone bring the full body back
    // to 4096.
    let (d2, m2) = fixtures("a".repeat(exact + 1));
    let over = build_payload(&d2, &m2, handle, None);
    assert!(over.m.truncated, "one byte over the limit sets m.truncated");
    assert!(
        serde_json::to_vec(&over).expect("serialize over").len() <= APNS_PAYLOAD_LIMIT,
        "truncated payload fits the 4 KB budget"
    );
    assert!(
        over.aps.alert.body.len() < exact + 1,
        "truncated:true must mean a strictly shortened preview (§8.2)"
    );
    assert_eq!(over.m.message_id, message_id);
    assert_eq!(over.m.conversation_id, conversation_id);
    assert_eq!(
        over.m.seq, 42,
        "seq survives truncation (NSE refetches by it)"
    );

    // Multibyte UTF-8 straddling the cut point: never split a code point.
    let (d3, m3) = fixtures("é".repeat(exact)); // 2 bytes each → 2·exact bytes
    let multi = build_payload(&d3, &m3, handle, None);
    assert!(multi.m.truncated);
    assert!(multi.aps.alert.body.len() < m3.body.len());
    assert!(
        serde_json::to_vec(&multi).expect("serialize multi").len() <= APNS_PAYLOAD_LIMIT,
        "multibyte truncation still fits the budget"
    );
}

// ── AC-SEC-4 env routing (spec §7.2) ──────────────────────────────────────

/// Each device token is pushed to the APNs host matching the `env` fixed at
/// registration: `sandbox` → the sandbox base URL, `production` → the
/// production base URL (here: two separate stubs).
#[tokio::test]
async fn ac_sec_4_env_routing_matches_device_env() {
    let key_pem = generate_test_key_pem();
    let (sandbox_addr, sandbox_stub) = spawn_stub(vec![]).await;
    let (prod_addr, prod_stub) = spawn_stub(vec![]).await;
    let sandbox_base = format!("http://{sandbox_addr}");
    let prod_base = format!("http://{prod_addr}");
    let srv = spawn_test_server(
        &key_pem,
        &sandbox_base,
        &prod_base,
        RetryPolicy::without_delays(5),
    )
    .await;

    let (user, token) = issue_dev_token(srv.addr, "alice@example.com").await;
    let sandbox_device = Uuid::new_v4();
    let prod_device = Uuid::new_v4();
    register_device(srv.addr, &token, sandbox_device, "sandbox-token", "sandbox").await;
    register_device(srv.addr, &token, prod_device, "prod-token", "production").await;
    let conversation_id = Uuid::new_v4();
    create_conversation(&srv.pool, conversation_id, &[user]).await;

    let message_id = Uuid::new_v4();
    let resp = send_message(srv.addr, &token, message_id, conversation_id, "routed").await;
    assert_eq!(resp.status(), reqwest::StatusCode::ACCEPTED);

    assert_eq!(
        sandbox_stub.request_count(),
        1,
        "sandbox device pushed to the sandbox host"
    );
    assert_eq!(
        prod_stub.request_count(),
        1,
        "production device pushed to the production host"
    );
    assert_eq!(sandbox_stub.captured()[0].path, "/3/device/sandbox-token");
    assert_eq!(prod_stub.captured()[0].path, "/3/device/prod-token");
}

/// A transport error must not carry the APNs device token in its reason:
/// reqwest includes request URLs in its `Display` output by default, while
/// this path is logged by the retry worker (§13 key/token hygiene).
#[tokio::test]
async fn transport_failure_reason_redacts_device_token() {
    let dir = tempfile::tempdir().expect("tempdir");
    let pool = build_pool(&format!("sqlite:{}", dir.path().join("test.db").display()))
        .await
        .expect("build_pool");
    let user_id = Uuid::new_v4();
    let device_id = Uuid::new_v4();
    let apns_token = "distinctive-device-token-that-must-not-leak";
    sqlx::query("INSERT INTO users (user_id, handle, created_at) VALUES (?, ?, ?)")
        .bind(user_id)
        .bind("alice@example.com")
        .bind(OffsetDateTime::now_utc())
        .execute(&pool)
        .await
        .expect("insert user");
    let mut tx = pool.begin().await.expect("begin transaction");
    store::upsert_device_binding(&mut tx, user_id, device_id, apns_token, DeviceEnv::Sandbox)
        .await
        .expect("register device");
    tx.commit().await.expect("commit device");

    let auth = ApnsAuth::new(
        generate_test_key_pem().as_bytes(),
        TEST_KEY_ID,
        TEST_TEAM_ID,
    )
    .expect("throwaway key parses");
    // Port zero is a valid URL but never a connectable destination, so this
    // induces a transport error without relying on a race-prone closed port.
    let unavailable_base = "http://127.0.0.1:0";
    let sender = ApnsPushSender::with_parts(
        auth,
        pool,
        TEST_TOPIC,
        reqwest::Client::new(),
        unavailable_base,
        unavailable_base,
    );
    let message_id = Uuid::new_v4();
    let message = Message {
        message_id,
        conversation_id: Uuid::new_v4(),
        sender_user_id: user_id,
        body: "transport failure".to_owned(),
        sent_at: OffsetDateTime::now_utc(),
        received_at: OffsetDateTime::now_utc(),
    };
    let delivery = Delivery {
        message_id,
        recipient_device_id: device_id,
        seq: 1,
        apns_status: None,
        delivered_at: None,
        read_at: None,
    };

    let outcome = sender.send(&delivery, &message).await;
    let PushOutcome::TemporaryFailure(reason) = outcome else {
        panic!("expected transport failure, got {outcome:?}");
    };
    assert!(
        !reason.contains(apns_token),
        "device token leaked into transport error: {reason}"
    );
}
