//! Super reactions: a showier reaction, counted apart from plain reactions so
//! clients that don't know them see unchanged reaction counts.

use axum::extract::{Path, State};
use axum::Json;

use crate::db;
use crate::error::AppError;
use crate::gateway::events::GatewayBroadcast;
use crate::middleware::auth::AuthUser;
use crate::middleware::permissions::{
    require_channel_membership, require_channel_permission, require_not_timed_out,
};
use crate::state::AppState;

const MAX_EMOJI_BYTES: usize = 128;
const MAX_EMOJI_CHARS: usize = 100;

fn validate_emoji(emoji: &str) -> Result<(), AppError> {
    if emoji.trim().is_empty()
        || emoji.len() > MAX_EMOJI_BYTES
        || emoji.chars().count() > MAX_EMOJI_CHARS
        || emoji.chars().any(char::is_control)
    {
        return Err(AppError::BadRequest("invalid emoji".into()));
    }
    Ok(())
}

fn reject_guest(auth: &AuthUser) -> Result<(), AppError> {
    if auth.is_guest {
        return Err(AppError::Forbidden(
            "guest accounts cannot perform this action".into(),
        ));
    }
    Ok(())
}

/// Verifies `message_id` belongs to `channel_id` and that the channel/space is
/// locally homed. Returns `Some(space_id)` for space channels or `None` for DMs.
async fn verify_local_message_in_channel(
    state: &AppState,
    channel_id: &str,
    message_id: &str,
    space_id: &str,
) -> Result<Option<String>, AppError> {
    let message = db::messages::get_message_row(&state.db, message_id).await?;
    if message.channel_id != channel_id {
        return Err(AppError::NotFound("unknown_message".into()));
    }
    if space_id.is_empty() {
        if db::federation::channel_origin(&state.db, channel_id)
            .await?
            .is_some()
        {
            return Err(AppError::BadRequest(
                "super reactions stay on this server".into(),
            ));
        }
        return Ok(None);
    }
    if db::federation::space_origin(&state.db, space_id)
        .await?
        .is_some()
    {
        return Err(AppError::BadRequest(
            "super reactions stay on this server".into(),
        ));
    }
    Ok(Some(space_id.to_string()))
}

async fn broadcast_super_reaction_event(
    state: &AppState,
    kind: &str,
    space_id: Option<String>,
    channel_id: &str,
    data: serde_json::Value,
) {
    let targets = match space_id {
        Some(_) => None,
        None => Some(
            db::dm_participants::list_participant_ids(&state.db, channel_id)
                .await
                .unwrap_or_default(),
        ),
    };
    if let Some(ref tx) = *state.gateway_tx.read().await {
        let _ = tx.send(GatewayBroadcast {
            space_id,
            target_user_ids: targets,
            event: serde_json::json!({
                "op": 0,
                "type": kind,
                "data": data,
            }),
            intent: "message_reactions".to_string(),
            required_permission: None,
        });
    }
}

/// `PUT /channels/{channel_id}/messages/{message_id}/super-reactions/{emoji}`
pub async fn add_super_reaction(
    State(state): State<AppState>,
    Path((channel_id, message_id, emoji)): Path<(String, String, String)>,
    auth: AuthUser,
) -> Result<Json<serde_json::Value>, AppError> {
    reject_guest(&auth)?;
    validate_emoji(&emoji)?;
    let space_id =
        require_channel_permission(&state.db, &channel_id, &auth, "add_reactions").await?;
    let space_opt =
        verify_local_message_in_channel(&state, &channel_id, &message_id, &space_id).await?;
    if let Some(ref sid) = space_opt {
        require_not_timed_out(&state.db, sid, &auth).await?;
    }
    if db::super_reactions::add(
        &state.db,
        state.db_is_postgres,
        &message_id,
        &auth.user_id,
        &emoji,
    )
    .await?
    {
        broadcast_super_reaction_event(
            &state,
            "super_reaction.add",
            space_opt,
            &channel_id,
            serde_json::json!({
                "channel_id": channel_id,
                "message_id": message_id,
                "user_id": auth.user_id,
                "emoji": emoji,
            }),
        )
        .await;
    }
    Ok(Json(serde_json::json!({ "data": null })))
}

/// `DELETE /channels/{channel_id}/messages/{message_id}/super-reactions/{emoji}`
pub async fn remove_super_reaction(
    State(state): State<AppState>,
    Path((channel_id, message_id, emoji)): Path<(String, String, String)>,
    auth: AuthUser,
) -> Result<Json<serde_json::Value>, AppError> {
    reject_guest(&auth)?;
    validate_emoji(&emoji)?;
    let space_id =
        require_channel_permission(&state.db, &channel_id, &auth, "view_channel").await?;
    let space_opt =
        verify_local_message_in_channel(&state, &channel_id, &message_id, &space_id).await?;
    if db::super_reactions::remove(&state.db, &message_id, &auth.user_id, &emoji).await? {
        broadcast_super_reaction_event(
            &state,
            "super_reaction.remove",
            space_opt,
            &channel_id,
            serde_json::json!({
                "channel_id": channel_id,
                "message_id": message_id,
                "user_id": auth.user_id,
                "emoji": emoji,
            }),
        )
        .await;
    }
    Ok(Json(serde_json::json!({ "data": null })))
}

/// `GET /channels/{channel_id}/messages/{message_id}/super-reactions/{emoji}`
pub async fn list_super_reactions(
    State(state): State<AppState>,
    Path((channel_id, message_id, emoji)): Path<(String, String, String)>,
    auth: AuthUser,
) -> Result<Json<serde_json::Value>, AppError> {
    reject_guest(&auth)?;
    validate_emoji(&emoji)?;
    require_channel_membership(&state.db, &channel_id, &auth.user_id).await?;
    let message = db::messages::get_message_row(&state.db, &message_id).await?;
    if message.channel_id != channel_id {
        return Err(AppError::NotFound("unknown_message".into()));
    }
    let user_ids = db::super_reactions::list_users(&state.db, &message_id, &emoji).await?;
    Ok(Json(serde_json::json!({ "data": user_ids })))
}

/// `DELETE /channels/{channel_id}/messages/{message_id}/super-reactions/{emoji}/{user_id}`
pub async fn remove_user_super_reaction(
    State(state): State<AppState>,
    Path((channel_id, message_id, emoji, user_id)): Path<(String, String, String, String)>,
    auth: AuthUser,
) -> Result<Json<serde_json::Value>, AppError> {
    reject_guest(&auth)?;
    validate_emoji(&emoji)?;
    let space_id =
        require_channel_permission(&state.db, &channel_id, &auth, "manage_messages").await?;
    if space_id.is_empty() && user_id != auth.user_id {
        return Err(AppError::Forbidden(
            "cannot remove another user's super reaction in a DM".into(),
        ));
    }
    let space_opt =
        verify_local_message_in_channel(&state, &channel_id, &message_id, &space_id).await?;
    if db::super_reactions::remove(&state.db, &message_id, &user_id, &emoji).await? {
        broadcast_super_reaction_event(
            &state,
            "super_reaction.remove",
            space_opt,
            &channel_id,
            serde_json::json!({
                "channel_id": channel_id,
                "message_id": message_id,
                "user_id": user_id,
                "emoji": emoji,
            }),
        )
        .await;
    }
    Ok(Json(serde_json::json!({ "data": null })))
}

/// `DELETE /channels/{channel_id}/messages/{message_id}/super-reactions`
pub async fn remove_all_super_reactions(
    State(state): State<AppState>,
    Path((channel_id, message_id)): Path<(String, String)>,
    auth: AuthUser,
) -> Result<Json<serde_json::Value>, AppError> {
    reject_guest(&auth)?;
    let space_id =
        require_channel_permission(&state.db, &channel_id, &auth, "manage_messages").await?;
    if space_id.is_empty() {
        return Err(AppError::Forbidden(
            "cannot clear all super reactions in a DM".into(),
        ));
    }
    let space_opt =
        verify_local_message_in_channel(&state, &channel_id, &message_id, &space_id).await?;
    if db::super_reactions::remove_all(&state.db, &message_id).await? {
        broadcast_super_reaction_event(
            &state,
            "super_reaction.clear",
            space_opt,
            &channel_id,
            serde_json::json!({
                "channel_id": channel_id,
                "message_id": message_id,
            }),
        )
        .await;
    }
    Ok(Json(serde_json::json!({ "data": null })))
}
