-- One summary per directory that holds indexed files, or whose subdirectories do. Every snapshot
-- write rebuilds them from the stored files and declarations, so they describe the same snapshot.
-- `path` is repository-relative, and '.' is the root.
CREATE TABLE directories (
    root TEXT NOT NULL REFERENCES repositories (root) ON DELETE CASCADE,
    path TEXT NOT NULL,
    summary TEXT NOT NULL,
    PRIMARY KEY (root, path)
) STRICT;

-- Set by each write from this schema on. A snapshot written before it has no summaries until a
-- later index or update writes them.
ALTER TABLE repositories
    ADD COLUMN summaries INTEGER NOT NULL DEFAULT 0 CHECK (summaries IN (0, 1));

PRAGMA user_version = 6;
