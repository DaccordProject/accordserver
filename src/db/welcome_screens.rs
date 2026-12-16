use sqlx::{AnyPool, Row};

use crate::error::AppError;
use crate::models::welcome_screen::WelcomeScreen;

pub async fn get_welcome_screen(pool: &AnyPool, space_id: &str) -> Result<WelcomeScreen, AppError> {
    let row = sqlx::query(&super::q(
        "SELECT enabled, description, channels FROM space_welcome_screens WHERE space_id = ?",
    ))
    .bind(space_id)
    .fetch_optional(pool)
    .await?;

    Ok(match row {
        Some(row) => {
            let channels: String = row.get("channels");
            WelcomeScreen {
                enabled: super::get_bool(&row, "enabled"),
                description: row.get("description"),
                channels: serde_json::from_str(&channels).unwrap_or_default(),
            }
        }
        None => WelcomeScreen::default(),
    })
}

pub async fn upsert_welcome_screen(
    pool: &AnyPool,
    space_id: &str,
    screen: &WelcomeScreen,
) -> Result<(), AppError> {
    let channels_json = serde_json::to_string(&screen.channels)
        .map_err(|e| AppError::Internal(format!("failed to serialize welcome channels: {e}")))?;

    sqlx::query(&super::q(
        "INSERT INTO space_welcome_screens (space_id, enabled, description, channels) VALUES (?, ?, ?, ?) \
         ON CONFLICT (space_id) DO UPDATE SET enabled = excluded.enabled, \
         description = excluded.description, channels = excluded.channels",
    ))
    .bind(space_id)
    .bind(screen.enabled)
    .bind(&screen.description)
    .bind(&channels_json)
    .execute(pool)
    .await?;

    Ok(())
}
