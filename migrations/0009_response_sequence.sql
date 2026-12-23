-- Response tips need an insertion-order tie-breaker when timestamps have
-- millisecond resolution. Keep the sequence private to the database API; it is
-- scoped by owner and conversation so equal conversation IDs remain isolated.
ALTER TABLE response_state
    ADD COLUMN sequence INTEGER NOT NULL DEFAULT 0;

-- Preserve the old latest-response ordering while assigning dense sequences.
-- The default above only makes the ALTER TABLE backfill possible; application
-- inserts always provide a positive sequence explicitly.
WITH ranked AS (
    SELECT api_key_id, id,
           ROW_NUMBER() OVER (
               PARTITION BY api_key_id, conversation_id
               ORDER BY created_at, updated_at, id
           ) AS sequence
    FROM response_state
)
UPDATE response_state
SET sequence = (
    SELECT ranked.sequence
    FROM ranked
    WHERE ranked.api_key_id = response_state.api_key_id
      AND ranked.id = response_state.id
);

-- SQLite treats NULL conversation IDs as distinct in unique indexes. That is
-- intentional: conversation deletion unlinks old responses to NULL, and a new
-- generation may then reuse sequence numbers without blocking the delete.
CREATE UNIQUE INDEX response_state_by_conversation_sequence
    ON response_state (api_key_id, conversation_id, sequence);
