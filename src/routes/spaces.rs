use axum::extract::{Path, State};
use axum::Json;

use crate::db;
use crate::error::AppError;
use crate::gateway::events::GatewayBroadcast;
use crate::middleware::auth::{AuthUser, OptionalAuthUser};
use crate::middleware::permissions::{require_membership, require_permission};
use crate::models::channel::{ChannelPositionUpdate, ChannelRow, CreateChannel};
use crate::models::permission::PermissionOverwrite;
use crate::models::space::{CreateSpace, SpaceRow, UpdateSpace};
use crate::state::AppState;
use crate::storage;

/// Serializes space rows with live membership metadata using grouped queries.
/// This keeps aggregate work out of ordinary database lookups and avoids
/// loading complete rosters into the response.
pub(crate) async fn spaces_with_metadata(
    state: &AppState,
    spaces: Vec<SpaceRow>,
) -> Result<Vec<serde_json::Value>, AppError> {
    let space_ids: Vec<String> = spaces.iter().map(|space| space.id.clone()).collect();
    let member_counts = db::spaces::count_members_by_space(&state.db, &space_ids).await?;
    let online_user_ids: Vec<String> = state
        .presences
        .iter()
        .filter(|entry| {
            let status = entry.value().status.as_str();
            status != "offline" && status != "invisible"
        })
        .map(|entry| entry.key().clone())
        .collect();
    let presence_counts =
        db::spaces::count_memberships_by_space(&state.db, &online_user_ids).await?;

    Ok(spaces
        .into_iter()
        .map(|space| {
            let member_count = member_counts.get(&space.id).copied().unwrap_or(0);
            let presence_count = presence_counts.get(&space.id).copied().unwrap_or(0);
            let mut value = serde_json::to_value(space).unwrap_or_default();
            value["member_count"] = serde_json::json!(member_count);
            value["presence_count"] = serde_json::json!(presence_count);
            value
        })
        .collect())
}

pub async fn create_space(
    state: State<AppState>,
    auth: AuthUser,
    Json(input): Json<CreateSpace>,
) -> Result<Json<serde_json::Value>, AppError> {
    // A guest's synthetic user id has no users row, so it cannot own a space.
    if auth.is_guest {
        return Err(AppError::Forbidden("guests cannot create spaces".into()));
    }
    if !state.settings.load().allow_user_space_creation && !auth.is_admin {
        return Err(AppError::Forbidden(
            "only server administrators can create spaces".into(),
        ));
    }
    // Input validation
    let name = input.name.trim();
    if name.is_empty() || name.len() > 100 {
        return Err(AppError::BadRequest(
            "space name must be between 1 and 100 characters".into(),
        ));
    }
    if let Some(ref slug) = input.slug {
        if slug.len() > 100 {
            return Err(AppError::BadRequest(
                "slug must be at most 100 characters".into(),
            ));
        }
    }
    if let Some(ref desc) = input.description {
        if desc.len() > 1000 {
            return Err(AppError::BadRequest(
                "description must be at most 1000 characters".into(),
            ));
        }
    }

    let space = db::spaces::create_space(&state.db, &auth.user_id, &input).await?;
    announce_owner_join(&state, &space.id, &auth.user_id).await;
    let mut spaces = spaces_with_metadata(&state, vec![space]).await?;
    Ok(Json(serde_json::json!({
        "data": spaces.pop().unwrap_or_default()
    })))
}

/// Announces the creator's membership to their own open gateway sessions via
/// `member.join` so they refresh their subscribed `space_ids` immediately
/// instead of missing events for the new space until reconnecting.
async fn announce_owner_join(state: &AppState, space_id: &str, owner_id: &str) {
    let Ok(user) = db::users::get_user(&state.db, owner_id).await else {
        return;
    };
    let joined_at = db::members::get_member_row(&state.db, space_id, owner_id)
        .await
        .map(|m| m.joined_at)
        .ok();
    if let Some(ref dispatcher) = *state.gateway_tx.read().await {
        let _ = dispatcher.send(GatewayBroadcast {
            space_id: Some(space_id.to_string()),
            target_user_ids: Some(vec![owner_id.to_string()]),
            event: serde_json::json!({
                "op": 0,
                "type": "member.join",
                "data": {
                    "space_id": space_id,
                    "user": user,
                    "joined_at": joined_at
                }
            }),
            intent: "members".to_string(),
            required_permission: None,
        });
    }
}

pub async fn get_space(
    state: State<AppState>,
    Path(id_or_slug): Path<String>,
    auth: OptionalAuthUser,
) -> Result<Json<serde_json::Value>, AppError> {
    // Try ID lookup first, fall back to slug lookup
    let space = match db::spaces::get_space_row(&state.db, &id_or_slug).await {
        Ok(s) => s,
        Err(AppError::NotFound(_)) => db::spaces::get_space_by_slug(&state.db, &id_or_slug).await?,
        Err(e) => return Err(e),
    };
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
    let mut spaces = spaces_with_metadata(&state, vec![space]).await?;
    Ok(Json(serde_json::json!({
        "data": spaces.pop().unwrap_or_default()
    })))
}

pub async fn update_space(
    state: State<AppState>,
    Path(space_id): Path<String>,
    auth: AuthUser,
    Json(mut input): Json<UpdateSpace>,
) -> Result<Json<serde_json::Value>, AppError> {
    require_permission(&state.db, &space_id, &auth, "manage_space").await?;

    let max_avatar_size = state.settings.load().max_avatar_size as usize;

    // Process icon data URI
    if let Some(ref icon) = input.icon {
        if icon.starts_with("data:") {
            let old_space = db::spaces::get_space_row(&state.db, &space_id).await?;
            if let Some(ref old_icon) = old_space.icon {
                let _ = storage::delete_file(&state.storage_path, old_icon).await;
            }
            let (url, _, _, _) = storage::save_avatar_image(
                &state,
                &auth.user_id,
                Some(&space_id),
                "icons",
                &space_id,
                icon,
                max_avatar_size,
            )
            .await?;
            input.icon = Some(url);
        } else if icon.is_empty() {
            let old_space = db::spaces::get_space_row(&state.db, &space_id).await?;
            if let Some(ref old_icon) = old_space.icon {
                let _ = storage::delete_file(&state.storage_path, old_icon).await;
            }
            storage::delete_avatar(&state.storage_path, "icons", &space_id).await?;
            // Keep as Some("") — DB layer will treat empty string as NULL
        }
    }

    // Process banner data URI
    if let Some(ref banner) = input.banner {
        if banner.starts_with("data:") {
            let old_space = db::spaces::get_space_row(&state.db, &space_id).await?;
            if let Some(ref old_banner) = old_space.banner {
                let _ = storage::delete_file(&state.storage_path, old_banner).await;
            }
            let (url, _, _, _) = storage::save_avatar_image(
                &state,
                &auth.user_id,
                Some(&space_id),
                "banners",
                &space_id,
                banner,
                max_avatar_size,
            )
            .await?;
            input.banner = Some(url);
        } else if banner.is_empty() {
            let old_space = db::spaces::get_space_row(&state.db, &space_id).await?;
            if let Some(ref old_banner) = old_space.banner {
                let _ = storage::delete_file(&state.storage_path, old_banner).await;
            }
            storage::delete_avatar(&state.storage_path, "banners", &space_id).await?;
            // Keep as Some("") — DB layer will treat empty string as NULL
        }
    }

    let space =
        db::spaces::update_space(&state.db, &space_id, &input, state.db_is_postgres).await?;
    let mut spaces = spaces_with_metadata(&state, vec![space]).await?;
    let space = spaces.pop().unwrap_or_default();

    // Broadcast space.update to space members
    if let Some(ref dispatcher) = *state.gateway_tx.read().await {
        let event = serde_json::json!({
            "op": 0,
            "type": "space.update",
            "data": space.clone()
        });
        let _ = dispatcher.send(GatewayBroadcast {
            space_id: Some(space_id),
            target_user_ids: None,
            event,
            intent: "spaces".to_string(),
            required_permission: None,
        });
    }

    Ok(Json(serde_json::json!({ "data": space })))
}

pub async fn delete_space(
    state: State<AppState>,
    Path(space_id): Path<String>,
    auth: AuthUser,
) -> Result<Json<serde_json::Value>, AppError> {
    let space = db::spaces::get_space_row(&state.db, &space_id).await?;
    if space.owner_id != auth.user_id && !auth.is_admin {
        return Err(AppError::Forbidden("you do not own this space".to_string()));
    }
    // Broadcast space.delete before deleting so members still exist
    if let Some(ref dispatcher) = *state.gateway_tx.read().await {
        let event = serde_json::json!({
            "op": 0,
            "type": "space.delete",
            "data": { "id": space_id }
        });
        let _ = dispatcher.send(GatewayBroadcast {
            space_id: Some(space_id.clone()),
            target_user_ids: None,
            event,
            intent: "spaces".to_string(),
            required_permission: None,
        });
    }

    db::spaces::delete_space(&state.db, &space_id).await?;
    // The space's voice channels are gone with it; clear out anyone still in
    // one of their LiveKit rooms.
    crate::security::revoke_space_voice_access(&state, &space_id, None).await;
    Ok(Json(serde_json::json!({ "data": null })))
}

pub async fn list_channels(
    state: State<AppState>,
    Path(space_id): Path<String>,
    auth: OptionalAuthUser,
) -> Result<Json<serde_json::Value>, AppError> {
    let space = db::spaces::get_space_row(&state.db, &space_id).await?;
    if let Some(user) = auth.0.as_ref() {
        if user.is_guest {
            require_permission(&state.db, &space_id, user, "view_channel").await?;
            if !space.allow_guest_access {
                return Err(AppError::Forbidden("guest access is disabled".into()));
            }
        } else {
            require_membership(&state.db, &space_id, &user.user_id).await?;
        }
    } else if !space.public {
        return Err(AppError::Unauthorized("authentication required".into()));
    }
    let mut channels = Vec::new();
    for channel in db::channels::list_channels_in_space(&state.db, &space_id).await? {
        match crate::middleware::permissions::require_channel_read_access(
            &state.db,
            &channel,
            auth.0.as_ref(),
            false,
        )
        .await
        {
            Ok(()) => channels.push(channel),
            Err(AppError::Forbidden(_) | AppError::Unauthorized(_)) => {}
            Err(e) => return Err(e),
        }
    }
    let data = channels_to_json_async(&state.db, &channels).await?;
    Ok(Json(serde_json::json!({ "data": data })))
}

pub async fn create_channel(
    state: State<AppState>,
    Path(space_id): Path<String>,
    auth: AuthUser,
    Json(input): Json<CreateChannel>,
) -> Result<Json<serde_json::Value>, AppError> {
    require_permission(&state.db, &space_id, &auth, "manage_channels").await?;

    // Input validation
    if input.channel_type == "arcade" {
        if std::env::var("EXPERIENCES_ENABLED").as_deref() != Ok("true") {
            return Err(AppError::Forbidden(
                "Experiences are disabled by this server's operator".into(),
            ));
        }
        if db::channels::list_channels_in_space(&state.db, &space_id)
            .await?
            .iter()
            .any(|c| c.channel_type == "arcade")
        {
            return Err(AppError::Conflict(
                "This space already has an Arcade channel".into(),
            ));
        }
    }
    let name = input.name.trim();
    if name.is_empty() || name.len() > 100 {
        return Err(AppError::BadRequest(
            "channel name must be between 1 and 100 characters".into(),
        ));
    }
    if let Some(ref topic) = input.topic {
        if topic.len() > 1024 {
            return Err(AppError::BadRequest(
                "topic must be at most 1024 characters".into(),
            ));
        }
    }
    if let Some(bitrate) = input.bitrate {
        if !(0..=384_000).contains(&bitrate) {
            return Err(AppError::BadRequest(
                "bitrate must be between 0 and 384000".into(),
            ));
        }
    }
    if let Some(user_limit) = input.user_limit {
        if !(0..=99).contains(&user_limit) {
            return Err(AppError::BadRequest(
                "user_limit must be between 0 and 99".into(),
            ));
        }
    }

    let channel = db::channels::create_channel(&state.db, &space_id, &input).await?;
    // Newly created channel has no overwrites
    let json = channel_row_to_json_with_overwrites(&channel, &[]);

    // Broadcast channel.create to space members
    if let Some(ref dispatcher) = *state.gateway_tx.read().await {
        let event = serde_json::json!({
            "op": 0,
            "type": "channel.create",
            "data": json
        });
        let _ = dispatcher.send(GatewayBroadcast {
            space_id: Some(space_id),
            target_user_ids: None,
            event,
            intent: "channels".to_string(),
            required_permission: None,
        });
    }

    Ok(Json(serde_json::json!({ "data": json })))
}

pub async fn reorder_channels(
    state: State<AppState>,
    Path(space_id): Path<String>,
    auth: AuthUser,
    Json(input): Json<Vec<ChannelPositionUpdate>>,
) -> Result<Json<serde_json::Value>, AppError> {
    require_permission(&state.db, &space_id, &auth, "manage_channels").await?;
    let updates: Vec<(String, i64)> = input.into_iter().map(|u| (u.id, u.position)).collect();
    db::channels::reorder_channels(&state.db, &space_id, &updates).await?;
    let channels = db::channels::list_channels_in_space(&state.db, &space_id).await?;
    let data = channels_to_json_async(&state.db, &channels).await?;

    // Broadcast channel.reorder to space members
    if let Some(ref dispatcher) = *state.gateway_tx.read().await {
        let event = serde_json::json!({
            "op": 0,
            "type": "channel.reorder",
            "data": { "space_id": space_id, "channels": data }
        });
        let _ = dispatcher.send(GatewayBroadcast {
            space_id: Some(space_id),
            target_user_ids: None,
            event,
            intent: "channels".to_string(),
            required_permission: None,
        });
    }

    Ok(Json(serde_json::json!({ "data": data })))
}

/// Build channel JSON for external callers (e.g. channels.rs).
/// Loads overwrites from the DB. For DM/group_dm channels, includes recipients.
pub async fn channel_row_to_json_pub(pool: &sqlx::AnyPool, row: &ChannelRow) -> serde_json::Value {
    let overwrites = db::permission_overwrites::list_overwrites(pool, &row.id)
        .await
        .unwrap_or_default();
    let mut json = channel_row_to_json_with_overwrites(row, &overwrites);
    if row.channel_type == "dm" || row.channel_type == "group_dm" {
        let users = db::dm_participants::get_participant_users(pool, &row.id)
            .await
            .unwrap_or_default();
        json.as_object_mut().unwrap().insert(
            "recipients".to_string(),
            serde_json::to_value(&users).unwrap_or_default(),
        );
    }
    json
}

fn channel_row_to_json_with_overwrites(
    row: &ChannelRow,
    overwrites: &[PermissionOverwrite],
) -> serde_json::Value {
    serde_json::json!({
        "id": row.id,
        "type": row.channel_type,
        "space_id": row.space_id,
        "name": row.name,
        "topic": row.topic,
        "position": row.position,
        "parent_id": row.parent_id,
        "nsfw": row.nsfw,
        "rate_limit": row.rate_limit,
        "bitrate": row.bitrate,
        "user_limit": row.user_limit,
        "owner_id": row.owner_id,
        "last_message_id": row.last_message_id,
        "permission_overwrites": overwrites,
        "archived": row.archived,
        "auto_archive_after": row.auto_archive_after,
        "allow_anonymous_read": row.allow_anonymous_read,
        "created_at": row.created_at
    })
}

pub async fn channels_to_json_async(
    pool: &sqlx::AnyPool,
    rows: &[ChannelRow],
) -> Result<Vec<serde_json::Value>, AppError> {
    let mut result = Vec::with_capacity(rows.len());
    for row in rows {
        let overwrites = db::permission_overwrites::list_overwrites(pool, &row.id).await?;
        result.push(channel_row_to_json_with_overwrites(row, &overwrites));
    }
    Ok(result)
}

pub async fn list_public_spaces(
    state: State<AppState>,
) -> Result<Json<serde_json::Value>, AppError> {
    let spaces = db::spaces::list_public_spaces(&state.db).await?;
    Ok(Json(serde_json::json!({ "data": spaces })))
}

pub async fn join_public_space(
    state: State<AppState>,
    Path(id_or_slug): Path<String>,
    auth: AuthUser,
) -> Result<Json<serde_json::Value>, AppError> {
    // Try ID lookup first, fall back to slug lookup
    let space = match db::spaces::get_space_row(&state.db, &id_or_slug).await {
        Ok(s) => s,
        Err(AppError::NotFound(_)) => db::spaces::get_space_by_slug(&state.db, &id_or_slug).await?,
        Err(e) => return Err(e),
    };
    if !space.public {
        return Err(AppError::Forbidden("this space is not public".to_string()));
    }

    // Check if the user is banned
    if db::bans::get_ban(&state.db, &space.id, &auth.user_id)
        .await
        .is_ok()
    {
        return Err(AppError::Forbidden(
            "you are banned from this space".to_string(),
        ));
    }

    let (member, newly_added) =
        db::members::add_member(&state.db, &space.id, &auth.user_id, state.db_is_postgres).await?;

    if newly_added {
        // Broadcast member.join to the space
        let user = db::users::get_user(&state.db, &auth.user_id).await?;
        if let Some(ref dispatcher) = *state.gateway_tx.read().await {
            let event = serde_json::json!({
                "op": 0,
                "type": "member.join",
                "data": {
                    "space_id": space.id,
                    "user": user,
                    "joined_at": member.joined_at
                }
            });
            let _ = dispatcher.send(GatewayBroadcast {
                space_id: Some(space.id.clone()),
                target_user_ids: None,
                event,
                intent: "members".to_string(),
                required_permission: None,
            });
        }

        // Fan the new member out to interested peers for a locally-homed space.
        if let Some(fed) = state.federation.as_ref() {
            let payload = crate::federation::outbound::member_join_payload(&fed.domain, &user);
            let _ = crate::federation::outbound::fanout_to_space(
                &state,
                &space.id,
                "m.member.join",
                payload,
            )
            .await;
        }

        // Audit log: record public join
        if let Ok(entry) = db::audit_log::create_entry(
            &state.db,
            &space.id,
            &auth.user_id,
            "member_join",
            None,
            None,
            None,
            None,
        )
        .await
        {
            super::audit_log::broadcast_entry(&state, &entry).await;
        }

        // Post a system message in the welcome/system channel (if configured)
        super::system_messages::broadcast_member_join_message(&state, &space.id, &auth.user_id)
            .await;
    }

    Ok(Json(
        serde_json::json!({ "data": { "space_id": space.id } }),
    ))
}

/// Returns the current number of anonymous guest viewers in a space.
pub async fn get_anonymous_count(
    state: State<AppState>,
    Path(space_id): Path<String>,
    _auth: AuthUser,
) -> Result<Json<serde_json::Value>, AppError> {
    let count = state.guest_counts.get(&space_id).map(|c| *c).unwrap_or(0);
    Ok(Json(serde_json::json!({ "count": count })))
}

/// Request body for joining a space homed on a remote federated server.
#[derive(serde::Deserialize)]
pub struct JoinFederatedSpace {
    /// Home domain of the remote server.
    pub domain: String,
    /// The home server's (bare) space ID to join.
    pub space_id: String,
}

/// Join a space homed on a remote federated server. Contacts the home server's
/// join endpoint, applies the returned snapshot as a local replica, and returns
/// the mirrored (qualified) space ID.
pub async fn join_federated_space(
    state: State<AppState>,
    auth: AuthUser,
    Json(input): Json<JoinFederatedSpace>,
) -> Result<Json<serde_json::Value>, AppError> {
    if state.federation.is_none() {
        return Err(AppError::BadRequest(
            "federation is not enabled".to_string(),
        ));
    }
    let user = db::users::get_user(&state.db, &auth.user_id).await?;
    let mirrored =
        crate::federation::forward::initiate_join(&state, &input.domain, &input.space_id, &user)
            .await?;
    Ok(Json(
        serde_json::json!({ "data": { "space_id": mirrored } }),
    ))
}
