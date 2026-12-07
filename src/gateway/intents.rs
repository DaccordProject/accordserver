/// All valid intent strings.
pub const ALL_INTENTS: &[&str] = &[
    "spaces",
    "moderation",
    "emojis",
    "soundboard",
    "voice_states",
    "messages",
    "message_reactions",
    "message_typing",
    "direct_messages",
    "dm_reactions",
    "dm_typing",
    "scheduled_events",
    "experiences",
    "relationships",
    // Privileged
    "members",
    "presences",
    "message_content",
];

pub const PRIVILEGED_INTENTS: &[&str] = &["members", "presences", "message_content"];

/// Map an event type to its required intent.
pub fn intent_for_event(event_type: &str) -> Option<&'static str> {
    match event_type {
        "message.create" | "message.update" | "message.delete" | "message.delete_bulk" => {
            Some("messages")
        }
        "member.join" | "member.leave" | "member.update" | "member.chunk" => Some("members"),
        "space.create" | "space.update" | "space.delete" | "welcome_screen.update" => {
            Some("spaces")
        }
        "channel.create"
        | "channel.update"
        | "channel.delete"
        | "channel.reorder"
        | "channel.pins_update" => Some("spaces"),
        "role.create" | "role.update" | "role.delete" => Some("spaces"),
        "reaction.add"
        | "reaction.remove"
        | "reaction.clear"
        | "reaction.clear_emoji"
        | "super_reaction.add"
        | "super_reaction.remove"
        | "super_reaction.clear" => Some("message_reactions"),
        "typing.start" => Some("message_typing"),
        "presence.update" => Some("presences"),
        "voice.state_update" | "voice.server_update" | "voice.signal" => Some("voice_states"),
        "call.ring" | "call.accept" | "call.decline" | "call.cancel" | "call.end" => {
            Some("voice_states")
        }
        "ban.create" | "ban.delete" | "audit_log.create" | "automod.upload_update" => {
            Some("moderation")
        }
        "automod.upload_status" => Some("messages"),
        "invite.create" | "invite.delete" => Some("spaces"),
        "webhooks.update" => Some("spaces"),
        "emoji.create" | "emoji.update" | "emoji.delete" | "sticker.create" | "sticker.update"
        | "sticker.delete" => Some("emojis"),
        "soundboard.create" | "soundboard.update" | "soundboard.delete" | "soundboard.play" => {
            Some("soundboard")
        }
        "relationship.add" | "relationship.update" | "relationship.remove" => Some("relationships"),
        "experience.session" => Some("experiences"),
        "scheduled_event.create"
        | "scheduled_event.update"
        | "scheduled_event.delete"
        | "scheduled_event.user_add"
        | "scheduled_event.user_remove" => Some("scheduled_events"),
        "encryption.device_pending" | "encryption.devices_update" => Some("direct_messages"),
        // Profile changes are already fanned out only to shared spaces, DM
        // peers and friends, and every client renders usernames and avatars
        // regardless of which intents it asked for. Private notes are strictly
        // scoped to the authoring user's own sessions.
        "user.update" | "user.profile_update" | "user.note_update" => None, // always delivered
        "interaction.create" | "interaction.success" | "application_commands.update" => None,
        _ => None,
    }
}

/// Check if a set of intents includes the required intent for an event.
pub fn has_intent(intents: &[String], event_type: &str) -> bool {
    match intent_for_event(event_type) {
        Some(required) => intents.iter().any(|i| i == required),
        None => true, // No intent required = always delivered
    }
}
