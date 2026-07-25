//! Conversation creation and membership-scoped listing (spec §11, §11.1).

use std::collections::HashSet;

use axum::{extract::State, http::StatusCode};
use serde::{Deserialize, Serialize};
use sqlx::FromRow;
use uuid::Uuid;

use super::{ApiError, AppState, Json, auth::AuthenticatedUser};
use time::OffsetDateTime;

#[derive(Debug, Deserialize)]
pub struct CreateConversationRequest {
    pub member_handles: Vec<String>,
}

#[derive(Debug, Serialize)]
pub struct CreateConversationResponse {
    pub conversation_id: Uuid,
}

#[derive(Debug, Serialize)]
pub struct ListConversationsResponse {
    pub conversations: Vec<Conversation>,
}

#[derive(Debug, Serialize)]
pub struct Conversation {
    pub conversation_id: Uuid,
    pub member_handles: Vec<String>,
}

#[derive(Debug, FromRow)]
struct ConversationMemberRow {
    conversation_id: Uuid,
    handle: String,
}

/// `POST /v1/conversations`.
///
/// Membership is static after creation. The creator is always added by the
/// server, so an empty member list is rejected and explicitly naming the
/// creator is rejected rather than silently accepting a duplicate. Handles
/// are exact-match and duplicate handles are rejected before persistence.
pub async fn create(
    State(state): State<AppState>,
    user: AuthenticatedUser,
    Json(body): Json<CreateConversationRequest>,
) -> Result<(StatusCode, Json<CreateConversationResponse>), ApiError> {
    if body.member_handles.is_empty() {
        return Err(ApiError::bad_request(
            "member_handles must contain at least one handle",
        ));
    }

    let mut seen = HashSet::with_capacity(body.member_handles.len());
    for handle in &body.member_handles {
        if !seen.insert(handle.as_str()) {
            return Err(ApiError::bad_request(format!(
                "duplicate member handle: {handle}"
            )));
        }
    }

    let mut tx = state.pool.begin().await.map_err(ApiError::internal)?;
    let creator_handle: String = sqlx::query_scalar("SELECT handle FROM users WHERE user_id = ?")
        .bind(user.0)
        .fetch_one(&mut *tx)
        .await
        .map_err(ApiError::internal)?;
    if body
        .member_handles
        .iter()
        .any(|handle| handle == &creator_handle)
    {
        return Err(ApiError::bad_request(
            "creator is added automatically and must not be listed",
        ));
    }

    let mut member_ids = Vec::with_capacity(body.member_handles.len() + 1);
    member_ids.push(user.0);
    for handle in &body.member_handles {
        let user_id: Option<Uuid> =
            sqlx::query_scalar("SELECT user_id FROM users WHERE handle = ?")
                .bind(handle)
                .fetch_optional(&mut *tx)
                .await
                .map_err(ApiError::internal)?;
        let user_id = user_id
            .ok_or_else(|| ApiError::unknown_handle(format!("unknown member handle: {handle}")))?;
        member_ids.push(user_id);
    }

    let conversation_id = Uuid::new_v4();
    sqlx::query("INSERT INTO conversations (conversation_id, created_at) VALUES (?, ?)")
        .bind(conversation_id)
        .bind(OffsetDateTime::now_utc())
        .execute(&mut *tx)
        .await
        .map_err(ApiError::internal)?;
    for member_id in member_ids {
        sqlx::query("INSERT INTO conversation_members (conversation_id, user_id) VALUES (?, ?)")
            .bind(conversation_id)
            .bind(member_id)
            .execute(&mut *tx)
            .await
            .map_err(ApiError::internal)?;
    }
    tx.commit().await.map_err(ApiError::internal)?;

    Ok((
        StatusCode::CREATED,
        Json(CreateConversationResponse { conversation_id }),
    ))
}

/// `GET /v1/conversations` — list only conversations in which the
/// authenticated user has a membership row. Conversations and handles are
/// returned in deterministic order for stable fresh-install bootstrapping.
pub async fn list(
    State(state): State<AppState>,
    user: AuthenticatedUser,
) -> Result<Json<ListConversationsResponse>, ApiError> {
    let rows: Vec<ConversationMemberRow> = sqlx::query_as(
        "SELECT c.conversation_id, member.handle
         FROM conversations c
         JOIN conversation_members mine
           ON mine.conversation_id = c.conversation_id AND mine.user_id = ?
         JOIN conversation_members cm ON cm.conversation_id = c.conversation_id
         JOIN users member ON member.user_id = cm.user_id
         ORDER BY c.created_at ASC, c.conversation_id ASC, member.handle ASC",
    )
    .bind(user.0)
    .fetch_all(&state.pool)
    .await
    .map_err(ApiError::internal)?;

    let mut conversations: Vec<Conversation> = Vec::new();
    for row in rows {
        if let Some(conversation) = conversations.last_mut()
            && conversation.conversation_id == row.conversation_id
        {
            conversation.member_handles.push(row.handle);
            continue;
        }
        conversations.push(Conversation {
            conversation_id: row.conversation_id,
            member_handles: vec![row.handle],
        });
    }

    Ok(Json(ListConversationsResponse { conversations }))
}
