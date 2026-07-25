//! Typed store over the §4.1 schema.
//!
//! Transaction policy: write functions take `&mut Transaction<'_, Sqlite>` so
//! the §4.1 invariant (message row + per-device delivery rows committed
//! atomically, with `seq` allocated inside the same transaction) is enforced
//! by the type system — the caller cannot commit a message without its
//! delivery rows because the commit happens outside this API. Read-only
//! functions take any `sqlx::Executor` (pool or transaction).
//!
//! Ids are `uuid::Uuid` stored as TEXT (sqlx `uuid` feature); timestamps are
//! `time::OffsetDateTime` stored as RFC3339 TEXT (sqlx `time` feature).

use serde::{Deserialize, Serialize};
use sqlx::{FromRow, Sqlite, Transaction};
use time::OffsetDateTime;
use uuid::Uuid;

/// APNs environment a device token belongs to (spec §5.1). Stored as TEXT,
/// constrained by `CHECK(env IN ('sandbox','production'))` in the schema.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, sqlx::Type)]
#[sqlx(type_name = "TEXT", rename_all = "lowercase")]
#[serde(rename_all = "lowercase")]
pub enum DeviceEnv {
    Sandbox,
    Production,
}

/// Lifecycle of an APNs token (spec §5.3). Stored as TEXT, constrained by
/// `CHECK(token_state IN ('active','stale','revoked'))` in the schema.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, sqlx::Type)]
#[sqlx(type_name = "TEXT", rename_all = "lowercase")]
#[serde(rename_all = "lowercase")]
pub enum TokenState {
    Active,
    Stale,
    Revoked,
}

/// A `devices` row: one app installation. `device_id` is stable and
/// token-independent so it survives token rotation (spec §5.2).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, FromRow)]
pub struct Device {
    pub device_id: Uuid,
    pub user_id: Uuid,
    pub apns_token: Option<String>,
    pub token_state: TokenState,
    pub env: DeviceEnv,
    pub last_registered_at: OffsetDateTime,
    pub last_seen_seq: i64,
    pub binding_generation: i64,
}

/// Input to [`insert_message_with_deliveries`]. `received_at` is NOT an
/// input: it is stamped from the server clock at persist time (spec §4.1:
/// `sent_at` client clock vs `received_at` server clock).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NewMessage {
    pub message_id: Uuid,
    pub conversation_id: Uuid,
    pub sender_user_id: Uuid,
    pub body: String,
    pub sent_at: OffsetDateTime,
}

/// A `messages` row: the canonical message, keyed by client-generated
/// `message_id` for idempotency/dedup (spec §4.1).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, FromRow)]
pub struct Message {
    pub message_id: Uuid,
    pub conversation_id: Uuid,
    pub sender_user_id: Uuid,
    pub body: String,
    pub sent_at: OffsetDateTime,
    pub received_at: OffsetDateTime,
}

/// A `deliveries` row: fan-out per recipient device. `seq` is the per-device
/// monotonic counter backing gap-free catch-up sync (spec §4.3).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, FromRow)]
pub struct Delivery {
    pub message_id: Uuid,
    pub recipient_device_id: Uuid,
    pub seq: i64,
    pub apns_status: Option<String>,
    pub delivered_at: Option<OffsetDateTime>,
    pub read_at: Option<OffsetDateTime>,
}

/// A delivery joined to its canonical message and sender handle for the
/// catch-up sync response (spec §11).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeliveryMessage {
    pub delivery: Delivery,
    pub message: Message,
    pub sender_handle: String,
}

/// THE §4.1 invariant, as a single SQL transaction (the caller commits):
///
/// 1. Insert the `messages` row, stamping `received_at` from the server
///    clock. If `message_id` already exists the insert is a no-op and the
///    EXISTING row's `received_at` is returned (idempotent send, AC-2.2).
/// 2. For each recipient device, allocate the next `seq` as
///    `MAX(seq)+1` scoped by `recipient_device_id` — inside the same
///    transaction, so SQLite's single-writer lock makes it race-free on a
///    single node — and insert the `deliveries` row.
///
/// Atomicity contract: the caller commits the transaction only when this
/// function returns `Ok` — on `Err` the caller drops/rolls back the
/// transaction, so the message row and its delivery rows are committed
/// together or not at all (pinned by `store_atomicity_failure_rolls_back`
/// in tests/store.rs).
pub async fn insert_message_with_deliveries(
    tx: &mut Transaction<'_, Sqlite>,
    message: &NewMessage,
    recipient_device_ids: &[Uuid],
) -> Result<OffsetDateTime, sqlx::Error> {
    let received_at = OffsetDateTime::now_utc();
    let result = sqlx::query(
        "INSERT OR IGNORE INTO messages
           (message_id, conversation_id, sender_user_id, body, sent_at, received_at)
         VALUES (?, ?, ?, ?, ?, ?)",
    )
    .bind(message.message_id)
    .bind(message.conversation_id)
    .bind(message.sender_user_id)
    .bind(&message.body)
    .bind(message.sent_at)
    .bind(received_at)
    .execute(&mut **tx)
    .await?;

    if result.rows_affected() == 0 {
        // Duplicate message_id: full no-op — return the existing row's
        // received_at and do NOT touch deliveries (AC-2.2).
        let (existing_received_at,): (OffsetDateTime,) =
            sqlx::query_as("SELECT received_at FROM messages WHERE message_id = ?")
                .bind(message.message_id)
                .fetch_one(&mut **tx)
                .await?;
        return Ok(existing_received_at);
    }

    // Fan-out: one deliveries row per recipient device. The next seq is
    // computed as MAX(seq)+1 scoped by recipient_device_id inside this same
    // transaction (SQLite's single-writer lock makes the read-modify-write
    // race-free on a single node), and the UNIQUE index
    // deliveries_device_seq backstops it at the database level.
    for device_id in recipient_device_ids {
        sqlx::query(
            "INSERT INTO deliveries (message_id, recipient_device_id, seq)
             VALUES (?, ?, (SELECT COALESCE(MAX(seq), 0) + 1
                            FROM deliveries
                            WHERE recipient_device_id = ?))",
        )
        .bind(message.message_id)
        .bind(device_id)
        .bind(device_id)
        .execute(&mut **tx)
        .await?;
    }

    Ok(received_at)
}

/// Idempotent device registration / token rotation (spec §5.1–5.2, AC-2.3).
///
/// Insert path: `token_state='active'`, `last_seen_seq=0`.
/// Conflict path (`device_id` already registered): updates `apns_token` and
/// `last_registered_at` in place and flips `token_state` back to `'active'`
/// (a `stale` device with a fresh token is alive again, spec §5.3). It never
/// touches `last_seen_seq`, so the device's seq history survives rotation.
/// `env` is deliberately fixed at first registration and never rewritten by
/// re-registration (spec §11.1 env-mismatch semantics — intentional,
/// WON'T FIX).
///
/// Returns the device's current `last_seen_seq` so the caller can trigger an
/// immediate catch-up sync (spec §5.1).
pub async fn upsert_device_binding(
    tx: &mut Transaction<'_, Sqlite>,
    user_id: Uuid,
    device_id: Uuid,
    apns_token: &str,
    env: DeviceEnv,
) -> Result<i64, sqlx::Error> {
    // The conflict path keeps user_id/env/last_seen_seq immutable. A token
    // rotation advances binding_generation atomically; same-token
    // re-registration preserves it.
    sqlx::query(
        "INSERT INTO devices
           (device_id, user_id, apns_token, token_state, env, last_registered_at, last_seen_seq)
         VALUES (?, ?, ?, 'active', ?, ?, 0)
         ON CONFLICT(device_id) DO UPDATE SET
           apns_token = excluded.apns_token,
           last_registered_at = excluded.last_registered_at,
           token_state = 'active',
           binding_generation = CASE
             WHEN devices.apns_token IS NOT excluded.apns_token
             THEN devices.binding_generation + 1
             ELSE devices.binding_generation
           END",
    )
    .bind(device_id)
    .bind(user_id)
    .bind(apns_token)
    .bind(env)
    .bind(OffsetDateTime::now_utc())
    .execute(&mut **tx)
    .await?;

    let (last_seen_seq,): (i64,) =
        sqlx::query_as("SELECT last_seen_seq FROM devices WHERE device_id = ?")
            .bind(device_id)
            .fetch_one(&mut **tx)
            .await?;
    Ok(last_seen_seq)
}

/// Retire a device's APNs token after a `410 Unregistered` (spec §5.3,
/// AC-REG-4, Task 6): `active` → `stale`. The transition is deliberately
/// narrow — only an `active` row moves — so it is idempotent under repeated
/// 410s and never resurrects a `revoked` device (explicit sign-out is
/// terminal until re-registration). Nothing is deleted: the device's
/// `deliveries` rows are retained for catch-up sync (AC-DEL-2).
///
/// Returns whether THIS call performed the transition (`false` when the
/// device was already `stale`/`revoked` or does not exist), so callers can
/// log the retirement exactly once. Read-modify-write race note: the single
/// conditional UPDATE is atomic, so two concurrent 410s for the same device
/// report the transition to exactly one caller.
pub async fn mark_device_stale<'e, E>(
    executor: E,
    device_id: Uuid,
    binding_generation: i64,
) -> Result<bool, sqlx::Error>
where
    E: sqlx::Executor<'e, Database = Sqlite>,
{
    let result = sqlx::query(
        "UPDATE devices SET token_state = 'stale'
         WHERE device_id = ? AND binding_generation = ? AND token_state = 'active'",
    )
    .bind(device_id)
    .bind(binding_generation)
    .execute(executor)
    .await?;
    Ok(result.rows_affected() > 0)
}

/// Catch-up sync query (spec §4.3): deliveries for `device_id` with
/// `seq > since_seq`, ascending by `seq`, capped at `limit` rows, each joined
/// with its canonical message and sender handle. Read-only: takes any
/// executor.
///
/// `limit` must be > 0 (`LIMIT 0` would silently return no rows; a negative
/// limit disables the cap in SQLite).
pub async fn deliveries_since<'e, E>(
    executor: E,
    device_id: Uuid,
    since_seq: i64,
    limit: i64,
) -> Result<Vec<DeliveryMessage>, sqlx::Error>
where
    E: sqlx::Executor<'e, Database = Sqlite>,
{
    use sqlx::Row as _;

    debug_assert!(limit > 0, "deliveries_since: limit must be > 0");

    // Column aliases disambiguate the duplicated message_id so each mapped
    // delivery/message field stays unambiguous.
    let rows = sqlx::query(
        "SELECT d.message_id AS d_message_id,
                d.recipient_device_id,
                d.seq,
                d.apns_status,
                d.delivered_at,
                d.read_at,
                m.message_id AS m_message_id,
                m.conversation_id,
                m.sender_user_id,
                m.body,
                m.sent_at,
                m.received_at,
                sender.handle AS sender_handle
         FROM deliveries d
         JOIN messages m ON m.message_id = d.message_id
         JOIN users sender ON sender.user_id = m.sender_user_id
         WHERE d.recipient_device_id = ? AND d.seq > ?
         ORDER BY d.seq ASC
         LIMIT ?",
    )
    .bind(device_id)
    .bind(since_seq)
    .bind(limit)
    .fetch_all(executor)
    .await?;

    rows.iter()
        .map(|row| {
            Ok(DeliveryMessage {
                delivery: Delivery {
                    message_id: row.try_get("d_message_id")?,
                    recipient_device_id: row.try_get("recipient_device_id")?,
                    seq: row.try_get("seq")?,
                    apns_status: row.try_get("apns_status")?,
                    delivered_at: row.try_get("delivered_at")?,
                    read_at: row.try_get("read_at")?,
                },
                message: Message {
                    message_id: row.try_get("m_message_id")?,
                    conversation_id: row.try_get("conversation_id")?,
                    sender_user_id: row.try_get("sender_user_id")?,
                    body: row.try_get("body")?,
                    sent_at: row.try_get("sent_at")?,
                    received_at: row.try_get("received_at")?,
                },
                sender_handle: row.try_get("sender_handle")?,
            })
        })
        .collect()
}
