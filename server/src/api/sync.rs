//! Catch-up sync endpoint (spec §§4.3, 10, 11; Story US-06).

use axum::extract::{Query, State, rejection::QueryRejection};
use serde::{Deserialize, Serialize};
use time::OffsetDateTime;
use uuid::Uuid;

use super::{ApiError, AppState, Json, auth::AuthenticatedUser};
use crate::store;

const DEFAULT_LIMIT: i64 = 100;
const MAX_LIMIT: i64 = 500;

#[derive(Debug, Deserialize)]
pub struct SyncQuery {
    pub device_id: Uuid,
    pub since: i64,
    pub limit: Option<i64>,
}

#[derive(Debug, Serialize)]
pub struct SyncResponse {
    pub messages: Vec<SyncMessage>,
}

#[derive(Debug, Serialize)]
pub struct SyncMessage {
    pub message_id: Uuid,
    pub conversation_id: Uuid,
    pub sender_handle: String,
    pub body: String,
    #[serde(with = "time::serde::rfc3339")]
    pub sent_at: OffsetDateTime,
    #[serde(with = "time::serde::rfc3339")]
    pub received_at: OffsetDateTime,
    pub seq: i64,
}

/// `GET /v1/sync` — return retained delivery rows after an explicit sequence
/// watermark. Acknowledgements do not delete or filter rows; callers can
/// request an earlier watermark for a rebuild. Stale devices are served too,
/// because their retained delivery rows are the catch-up source of truth.
///
/// Query validation is strict and uses `400 {error:"bad_request", detail}`:
/// `since` is non-negative, `limit` defaults to 100, and an explicit limit is
/// in the inclusive range 1..=500. Values above the maximum are rejected
/// rather than silently changing the requested page size.
pub async fn sync(
    State(state): State<AppState>,
    user: AuthenticatedUser,
    query: Result<Query<SyncQuery>, QueryRejection>,
) -> Result<Json<SyncResponse>, ApiError> {
    let Query(query) = query.map_err(|rejection| ApiError::bad_request(rejection.body_text()))?;
    let limit = query.limit.unwrap_or(DEFAULT_LIMIT);
    if query.since < 0 {
        return Err(ApiError::bad_request("since must be non-negative"));
    }
    if limit <= 0 {
        return Err(ApiError::bad_request("limit must be greater than zero"));
    }
    if limit > MAX_LIMIT {
        return Err(ApiError::bad_request("limit must not exceed 500"));
    }

    // Keep the same per-call ownership behavior and error shape as the device
    // APIs: both unknown and cross-user device ids are forbidden.
    let owner: Option<(Uuid,)> = sqlx::query_as("SELECT user_id FROM devices WHERE device_id = ?")
        .bind(query.device_id)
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

    let rows = store::deliveries_since(&state.pool, query.device_id, query.since, limit)
        .await
        .map_err(ApiError::internal)?;
    let messages = rows
        .into_iter()
        .map(|row| SyncMessage {
            message_id: row.message.message_id,
            conversation_id: row.message.conversation_id,
            sender_handle: row.sender_handle,
            body: row.message.body,
            sent_at: row.message.sent_at,
            received_at: row.message.received_at,
            seq: row.delivery.seq,
        })
        .collect();

    Ok(Json(SyncResponse { messages }))
}
