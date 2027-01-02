PRAGMA foreign_keys = ON;
PRAGMA journal_mode = WAL;
PRAGMA synchronous = NORMAL;

CREATE TABLE IF NOT EXISTS sources (
    path TEXT PRIMARY KEY,
    modified_ns INTEGER NOT NULL,
    size INTEGER NOT NULL,
    file_id INTEGER NOT NULL,
    next_offset INTEGER NOT NULL
);

-- The masking rules under which the local sessions were stored.
CREATE TABLE IF NOT EXISTS masking (revision INTEGER PRIMARY KEY);

CREATE INDEX IF NOT EXISTS by_modified ON sources(modified_ns DESC);
CREATE TABLE IF NOT EXISTS sessions (
    pk INTEGER PRIMARY KEY,
    id TEXT UNIQUE NOT NULL,
    summary TEXT NOT NULL,
    source_path TEXT GENERATED ALWAYS AS (summary ->> 'source_path'),
    started_at_ms INTEGER GENERATED ALWAYS AS (summary ->> 'started_at_ms'),
    harness TEXT GENERATED ALWAYS AS (summary ->> 'harness'),
    status TEXT GENERATED ALWAYS AS (summary ->> 'status'),
    parent_id TEXT GENERATED ALWAYS AS (summary ->> 'parent_session_id')
);
CREATE INDEX IF NOT EXISTS by_time ON sessions(started_at_ms DESC, id);
CREATE INDEX IF NOT EXISTS by_native_id ON sessions(summary ->> 'native_id');
CREATE INDEX IF NOT EXISTS by_source ON sessions(source_path);
CREATE INDEX IF NOT EXISTS by_harness ON sessions(harness, started_at_ms DESC);
CREATE INDEX IF NOT EXISTS by_status ON sessions(status, started_at_ms DESC);
CREATE INDEX IF NOT EXISTS by_parent ON sessions(parent_id);

CREATE TABLE IF NOT EXISTS events (
    pk INTEGER PRIMARY KEY,
    session_id TEXT NOT NULL REFERENCES sessions(id) ON DELETE CASCADE,
    event_index INTEGER NOT NULL,
    preview TEXT NOT NULL,
    UNIQUE(session_id, event_index)
);
CREATE TABLE IF NOT EXISTS payloads (
    event_pk INTEGER PRIMARY KEY REFERENCES events(pk) ON DELETE CASCADE,
    payload TEXT NOT NULL
);
-- Keep the owner separate: a child file can provide a link before its parent arrives.
CREATE TABLE IF NOT EXISTS edges (
    owner TEXT NOT NULL REFERENCES sessions(id) ON DELETE CASCADE,
    parent_id TEXT NOT NULL,
    child_id TEXT NOT NULL,
    edge TEXT NOT NULL,
    PRIMARY KEY (owner, parent_id, child_id)
);
CREATE INDEX IF NOT EXISTS by_edge_parent ON edges(parent_id);
CREATE INDEX IF NOT EXISTS by_edge_child ON edges(child_id);

-- Positive rowids correspond to events, negative rowids to session metadata.
CREATE VIRTUAL TABLE IF NOT EXISTS search USING fts5(
    body, session_id UNINDEXED, event_index UNINDEXED, tokenize='trigram remove_diacritics 1'
);
CREATE TRIGGER IF NOT EXISTS remove_session_search AFTER DELETE ON sessions BEGIN
    DELETE FROM search WHERE rowid = -old.pk;
END;
CREATE TRIGGER IF NOT EXISTS remove_event_search AFTER DELETE ON events BEGIN
    DELETE FROM search WHERE rowid = old.pk;
END;

-- Which repairs of `search` this index has had. See `search::repair`.
CREATE TABLE IF NOT EXISTS search_repairs (revision INTEGER PRIMARY KEY);

-- Only candidate spawning calls are stored. A result can arrive on a later append.
CREATE TABLE IF NOT EXISTS invocations (
    parent_id TEXT NOT NULL REFERENCES sessions(id) ON DELETE CASCADE,
    event_index INTEGER NOT NULL,
    call_id TEXT NOT NULL,
    target TEXT NOT NULL,
    native INTEGER NOT NULL,
    cwd TEXT, model TEXT, start_ms INTEGER, end_ms INTEGER,
    captured TEXT,
    edge TEXT,
    child_id TEXT GENERATED ALWAYS AS (edge ->> 'child_session_id'),
    PRIMARY KEY (parent_id,event_index)
);
CREATE INDEX IF NOT EXISTS by_call ON invocations(parent_id,call_id);
CREATE INDEX IF NOT EXISTS by_target ON invocations(target,start_ms);
CREATE INDEX IF NOT EXISTS by_child ON invocations(child_id);
CREATE TRIGGER IF NOT EXISTS drop_resolution AFTER DELETE ON sessions BEGIN
    UPDATE invocations SET edge=NULL WHERE child_id=old.id;
END;
CREATE VIEW IF NOT EXISTS lineage AS
    SELECT owner,parent_id,child_id,edge FROM edges
    UNION ALL
    SELECT parent_id,parent_id,child_id,edge FROM invocations WHERE edge IS NOT NULL;
