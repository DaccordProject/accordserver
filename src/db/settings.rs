use sqlx::{AnyPool, Row};

use crate::error::AppError;
use crate::models::settings::{ServerSettings, UpdateServerSettings};

pub async fn get_settings(pool: &AnyPool) -> Result<ServerSettings, AppError> {
    let row = sqlx::query(
        "SELECT max_emoji_size, max_avatar_size, max_sound_size, max_attachment_size, \
         max_attachments_per_message, upload_requests_per_minute, upload_bytes_per_minute, server_name, registration_policy, allow_user_space_creation, max_spaces, \
         max_members_per_space, motd, public_listing, tos_enabled, tos_text, \
         tos_version, tos_url, updated_at \
         FROM server_settings WHERE id = 1",
    )
    .fetch_one(pool)
    .await?;

    Ok(ServerSettings {
        max_emoji_size: row.get("max_emoji_size"),
        max_avatar_size: row.get("max_avatar_size"),
        max_sound_size: row.get("max_sound_size"),
        max_attachment_size: row.get("max_attachment_size"),
        max_attachments_per_message: row.get("max_attachments_per_message"),
        upload_requests_per_minute: row.get("upload_requests_per_minute"),
        upload_bytes_per_minute: row.get("upload_bytes_per_minute"),
        server_name: row.get("server_name"),
        registration_policy: row.get("registration_policy"),
        allow_user_space_creation: crate::db::get_bool(&row, "allow_user_space_creation"),
        max_spaces: row.get("max_spaces"),
        max_members_per_space: row.get("max_members_per_space"),
        motd: row.get("motd"),
        public_listing: crate::db::get_bool(&row, "public_listing"),
        tos_enabled: crate::db::get_bool(&row, "tos_enabled"),
        tos_text: row.get("tos_text"),
        tos_version: row.get("tos_version"),
        tos_url: row.get("tos_url"),
        updated_at: row.get("updated_at"),
    })
}

pub async fn update_settings(
    pool: &AnyPool,
    input: &UpdateServerSettings,
    is_postgres: bool,
) -> Result<ServerSettings, AppError> {
    let now_fn = crate::db::now_sql(is_postgres);
    let mut sets = Vec::new();
    if input.max_emoji_size.is_some() {
        sets.push("max_emoji_size = ?");
    }
    if input.max_avatar_size.is_some() {
        sets.push("max_avatar_size = ?");
    }
    if input.max_sound_size.is_some() {
        sets.push("max_sound_size = ?");
    }
    if input.max_attachment_size.is_some() {
        sets.push("max_attachment_size = ?");
    }
    if input.max_attachments_per_message.is_some() {
        sets.push("max_attachments_per_message = ?");
    }
    if input.upload_requests_per_minute.is_some() {
        sets.push("upload_requests_per_minute = ?");
    }
    if input.upload_bytes_per_minute.is_some() {
        sets.push("upload_bytes_per_minute = ?");
    }
    if input.server_name.is_some() {
        sets.push("server_name = ?");
    }
    if input.registration_policy.is_some() {
        sets.push("registration_policy = ?");
    }
    if input.allow_user_space_creation.is_some() {
        sets.push("allow_user_space_creation = ?");
    }
    if input.max_spaces.is_some() {
        sets.push("max_spaces = ?");
    }
    if input.max_members_per_space.is_some() {
        sets.push("max_members_per_space = ?");
    }
    if input.motd.is_some() {
        sets.push("motd = ?");
    }
    if input.public_listing.is_some() {
        sets.push("public_listing = ?");
    }
    if input.tos_enabled.is_some() {
        sets.push("tos_enabled = ?");
    }
    if input.tos_text.is_some() {
        sets.push("tos_text = ?");
        // Auto-bump tos_version when tos_text changes (unless explicitly provided)
        if input.tos_version.is_none() {
            sets.push("tos_version = tos_version + 1");
        }
    }
    if input.tos_version.is_some() {
        sets.push("tos_version = ?");
    }
    if input.tos_url.is_some() {
        sets.push("tos_url = ?");
    }

    if sets.is_empty() {
        return get_settings(pool).await;
    }

    let updated_at_set = format!("updated_at = {now_fn}");
    sets.push(&updated_at_set);

    let sql = format!(
        "UPDATE server_settings SET {} WHERE id = 1",
        sets.join(", ")
    );
    let sql = super::q(&sql);

    let mut query = sqlx::query(&sql);
    if let Some(v) = input.max_emoji_size {
        query = query.bind(v);
    }
    if let Some(v) = input.max_avatar_size {
        query = query.bind(v);
    }
    if let Some(v) = input.max_sound_size {
        query = query.bind(v);
    }
    if let Some(v) = input.max_attachment_size {
        query = query.bind(v);
    }
    if let Some(v) = input.max_attachments_per_message {
        query = query.bind(v);
    }
    if let Some(v) = input.upload_requests_per_minute {
        query = query.bind(v);
    }
    if let Some(v) = input.upload_bytes_per_minute {
        query = query.bind(v);
    }
    if let Some(ref v) = input.server_name {
        query = query.bind(v);
    }
    if let Some(ref v) = input.registration_policy {
        query = query.bind(v);
    }
    if let Some(v) = input.allow_user_space_creation {
        query = query.bind(v);
    }
    if let Some(v) = input.max_spaces {
        query = query.bind(v);
    }
    if let Some(v) = input.max_members_per_space {
        query = query.bind(v);
    }
    if let Some(ref v) = input.motd {
        query = query.bind(v);
    }
    if let Some(v) = input.public_listing {
        query = query.bind(v);
    }
    if let Some(v) = input.tos_enabled {
        query = query.bind(v);
    }
    if let Some(ref v) = input.tos_text {
        query = query.bind(v);
    }
    if let Some(v) = input.tos_version {
        query = query.bind(v);
    }
    if let Some(ref v) = input.tos_url {
        query = query.bind(v);
    }

    query.execute(pool).await?;

    get_settings(pool).await
}
