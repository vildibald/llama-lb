-- How long, and how many, slots each API key held. No row means no use.
CREATE TABLE slot_usage_minute (
    api_key_id TEXT    NOT NULL,
    backend_id TEXT    NOT NULL,
    model      TEXT    NOT NULL, -- the model that served the requests
    minute     INTEGER NOT NULL, -- its start
    slot_ms    INTEGER NOT NULL, -- 60000 is one slot held for the whole minute
    peak       INTEGER NOT NULL, -- most slots held at once
    requests   INTEGER NOT NULL, -- requests that started in this minute
    PRIMARY KEY (api_key_id, backend_id, model, minute)
) STRICT, WITHOUT ROWID;
CREATE INDEX slot_usage_by_minute ON slot_usage_minute (minute);
