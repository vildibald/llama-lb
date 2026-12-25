-- Jobs that a backend works on after it has answered the request, and who may see them.
CREATE TABLE media_job (
    id               TEXT    PRIMARY KEY, -- chosen by the backend
    kind             TEXT    NOT NULL,    -- video | comfyui
    api_key_id       TEXT    NOT NULL,
    backend_id       TEXT    NOT NULL,
    backend_base_url TEXT    NOT NULL,
    requested_model  TEXT    NOT NULL,
    session          TEXT    NOT NULL,    -- the client's session id, or empty
    job_json         TEXT    NOT NULL,    -- the job as last saved, for clients
    created_at       INTEGER NOT NULL,    -- Unix milliseconds
    finished_at      INTEGER              -- unset while the job holds a slot
) STRICT, WITHOUT ROWID;
CREATE INDEX media_job_by_key ON media_job (api_key_id, kind, created_at, id);
CREATE INDEX media_job_by_finish ON media_job (finished_at);
