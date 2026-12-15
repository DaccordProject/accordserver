# Profile extras and notes

| Request | Description |
|---|---|
| `GET /users/@me/profile` | Your pronouns and profile theme colours |
| `PATCH /users/@me/profile` `{pronouns?, theme_primary?, theme_accent?}` | Pronouns up to 40 characters (`""`/`null` clears); colours as 24-bit integer `0..=0xFFFFFF` or `#RRGGBB`/`0xRRGGBB` hex (`null` clears) |
| `GET /users/{user_id}/profile` | Someone's pronouns and theme, plus `note`: what *you* noted about them (omitted if none, self, or guest) |
| `GET /users/@me/notes` | `{user_id: note}` for everyone you noted |
| `PUT /users/@me/notes/{user_id}` `{note}` | Up to 256 characters; `""` or `null` removes it; only you ever see it |

`user.profile_update` goes to the spaces you're in, friends, DM peers, and your own sessions;
`user.note_update` goes only to your own sessions. Guest tokens cannot access `@me/profile` or any notes endpoint.
Tables `user_profiles`, `user_notes` (SQLite migration 042, Postgres migration 027).
