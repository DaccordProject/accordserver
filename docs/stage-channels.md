# Stage channels

A stage is a voice channel (`"type": "stage"`) with an audience. It builds on
[voice moderation](voice-moderation.md): being in the audience is enforced in
LiveKit exactly like a missing `speak` right (no microphone, camera, or screen).

- Everyone joins in the audience: `suppress: true`, `canPublish: false`. Leaving
  or rejoining starts in the audience again, including moves across channels.
- Stage moderators are members with `mute_members` on the channel. Acting on
  another member also enforces role hierarchy (instance administrators bypass).
- The channel `topic` is the stage topic.

## Endpoint

`PATCH /api/v1/spaces/{space_id}/voice-states/{user_id}` (`@me` for yourself), body:

| Field | Meaning |
| --- | --- |
| `request_to_speak` | `true` raises your hand (needs `speak`, not timed out), `false` lowers it. Yourself only. |
| `suppress` | `false` brings the member up to speak (LiveKit grants publish), `true` sends them back to the audience (LiveKit revokes publish and clears camera/screen flags). Moderators only, except that anyone may send themselves back. |

Returns `{ "data": <voice state> }`. A raised hand shows as
`request_to_speak_timestamp` (RFC 3339 UTC) on the voice state and is announced
with `voice.state_update`; the field is omitted when unset so clients that do
not know stages see the same payload as before. Promoting a member or returning
them to the audience clears the hand.

Errors: `400 channel_not_stage`, `403` without the right (or guest/non-member/hierarchy/timeout),
`404` when the user is not in voice in that space (or is in a channel the caller
cannot view).
