-- Split the parent-unlink update in `conversation_unlink_responses` into
-- one statement per predicate. The original `conversation_id = OLD.id OR
-- parent_response_id IN (...)` may not use a single index for both sides;
-- separate statements let SQLite use the conversation and parent indexes
-- independently. The set of unlinked rows is unchanged: children of
-- parents in the deleted conversation and responses directly in the
-- conversation both get `parent_response_id` cleared (and
-- `previous_response_id` stripped from their JSON), and both updates run
-- before the final update clears `conversation_id`, so the subquery still
-- sees the parents' conversation IDs.
DROP TRIGGER IF EXISTS conversation_unlink_responses;

CREATE TRIGGER conversation_unlink_responses
BEFORE DELETE ON conversation_state
BEGIN
    -- The OpenAPI contract retains items when a conversation is deleted. Detach
    -- them from both relationships instead of cascading their rows away. NULL
    -- conversation IDs also prevent a later conversation with the same ID from
    -- resurrecting old history. The owner remains on every retained row.
    UPDATE conversation_item
    SET conversation_id = NULL, response_id = NULL
    WHERE api_key_id = OLD.api_key_id AND conversation_id = OLD.id;

    -- Unlink children of parents in the deleted conversation before changing
    -- the parents' conversation IDs. Responses and response items are
    -- otherwise retained.
    UPDATE response_state
    SET parent_response_id = NULL,
        response_json = CASE
            WHEN response_json IS NULL OR json_valid(response_json) = 0 THEN response_json
            ELSE json_remove(response_json, '$.previous_response_id')
        END
    WHERE api_key_id = OLD.api_key_id
      AND parent_response_id IN (
          SELECT parent.id
          FROM response_state AS parent
          WHERE parent.api_key_id = OLD.api_key_id
            AND parent.conversation_id = OLD.id
      );
    -- Unlink responses directly in the deleted conversation, using the same
    -- parent-unlinking update as above.
    UPDATE response_state
    SET parent_response_id = NULL,
        response_json = CASE
            WHEN response_json IS NULL OR json_valid(response_json) = 0 THEN response_json
            ELSE json_remove(response_json, '$.previous_response_id')
        END
    WHERE api_key_id = OLD.api_key_id AND conversation_id = OLD.id;
    UPDATE response_state
    SET conversation_id = NULL,
        response_json = CASE
            WHEN response_json IS NULL OR json_valid(response_json) = 0 THEN response_json
            ELSE json_remove(response_json, '$.conversation', '$.conversation_id')
        END
    WHERE api_key_id = OLD.api_key_id AND conversation_id = OLD.id;
END;
