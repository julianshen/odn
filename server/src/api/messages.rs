//! Message send endpoint (spec §6 send flow, §11 API shape, §11.1
//! idempotency + per-call membership check).

use axum::{
    extract::{Path, State},
    http::StatusCode,
};
use serde::{Deserialize, Serialize};
use time::OffsetDateTime;
use uuid::Uuid;

use super::{ApiError, AppState, Json, auth::AuthenticatedUser};
use crate::apns::PushOutcome;
use crate::store::{self, Delivery, Message, NewMessage, TokenState};
use crate::worker::reaper;

/// Request body for [`send`] (spec §11 shape verbatim). `sent_at` is the
/// CLIENT clock (RFC3339 on the wire, via `time::serde::rfc3339`); the
/// authoritative `received_at` is stamped from the server clock at persist
/// time (spec §4.1).
#[derive(Debug, Deserialize)]
pub struct SendMessageRequest {
    pub message_id: Uuid,
    pub conversation_id: Uuid,
    pub body: String,
    #[serde(with = "time::serde::rfc3339")]
    pub sent_at: OffsetDateTime,
}

/// Response body for [`send`] (spec §11 shape verbatim).
#[derive(Debug, Serialize)]
pub struct SendMessageResponse {
    #[serde(with = "time::serde::rfc3339")]
    pub received_at: OffsetDateTime,
}

#[derive(Debug, Serialize)]
pub struct GetMessageResponse {
    pub message_id: Uuid,
    pub conversation_id: Uuid,
    pub body: String,
    #[serde(with = "time::serde::rfc3339")]
    pub sent_at: OffsetDateTime,
    #[serde(with = "time::serde::rfc3339")]
    pub received_at: OffsetDateTime,
}

/// `GET /v1/messages/{message_id}` — fetch the canonical full body for an
/// NSE payload that was truncated to fit APNs' 4 KB limit. Access is scoped
/// to conversation membership; unknown and inaccessible ids deliberately
/// share the same forbidden response so message existence is not disclosed.
pub async fn get(
    State(state): State<AppState>,
    user: AuthenticatedUser,
    Path(message_id): Path<Uuid>,
) -> Result<Json<GetMessageResponse>, ApiError> {
    let row: Option<(Uuid, Uuid, String, OffsetDateTime, OffsetDateTime)> = sqlx::query_as(
        "SELECT m.message_id, m.conversation_id, m.body, m.sent_at, m.received_at
         FROM messages m
         JOIN conversation_members cm ON cm.conversation_id = m.conversation_id
         WHERE m.message_id = ? AND cm.user_id = ?",
    )
    .bind(message_id)
    .bind(user.0)
    .fetch_optional(&state.pool)
    .await
    .map_err(ApiError::internal)?;
    let (message_id, conversation_id, body, sent_at, received_at) =
        row.ok_or_else(|| ApiError::forbidden("message is not accessible to this user"))?;
    Ok(Json(GetMessageResponse {
        message_id,
        conversation_id,
        body,
        sent_at,
        received_at,
    }))
}

/// `POST /v1/messages` — accept a message, persist it with its per-device
/// delivery rows, then fan pushes out to the active-token devices.
///
/// Ordering (spec §6 steps 3–4, AC-DEL-1): the
/// [`store::insert_message_with_deliveries`] transaction is committed
/// FIRST; only then is [`crate::apns::PushSender`] invoked, once per
/// committed active-device delivery — the push path works from committed
/// state, so a message is durable the instant the server acks `202`.
///
/// Membership (§11.1): the sender must be a `conversation_members` row for
/// the conversation, else `403 {error:"forbidden"}` (a conversation that
/// does not exist has no members, so it takes the same 403 path).
///
/// Fan-out set (spec §6 step 3): one `deliveries` row per device of EVERY
/// conversation member — including the sender's own devices, because the
/// §11 contract carries no sender `device_id`, so the sending device cannot
/// be distinguished and excluded (that inclusion is also semantically right
/// for the multi-device personal build: the sender's other devices receive
/// their own sent messages, and the sending device itself dedups on
/// `message_id`, spec §4.2). Rows are created for `stale` devices too
/// (AC-4.3 / AC-REG-4: catch-up sync serves them later — a stale or
/// re-registered device resumes with its `seq` stream intact). Revoked
/// devices are excluded because explicit sign-out terminates fan-out; only
/// `token_state='active'` devices receive a push.
///
/// Idempotency (AC-4.2 / AC-DEL-5): a `message_id` that is already
/// persisted short-circuits to the original `received_at` — no new rows, no
/// push. The check is a read-only pre-check so the write transaction's
/// first statement stays the write itself (the Task 3 register hardening:
/// no SHARED→EXCLUSIVE lock upgrade under a contender). Caveat: two
/// genuinely concurrent FIRST sends of the same `message_id` can both pass
/// the pre-check and push twice — rows still dedup via the store's
/// `INSERT OR IGNORE`, and a duplicated push is harmless because the client
/// dedups on `message_id` (spec §4.2, AC-DEL-3); correctness never depends
/// on a push arriving exactly once.
///
/// Push outcomes update `deliveries.apns_status`
/// (`'delivered'`/`'failed'`/`'unregistered'`); a failure NEVER deletes the
/// delivery row (AC-DEL-2 relies on it). Each send runs through the Task 6
/// retry policy inline ([`reaper::send_with_retries`] with
/// `state.retry_policy` — transient failures are retried with backoff
/// before the final outcome is recorded), and a final `Unregistered` retires
/// the device to `stale` via the reaper ([`reaper::reap_unregistered`],
/// spec §5.3 / AC-REG-4).
pub async fn send(
    State(state): State<AppState>,
    user: AuthenticatedUser,
    Json(body): Json<SendMessageRequest>,
) -> Result<(StatusCode, Json<SendMessageResponse>), ApiError> {
    // §11.1 membership check (read-only).
    let is_member: Option<i64> = sqlx::query_scalar(
        "SELECT 1 FROM conversation_members WHERE conversation_id = ? AND user_id = ?",
    )
    .bind(body.conversation_id)
    .bind(user.0)
    .fetch_optional(&state.pool)
    .await
    .map_err(ApiError::internal)?;
    if is_member.is_none() {
        return Err(ApiError::forbidden(
            "sender is not a member of the conversation",
        ));
    }

    // Idempotent retry short-circuit (AC-4.2): the original received_at is
    // returned with no new rows and no push.
    let existing: Option<OffsetDateTime> =
        sqlx::query_scalar("SELECT received_at FROM messages WHERE message_id = ?")
            .bind(body.message_id)
            .fetch_optional(&state.pool)
            .await
            .map_err(ApiError::internal)?;
    if let Some(received_at) = existing {
        return Ok((
            StatusCode::ACCEPTED,
            Json(SendMessageResponse { received_at }),
        ));
    }

    // Fan-out target set: every device of every conversation member, any
    // token_state (see the fn docs for why the sender's own devices are
    // included and why stale devices still get rows).
    let device_ids: Vec<Uuid> = sqlx::query_scalar(
        "SELECT d.device_id FROM devices d
         JOIN conversation_members cm ON cm.user_id = d.user_id
         WHERE cm.conversation_id = ? AND d.token_state != 'revoked'",
    )
    .bind(body.conversation_id)
    .fetch_all(&state.pool)
    .await
    .map_err(ApiError::internal)?;

    // PERSIST FIRST (§4.1 invariant): the message row and its delivery rows
    // commit atomically before any push is attempted.
    let mut tx = state.pool.begin().await.map_err(ApiError::internal)?;
    let received_at = store::insert_message_with_deliveries(
        &mut tx,
        &NewMessage {
            message_id: body.message_id,
            conversation_id: body.conversation_id,
            sender_user_id: user.0,
            body: body.body.clone(),
            sent_at: body.sent_at,
        },
        &device_ids,
    )
    .await
    .map_err(ApiError::internal)?;
    tx.commit().await.map_err(ApiError::internal)?;

    // THEN push (§6 step 4): read the committed delivery rows back (joined
    // with the device token state) so the push path provably works from
    // persisted state, and push only the active-token ones.
    let committed: Vec<(Uuid, i64, TokenState)> = sqlx::query_as(
        "SELECT d.recipient_device_id, d.seq, dev.token_state
         FROM deliveries d
         JOIN devices dev ON dev.device_id = d.recipient_device_id
         WHERE d.message_id = ?",
    )
    .bind(body.message_id)
    .fetch_all(&state.pool)
    .await
    .map_err(ApiError::internal)?;

    let message = Message {
        message_id: body.message_id,
        conversation_id: body.conversation_id,
        sender_user_id: user.0,
        body: body.body,
        sent_at: body.sent_at,
        received_at,
    };

    for (device_id, seq, token_state) in committed {
        if token_state != TokenState::Active {
            // Stale (or concurrently revoked): the row waits for catch-up.
            continue;
        }
        let delivery = Delivery {
            message_id: body.message_id,
            recipient_device_id: device_id,
            seq,
            apns_status: None,
            delivered_at: None,
            read_at: None,
        };
        // Task 6 policy, inline in the handler path: transient failures are
        // retried with backoff (zero delays in tests via AppState's
        // retry_policy override); the outcome recorded below is the FINAL
        // one after the cap.
        let outcome = reaper::send_with_retries(
            || state.push_sender.send(&delivery, &message),
            &state.retry_policy,
        )
        .await;
        if outcome == PushOutcome::Unregistered {
            // Immediate-path reaping (spec §5.3, AC-REG-4): retire the dead
            // token so future fan-out skips it. A reaping failure does not
            // change the outcome — the next push would hit the same 410.
            if let Err(err) = reaper::reap_unregistered(&state.pool, device_id).await {
                tracing::error!(
                    %device_id,
                    error = %err,
                    "could not mark device stale after Unregistered"
                );
            }
        }
        let status = match &outcome {
            PushOutcome::Delivered => "delivered",
            PushOutcome::TemporaryFailure(detail) => {
                tracing::warn!(
                    %device_id,
                    message_id = %body.message_id,
                    %detail,
                    "push failed temporarily; delivery row retained for catch-up"
                );
                "failed"
            }
            PushOutcome::Unregistered => "unregistered",
        };
        // Record the outcome — never delete the row on failure (AC-DEL-2).
        sqlx::query(
            "UPDATE deliveries SET apns_status = ?
             WHERE message_id = ? AND recipient_device_id = ?",
        )
        .bind(status)
        .bind(body.message_id)
        .bind(device_id)
        .execute(&state.pool)
        .await
        .map_err(ApiError::internal)?;
    }

    Ok((
        StatusCode::ACCEPTED,
        Json(SendMessageResponse { received_at }),
    ))
}
