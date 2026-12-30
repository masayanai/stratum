-- The projects that a script itself names.
ALTER TABLE launchers ADD COLUMN projects TEXT;
-- Calls and scripts that start Grok were not recorded before. Reread local logs
-- once, as in v7, to find them.
UPDATE sources SET modified_ns=-1, file_id=0 WHERE path IN (
    SELECT source_path FROM sessions WHERE source_kind='local'
);
PRAGMA user_version = 9;
