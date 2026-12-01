CREATE TABLE repository_registry (
    name TEXT PRIMARY KEY NOT NULL,
    root TEXT UNIQUE NOT NULL,
    host TEXT NOT NULL,
    added_at INTEGER NOT NULL
) STRICT;

CREATE UNIQUE INDEX repository_registry_name_unique ON repository_registry (lower(name));

ALTER TABLE repositories ADD COLUMN vectors INTEGER NOT NULL DEFAULT 1 CHECK (vectors IN (0, 1));

PRAGMA user_version = 7;
