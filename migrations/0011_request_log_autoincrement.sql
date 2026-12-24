-- AUTOINCREMENT never reuses an id, so pruning the log empty cannot make
-- new rows restart at 1 and slip past a stream still holding an older
-- cursor. Nothing references request_log, so it can be rebuilt in place
-- and every existing row is copied over with its id.
CREATE TABLE request_log_new (
    id                INTEGER PRIMARY KEY AUTOINCREMENT,
    ts                INTEGER NOT NULL, -- arrival
    finished_at       INTEGER NOT NULL,
    api_key_id        TEXT    NOT NULL,
    client_api        TEXT    NOT NULL, -- openai | anthropic
    requested_model   TEXT    NOT NULL,
    served_model      TEXT,
    target            TEXT,             -- backend id, or openrouter:<account>
    route             TEXT,             -- primary | model_fallback | openrouter
    attempts          INTEGER NOT NULL,
    status            INTEGER NOT NULL, -- 499: the client disconnected
    stream            INTEGER NOT NULL,
    prompt_tokens     INTEGER,
    completion_tokens INTEGER,
    ttft_ms           INTEGER,
    prefill_tps       REAL,
    tg_tps            REAL,
    duration_ms       INTEGER NOT NULL,
    metric_source     TEXT    NOT NULL, -- engine | measured
    error             TEXT
) STRICT;
INSERT INTO request_log_new (id, ts, finished_at, api_key_id, client_api, requested_model,
    served_model, target, route, attempts, status, stream, prompt_tokens,
    completion_tokens, ttft_ms, prefill_tps, tg_tps, duration_ms, metric_source,
    error)
SELECT id, ts, finished_at, api_key_id, client_api, requested_model,
    served_model, target, route, attempts, status, stream, prompt_tokens,
    completion_tokens, ttft_ms, prefill_tps, tg_tps, duration_ms, metric_source,
    error
FROM request_log;
DROP TABLE request_log;
ALTER TABLE request_log_new RENAME TO request_log;
CREATE INDEX request_log_by_finish ON request_log (finished_at);
CREATE INDEX request_log_by_key ON request_log (api_key_id, finished_at);
-- The copy above may not have raised the high-water mark under the new
-- name, so seed it from the rows that were preserved.
DELETE FROM sqlite_sequence WHERE name = 'request_log';
INSERT INTO sqlite_sequence (name, seq)
SELECT 'request_log', COALESCE(MAX(id), 0) FROM request_log;