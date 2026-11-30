-- Coverage of the snapshot last written for each root. NULL rules mark a snapshot written
-- before coverage tracking, which needs a full index before incremental updates.
ALTER TABLE repositories ADD COLUMN revision TEXT;
ALTER TABLE repositories ADD COLUMN rules TEXT;
ALTER TABLE repositories ADD COLUMN rules_sha256 TEXT;
ALTER TABLE repositories ADD COLUMN eligible_files INTEGER CHECK (eligible_files >= 0);
ALTER TABLE repositories ADD COLUMN indexed_files INTEGER CHECK (indexed_files >= 0);
ALTER TABLE repositories ADD COLUMN indexed_at INTEGER;
ALTER TABLE repositories ADD COLUMN updated_at INTEGER;
ALTER TABLE repositories ADD COLUMN generation INTEGER NOT NULL DEFAULT 0;
ALTER TABLE repositories ADD COLUMN max_tokens INTEGER CHECK (max_tokens > 0);
ALTER TABLE repositories ADD COLUMN chunker_version INTEGER;

ALTER TABLE embeddings ADD COLUMN committed_at INTEGER;

-- Removing a chunk also removes its terms from the full-text index instead of leaving them in
-- older segments until a merge.
INSERT INTO embedding_terms (embedding_terms, rank) VALUES ('secure-delete', 1);

-- Times are Unix milliseconds.
CREATE TABLE files (
    root TEXT NOT NULL REFERENCES repositories (root) ON DELETE CASCADE,
    path TEXT NOT NULL,
    sha256 TEXT NOT NULL,
    chunks INTEGER NOT NULL CHECK (chunks >= 0),
    indexed_at INTEGER NOT NULL,
    revision TEXT,
    PRIMARY KEY (root, path)
) STRICT;

CREATE INDEX files_indexed_at ON files (root, indexed_at);

PRAGMA user_version = 4;
