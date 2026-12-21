-- 'file': changes an entity of the YAML file. 'db': the entity exists only here.
ALTER TABLE overrides ADD COLUMN source TEXT NOT NULL DEFAULT 'file';

-- Raised by every change of the config, so a running server notices edits made by the CLI.
CREATE TABLE config_version (
    id      INTEGER PRIMARY KEY CHECK (id = 1),
    version INTEGER NOT NULL
) STRICT;
INSERT INTO config_version (id, version) VALUES (1, 0);

CREATE TRIGGER overrides_insert AFTER INSERT ON overrides
BEGIN UPDATE config_version SET version = version + 1; END;
CREATE TRIGGER overrides_update AFTER UPDATE ON overrides
BEGIN UPDATE config_version SET version = version + 1; END;
CREATE TRIGGER overrides_delete AFTER DELETE ON overrides
BEGIN UPDATE config_version SET version = version + 1; END;

CREATE TRIGGER api_keys_insert AFTER INSERT ON api_keys
BEGIN UPDATE config_version SET version = version + 1; END;
-- Not on last_used_at, which changes all the time.
CREATE TRIGGER api_keys_update AFTER UPDATE OF key_sha256, patch, deleted ON api_keys
BEGIN UPDATE config_version SET version = version + 1; END;
CREATE TRIGGER api_keys_delete AFTER DELETE ON api_keys
BEGIN UPDATE config_version SET version = version + 1; END;
