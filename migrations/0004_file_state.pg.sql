-- Coverage of the snapshot last written for each root. NULL rules mark a snapshot written
-- before coverage tracking, which needs a full index before incremental updates.
ALTER TABLE cidx_rust.repositories
    ADD COLUMN revision text,
    ADD COLUMN rules text,
    ADD COLUMN rules_sha256 text,
    ADD COLUMN eligible_files bigint CHECK (eligible_files >= 0),
    ADD COLUMN indexed_files bigint CHECK (indexed_files >= 0),
    ADD COLUMN indexed_at bigint,
    ADD COLUMN updated_at bigint,
    ADD COLUMN generation bigint NOT NULL DEFAULT 0,
    ADD COLUMN max_tokens bigint CHECK (max_tokens > 0),
    ADD COLUMN chunker_version bigint;

ALTER TABLE cidx_rust.embeddings ADD COLUMN committed_at bigint;

-- Times are Unix milliseconds so both backends share one representation.
CREATE TABLE cidx_rust.files (
    root text NOT NULL REFERENCES cidx_rust.repositories (root) ON DELETE CASCADE,
    path text NOT NULL,
    sha256 text NOT NULL,
    chunks bigint NOT NULL CHECK (chunks >= 0),
    indexed_at bigint NOT NULL,
    revision text,
    PRIMARY KEY (root, path)
);

CREATE INDEX files_indexed_at ON cidx_rust.files (root, indexed_at);

UPDATE cidx_rust.index_metadata SET schema_version = 4 WHERE singleton;
