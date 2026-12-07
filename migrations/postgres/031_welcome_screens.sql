-- A space's welcome screen: a description and up to five recommended
-- channels, shown to members on their first visit.
CREATE TABLE IF NOT EXISTS space_welcome_screens (
    space_id TEXT PRIMARY KEY NOT NULL REFERENCES spaces(id) ON DELETE CASCADE,
    enabled BOOLEAN NOT NULL DEFAULT FALSE,
    description TEXT,
    channels TEXT NOT NULL DEFAULT '[]'
);
