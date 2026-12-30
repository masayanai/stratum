-- Copy the normalized bodies, including text beyond stored previews. Keep
-- signed rowids so both delete triggers still address the same documents.
CREATE VIRTUAL TABLE search_v5 USING fts5(
    body, session_id UNINDEXED, event_index UNINDEXED, tokenize='trigram remove_diacritics 1'
);
INSERT INTO search_v5(rowid, body, session_id, event_index)
    SELECT rowid, body, session_id, event_index FROM search;

-- SQLite validates triggers during RENAME. Restore them after the swap,
-- inside the same transaction.
DROP TRIGGER remove_session_search;
DROP TRIGGER remove_event_search;
DROP TABLE search;
ALTER TABLE search_v5 RENAME TO search;
CREATE TRIGGER remove_session_search AFTER DELETE ON sessions BEGIN
    DELETE FROM search WHERE rowid = -old.pk;
END;
CREATE TRIGGER remove_event_search AFTER DELETE ON events BEGIN
    DELETE FROM search WHERE rowid = old.pk;
END;
PRAGMA user_version = 5;
