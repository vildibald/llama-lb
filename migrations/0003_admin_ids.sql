-- AUTOINCREMENT never reuses an id, so a session of a removed admin cannot match a new one.
DROP TABLE admin_users;
CREATE TABLE admin_users (
    id            INTEGER PRIMARY KEY AUTOINCREMENT,
    username      TEXT    NOT NULL UNIQUE,
    password_hash TEXT    NOT NULL,
    token_version INTEGER NOT NULL DEFAULT 0, -- raised to end every session of the user
    disabled      INTEGER NOT NULL DEFAULT 0,
    created_at    INTEGER NOT NULL,
    last_login_at INTEGER
) STRICT;
