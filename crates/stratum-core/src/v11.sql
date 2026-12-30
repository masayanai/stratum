-- Codex reports most failed commands and every aborted turn only in records that
-- were ignored. Reread the Codex logs once from the start, as in v7. Rows whose
-- log is gone stay as they are.
UPDATE sources SET modified_ns=-1, file_id=0 WHERE path IN (
    SELECT source_path FROM sessions WHERE harness='codex' AND source_kind='local'
);
PRAGMA user_version = 11;
