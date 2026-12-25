-- An admin can give a key to a user, which changes what the key may do.
DROP TRIGGER api_keys_update;
CREATE TRIGGER api_keys_update AFTER UPDATE OF key_sha256, patch, deleted, user_id ON api_keys
BEGIN UPDATE config_version SET version = version + 1; END;
