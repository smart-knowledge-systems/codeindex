CREATE EXTENSION IF NOT EXISTS vector WITH SCHEMA public;

CREATE TABLE cidx_rust.repositories (
    root text PRIMARY KEY,
    backend text NOT NULL,
    fingerprint text NOT NULL,
    dimensions integer NOT NULL CHECK (dimensions BETWEEN 1 AND 16000)
);

CREATE TABLE cidx_rust.embeddings (
    root text NOT NULL REFERENCES cidx_rust.repositories (root) ON DELETE CASCADE,
    kind text NOT NULL CHECK (kind IN ('chunk', 'commit')),
    key text NOT NULL,
    ordinal bigint NOT NULL CHECK (ordinal >= 0),
    title text NOT NULL,
    start_line bigint,
    end_line bigint,
    embedding public.vector NOT NULL,
    PRIMARY KEY (root, kind, key, ordinal)
);

UPDATE cidx_rust.index_metadata SET schema_version = 2 WHERE singleton;
