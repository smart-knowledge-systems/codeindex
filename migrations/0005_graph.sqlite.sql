-- One row per file a reference reaches. A reference that reaches no file keeps one row without
-- to_path, so a later write can resolve it again when a matching file appears.
CREATE TABLE edges (
    root TEXT NOT NULL REFERENCES repositories (root) ON DELETE CASCADE,
    from_path TEXT NOT NULL,
    ordinal INTEGER NOT NULL CHECK (ordinal >= 0),
    kind TEXT NOT NULL CHECK (kind IN ('import', 'call', 'inherits')),
    from_symbol TEXT,
    line INTEGER NOT NULL CHECK (line >= 1),
    target TEXT NOT NULL,
    qualifier TEXT,
    to_path TEXT,
    resolution TEXT NOT NULL
        CHECK (resolution IN ('path', 'module', 'local', 'imported', 'name', 'unresolved')),
    candidates INTEGER NOT NULL CHECK (candidates >= 0),
    PRIMARY KEY (root, from_path, ordinal)
) STRICT;

CREATE INDEX edges_to_path ON edges (root, to_path) WHERE to_path IS NOT NULL;
CREATE INDEX edges_target ON edges (root, kind, target);

-- HITS authority in [0, 1]. NULL until a snapshot write computes the graph.
ALTER TABLE files ADD COLUMN graph_rank REAL CHECK (graph_rank BETWEEN 0 AND 1);
-- Set once every file's edges are stored, so updates know whether to extract the rest.
ALTER TABLE repositories ADD COLUMN graph INTEGER NOT NULL DEFAULT 0 CHECK (graph IN (0, 1));

PRAGMA user_version = 5;
