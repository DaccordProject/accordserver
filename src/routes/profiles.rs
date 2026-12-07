//! Profile extras — pronouns and a two-colour profile theme — and the private
//! notes a user keeps about others.

use std::collections::HashSet;

use axum::extract::{Path, State};
use axum::Json;
use serde_json::Value;

use crate::db;
use crate::db::profiles::ProfileExtras;
use crate::error::AppError;
use crate::gateway::events::GatewayBroadcast;
use crate::middleware::auth::AuthUser;
use crate::state::AppState;

/// Longest allowed pronouns and private note (in Unicode scalar values).
const MAX_PRONOUNS: usize = 40;
const MAX_NOTE: usize = 256;

fn profile_json(user_id: &str, extras: &ProfileExtras, note: Option<String>) -> Value {
    let mut json = serde_json::json!({
        "user_id": user_id,
        "pronouns": extras.pronouns,
        "theme_primary": extras.theme_primary,
        "theme_accent": extras.theme_accent,
    });
    if let Some(note) = note {
        json["note"] = Value::String(note);
    }
    json
}

/// Parse a 24-bit RGB colour from either an integer `0..=0xFF_FFFF` or an
/// exact `#RRGGBB` / `0xRRGGBB` hex string; `null` clears to `None`.
fn parse_colour(key: &str, value: &Value) -> Result<Option<i64>, String> {
    match value {
        Value::Null => Ok(None),
        Value::Number(num) => match num.as_i64() {
            Some(color) if (0..=0xFF_FFFF).contains(&color) => Ok(Some(color)),
            _ => Err(format!("{key} must be a colour (0xRRGGBB)")),
        },
        Value::String(text) => {
            let trimmed = text.trim();
            let hex = trimmed
                .strip_prefix('#')
                .or_else(|| trimmed.strip_prefix("0x"))
                .or_else(|| trimmed.strip_prefix("0X"));
            match hex {
                Some(h) if h.len() == 6 && h.bytes().all(|b| b.is_ascii_hexdigit()) => {
                    let parsed = i64::from_str_radix(h, 16)
                        .map_err(|_| format!("{key} must be a colour (0xRRGGBB)"))?;
                    Ok(Some(parsed))
                }
                _ => Err(format!("{key} must be a colour (0xRRGGBB)")),
            }
        }
        _ => Err(format!("{key} must be a colour (0xRRGGBB)")),
    }
}

/// Applies the profile fields present in `body` to `extras`: `pronouns`
/// (text, `""`/null clears) and `theme_primary` / `theme_accent` (24-bit
/// integer or `#RRGGBB`/`0xRRGGBB` hex, null clears). Unknown fields are ignored.
pub fn apply_profile(extras: &mut ProfileExtras, body: &Value) -> Result<(), String> {
    let body = body.as_object().ok_or("expected an object")?;
    if let Some(value) = body.get("pronouns") {
        extras.pronouns = match value {
            Value::Null => None,
            Value::String(text) => {
                let text = text.trim();
                if text.chars().any(char::is_control) {
                    return Err("pronouns cannot contain control characters".into());
                }
                if text.chars().count() > MAX_PRONOUNS {
                    return Err(format!("pronouns have at most {MAX_PRONOUNS} characters"));
                }
                (!text.is_empty()).then(|| text.to_string())
            }
            _ => return Err("pronouns must be text".into()),
        };
    }
    for (key, slot) in [
        ("theme_primary", &mut extras.theme_primary),
        ("theme_accent", &mut extras.theme_accent),
    ] {
        if let Some(value) = body.get(key) {
            *slot = parse_colour(key, value)?;
        }
    }
    Ok(())
}

/// GET /users/{user_id}/profile — public pronouns/theme plus the caller's own
/// private note about them (never exposed to guests or other users).
pub async fn get_profile(
    state: State<AppState>,
    Path(user_id): Path<String>,
    auth: AuthUser,
) -> Result<Json<Value>, AppError> {
    let user_id = if user_id == "@me" {
        if auth.is_guest {
            return Err(AppError::Forbidden("guests do not have profiles".into()));
        }
        auth.user_id.clone()
    } else {
        user_id
    };
    db::users::get_user(&state.db, &user_id).await?;
    let extras = db::profiles::get(&state.db, &user_id).await?;
    let note = if auth.is_guest || user_id == auth.user_id {
        None
    } else {
        db::profiles::note(&state.db, &auth.user_id, &user_id).await?
    };
    Ok(Json(
        serde_json::json!({ "data": profile_json(&user_id, &extras, note) }),
    ))
}

/// GET /users/@me/profile
pub async fn get_my_profile(
    state: State<AppState>,
    auth: AuthUser,
) -> Result<Json<Value>, AppError> {
    if auth.is_guest {
        return Err(AppError::Forbidden("guests do not have profiles".into()));
    }
    let extras = db::profiles::get(&state.db, &auth.user_id).await?;
    Ok(Json(
        serde_json::json!({ "data": profile_json(&auth.user_id, &extras, None) }),
    ))
}

/// PATCH /users/@me/profile
pub async fn update_profile(
    state: State<AppState>,
    auth: AuthUser,
    Json(body): Json<Value>,
) -> Result<Json<Value>, AppError> {
    if auth.is_guest {
        return Err(AppError::Forbidden("guests cannot update profiles".into()));
    }
    let mut extras = db::profiles::get(&state.db, &auth.user_id).await?;
    apply_profile(&mut extras, &body).map_err(AppError::BadRequest)?;
    db::profiles::set(&state.db, &auth.user_id, &extras).await?;
    let json = profile_json(&auth.user_id, &extras, None);
    broadcast_profile_update(&state, &auth.user_id, &json).await;
    Ok(Json(serde_json::json!({ "data": json })))
}

async fn broadcast_profile_update(state: &AppState, user_id: &str, data: &Value) {
    let event = || {
        serde_json::json!({
            "op": 0,
            "type": "user.profile_update",
            "data": data,
        })
    };

    let space_ids = db::users::get_user_spaces(&state.db, user_id)
        .await
        .unwrap_or_default();

    let mut targets: HashSet<String> = HashSet::new();
    targets.insert(user_id.to_string());
    if let Ok(friends) = db::relationships::get_friend_ids(&state.db, user_id).await {
        targets.extend(friends);
    }
    if let Ok(dm_channels) = db::users::get_user_dm_channels(&state.db, user_id).await {
        for channel in &dm_channels {
            if let Ok(ids) = db::dm_participants::list_participant_ids(&state.db, &channel.id).await
            {
                targets.extend(ids);
            }
        }
    }

    let Some(tx) = state.gateway_tx.read().await.clone() else {
        return;
    };
    for space_id in space_ids {
        let _ = tx.send(GatewayBroadcast {
            space_id: Some(space_id),
            target_user_ids: None,
            event: event(),
            intent: "users".to_string(),
            required_permission: None,
        });
    }
    let _ = tx.send(GatewayBroadcast {
        space_id: None,
        target_user_ids: Some(targets.into_iter().collect()),
        event: event(),
        intent: "users".to_string(),
        required_permission: None,
    });
}

/// GET /users/@me/notes — every private note authored by the caller.
pub async fn list_notes(state: State<AppState>, auth: AuthUser) -> Result<Json<Value>, AppError> {
    if auth.is_guest {
        return Err(AppError::Forbidden(
            "guests cannot access private notes".into(),
        ));
    }
    let notes: serde_json::Map<String, Value> = db::profiles::notes_of(&state.db, &auth.user_id)
        .await?
        .into_iter()
        .map(|(target, note)| (target, Value::String(note)))
        .collect();
    Ok(Json(serde_json::json!({ "data": notes })))
}

/// PUT /users/@me/notes/{user_id} `{note}` — only the caller ever sees it;
/// an empty string or `null` removes it.
pub async fn set_note(
    state: State<AppState>,
    Path(target_id): Path<String>,
    auth: AuthUser,
    Json(body): Json<Value>,
) -> Result<Json<Value>, AppError> {
    if auth.is_guest {
        return Err(AppError::Forbidden(
            "guests cannot manage private notes".into(),
        ));
    }
    if target_id == auth.user_id || target_id == "@me" {
        return Err(AppError::BadRequest(
            "you can't keep a note about yourself".into(),
        ));
    }
    db::users::get_user(&state.db, &target_id).await?;
    let obj = body
        .as_object()
        .ok_or_else(|| AppError::BadRequest("expected an object".into()))?;
    let note = match obj.get("note") {
        Some(Value::Null) => String::new(),
        Some(Value::String(text)) => text.trim().to_string(),
        Some(_) => return Err(AppError::BadRequest("note must be text".into())),
        None => return Err(AppError::BadRequest("note is required".into())),
    };
    if note.contains('\0') {
        return Err(AppError::BadRequest(
            "note contains invalid characters".into(),
        ));
    }
    if note.chars().count() > MAX_NOTE {
        return Err(AppError::BadRequest(format!(
            "a note has at most {MAX_NOTE} characters"
        )));
    }
    db::profiles::set_note(
        &state.db,
        &auth.user_id,
        &target_id,
        &note,
        state.db_is_postgres,
    )
    .await?;
    if let Some(ref tx) = *state.gateway_tx.read().await {
        let _ = tx.send(GatewayBroadcast {
            space_id: None,
            target_user_ids: Some(vec![auth.user_id.clone()]),
            event: serde_json::json!({
                "op": 0,
                "type": "user.note_update",
                "data": { "user_id": target_id, "note": note },
            }),
            intent: "users".to_string(),
            required_permission: None,
        });
    }
    Ok(Json(
        serde_json::json!({ "data": { "user_id": target_id, "note": note } }),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn profile_fields_are_checked_and_cleared() {
        let mut extras = ProfileExtras::default();
        apply_profile(
            &mut extras,
            &json!({
                "pronouns": " she/her ",
                "theme_primary": 0x5865F2,
                "theme_accent": 16_777_215,
                "unknown_future_field": true
            }),
        )
        .unwrap();
        assert_eq!(extras.pronouns.as_deref(), Some("she/her"));
        assert_eq!(extras.theme_primary, Some(0x5865F2));
        assert_eq!(extras.theme_accent, Some(0xFF_FFFF));

        // Hex colour formats are also accepted and normalised to integer.
        apply_profile(
            &mut extras,
            &json!({"theme_primary": "#1a2b3c", "theme_accent": "0xABCDEF"}),
        )
        .unwrap();
        assert_eq!(extras.theme_primary, Some(0x1A_2B3C));
        assert_eq!(extras.theme_accent, Some(0xAB_CDEF));

        // Absent fields stay; null or empty clears.
        apply_profile(&mut extras, &json!({"pronouns": "", "theme_accent": null})).unwrap();
        assert_eq!(extras.pronouns, None);
        assert_eq!(extras.theme_primary, Some(0x1A_2B3C));
        assert_eq!(extras.theme_accent, None);

        // Validation failures.
        assert!(apply_profile(&mut extras, &json!({"theme_primary": -1})).is_err());
        assert!(apply_profile(&mut extras, &json!({"theme_primary": 0x100_0000})).is_err());
        assert!(apply_profile(&mut extras, &json!({"theme_primary": 1.5})).is_err());
        assert!(apply_profile(&mut extras, &json!({"theme_primary": "#123"})).is_err());
        assert!(apply_profile(&mut extras, &json!({"theme_primary": "#GGGGGG"})).is_err());
        assert!(apply_profile(&mut extras, &json!({"theme_primary": "red"})).is_err());
        assert!(apply_profile(&mut extras, &json!({"theme_primary": true})).is_err());
        assert!(apply_profile(&mut extras, &json!({"pronouns": "x".repeat(41)})).is_err());
        assert!(apply_profile(&mut extras, &json!({"pronouns": "bad\nline"})).is_err());
        assert!(apply_profile(&mut extras, &json!({"pronouns": 3})).is_err());
        assert!(apply_profile(&mut extras, &json!("not-an-object")).is_err());
    }
}
