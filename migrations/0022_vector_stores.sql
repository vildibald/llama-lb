-- Files that clients have put together to search in them.
CREATE TABLE vector_store (
    id             TEXT PRIMARY KEY,
    api_key_id     TEXT NOT NULL,
    name           TEXT NOT NULL,
    description    TEXT,
    metadata       TEXT NOT NULL,
    created_at     INTEGER NOT NULL,
    last_active_at INTEGER NOT NULL,
    -- Days after the last use. Without it, the store stays.
    expires_days   INTEGER
) STRICT;

CREATE INDEX vector_store_by_key ON vector_store (api_key_id, created_at, id);

CREATE TABLE file_batch (
    id         TEXT PRIMARY KEY,
    store_id   TEXT NOT NULL REFERENCES vector_store (id) ON DELETE CASCADE,
    created_at INTEGER NOT NULL
) STRICT;

CREATE INDEX file_batch_by_store ON file_batch (store_id);

CREATE TABLE vector_store_file (
    id             INTEGER PRIMARY KEY AUTOINCREMENT,
    store_id       TEXT NOT NULL REFERENCES vector_store (id) ON DELETE CASCADE,
    file_id        TEXT NOT NULL REFERENCES file (id) ON DELETE CASCADE,
    batch_id       TEXT REFERENCES file_batch (id) ON DELETE SET NULL,
    status         TEXT NOT NULL CHECK (status IN ('in_progress', 'completed', 'failed', 'cancelled')),
    error_code     TEXT,
    error          TEXT,
    attributes     TEXT NOT NULL,
    chunk_tokens   INTEGER NOT NULL,
    overlap_tokens INTEGER NOT NULL,
    usage_bytes    INTEGER NOT NULL,
    created_at     INTEGER NOT NULL,
    -- What made the vectors of all its chunks. Without it, some may be missing.
    embedded_by    TEXT,
    UNIQUE (store_id, file_id)
) STRICT;

CREATE INDEX vector_store_file_by_file ON vector_store_file (file_id);
CREATE INDEX vector_store_file_by_batch ON vector_store_file (batch_id);
CREATE INDEX vector_store_file_by_status ON vector_store_file (status, id);

-- Without the texts, so that chunks can be counted and matched without reading them.
CREATE TABLE chunk (
    id            INTEGER PRIMARY KEY AUTOINCREMENT,
    store_file_id INTEGER NOT NULL REFERENCES vector_store_file (id) ON DELETE CASCADE,
    position      INTEGER NOT NULL
) STRICT;

CREATE INDEX chunk_by_file ON chunk (store_file_id, position);

CREATE TABLE chunk_text (
    chunk_id INTEGER PRIMARY KEY REFERENCES chunk (id) ON DELETE CASCADE,
    text     TEXT NOT NULL
) STRICT;

CREATE TABLE chunk_vector (
    chunk_id INTEGER PRIMARY KEY REFERENCES chunk (id) ON DELETE CASCADE,
    -- Vectors of different models cannot be compared.
    model    TEXT NOT NULL,
    -- One signed byte for each number.
    data     BLOB NOT NULL
) STRICT;

-- The words of the chunks. The id of the store is one of the words, so that a search does not go
-- through all stores.
CREATE VIRTUAL TABLE chunk_words USING fts5(
    store, text, content = '', contentless_delete = 1, tokenize = 'unicode61 remove_diacritics 2'
);

CREATE TRIGGER chunk_words_deleted AFTER DELETE ON chunk BEGIN
    DELETE FROM chunk_words WHERE rowid = old.id;
END;
