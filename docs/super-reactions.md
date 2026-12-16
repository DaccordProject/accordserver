# Super reactions

A showier reaction, free for everyone here. Stored in `super_reactions`
(migration 042, Postgres 027) apart from plain reactions, so clients that
don't know them see unchanged reaction counts. Up to 20 distinct super
reaction emojis are allowed per message.

| Route | |
| --- | --- |
| `PUT /channels/{channel_id}/messages/{message_id}/super-reactions/{emoji}` | Add yours (needs `add_reactions`; refused while timed out) |
| `DELETE /channels/{channel_id}/messages/{message_id}/super-reactions/{emoji}` | Remove yours (needs channel membership) |
| `GET /channels/{channel_id}/messages/{message_id}/super-reactions/{emoji}` | List users who super-reacted with `{emoji}` (needs channel membership) |
| `DELETE /channels/{channel_id}/messages/{message_id}/super-reactions/{emoji}/{user_id}` | Remove a user's super reaction (needs `manage_messages`) |
| `DELETE /channels/{channel_id}/messages/{message_id}/super-reactions` | Clear all super reactions on a message (needs `manage_messages`) |

Messages carry `super_reactions: [{ "emoji", "count", "me" }]` (first added
first; absent when none). Changes are announced as `super_reaction.add`,
`super_reaction.remove`, and `super_reaction.clear` under the
`message_reactions` intent. Super reactions stay local: they are refused on
spaces or DMs homed on another server, and guest tokens are rejected.
