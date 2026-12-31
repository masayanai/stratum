-- A launch in the background returns before its child prints a session ID. The ID
-- then appears in the result of a later call. Keep only that ID, for sessions
-- that launch something, with the last event that printed it.
CREATE TABLE printed (
    session_id TEXT NOT NULL REFERENCES sessions(id) ON DELETE CASCADE,
    native_id TEXT NOT NULL,
    event_index INTEGER NOT NULL,
    PRIMARY KEY (session_id, native_id)
) WITHOUT ROWID;
CREATE INDEX by_printed ON printed(native_id);
-- Reread the logs of sessions with launches once from the start, as in v7.
UPDATE sources SET modified_ns=-1, file_id=0 WHERE path IN (
    SELECT source_path FROM sessions WHERE source_kind='local'
        AND id IN (SELECT parent_id FROM invocations)
);
PRAGMA user_version = 12;
