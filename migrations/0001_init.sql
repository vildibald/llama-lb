-- Changes made in the admin UI on top of the YAML file, one row per changed entity.
CREATE TABLE overrides (
    kind       TEXT    NOT NULL, -- backend | model | openrouter_account | settings
    id         TEXT    NOT NULL,
    patch      TEXT    NOT NULL DEFAULT '{}', -- JSON object with the changed fields only
    secret_enc BLOB,                          -- the entity's API key, encrypted
    deleted    INTEGER NOT NULL DEFAULT 0,
    updated_at INTEGER NOT NULL,              -- all times are Unix milliseconds
    PRIMARY KEY (kind, id)
) STRICT, WITHOUT ROWID;

-- Client keys, and overrides of the ones in the YAML file (those have no key_sha256).
CREATE TABLE api_keys (
    id           TEXT    PRIMARY KEY NOT NULL,
    key_sha256   TEXT    UNIQUE, -- lowercase hex
    key_prefix   TEXT,           -- first characters of the key, for display
    patch        TEXT    NOT NULL DEFAULT '{}',
    deleted      INTEGER NOT NULL DEFAULT 0,
    created_at   INTEGER NOT NULL,
    last_used_at INTEGER
) STRICT, WITHOUT ROWID;

CREATE TABLE admin_users (
    id            INTEGER PRIMARY KEY,
    username      TEXT    NOT NULL UNIQUE,
    password_hash TEXT    NOT NULL,
    token_version INTEGER NOT NULL DEFAULT 0, -- raised to end every session of the user
    disabled      INTEGER NOT NULL DEFAULT 0,
    created_at    INTEGER NOT NULL,
    last_login_at INTEGER
) STRICT;
