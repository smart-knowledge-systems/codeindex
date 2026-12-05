ALTER TABLE cidx_rust.repository_registry ADD COLUMN identity TEXT;

CREATE UNIQUE INDEX repository_registry_identity_unique ON cidx_rust.repository_registry (host, identity);

UPDATE cidx_rust.index_metadata SET schema_version = 8 WHERE singleton;
