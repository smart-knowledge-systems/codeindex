CREATE SEQUENCE cidx_rust.snapshot_generation AS bigint;

SELECT pg_catalog.setval('cidx_rust.snapshot_generation',
                         (SELECT coalesce(max(generation), 0) + 1 FROM cidx_rust.repositories),
                         false);

UPDATE cidx_rust.index_metadata SET schema_version = 9 WHERE singleton;
