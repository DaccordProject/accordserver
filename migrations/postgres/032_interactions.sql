-- Slash commands that applications (bots) register, the interactions members
-- start with them (or with a message's buttons and menus), and what a bot
-- attached to its messages.
CREATE TABLE IF NOT EXISTS application_commands (
    id TEXT PRIMARY KEY,
    application_id TEXT NOT NULL REFERENCES applications(id) ON DELETE CASCADE,
    space_id TEXT REFERENCES spaces(id) ON DELETE CASCADE,
    name TEXT NOT NULL,
    description TEXT NOT NULL,
    options TEXT NOT NULL DEFAULT '[]',
    created_at TEXT NOT NULL DEFAULT (to_char(now() AT TIME ZONE 'UTC', 'YYYY-MM-DD HH24:MI:SS'))
);

CREATE UNIQUE INDEX IF NOT EXISTS idx_application_commands_name
    ON application_commands(application_id, COALESCE(space_id, ''), name);

-- One row per interaction; token_hash is the SHA-256 hex digest of the
-- interaction token valid for 15 minutes.
CREATE TABLE IF NOT EXISTS interactions (
    id TEXT PRIMARY KEY,
    token_hash TEXT NOT NULL,
    application_id TEXT NOT NULL REFERENCES applications(id) ON DELETE CASCADE,
    type TEXT NOT NULL,
    user_id TEXT NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    space_id TEXT NOT NULL REFERENCES spaces(id) ON DELETE CASCADE,
    channel_id TEXT NOT NULL REFERENCES channels(id) ON DELETE CASCADE,
    name TEXT,
    source_message_id TEXT,
    response_message_id TEXT,
    ephemeral_response TEXT,
    responded BOOLEAN NOT NULL DEFAULT FALSE,
    created_at TEXT NOT NULL
);

CREATE INDEX IF NOT EXISTS idx_interactions_created ON interactions(created_at);

-- Buttons and select menus on a bot's message.
CREATE TABLE IF NOT EXISTS message_components (
    message_id TEXT PRIMARY KEY REFERENCES messages(id) ON DELETE CASCADE,
    components TEXT NOT NULL
);

-- The command a bot's message answers ("Ada used /play").
CREATE TABLE IF NOT EXISTS message_interactions (
    message_id TEXT PRIMARY KEY REFERENCES messages(id) ON DELETE CASCADE,
    interaction_id TEXT NOT NULL,
    type TEXT NOT NULL,
    name TEXT,
    user_id TEXT NOT NULL
);
