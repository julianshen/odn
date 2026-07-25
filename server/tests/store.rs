//! Task 2 — server data layer tests (spec §4.1 schema + typed store).
//!
//! Each test gets its own temp-file SQLite database, migrated via
//! `build_pool`, so tests are fully isolated.

use imessage_server::{
    apns::PushOutcome,
    build_pool,
    store::{self, DeviceEnv, NewMessage},
};
use sqlx::SqlitePool;
use time::OffsetDateTime;
use uuid::Uuid;

/// Create a temp-dir-backed SQLite pool with migrations applied.
async fn temp_pool() -> (SqlitePool, tempfile::TempDir) {
    let dir = tempfile::tempdir().expect("tempdir");
    let url = format!("sqlite:{}", dir.path().join("test.db").display());
    let pool = build_pool(&url).await.expect("build_pool");
    (pool, dir)
}

/// Fixture: one `users` row (raw SQL — user management is not store API).
async fn insert_user(pool: &SqlitePool, user_id: Uuid, handle: &str) {
    sqlx::query("INSERT INTO users (user_id, handle, created_at) VALUES (?, ?, ?)")
        .bind(user_id)
        .bind(handle)
        .bind(OffsetDateTime::now_utc())
        .execute(pool)
        .await
        .expect("insert user");
}

/// Fixture: one `conversations` row (raw SQL — not store API).
async fn insert_conversation(pool: &SqlitePool, conversation_id: Uuid) {
    sqlx::query("INSERT INTO conversations (conversation_id, created_at) VALUES (?, ?)")
        .bind(conversation_id)
        .bind(OffsetDateTime::now_utc())
        .execute(pool)
        .await
        .expect("insert conversation");
}

/// Fixture: register a device through the store API under test.
async fn register_device(pool: &SqlitePool, user_id: Uuid, device_id: Uuid, token: &str) {
    let mut tx = pool.begin().await.expect("begin tx");
    store::upsert_device_binding(&mut tx, user_id, device_id, token, DeviceEnv::Sandbox)
        .await
        .expect("upsert device binding");
    tx.commit().await.expect("commit tx");
}

fn new_message(conversation_id: Uuid, sender_user_id: Uuid, body: &str) -> NewMessage {
    NewMessage {
        message_id: Uuid::new_v4(),
        conversation_id,
        sender_user_id,
        body: body.to_owned(),
        sent_at: OffsetDateTime::now_utc(),
    }
}

async fn row_count(pool: &SqlitePool, table: &str) -> i64 {
    let (count,): (i64,) = sqlx::query_as(&format!("SELECT COUNT(*) FROM {table}"))
        .fetch_one(pool)
        .await
        .expect("count rows");
    count
}

/// All `seq` values for one device, ascending.
async fn seqs_for_device(pool: &SqlitePool, device_id: Uuid) -> Vec<i64> {
    let rows: Vec<(i64,)> =
        sqlx::query_as("SELECT seq FROM deliveries WHERE recipient_device_id = ? ORDER BY seq ASC")
            .bind(device_id)
            .fetch_all(pool)
            .await
            .expect("seqs for device");
    rows.into_iter().map(|(seq,)| seq).collect()
}

/// AC-2.1 — Given an empty database, when a message to a conversation with 2
/// recipient devices is persisted via `insert_message_with_deliveries`, then
/// exactly one `messages` row and exactly 2 `deliveries` rows exist, each
/// with `seq` strictly increasing per device starting at 1
/// (spec §4.1 invariant; maps AC-DEL-1 data half).
#[tokio::test]
async fn ac_2_1_persist_assigns_per_device_seq() {
    let (pool, _dir) = temp_pool().await;

    let user = Uuid::new_v4();
    insert_user(&pool, user, "alice@example.com").await;
    let conversation = Uuid::new_v4();
    insert_conversation(&pool, conversation).await;
    let device_a = Uuid::new_v4();
    let device_b = Uuid::new_v4();
    register_device(&pool, user, device_a, "token-a").await;
    register_device(&pool, user, device_b, "token-b").await;

    // First message to both recipient devices.
    let msg1 = new_message(conversation, user, "hello");
    let mut tx = pool.begin().await.expect("begin tx");
    store::insert_message_with_deliveries(&mut tx, &msg1, &[device_a, device_b])
        .await
        .expect("insert message 1");
    tx.commit().await.expect("commit tx");

    assert_eq!(
        row_count(&pool, "messages").await,
        1,
        "exactly 1 messages row"
    );
    assert_eq!(
        row_count(&pool, "deliveries").await,
        2,
        "exactly 2 deliveries rows"
    );
    assert_eq!(
        seqs_for_device(&pool, device_a).await,
        vec![1],
        "device A seq starts at 1"
    );
    assert_eq!(
        seqs_for_device(&pool, device_b).await,
        vec![1],
        "device B seq starts at 1"
    );

    // Second message to the same devices: per-device seq strictly increases.
    let msg2 = new_message(conversation, user, "world");
    let mut tx = pool.begin().await.expect("begin tx");
    store::insert_message_with_deliveries(&mut tx, &msg2, &[device_a, device_b])
        .await
        .expect("insert message 2");
    tx.commit().await.expect("commit tx");

    assert_eq!(row_count(&pool, "messages").await, 2);
    assert_eq!(row_count(&pool, "deliveries").await, 4);
    assert_eq!(
        seqs_for_device(&pool, device_a).await,
        vec![1, 2],
        "device A seq strictly increasing"
    );
    assert_eq!(
        seqs_for_device(&pool, device_b).await,
        vec![1, 2],
        "device B seq strictly increasing"
    );
}

/// AC-2.2 — Given an existing `messages` row with `message_id` M, when
/// `insert_message_with_deliveries` is called again with M, then no second
/// message or delivery row is created and the original `received_at` is
/// returned unchanged (spec §16.2 AC-DEL-5, store half).
#[tokio::test]
async fn ac_2_2_duplicate_message_id_is_noop() {
    let (pool, _dir) = temp_pool().await;

    let user = Uuid::new_v4();
    insert_user(&pool, user, "alice@example.com").await;
    let conversation = Uuid::new_v4();
    insert_conversation(&pool, conversation).await;
    let device = Uuid::new_v4();
    register_device(&pool, user, device, "token-a").await;

    let msg = new_message(conversation, user, "original body");
    let mut tx = pool.begin().await.expect("begin tx");
    let first_received_at = store::insert_message_with_deliveries(&mut tx, &msg, &[device])
        .await
        .expect("first insert");
    tx.commit().await.expect("commit tx");

    // Same message_id again — even with a different body it must be a no-op.
    let mut duplicate = msg.clone();
    duplicate.body = "tampered body".to_owned();
    let mut tx = pool.begin().await.expect("begin tx");
    let second_received_at = store::insert_message_with_deliveries(&mut tx, &duplicate, &[device])
        .await
        .expect("duplicate insert is a no-op, not an error");
    tx.commit().await.expect("commit tx");

    assert_eq!(
        second_received_at, first_received_at,
        "original received_at returned unchanged"
    );
    assert_eq!(
        row_count(&pool, "messages").await,
        1,
        "no second message row"
    );
    assert_eq!(
        row_count(&pool, "deliveries").await,
        1,
        "no second delivery row"
    );

    let (body,): (String,) = sqlx::query_as("SELECT body FROM messages WHERE message_id = ?")
        .bind(msg.message_id)
        .fetch_one(&pool)
        .await
        .expect("fetch message body");
    assert_eq!(body, "original body", "existing row untouched");
}

/// AC-2.3 — Given a registered device, when `upsert_device_binding` is called
/// with the same `device_id` and a new `apns_token`, then the same row is
/// updated in place (`token_state='active'`), no new device row exists, and
/// `last_seen_seq` is unchanged (maps AC-REG-2, spec §5.2).
#[tokio::test]
async fn ac_2_3_token_rotation_updates_in_place() {
    let (pool, _dir) = temp_pool().await;

    let user = Uuid::new_v4();
    insert_user(&pool, user, "alice@example.com").await;
    let device = Uuid::new_v4();
    register_device(&pool, user, device, "old-token").await;

    // Simulate history: the device has acknowledged up to seq 42, and its
    // token went stale (spec §5.3) while APNs was unreachable.
    sqlx::query("UPDATE devices SET last_seen_seq = 42, token_state = 'stale' WHERE device_id = ?")
        .bind(device)
        .execute(&pool)
        .await
        .expect("simulate history");

    // Token rotation: same device_id, fresh token.
    let mut tx = pool.begin().await.expect("begin tx");
    let last_seen_seq =
        store::upsert_device_binding(&mut tx, user, device, "new-token", DeviceEnv::Sandbox)
            .await
            .expect("re-registration upsert");
    tx.commit().await.expect("commit tx");

    assert_eq!(last_seen_seq, 42, "returned last_seen_seq unchanged");
    assert_eq!(
        row_count(&pool, "devices").await,
        1,
        "no new device row created"
    );

    let (apns_token, token_state, stored_last_seen_seq): (Option<String>, String, i64) =
        sqlx::query_as(
            "SELECT apns_token, token_state, last_seen_seq FROM devices WHERE device_id = ?",
        )
        .bind(device)
        .fetch_one(&pool)
        .await
        .expect("fetch device row");
    assert_eq!(
        apns_token.as_deref(),
        Some("new-token"),
        "token updated in place"
    );
    assert_eq!(token_state, "active", "stale token revived to active");
    assert_eq!(stored_last_seen_seq, 42, "stored last_seen_seq untouched");
}

/// Supporting test for the third specified store function (catch-up sync
/// query, spec §4.3; consumed by Task 7): only rows with `seq > since_seq`,
/// ascending, joined with their canonical message, capped by `limit`.
#[tokio::test]
async fn deliveries_since_returns_ascending_after_high_watermark() {
    let (pool, _dir) = temp_pool().await;

    let user = Uuid::new_v4();
    insert_user(&pool, user, "alice@example.com").await;
    let conversation = Uuid::new_v4();
    insert_conversation(&pool, conversation).await;
    let device = Uuid::new_v4();
    let other_device = Uuid::new_v4();
    register_device(&pool, user, device, "token-a").await;
    register_device(&pool, user, other_device, "token-b").await;

    // Three messages for `device` (seqs 1..=3) plus one for `other_device`.
    for body in ["m1", "m2", "m3"] {
        let msg = new_message(conversation, user, body);
        let mut tx = pool.begin().await.expect("begin tx");
        store::insert_message_with_deliveries(&mut tx, &msg, &[device])
            .await
            .expect("insert message");
        tx.commit().await.expect("commit tx");
    }
    let other = new_message(conversation, user, "not for this device");
    let mut tx = pool.begin().await.expect("begin tx");
    store::insert_message_with_deliveries(&mut tx, &other, &[other_device])
        .await
        .expect("insert other-device message");
    tx.commit().await.expect("commit tx");

    // since_seq = 1 → only seqs 2 and 3, ascending, with message bodies.
    let rows = store::deliveries_since(&pool, device, 1, 100)
        .await
        .expect("deliveries_since");
    let got: Vec<(i64, &str)> = rows
        .iter()
        .map(|row| (row.delivery.seq, row.message.body.as_str()))
        .collect();
    assert_eq!(got, vec![(2, "m2"), (3, "m3")], "ascending seq > since_seq");

    // limit caps the result.
    let rows = store::deliveries_since(&pool, device, 0, 2)
        .await
        .expect("deliveries_since with limit");
    assert_eq!(rows.len(), 2, "limit caps rows");
    assert_eq!(rows[0].delivery.seq, 1);
    assert_eq!(rows[1].delivery.seq, 2);
}

/// Task 2 review follow-up — §4.1 invariant, failure half: when any delivery
/// insert fails (here: an UNREGISTERED recipient_device_id violates the FK),
/// the function returns Err and the caller drops the transaction, so no
/// orphaned `messages` row survives — message and delivery rows commit
/// together or not at all.
#[tokio::test]
async fn store_atomicity_failure_rolls_back() {
    let (pool, _dir) = temp_pool().await;

    let user = Uuid::new_v4();
    insert_user(&pool, user, "alice@example.com").await;
    let conversation = Uuid::new_v4();
    insert_conversation(&pool, conversation).await;
    // Deliberately NO device registered: this recipient violates the
    // deliveries.recipient_device_id REFERENCES devices(device_id) FK.
    let unregistered_device = Uuid::new_v4();

    let msg = new_message(conversation, user, "doomed");
    let mut tx = pool.begin().await.expect("begin tx");
    let result = store::insert_message_with_deliveries(&mut tx, &msg, &[unregistered_device]).await;
    assert!(
        result.is_err(),
        "FK violation on unregistered recipient device"
    );
    drop(tx); // caller rolls back on Err

    assert_eq!(
        row_count(&pool, "messages").await,
        0,
        "no orphaned messages row after rollback"
    );
    assert_eq!(
        row_count(&pool, "deliveries").await,
        0,
        "no deliveries row after rollback"
    );
}

/// Task 6 (spec §5.3, AC-REG-4) — `mark_device_stale` retires ONLY an
/// `active` device to `stale`, is idempotent under repeated 410s, and never
/// resurrects a `revoked` device (explicit sign-out, Task 3) nor deletes
/// anything.
#[tokio::test]
async fn mark_device_stale_active_only_idempotent() {
    let (pool, _dir) = temp_pool().await;
    let user = Uuid::new_v4();
    insert_user(&pool, user, "alice@example.com").await;
    let device = Uuid::new_v4();
    register_device(&pool, user, device, "token-a").await;

    // active → stale: the transition is performed and reported.
    assert!(
        store::mark_device_stale(&pool, device, 0)
            .await
            .expect("mark stale"),
        "first call transitions active → stale"
    );
    let state: String = sqlx::query_scalar("SELECT token_state FROM devices WHERE device_id = ?")
        .bind(device)
        .fetch_one(&pool)
        .await
        .expect("fetch token_state");
    assert_eq!(state, "stale");

    // Already stale → no-op, no transition reported (idempotent 410s).
    assert!(
        !store::mark_device_stale(&pool, device, 0)
            .await
            .expect("mark stale again"),
        "second call is a no-op"
    );

    // A revoked device stays revoked — a late 410 for its old token must not
    // move an explicitly signed-out device back to stale.
    let revoked = Uuid::new_v4();
    register_device(&pool, user, revoked, "token-b").await;
    sqlx::query("UPDATE devices SET token_state = 'revoked' WHERE device_id = ?")
        .bind(revoked)
        .execute(&pool)
        .await
        .expect("revoke device");
    assert!(
        !store::mark_device_stale(&pool, revoked, 0)
            .await
            .expect("mark revoked device"),
        "revoked devices are not transitioned"
    );
    let state: String = sqlx::query_scalar("SELECT token_state FROM devices WHERE device_id = ?")
        .bind(revoked)
        .fetch_one(&pool)
        .await
        .expect("fetch token_state");
    assert_eq!(state, "revoked", "revoked state is preserved");
}

/// Regression: a delayed Unregistered outcome for the old token generation
/// must not stale the replacement token; only the matching generation may do
/// so.
#[tokio::test]
async fn stale_outcome_for_old_generation_cannot_retire_rotated_token() {
    let (pool, _dir) = temp_pool().await;
    let user = Uuid::new_v4();
    insert_user(&pool, user, "alice@example.com").await;
    let device = Uuid::new_v4();
    register_device(&pool, user, device, "old-token").await;

    let old_generation: i64 =
        sqlx::query_scalar("SELECT binding_generation FROM devices WHERE device_id = ?")
            .bind(device)
            .fetch_one(&pool)
            .await
            .expect("read old generation");
    assert_eq!(old_generation, 0);
    let old_outcome = PushOutcome::Unregistered {
        generation: old_generation,
    };

    let mut tx = pool.begin().await.expect("begin rotation");
    store::upsert_device_binding(&mut tx, user, device, "new-token", DeviceEnv::Sandbox)
        .await
        .expect("rotate token");
    tx.commit().await.expect("commit rotation");

    let (new_generation, token_state): (i64, String) =
        sqlx::query_as("SELECT binding_generation, token_state FROM devices WHERE device_id = ?")
            .bind(device)
            .fetch_one(&pool)
            .await
            .expect("read replacement binding");
    assert_eq!(new_generation, old_generation + 1);
    assert_eq!(token_state, "active");

    let PushOutcome::Unregistered { generation } = old_outcome else {
        panic!("expected held Unregistered outcome");
    };
    assert!(
        !store::mark_device_stale(&pool, device, generation)
            .await
            .expect("apply delayed old outcome")
    );
    let state: String = sqlx::query_scalar("SELECT token_state FROM devices WHERE device_id = ?")
        .bind(device)
        .fetch_one(&pool)
        .await
        .expect("read state after delayed outcome");
    assert_eq!(state, "active", "replacement token remains active");

    assert!(
        store::mark_device_stale(&pool, device, new_generation)
            .await
            .expect("apply matching outcome")
    );
    let state: String = sqlx::query_scalar("SELECT token_state FROM devices WHERE device_id = ?")
        .bind(device)
        .fetch_one(&pool)
        .await
        .expect("read state after matching outcome");
    assert_eq!(state, "stale");
}
