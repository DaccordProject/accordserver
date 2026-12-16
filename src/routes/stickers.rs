//! Stickers: images a space's members with `manage_emojis` upload, sent one
//! per message. A member may also send a sticker of another space they belong
//! to (with `use_external_stickers` or `use_external_emojis` in the channel).

use axum::extract::{Path, State};
use axum::Json;
use serde::Deserialize;
use serde_json::Value;

use crate::db;
use crate::db::stickers::{NewSticker, Sticker};
use crate::error::AppError;
use crate::gateway::events::GatewayBroadcast;
use crate::middleware::auth::AuthUser;
use crate::middleware::permissions::{
    require_channel_permission, require_not_timed_out, require_permission,
    resolve_channel_permissions, slowmode_cooldown_ms,
};
use crate::models::message::CreateMessage;
use crate::models::permission::has_permission;
use crate::state::AppState;
use crate::storage;

use super::messages::messages_to_json;

/// Most stickers per space.
pub const MAX_STICKERS: i64 = 60;

#[derive(Debug, Deserialize)]
pub struct CreateSticker {
    pub name: String,
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default)]
    pub tags: Option<String>,
    /// The image as a `data:` URI (PNG, GIF or WebP).
    pub image: String,
}

#[derive(Debug, Default, Deserialize)]
pub struct UpdateSticker {
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default)]
    pub tags: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
pub struct SendSticker {
    #[serde(default)]
    pub reply_to: Option<String>,
}

/// Checks and trims a sticker's texts: a 2–30 character name, a description of
/// up to 100 and a tag of up to 50 (empty ones dropped). Control characters are
/// rejected across all fields.
pub fn checked_texts(
    name: &str,
    description: Option<&str>,
    tags: Option<&str>,
) -> Result<(String, Option<String>, Option<String>), String> {
    let name = name.trim().to_string();
    if !(2..=30).contains(&name.chars().count()) {
        return Err("a sticker needs a name of 2-30 characters".into());
    }
    if name.chars().any(char::is_control) {
        return Err("a sticker name must not contain control characters".into());
    }
    let clean = |value: Option<&str>, max: usize, what: &str| -> Result<Option<String>, String> {
        let value = value.map(str::trim).filter(|v| !v.is_empty());
        if value.is_some_and(|v| v.chars().count() > max) {
            return Err(format!("a sticker {what} has at most {max} characters"));
        }
        if value.is_some_and(|v| v.chars().any(char::is_control)) {
            return Err(format!(
                "a sticker {what} must not contain control characters"
            ));
        }
        Ok(value.map(str::to_string))
    };
    Ok((
        name,
        clean(description, 100, "description")?,
        clean(tags, 50, "tag")?,
    ))
}

async fn require_local_space(state: &AppState, space_id: &str) -> Result<(), AppError> {
    if crate::db::federation::space_origin(&state.db, space_id)
        .await?
        .is_some()
    {
        return Err(AppError::Forbidden(
            "sticker management must be performed on the space's home server".to_string(),
        ));
    }
    Ok(())
}

async fn broadcast(state: &AppState, space_id: &str, event_type: &str, data: Value) {
    if let Some(ref tx) = *state.gateway_tx.read().await {
        let _ = tx.send(GatewayBroadcast {
            space_id: Some(space_id.to_string()),
            target_user_ids: None,
            event: serde_json::json!({ "op": 0, "type": event_type, "data": data }),
            intent: "emojis".to_string(),
            required_permission: None,
        });
    }
}

async fn record_audit_log(
    state: &AppState,
    space_id: &str,
    user_id: &str,
    action_type: &str,
    sticker_id: &str,
    changes: Option<Value>,
) {
    let changes_str = changes.map(|v| v.to_string());
    if let Ok(entry) = db::audit_log::create_entry(
        &state.db,
        space_id,
        user_id,
        action_type,
        Some(sticker_id),
        Some("sticker"),
        None,
        changes_str.as_deref(),
    )
    .await
    {
        super::audit_log::broadcast_entry(state, &entry).await;
    }
}

async fn space_sticker(
    state: &AppState,
    space_id: &str,
    sticker_id: &str,
) -> Result<Sticker, AppError> {
    let sticker = db::stickers::get(&state.db, sticker_id).await?;
    if sticker.space_id != space_id {
        return Err(AppError::NotFound("unknown sticker".into()));
    }
    Ok(sticker)
}

/// GET /spaces/{space_id}/stickers
pub async fn list_stickers(
    state: State<AppState>,
    Path(space_id): Path<String>,
    auth: AuthUser,
) -> Result<Json<Value>, AppError> {
    require_permission(&state.db, &space_id, &auth, "view_channel").await?;
    let stickers = db::stickers::list(&state.db, &space_id).await?;
    Ok(Json(serde_json::json!({ "data": stickers })))
}

/// GET /spaces/{space_id}/stickers/{sticker_id}
pub async fn get_sticker(
    state: State<AppState>,
    Path((space_id, sticker_id)): Path<(String, String)>,
    auth: AuthUser,
) -> Result<Json<Value>, AppError> {
    require_permission(&state.db, &space_id, &auth, "view_channel").await?;
    let sticker = space_sticker(&state, &space_id, &sticker_id).await?;
    Ok(Json(serde_json::json!({ "data": sticker })))
}

/// POST /spaces/{space_id}/stickers
pub async fn create_sticker(
    state: State<AppState>,
    Path(space_id): Path<String>,
    auth: AuthUser,
    Json(input): Json<CreateSticker>,
) -> Result<Json<Value>, AppError> {
    require_permission(&state.db, &space_id, &auth, "manage_emojis").await?;
    require_local_space(&state, &space_id).await?;
    let (name, description, tags) = checked_texts(
        &input.name,
        input.description.as_deref(),
        input.tags.as_deref(),
    )
    .map_err(AppError::BadRequest)?;
    if db::stickers::count(&state.db, &space_id).await? >= MAX_STICKERS {
        return Err(AppError::BadRequest(format!(
            "a space has at most {MAX_STICKERS} stickers"
        )));
    }
    let id = crate::snowflake::generate();
    let max_size = state.settings.load().max_emoji_size.max(0) as usize;
    let (image, format, _size) = storage::save_base64_sticker(
        &state,
        &auth.user_id,
        &space_id,
        &id,
        &input.image,
        max_size,
    )
    .await?;
    let sticker = match db::stickers::create_within_limit(
        &state.db,
        &NewSticker {
            id: &id,
            space_id: &space_id,
            creator_id: &auth.user_id,
            name: &name,
            description: description.as_deref(),
            tags: tags.as_deref(),
            image: &image,
            format,
        },
        MAX_STICKERS,
    )
    .await
    {
        Ok(sticker) => sticker,
        Err(err) => {
            let _ =
                storage::delete_space_sticker_file(&state.storage_path, &space_id, &image).await;
            return Err(err);
        }
    };
    record_audit_log(
        &state,
        &space_id,
        &auth.user_id,
        "sticker_create",
        &sticker.id,
        Some(serde_json::json!({ "name": sticker.name, "format": sticker.format })),
    )
    .await;
    let json = serde_json::to_value(&sticker).unwrap_or(Value::Null);
    broadcast(&state, &space_id, "sticker.create", json.clone()).await;
    Ok(Json(serde_json::json!({ "data": json })))
}

/// PATCH /spaces/{space_id}/stickers/{sticker_id}
pub async fn update_sticker(
    state: State<AppState>,
    Path((space_id, sticker_id)): Path<(String, String)>,
    auth: AuthUser,
    Json(input): Json<UpdateSticker>,
) -> Result<Json<Value>, AppError> {
    require_permission(&state.db, &space_id, &auth, "manage_emojis").await?;
    require_local_space(&state, &space_id).await?;
    let sticker = space_sticker(&state, &space_id, &sticker_id).await?;
    let (name, description, tags) = checked_texts(
        input.name.as_deref().unwrap_or(&sticker.name),
        input
            .description
            .as_deref()
            .or(sticker.description.as_deref()),
        input.tags.as_deref().or(sticker.tags.as_deref()),
    )
    .map_err(AppError::BadRequest)?;
    db::stickers::update(
        &state.db,
        &sticker.id,
        &name,
        description.as_deref(),
        tags.as_deref(),
    )
    .await?;
    let updated = db::stickers::get(&state.db, &sticker.id).await?;
    record_audit_log(
        &state,
        &space_id,
        &auth.user_id,
        "sticker_update",
        &updated.id,
        Some(serde_json::json!({
            "name": updated.name,
            "description": updated.description,
            "tags": updated.tags,
        })),
    )
    .await;
    let json = serde_json::to_value(&updated).unwrap_or(Value::Null);
    broadcast(&state, &space_id, "sticker.update", json.clone()).await;
    Ok(Json(serde_json::json!({ "data": json })))
}

/// DELETE /spaces/{space_id}/stickers/{sticker_id}
pub async fn delete_sticker(
    state: State<AppState>,
    Path((space_id, sticker_id)): Path<(String, String)>,
    auth: AuthUser,
) -> Result<Json<Value>, AppError> {
    require_permission(&state.db, &space_id, &auth, "manage_emojis").await?;
    require_local_space(&state, &space_id).await?;
    let sticker = space_sticker(&state, &space_id, &sticker_id).await?;
    db::stickers::delete(&state.db, &sticker.id).await?;
    if let Err(err) =
        storage::delete_space_sticker_file(&state.storage_path, &space_id, &sticker.image).await
    {
        tracing::warn!(
            sticker_id = %sticker.id,
            space_id = %space_id,
            error = %err,
            "failed to delete sticker file from storage"
        );
    }
    record_audit_log(
        &state,
        &space_id,
        &auth.user_id,
        "sticker_delete",
        &sticker.id,
        Some(serde_json::json!({ "name": sticker.name })),
    )
    .await;
    broadcast(
        &state,
        &space_id,
        "sticker.delete",
        serde_json::json!({ "id": sticker.id, "space_id": space_id }),
    )
    .await;
    Ok(Json(serde_json::json!({ "data": null })))
}

/// POST /channels/{channel_id}/stickers/{sticker_id} — sends the sticker as
/// a message.
pub async fn send_sticker(
    state: State<AppState>,
    Path((channel_id, sticker_id)): Path<(String, String)>,
    auth: AuthUser,
    body: Option<Json<SendSticker>>,
) -> Result<Json<Value>, AppError> {
    let space_id =
        require_channel_permission(&state.db, &channel_id, &auth, "send_messages").await?;
    if space_id.is_empty() {
        return Err(AppError::BadRequest(
            "stickers are only available in space channels".into(),
        ));
    }
    require_local_space(&state, &space_id).await?;
    require_not_timed_out(&state.db, &space_id, &auth).await?;

    let channel = db::channels::get_channel_row(&state.db, &channel_id).await?;
    if channel.channel_type == "category" {
        return Err(AppError::BadRequest(
            "cannot send stickers in a category channel".into(),
        ));
    }

    let sticker = db::stickers::get(&state.db, &sticker_id).await?;
    if sticker.space_id != space_id {
        // Another space's sticker: the sender must have access to its space,
        // and have external sticker/emoji permission in the target channel.
        require_permission(&state.db, &sticker.space_id, &auth, "view_channel").await?;
        if !auth.is_admin {
            let perms =
                resolve_channel_permissions(&state.db, &channel_id, &space_id, &auth.user_id)
                    .await?;
            if !has_permission(&perms, "use_external_stickers")
                && !has_permission(&perms, "use_external_emojis")
            {
                return Err(AppError::Forbidden(
                    "missing permission: use_external_stickers".into(),
                ));
            }
        }
    }

    let reply_to = body
        .and_then(|b| b.0.reply_to)
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    if let Some(ref reply_id) = reply_to {
        let target = db::messages::get_message_row(&state.db, reply_id)
            .await
            .map_err(|_| {
                AppError::BadRequest("reply_to message not found in this channel".into())
            })?;
        if target.channel_id != channel_id {
            return Err(AppError::BadRequest(
                "reply_to message not found in this channel".into(),
            ));
        }
    }

    let cooldown_ms = slowmode_cooldown_ms(&state.db, &channel, &auth).await?;
    let message = CreateMessage {
        content: String::new(),
        tts: None,
        embeds: None,
        reply_to,
        thread_id: None,
        title: None,
    };
    let row = db::messages::create_message(
        &state.db,
        &channel_id,
        &auth.user_id,
        Some(&space_id),
        &message,
        cooldown_ms,
    )
    .await?;
    if let Err(err) = db::stickers::attach(&state.db, &row.id, &sticker.id).await {
        let _ = db::messages::delete_message(&state.db, &row.id).await;
        return Err(err);
    }
    let json = messages_to_json(&state.db, &[row], Some(&auth.user_id))
        .await?
        .into_iter()
        .next()
        .unwrap_or(Value::Null);
    if let Some(ref tx) = *state.gateway_tx.read().await {
        let _ = tx.send(GatewayBroadcast {
            space_id: Some(space_id),
            target_user_ids: None,
            event: serde_json::json!({ "op": 0, "type": "message.create", "data": json }),
            intent: "messages".to_string(),
            required_permission: None,
        });
    }
    Ok(Json(serde_json::json!({ "data": json })))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sticker_texts_are_checked() {
        let (name, description, tags) = checked_texts(" Party ", Some("  "), Some(" 🎉 ")).unwrap();
        assert_eq!(name, "Party");
        assert_eq!(description, None);
        assert_eq!(tags.as_deref(), Some("🎉"));
        assert!(checked_texts("x", None, None).is_err());
        assert!(checked_texts(&"x".repeat(31), None, None).is_err());
        assert!(checked_texts("ok", Some(&"d".repeat(101)), None).is_err());
        assert!(checked_texts("ok", None, Some(&"t".repeat(51))).is_err());
        assert!(checked_texts("bad\nname", None, None).is_err());
        assert!(checked_texts("ok", Some("bad\0desc"), None).is_err());
        assert!(checked_texts("ok", None, Some("bad\rtag")).is_err());
    }
}
