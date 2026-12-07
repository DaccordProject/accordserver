use std::collections::HashSet;

use serde::{Deserialize, Serialize};

pub const MAX_CHANNELS: usize = 5;
pub const MAX_DESCRIPTION_CHARS: usize = 140;
pub const MAX_CHANNEL_DESCRIPTION_CHARS: usize = 50;
pub const MAX_EMOJI_CHARS: usize = 32;
pub const MAX_CHANNEL_ID_LEN: usize = 255;

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct WelcomeChannel {
    pub channel_id: String,
    pub description: String,
    #[serde(default)]
    pub emoji: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct WelcomeScreen {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default)]
    pub channels: Vec<WelcomeChannel>,
}

/// Trims and validates a welcome screen configuration (channel existence and
/// space ownership are validated by the caller against the database).
pub fn checked(mut screen: WelcomeScreen) -> Result<WelcomeScreen, String> {
    if screen
        .description
        .as_deref()
        .is_some_and(|d| d.contains('\0'))
    {
        return Err("description contains invalid characters".into());
    }
    screen.description = screen
        .description
        .map(|d| d.trim().to_string())
        .filter(|d| !d.is_empty());
    if screen
        .description
        .as_ref()
        .is_some_and(|d| d.chars().count() > MAX_DESCRIPTION_CHARS)
    {
        return Err(format!(
            "the description has at most {MAX_DESCRIPTION_CHARS} characters"
        ));
    }
    if screen.channels.len() > MAX_CHANNELS {
        return Err(format!("at most {MAX_CHANNELS} recommended channels"));
    }
    let mut seen = HashSet::new();
    for channel in &mut screen.channels {
        channel.channel_id = channel.channel_id.trim().to_string();
        if channel.channel_id.is_empty() || channel.channel_id.len() > MAX_CHANNEL_ID_LEN {
            return Err("each recommended channel must have a valid channel_id".into());
        }
        if !seen.insert(channel.channel_id.clone()) {
            return Err("a channel is recommended twice".into());
        }
        if channel.description.contains('\0') {
            return Err("channel description contains invalid characters".into());
        }
        channel.description = channel.description.trim().to_string();
        let desc_len = channel.description.chars().count();
        if !(1..=MAX_CHANNEL_DESCRIPTION_CHARS).contains(&desc_len) {
            return Err(format!(
                "each recommended channel needs a line of 1-{MAX_CHANNEL_DESCRIPTION_CHARS} characters"
            ));
        }
        if channel.emoji.as_deref().is_some_and(|e| e.contains('\0')) {
            return Err("emoji contains invalid characters".into());
        }
        channel.emoji = channel
            .emoji
            .take()
            .map(|e| e.trim().to_string())
            .filter(|e| !e.is_empty());
        if channel
            .emoji
            .as_ref()
            .is_some_and(|e| e.chars().count() > MAX_EMOJI_CHARS)
        {
            return Err(format!("an emoji has at most {MAX_EMOJI_CHARS} characters"));
        }
    }
    Ok(screen)
}
