-- A nonempty queue blocks readers. Each entry disappears only when the
-- sanitized session and all its derived rows commit together.
CREATE TABLE hf_redactions (
    session_pk INTEGER PRIMARY KEY REFERENCES sessions(pk),
    old_id TEXT UNIQUE NOT NULL,
    new_id TEXT UNIQUE NOT NULL
);
PRAGMA user_version = 6;
