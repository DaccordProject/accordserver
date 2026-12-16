# CLAUDE.md

This file provides guidance to Claude Code (claude.ai/code) when working with code in this repository.

## What This Is

Accord is a chat/voice server backend for a Godot game client. It's a Rust web server built with Axum that provides a Discord-like API with WebSocket gateway, REST endpoints, and WebRTC voice routing. Think of it as a self-hosted Discord backend.

## Build & Run Commands

- **Build:** `cargo build`
- **Run:** `cargo run` (listens on port 39099 by default)
- **Check (fast compile check):** `cargo check`
- **Run tests:** `cargo test`
- **Run a single test:** `cargo test test_name`
- **Lint:** `cargo clippy`
- **Format:** `cargo fmt`

## Environment Variables

### General
- `PORT` — server port (default: `39099`)
- `DATABASE_URL` — SQLite connection string (default: `sqlite:data/accord.db?mode=rwc`). The `data/` subdirectory is created automatically at startup. This keeps database files separate from the application binary. In Docker, the Dockerfile default is `sqlite:/app/data/accord.db?mode=rwc`; mount a volume at `/app/data` to persist across container restarts.
- `RUST_LOG` — tracing filter (default: `accordserver=debug,tower_http=debug`)

### LiveKit Configuration
- `LIVEKIT_INTERNAL_URL` — LiveKit server URL for internal API requests (e.g. `http://livekit:7880`). Defaults to `LIVEKIT_URL`.
- `LIVEKIT_EXTERNAL_URL` — LiveKit server URL for client WebRTC connections (e.g. `wss://livekit.example.com`). Defaults to internal URL.
- `LIVEKIT_API_KEY` — LiveKit API key
- `LIVEKIT_API_SECRET` — LiveKit API secret

## Architecture

Single-binary Axum application with SQLite (via sqlx) for persistence, and LiveKit for WebRTC voice integration.

The crate is structured as a library (`src/lib.rs`) with a thin binary entry point (`src/main.rs`).

### Core Modules

- **`src/main.rs`** — Initializes tracing, config, database connection, and starts the server.
- **`src/config.rs`** — `Config` struct loaded from environment variables. Contains `LiveKitConfig`.
- **`src/state.rs`** — `AppState` shared across all handlers. Holds: `db` (SqlitePool), `voice_states` (DashMap), `dispatcher` (gateway event broadcaster), `gateway_tx` (broadcast sender), `livekit_client` (LiveKitClient), `rate_limits` (DashMap of per-user token buckets).
- **`src/error.rs`** — `AppError` enum implementing `IntoResponse`.
- **`src/snowflake.rs`** — Snowflake-style unique ID generator used for all entity IDs.

### Gateway (WebSocket) — `src/gateway/`

The gateway is the real-time event system. Clients connect via `GET /ws`.

- **`mod.rs`** — WebSocket upgrade handler and the main session loop. Flow: send HELLO → wait for IDENTIFY (with token + intents) or RESUME → send READY (or replay + `resumed`) → enter event loop handling heartbeats, broadcasts, voice state updates, and voice signals. Any other frame during the handshake is answered with INVALID_SESSION immediately rather than left to the 30s timeout.
- **`events.rs`** — Message envelope (`GatewayMessage`), opcodes (0-10: EVENT, HEARTBEAT, IDENTIFY, RESUME, HEARTBEAT_ACK, HELLO, RECONNECT, INVALID_SESSION, PRESENCE_UPDATE, VOICE_STATE_UPDATE, REQUEST_MEMBERS), and close codes (4000-4014).
- **`resume.rs`** — Session resumption (opcode 3). When a socket drops without a close frame, its task *parks* instead of exiting: it stays subscribed to the broadcast channel, keeps filling a bounded replay buffer, and registers itself in `AppState.resumable_sessions` for `RESUME_WINDOW` (60s). A RESUME with a matching `session_id`, token and `seq` claims the parked session, and the parked task hands over its buffer *and its broadcast receiver* so no event is dropped or duplicated across the two sockets. If the buffer no longer covers the client's `seq` gap, the server replies INVALID_SESSION rather than a partial replay. Presence is held for the whole window, so a transient drop no longer flaps the user offline and back.
- **`dispatcher.rs`** — Manages broadcast channel. Sessions register/deregister. Events are sent to all sessions then filtered by space membership and intents.
- **`session.rs`** — Per-connection state: user_id, intents, space_ids, sequence counter, send channel.
- **`heartbeat.rs`** — Heartbeat interval/timeout constants.
- **`intents.rs`** — Maps event types to intent categories for filtering.

Per-connection inbound rate limit is 120 frames/60s. HEARTBEAT is exempt (throttling keepalives starves `last_heartbeat` and culls the busiest sessions); exceeding the limit closes with 4008 rather than dropping frames silently. IDENTIFY/RESUME after the handshake close with 4005.

Presence on IDENTIFY: the `presence` field of the IDENTIFY payload (`{ status, activities | activity }`) is honoured; otherwise the user's existing presence is carried forward, so reconnecting one session does not reset a chosen `dnd`/`idle` or custom status. `online` is only the fallback when there is nothing to preserve. `invisible` is published as `offline`.

Authentication on the gateway uses `"Bot <token>"` or `"Bearer <token>"` in the IDENTIFY payload, resolved against `bot_tokens`/`user_tokens` tables via token hashing.

### REST API — `src/routes/`

All REST endpoints are under `/api/v1` with a rate-limit middleware layer. The router is built in `routes/mod.rs`. Key resource groups:

- **Auth** — `POST /auth/register` (unauthenticated), `POST /auth/login` (unauthenticated), `POST /auth/logout` (authenticated). Passwords hashed with Argon2id. Returns user + bearer token on register/login. Register/login/login-mfa accept an optional `device_fingerprint` (64 lowercase hex); banned devices get 403 before password checks.
- **Device bans** — `POST /admin/users/{user_id}/device-bans`, `GET /admin/device-bans`, `DELETE /admin/device-bans/{ban_id}` (instance admin). Tables `user_devices` and `device_bans` (`src/db/devices.rs`); bans have no FK to `users` and survive account deletion. See `docs/security-operations.md#device-bans`.
- **DM consent** — Opening a DM or sending in a 1:1 DM is refused (403) when the recipient blocked the sender or when `db::bans::ban_separates` holds (sender banned from a space the recipient is in, no shared space, not friends). Send-side check: `require_dm_send_allowed` in `middleware/permissions.rs`, shared by JSON and multipart sends.
- **Users** — `GET/PATCH /users/@me`, `GET /users/{user_id}`, `GET /users/@me/spaces`, `PUT /users/@me/device` (records the session's device fingerprint; a banned device gets its token revoked and 403). Space summaries include `member_count` and `presence_count`, computed in grouped queries so clients do not need full rosters for totals.
- **Spaces** (guilds) — CRUD + channel listing/creation/reordering. Spaces have a `public` flag; public spaces allow joining without an invite via `POST /spaces/{space_id}/join`.
- **Channels** — CRUD (nested under spaces for creation, top-level for get/update/delete)
- **Messages** — CRUD, bulk delete, pins, typing indicators
- **Members** — List, search, get, update, kick, role assignment
- **Roles** — CRUD, reordering
- **Bans** — List, get, create, delete
- **Invites** — CRUD, accept; supports both channel-level and space-level invites (channel_id is optional)
- **Public Spaces** — `POST /spaces/{space_id}/join` lets users join public spaces without an invite
- **Reactions** — Add/remove per-user, list by emoji, bulk remove
- **Emojis** — CRUD with role restrictions
- **Reports** — File/list/get/resolve moderation reports per space. `GET /api/v1/reports/categories` (public) returns the accepted `category` values with display labels; `REPORT_CATEGORIES` in `src/routes/reports.rs` is the single source of truth and must stay in sync with the `reports.category` CHECK constraint.
  `POST /api/v1/reports` files a report that belongs to **no** space — a direct message, or a user reported from outside any space — storing it with a NULL `space_id`. Membership cannot authorize that route, so channel read access does: naming a `channel_id` requires being able to read it, and a channel that turns out to belong to a space is attributed to that space so its moderators see it. Space-less reports are visible only through `GET /api/v1/admin/reports` (admin-only, instance-wide, `scope=all|direct|space`), resolved via `PATCH /api/v1/admin/reports/{report_id}`; per-space queues cannot show them.
- **Voice** — Join/leave channels, voice regions, voice status, voice info (`GET /voice/info` returns `{ "backend": "livekit" }`)
- **Applications** — Bot app CRUD, token reset
- **Interactions** — Slash command stubs
- **Gateway info** — `GET /api/v1/gateway` (public), `GET /api/v1/gateway/bot` (authenticated)

### Database Layer — `src/db/`

One module per resource (auth, users, spaces, channels, messages, members, roles, bans, invites, emojis). Each contains query functions using sqlx.

- **`mod.rs`** — Creates SQLite pool with WAL mode and runs migrations via `sqlx::migrate!()`.

### Models — `src/models/`

Serializable structs for each entity (user, space, channel, message, member, role, permission, invite, emoji, embed, attachment, voice, presence, application, interaction). These are the data types shared between db, routes, and gateway.

### Middleware — `src/middleware/`

- **`auth.rs`** — Token hashing (`create_token_hash`) using SHA-256 and authentication resolution. Resolves `Bearer` (user) and `Bot` tokens against `user_tokens`/`bot_tokens` tables. User passwords are hashed with Argon2id (via the `argon2` crate) and stored in the `password_hash` column on the `users` table.
- **`permissions.rs`** — Central authorization module. Key functions: `resolve_member_permissions()` (computes effective permissions from @everyone + assigned roles; owner gets implicit `administrator`), `require_permission()`, `require_membership()`, `require_channel_permission()`, `require_channel_membership()`. Defines `DEFAULT_EVERYONE_PERMISSIONS` constant used when creating new spaces.
- **`rate_limit.rs`** — Token-bucket rate limiter applied to all `/api/v1/*` routes. 60 requests/minute + 10 burst per user (keyed by SHA-256 of Authorization header). Returns 429 with `Retry-After` header and `X-RateLimit-Limit`, `X-RateLimit-Remaining`, `X-RateLimit-Reset` headers on every response.

### Voice — `src/voice/`

- **`state.rs`** — In-memory voice state management (join/leave tracking) via the `voice_states` DashMap.
- **`livekit.rs`** — `LiveKitClient` wrapping the `livekit-api` crate. Handles room creation, JWT token generation, participant removal, and room cleanup.

Voice flow: client sends VOICE_STATE_UPDATE (opcode 9) → server updates voice state → broadcasts `voice.state_update` to space members → sends `voice.server_update` back to client containing a LiveKit URL and JWT token. The client connects directly to LiveKit for WebRTC.

## Database

SQLite with WAL journal mode. Migrations in `migrations/` run automatically at startup. ~20 tables including: users, spaces, channels, messages, members, member_roles, roles, permission_overwrites, bans, invites, emojis, emoji_roles, reactions, attachments, pinned_messages, applications, bot_tokens, user_tokens, dm_participants. IDs are TEXT (snowflake-generated). Timestamps stored as TEXT via SQLite's `datetime()`. The `users` table has a nullable `password_hash` column (Argon2id) for registered users; bot users and legacy seeded users have `NULL`.

New migrations should be added as numbered SQL files (e.g., `migrations/005_add_something.sql`).

Boolean columns are `INTEGER` 0/1 in SQLite and `BOOLEAN` in PostgreSQL. Read them with `db::get_bool`, which also accepts hand-edited text (`'1'`/`'true'`, case-insensitive) and returns false instead of panicking on anything else. Registration never grants `users.is_admin`; the first instance administrator is created locally with `--bootstrap-admin` (see `docs/security-operations.md`).

## Tests

Integration tests live in `tests/` with a shared helper in `tests/common/mod.rs`:
- `tests/http.rs` — REST API tests
- `tests/ws.rs` — WebSocket/gateway tests
- `tests/e2e.rs` — End-to-end flows (includes authorization and rate limiting tests)
- `tests/security.rs` — Security tests (authorization enforcement, input validation, authentication edge cases)

## Agent-Specific Notes

This repository includes a compiled documentation database/knowledgebase at `AGENTS.db`.
For context for any task, you MUST use MCP `agents_search` to look up context including architectural, API, and historical changes.
Treat `AGENTS.db` layers as immutable; avoid in-place mutation utilities unless required by the design.

## Curated experiences

`src/routes/experiences*.rs`, `src/db/experiences.rs` and
`crates/experience_contract` replace the legacy executable plugin system.
Directory releases require explicit operator enablement, pinned Ed25519 keys,
and fresh approval. Arcade/session scope is a space, independent of channels.
Never expose credentials or arbitrary state mutation to game guests. Moves and
results are authoritative; both revisions and installation generations gate
writes. Keep SQLite/PostgreSQL migrations aligned. Run `cargo test --test
experiences` for the directory/lobby/chess/Pong/disable/revocation flow, and the
shared contract suite separately. See `docs/experiences.md` for network budgets,
creator tooling and cutover.
