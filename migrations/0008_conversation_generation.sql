-- A conversation ID can be deleted and recreated. Give every instance a random
-- generation so revisions captured before deletion cannot match the new row.
ALTER TABLE conversation_state
    ADD COLUMN generation TEXT NOT NULL DEFAULT '';

-- SQLite cannot add a column with a non-constant default. Backfill existing
-- rows explicitly; application inserts always provide their own random token.
UPDATE conversation_state
SET generation = lower(hex(randomblob(16)))
WHERE generation = '';
