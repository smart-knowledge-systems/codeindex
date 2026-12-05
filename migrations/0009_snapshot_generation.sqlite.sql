CREATE TABLE snapshot_generation (
    singleton INTEGER PRIMARY KEY CHECK (singleton = 1),
    value INTEGER NOT NULL CHECK (value >= 0)
) STRICT;

INSERT INTO snapshot_generation (singleton, value)
SELECT 1, coalesce(max(generation), 0) FROM repositories;

PRAGMA user_version = 9;
