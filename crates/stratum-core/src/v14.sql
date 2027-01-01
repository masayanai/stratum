-- The shared launcher of agent-harness was not recognised, neither as a launch nor in
-- the line that names the child. Reread the logs of sessions that mention it once
-- from the start, as in v7.
UPDATE sources SET modified_ns=-1, file_id=0 WHERE path IN (
    SELECT source_path FROM sessions WHERE source_kind='local' AND id IN (
        SELECT session_id FROM events WHERE instr(preview,'record_dispatch_grant')
            OR instr(preview,'dispatch_worker') OR instr(preview,'child-session: ')
            OR instr(preview,'--argv-json')
        UNION SELECT e.session_id FROM payloads p JOIN events e ON e.pk=p.event_pk
            WHERE instr(payload,'record_dispatch_grant') OR instr(payload,'dispatch_worker')
                OR instr(payload,'child-session: ') OR instr(payload,'--argv-json'))
);
PRAGMA user_version = 14;
