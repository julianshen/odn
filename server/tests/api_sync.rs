//! Task 7 — catch-up sync API tests (spec §§4.3, 10, 11).

use std::net::SocketAddr;
use std::sync::Arc;

use imessage_server::{
    api::{AppState, devices::DevAllowAllEnvValidator},
    apns::FakePushSender,
    build_app_with_state, build_pool,
    store::{self, NewMessage},
};
use serde_json::{Value, json};
use sqlx::SqlitePool;
use time::OffsetDateTime;
use uuid::Uuid;

struct TestServer {
    addr: SocketAddr,
    pool: SqlitePool,
    _dir: tempfile::TempDir,
}

async fn spawn_test_server() -> TestServer {
    let dir = tempfile::tempdir().expect("tempdir");
    let url = format!("sqlite:{}", dir.path().join("test.db").display());
    let pool = build_pool(&url).await.expect("build_pool");
    let state = AppState::new(
        pool.clone(),
        Arc::new(DevAllowAllEnvValidator),
        Arc::new(FakePushSender::default()),
        true,
    );
    let app = build_app_with_state(state);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind ephemeral port");
    let addr = listener.local_addr().expect("local address");
    tokio::spawn(async move {
        axum::serve(listener, app).await.expect("serve app");
    });
    TestServer {
        addr,
        pool,
        _dir: dir,
    }
}

async fn issue_dev_token(addr: SocketAddr, handle: &str) -> (Uuid, String) {
    let response = reqwest::Client::new()
        .post(format!("http://{addr}/v1/dev/token"))
        .json(&json!({"handle": handle}))
        .send()
        .await
        .expect("issue dev token");
    assert_eq!(response.status(), reqwest::StatusCode::OK);
    let body: Value = response.json().await.expect("dev token body");
    (
        Uuid::parse_str(body["user_id"].as_str().expect("user_id")).expect("user id is uuid"),
        body["token"].as_str().expect("token").to_owned(),
    )
}

async fn register_device(addr: SocketAddr, token: &str, device_id: Uuid) {
    let response = reqwest::Client::new()
        .post(format!("http://{addr}/v1/devices/register"))
        .bearer_auth(token)
        .json(&json!({
            "device_id": device_id,
            "apns_token": "sandbox-token",
            "env": "sandbox"
        }))
        .send()
        .await
        .expect("register device");
    assert_eq!(response.status(), reqwest::StatusCode::OK);
}

async fn ack_device(addr: SocketAddr, token: &str, device_id: Uuid, last_seen_seq: i64) {
    let response = reqwest::Client::new()
        .post(format!("http://{addr}/v1/devices/ack"))
        .bearer_auth(token)
        .json(&json!({"device_id": device_id, "last_seen_seq": last_seen_seq}))
        .send()
        .await
        .expect("ack device");
    assert_eq!(response.status(), reqwest::StatusCode::OK);
}

async fn insert_conversation(pool: &SqlitePool, conversation_id: Uuid, user_id: Uuid) {
    sqlx::query("INSERT INTO conversations (conversation_id, created_at) VALUES (?, ?)")
        .bind(conversation_id)
        .bind(OffsetDateTime::now_utc())
        .execute(pool)
        .await
        .expect("insert conversation");
    sqlx::query("INSERT INTO conversation_members (conversation_id, user_id) VALUES (?, ?)")
        .bind(conversation_id)
        .bind(user_id)
        .execute(pool)
        .await
        .expect("insert conversation member");
}

async fn insert_deliveries(
    pool: &SqlitePool,
    user_id: Uuid,
    conversation_id: Uuid,
    device_id: Uuid,
    count: usize,
) {
    for index in 1..=count {
        let message = NewMessage {
            message_id: Uuid::new_v4(),
            conversation_id,
            sender_user_id: user_id,
            body: format!("message {index}"),
            sent_at: OffsetDateTime::now_utc(),
        };
        let mut tx = pool.begin().await.expect("begin message transaction");
        store::insert_message_with_deliveries(&mut tx, &message, &[device_id])
            .await
            .expect("insert message and delivery");
        tx.commit().await.expect("commit message transaction");
    }
}

async fn sync_request(
    addr: SocketAddr,
    token: Option<&str>,
    device_id: Uuid,
    query: &str,
) -> reqwest::Response {
    let request = reqwest::Client::new().get(format!(
        "http://{addr}/v1/sync?device_id={device_id}&{query}"
    ));
    let request = match token {
        Some(token) => request.bearer_auth(token),
        None => request,
    };
    request.send().await.expect("GET /v1/sync")
}

fn response_seqs(body: &Value) -> Vec<i64> {
    body["messages"]
        .as_array()
        .expect("messages array")
        .iter()
        .map(|message| message["seq"].as_i64().expect("seq is integer"))
        .collect()
}

/// AC-7.1 — five deliveries, since=2 and limit=10 return exactly 3, 4, 5
/// in ascending sequence order, including the joined sender handle.
#[tokio::test]
async fn ac_7_1_sync_since_ascending() {
    let server = spawn_test_server().await;
    let (user_id, token) = issue_dev_token(server.addr, "alice@example.com").await;
    let device_id = Uuid::new_v4();
    let conversation_id = Uuid::new_v4();
    register_device(server.addr, &token, device_id).await;
    insert_conversation(&server.pool, conversation_id, user_id).await;
    insert_deliveries(&server.pool, user_id, conversation_id, device_id, 5).await;

    let response = sync_request(server.addr, Some(&token), device_id, "since=2&limit=10").await;
    assert_eq!(response.status(), reqwest::StatusCode::OK);
    let body: Value = response.json().await.expect("sync response body");
    assert_eq!(response_seqs(&body), vec![3, 4, 5]);
    assert_eq!(
        body["messages"][0]["sender_handle"], "alice@example.com",
        "sync response includes sender handle"
    );
}

/// AC-7.2 — acknowledgement is monotonic and does not delete or hide delivery
/// rows: an explicit sync from zero still returns already-acknowledged rows.
#[tokio::test]
async fn ac_7_2_ack_monotonic_data_retained() {
    let server = spawn_test_server().await;
    let (user_id, token) = issue_dev_token(server.addr, "alice@example.com").await;
    let device_id = Uuid::new_v4();
    let conversation_id = Uuid::new_v4();
    register_device(server.addr, &token, device_id).await;
    insert_conversation(&server.pool, conversation_id, user_id).await;
    insert_deliveries(&server.pool, user_id, conversation_id, device_id, 5).await;

    ack_device(server.addr, &token, device_id, 4).await;
    let response = sync_request(server.addr, Some(&token), device_id, "since=0&limit=10").await;
    assert_eq!(response.status(), reqwest::StatusCode::OK);
    let body: Value = response.json().await.expect("sync response body");
    assert_eq!(response_seqs(&body), vec![1, 2, 3, 4, 5]);

    ack_device(server.addr, &token, device_id, 5).await;
    ack_device(server.addr, &token, device_id, 2).await;
    let (last_seen_seq,): (i64,) =
        sqlx::query_as("SELECT last_seen_seq FROM devices WHERE device_id = ?")
            .bind(device_id)
            .fetch_one(&server.pool)
            .await
            .expect("fetch last_seen_seq");
    assert_eq!(
        last_seen_seq, 5,
        "older acknowledgement cannot decrease state"
    );
}

#[tokio::test]
async fn sync_unknown_or_cross_user_device_is_forbidden() {
    let server = spawn_test_server().await;
    let (_user_a, token_a) = issue_dev_token(server.addr, "alice@example.com").await;
    let (_user_b, token_b) = issue_dev_token(server.addr, "bob@example.com").await;
    let device_id = Uuid::new_v4();

    let response = sync_request(server.addr, Some(&token_a), device_id, "since=0").await;
    assert_eq!(response.status(), reqwest::StatusCode::FORBIDDEN);
    assert_eq!(
        response.json::<Value>().await.expect("error body")["error"],
        "forbidden"
    );

    register_device(server.addr, &token_a, device_id).await;
    let response = sync_request(server.addr, Some(&token_b), device_id, "since=0").await;
    assert_eq!(response.status(), reqwest::StatusCode::FORBIDDEN);
    assert_eq!(
        response.json::<Value>().await.expect("error body")["error"],
        "forbidden"
    );
}

#[tokio::test]
async fn sync_serves_stale_device_deliveries() {
    let server = spawn_test_server().await;
    let (user_id, token) = issue_dev_token(server.addr, "alice@example.com").await;
    let device_id = Uuid::new_v4();
    let conversation_id = Uuid::new_v4();
    register_device(server.addr, &token, device_id).await;
    insert_conversation(&server.pool, conversation_id, user_id).await;
    insert_deliveries(&server.pool, user_id, conversation_id, device_id, 1).await;
    sqlx::query("UPDATE devices SET token_state = 'stale' WHERE device_id = ?")
        .bind(device_id)
        .execute(&server.pool)
        .await
        .expect("mark device stale");

    let response = sync_request(server.addr, Some(&token), device_id, "since=0").await;
    assert_eq!(response.status(), reqwest::StatusCode::OK);
    assert_eq!(
        response_seqs(&response.json().await.expect("sync body")),
        vec![1]
    );
}

#[tokio::test]
async fn ac_reg_6_new_device_registration_backfills_existing_history() {
    let server = spawn_test_server().await;
    let (user_id, token) = issue_dev_token(server.addr, "alice@example.com").await;
    let old_device = Uuid::new_v4();
    let new_device = Uuid::new_v4();
    let conversation_id = Uuid::new_v4();
    register_device(server.addr, &token, old_device).await;
    insert_conversation(&server.pool, conversation_id, user_id).await;
    insert_deliveries(&server.pool, user_id, conversation_id, old_device, 3).await;

    register_device(server.addr, &token, new_device).await;

    let response = sync_request(server.addr, Some(&token), new_device, "since=0&limit=10").await;
    assert_eq!(response.status(), reqwest::StatusCode::OK);
    let body: Value = response.json().await.expect("new-device sync body");
    assert_eq!(response_seqs(&body), vec![1, 2, 3]);
    assert_eq!(body["messages"][0]["body"], "message 1");
}

#[tokio::test]
async fn sync_default_limit_and_invalid_limits_are_rejected_consistently() {
    let server = spawn_test_server().await;
    let (user_id, token) = issue_dev_token(server.addr, "alice@example.com").await;
    let device_id = Uuid::new_v4();
    let conversation_id = Uuid::new_v4();
    register_device(server.addr, &token, device_id).await;
    insert_conversation(&server.pool, conversation_id, user_id).await;
    insert_deliveries(&server.pool, user_id, conversation_id, device_id, 101).await;

    let response = sync_request(server.addr, Some(&token), device_id, "since=0").await;
    assert_eq!(response.status(), reqwest::StatusCode::OK);
    assert_eq!(
        response_seqs(&response.json().await.expect("default sync body")).len(),
        100
    );

    for limit in ["0", "-1", "501"] {
        let response = sync_request(
            server.addr,
            Some(&token),
            device_id,
            &format!("since=0&limit={limit}"),
        )
        .await;
        assert_eq!(
            response.status(),
            reqwest::StatusCode::BAD_REQUEST,
            "limit={limit}"
        );
        assert_eq!(
            response.json::<Value>().await.expect("validation body")["error"],
            "bad_request"
        );
    }

    let response = sync_request(server.addr, Some(&token), device_id, "since=not-a-number").await;
    assert_eq!(response.status(), reqwest::StatusCode::BAD_REQUEST);
    assert_eq!(
        response.json::<Value>().await.expect("parse error body")["error"],
        "bad_request"
    );
}

#[tokio::test]
async fn sync_requires_bearer_authentication() {
    let server = spawn_test_server().await;
    let device_id = Uuid::new_v4();
    let response = sync_request(server.addr, None, device_id, "since=0").await;
    assert_eq!(response.status(), reqwest::StatusCode::UNAUTHORIZED);
    assert_eq!(
        response.json::<Value>().await.expect("auth error body")["error"],
        "unauthorized"
    );
}
