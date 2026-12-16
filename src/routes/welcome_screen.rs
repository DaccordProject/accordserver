//! A space's welcome screen: a short description and up to five recommended
//! channels (each with a line of text and an emoji), shown to members on their
//! first visit. Managed with `manage_space`.

use axum::extract::{Path, State};
use axum::Json;
use serde_json::Value;

use crate::db;
use crate::error::AppError;
use crate::gateway::events::GatewayBroadcast;
use crate::middleware::auth::{AuthUser, OptionalAuthUser};
use crate::middleware::permissions::{require_membership, require_permission};
use crate::models::welcome_screen::{checked, WelcomeChannel};
use crate::state::AppState;

/// Filter out channels that were deleted or no longer belong to `space_id`.
async fn retain_existing_space_channels(
    state: &AppState,
    space_id: &str,
    channels: Vec<WelcomeChannel>,
) -> Result<Vec<WelcomeChannel>, AppError> {
    let mut kept = Vec::with_capacity(channels.len());
    for channel in channels {
        match db::channels::get_channel_row(&state.db, &channel.channel_id).await {
            Ok(row) if row.space_id.as_deref() == Some(space_id) => kept.push(channel),
            Ok(_) | Err(AppError::NotFound(_)) => {}
            Err(e) => return Err(e),
        }
    }
    Ok(kept)
}

/// GET /spaces/{space_id}/welcome-screen
pub async fn get_welcome_screen(
    state: State<AppState>,
    Path(space_id): Path<String>,
    auth: OptionalAuthUser,
) -> Result<Json<Value>, AppError> {
    let space = db::spaces::get_space_row(&state.db, &space_id).await?;
    let is_guest = auth.0.as_ref().is_some_and(|a| a.is_guest);
    let guest_allowed =
        is_guest && auth.0.as_ref().and_then(|a| a.guest_space_id.as_deref()) == Some(&space.id);
    if is_guest && (!guest_allowed || !space.allow_guest_access) {
        return Err(AppError::Forbidden(
            "guest access is disabled for this space".into(),
        ));
    }
    if !space.public && !guest_allowed {
        let user = auth
            .0
            .ok_or_else(|| AppError::Unauthorized("authentication required".into()))?;
        if !user.is_guest {
            require_membership(&state.db, &space.id, &user.user_id).await?;
        }
    }

    let mut screen = db::welcome_screens::get_welcome_screen(&state.db, &space.id).await?;
    screen.channels = retain_existing_space_channels(&state, &space.id, screen.channels).await?;
    Ok(Json(serde_json::json!({ "data": screen })))
}

/// PATCH /spaces/{space_id}/welcome-screen — replaces the given fields.
pub async fn update_welcome_screen(
    state: State<AppState>,
    Path(space_id): Path<String>,
    auth: AuthUser,
    Json(body): Json<Value>,
) -> Result<Json<Value>, AppError> {
    if auth.is_guest {
        return Err(AppError::Forbidden(
            "guest accounts cannot modify welcome screens".into(),
        ));
    }
    require_permission(&state.db, &space_id, &auth, "manage_space").await?;
    // Ensure the space exists even when an instance admin bypasses membership lookup.
    db::spaces::get_space_row(&state.db, &space_id).await?;

    let obj = body
        .as_object()
        .ok_or_else(|| AppError::BadRequest("request body must be a JSON object".into()))?;

    let mut screen = db::welcome_screens::get_welcome_screen(&state.db, &space_id).await?;

    if let Some(enabled) = obj.get("enabled") {
        screen.enabled = enabled
            .as_bool()
            .ok_or_else(|| AppError::BadRequest("enabled must be true or false".into()))?;
    }
    if let Some(description) = obj.get("description") {
        if description.is_null() {
            screen.description = None;
        } else {
            let s = description.as_str().ok_or_else(|| {
                AppError::BadRequest("description must be a string or null".into())
            })?;
            screen.description = Some(s.to_string());
        }
    }
    let channels_updated = if let Some(channels) = obj.get("channels") {
        screen.channels = serde_json::from_value(channels.clone())
            .map_err(|e| AppError::BadRequest(format!("invalid channels: {e}")))?;
        true
    } else {
        screen.channels =
            retain_existing_space_channels(&state, &space_id, screen.channels).await?;
        false
    };

    let screen = checked(screen).map_err(AppError::BadRequest)?;
    if channels_updated {
        for channel in &screen.channels {
            let row = db::channels::get_channel_row(&state.db, &channel.channel_id)
                .await
                .map_err(|e| match e {
                    AppError::NotFound(_) => AppError::BadRequest("unknown channel".into()),
                    other => other,
                })?;
            if row.space_id.as_deref() != Some(space_id.as_str()) {
                return Err(AppError::BadRequest(
                    "recommended channels must be in this space".into(),
                ));
            }
        }
    }

    db::welcome_screens::upsert_welcome_screen(&state.db, &space_id, &screen).await?;

    if let Ok(entry) = db::audit_log::create_entry(
        &state.db,
        &space_id,
        &auth.user_id,
        "welcome_screen_update",
        Some(&space_id),
        Some("space"),
        None,
        serde_json::to_string(&screen).ok().as_deref(),
    )
    .await
    {
        super::audit_log::broadcast_entry(&state, &entry).await;
    }

    if let Some(ref tx) = *state.gateway_tx.read().await {
        let _ = tx.send(GatewayBroadcast {
            space_id: Some(space_id.clone()),
            target_user_ids: None,
            event: serde_json::json!({
                "op": 0,
                "type": "welcome_screen.update",
                "data": { "space_id": space_id, "welcome_screen": screen },
            }),
            intent: "spaces".to_string(),
            required_permission: None,
        });
    }

    Ok(Json(serde_json::json!({ "data": screen })))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::welcome_screen::WelcomeScreen;

    fn channel(id: &str, line: &str) -> WelcomeChannel {
        WelcomeChannel {
            channel_id: id.into(),
            description: line.into(),
            emoji: Some(" 👋 ".into()),
        }
    }

    #[test]
    fn welcome_screens_are_checked() {
        let ok = checked(WelcomeScreen {
            enabled: true,
            description: Some("  Hi  ".into()),
            channels: vec![channel("a", " Say hello ")],
        })
        .unwrap();
        assert_eq!(ok.description.as_deref(), Some("Hi"));
        assert_eq!(ok.channels[0].description, "Say hello");
        assert_eq!(ok.channels[0].emoji.as_deref(), Some("👋"));

        let twice = WelcomeScreen {
            channels: vec![channel("a", "x"), channel("a", "y")],
            ..Default::default()
        };
        assert!(checked(twice).is_err());

        let too_many = WelcomeScreen {
            channels: (0..6).map(|i| channel(&i.to_string(), "x")).collect(),
            ..Default::default()
        };
        assert!(checked(too_many).is_err());

        let blank = WelcomeScreen {
            channels: vec![channel("a", " ")],
            ..Default::default()
        };
        assert!(checked(blank).is_err());

        let desc_too_long = WelcomeScreen {
            description: Some("a".repeat(141)),
            ..Default::default()
        };
        assert!(checked(desc_too_long).is_err());

        let chan_desc_too_long = WelcomeScreen {
            channels: vec![channel("a", &"b".repeat(51))],
            ..Default::default()
        };
        assert!(checked(chan_desc_too_long).is_err());

        let emoji_too_long = WelcomeScreen {
            channels: vec![WelcomeChannel {
                channel_id: "a".into(),
                description: "valid".into(),
                emoji: Some("e".repeat(33)),
            }],
            ..Default::default()
        };
        assert!(checked(emoji_too_long).is_err());
    }
}
