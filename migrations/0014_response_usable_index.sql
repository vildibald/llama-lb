-- The successor check in `prune_expired_responses` looks for a newer usable
-- response in the same conversation: completed, bodied, and backend-pinned,
-- with a higher sequence and an expiry that has not passed. The prune check
-- splits that expiry test into `expires_at IS NULL` and `expires_at > ?`
-- branches so each branch can seek this index by owner, conversation, and
-- expiry, then filter by sequence. This partial index contains only usable
-- rows, ordered by owner, conversation, expiry, and sequence, so the
-- usable-successor lookup can use it instead of visiting and filtering
-- every later row through the conversation/sequence index.
CREATE INDEX response_state_usable_by_conversation
    ON response_state (api_key_id, conversation_id, expires_at, sequence)
    WHERE status = 'completed' AND response_json IS NOT NULL AND backend_id IS NOT NULL;
