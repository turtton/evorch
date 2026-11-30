-- Retire the trigram full-text index over `conversation_blocks`. Production search
-- scans blocks with a bounded keyset scan and verifies each one with the caller's own
-- matcher, so nothing reads `conversation_fts` any more, yet every block write still
-- paid for its external-content index (about three times the block text on a real
-- store). The three synchronisation triggers must go first: a block write after the
-- table is gone would otherwise fail. `conversation_blocks` itself is untouched.
-- Dropping the virtual table also drops its shadow tables.
DROP TRIGGER conversation_blocks_insert;
DROP TRIGGER conversation_blocks_update;
DROP TRIGGER conversation_blocks_delete;
DROP TABLE conversation_fts;
