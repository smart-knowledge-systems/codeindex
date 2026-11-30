-- One row per file a reference reaches. A reference that reaches no file keeps one row without
-- to_path, so a later write can resolve it again when a matching file appears.
CREATE TABLE cidx_rust.edges (
    root text NOT NULL REFERENCES cidx_rust.repositories (root) ON DELETE CASCADE,
    from_path text NOT NULL,
    ordinal bigint NOT NULL CHECK (ordinal >= 0),
    kind text NOT NULL CHECK (kind IN ('import', 'call', 'inherits')),
    from_symbol text,
    line bigint NOT NULL CHECK (line >= 1),
    target text NOT NULL,
    qualifier text,
    to_path text,
    resolution text NOT NULL
        CHECK (resolution IN ('path', 'module', 'local', 'imported', 'name', 'unresolved')),
    candidates bigint NOT NULL CHECK (candidates >= 0),
    PRIMARY KEY (root, from_path, ordinal)
);

CREATE INDEX edges_to_path ON cidx_rust.edges (root, to_path) WHERE to_path IS NOT NULL;
CREATE INDEX edges_target ON cidx_rust.edges (root, kind, target);

-- HITS authority in [0, 1]. NULL until a snapshot write computes the graph.
ALTER TABLE cidx_rust.files
    ADD COLUMN graph_rank double precision CHECK (graph_rank BETWEEN 0 AND 1);
-- Set once every file's edges are stored, so updates know whether to extract the rest.
ALTER TABLE cidx_rust.repositories ADD COLUMN graph boolean NOT NULL DEFAULT false;

UPDATE cidx_rust.index_metadata SET schema_version = 5 WHERE singleton;
