use std::collections::HashMap;

use sqlx::{AnyPool, Row};

use crate::error::AppError;

/// Maximum distinct super-reaction emojis allowed on a single message.
pub const MAX_SUPER_REACTIONS_PER_MESSAGE: i64 = 20;

/// Adds `user_id`'s super reaction; returns `false` when it was already present.
/// Enforces `MAX_SUPER_REACTIONS_PER_MESSAGE` distinct emojis per message inside
/// a transaction so concurrent inserts cannot exceed the cap.
pub async fn add(
    pool: &AnyPool,
    is_postgres: bool,
    message_id: &str,
    user_id: &str,
    emoji: &str,
) -> Result<bool, AppError> {
    let mut tx = pool.begin().await?;
    if is_postgres {
        // Serialize per-message cap checks across concurrent PostgreSQL connections.
        // SQLite acquires a write lock on the INSERT below.
        let exists = sqlx::query(&super::q("SELECT id FROM messages WHERE id = ? FOR UPDATE"))
            .bind(message_id)
            .fetch_optional(&mut *tx)
            .await?;
        if exists.is_none() {
            return Err(AppError::NotFound("unknown_message".into()));
        }
    }

    let result = sqlx::query(&super::q(
        "INSERT INTO super_reactions (message_id, user_id, emoji_name) VALUES (?, ?, ?) \
         ON CONFLICT (message_id, user_id, emoji_name) DO NOTHING",
    ))
    .bind(message_id)
    .bind(user_id)
    .bind(emoji)
    .execute(&mut *tx)
    .await?;

    if result.rows_affected() == 0 {
        tx.commit().await?;
        return Ok(false);
    }

    let row = sqlx::query(&super::q(
        "SELECT COUNT(DISTINCT emoji_name) AS cnt FROM super_reactions WHERE message_id = ?",
    ))
    .bind(message_id)
    .fetch_one(&mut *tx)
    .await?;
    let distinct_count: i64 = row.get("cnt");
    if distinct_count > MAX_SUPER_REACTIONS_PER_MESSAGE {
        return Err(AppError::BadRequest(format!(
            "maximum {MAX_SUPER_REACTIONS_PER_MESSAGE} super reactions per message"
        )));
    }

    tx.commit().await?;
    Ok(true)
}

/// Removes `user_id`'s super reaction; returns `false` when there was none.
pub async fn remove(
    pool: &AnyPool,
    message_id: &str,
    user_id: &str,
    emoji: &str,
) -> Result<bool, AppError> {
    let result = sqlx::query(&super::q(
        "DELETE FROM super_reactions WHERE message_id = ? AND user_id = ? AND emoji_name = ?",
    ))
    .bind(message_id)
    .bind(user_id)
    .bind(emoji)
    .execute(pool)
    .await?;
    Ok(result.rows_affected() > 0)
}

/// Removes all super reactions on `message_id`; returns `false` when there were none.
pub async fn remove_all(pool: &AnyPool, message_id: &str) -> Result<bool, AppError> {
    let result = sqlx::query(&super::q(
        "DELETE FROM super_reactions WHERE message_id = ?",
    ))
    .bind(message_id)
    .execute(pool)
    .await?;
    Ok(result.rows_affected() > 0)
}

/// Lists user IDs that super-reacted with `emoji` on `message_id`.
pub async fn list_users(
    pool: &AnyPool,
    message_id: &str,
    emoji: &str,
) -> Result<Vec<String>, AppError> {
    let users = sqlx::query_as::<_, (String,)>(&super::q(
        "SELECT user_id FROM super_reactions \
         WHERE message_id = ? AND emoji_name = ? ORDER BY created_at, user_id",
    ))
    .bind(message_id)
    .bind(emoji)
    .fetch_all(pool)
    .await?;
    Ok(users.into_iter().map(|r| r.0).collect())
}

/// Each message's super reactions as `[{emoji, count, me}]`, first added first.
pub async fn for_messages(
    pool: &AnyPool,
    ids: &[String],
    current_user_id: Option<&str>,
) -> Result<HashMap<String, serde_json::Value>, AppError> {
    if ids.is_empty() {
        return Ok(HashMap::new());
    }
    let placeholders = vec!["?"; ids.len()].join(", ");
    let sql = super::q(&format!(
        "SELECT message_id, emoji_name, COUNT(*) AS cnt \
         FROM super_reactions WHERE message_id IN ({placeholders}) \
         GROUP BY message_id, emoji_name \
         ORDER BY message_id, MIN(created_at), emoji_name"
    ));
    let mut query = sqlx::query(&sql);
    for id in ids {
        query = query.bind(id);
    }

    struct Entry {
        emoji: String,
        count: i64,
        me: bool,
    }
    let mut grouped: HashMap<String, Vec<Entry>> = HashMap::new();
    for row in query.fetch_all(pool).await? {
        let message_id: String = row.get("message_id");
        let emoji: String = row.get("emoji_name");
        let count: i64 = row.get("cnt");
        grouped.entry(message_id).or_default().push(Entry {
            emoji,
            count,
            me: false,
        });
    }

    if let Some(user_id) = current_user_id {
        if !grouped.is_empty() {
            let me_sql = super::q(&format!(
                "SELECT message_id, emoji_name FROM super_reactions \
                 WHERE message_id IN ({placeholders}) AND user_id = ?"
            ));
            let mut mq = sqlx::query(&me_sql);
            for id in ids {
                mq = mq.bind(id);
            }
            mq = mq.bind(user_id);
            for row in mq.fetch_all(pool).await? {
                let message_id: String = row.get("message_id");
                let emoji: String = row.get("emoji_name");
                if let Some(entries) = grouped.get_mut(&message_id) {
                    for entry in entries.iter_mut() {
                        if entry.emoji == emoji {
                            entry.me = true;
                        }
                    }
                }
            }
        }
    }

    Ok(grouped
        .into_iter()
        .map(|(id, entries)| {
            let list = entries
                .into_iter()
                .map(|e| {
                    serde_json::json!({
                        "emoji": e.emoji,
                        "count": e.count,
                        "me": e.me,
                    })
                })
                .collect();
            (id, serde_json::Value::Array(list))
        })
        .collect())
}
