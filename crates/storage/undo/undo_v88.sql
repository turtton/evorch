CREATE VIRTUAL TABLE conversation_fts USING fts5(
    text, content = conversation_blocks, content_rowid = id,
    tokenize = 'trigram', columnsize = 0
);
CREATE TRIGGER conversation_blocks_insert AFTER INSERT ON conversation_blocks BEGIN
    INSERT INTO conversation_fts(rowid, text) VALUES(new.id, new.text);
END;
CREATE TRIGGER conversation_blocks_update AFTER UPDATE OF text ON conversation_blocks
WHEN old.text IS NOT new.text BEGIN
    INSERT INTO conversation_fts(conversation_fts, rowid, text) VALUES('delete', old.id, old.text);
    INSERT INTO conversation_fts(rowid, text) VALUES(new.id, new.text);
END;
CREATE TRIGGER conversation_blocks_delete AFTER DELETE ON conversation_blocks BEGIN
    INSERT INTO conversation_fts(conversation_fts, rowid, text) VALUES('delete', old.id, old.text);
END;
INSERT INTO conversation_fts(conversation_fts) VALUES('rebuild');
