-- Files that clients have uploaded. The contents are apart, so that lists do not read them.
CREATE TABLE file (
    id         TEXT PRIMARY KEY,
    api_key_id TEXT NOT NULL,
    name       TEXT NOT NULL,
    purpose    TEXT NOT NULL,
    bytes      INTEGER NOT NULL,
    sha256     BLOB NOT NULL,
    created_at INTEGER NOT NULL,
    expires_at INTEGER
) STRICT;

CREATE INDEX file_by_key ON file (api_key_id, created_at, id);

CREATE TABLE file_content (
    file_id TEXT PRIMARY KEY REFERENCES file (id) ON DELETE CASCADE,
    data    BLOB NOT NULL
) STRICT;
