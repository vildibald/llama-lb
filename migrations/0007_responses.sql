-- Durable state for gateway-emulated Responses and Conversations.
-- JSON is stored as TEXT; the database API decodes it as serde_json::Value.
CREATE TABLE response_state (
    api_key_id           TEXT    NOT NULL,
    id                   TEXT    NOT NULL,
    parent_response_id   TEXT,
    conversation_id      TEXT,
    backend_id           TEXT,
    backend_base_url     TEXT,
    requested_model      TEXT    NOT NULL,
    upstream_model       TEXT,
    original_request_json TEXT   NOT NULL,
    upstream_input_json  TEXT    NOT NULL,
    response_json        TEXT,
    status               TEXT    NOT NULL,
    created_at           INTEGER NOT NULL, -- Unix milliseconds
    updated_at           INTEGER NOT NULL,
    expires_at           INTEGER,
    PRIMARY KEY (api_key_id, id),
    FOREIGN KEY (api_key_id, parent_response_id)
        REFERENCES response_state (api_key_id, id) ON DELETE NO ACTION,
    FOREIGN KEY (api_key_id, conversation_id)
        REFERENCES conversation_state (api_key_id, id) ON DELETE NO ACTION
) STRICT, WITHOUT ROWID;

CREATE TABLE response_item (
    api_key_id  TEXT    NOT NULL,
    response_id TEXT    NOT NULL,
    position    INTEGER NOT NULL,
    item_json   TEXT    NOT NULL,
    PRIMARY KEY (api_key_id, response_id, position),
    FOREIGN KEY (api_key_id, response_id)
        REFERENCES response_state (api_key_id, id) ON DELETE CASCADE
) STRICT, WITHOUT ROWID;

CREATE TABLE conversation_state (
    api_key_id      TEXT    NOT NULL,
    id              TEXT    NOT NULL,
    metadata_json   TEXT    NOT NULL DEFAULT '{}',
    created_at      INTEGER NOT NULL, -- Unix milliseconds
    updated_at      INTEGER NOT NULL,
    expires_at      INTEGER,
    -- Incremented for item changes and every terminal response batch. Continuations
    -- use it as a CAS, including when a response produces no items.
    version         INTEGER NOT NULL DEFAULT 0,
    PRIMARY KEY (api_key_id, id)
) STRICT, WITHOUT ROWID;

CREATE TABLE conversation_item (
    -- A private row key keeps detached items addressable without making the
    -- nullable conversation foreign key part of the primary key.
    item_key        INTEGER PRIMARY KEY,
    api_key_id      TEXT    NOT NULL,
    conversation_id TEXT,
    position        INTEGER NOT NULL,
    item_id         TEXT    NOT NULL CHECK (length(item_id) > 0),
    item_json       TEXT    NOT NULL,
    response_id     TEXT,
    UNIQUE (api_key_id, conversation_id, position),
    UNIQUE (api_key_id, conversation_id, item_id),
    FOREIGN KEY (api_key_id, conversation_id)
        REFERENCES conversation_state (api_key_id, id) ON DELETE NO ACTION,
    FOREIGN KEY (api_key_id, response_id)
        REFERENCES response_state (api_key_id, id) ON DELETE NO ACTION
) STRICT;

-- A response link is optional, but its API-key component cannot be nulled by a
-- composite ON DELETE SET NULL action. Unlink first so deleting a response does
-- not delete the conversation item that refers to it.
CREATE TRIGGER conversation_item_unlink_response
BEFORE DELETE ON response_state
BEGIN
    UPDATE conversation_item
    SET response_id = NULL
    WHERE api_key_id = OLD.api_key_id AND response_id = OLD.id;
END;

-- Deleting a parent or conversation explicitly unlinks dependent state instead
-- of leaving dangling composite keys or deleting unrelated resources.
CREATE TRIGGER response_unlink_children
BEFORE DELETE ON response_state
BEGIN
    UPDATE response_state
    SET parent_response_id = NULL,
        response_json = CASE
            WHEN response_json IS NULL OR json_valid(response_json) = 0 THEN response_json
            ELSE json_remove(response_json, '$.previous_response_id')
        END
    WHERE api_key_id = OLD.api_key_id AND parent_response_id = OLD.id;
END;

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

    -- Unlink children both inside and outside the deleted conversation before
    -- changing the parents' conversation IDs. Responses and response items are
    -- otherwise retained.
    UPDATE response_state
    SET parent_response_id = NULL,
        response_json = CASE
            WHEN response_json IS NULL OR json_valid(response_json) = 0 THEN response_json
            ELSE json_remove(response_json, '$.previous_response_id')
        END
    WHERE api_key_id = OLD.api_key_id
      AND (
          conversation_id = OLD.id
          OR parent_response_id IN (
              SELECT parent.id
              FROM response_state AS parent
              WHERE parent.api_key_id = OLD.api_key_id
                AND parent.conversation_id = OLD.id
          )
      );
    UPDATE response_state
    SET conversation_id = NULL,
        response_json = CASE
            WHEN response_json IS NULL OR json_valid(response_json) = 0 THEN response_json
            ELSE json_remove(response_json, '$.conversation', '$.conversation_id')
        END
    WHERE api_key_id = OLD.api_key_id AND conversation_id = OLD.id;
END;

-- A continuation inherits exactly its parent's conversation. The INSERT form is
-- strict; UPDATE also permits the explicit unlink triggers above.
CREATE TRIGGER response_parent_conversation_insert
BEFORE INSERT ON response_state
WHEN NEW.parent_response_id IS NOT NULL AND NOT EXISTS (
    SELECT 1 FROM response_state AS parent
    WHERE parent.api_key_id = NEW.api_key_id
      AND parent.id = NEW.parent_response_id
      AND parent.conversation_id IS NEW.conversation_id
)
BEGIN
    SELECT RAISE(ABORT, 'response parent conversation mismatch');
END;

CREATE TRIGGER response_parent_conversation_update
BEFORE UPDATE OF parent_response_id, conversation_id ON response_state
WHEN NEW.parent_response_id IS NOT NULL
 AND NOT EXISTS (
    SELECT 1 FROM response_state AS parent
    WHERE parent.api_key_id = NEW.api_key_id
      AND parent.id = NEW.parent_response_id
      AND parent.conversation_id IS NEW.conversation_id
 )
BEGIN
    SELECT RAISE(ABORT, 'response parent conversation mismatch');
END;

-- A conversation item can point only to a response owned by the same API key
-- and belonging to that very conversation. The composite FK checks ownership;
-- this trigger checks the response/conversation relationship as well.
-- Changing a response's conversation must not strand existing item links or
-- make its children disagree with the parent. Conversation deletion unlinks
-- those dependents explicitly before performing the same updates.
CREATE TRIGGER response_conversation_items_update
BEFORE UPDATE OF conversation_id ON response_state
WHEN EXISTS (
    SELECT 1 FROM conversation_item AS item
    WHERE item.api_key_id = OLD.api_key_id
      AND item.response_id = OLD.id
      AND item.conversation_id IS NOT NEW.conversation_id
)
BEGIN
    SELECT RAISE(ABORT, 'response conversation mismatch');
END;

CREATE TRIGGER response_parent_conversation_update_children
BEFORE UPDATE OF conversation_id ON response_state
WHEN EXISTS (
    SELECT 1 FROM response_state AS child
    WHERE child.api_key_id = OLD.api_key_id
      AND child.parent_response_id = OLD.id
      AND child.conversation_id IS NOT NEW.conversation_id
)
BEGIN
    SELECT RAISE(ABORT, 'response parent conversation mismatch');
END;

CREATE TRIGGER conversation_item_response_insert
BEFORE INSERT ON conversation_item
WHEN NEW.response_id IS NOT NULL AND NOT EXISTS (
    SELECT 1 FROM response_state AS response
    WHERE response.api_key_id = NEW.api_key_id
      AND response.id = NEW.response_id
      AND response.conversation_id = NEW.conversation_id
)
BEGIN
    SELECT RAISE(ABORT, 'response conversation mismatch');
END;

CREATE TRIGGER conversation_item_response_update
BEFORE UPDATE OF api_key_id, conversation_id, response_id ON conversation_item
WHEN NEW.response_id IS NOT NULL AND NOT EXISTS (
    SELECT 1 FROM response_state AS response
    WHERE response.api_key_id = NEW.api_key_id
      AND response.id = NEW.response_id
      AND response.conversation_id = NEW.conversation_id
)
BEGIN
    SELECT RAISE(ABORT, 'response conversation mismatch');
END;

CREATE INDEX response_state_by_expiry ON response_state (expires_at);
CREATE INDEX response_state_by_conversation
    ON response_state (api_key_id, conversation_id, created_at);
CREATE INDEX response_state_by_parent
    ON response_state (api_key_id, parent_response_id);
CREATE INDEX conversation_state_by_expiry ON conversation_state (expires_at);
CREATE INDEX conversation_item_by_response
    ON conversation_item (api_key_id, response_id);
