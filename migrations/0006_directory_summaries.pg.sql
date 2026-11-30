-- One summary per directory that holds indexed files, or whose subdirectories do. Every snapshot
-- write rebuilds them from the stored files and declarations, so they describe the same snapshot.
-- `path` is repository-relative, and '.' is the root.
CREATE TABLE cidx_rust.directories (
    root text NOT NULL REFERENCES cidx_rust.repositories (root) ON DELETE CASCADE,
    path text NOT NULL,
    summary text NOT NULL,
    PRIMARY KEY (root, path)
);

-- Set by each write from this schema on. A snapshot written before it has no summaries until a
-- later index or update writes them.
ALTER TABLE cidx_rust.repositories ADD COLUMN summaries boolean NOT NULL DEFAULT false;

UPDATE cidx_rust.index_metadata SET schema_version = 6 WHERE singleton;
