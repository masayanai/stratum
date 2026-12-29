-- IDs named by a command may be older than the call. IDs it merely printed may not.
ALTER TABLE invocations ADD COLUMN requested INTEGER NOT NULL DEFAULT 0;
-- Rules for what counts as a spawn changed. Reread these logs once from the start:
-- clearing the file identity prevents the next scan from treating them as appends.
UPDATE sources SET modified_ns=-1, file_id=0 WHERE path IN (
    SELECT source_path FROM sessions
    WHERE harness IN ('codex','claude_code') AND source_kind='local'
);
PRAGMA user_version = 5;
