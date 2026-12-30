-- Sandboxes in which models run code. What is in them, only the sandbox has.
CREATE TABLE container (
    id              TEXT PRIMARY KEY,
    api_key_id      TEXT NOT NULL,
    name            TEXT NOT NULL,
    -- Made for a response and not by the client, so it may be ended to make space for others.
    is_automatic    INTEGER NOT NULL,
    memory_mb       INTEGER NOT NULL,
    expires_minutes INTEGER NOT NULL,
    created_at      INTEGER NOT NULL,
    last_active_at  INTEGER NOT NULL,
    -- Set if the sandbox was lost before its time.
    is_lost         INTEGER NOT NULL DEFAULT 0
) STRICT;

CREATE INDEX container_by_key ON container (api_key_id, created_at, id);

-- Files that were seen in a container.
CREATE TABLE container_file (
    id           TEXT PRIMARY KEY,
    container_id TEXT NOT NULL REFERENCES container (id) ON DELETE CASCADE,
    -- Relative to /mnt/data.
    path         TEXT NOT NULL,
    bytes        INTEGER NOT NULL,
    by_user      INTEGER NOT NULL,
    created_at   INTEGER NOT NULL,
    UNIQUE (container_id, path)
) STRICT;
