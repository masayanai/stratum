-- Codex compresses old logs to `rollout-*.jsonl.zst`. Commands print the path of the
-- log as it was before that, so match both forms.
DROP INDEX by_rollout;
ALTER TABLE sessions DROP COLUMN rollout_path;
ALTER TABLE sessions ADD COLUMN plain_source TEXT AS (
    CASE WHEN source_slashes LIKE '%.jsonl.zst'
         THEN substr(source_slashes,1,length(source_slashes)-4)
         ELSE source_slashes END
);
ALTER TABLE sessions ADD COLUMN rollout_path TEXT AS (
    CASE WHEN lower(substr(plain_source,1,8)) = '//?/unc/' THEN '//' || substr(plain_source,9)
         WHEN substr(plain_source,1,4) = '//?/' THEN substr(plain_source,5)
         ELSE plain_source END
);
CREATE INDEX by_rollout ON sessions(rollout_path);
-- The commands that scripts of Codex's `exec` tool run were not recorded before.
-- Reread the Codex logs once from the start, as in v7.
UPDATE sources SET modified_ns=-1, file_id=0 WHERE path IN (
    SELECT source_path FROM sessions WHERE harness='codex' AND source_kind='local'
);
PRAGMA user_version = 13;
