-- Claude logs repeat the token usage of a message in each of its rows, and every
-- row was counted. Reread the Claude logs once from the start, as in v7. Rows
-- whose log is gone keep the old totals.
UPDATE sources SET modified_ns=-1, file_id=0 WHERE path IN (
    SELECT source_path FROM sessions WHERE harness='claude_code' AND source_kind='local'
);
PRAGMA user_version = 10;
