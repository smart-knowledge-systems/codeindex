ALTER TABLE repository_registry ADD COLUMN identity TEXT;

CREATE UNIQUE INDEX repository_registry_identity_unique ON repository_registry (host, identity);

PRAGMA user_version = 8;
