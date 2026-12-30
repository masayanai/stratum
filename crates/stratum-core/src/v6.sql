-- 1: a script or another command runs the launch, possibly in another directory.
ALTER TABLE invocations ADD COLUMN wrapped INTEGER NOT NULL DEFAULT 0;
-- JSON array of the project directories that a wrapped call runs in or mentions.
ALTER TABLE invocations ADD COLUMN projects TEXT;
-- Codex names a subagent after this argument instead of reporting its ID.
ALTER TABLE invocations ADD COLUMN task TEXT;
-- Wrapped calls and scripts that have not been matched since they last changed.
ALTER TABLE invocations ADD COLUMN pending INTEGER NOT NULL DEFAULT 1;
-- What a shell call (name IS NULL) or a script written in a transcript starts:
-- a harness or another script. Only file names are kept, never script text.
CREATE TABLE launchers (
    session_id TEXT NOT NULL REFERENCES sessions(id) ON DELETE CASCADE,
    event_index INTEGER,
    name TEXT,
    target TEXT,
    runs TEXT,
    pending INTEGER NOT NULL DEFAULT 1,
    CHECK ((name IS NULL) = (event_index IS NOT NULL)),
    CHECK ((target IS NULL) = (runs IS NOT NULL))
);
CREATE INDEX by_launcher ON launchers(session_id, event_index);
CREATE INDEX by_script ON launchers(name) WHERE name IS NOT NULL;
CREATE INDEX by_run ON launchers(runs) WHERE runs IS NOT NULL;
CREATE INDEX pending_scripts ON launchers(name) WHERE pending=1 AND name IS NOT NULL;
-- New sessions are recent, so few calls end after they start.
CREATE INDEX wrapped_calls ON invocations(end_ms,start_ms) WHERE wrapped=1;
CREATE INDEX pending_calls ON invocations(parent_id) WHERE wrapped=1 AND pending=1;
-- Calls that relied on a script must be matched again without its definition.
CREATE TRIGGER forget_script AFTER DELETE ON launchers WHEN old.name IS NOT NULL BEGIN
    UPDATE invocations SET pending=1 WHERE wrapped=1 AND rowid IN (
        SELECT i.rowid FROM launchers r CROSS JOIN invocations i
            ON i.parent_id=r.session_id AND i.event_index=r.event_index
        WHERE r.name IS NULL AND (r.runs=old.name OR r.runs IN (
            SELECT name FROM launchers WHERE runs=old.name AND name IS NOT NULL)));
END;
-- Removing a call can free its child, or leave another call as the only candidate.
CREATE TRIGGER forget_direct AFTER DELETE ON invocations
    WHEN old.wrapped=0 AND old.edge IS NOT NULL BEGIN
    UPDATE invocations SET pending=1 WHERE wrapped=1
        AND start_ms<=(SELECT started_at_ms FROM sessions WHERE id=old.edge ->> 'child_session_id')+5000
        AND end_ms>=(SELECT started_at_ms FROM sessions WHERE id=old.edge ->> 'child_session_id')-30000;
END;
CREATE TRIGGER forget_wrapped AFTER DELETE ON invocations WHEN old.wrapped=1 BEGIN
    UPDATE invocations SET pending=1
        WHERE wrapped=1 AND start_ms<=old.end_ms+35000 AND end_ms>=old.start_ms-35000;
END;
-- A call whose child disappears may have started another one.
CREATE TRIGGER forget_child BEFORE DELETE ON sessions BEGIN
    UPDATE invocations SET pending=1 WHERE child_id=old.id AND wrapped=1;
END;
CREATE INDEX by_task ON invocations(parent_id,task,event_index) WHERE task IS NOT NULL;
-- Reread local logs once, as in v5, to find these launches.
UPDATE sources SET modified_ns=-1, file_id=0 WHERE path IN (
    SELECT source_path FROM sessions WHERE source_kind='local'
);
PRAGMA user_version = 6;
