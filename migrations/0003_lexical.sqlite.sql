ALTER TABLE repositories ADD COLUMN lexical INTEGER NOT NULL DEFAULT 0 CHECK (lexical IN (0, 1));

ALTER TABLE embeddings ADD COLUMN symbol TEXT;
ALTER TABLE embeddings ADD COLUMN content TEXT NOT NULL DEFAULT '';

CREATE INDEX embeddings_symbol ON embeddings (root, symbol) WHERE symbol IS NOT NULL;

CREATE VIRTUAL TABLE embedding_terms USING fts5 (
    names,
    body,
    scope,
    root UNINDEXED,
    kind UNINDEXED,
    key UNINDEXED,
    ordinal UNINDEXED,
    tokenize = "unicode61 remove_diacritics 0 tokenchars '_'"
);

PRAGMA user_version = 3;
