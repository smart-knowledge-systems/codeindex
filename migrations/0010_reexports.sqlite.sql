-- The name a TS or JS import takes from its module, and the name its file exports it under, so
-- resolution can follow barrel files.
ALTER TABLE edges ADD COLUMN imported TEXT;
ALTER TABLE edges ADD COLUMN exported TEXT;

-- Stored references lack those names, so the next update reads every file's references again.
UPDATE repositories SET graph = 0;

PRAGMA user_version = 10;
