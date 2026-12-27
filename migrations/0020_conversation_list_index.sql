-- The conversations of an API key are listed by creation time, with the ID as tie-breaker.
CREATE INDEX conversation_state_by_key ON conversation_state (api_key_id, created_at, id);
