CREATE TABLE cidx_rust.repository_registry (
    name TEXT PRIMARY KEY,
    root TEXT UNIQUE NOT NULL,
    host TEXT NOT NULL,
    added_at BIGINT NOT NULL
);

CREATE UNIQUE INDEX repository_registry_name_unique ON cidx_rust.repository_registry (lower(name COLLATE "C"));

UPDATE cidx_rust.index_metadata SET schema_version = 7 WHERE singleton;
