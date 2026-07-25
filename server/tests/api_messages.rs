//! Task 4 — message send path tests (`POST /v1/messages`: spec §6 send
//! flow, §4.1 persist-before-push invariant, §11.1 idempotency + auth).
//!
//! The harness mirrors tests/api_devices.rs: the in-process app on an
//! ephemeral port against a per-test temp-file SQLite database, driven over
//! real HTTP via reqwest. The push sender is a [`FakePushSender`] handle
//! the test keeps, so it can assert exactly which deliveries were pushed.
//! Conversations/memberships have no HTTP endpoint yet, so fixtures create
//! them with raw SQL (same pattern as tests/store.rs).

use std::net::SocketAddr;
use std::sync::Arc;

use imessage_server::{
    api::{AppState, devices::DevAllowAllEnvValidator},
    apns::FakePushSender,
    build_app_with_state, build_pool,
};
use serde_json::{Value, json};
use sqlx::SqlitePool;
use time::OffsetDateTime;
use time::format_description::well_known::Rfc3339;
use uuid::Uuid;

/// A running in-process server, its database pool for direct assertions,
/// and the fake push sender for invocation assertions.
struct TestServer {
    addr: SocketAddr,
    pool: SqlitePool,
    push: Arc<FakePushSender>,
    // Kept so the temp directory (and the db file in it) lives until the
    // test ends.
    _dir: tempfile::TempDir,
}

async fn spawn_test_server() -> TestServer {
    let dir = tempfile::tempdir().expect("tempdir");
    let url = format!("sqlite:{}", dir.path().join("test.db").display());
    let pool = build_pool(&url).await.expect("build_pool");
    let push = Arc::new(FakePushSender::default());
    // The send path tests exercise the dev token bootstrap, so they opt the
    // gate in explicitly (production default is OFF — see main.rs).
    let state = AppState::new(
        pool.clone(),
        Arc::new(DevAllowAllEnvValidator),
        push.clone(),
        true,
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
        push,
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
async fn register_device(addr: SocketAddr, token: &str, device_id: Uuid, apns_token: &str) {
    let resp = reqwest::Client::new()
        .post(format!("http://{addr}/v1/devices/register"))
        .bearer_auth(token)
        .json(&json!({"device_id": device_id, "apns_token": apns_token, "env": "sandbox"}))
        .send()
        .await
        .expect("POST /v1/devices/register");
    assert_eq!(
        resp.status(),
        reqwest::StatusCode::OK,
        "device registration succeeds"
    );
}

/// Helper: `POST /v1/messages` as the bearer token's user.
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

/// Fixture: a conversation with the given members (raw SQL — no endpoint
/// exists yet for conversation management).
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

async fn row_count(pool: &SqlitePool, table: &str) -> i64 {
    let (count,): (i64,) = sqlx::query_as(&format!("SELECT COUNT(*) FROM {table}"))
        .fetch_one(pool)
        .await
        .expect("count rows");
    count
}

/// `received_at` of the persisted `messages` row.
async fn message_received_at(pool: &SqlitePool, message_id: Uuid) -> OffsetDateTime {
    sqlx::query_scalar("SELECT received_at FROM messages WHERE message_id = ?")
        .bind(message_id)
        .fetch_one(pool)
        .await
        .expect("fetch messages.received_at")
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

/// `(message_id, seq)` invocations recorded by the fake sender.
fn fake_sent(push: &FakePushSender) -> Vec<(Uuid, i64)> {
    push.sent.lock().expect("fake sent mutex").clone()
}

/// AC-4.1 — Given a conversation with a recipient device, when
/// `POST /v1/messages` returns `202`, then a `messages` row AND one
/// `deliveries` row per recipient device (each with an assigned `seq`)
/// already exist, and the fake sender was invoked *after* persistence —
/// proven by the fake recording exactly the seq values committed in
/// `deliveries` (maps AC-DEL-1 persist-before-push).
#[tokio::test]
async fn ac_4_1_persist_before_push() {
    let srv = spawn_test_server().await;
    let (user_a, token_a) = issue_dev_token(srv.addr, "alice@example.com").await;
    let (user_b, _token_b) = issue_dev_token(srv.addr, "bob@example.com").await;
    let device_a = Uuid::new_v4();
    let device_b = Uuid::new_v4();
    register_device(srv.addr, &token_a, device_a, "sandbox-token-a").await;
    register_device(srv.addr, &_token_b, device_b, "sandbox-token-b").await;
    let conversation_id = Uuid::new_v4();
    create_conversation(&srv.pool, conversation_id, &[user_a, user_b]).await;

    let message_id = Uuid::new_v4();
    let resp = send_message(srv.addr, &token_a, message_id, conversation_id, "hello bob").await;
    assert_eq!(resp.status(), reqwest::StatusCode::ACCEPTED);
    let body: Value = resp.json().await.expect("send response body");
    let response_received_at = OffsetDateTime::parse(
        body["received_at"]
            .as_str()
            .expect("received_at is a string"),
        &Rfc3339,
    )
    .expect("received_at is RFC3339");

    // The durability commit point (spec §6 step 3): the message row exists
    // and the response's received_at is the persisted server timestamp.
    assert_eq!(
        message_received_at(&srv.pool, message_id).await,
        response_received_at,
        "response received_at is the persisted messages.received_at"
    );

    // One deliveries row per recipient device. The §11 send contract
    // carries no sender device_id, so the fan-out covers every member's
    // devices — including the sender's own (see api/messages.rs docs);
    // here: the sender's device and the recipient's device, each with its
    // own fresh seq 1.
    let mut deliveries = deliveries_of(&srv.pool, message_id).await;
    deliveries.sort();
    let mut expected = vec![
        (device_a, 1, Some("delivered".to_owned())),
        (device_b, 1, Some("delivered".to_owned())),
    ];
    expected.sort();
    assert_eq!(
        deliveries, expected,
        "one delivery row per member device, each with seq and the recorded push outcome"
    );

    // Persist-before-push: the fake was invoked once per active-device
    // delivery, and every (message_id, seq) it saw is a seq committed in
    // `deliveries` — seqs are allocated inside the persist transaction, so
    // the push could only observe them after the commit.
    let mut sent = fake_sent(&srv.push);
    sent.sort();
    let mut committed: Vec<(Uuid, i64)> = deliveries
        .iter()
        .map(|(_, seq, _)| (message_id, *seq))
        .collect();
    committed.sort();
    assert_eq!(
        sent, committed,
        "fake recorded exactly the seqs committed in deliveries (push ran after persist)"
    );
}

/// AC-4.2 — Given the sender retries `POST /v1/messages` with the same
/// `message_id`, when the server processes the retry, then no second
/// message/delivery row is created, the fake sender is NOT invoked again,
/// and the original `received_at` is returned (maps AC-DEL-5).
#[tokio::test]
async fn ac_4_2_idempotent_send() {
    let srv = spawn_test_server().await;
    let (user_a, token_a) = issue_dev_token(srv.addr, "alice@example.com").await;
    let device_a = Uuid::new_v4();
    register_device(srv.addr, &token_a, device_a, "sandbox-token-a").await;
    let conversation_id = Uuid::new_v4();
    create_conversation(&srv.pool, conversation_id, &[user_a]).await;

    let message_id = Uuid::new_v4();
    let resp = send_message(srv.addr, &token_a, message_id, conversation_id, "hello").await;
    assert_eq!(resp.status(), reqwest::StatusCode::ACCEPTED);
    let first: Value = resp.json().await.expect("first send body");
    assert_eq!(
        fake_sent(&srv.push).len(),
        1,
        "first send pushes the sender's device delivery"
    );

    // Retry after a flaky network: same message_id, same payload.
    let resp = send_message(srv.addr, &token_a, message_id, conversation_id, "hello").await;
    assert_eq!(
        resp.status(),
        reqwest::StatusCode::ACCEPTED,
        "retry is still accepted"
    );
    let second: Value = resp.json().await.expect("retry body");
    assert_eq!(
        first["received_at"], second["received_at"],
        "retry returns the original received_at"
    );

    assert_eq!(
        row_count(&srv.pool, "messages").await,
        1,
        "no second messages row"
    );
    assert_eq!(
        row_count(&srv.pool, "deliveries").await,
        1,
        "no second deliveries row"
    );
    assert_eq!(
        fake_sent(&srv.push).len(),
        1,
        "fake sender NOT invoked again on retry"
    );
}

/// AC-4.3 — Given a recipient device with `token_state='stale'`, when a
/// message is sent, then the delivery row is still created (catch-up sync
/// serves it later) and no push is attempted to the stale device (maps
/// AC-DEL-2 / AC-REG-4 interaction).
#[tokio::test]
async fn ac_4_3_stale_device_gets_row_no_push() {
    let srv = spawn_test_server().await;
    let (user_a, token_a) = issue_dev_token(srv.addr, "alice@example.com").await;
    let device_active = Uuid::new_v4();
    register_device(srv.addr, &token_a, device_active, "sandbox-token-a").await;
    let conversation_id = Uuid::new_v4();
    create_conversation(&srv.pool, conversation_id, &[user_a]).await;

    // Advance the active device's seq stream ahead of the stale one so the
    // two devices' seqs are distinguishable for this message.
    let first_id = Uuid::new_v4();
    let resp = send_message(srv.addr, &token_a, first_id, conversation_id, "first").await;
    assert_eq!(resp.status(), reqwest::StatusCode::ACCEPTED);

    // A second device of the same user goes stale (410 handled elsewhere).
    let device_stale = Uuid::new_v4();
    register_device(srv.addr, &token_a, device_stale, "sandbox-token-stale").await;
    sqlx::query("UPDATE devices SET token_state = 'stale' WHERE device_id = ?")
        .bind(device_stale)
        .execute(&srv.pool)
        .await
        .expect("mark device stale");

    let message_id = Uuid::new_v4();
    let resp = send_message(srv.addr, &token_a, message_id, conversation_id, "second").await;
    assert_eq!(resp.status(), reqwest::StatusCode::ACCEPTED);

    // BOTH devices get a deliveries row — the stale device's row waits for
    // catch-up (spec §5.3, AC-DEL-2). Both devices are at seq 2: registration
    // backfilled the first message into the new device's stream (AC-REG-6).
    let mut deliveries = deliveries_of(&srv.pool, message_id).await;
    deliveries.sort();
    let mut expected = vec![
        (device_active, 2, Some("delivered".to_owned())),
        (device_stale, 2, None),
    ];
    expected.sort();
    assert_eq!(
        deliveries, expected,
        "stale device still gets its delivery row; no push outcome recorded for it"
    );

    // The fake was invoked only for the ACTIVE device's delivery of this
    // message: exactly (message_id, seq 2), never (message_id, seq 1).
    let sent_for_message: Vec<(Uuid, i64)> = fake_sent(&srv.push)
        .into_iter()
        .filter(|(mid, _)| *mid == message_id)
        .collect();
    assert_eq!(
        sent_for_message,
        vec![(message_id, 2)],
        "no push attempted to the stale device"
    );
}

/// Supporting (§11.1): a sender who is not a member of the conversation is
/// rejected `403 {error:"forbidden"}` and nothing is persisted or pushed —
/// including when the conversation does not exist at all.
#[tokio::test]
async fn non_member_sender_forbidden_nothing_persisted() {
    let srv = spawn_test_server().await;
    let (user_a, token_a) = issue_dev_token(srv.addr, "alice@example.com").await;
    let (_user_b, token_b) = issue_dev_token(srv.addr, "bob@example.com").await;
    let device_a = Uuid::new_v4();
    register_device(srv.addr, &token_a, device_a, "sandbox-token-a").await;
    let conversation_id = Uuid::new_v4();
    create_conversation(&srv.pool, conversation_id, &[user_a]).await;

    // User B is not a member of the conversation.
    let resp = send_message(
        srv.addr,
        &token_b,
        Uuid::new_v4(),
        conversation_id,
        "intrusion",
    )
    .await;
    assert_eq!(resp.status(), reqwest::StatusCode::FORBIDDEN);
    let body: Value = resp.json().await.expect("error response body");
    assert_eq!(body["error"], "forbidden");
    assert!(body["detail"].is_string());

    // A conversation that does not exist has no members → same 403.
    let resp = send_message(
        srv.addr,
        &token_a,
        Uuid::new_v4(),
        Uuid::new_v4(),
        "to nowhere",
    )
    .await;
    assert_eq!(resp.status(), reqwest::StatusCode::FORBIDDEN);
    let body: Value = resp.json().await.expect("error response body");
    assert_eq!(body["error"], "forbidden");

    assert_eq!(
        row_count(&srv.pool, "messages").await,
        0,
        "no messages row persisted"
    );
    assert_eq!(
        row_count(&srv.pool, "deliveries").await,
        0,
        "no deliveries row persisted"
    );
    assert!(
        fake_sent(&srv.push).is_empty(),
        "no push attempted for a rejected send"
    );
}

#[tokio::test]
async fn member_can_fetch_full_message_but_non_member_cannot() {
    let srv = spawn_test_server().await;
    let (alice, alice_token) = issue_dev_token(srv.addr, "alice@example.com").await;
    let (_mallory, mallory_token) = issue_dev_token(srv.addr, "mallory@example.com").await;
    let conversation_id = Uuid::new_v4();
    create_conversation(&srv.pool, conversation_id, &[alice]).await;
    let message_id = Uuid::new_v4();
    let sent = send_message(
        srv.addr,
        &alice_token,
        message_id,
        conversation_id,
        "full message body",
    )
    .await;
    assert_eq!(sent.status(), reqwest::StatusCode::ACCEPTED);

    let fetched = reqwest::Client::new()
        .get(format!("http://{}/v1/messages/{message_id}", srv.addr))
        .bearer_auth(&alice_token)
        .send()
        .await
        .expect("GET message");
    assert_eq!(fetched.status(), reqwest::StatusCode::OK);
    let body: Value = fetched.json().await.expect("message response");
    assert_eq!(body["message_id"], message_id.to_string());
    assert_eq!(body["body"], "full message body");

    let forbidden = reqwest::Client::new()
        .get(format!("http://{}/v1/messages/{message_id}", srv.addr))
        .bearer_auth(&mallory_token)
        .send()
        .await
        .expect("GET message as non-member");
    assert_eq!(forbidden.status(), reqwest::StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn revoked_device_is_excluded_from_future_fanout() {
    let srv = spawn_test_server().await;
    let (user, token) = issue_dev_token(srv.addr, "alice@example.com").await;
    let device_id = Uuid::new_v4();
    register_device(srv.addr, &token, device_id, "sandbox-token").await;
    let conversation_id = Uuid::new_v4();
    create_conversation(&srv.pool, conversation_id, &[user]).await;

    let response = reqwest::Client::new()
        .post(format!("http://{}/v1/devices/unregister", srv.addr))
        .bearer_auth(&token)
        .json(&json!({"device_id": device_id}))
        .send()
        .await
        .expect("unregister device");
    assert_eq!(response.status(), reqwest::StatusCode::OK);

    let sent = send_message(
        srv.addr,
        &token,
        Uuid::new_v4(),
        conversation_id,
        "after sign out",
    )
    .await;
    assert_eq!(sent.status(), reqwest::StatusCode::ACCEPTED);
    assert_eq!(row_count(&srv.pool, "deliveries").await, 0);
}
