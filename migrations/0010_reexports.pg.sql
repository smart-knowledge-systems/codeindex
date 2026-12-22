-- The name a TS or JS import takes from its module, and the name its file exports it under, so
-- resolution can follow barrel files.
ALTER TABLE cidx_rust.edges
    ADD COLUMN imported text,
    ADD COLUMN exported text;

-- Stored references lack those names, so the next update reads every file's references again.
UPDATE cidx_rust.repositories SET graph = false;

UPDATE cidx_rust.index_metadata SET schema_version = 10 WHERE singleton;
