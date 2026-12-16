use axum::extract::{Multipart, Path, Query, State};
use axum::Json;
use serde::Deserialize;

use crate::db;
use crate::db::messages::ReactionAggregate;
use crate::error::AppError;
use crate::middleware::auth::{AuthUser, OptionalAuthUser};
use crate::middleware::permissions::{
    require_channel_membership, require_channel_permission, require_channel_read_access,
    require_dm_send_allowed, require_not_timed_out, slowmode_cooldown_ms,
};
use crate::models::attachment::Attachment;
use crate::models::message::{BulkDeleteMessages, CreateMessage, MessageRow, UpdateMessage};
use crate::state::AppState;
use crate::storage;

#[derive(Deserialize)]
pub struct ListMessagesQuery {
    pub after: Option<String>,
    pub limit: Option<i64>,
    pub thread_id: Option<String>,
    pub top_level: Option<bool>,
    pub sort: Option<String>,
}

pub async fn list_messages(
    state: State<AppState>,
    Path(channel_id): Path<String>,
    auth: OptionalAuthUser,
    Query(params): Query<ListMessagesQuery>,
) -> Result<Json<serde_json::Value>, AppError> {
    let channel = db::channels::get_channel_row(&state.db, &channel_id).await?;
    require_channel_read_access(&state.db, &channel, auth.0.as_ref(), true).await?;
    let current_user_id = auth.0.as_ref().map(|u| u.user_id.clone());
    let limit = params.limit.unwrap_or(50).clamp(1, 100);

    let is_forum = params.top_level.unwrap_or(false);
    let mut rows = if is_forum {
        let sort = params.sort.as_deref().unwrap_or("latest_activity");
        db::messages::list_forum_posts(&state.db, &channel_id, params.after.as_deref(), limit, sort)
            .await?
    } else {
        db::messages::list_messages(
            &state.db,
            &channel_id,
            params.after.as_deref(),
            limit,
            params.thread_id.as_deref(),
        )
        .await?
    };

    let has_more = rows.len() as i64 > limit;
    if has_more {
        rows.truncate(limit as usize);
    }

    let messages = if is_forum {
        messages_to_forum_json(&state.db, &rows, current_user_id.as_deref()).await?
    } else {
        messages_to_json(&state.db, &rows, current_user_id.as_deref()).await?
    };
    let last_id = rows.last().map(|m| m.id.clone());

    let mut response = serde_json::json!({ "data": messages });
    if has_more || last_id.is_some() {
        response["cursor"] = serde_json::json!({
            "after": last_id.unwrap_or_default(),
            "has_more": has_more
        });
    }
    Ok(Json(response))
}

pub async fn get_message(
    state: State<AppState>,
    Path((channel_id, message_id)): Path<(String, String)>,
    auth: OptionalAuthUser,
) -> Result<Json<serde_json::Value>, AppError> {
    let channel = db::channels::get_channel_row(&state.db, &channel_id).await?;
    require_channel_read_access(&state.db, &channel, auth.0.as_ref(), true).await?;
    let current_user_id = auth.0.as_ref().map(|u| u.user_id.clone());
    let msg = db::messages::get_message_row(&state.db, &message_id).await?;
    if msg.channel_id != channel_id {
        return Err(AppError::NotFound("unknown_message".to_string()));
    }
    let msgs = messages_to_json(&state.db, &[msg], current_user_id.as_deref()).await?;
    Ok(Json(
        serde_json::json!({ "data": msgs.into_iter().next().unwrap() }),
    ))
}

/// Bumps the per-channel mention counter for every user mentioned by [msg]
/// (already resolved into `msg.mentions` at insert time), skipping the author so
/// self-mentions never badge yourself. This is what makes the red mention badge
/// survive a reconnect — the live gateway event only updates open clients.
pub(crate) async fn apply_mention_counts(state: &AppState, msg: &MessageRow) {
    let mentions: Vec<String> = serde_json::from_str(&msg.mentions).unwrap_or_default();
    for uid in &mentions {
        if uid == &msg.author_id {
            continue;
        }
        let _ = db::read_states::increment_mention_count(
            &state.db,
            uid,
            &msg.channel_id,
            state.db_is_postgres,
        )
        .await;
    }
}

pub async fn create_message(
    state: State<AppState>,
    Path(channel_id): Path<String>,
    auth: AuthUser,
    Json(input): Json<CreateMessage>,
) -> Result<Json<serde_json::Value>, AppError> {
    let space_id =
        require_channel_permission(&state.db, &channel_id, &auth, "send_messages").await?;
    // Block timed-out members from sending in a space (DMs have no timeout).
    if !space_id.is_empty() {
        require_not_timed_out(&state.db, &space_id, &auth).await?;
    }
    require_dm_send_allowed(&state.db, &channel_id, &space_id, &auth.user_id).await?;

    // Thread permission enforcement
    if input.thread_id.is_some() {
        require_channel_permission(&state.db, &channel_id, &auth, "send_in_threads").await?;
    }

    // Input validation
    if input.content.len() > crate::e2ee::MAX_ENVELOPE {
        return Err(AppError::BadRequest(
            "message content must be at most 4000 characters".into(),
        ));
    }
    if let Some(ref title) = input.title {
        if title.is_empty() {
            return Err(AppError::BadRequest("title must not be empty".into()));
        }
        if title.len() > 100 {
            return Err(AppError::BadRequest(
                "title must be at most 100 characters".into(),
            ));
        }
    }
    if let Some(ref embeds) = input.embeds {
        if embeds.len() > 10 {
            return Err(AppError::BadRequest("at most 10 embeds per message".into()));
        }
    }

    let channel = db::channels::get_channel_row(&state.db, &channel_id).await?;

    if matches!(channel.channel_type.as_str(), "dm" | "group_dm") {
        crate::e2ee::validate_private_metadata(&input)?;
        crate::e2ee::validate_message(
            &state.db,
            &channel_id,
            &auth.user_id,
            &input.content,
            input.reply_to.as_deref(),
            None,
        )
        .await?;
    }

    // Remote-homed space: this server is only a replica. Forward the message to
    // the authoritative home server and return its canonical result; the home
    // server fans it back to us (and other peers) via our inbox. We deliberately
    // do NOT persist locally here (the inbox does, with the canonical ID).
    if let Some(ref sid) = channel.space_id {
        if let Some(home) = crate::db::federation::space_origin(&state.db, sid).await? {
            let author = db::users::get_user(&state.db, &auth.user_id).await?;
            let payload = crate::federation::forward::forward_message(
                &state,
                &home,
                &channel_id,
                &author,
                &input.content,
                input.reply_to.as_deref(),
            )
            .await?;
            return Ok(Json(payload));
        }
    }

    // Remote-homed DM: we are only a replica. Forward to the home server, which
    // persists the canonical message and fans it back to us via the inbox.
    let is_dm = channel.space_id.is_none() && crate::federation::dm::is_dm(&channel.channel_type);
    if is_dm {
        if let Some(home) = crate::db::federation::channel_origin(&state.db, &channel_id).await? {
            let author = db::users::get_user(&state.db, &auth.user_id).await?;
            let payload = crate::federation::dm::forward_dm_message(
                &state,
                &home,
                &channel_id,
                &author,
                &input.content,
                input.reply_to.as_deref(),
            )
            .await?;
            return Ok(Json(payload));
        }
    }

    let cooldown_ms = slowmode_cooldown_ms(&state.db, &channel, &auth).await?;
    let msg = db::messages::create_message(
        &state.db,
        &channel_id,
        &auth.user_id,
        channel.space_id.as_deref(),
        &input,
        cooldown_ms,
    )
    .await?;

    apply_mention_counts(&state, &msg).await;

    let json = message_row_to_json_with_attachments(&msg, &[], None);

    // DMs have no space, so gateway delivery targets the participant user IDs
    // directly rather than space membership.
    let dm_targets = if is_dm {
        Some(
            db::dm_participants::list_participant_ids(&state.db, &channel_id)
                .await
                .unwrap_or_default(),
        )
    } else {
        None
    };

    // Broadcast to gateway
    if let Some(ref dispatcher) = *state.gateway_tx.read().await {
        let event = serde_json::json!({
            "op": 0,
            "type": "message.create",
            "data": json
        });
        let _ = dispatcher.send(crate::gateway::events::GatewayBroadcast {
            space_id: channel.space_id.clone(),
            target_user_ids: dm_targets.clone(),
            event,
            intent: "messages".to_string(),
            required_permission: None,
        });

        // When a thread reply is created, broadcast an update for the parent
        // message so clients can refresh the reply count indicator.
        if let Some(ref thread_id) = input.thread_id {
            if let Ok(parent_msg) = db::messages::get_message_row(&state.db, thread_id).await {
                let reply_count = db::messages::get_thread_reply_count(&state.db, thread_id)
                    .await
                    .unwrap_or(0);
                let parent_attachments =
                    db::attachments::get_attachments_for_message(&state.db, thread_id)
                        .await
                        .unwrap_or_default();
                let mut parent_json = message_row_to_json_full(
                    &parent_msg,
                    &parent_attachments,
                    None,
                    Some(reply_count),
                );
                if let Ok(parent_polls) =
                    db::polls::polls_for_messages(&state.db, std::slice::from_ref(thread_id), None)
                        .await
                {
                    if let Some(poll) = parent_polls.get(thread_id) {
                        parent_json["poll"] = poll.clone();
                    }
                }
                let update_event = serde_json::json!({
                    "op": 0,
                    "type": "message.update",
                    "data": parent_json
                });
                let _ = dispatcher.send(crate::gateway::events::GatewayBroadcast {
                    space_id: channel.space_id.clone(),
                    target_user_ids: None,
                    event: update_event,
                    intent: "messages".to_string(),
                    required_permission: None,
                });
            }
        }
    }

    // Fan the message out to federated peers that have a member in this space.
    // No-op unless federation is enabled and the space is locally homed.
    if let Err(e) = crate::federation::outbound::fanout_message_create(&state, &msg).await {
        tracing::warn!("federation fanout failed for message {}: {e}", msg.id);
    }

    // Fan a locally-homed DM message out to its remote participants' servers.
    if is_dm {
        if let Some(fed) = state.federation.as_ref() {
            if let Ok(author) = db::users::get_user(&state.db, &auth.user_id).await {
                let qualified =
                    crate::federation::outbound::message_payload(&fed.domain, &msg, &author);
                if let Err(e) =
                    crate::federation::dm::fanout_dm_message(&state, &channel, &qualified).await
                {
                    tracing::warn!("dm fanout failed for message {}: {e}", msg.id);
                }
            }
        }
    }

    // Spawn URL unfurling in the background -- if the message has no embeds
    // already and its content contains URLs, fetch OpenGraph metadata and
    // update the message with generated embeds.
    if !is_dm
        && input.embeds.as_ref().is_none_or(|e| e.is_empty())
        && !crate::unfurl::extract_urls(&input.content).is_empty()
    {
        // Acquire before spawning: overload skips a preview rather than queuing tasks.
        if let Ok(permit) = state.security.unfurls.enter(&auth.user_id) {
            let content = input.content.clone();
            let msg_id = msg.id.clone();
            let space_id = channel.space_id.clone();
            let db = state.db.clone();
            let is_postgres = state.db_is_postgres;
            let gateway_tx = state.gateway_tx.clone();
            tokio::spawn(async move {
                let _permit = permit;
                let embeds = crate::unfurl::unfurl_message_urls(&content).await;
                if embeds.is_empty() {
                    return;
                }
                if let Ok(updated_msg) =
                    db::messages::attach_link_previews(&db, &msg_id, embeds, is_postgres).await
                {
                    let attachments = db::attachments::get_attachments_for_message(&db, &msg_id)
                        .await
                        .unwrap_or_default();
                    let json =
                        message_row_to_json_with_attachments(&updated_msg, &attachments, None);
                    if let Some(ref dispatcher) = *gateway_tx.read().await {
                        let event = serde_json::json!({
                            "op": 0,
                            "type": "message.update",
                            "data": json
                        });
                        let _ = dispatcher.send(crate::gateway::events::GatewayBroadcast {
                            space_id,
                            target_user_ids: None,
                            event,
                            intent: "messages".to_string(),
                            required_permission: None,
                        });
                    }
                }
            });
        }
    }

    Ok(Json(serde_json::json!({ "data": json })))
}

/// Handles multipart/form-data message creation with file attachments.
/// Expects a `payload_json` field with the message metadata and zero or more
/// file fields named `files[0]`, `files[1]`, etc.
pub async fn create_message_multipart(
    state: State<AppState>,
    Path(channel_id): Path<String>,
    auth: AuthUser,
    mut multipart: Multipart,
) -> Result<(axum::http::StatusCode, Json<serde_json::Value>), AppError> {
    let space_id =
        require_channel_permission(&state.db, &channel_id, &auth, "send_messages").await?;
    if !space_id.is_empty() {
        require_not_timed_out(&state.db, &space_id, &auth).await?;
    }
    require_dm_send_allowed(&state.db, &channel_id, &space_id, &auth.user_id).await?;

    crate::middleware::rate_limit::charge_upload(&state, &auth.user_id, 1, 0)?;
    let settings = state.settings.load();
    let max_attachments = settings.max_attachments_per_message as usize;
    let max_attachment_size = settings.max_attachment_size as usize;

    let mut payload_json: Option<CreateMessage> = None;
    let mut files: Vec<crate::automod::UploadFile> = Vec::new();

    while let Some(mut field) = multipart
        .next_field()
        .await
        .map_err(|e| AppError::BadRequest(format!("failed to read multipart field: {e}")))?
    {
        let name = field.name().unwrap_or("").to_string();

        if name == "payload_json" {
            let text = field
                .text()
                .await
                .map_err(|e| AppError::BadRequest(format!("failed to read payload_json: {e}")))?;
            payload_json = Some(
                serde_json::from_str(&text)
                    .map_err(|e| AppError::BadRequest(format!("invalid payload_json: {e}")))?,
            );
        } else if name.starts_with("files[") {
            if files.len() >= max_attachments {
                return Err(AppError::BadRequest(format!(
                    "maximum {max_attachments} attachments per message"
                )));
            }
            let filename = field.file_name().unwrap_or("attachment").to_string();
            let content_type = field
                .content_type()
                .unwrap_or("application/octet-stream")
                .to_string();
            let mut bytes = Vec::new();
            while let Some(chunk) = field
                .chunk()
                .await
                .map_err(|e| AppError::BadRequest(format!("failed to read file: {e}")))?
            {
                if bytes.len().saturating_add(chunk.len()) > max_attachment_size {
                    return Err(AppError::PayloadTooLarge(
                        "attachment exceeds maximum size".into(),
                    ));
                }
                crate::middleware::rate_limit::charge_upload(
                    &state,
                    &auth.user_id,
                    0,
                    chunk.len(),
                )?;
                bytes.extend_from_slice(&chunk);
            }
            let hash = crate::storage::content_hash(&bytes);
            files.push(crate::automod::UploadFile {
                filename,
                content_type,
                bytes,
                hash,
            });
        }
    }

    let input = payload_json.ok_or_else(|| {
        AppError::BadRequest("missing payload_json field in multipart request".to_string())
    })?;

    // Thread permission enforcement
    if input.thread_id.is_some() {
        require_channel_permission(&state.db, &channel_id, &auth, "send_in_threads").await?;
    }

    let channel = db::channels::get_channel_row(&state.db, &channel_id).await?;
    if matches!(channel.channel_type.as_str(), "dm" | "group_dm") {
        crate::e2ee::validate_private_metadata(&input)?;
        crate::e2ee::validate_message(
            &state.db,
            &channel_id,
            &auth.user_id,
            &input.content,
            input.reply_to.as_deref(),
            None,
        )
        .await?;
        if files.iter().enumerate().any(|(i, f)| {
            f.filename != format!("attachment-{i}.bin")
                || f.content_type != "application/octet-stream"
                || f.bytes.len() < 28
        }) {
            return Err(AppError::BadRequest(
                "Private attachments must be encrypted with opaque metadata".into(),
            ));
        }
        if let Some(home) = db::federation::channel_origin(&state.db, &channel_id).await? {
            let actor = db::users::get_user(&state.db, &auth.user_id).await?;
            let opaque = files
                .iter()
                .map(|f| crate::federation::dm::EncryptedFile {
                    filename: f.filename.clone(),
                    bytes: data_encoding::BASE64.encode(&f.bytes),
                })
                .collect::<Vec<_>>();
            let payload = crate::federation::dm::forward_dm_upload(
                &state,
                &home,
                &channel_id,
                &actor,
                &input.content,
                input.reply_to.as_deref(),
                &opaque,
            )
            .await?;
            return Ok((
                axum::http::StatusCode::OK,
                Json(serde_json::json!({"data":payload,"pending_attachments":[]})),
            ));
        }
    }
    let cooldown_ms = slowmode_cooldown_ms(&state.db, &channel, &auth).await?;

    // The admission lock covers only the hash/policy check and the queue
    // insert, which must agree on the held-upload budget. Holding it across the
    // file writes and the broadcast below would serialize every upload on the
    // instance, including when automod is disabled.
    let (msg, automod_policy, pending_ids) = {
        let _admission = state.automod.admission.lock().await;
        let private = matches!(channel.channel_type.as_str(), "dm" | "group_dm");
        if private
            && files.iter().enumerate().any(|(i, f)| {
                f.filename != format!("attachment-{i}.bin")
                    || f.content_type != "application/octet-stream"
            })
        {
            return Err(AppError::BadRequest(
                "Private attachments must be encrypted with opaque metadata".into(),
            ));
        }
        let automod_policy = if private {
            None
        } else {
            crate::automod::preflight(&state, &channel, &auth, &files).await?
        };
        let msg = db::messages::create_message(
            &state.db,
            &channel_id,
            &auth.user_id,
            channel.space_id.as_deref(),
            &input,
            cooldown_ms,
        )
        .await?;
        let mut pending_ids = Vec::new();
        if let Some(policy) = &automod_policy {
            match crate::automod::enqueue(&state, &channel, &msg.id, &auth.user_id, policy, &files)
                .await
            {
                Ok(ids) => pending_ids = ids,
                Err(error) => {
                    db::messages::delete_message(&state.db, &msg.id).await?;
                    return Err(error);
                }
            }
        }
        (msg, automod_policy, pending_ids)
    };
    apply_mention_counts(&state, &msg).await;

    // Save files and create attachment records.
    //
    // We generate the attachment ID up front and use it as the on-disk
    // directory name (instead of the message ID). This way the URL returned
    // to the client, the URL stored in the database, and the file path on
    // disk are all derived from the same stable identifier and cannot drift.
    //
    // When automod holds the batch, nothing is published here: the worker
    // writes the public file and attachment row once it decides.
    let mut attachments: Vec<Attachment> = Vec::new();
    if automod_policy.is_none() {
        for file in &files {
            let attachment_id = crate::snowflake::generate();

            let (url, size) = storage::save_attachment(
                &state.storage_path,
                &channel_id,
                &attachment_id,
                &file.filename,
                &file.bytes,
                max_attachment_size,
            )
            .await?;

            // Detect image dimensions for image content types
            let (width, height) = if file.content_type.starts_with("image/") {
                detect_image_dimensions(&file.bytes)
            } else {
                (None, None)
            };

            let attachment = db::attachments::insert_attachment(
                &state.db,
                &attachment_id,
                &msg.id,
                &file.filename,
                Some(file.content_type.as_str()),
                size as i64,
                &url,
                width,
                height,
                &file.hash,
            )
            .await?;
            attachments.push(attachment);
        }
    }

    let json = message_row_to_json_with_attachments(&msg, &attachments, None);

    if matches!(channel.channel_type.as_str(), "dm" | "group_dm") && state.federation.is_some() {
        let author = db::users::get_user(&state.db, &auth.user_id).await?;
        let payload = crate::federation::dm::qualified_payload(&state, &msg, &author, &attachments);
        crate::federation::dm::fanout_dm_message(&state, &channel, &payload).await?;
    }

    // Broadcast to gateway
    if let Some(ref dispatcher) = *state.gateway_tx.read().await {
        let event = serde_json::json!({
            "op": 0,
            "type": "message.create",
            "data": json
        });
        let _ = dispatcher.send(crate::gateway::events::GatewayBroadcast {
            space_id: channel.space_id,
            target_user_ids: if matches!(channel.channel_type.as_str(), "dm" | "group_dm") {
                Some(db::dm_participants::list_participant_ids(&state.db, &channel_id).await?)
            } else {
                None
            },
            event,
            intent: "messages".to_string(),
            required_permission: None,
        });
    }

    let status = if pending_ids.is_empty() {
        axum::http::StatusCode::OK
    } else {
        axum::http::StatusCode::ACCEPTED
    };
    Ok((
        status,
        Json(serde_json::json!({ "data": json, "pending_attachments": pending_ids })),
    ))
}

pub async fn update_message(
    state: State<AppState>,
    Path((channel_id, message_id)): Path<(String, String)>,
    auth: AuthUser,
    Json(input): Json<UpdateMessage>,
) -> Result<Json<serde_json::Value>, AppError> {
    require_channel_membership(&state.db, &channel_id, &auth.user_id).await?;
    let existing = db::messages::get_message_row(&state.db, &message_id).await?;
    if existing.channel_id != channel_id {
        return Err(AppError::NotFound("unknown_message".to_string()));
    }

    // Remote-homed space: forward the edit to the authoritative home server.
    if let Some(ref sid) = existing.space_id {
        if let Some(home) = crate::db::federation::space_origin(&state.db, sid).await? {
            let content = input.content.clone().ok_or_else(|| {
                AppError::BadRequest("federated edits require content".to_string())
            })?;
            let actor = db::users::get_user(&state.db, &auth.user_id).await?;
            let payload = crate::federation::forward::forward_edit(
                &state,
                &home,
                &message_id,
                &actor,
                &content,
            )
            .await?;
            return Ok(Json(serde_json::json!({ "data": payload })));
        }
    }

    let private_channel = db::channels::get_channel_row(&state.db, &channel_id).await?;
    if matches!(private_channel.channel_type.as_str(), "dm" | "group_dm")
        && existing.author_id != auth.user_id
    {
        return Err(AppError::Forbidden(
            "Only the author can edit an encrypted message".into(),
        ));
    }
    if matches!(private_channel.channel_type.as_str(), "dm" | "group_dm") {
        if input.embeds.is_some() || input.title.is_some() {
            return Err(AppError::BadRequest(
                "Private metadata must be encrypted".into(),
            ));
        }
        if let Some(home) = crate::db::federation::channel_origin(&state.db, &channel_id).await? {
            let content = input.content.as_deref().ok_or_else(|| {
                AppError::BadRequest("Private edits require encrypted content".into())
            })?;
            crate::e2ee::validate_message(
                &state.db,
                &channel_id,
                &auth.user_id,
                content,
                existing.reply_to.as_deref(),
                Some(&message_id),
            )
            .await?;
            let actor = db::users::get_user(&state.db, &auth.user_id).await?;
            let payload = crate::federation::forward::forward_edit(
                &state,
                &home,
                &message_id,
                &actor,
                content,
            )
            .await?;
            return Ok(Json(serde_json::json!({"data":payload})));
        }
    }

    // Author can always edit their own message; otherwise need manage_messages
    if existing.author_id != auth.user_id {
        require_channel_permission(&state.db, &channel_id, &auth, "manage_messages").await?;
    }
    if let Some(ref title) = input.title {
        if title.len() > 100 {
            return Err(AppError::BadRequest(
                "title must be at most 100 characters".into(),
            ));
        }
    }
    let msg =
        db::messages::update_message(&state.db, &message_id, &input, state.db_is_postgres).await?;

    // Load existing attachments and stickers for the response
    let attachments = db::attachments::get_attachments_for_message(&state.db, &message_id).await?;
    let mut json = message_row_to_json_with_attachments(&msg, &attachments, None);
    if let Some(s) = db::stickers::for_messages(&state.db, std::slice::from_ref(&msg.id))
        .await?
        .remove(&msg.id)
    {
        json["stickers"] = s;
    }
    if let Some(c) = db::interactions::get_components(&state.db, &message_id).await? {
        json["components"] = c;
    }
    if let Some(i) =
        db::interactions::interactions_for_messages(&state.db, std::slice::from_ref(&message_id))
            .await?
            .remove(&message_id)
    {
        json["interaction"] = i;
    }
    // Keep a poll on the edited message, so clients don't drop it.
    let broadcast_polls =
        db::polls::polls_for_messages(&state.db, std::slice::from_ref(&message_id), None).await?;
    let has_poll = if let Some(poll) = broadcast_polls.get(&message_id) {
        json["poll"] = poll.clone();
        true
    } else {
        false
    };

    // Broadcast to gateway
    let channel = db::channels::get_channel_row(&state.db, &channel_id).await?;
    if let Some(ref dispatcher) = *state.gateway_tx.read().await {
        let event = serde_json::json!({
            "op": 0,
            "type": "message.update",
            "data": json
        });
        let _ = dispatcher.send(crate::gateway::events::GatewayBroadcast {
            space_id: channel.space_id.clone(),
            target_user_ids: if matches!(channel.channel_type.as_str(), "dm" | "group_dm") {
                Some(db::dm_participants::list_participant_ids(&state.db, &channel_id).await?)
            } else {
                None
            },
            event,
            intent: "messages".to_string(),
            required_permission: None,
        });
    }

    if matches!(channel.channel_type.as_str(), "dm" | "group_dm") {
        crate::federation::dm::fanout_dm_edit(&state, &channel, &msg).await?;
    }

    // Fan the edit out to interested peers for a locally-homed space.
    if let Some(fed) = state.federation.as_ref() {
        if let Some(ref sid) = channel.space_id {
            let payload = serde_json::json!({
                "id": crate::federation::mapping::qualify(&message_id, &fed.domain),
                "content": msg.content,
                "edited_at": msg.edited_at,
            });
            let _ = crate::federation::outbound::fanout_to_space(
                &state,
                sid,
                "m.message.update",
                payload,
            )
            .await;
        }
    }

    if has_poll {
        let caller_polls = db::polls::polls_for_messages(
            &state.db,
            std::slice::from_ref(&message_id),
            Some(&auth.user_id),
        )
        .await?;
        if let Some(poll) = caller_polls.get(&message_id) {
            json["poll"] = poll.clone();
        }
    }

    Ok(Json(serde_json::json!({ "data": json })))
}

pub async fn delete_message(
    state: State<AppState>,
    Path((channel_id, message_id)): Path<(String, String)>,
    auth: AuthUser,
) -> Result<Json<serde_json::Value>, AppError> {
    let existing = db::messages::get_message_row(&state.db, &message_id).await?;
    if existing.channel_id != channel_id {
        return Err(AppError::NotFound("unknown_message".to_string()));
    }

    // Remote-homed space: forward the deletion to the authoritative home server.
    if let Some(ref sid) = existing.space_id {
        if let Some(home) = crate::db::federation::space_origin(&state.db, sid).await? {
            let actor = db::users::get_user(&state.db, &auth.user_id).await?;
            crate::federation::forward::forward_delete(&state, &home, &message_id, &actor).await?;
            return Ok(Json(serde_json::json!({ "data": null })));
        }
    }

    // Author can always delete their own message; otherwise need manage_messages
    if existing.author_id != auth.user_id {
        require_channel_permission(&state.db, &channel_id, &auth, "manage_messages").await?;
    }

    // Delete attachment files from disk before deleting the message
    let attachments = db::attachments::get_attachments_for_message(&state.db, &message_id).await?;
    for att in &attachments {
        let _ = storage::delete_file(&state.storage_path, &att.url).await;
    }

    db::messages::delete_message(&state.db, &message_id).await?;

    // Broadcast to gateway
    let channel = db::channels::get_channel_row(&state.db, &channel_id).await?;
    if let Some(ref dispatcher) = *state.gateway_tx.read().await {
        let event = serde_json::json!({
            "op": 0,
            "type": "message.delete",
            "data": {
                "id": message_id,
                "channel_id": channel_id,
                "space_id": channel.space_id,
            }
        });
        let _ = dispatcher.send(crate::gateway::events::GatewayBroadcast {
            space_id: channel.space_id.clone(),
            target_user_ids: if matches!(channel.channel_type.as_str(), "dm" | "group_dm") {
                Some(db::dm_participants::list_participant_ids(&state.db, &channel_id).await?)
            } else {
                None
            },
            event,
            intent: "messages".to_string(),
            required_permission: None,
        });
    }

    // Fan the deletion out to interested peers for a locally-homed space.
    if let Some(fed) = state.federation.as_ref() {
        if let Some(ref sid) = channel.space_id {
            let payload = serde_json::json!({
                "id": crate::federation::mapping::qualify(&message_id, &fed.domain),
                "channel_id": crate::federation::mapping::qualify(&channel_id, &fed.domain),
            });
            let _ = crate::federation::outbound::fanout_to_space(
                &state,
                sid,
                "m.message.delete",
                payload,
            )
            .await;
        }
    }

    Ok(Json(serde_json::json!({ "data": null })))
}

pub async fn bulk_delete_messages(
    state: State<AppState>,
    Path(channel_id): Path<String>,
    auth: AuthUser,
    Json(input): Json<BulkDeleteMessages>,
) -> Result<Json<serde_json::Value>, AppError> {
    require_channel_permission(&state.db, &channel_id, &auth, "manage_messages").await?;
    if input.messages.len() > 100 {
        return Err(AppError::BadRequest(
            "cannot bulk delete more than 100 messages".to_string(),
        ));
    }
    db::messages::bulk_delete_messages(&state.db, &channel_id, &input.messages).await?;
    Ok(Json(serde_json::json!({ "data": null })))
}

pub async fn list_pins(
    state: State<AppState>,
    Path(channel_id): Path<String>,
    auth: AuthUser,
) -> Result<Json<serde_json::Value>, AppError> {
    require_channel_membership(&state.db, &channel_id, &auth.user_id).await?;
    let rows = db::messages::list_pinned_messages(&state.db, &channel_id).await?;
    let messages = messages_to_json(&state.db, &rows, Some(&auth.user_id)).await?;
    Ok(Json(serde_json::json!({ "data": messages })))
}

pub async fn pin_message(
    state: State<AppState>,
    Path((channel_id, message_id)): Path<(String, String)>,
    auth: AuthUser,
) -> Result<Json<serde_json::Value>, AppError> {
    let space_id =
        require_channel_permission(&state.db, &channel_id, &auth, "manage_messages").await?;
    let target = db::messages::get_message_row(&state.db, &message_id).await?;
    if target.channel_id != channel_id {
        return Err(AppError::NotFound("unknown_message".to_string()));
    }
    let newly_pinned =
        db::messages::pin_message(&state.db, &channel_id, &message_id, state.db_is_postgres)
            .await?;
    // Post a pin system message once per pin, never on repeats or DMs.
    if newly_pinned && !space_id.is_empty() {
        super::system_messages::broadcast_pin_message(
            &state,
            &channel_id,
            &space_id,
            &auth.user_id,
            &message_id,
        )
        .await;
    }
    Ok(Json(serde_json::json!({ "data": null })))
}

pub async fn unpin_message(
    state: State<AppState>,
    Path((channel_id, message_id)): Path<(String, String)>,
    auth: AuthUser,
) -> Result<Json<serde_json::Value>, AppError> {
    require_channel_permission(&state.db, &channel_id, &auth, "manage_messages").await?;
    db::messages::unpin_message(&state.db, &channel_id, &message_id).await?;
    Ok(Json(serde_json::json!({ "data": null })))
}

#[derive(Deserialize, Default)]
pub struct TypingIndicatorBody {
    pub thread_id: Option<String>,
}

pub async fn typing_indicator(
    state: State<AppState>,
    Path(channel_id): Path<String>,
    auth: AuthUser,
    body: Option<Json<TypingIndicatorBody>>,
) -> Result<Json<serde_json::Value>, AppError> {
    let space_id =
        require_channel_permission(&state.db, &channel_id, &auth, "send_messages").await?;
    if !space_id.is_empty() {
        require_not_timed_out(&state.db, &space_id, &auth).await?;
    }

    // Remote-homed space: forward typing to the home authority (best-effort).
    if !space_id.is_empty() {
        if let Some(home) = crate::db::federation::space_origin(&state.db, &space_id).await? {
            if let Ok(actor) = db::users::get_user(&state.db, &auth.user_id).await {
                let _ =
                    crate::federation::forward::forward_typing(&state, &home, &channel_id, &actor)
                        .await;
            }
            return Ok(Json(serde_json::json!({ "data": null })));
        }
    }

    let thread_id = body.and_then(|b| b.thread_id.clone());
    if let Some(ref dispatcher) = *state.gateway_tx.read().await {
        let channel = db::channels::get_channel_row(&state.db, &channel_id).await?;
        let mut data = serde_json::json!({
            "channel_id": channel_id,
            "user_id": auth.user_id,
            "timestamp": chrono::Utc::now().format("%Y-%m-%dT%H:%M:%S").to_string()
        });
        if let Some(ref tid) = thread_id {
            data["thread_id"] = serde_json::Value::String(tid.clone());
        }
        let event = serde_json::json!({
            "op": 0,
            "type": "typing.start",
            "data": data
        });
        let _ = dispatcher.send(crate::gateway::events::GatewayBroadcast {
            space_id: channel.space_id,
            target_user_ids: if matches!(channel.channel_type.as_str(), "dm" | "group_dm") {
                Some(db::dm_participants::list_participant_ids(&state.db, &channel_id).await?)
            } else {
                None
            },
            event,
            intent: "message_typing".to_string(),
            required_permission: None,
        });
    }

    // Fan typing out to interested peers for a locally-homed space.
    if let Some(fed) = state.federation.as_ref() {
        if !space_id.is_empty() {
            let payload = serde_json::json!({
                "channel_id": crate::federation::mapping::qualify(&channel_id, &fed.domain),
                "user_id": crate::federation::mapping::qualify(&auth.user_id, &fed.domain),
            });
            let _ = crate::federation::outbound::fanout_to_space(
                &state, &space_id, "m.typing", payload,
            )
            .await;
        }
    }

    Ok(Json(serde_json::json!({ "data": null })))
}

#[derive(Deserialize)]
pub struct SearchMessagesQuery {
    pub query: Option<String>,
    pub author_id: Option<String>,
    pub channel_id: Option<String>,
    pub before: Option<String>,
    pub after: Option<String>,
    pub pinned: Option<bool>,
    pub cursor: Option<String>,
    pub limit: Option<i64>,
}

pub async fn search_messages(
    state: State<AppState>,
    Path(space_id): Path<String>,
    auth: OptionalAuthUser,
    Query(params): Query<SearchMessagesQuery>,
) -> Result<Json<serde_json::Value>, AppError> {
    // At least one filter must be present
    if params.query.is_none()
        && params.author_id.is_none()
        && params.channel_id.is_none()
        && params.before.is_none()
        && params.after.is_none()
        && params.pinned.is_none()
    {
        return Err(AppError::BadRequest(
            "at least one search filter is required".to_string(),
        ));
    }

    db::spaces::get_space_row(&state.db, &space_id).await?;
    let all_channels = db::channels::list_channels_in_space(&state.db, &space_id).await?;
    let mut accessible_channel_ids = Vec::new();
    for channel in &all_channels {
        match require_channel_read_access(&state.db, channel, auth.0.as_ref(), true).await {
            Ok(()) => accessible_channel_ids.push(channel.id.clone()),
            Err(AppError::Forbidden(_) | AppError::Unauthorized(_)) => {}
            Err(e) => return Err(e),
        }
    }
    if accessible_channel_ids.is_empty() {
        return Err(if auth.0.is_some() {
            AppError::Forbidden("no accessible channels".into())
        } else {
            AppError::Unauthorized("authentication required".into())
        });
    }

    // If channel_id param given, validate and intersect
    let final_channel_ids = if let Some(ref cid) = params.channel_id {
        if !accessible_channel_ids.contains(cid) {
            return Err(AppError::Forbidden(
                "you do not have access to that channel".to_string(),
            ));
        }
        // Also verify the channel belongs to this space
        let ch = db::channels::get_channel_row(&state.db, cid).await?;
        if ch.space_id.as_deref() != Some(&space_id) {
            return Err(AppError::NotFound("unknown_channel".to_string()));
        }
        vec![cid.clone()]
    } else {
        accessible_channel_ids
    };

    let limit = params.limit.unwrap_or(25).clamp(1, 100);

    let search_params = db::messages::SearchMessagesParams {
        channel_ids: &final_channel_ids,
        query: params.query.as_deref(),
        author_id: params.author_id.as_deref(),
        before: params.before.as_deref(),
        after: params.after.as_deref(),
        pinned: params.pinned,
        cursor: params.cursor.as_deref(),
        limit,
    };

    let mut rows = db::messages::search_messages(&state.db, &space_id, &search_params).await?;

    let has_more = rows.len() as i64 > limit;
    if has_more {
        rows.truncate(limit as usize);
    }

    let user_id = auth.0.as_ref().map(|u| u.user_id.as_str());
    let messages = messages_to_json(&state.db, &rows, user_id).await?;
    let last_id = rows.last().map(|m| m.id.clone());

    let mut response = serde_json::json!({ "data": messages });
    if has_more || last_id.is_some() {
        response["cursor"] = serde_json::json!({
            "after": last_id.unwrap_or_default(),
            "has_more": has_more
        });
    }
    Ok(Json(response))
}

pub async fn get_thread_info(
    state: State<AppState>,
    Path((channel_id, message_id)): Path<(String, String)>,
    auth: AuthUser,
) -> Result<Json<serde_json::Value>, AppError> {
    require_channel_membership(&state.db, &channel_id, &auth.user_id).await?;
    let msg = db::messages::get_message_row(&state.db, &message_id).await?;
    if msg.channel_id != channel_id {
        return Err(AppError::NotFound("unknown_message".to_string()));
    }
    let metadata = db::messages::get_thread_metadata(&state.db, &message_id).await?;
    Ok(Json(serde_json::json!({ "data": metadata })))
}

pub async fn list_active_threads(
    state: State<AppState>,
    Path(channel_id): Path<String>,
    auth: AuthUser,
) -> Result<Json<serde_json::Value>, AppError> {
    require_channel_membership(&state.db, &channel_id, &auth.user_id).await?;
    let rows = db::messages::list_active_threads(&state.db, &channel_id).await?;
    let messages = messages_to_json(&state.db, &rows, Some(&auth.user_id)).await?;
    Ok(Json(serde_json::json!({ "data": messages })))
}

// --- JSON serialization helpers ---

pub fn message_row_to_json(row: &MessageRow) -> serde_json::Value {
    message_row_to_json_with_attachments(row, &[], None)
}

pub fn message_row_to_json_with_attachments(
    row: &MessageRow,
    attachments: &[Attachment],
    reactions: Option<&Vec<ReactionAggregate>>,
) -> serde_json::Value {
    message_row_to_json_full(row, attachments, reactions, None)
}

pub fn message_row_to_json_full(
    row: &MessageRow,
    attachments: &[Attachment],
    reactions: Option<&Vec<ReactionAggregate>>,
    reply_count: Option<i64>,
) -> serde_json::Value {
    let mentions: Vec<String> = serde_json::from_str(&row.mentions).unwrap_or_default();
    let mention_roles: Vec<String> = serde_json::from_str(&row.mention_roles).unwrap_or_default();
    let embeds: Vec<serde_json::Value> = serde_json::from_str(&row.embeds).unwrap_or_default();

    let reactions_json = match reactions {
        Some(rs) if !rs.is_empty() => {
            let arr: Vec<serde_json::Value> = rs
                .iter()
                .map(|r| {
                    serde_json::json!({
                        "emoji": { "id": null, "name": r.emoji_name },
                        "count": r.count,
                        "me": r.includes_me,
                    })
                })
                .collect();
            serde_json::Value::Array(arr)
        }
        _ => serde_json::Value::Null,
    };

    let attachments_json: Vec<serde_json::Value> = attachments
        .iter()
        .map(|a| serde_json::to_value(a).unwrap_or_default())
        .collect();

    serde_json::json!({
        "id": row.id,
        "channel_id": row.channel_id,
        "space_id": row.space_id,
        "author_id": row.author_id,
        "content": row.content,
        "type": row.message_type,
        "timestamp": row.created_at,
        "edited_at": row.edited_at,
        "tts": row.tts,
        "pinned": row.pinned,
        "mention_everyone": row.mention_everyone,
        "mentions": mentions,
        "mention_roles": mention_roles,
        "attachments": attachments_json,
        "embeds": embeds,
        "reactions": reactions_json,
        "reply_to": row.reply_to,
        "flags": row.flags,
        "webhook_id": row.webhook_id,
        "thread_id": row.thread_id,
        "reply_count": reply_count.unwrap_or(0),
        "title": row.title
    })
}

/// Converts a batch of message rows to JSON, enriching each with its
/// reactions, super reactions, attachments, and thread reply counts.
pub async fn messages_to_json(
    pool: &sqlx::AnyPool,
    rows: &[MessageRow],
    current_user_id: Option<&str>,
) -> Result<Vec<serde_json::Value>, crate::error::AppError> {
    let ids: Vec<String> = rows.iter().map(|r| r.id.clone()).collect();
    let reactions_map =
        db::messages::get_reactions_for_messages(pool, &ids, current_user_id).await?;
    let attachments_map = db::attachments::get_attachments_for_messages(pool, &ids).await?;
    let reply_counts = db::messages::get_thread_reply_counts(pool, &ids).await?;
    let super_reactions = db::super_reactions::for_messages(pool, &ids, current_user_id).await?;
    let stickers = db::stickers::for_messages(pool, &ids).await?;
    let components = db::interactions::components_for_messages(pool, &ids).await?;
    let interactions = db::interactions::interactions_for_messages(pool, &ids).await?;
    let webhook_names = db::webhooks::usernames_for_messages(pool, &ids).await?;
    let polls = db::polls::polls_for_messages(pool, &ids, current_user_id).await?;
    Ok(rows
        .iter()
        .map(|row| {
            let atts = attachments_map
                .get(&row.id)
                .map(|v| v.as_slice())
                .unwrap_or(&[]);
            let count = reply_counts.get(&row.id).copied();
            let mut json = message_row_to_json_full(row, atts, reactions_map.get(&row.id), count);
            if let Some(s) = super_reactions.get(&row.id) {
                json["super_reactions"] = s.clone();
            }
            if let Some(s) = stickers.get(&row.id) {
                json["stickers"] = s.clone();
            }
            // A bot's buttons and menus, and the command it answers.
            if let Some(c) = components.get(&row.id) {
                json["components"] = c.clone();
            }
            if let Some(i) = interactions.get(&row.id) {
                json["interaction"] = i.clone();
            }
            // A webhook call may post under its own display name.
            if let Some(name) = webhook_names.get(&row.id) {
                json["webhook_author"] = serde_json::json!({ "name": name });
            }
            if let Some(poll) = polls.get(&row.id) {
                json["poll"] = poll.clone();
            }
            json
        })
        .collect())
}

/// Converts a batch of forum post rows to JSON, enriching each with
/// reactions, super reactions, attachments, thread reply counts, and last_reply_at.
pub async fn messages_to_forum_json(
    pool: &sqlx::AnyPool,
    rows: &[MessageRow],
    current_user_id: Option<&str>,
) -> Result<Vec<serde_json::Value>, crate::error::AppError> {
    let ids: Vec<String> = rows.iter().map(|r| r.id.clone()).collect();
    let reactions_map =
        db::messages::get_reactions_for_messages(pool, &ids, current_user_id).await?;
    let attachments_map = db::attachments::get_attachments_for_messages(pool, &ids).await?;
    let reply_counts = db::messages::get_thread_reply_counts(pool, &ids).await?;
    let last_reply_timestamps = db::messages::get_last_reply_timestamps(pool, &ids).await?;
    let super_reactions = db::super_reactions::for_messages(pool, &ids, current_user_id).await?;
    let stickers = db::stickers::for_messages(pool, &ids).await?;
    let polls = db::polls::polls_for_messages(pool, &ids, current_user_id).await?;
    Ok(rows
        .iter()
        .map(|row| {
            let atts = attachments_map
                .get(&row.id)
                .map(|v| v.as_slice())
                .unwrap_or(&[]);
            let count = reply_counts.get(&row.id).copied();
            let mut json = message_row_to_json_full(row, atts, reactions_map.get(&row.id), count);
            if let Some(ts) = last_reply_timestamps.get(&row.id) {
                json["last_reply_at"] = serde_json::Value::String(ts.clone());
            }
            if let Some(s) = super_reactions.get(&row.id) {
                json["super_reactions"] = s.clone();
            }
            if let Some(s) = stickers.get(&row.id) {
                json["stickers"] = s.clone();
            }
            if let Some(poll) = polls.get(&row.id) {
                json["poll"] = poll.clone();
            }
            json
        })
        .collect())
}

/// Try to detect image dimensions from raw bytes (PNG and JPEG).
pub(crate) fn detect_image_dimensions(bytes: &[u8]) -> (Option<i64>, Option<i64>) {
    // PNG: bytes 16-19 = width, 20-23 = height (big-endian u32 in IHDR)
    if bytes.len() >= 24 && bytes[0..8] == [0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A] {
        let width = u32::from_be_bytes([bytes[16], bytes[17], bytes[18], bytes[19]]) as i64;
        let height = u32::from_be_bytes([bytes[20], bytes[21], bytes[22], bytes[23]]) as i64;
        return (Some(width), Some(height));
    }

    // JPEG: scan for SOF0 (0xFF 0xC0) or SOF2 (0xFF 0xC2) marker
    if bytes.len() >= 2 && bytes[0] == 0xFF && bytes[1] == 0xD8 {
        let mut i = 2;
        while i + 1 < bytes.len() {
            if bytes[i] != 0xFF {
                i += 1;
                continue;
            }
            let marker = bytes[i + 1];
            if marker == 0xC0 || marker == 0xC2 {
                if i + 9 < bytes.len() {
                    let height = u16::from_be_bytes([bytes[i + 5], bytes[i + 6]]) as i64;
                    let width = u16::from_be_bytes([bytes[i + 7], bytes[i + 8]]) as i64;
                    return (Some(width), Some(height));
                }
                break;
            }
            // Skip marker segment
            if i + 3 < bytes.len() {
                let seg_len = u16::from_be_bytes([bytes[i + 2], bytes[i + 3]]) as usize;
                i += 2 + seg_len;
            } else {
                break;
            }
        }
    }

    (None, None)
}
