use std::fmt;
use std::net::IpAddr;

use serde::{Deserialize, Serialize};

use super::embed::Embed;

/// A webhook as stored.
#[derive(Clone, Serialize)]
pub struct Webhook {
    pub id: String,
    pub space_id: String,
    pub channel_id: String,
    /// The bot user its messages are posted as.
    pub user_id: String,
    pub creator_id: Option<String>,
    pub name: String,
    pub avatar: Option<String>,
    #[serde(skip_serializing)]
    pub token: String,
    pub created_at: String,
}

impl fmt::Debug for Webhook {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Webhook")
            .field("id", &self.id)
            .field("space_id", &self.space_id)
            .field("channel_id", &self.channel_id)
            .field("user_id", &self.user_id)
            .field("creator_id", &self.creator_id)
            .field("name", &self.name)
            .field("avatar", &self.avatar)
            .field("token", &"[REDACTED]")
            .field("created_at", &self.created_at)
            .finish()
    }
}

#[derive(Debug, Deserialize)]
pub struct CreateWebhook {
    pub name: String,
    /// Avatar as a `data:` URI.
    pub avatar: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct UpdateWebhook {
    pub name: Option<String>,
    /// Avatar as a `data:` URI, or `""` to remove it.
    pub avatar: Option<String>,
    /// Move the webhook to another channel of the same space.
    pub channel_id: Option<String>,
}

/// Longest webhook (or per-message) name, as elsewhere for display names.
pub const MAX_WEBHOOK_NAME: usize = 80;

/// Longest accepted `avatar_url` string.
pub const MAX_AVATAR_URL_LEN: usize = 2048;

/// Trims and checks a webhook name.
pub fn validate_name(name: &str) -> Result<String, String> {
    let name = name.trim();
    if name.is_empty() {
        return Err("webhook name must not be empty".into());
    }
    if name.chars().count() > MAX_WEBHOOK_NAME {
        return Err(format!(
            "webhook name must be at most {MAX_WEBHOOK_NAME} characters"
        ));
    }
    Ok(name.to_string())
}

/// Validates an optional `avatar_url` on webhook execution payloads.
///
/// Remote avatars are not fetched or rendered by the server, and this guard
/// additionally blocks non-http(s) schemes, embedded credentials, localhost,
/// and private/loopback/link-local IP literals at the API boundary.
pub fn validate_avatar_url(raw: &str) -> Result<(), String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(());
    }
    if trimmed.len() > MAX_AVATAR_URL_LEN {
        return Err(format!(
            "avatar_url must be at most {MAX_AVATAR_URL_LEN} bytes"
        ));
    }
    let parsed = reqwest::Url::parse(trimmed).map_err(|_| "invalid avatar_url".to_string())?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return Err("avatar_url must use http or https".into());
    }
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err("avatar_url must not contain credentials".into());
    }
    let host = parsed
        .host_str()
        .ok_or_else(|| "avatar_url must include a host".to_string())?;
    let bare = host.trim_matches(['[', ']']);
    let normalized = bare.trim_end_matches('.');
    if normalized.is_empty()
        || normalized.eq_ignore_ascii_case("localhost")
        || normalized.to_ascii_lowercase().ends_with(".localhost")
    {
        return Err("avatar_url host is not allowed".into());
    }
    if let Ok(ip) = bare.parse::<IpAddr>() {
        if crate::federation::peers::is_private(&ip) {
            return Err("avatar_url must not target a private address".into());
        }
    }
    Ok(())
}

/// `allowed_mentions` of an execute call. Only `parse` is honoured.
#[derive(Debug, Default, Deserialize)]
pub struct AllowedMentions {
    #[serde(default)]
    pub parse: Option<Vec<String>>,
}

/// The body of `POST /webhooks/{id}/{token}`, in the format chat services'
/// webhook integrations already speak.
#[derive(Debug, Default, Deserialize)]
pub struct ExecuteWebhook {
    #[serde(default)]
    pub content: Option<String>,
    /// Display name for this message only.
    #[serde(default)]
    pub username: Option<String>,
    /// Accepted for compatibility (validated against SSRF/non-http(s) URLs);
    /// remote avatars are not fetched or displayed.
    #[serde(default)]
    pub avatar_url: Option<String>,
    #[serde(default)]
    pub tts: Option<bool>,
    /// Kept loose: integrations send embed shapes the strict model rejects
    /// (an empty footer, say); see [`lenient_embeds`].
    #[serde(default)]
    pub embeds: Option<Vec<serde_json::Value>>,
    #[serde(default)]
    pub allowed_mentions: Option<AllowedMentions>,
}

impl ExecuteWebhook {
    /// Whether `@everyone`/`@here` in the content may notify. Off unless the
    /// call asks for it, so a leaked URL cannot ping the whole space.
    pub fn may_mention_everyone(&self) -> bool {
        self.allowed_mentions
            .as_ref()
            .and_then(|a| a.parse.as_ref())
            .is_some_and(|parse| parse.iter().any(|p| p == "everyone"))
    }

    /// Whether `@username` mentions in the content may notify. Enabled by
    /// default unless `allowed_mentions.parse` is explicitly provided without
    /// `"users"`.
    pub fn may_mention_users(&self) -> bool {
        match self
            .allowed_mentions
            .as_ref()
            .and_then(|a| a.parse.as_ref())
        {
            Some(parse) => parse.iter().any(|p| p == "users"),
            None => true,
        }
    }
}

/// The body of `PATCH /webhooks/{id}/{token}/messages/{message_id}`.
#[derive(Debug, Default, Deserialize)]
pub struct EditWebhookMessage {
    #[serde(default)]
    pub content: Option<String>,
    #[serde(default)]
    pub embeds: Option<Vec<serde_json::Value>>,
}

/// Turns loosely shaped embeds into the strict model: a part that does not
/// fit (a footer without text, an image without a URL) is dropped rather than
/// failing the whole message; an embed left with nothing to show is dropped.
pub fn lenient_embeds(raw: &[serde_json::Value]) -> Vec<Embed> {
    raw.iter()
        .filter_map(|value| {
            let mut object = value.as_object()?.clone();
            for part in ["footer", "image", "thumbnail", "author"] {
                let fits = match object.get(part) {
                    None | Some(serde_json::Value::Null) => true,
                    Some(v) => match part {
                        "footer" => {
                            serde_json::from_value::<super::embed::EmbedFooter>(v.clone()).is_ok()
                        }
                        "image" => {
                            serde_json::from_value::<super::embed::EmbedImage>(v.clone()).is_ok()
                        }
                        "thumbnail" => {
                            serde_json::from_value::<super::embed::EmbedThumbnail>(v.clone())
                                .is_ok()
                        }
                        _ => serde_json::from_value::<super::embed::EmbedAuthor>(v.clone()).is_ok(),
                    },
                };
                if !fits {
                    object.remove(part);
                }
            }
            if let Some(serde_json::Value::Array(fields)) = object.get("fields") {
                let kept: Vec<serde_json::Value> = fields
                    .iter()
                    .filter(|f| {
                        serde_json::from_value::<super::embed::EmbedField>((*f).clone()).is_ok()
                    })
                    .cloned()
                    .collect();
                object.insert("fields".into(), serde_json::Value::Array(kept));
            }
            let embed: Embed = serde_json::from_value(serde_json::Value::Object(object)).ok()?;
            let shows_something = embed.title.is_some()
                || embed.description.is_some()
                || embed.author.is_some()
                || embed.image.is_some()
                || embed.thumbnail.is_some()
                || embed.footer.is_some()
                || embed.fields.as_ref().is_some_and(|f| !f.is_empty());
            shows_something.then_some(embed)
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn names_are_trimmed_and_bounded() {
        assert_eq!(validate_name("  Sonarr ").unwrap(), "Sonarr");
        assert!(validate_name("   ").is_err());
        assert!(validate_name(&"x".repeat(81)).is_err());
    }

    #[test]
    fn avatar_url_blocks_private_and_non_http_schemes() {
        assert!(validate_avatar_url("").is_ok());
        assert!(validate_avatar_url("   ").is_ok());
        assert!(validate_avatar_url("https://example.test/avatar.png").is_ok());
        assert!(validate_avatar_url("http://93.184.216.34/icon.png").is_ok());

        for bad in [
            "javascript:alert(1)",
            "file:///etc/passwd",
            "ftp://example.test/a.png",
            "data:image/png;base64,AAAA",
            "http://localhost/a.png",
            "https://sub.localhost./a.png",
            "http://127.0.0.1/a.png",
            "http://169.254.169.254/latest/meta-data/",
            "http://10.0.0.1/a.png",
            "http://192.168.1.5/a.png",
            "http://[::1]/a.png",
            "http://[::ffff:127.0.0.1]/a.png",
            "http://0x7f000001/a.png",
            "https://user:pass@example.test/a.png",
            "not a url",
        ] {
            assert!(
                validate_avatar_url(bad).is_err(),
                "expected avatar_url to be rejected: {bad}"
            );
        }

        let too_long = format!("https://example.test/{}", "a".repeat(MAX_AVATAR_URL_LEN));
        assert!(validate_avatar_url(&too_long).is_err());
    }

    #[test]
    fn everyone_pings_need_an_explicit_opt_in() {
        let quiet: ExecuteWebhook =
            serde_json::from_value(json!({"content": "@everyone"})).unwrap();
        assert!(!quiet.may_mention_everyone());
        assert!(quiet.may_mention_users());

        let muted: ExecuteWebhook = serde_json::from_value(json!({
            "content": "@everyone @alice",
            "allowed_mentions": {"parse": []}
        }))
        .unwrap();
        assert!(!muted.may_mention_everyone());
        assert!(!muted.may_mention_users());

        let loud: ExecuteWebhook = serde_json::from_value(json!({
            "content": "@everyone",
            "allowed_mentions": {"parse": ["users", "everyone"]}
        }))
        .unwrap();
        assert!(loud.may_mention_everyone());
        assert!(loud.may_mention_users());
    }

    #[test]
    fn broken_embed_parts_are_dropped_not_fatal() {
        let embeds = lenient_embeds(&[
            json!({
                "title": "Episode grabbed",
                "color": 3066993,
                "footer": {},
                "image": {"width": 3},
                "fields": [{"name": "Quality", "value": "1080p"}, {"name": "broken"}],
                "provider": {"name": "ignored"}
            }),
            json!({"footer": {}}),
            json!("not an object"),
        ]);
        assert_eq!(embeds.len(), 1);
        let embed = &embeds[0];
        assert_eq!(embed.title.as_deref(), Some("Episode grabbed"));
        assert!(embed.footer.is_none() && embed.image.is_none());
        assert_eq!(embed.fields.as_ref().unwrap().len(), 1);
    }

    #[test]
    fn webhook_debug_redacts_token() {
        let hook = Webhook {
            id: "1".into(),
            space_id: "2".into(),
            channel_id: "3".into(),
            user_id: "4".into(),
            creator_id: None,
            name: "Hook".into(),
            avatar: None,
            token: "super-secret-token-value".into(),
            created_at: "2026-01-01 00:00:00".into(),
        };
        let rendered = format!("{hook:?}");
        assert!(!rendered.contains("super-secret-token-value"));
        assert!(rendered.contains("[REDACTED]"));
    }
}
