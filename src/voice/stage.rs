//! Stage channels: a voice channel with an audience. Everyone joins in the
//! audience, suppressed (enforced in LiveKit like any other loss of `speak`).
//! Members raise a hand to ask to speak; stage moderators — members with
//! `mute_members` on the channel — bring people up, send them back to the
//! audience, and may step up themselves.

use axum::extract::{Path, State};
use axum::Json;
use serde::Deserialize;

use crate::db;
use crate::error::AppError;
use crate::middleware::auth::AuthUser;
use crate::middleware::permissions::{
    require_channel_permission, require_hierarchy, require_not_timed_out,
    resolve_member_permissions_with_admin,
};
use crate::state::AppState;

/// Channel types members connect to by voice.
pub fn is_voice_type(channel_type: &str) -> bool {
    matches!(channel_type, "voice" | "stage")
}

/// Whether `channel_id` is a stage channel.
pub async fn is_stage(state: &AppState, channel_id: &str) -> bool {
    db::channels::get_channel_row(&state.db, channel_id)
        .await
        .is_ok_and(|c| c.channel_type == "stage")
}

fn now_rfc3339() -> String {
    chrono::Utc::now()
        .format("%Y-%m-%dT%H:%M:%S+00:00")
        .to_string()
}

#[derive(Debug, Deserialize)]
pub struct StageVoiceUpdate {
    /// `false` brings the member up to speak, `true` sends them back to the
    /// audience.
    pub suppress: Option<bool>,
    /// Raise (`true`) or lower (`false`) one's own hand.
    pub request_to_speak: Option<bool>,
}

/// `PATCH /spaces/{space_id}/voice-states/{user_id}` (`@me` for oneself).
pub async fn update_stage_voice_state(
    State(state): State<AppState>,
    Path((space_id, user_id)): Path<(String, String)>,
    auth: AuthUser,
    Json(input): Json<StageVoiceUpdate>,
) -> Result<Json<serde_json::Value>, AppError> {
    if auth.is_guest {
        return Err(AppError::Forbidden(
            "guest accounts cannot perform this action".into(),
        ));
    }

    // Verify space existence and caller membership before inspecting
    // `voice_states`, so non-members cannot probe who is connected to voice.
    resolve_member_permissions_with_admin(&state.db, &space_id, &auth.user_id, auth.is_admin)
        .await?;

    let target = if user_id == "@me" {
        auth.user_id.clone()
    } else {
        user_id
    };
    let is_self = target == auth.user_id;

    let current = crate::voice::state::get_user_voice_state(&state, &target)
        .filter(|vs| vs.space_id.as_deref() == Some(space_id.as_str()))
        .ok_or_else(|| AppError::NotFound("user is not in voice in this space".into()))?;
    let channel_id = current
        .channel_id
        .clone()
        .filter(|id| !id.is_empty())
        .ok_or_else(|| AppError::NotFound("user is not in voice in this space".into()))?;

    // Do not reveal that a member is connected to a private channel the caller
    // cannot view.
    if !is_self
        && require_channel_permission(&state.db, &channel_id, &auth, "view_channel")
            .await
            .is_err()
    {
        return Err(AppError::NotFound(
            "user is not in voice in this space".into(),
        ));
    }

    let moderator = require_channel_permission(&state.db, &channel_id, &auth, "mute_members")
        .await
        .is_ok();
    if !is_self && !moderator {
        return Err(AppError::Forbidden(
            "only stage moderators can change who speaks".into(),
        ));
    }
    if !is_stage(&state, &channel_id).await {
        return Err(AppError::BadRequest("channel_not_stage".into()));
    }

    if !is_self {
        if input.request_to_speak.is_some() {
            return Err(AppError::BadRequest("members raise their own hand".into()));
        }
        require_hierarchy(&state.db, &space_id, &auth, &target).await?;
        if input.suppress == Some(false) {
            if let Some(target_auth) = crate::voice::moderation::auth_for(&state, &target).await {
                require_not_timed_out(&state.db, &space_id, &target_auth)
                    .await
                    .map_err(|_| {
                        AppError::Forbidden("target user is timed out in this space".into())
                    })?;
            }
        }
    } else {
        if input.suppress == Some(false) {
            if !moderator {
                return Err(AppError::Forbidden(
                    "raise your hand and wait to be invited to speak".into(),
                ));
            }
            require_not_timed_out(&state.db, &space_id, &auth).await?;
        }
        if input.request_to_speak == Some(true) {
            require_not_timed_out(&state.db, &space_id, &auth).await?;
            require_channel_permission(&state.db, &channel_id, &auth, "speak").await?;
        }
    }

    let (updated, local_changed) = {
        let mut entry = state
            .voice_states
            .get_mut(&target)
            .filter(|e| {
                e.session_id == current.session_id
                    && e.channel_id.as_deref() == Some(channel_id.as_str())
            })
            .ok_or_else(|| AppError::NotFound("user is not in voice in this space".into()))?;

        let speakers = &state.security.stage_speakers;
        let prev_request = entry.request_to_speak_timestamp.clone();
        let prev_video = entry.self_video;
        let prev_stream = entry.self_stream;

        match input.suppress {
            Some(false) => {
                speakers.insert(current.session_id.clone());
            }
            Some(true) => {
                speakers.remove(&current.session_id);
                entry.self_video = false;
                entry.self_stream = false;
            }
            None => {}
        }

        let mut request = entry.request_to_speak_timestamp.clone();
        if let Some(raise) = input.request_to_speak {
            request = if raise {
                request.or_else(|| Some(now_rfc3339()))
            } else {
                None
            };
        }
        // Speakers have nothing to ask for; going either way settles the hand.
        if input.suppress.is_some() || speakers.contains(&current.session_id) {
            request = None;
        }

        let changed = request != prev_request
            || entry.self_video != prev_video
            || entry.self_stream != prev_stream;
        entry.request_to_speak_timestamp = request;
        (entry.clone(), changed)
    };

    crate::voice::moderation::sync_session(&state, &updated).await;
    let live = crate::voice::state::get_user_voice_state(&state, &target)
        .filter(|vs| vs.session_id == current.session_id);
    let latest = match live {
        Some(latest) => {
            // `sync_session` announces mute/deaf/suppress flag changes; a hand
            // raise or local clear without a moderation flag change still needs
            // announcing.
            let flags_unchanged = latest.mute == updated.mute
                && latest.deaf == updated.deaf
                && latest.suppress == updated.suppress;
            if local_changed && flags_unchanged {
                crate::routes::voice::broadcast_voice_state_update(
                    &state,
                    &channel_id,
                    Some(&space_id),
                    &latest,
                )
                .await;
            }
            latest
        }
        None => updated,
    };

    Ok(Json(serde_json::json!({ "data": latest })))
}
