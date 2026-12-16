# Stickers

Images bigger than emoji, sent one per message.

| Request | |
|---|---|
| `GET /spaces/{space_id}/stickers` | members (and space-scoped guests) |
| `GET /spaces/{space_id}/stickers/{sticker_id}` | members (and space-scoped guests) |
| `POST /spaces/{space_id}/stickers` `{name, description?, tags?, image}` | `manage_emojis`; magic-byte validated PNG, GIF or WebP `data:` URI up to `ServerSettings.max_emoji_size`; at most 60 per space |
| `PATCH /spaces/{space_id}/stickers/{sticker_id}` `{name?, description?, tags?}` | `manage_emojis` |
| `DELETE /spaces/{space_id}/stickers/{sticker_id}` | `manage_emojis` |
| `POST /channels/{channel_id}/stickers/{sticker_id}` `{reply_to?}` | sends it (space channels); a sticker of another space needs access there and `use_external_stickers` or `use_external_emojis` in the channel |

Names are 2–30 characters, descriptions up to 100, `tags` (an emoji) up to 50 (no control characters).
Images are stored with the space's emoji under
`/cdn/emojis/{space_id}/sticker-<id>.<ext>` and deleted cleanly within that directory on removal.
Messages carry `stickers: [{id, name, image, format}]` (a deleted sticker falls back to `"Deleted sticker"`).
Gateway: `sticker.create`, `sticker.update`, `sticker.delete` (intent `emojis`).
Audit log actions: `sticker_create`, `sticker_update`, `sticker_delete`.
Tables `stickers`, `message_stickers` (migration 042, Postgres 027).
