CREATE EXTENSION IF NOT EXISTS btree_gin WITH SCHEMA public;

ALTER TABLE cidx_rust.repositories ADD COLUMN lexical boolean NOT NULL DEFAULT false;

ALTER TABLE cidx_rust.embeddings
    ADD COLUMN symbol text,
    ADD COLUMN content text NOT NULL DEFAULT '',
    ADD COLUMN terms tsvector NOT NULL DEFAULT ''::tsvector;

-- Leading root and kind keys let one GIN scan skip other snapshots' postings for a term.
CREATE INDEX embeddings_terms ON cidx_rust.embeddings
    USING gin (root public.text_ops, kind public.text_ops, terms);
CREATE INDEX embeddings_symbol ON cidx_rust.embeddings (root, symbol) WHERE symbol IS NOT NULL;

UPDATE cidx_rust.index_metadata SET schema_version = 3 WHERE singleton;
