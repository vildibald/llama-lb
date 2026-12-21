-- History of backends going down and coming back.
CREATE TABLE backend_events (
    id         INTEGER PRIMARY KEY,
    ts         INTEGER NOT NULL,
    backend_id TEXT    NOT NULL,
    kind       TEXT    NOT NULL, -- up | down
    detail     TEXT
) STRICT;
CREATE INDEX backend_events_by_backend ON backend_events (backend_id, ts);
CREATE INDEX backend_events_by_time ON backend_events (ts);
