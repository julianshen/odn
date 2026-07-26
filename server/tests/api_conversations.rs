//! Task 8 — conversations API tests (spec §§11, 11.1; US-08).

use std::net::SocketAddr;
use std::sync::Arc;

use imessage_server::{
    api::{AppState, devices::DevAllowAllEnvValidator},
    apns::FakePushSender,
    build_app_with_state, build_pool,
};
use serde_json::{Value, json};
use sqlx::SqlitePool;
use uuid::Uuid;

struct TestServer {
    addr: SocketAddr,
    pool: SqlitePool,
    push: Arc<FakePushSender>,
    _dir: tempfile::TempDir,
}

async fn spawn_test_server() -> TestServer {
    let dir = tempfile::tempdir().expect("tempdir");
    let url = format!("sqlite:{}", dir.path().join("test.db").display());
    let pool = build_pool(&url).await.expect("build_pool");
    let push = Arc::new(FakePushSender::default());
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
    let addr = listener.local_addr().expect("local address");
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

async fn create_conversation(
    addr: SocketAddr,
    token: Option<&str>,
    member_handles: &[&str],
) -> reqwest::Response {
    let request = reqwest::Client::new()
        .post(format!("http://{addr}/v1/conversations"))
        .json(&json!({"member_handles": member_handles}));
    let request = match token {
        Some(token) => request.bearer_auth(token),
        None => request,
    };
    request.send().await.expect("create conversation")
}

async fn list_conversations(addr: SocketAddr, token: Option<&str>) -> reqwest::Response {
    let request = reqwest::Client::new().get(format!("http://{addr}/v1/conversations"));
    let request = match token {
        Some(token) => request.bearer_auth(token),
        None => request,
    };
    request.send().await.expect("list conversations")
}

async fn send_message(addr: SocketAddr, token: &str, conversation_id: Uuid) -> reqwest::Response {
    reqwest::Client::new()
        .post(format!("http://{addr}/v1/messages"))
        .bearer_auth(token)
        .json(&json!({
            "message_id": Uuid::new_v4(),
            "conversation_id": conversation_id,
            "body": "not allowed",
            "sent_at": "2025-01-01T12:00:00Z"
        }))
        .send()
        .await
        .expect("send message")
}

async fn row_count(pool: &SqlitePool, table: &str) -> i64 {
    let (count,): (i64,) = sqlx::query_as(&format!("SELECT COUNT(*) FROM {table}"))
        .fetch_one(pool)
        .await
        .expect("count rows");
    count
}

/// AC-8.1 — creation auto-adds the creator, and listing is scoped to
/// memberships rather than merely returning all conversations.
#[tokio::test]
async fn ac_8_1_create_list_membership_scoped() {
    let server = spawn_test_server().await;
    let (user_a, token_a) = issue_dev_token(server.addr, "alice@example.com").await;
    let (user_b, token_b) = issue_dev_token(server.addr, "bob@example.com").await;
    let (_user_c, token_c) = issue_dev_token(server.addr, "carol@example.com").await;

    let response = create_conversation(server.addr, Some(&token_a), &["bob@example.com"]).await;
    assert_eq!(response.status(), reqwest::StatusCode::CREATED);
    let body: Value = response.json().await.expect("create response body");
    let conversation_id = Uuid::parse_str(
        body["conversation_id"]
            .as_str()
            .expect("conversation_id is a string"),
    )
    .expect("conversation_id is uuid");

    let mut members: Vec<Uuid> = sqlx::query_scalar(
        "SELECT user_id FROM conversation_members WHERE conversation_id = ? ORDER BY user_id",
    )
    .bind(conversation_id)
    .fetch_all(&server.pool)
    .await
    .expect("fetch conversation members");
    members.sort();
    let mut expected_members = vec![user_a, user_b];
    expected_members.sort();
    assert_eq!(
        members, expected_members,
        "conversation has exactly A and B"
    );

    let response = list_conversations(server.addr, Some(&token_b)).await;
    assert_eq!(response.status(), reqwest::StatusCode::OK);
    let body: Value = response.json().await.expect("B conversation list");
    assert_eq!(
        body,
        json!({"conversations": [{
            "conversation_id": conversation_id,
            "member_handles": ["alice@example.com", "bob@example.com"]
        }]})
    );

    let response = list_conversations(server.addr, Some(&token_c)).await;
    assert_eq!(response.status(), reqwest::StatusCode::OK);
    assert_eq!(
        response.json::<Value>().await.expect("C conversation list"),
        json!({"conversations": []})
    );
}

/// AC-8.2 — the existing message membership check rejects a non-member before
/// any message or delivery row can be persisted.
#[tokio::test]
async fn ac_8_2_non_member_send_forbidden() {
    let server = spawn_test_server().await;
    let (_user_a, token_a) = issue_dev_token(server.addr, "alice@example.com").await;
    let (_user_b, token_b) = issue_dev_token(server.addr, "bob@example.com").await;
    let (_user_c, token_c) = issue_dev_token(server.addr, "carol@example.com").await;
    register_device(server.addr, &token_a, Uuid::new_v4()).await;
    register_device(server.addr, &token_b, Uuid::new_v4()).await;

    let response = create_conversation(server.addr, Some(&token_a), &["bob@example.com"]).await;
    assert_eq!(response.status(), reqwest::StatusCode::CREATED);
    let body: Value = response.json().await.expect("create response body");
    let conversation_id =
        Uuid::parse_str(body["conversation_id"].as_str().expect("conversation id"))
            .expect("conversation id is uuid");

    let response = send_message(server.addr, &token_c, conversation_id).await;
    assert_eq!(response.status(), reqwest::StatusCode::FORBIDDEN);
    assert_eq!(
        response.json::<Value>().await.expect("error body")["error"],
        "forbidden"
    );
    assert_eq!(row_count(&server.pool, "messages").await, 0);
    assert_eq!(row_count(&server.pool, "deliveries").await, 0);
    assert!(
        server
            .push
            .sent
            .lock()
            .expect("fake sender mutex")
            .is_empty()
    );
}

#[tokio::test]
async fn unknown_handle_is_rejected_atomically() {
    let server = spawn_test_server().await;
    let (_user_a, token_a) = issue_dev_token(server.addr, "alice@example.com").await;

    let response = create_conversation(
        server.addr,
        Some(&token_a),
        &["missing@example.com", "also-missing@example.com"],
    )
    .await;
    assert_eq!(response.status(), reqwest::StatusCode::BAD_REQUEST);
    let body = response.json::<Value>().await.expect("unknown handle body");
    assert_eq!(body["error"], "unknown_handle");
    assert!(
        body["detail"]
            .as_str()
            .expect("detail")
            .contains("missing@example.com")
    );
    assert_eq!(row_count(&server.pool, "conversations").await, 0);
    assert_eq!(row_count(&server.pool, "conversation_members").await, 0);
}

#[tokio::test]
async fn empty_duplicate_and_creator_handles_are_rejected() {
    let server = spawn_test_server().await;
    let (_user_a, token_a) = issue_dev_token(server.addr, "alice@example.com").await;
    let (_user_b, _token_b) = issue_dev_token(server.addr, "bob@example.com").await;

    for handles in [
        Vec::<&str>::new(),
        vec!["bob@example.com", "bob@example.com"],
        vec!["alice@example.com"],
    ] {
        let response = create_conversation(server.addr, Some(&token_a), &handles).await;
        assert_eq!(response.status(), reqwest::StatusCode::BAD_REQUEST);
        assert_eq!(
            response.json::<Value>().await.expect("validation body")["error"],
            "bad_request"
        );
    }
    assert_eq!(row_count(&server.pool, "conversations").await, 0);
    assert_eq!(row_count(&server.pool, "conversation_members").await, 0);
}

#[tokio::test]
async fn conversations_require_bearer_authentication() {
    let server = spawn_test_server().await;

    let response = create_conversation(server.addr, None, &["bob@example.com"]).await;
    assert_eq!(response.status(), reqwest::StatusCode::UNAUTHORIZED);
    assert_eq!(
        response.json::<Value>().await.expect("POST auth body")["error"],
        "unauthorized"
    );

    let response = list_conversations(server.addr, None).await;
    assert_eq!(response.status(), reqwest::StatusCode::UNAUTHORIZED);
    assert_eq!(
        response.json::<Value>().await.expect("GET auth body")["error"],
        "unauthorized"
    );
}

/// SQLite deferred transactions can fail when concurrent readers upgrade to
/// writers. Conversation creation writes its provisional row first, so a
/// burst of independent creates serializes instead of returning 500s.
#[tokio::test]
async fn concurrent_creates_do_not_return_internal_error() {
    let server = spawn_test_server().await;
    let (_user_a, token_a) = issue_dev_token(server.addr, "alice@example.com").await;
    let (_user_b, _token_b) = issue_dev_token(server.addr, "bob@example.com").await;
    let request_count = 32;
    let barrier = Arc::new(tokio::sync::Barrier::new(request_count));
    let client = reqwest::Client::new();
    let mut requests = Vec::with_capacity(request_count);

    for _ in 0..request_count {
        let barrier = Arc::clone(&barrier);
        let client = client.clone();
        let token = token_a.clone();
        let url = format!("http://{}/v1/conversations", server.addr);
        requests.push(tokio::spawn(async move {
            barrier.wait().await;
            client
                .post(url)
                .bearer_auth(token)
                .json(&json!({"member_handles": ["bob@example.com"]}))
                .send()
                .await
                .expect("concurrent create request")
        }));
    }

    for request in requests {
        assert_eq!(
            request.await.expect("concurrent request task").status(),
            reqwest::StatusCode::CREATED
        );
    }
    assert_eq!(
        row_count(&server.pool, "conversations").await,
        request_count as i64
    );
    assert_eq!(
        row_count(&server.pool, "conversation_members").await,
        (request_count * 2) as i64
    );
}
