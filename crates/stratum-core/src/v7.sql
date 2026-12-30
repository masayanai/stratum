-- Whether a launch continues an existing session: 0 no, 1 the one it names, 2 any.
-- Only such a child may be older than the call that printed its ID.
ALTER TABLE invocations ADD COLUMN continues INTEGER NOT NULL DEFAULT 0;
-- 1: failed without starting a child, so subagent_count excludes it.
-- 2: failed, but a child proved that it started.
ALTER TABLE invocations ADD COLUMN uncounted INTEGER NOT NULL DEFAULT 0;
-- Rules for what counts as a launch changed in every harness. Reread local logs
-- once from the start: clearing the file identity prevents the next scan from
-- treating them as appends.
UPDATE sources SET modified_ns=-1, file_id=0 WHERE path IN (
    SELECT source_path FROM sessions WHERE source_kind='local'
);
PRAGMA user_version = 7;
