use std::collections::HashMap;

use sqlx::{AnyPool, Row};

use crate::error::AppError;
use crate::models::embed::Embed;
use crate::models::message::{CreateMessage, MessageRow, UpdateMessage};
use crate::snowflake;

fn row_to_message(row: sqlx::any::AnyRow) -> MessageRow {
    MessageRow {
        id: row.get("id"),
        channel_id: row.get("channel_id"),
        space_id: row.get("space_id"),
        author_id: row.get("author_id"),
        content: row.get("content"),
        message_type: row.get("type"),
        created_at: row.get("created_at"),
        edited_at: row.get("edited_at"),
        tts: crate::db::get_bool(&row, "tts"),
        pinned: crate::db::get_bool(&row, "pinned"),
        mention_everyone: crate::db::get_bool(&row, "mention_everyone"),
        mentions: row.get("mentions"),
        mention_roles: row.get("mention_roles"),
        embeds: row.get("embeds"),
        reply_to: row.get("reply_to"),
        flags: row.get("flags"),
        webhook_id: row.get("webhook_id"),
        thread_id: row.get("thread_id"),
        title: row.get("title"),
        origin: row.try_get("origin").ok().flatten(),
    }
}

const MESSAGE_COLUMNS: [&str; 20] = [
    "id",
    "channel_id",
    "space_id",
    "author_id",
    "content",
    "type",
    "created_at",
    "edited_at",
    "tts",
    "pinned",
    "mention_everyone",
    "mentions",
    "mention_roles",
    "embeds",
    "reply_to",
    "flags",
    "webhook_id",
    "thread_id",
    "title",
    "origin",
];

/// Build the canonical `SELECT ... FROM messages [alias]` projection so every
/// query feeding `row_to_message` stays in sync with `MessageRow`.
fn select_messages(alias: Option<&str>) -> String {
    match alias {
        Some(a) => {
            let cols = MESSAGE_COLUMNS
                .iter()
                .map(|col| format!("{a}.{col}"))
                .collect::<Vec<_>>()
                .join(", ");
            format!("SELECT {cols} FROM messages {a}")
        }
        None => format!("SELECT {} FROM messages", MESSAGE_COLUMNS.join(", ")),
    }
}

pub async fn get_message_row(pool: &AnyPool, message_id: &str) -> Result<MessageRow, AppError> {
    let select = select_messages(None);
    let row = sqlx::query(&super::q(&format!("{select} WHERE id = ?")))
        .bind(message_id)
        .fetch_optional(pool)
        .await?
        .ok_or_else(|| AppError::NotFound("unknown_message".to_string()))?;

    Ok(row_to_message(row))
}

pub async fn list_messages(
    pool: &AnyPool,
    channel_id: &str,
    after: Option<&str>,
    limit: i64,
    thread_id: Option<&str>,
) -> Result<Vec<MessageRow>, AppError> {
    let select = select_messages(None);
    let rows = match (after, thread_id) {
        (Some(after_id), Some(tid)) => {
            // Thread replies after a cursor
            sqlx::query(&super::q(&format!(
                "{select} WHERE channel_id = ? AND thread_id = ? AND id > ? ORDER BY id ASC LIMIT ?"
            )))
            .bind(channel_id)
            .bind(tid)
            .bind(after_id)
            .bind(limit + 1)
            .fetch_all(pool)
            .await?
        }
        (None, Some(tid)) => {
            // Thread replies (oldest first)
            sqlx::query(&super::q(&format!(
                "{select} WHERE channel_id = ? AND thread_id = ? ORDER BY id ASC LIMIT ?"
            )))
            .bind(channel_id)
            .bind(tid)
            .bind(limit + 1)
            .fetch_all(pool)
            .await?
        }
        (Some(after_id), None) => {
            // Main channel feed after a cursor (exclude thread replies)
            sqlx::query(&super::q(&format!(
                "{select} WHERE channel_id = ? AND thread_id IS NULL AND id > ? ORDER BY id ASC LIMIT ?"
            )))
            .bind(channel_id)
            .bind(after_id)
            .bind(limit + 1)
            .fetch_all(pool)
            .await?
        }
        (None, None) => {
            // Main channel feed (exclude thread replies)
            sqlx::query(&super::q(&format!(
                "{select} WHERE channel_id = ? AND thread_id IS NULL ORDER BY id DESC LIMIT ?"
            )))
            .bind(channel_id)
            .bind(limit + 1)
            .fetch_all(pool)
            .await?
        }
    };

    Ok(rows.into_iter().map(row_to_message).collect())
}

/// Lists top-level forum posts with optional sorting.
/// Returns posts along with their last_reply_at timestamps.
pub async fn list_forum_posts(
    pool: &AnyPool,
    channel_id: &str,
    after: Option<&str>,
    limit: i64,
    sort: &str,
) -> Result<Vec<MessageRow>, AppError> {
    // Forum posts are top-level messages (thread_id IS NULL).
    // Sort options: "latest_activity", "newest", "oldest"
    let order_clause = match sort {
        "latest_activity" => {
            // Order by the most recent reply (or the post itself if no replies)
            "ORDER BY COALESCE((SELECT MAX(m2.created_at) FROM messages m2 WHERE m2.thread_id = m.id), m.created_at) DESC"
        }
        "oldest" => "ORDER BY m.id ASC",
        // "newest" or default
        _ => "ORDER BY m.id DESC",
    };

    let select = select_messages(Some("m"));
    let rows = if let Some(after_id) = after {
        // For cursor-based pagination with sorting, use id as cursor
        let sql = format!(
            "{select} WHERE m.channel_id = ? AND m.thread_id IS NULL AND m.id > ? {order_clause} LIMIT ?"
        );
        sqlx::query(&super::q(&sql))
            .bind(channel_id)
            .bind(after_id)
            .bind(limit + 1)
            .fetch_all(pool)
            .await?
    } else {
        let sql = format!(
            "{select} WHERE m.channel_id = ? AND m.thread_id IS NULL {order_clause} LIMIT ?"
        );
        sqlx::query(&super::q(&sql))
            .bind(channel_id)
            .bind(limit + 1)
            .fetch_all(pool)
            .await?
    };

    Ok(rows.into_iter().map(row_to_message).collect())
}

/// Returns last_reply_at timestamps for multiple parent message IDs.
/// Result maps parent_message_id -> last_reply_at ISO timestamp.
pub async fn get_last_reply_timestamps(
    pool: &AnyPool,
    message_ids: &[String],
) -> Result<HashMap<String, String>, AppError> {
    if message_ids.is_empty() {
        return Ok(HashMap::new());
    }
    let placeholders: Vec<&str> = message_ids.iter().map(|_| "?").collect();
    let in_clause = placeholders.join(", ");
    let sql = format!(
        "SELECT thread_id, MAX(created_at) as last_reply_at FROM messages WHERE thread_id IN ({in_clause}) GROUP BY thread_id"
    );
    let sql = super::q(&sql);
    let mut q = sqlx::query(&sql);
    for id in message_ids {
        q = q.bind(id);
    }
    let rows = q.fetch_all(pool).await?;
    let mut result = HashMap::new();
    for row in &rows {
        let tid: String = row.get("thread_id");
        let ts: String = row.get("last_reply_at");
        result.insert(tid, ts);
    }
    Ok(result)
}

pub async fn create_message(
    pool: &AnyPool,
    channel_id: &str,
    author_id: &str,
    space_id: Option<&str>,
    input: &CreateMessage,
    cooldown_ms: i64,
) -> Result<MessageRow, AppError> {
    crate::e2ee::validate_message(
        pool,
        channel_id,
        author_id,
        &input.content,
        input.reply_to.as_deref(),
        None,
    )
    .await?;
    if space_id.is_none() {
        let channel = super::channels::get_channel_row(pool, channel_id).await?;
        if matches!(channel.channel_type.as_str(), "dm" | "group_dm") {
            crate::e2ee::validate_private_metadata(input)?;
        }
    }
    let id = snowflake::generate();
    let embeds_json = serde_json::to_string(&input.embeds.as_deref().unwrap_or(&[])).unwrap();

    // Resolve inline @-mentions so the persisted message (and its gateway
    // broadcast) carries the concrete recipient IDs. `@everyone`/`@here` set the
    // flag; `@username` resolves to member IDs within the space (DMs have no
    // space, so usernames there are left as plain text).
    let parsed = crate::mentions::parse_mentions(&input.content);
    let mention_user_ids = match space_id {
        Some(sid) if !parsed.usernames.is_empty() => {
            super::members::resolve_mention_user_ids(pool, sid, &parsed.usernames)
                .await
                .unwrap_or_default()
        }
        _ => Vec::new(),
    };
    let mentions_json = serde_json::to_string(&mention_user_ids).unwrap();

    // `cooldown_ms` is the slowmode interval already resolved for this author
    // by `middleware::permissions::slowmode_cooldown_ms` (0 = none). The
    // last-sent timestamp is still recorded when no cooldown applies so that
    // enabling slowmode later takes effect immediately.
    let cooldown_ms = cooldown_ms.max(0);
    let now = chrono::Utc::now().timestamp_millis();
    let mut tx = pool.begin().await?;
    if crate::e2ee::is_encrypted(&input.content) {
        crate::e2ee::lock_chat(&mut tx, channel_id).await?;
    }
    crate::e2ee::reserve_token(&mut tx, author_id, &input.content).await?;
    crate::e2ee::enforce_recipients(&mut tx, author_id, channel_id, &input.content).await?;
    // The conditional upsert serializes concurrent sends in both databases.
    // A failed message insert rolls the reservation back as well.
    let admitted = sqlx::query(&super::q("INSERT INTO message_cooldowns (channel_id,user_id,last_sent_ms) VALUES (?,?,?) ON CONFLICT(channel_id,user_id) DO UPDATE SET last_sent_ms=excluded.last_sent_ms WHERE ?=0 OR message_cooldowns.last_sent_ms <= ?"))
        .bind(channel_id).bind(author_id).bind(now).bind(cooldown_ms).bind(now - cooldown_ms).execute(&mut *tx).await?;
    if admitted.rows_affected() == 0 {
        let (last,): (i64,) = sqlx::query_as(&super::q(
            "SELECT last_sent_ms FROM message_cooldowns WHERE channel_id=? AND user_id=?",
        ))
        .bind(channel_id)
        .bind(author_id)
        .fetch_one(&mut *tx)
        .await?;
        return Err(AppError::RateLimited {
            retry_after: ((last + cooldown_ms - now).max(1) as u64).div_ceil(1000),
        });
    }

    sqlx::query(&super::q(
        "INSERT INTO messages (id, channel_id, space_id, author_id, content, tts, mention_everyone, mentions, embeds, reply_to, thread_id, title) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)"
    ))
    .bind(&id)
    .bind(channel_id)
    .bind(space_id)
    .bind(author_id)
    .bind(&input.content)
    .bind(input.tts.unwrap_or(false))
    .bind(parsed.everyone)
    .bind(&mentions_json)
    .bind(&embeds_json)
    .bind(&input.reply_to)
    .bind(&input.thread_id)
    .bind(&input.title)
    .execute(&mut *tx)
    .await?;

    // Only top-level messages bump channels.last_message_id. Thread replies live
    // inside a thread; bumping the channel pointer would make get_unread_channels
    // report the channel as unread for everyone who isn't following that thread.
    if input.thread_id.is_none() {
        sqlx::query(&super::q(
            "UPDATE channels SET last_message_id = ? WHERE id = ?",
        ))
        .bind(&id)
        .bind(channel_id)
        .execute(&mut *tx)
        .await?;
    }

    tx.commit().await?;
    get_message_row(pool, &id).await
}

/// Fields needed to mirror a remote message into the local replica.
pub struct RemoteMessageInsert<'a> {
    /// Qualified message ID (`<snowflake>@<domain>`), assigned by the home server.
    pub id: &'a str,
    pub channel_id: &'a str,
    pub space_id: Option<&'a str>,
    /// Qualified author ID (already upserted into `users`).
    pub author_id: &'a str,
    pub content: &'a str,
    pub created_at: &'a str,
    pub mention_everyone: bool,
    /// JSON array of qualified mention user IDs.
    pub mentions_json: &'a str,
    /// JSON array of embeds.
    pub embeds_json: &'a str,
    pub reply_to: Option<&'a str>,
    /// Home domain of the message (always set for replicas).
    pub origin: &'a str,
}

/// Insert a mirrored copy of a remote message. Idempotent: a duplicate delivery
/// (same qualified ID) is a no-op. Returns `None` when the message already
/// existed (so callers can skip re-broadcasting), `Some(row)` when newly stored.
pub async fn insert_remote_message(
    pool: &AnyPool,
    msg: &RemoteMessageInsert<'_>,
) -> Result<Option<MessageRow>, AppError> {
    let channel = super::channels::get_channel_row(pool, msg.channel_id).await?;
    if matches!(channel.channel_type.as_str(), "dm" | "group_dm") {
        crate::e2ee::validate_message(
            pool,
            msg.channel_id,
            msg.author_id,
            msg.content,
            msg.reply_to,
            None,
        )
        .await?;
    }
    let res = sqlx::query(&super::q(
        "INSERT INTO messages (id, channel_id, space_id, author_id, content, mention_everyone, mentions, embeds, reply_to, created_at, origin) \
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?) ON CONFLICT (id) DO NOTHING",
    ))
    .bind(msg.id)
    .bind(msg.channel_id)
    .bind(msg.space_id)
    .bind(msg.author_id)
    .bind(msg.content)
    .bind(msg.mention_everyone)
    .bind(msg.mentions_json)
    .bind(msg.embeds_json)
    .bind(msg.reply_to)
    .bind(msg.created_at)
    .bind(msg.origin)
    .execute(pool)
    .await?;

    if res.rows_affected() == 0 {
        return Ok(None);
    }

    sqlx::query(&super::q(
        "UPDATE channels SET last_message_id = ? WHERE id = ?",
    ))
    .bind(msg.id)
    .bind(msg.channel_id)
    .execute(pool)
    .await?;

    Ok(Some(get_message_row(pool, msg.id).await?))
}

/// Creates a system message with a custom type (e.g. "member_join", "member_leave", "pin").
/// Unlike `create_message`, this sets the `type` column to the given value.
pub async fn create_system_message(
    pool: &AnyPool,
    channel_id: &str,
    author_id: &str,
    space_id: &str,
    content: &str,
    message_type: &str,
) -> Result<MessageRow, AppError> {
    create_system_message_with_reply(
        pool,
        channel_id,
        author_id,
        space_id,
        content,
        message_type,
        None,
    )
    .await
}

/// Creates a system message with a custom type and an optional `reply_to`
/// reference (used e.g. by `"pin"` system messages pointing at the pinned
/// message).
pub async fn create_system_message_with_reply(
    pool: &AnyPool,
    channel_id: &str,
    author_id: &str,
    space_id: &str,
    content: &str,
    message_type: &str,
    reply_to: Option<&str>,
) -> Result<MessageRow, AppError> {
    let id = snowflake::generate();

    sqlx::query(&super::q(
        "INSERT INTO messages (id, channel_id, space_id, author_id, content, type, tts, embeds, reply_to) VALUES (?, ?, ?, ?, ?, ?, FALSE, '[]', ?)"
    ))
    .bind(&id)
    .bind(channel_id)
    .bind(space_id)
    .bind(author_id)
    .bind(content)
    .bind(message_type)
    .bind(reply_to)
    .execute(pool)
    .await?;

    // Update last_message_id on the channel
    sqlx::query(&super::q(
        "UPDATE channels SET last_message_id = ? WHERE id = ?",
    ))
    .bind(&id)
    .bind(channel_id)
    .execute(pool)
    .await?;

    get_message_row(pool, &id).await
}

enum EmbedSource {
    ExplicitEdit,
    LinkPreview,
}

/// Only the background unfurler may attach previews without marking an edit.
/// Keep the same private-channel checks and transaction as explicit edits.
pub async fn attach_link_previews(
    pool: &AnyPool,
    message_id: &str,
    embeds: Vec<Embed>,
    is_postgres: bool,
) -> Result<MessageRow, AppError> {
    let input = UpdateMessage {
        content: None,
        embeds: Some(embeds),
        title: None,
    };
    apply_message_update(
        pool,
        message_id,
        &input,
        is_postgres,
        EmbedSource::LinkPreview,
    )
    .await
}

pub async fn update_message(
    pool: &AnyPool,
    message_id: &str,
    input: &UpdateMessage,
    is_postgres: bool,
) -> Result<MessageRow, AppError> {
    apply_message_update(
        pool,
        message_id,
        input,
        is_postgres,
        EmbedSource::ExplicitEdit,
    )
    .await
}

async fn apply_message_update(
    pool: &AnyPool,
    message_id: &str,
    input: &UpdateMessage,
    is_postgres: bool,
    source: EmbedSource,
) -> Result<MessageRow, AppError> {
    let existing = get_message_row(pool, message_id).await?;
    let channel = super::channels::get_channel_row(pool, &existing.channel_id).await?;
    if matches!(channel.channel_type.as_str(), "dm" | "group_dm")
        && (input.embeds.is_some() || input.title.is_some())
    {
        return Err(AppError::BadRequest(
            "Private message metadata must be encrypted".into(),
        ));
    }
    if let Some(content) = &input.content {
        crate::e2ee::validate_message(
            pool,
            &existing.channel_id,
            &existing.author_id,
            content,
            existing.reply_to.as_deref(),
            Some(message_id),
        )
        .await?;
    }
    let mut tx = pool.begin().await?;
    if input
        .content
        .as_ref()
        .is_some_and(|c| crate::e2ee::is_encrypted(c))
    {
        crate::e2ee::lock_chat(&mut tx, &existing.channel_id).await?;
    }
    if let Some(content) = &input.content {
        crate::e2ee::reserve_token(&mut tx, &existing.author_id, content).await?;
        crate::e2ee::enforce_recipients(
            &mut tx,
            &existing.author_id,
            &existing.channel_id,
            content,
        )
        .await?;
    }
    let now_fn = crate::db::now_sql(is_postgres);
    if let Some(ref content) = input.content {
        let sql = format!(
            "UPDATE messages SET content = ?, edited_at = {now_fn}, updated_at = {now_fn} WHERE id = ?"
        );
        let sql = super::q(&sql);
        sqlx::query(&sql)
            .bind(content)
            .bind(message_id)
            .execute(&mut *tx)
            .await?;
    }
    if let Some(ref embeds) = input.embeds {
        let embeds_json = serde_json::to_string(embeds).unwrap();
        let sql = match source {
            EmbedSource::ExplicitEdit => format!(
                "UPDATE messages SET embeds = ?, edited_at = {now_fn}, updated_at = {now_fn} WHERE id = ?"
            ),
            EmbedSource::LinkPreview => format!(
                "UPDATE messages SET embeds = ?, updated_at = {now_fn} WHERE id = ?"
            ),
        };
        let sql = super::q(&sql);
        sqlx::query(&sql)
            .bind(&embeds_json)
            .bind(message_id)
            .execute(&mut *tx)
            .await?;
    }
    if let Some(ref title) = input.title {
        let sql = format!(
            "UPDATE messages SET title = ?, edited_at = {now_fn}, updated_at = {now_fn} WHERE id = ?"
        );
        let sql = super::q(&sql);
        sqlx::query(&sql)
            .bind(title)
            .bind(message_id)
            .execute(&mut *tx)
            .await?;
    }
    tx.commit().await?;
    get_message_row(pool, message_id).await
}

pub async fn delete_message(pool: &AnyPool, message_id: &str) -> Result<(), AppError> {
    sqlx::query(&super::q("DELETE FROM messages WHERE id = ?"))
        .bind(message_id)
        .execute(pool)
        .await?;
    Ok(())
}

/// Apply an authoritative edit to a mirrored (replica) message. `content` and
/// `edited_at` are taken verbatim from the home server when present.
pub async fn edit_remote_message(
    pool: &AnyPool,
    message_id: &str,
    content: Option<&str>,
    edited_at: Option<&str>,
) -> Result<(), AppError> {
    let existing = get_message_row(pool, message_id).await?;
    let channel = super::channels::get_channel_row(pool, &existing.channel_id).await?;
    if matches!(channel.channel_type.as_str(), "dm" | "group_dm") {
        if let Some(content) = content {
            crate::e2ee::validate_message(
                pool,
                &existing.channel_id,
                &existing.author_id,
                content,
                existing.reply_to.as_deref(),
                Some(message_id),
            )
            .await?;
        }
    }
    if let Some(content) = content {
        sqlx::query(&super::q("UPDATE messages SET content = ? WHERE id = ?"))
            .bind(content)
            .bind(message_id)
            .execute(pool)
            .await?;
    }
    if let Some(edited_at) = edited_at {
        sqlx::query(&super::q("UPDATE messages SET edited_at = ? WHERE id = ?"))
            .bind(edited_at)
            .bind(message_id)
            .execute(pool)
            .await?;
    }
    Ok(())
}

/// Insert a reaction (idempotent). Used by the federation applier and the home
/// server when a remote user reacts.
pub async fn add_reaction(
    pool: &AnyPool,
    message_id: &str,
    user_id: &str,
    emoji: &str,
) -> Result<(), AppError> {
    sqlx::query(&super::q(
        "INSERT INTO reactions (message_id, user_id, emoji_name) VALUES (?, ?, ?) ON CONFLICT DO NOTHING",
    ))
    .bind(message_id)
    .bind(user_id)
    .bind(emoji)
    .execute(pool)
    .await?;
    Ok(())
}

pub async fn remove_reaction(
    pool: &AnyPool,
    message_id: &str,
    user_id: &str,
    emoji: &str,
) -> Result<(), AppError> {
    sqlx::query(&super::q(
        "DELETE FROM reactions WHERE message_id = ? AND user_id = ? AND emoji_name = ?",
    ))
    .bind(message_id)
    .bind(user_id)
    .bind(emoji)
    .execute(pool)
    .await?;
    Ok(())
}

/// Ids of [author_id]'s messages in [space_id] posted at or after [cutoff],
/// returned as `(message_id, channel_id)` pairs.
///
/// [cutoff] is a `YYYY-MM-DD HH:MM:SS` UTC stamp — the format `created_at` is
/// stored in on both backends — so the comparison is a plain lexicographic one,
/// the same trick `search_messages` uses for its before/after filters.
///
/// Backs the ban flow's optional message purge; the caller deletes each row so
/// the attachment cleanup and gateway fanout match a single delete exactly.
pub async fn list_author_messages_in_space_since(
    pool: &AnyPool,
    space_id: &str,
    author_id: &str,
    cutoff: &str,
) -> Result<Vec<(String, String)>, AppError> {
    let rows = sqlx::query_as::<_, (String, String)>(&super::q(
        "SELECT id, channel_id FROM messages WHERE space_id = ? AND author_id = ? AND created_at >= ? ORDER BY id DESC",
    ))
    .bind(space_id)
    .bind(author_id)
    .bind(cutoff)
    .fetch_all(pool)
    .await?;
    Ok(rows)
}

pub async fn bulk_delete_messages(
    pool: &AnyPool,
    channel_id: &str,
    message_ids: &[String],
) -> Result<(), AppError> {
    for id in message_ids {
        sqlx::query(&super::q(
            "DELETE FROM messages WHERE id = ? AND channel_id = ?",
        ))
        .bind(id)
        .bind(channel_id)
        .execute(pool)
        .await?;
    }
    Ok(())
}

/// Pins `message_id` in `channel_id`. Returns `Ok(true)` if this call newly
/// pinned the message, or `Ok(false)` if it was already pinned.
pub async fn pin_message(
    pool: &AnyPool,
    channel_id: &str,
    message_id: &str,
    is_postgres: bool,
) -> Result<bool, AppError> {
    let sql = if is_postgres {
        "INSERT INTO pinned_messages (channel_id, message_id) VALUES (?, ?) ON CONFLICT DO NOTHING"
    } else {
        "INSERT OR IGNORE INTO pinned_messages (channel_id, message_id) VALUES (?, ?)"
    };
    let result = sqlx::query(&super::q(sql))
        .bind(channel_id)
        .bind(message_id)
        .execute(pool)
        .await?;
    let newly_pinned = result.rows_affected() > 0;
    sqlx::query(&super::q("UPDATE messages SET pinned = TRUE WHERE id = ?"))
        .bind(message_id)
        .execute(pool)
        .await?;
    Ok(newly_pinned)
}

pub async fn unpin_message(
    pool: &AnyPool,
    channel_id: &str,
    message_id: &str,
) -> Result<(), AppError> {
    sqlx::query(&super::q(
        "DELETE FROM pinned_messages WHERE channel_id = ? AND message_id = ?",
    ))
    .bind(channel_id)
    .bind(message_id)
    .execute(pool)
    .await?;
    sqlx::query(&super::q("UPDATE messages SET pinned = FALSE WHERE id = ?"))
        .bind(message_id)
        .execute(pool)
        .await?;
    Ok(())
}

pub struct SearchMessagesParams<'a> {
    pub channel_ids: &'a [String],
    pub query: Option<&'a str>,
    pub author_id: Option<&'a str>,
    pub before: Option<&'a str>,
    pub after: Option<&'a str>,
    pub pinned: Option<bool>,
    pub cursor: Option<&'a str>,
    pub limit: i64,
}

pub async fn search_messages(
    pool: &AnyPool,
    space_id: &str,
    params: &SearchMessagesParams<'_>,
) -> Result<Vec<MessageRow>, AppError> {
    if params.channel_ids.is_empty() {
        return Ok(Vec::new());
    }

    let placeholders: Vec<&str> = params.channel_ids.iter().map(|_| "?").collect();
    let in_clause = placeholders.join(", ");

    let select = select_messages(None);
    let mut sql = format!("{select} WHERE space_id = ? AND channel_id IN ({in_clause})");
    // We'll track bind values in order after space_id and channel_ids
    let mut bind_strings: Vec<String> = Vec::new();

    if let Some(q) = params.query {
        sql.push_str(" AND content LIKE ?");
        bind_strings.push(format!("%{q}%"));
    }
    if let Some(author) = params.author_id {
        sql.push_str(" AND author_id = ?");
        bind_strings.push(author.to_string());
    }
    if let Some(before) = params.before {
        sql.push_str(" AND created_at < ?");
        bind_strings.push(before.to_string());
    }
    if let Some(after) = params.after {
        sql.push_str(" AND created_at > ?");
        bind_strings.push(after.to_string());
    }
    if let Some(pinned) = params.pinned {
        // Use inline literal to avoid binding a string to a BOOLEAN column
        // (PostgreSQL rejects string "1"/"0" for BOOLEAN in prepared statements).
        let lit = if pinned { "TRUE" } else { "FALSE" };
        sql.push_str(&format!(" AND pinned = {lit}"));
    }
    if let Some(cursor) = params.cursor {
        sql.push_str(" AND id < ?");
        bind_strings.push(cursor.to_string());
    }

    sql.push_str(" ORDER BY id DESC LIMIT ?");

    let sql = super::q(&sql);
    let mut q = sqlx::query(&sql);
    q = q.bind(space_id);
    for cid in params.channel_ids {
        q = q.bind(cid);
    }
    for val in &bind_strings {
        q = q.bind(val);
    }
    q = q.bind(params.limit + 1);

    let rows = q.fetch_all(pool).await?;
    Ok(rows.into_iter().map(row_to_message).collect())
}

pub async fn list_pinned_messages(
    pool: &AnyPool,
    channel_id: &str,
) -> Result<Vec<MessageRow>, AppError> {
    let select = select_messages(Some("m"));
    let sql = format!(
        "{select} INNER JOIN pinned_messages p ON m.id = p.message_id WHERE p.channel_id = ? ORDER BY p.pinned_at DESC"
    );
    let rows = sqlx::query(&super::q(&sql))
        .bind(channel_id)
        .fetch_all(pool)
        .await?;

    Ok(rows.into_iter().map(row_to_message).collect())
}

/// Returns the number of thread replies for a given parent message ID.
pub async fn get_thread_reply_count(
    pool: &AnyPool,
    parent_message_id: &str,
) -> Result<i64, AppError> {
    let row = sqlx::query(&super::q(
        "SELECT COUNT(*) as cnt FROM messages WHERE thread_id = ?",
    ))
    .bind(parent_message_id)
    .fetch_one(pool)
    .await?;
    Ok(row.get::<i64, _>("cnt"))
}

/// Returns reply counts for multiple parent message IDs in a single query.
/// Result maps parent_message_id -> reply_count.
pub async fn get_thread_reply_counts(
    pool: &AnyPool,
    message_ids: &[String],
) -> Result<HashMap<String, i64>, AppError> {
    if message_ids.is_empty() {
        return Ok(HashMap::new());
    }
    let placeholders: Vec<&str> = message_ids.iter().map(|_| "?").collect();
    let in_clause = placeholders.join(", ");
    let sql = format!(
        "SELECT thread_id, COUNT(*) as cnt FROM messages WHERE thread_id IN ({in_clause}) GROUP BY thread_id"
    );
    let sql = super::q(&sql);
    let mut q = sqlx::query(&sql);
    for id in message_ids {
        q = q.bind(id);
    }
    let rows = q.fetch_all(pool).await?;
    let mut result = HashMap::new();
    for row in &rows {
        let tid: String = row.get("thread_id");
        let cnt: i64 = row.get("cnt");
        result.insert(tid, cnt);
    }
    Ok(result)
}

/// Returns thread metadata for a parent message: reply count, last reply timestamp,
/// and participant user IDs.
pub async fn get_thread_metadata(
    pool: &AnyPool,
    parent_message_id: &str,
) -> Result<serde_json::Value, AppError> {
    let count_row = sqlx::query(&super::q(
        "SELECT COUNT(*) as cnt FROM messages WHERE thread_id = ?",
    ))
    .bind(parent_message_id)
    .fetch_one(pool)
    .await?;
    let reply_count: i64 = count_row.get("cnt");

    let last_reply_row = sqlx::query(&super::q(
        "SELECT created_at FROM messages WHERE thread_id = ? ORDER BY id DESC LIMIT 1",
    ))
    .bind(parent_message_id)
    .fetch_optional(pool)
    .await?;
    let last_reply_at: Option<String> = last_reply_row.map(|r| r.get("created_at"));

    let participant_rows = sqlx::query(&super::q(
        "SELECT DISTINCT author_id FROM messages WHERE thread_id = ?",
    ))
    .bind(parent_message_id)
    .fetch_all(pool)
    .await?;
    let participants: Vec<String> = participant_rows
        .iter()
        .map(|r| r.get("author_id"))
        .collect();

    Ok(serde_json::json!({
        "reply_count": reply_count,
        "last_reply_at": last_reply_at,
        "participants": participants,
    }))
}

/// Lists parent messages that have at least one thread reply in a channel.
pub async fn list_active_threads(
    pool: &AnyPool,
    channel_id: &str,
) -> Result<Vec<MessageRow>, AppError> {
    let select = select_messages(None);
    let sql = format!(
        "{select} WHERE channel_id = ? AND id IN (SELECT DISTINCT thread_id FROM messages WHERE thread_id IS NOT NULL AND channel_id = ?) ORDER BY id DESC"
    );
    let sql = super::q(&sql);
    let rows = sqlx::query(&sql)
        .bind(channel_id)
        .bind(channel_id)
        .fetch_all(pool)
        .await?;
    Ok(rows.into_iter().map(row_to_message).collect())
}

/// Reaction counts grouped by (message_id, emoji_name), with an `includes_me`
/// flag for the requesting user.
pub struct ReactionAggregate {
    pub emoji_name: String,
    pub count: i64,
    pub includes_me: bool,
}

/// Fetches aggregated reaction data for a set of messages in one query.
/// Returns a map from message_id to its list of reaction aggregates.
pub async fn get_reactions_for_messages(
    pool: &AnyPool,
    message_ids: &[String],
    current_user_id: Option<&str>,
) -> Result<HashMap<String, Vec<ReactionAggregate>>, AppError> {
    if message_ids.is_empty() {
        return Ok(HashMap::new());
    }

    let placeholders: Vec<&str> = message_ids.iter().map(|_| "?").collect();
    let in_clause = placeholders.join(", ");

    // Use MIN(created_at) instead of MIN(rowid) for cross-database compatibility
    let sql = format!(
        "SELECT message_id, emoji_name, COUNT(*) as cnt \
         FROM reactions WHERE message_id IN ({in_clause}) \
         GROUP BY message_id, emoji_name \
         ORDER BY message_id, MIN(created_at)"
    );

    let sql = super::q(&sql);
    let mut q = sqlx::query(&sql);
    for id in message_ids {
        q = q.bind(id);
    }
    let rows = q.fetch_all(pool).await?;

    let mut result: HashMap<String, Vec<ReactionAggregate>> = HashMap::new();
    for row in &rows {
        let msg_id: String = row.get("message_id");
        let emoji_name: String = row.get("emoji_name");
        let count: i64 = row.get("cnt");
        result.entry(msg_id).or_default().push(ReactionAggregate {
            emoji_name,
            count,
            includes_me: false,
        });
    }

    // If we have a current user, check which reactions they've added
    if let Some(user_id) = current_user_id {
        let me_sql = format!(
            "SELECT message_id, emoji_name FROM reactions \
             WHERE message_id IN ({in_clause}) AND user_id = ?"
        );
        let me_sql = super::q(&me_sql);
        let mut mq = sqlx::query(&me_sql);
        for id in message_ids {
            mq = mq.bind(id);
        }
        mq = mq.bind(user_id);
        let me_rows = mq.fetch_all(pool).await?;

        for row in &me_rows {
            let msg_id: String = row.get("message_id");
            let emoji_name: String = row.get("emoji_name");
            if let Some(reactions) = result.get_mut(&msg_id) {
                for r in reactions.iter_mut() {
                    if r.emoji_name == emoji_name {
                        r.includes_me = true;
                    }
                }
            }
        }
    }

    Ok(result)
}
