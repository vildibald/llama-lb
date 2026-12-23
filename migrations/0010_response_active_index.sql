-- Active-response checks run inside write transactions and must not scan the
-- large JSON response bodies. Keep the index limited to rows that can block a
-- continuation or conversation mutation.
CREATE INDEX response_state_active_owner
ON response_state (api_key_id, status, conversation_id, parent_response_id, expires_at)
WHERE status IN ('pending', 'queued', 'in_progress');
