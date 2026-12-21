CREATE TABLE request_log (
    id                INTEGER PRIMARY KEY,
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
CREATE INDEX request_log_by_finish ON request_log (finished_at);
CREATE INDEX request_log_by_key ON request_log (api_key_id, finished_at);

-- Speeds per minute in which the requests finished. The counts allow correct averages over
-- longer periods.
CREATE TABLE perf_minute (
    target            TEXT    NOT NULL,
    model             TEXT    NOT NULL,
    minute            INTEGER NOT NULL, -- its start
    requests          INTEGER NOT NULL,
    prefill_count     INTEGER NOT NULL,
    prefill_avg       REAL,
    prefill_p50       REAL,
    tg_count          INTEGER NOT NULL,
    tg_avg            REAL,
    tg_p50            REAL,
    ttft_p50          REAL,
    prompt_tokens     INTEGER NOT NULL,
    completion_tokens INTEGER NOT NULL,
    PRIMARY KEY (target, model, minute)
) STRICT, WITHOUT ROWID;
CREATE INDEX perf_minute_by_minute ON perf_minute (minute);
