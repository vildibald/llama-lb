-- Users with a role. Everyone who could log in so far was an admin.
ALTER TABLE admin_users RENAME TO users;
ALTER TABLE users ADD COLUMN role TEXT NOT NULL DEFAULT 'admin' CHECK (role IN ('admin', 'standard'));
-- JSON object with what the keys of a standard user may do at most; defaults are left out.
ALTER TABLE users ADD COLUMN limits TEXT NOT NULL DEFAULT '{}';

-- The user who issued a key. Unset for keys of the YAML file and keys that an admin manages.
ALTER TABLE api_keys ADD COLUMN user_id INTEGER;
CREATE INDEX api_keys_by_user ON api_keys (user_id) WHERE user_id IS NOT NULL;

CREATE TRIGGER users_insert AFTER INSERT ON users
BEGIN UPDATE config_version SET version = version + 1; END;
-- Not on logins and passwords, which do not concern the keys.
CREATE TRIGGER users_update AFTER UPDATE OF username, role, limits, disabled ON users
BEGIN UPDATE config_version SET version = version + 1; END;
CREATE TRIGGER users_delete AFTER DELETE ON users
BEGIN UPDATE config_version SET version = version + 1; END;
