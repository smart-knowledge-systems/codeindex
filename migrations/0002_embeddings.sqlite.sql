CREATE TABLE repositories (
    root TEXT PRIMARY KEY NOT NULL,
    backend TEXT NOT NULL,
    fingerprint TEXT NOT NULL,
    dimensions INTEGER NOT NULL CHECK (dimensions BETWEEN 1 AND 16000)
) STRICT;

CREATE TABLE embeddings (
    root TEXT NOT NULL REFERENCES repositories (root) ON DELETE CASCADE,
    kind TEXT NOT NULL CHECK (kind IN ('chunk', 'commit')),
    key TEXT NOT NULL,
    ordinal INTEGER NOT NULL CHECK (ordinal >= 0),
    title TEXT NOT NULL,
    start_line INTEGER,
    end_line INTEGER,
    embedding BLOB NOT NULL,
    PRIMARY KEY (root, kind, key, ordinal)
) STRICT;

PRAGMA user_version = 2;
