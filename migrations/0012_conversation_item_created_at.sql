-- Conversation items need their own age signal once they are detached from a
-- conversation: detaching nulls both `conversation_id` and `response_id`, so
-- without a creation time the retention sweep cannot tell an old orphan from a
-- freshly detached one. Rows that predate this column keep NULL and are
-- treated as already past retention by the next sweep after they are
-- detached.
ALTER TABLE conversation_item
    ADD COLUMN created_at INTEGER;

CREATE INDEX conversation_item_detached_created_at
    ON conversation_item (created_at)
    WHERE conversation_id IS NULL;
