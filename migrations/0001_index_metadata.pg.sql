CREATE SCHEMA cidx_rust;

CREATE TABLE cidx_rust.index_metadata (
    singleton boolean PRIMARY KEY CHECK (singleton),
    format_id text NOT NULL CHECK (format_id = 'cidx-rust'),
    schema_version integer NOT NULL CHECK (schema_version > 0)
);

INSERT INTO cidx_rust.index_metadata (singleton, format_id, schema_version)
VALUES (true, 'cidx-rust', 1);
