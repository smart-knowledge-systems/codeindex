use std::{error::Error, io};

use rusqlite::TransactionBehavior;
use serde::Serialize;

use super::{
    POSTGRES_FORMAT_ID, SCHEMA_VERSION, SqliteState, Target, check_version, connect_postgres,
    open_sqlite, resolve_sqlite_search_path, sqlite_state,
};

/// Rows a prune removed, or would remove with `dry_run`.
#[derive(Serialize)]
pub(crate) struct PruneReport {
    pub(crate) dry_run: bool,
    /// Indexed roots whose directory no longer exists.
    pub(crate) roots: Vec<String>,
    pub(crate) embeddings: u64,
    pub(crate) files: u64,
    pub(crate) edges: u64,
    /// SQLite keyword rows. PostgreSQL keeps keyword terms on the embedding rows.
    pub(crate) keyword_rows: u64,
}

impl PruneReport {
    pub(crate) fn is_clean(&self) -> bool {
        self.roots.is_empty()
            && self.embeddings == 0
            && self.files == 0
            && self.edges == 0
            && self.keyword_rows == 0
    }
}

fn require_current(backend: &str, version: i32) -> io::Result<()> {
    if version < SCHEMA_VERSION {
        return Err(io::Error::other(format!(
            "the {backend} index uses schema {version}. Run cidx init to upgrade it before pruning"
        )));
    }
    check_version(backend, version)
}

/// Removes every root for which `is_missing` holds, then rows that no stored parent explains:
/// chunks and edges of a covered root without file state, and rows of roots that are gone. With `dry_run`
/// the same deletions run and roll back, so the counts match a real prune.
pub(crate) fn prune(
    target: Target<'_>,
    dry_run: bool,
    is_missing: impl Fn(&str) -> bool,
) -> Result<PruneReport, Box<dyn Error>> {
    match target {
        Target::Sqlite(path) => prune_sqlite(path, dry_run, is_missing),
        Target::Postgres(connection) => prune_postgres(connection, dry_run, is_missing),
    }
}

fn prune_sqlite(
    path: &std::path::Path,
    dry_run: bool,
    is_missing: impl Fn(&str) -> bool,
) -> Result<PruneReport, Box<dyn Error>> {
    let resolved = resolve_sqlite_search_path(path)?;
    if !resolved.try_exists()? {
        return Err(io::Error::other(format!("no cidx index at {}", resolved.display())).into());
    }
    let mut connection = open_sqlite(&resolved)?;
    let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
    match sqlite_state(&transaction)? {
        SqliteState::Empty => {
            return Err(
                io::Error::other(format!("no cidx index at {}", resolved.display())).into(),
            );
        }
        SqliteState::Owned(version) => require_current("SQLite", version)?,
    }
    let roots: Vec<String> = transaction
        .prepare("SELECT root FROM repositories ORDER BY root")?
        .query_map([], |row| row.get(0))?
        .collect::<Result<_, _>>()?;
    let dead: Vec<String> = roots.into_iter().filter(|root| is_missing(root)).collect();
    transaction.execute_batch(
        "CREATE TEMP TABLE IF NOT EXISTS dead_roots (root TEXT PRIMARY KEY);
         DELETE FROM temp.dead_roots;",
    )?;
    {
        let mut insert = transaction.prepare("INSERT INTO temp.dead_roots (root) VALUES (?1)")?;
        for root in &dead {
            insert.execute([root])?;
        }
    }
    let mut embeddings = transaction.execute(
        "DELETE FROM embeddings WHERE kind = 'chunk'
         AND root IN (SELECT root FROM repositories WHERE rules_sha256 IS NOT NULL)
         AND NOT EXISTS (
             SELECT 1 FROM files f WHERE f.root = embeddings.root AND f.path = embeddings.key
         )",
        [],
    )?;
    embeddings += transaction.execute(
        "DELETE FROM embeddings WHERE root IN (SELECT root FROM temp.dead_roots)
         OR root NOT IN (SELECT root FROM repositories)",
        [],
    )?;
    let edges = transaction.execute(
        "DELETE FROM edges WHERE root IN (SELECT root FROM temp.dead_roots)
         OR NOT EXISTS (SELECT 1 FROM files f WHERE f.root = edges.root AND f.path = edges.from_path)",
        [],
    )?;
    let files = transaction.execute(
        "DELETE FROM files WHERE root IN (SELECT root FROM temp.dead_roots)
         OR root NOT IN (SELECT root FROM repositories)",
        [],
    )?;
    transaction.execute(
        "DELETE FROM repositories WHERE root IN (SELECT root FROM temp.dead_roots)",
        [],
    )?;
    let keyword_rows = transaction.execute(
        "DELETE FROM embedding_terms WHERE rowid IN (
             SELECT t.rowid FROM embedding_terms t WHERE NOT EXISTS (
                 SELECT 1 FROM embeddings e
                 WHERE (e.root, e.kind, e.key, e.ordinal) = (t.root, t.kind, t.key, t.ordinal)
             )
         )",
        [],
    )?;
    if dry_run {
        transaction.rollback()?;
    } else {
        transaction.commit()?;
    }
    Ok(PruneReport {
        dry_run,
        roots: dead,
        embeddings: embeddings as u64,
        files: files as u64,
        edges: edges as u64,
        keyword_rows: keyword_rows as u64,
    })
}

fn prune_postgres(
    connection: &str,
    dry_run: bool,
    is_missing: impl Fn(&str) -> bool,
) -> Result<PruneReport, Box<dyn Error>> {
    let mut client = connect_postgres(connection)?;
    let mut transaction = client.transaction()?;
    transaction.batch_execute("SET LOCAL search_path = pg_catalog")?;
    let exists: bool = transaction
        .query_one(
            "SELECT pg_catalog.to_regclass('cidx_rust.index_metadata') IS NOT NULL",
            &[],
        )?
        .try_get(0)?;
    if !exists {
        return Err(io::Error::other("no cidx index in the PostgreSQL database").into());
    }
    let metadata = transaction.query_one(
        "SELECT format_id, schema_version FROM cidx_rust.index_metadata WHERE singleton",
        &[],
    )?;
    if metadata.try_get::<_, &str>(0)? != POSTGRES_FORMAT_ID {
        return Err(io::Error::other("PostgreSQL schema does not belong to cidx").into());
    }
    require_current("PostgreSQL", metadata.try_get(1)?)?;
    let roots: Vec<String> = transaction
        .query(
            "SELECT root FROM cidx_rust.repositories ORDER BY root COLLATE \"C\" FOR UPDATE",
            &[],
        )?
        .iter()
        .map(|row| row.try_get(0))
        .collect::<Result<_, _>>()?;
    let dead: Vec<String> = roots.into_iter().filter(|root| is_missing(root)).collect();
    let mut embeddings = transaction.execute(
        "DELETE FROM cidx_rust.embeddings e WHERE e.kind = 'chunk'
         AND e.root IN (SELECT root FROM cidx_rust.repositories WHERE rules_sha256 IS NOT NULL)
         AND NOT EXISTS (SELECT 1 FROM cidx_rust.files f WHERE f.root = e.root AND f.path = e.key)",
        &[],
    )?;
    embeddings += transaction.execute(
        "DELETE FROM cidx_rust.embeddings WHERE root = ANY($1)",
        &[&dead],
    )?;
    let edges = transaction.execute(
        "DELETE FROM cidx_rust.edges g WHERE g.root = ANY($1) OR NOT EXISTS (
             SELECT 1 FROM cidx_rust.files f WHERE f.root = g.root AND f.path = g.from_path
         )",
        &[&dead],
    )?;
    let files =
        transaction.execute("DELETE FROM cidx_rust.files WHERE root = ANY($1)", &[&dead])?;
    transaction.execute(
        "DELETE FROM cidx_rust.repositories WHERE root = ANY($1)",
        &[&dead],
    )?;
    if dry_run {
        transaction.rollback()?;
    } else {
        transaction.commit()?;
    }
    Ok(PruneReport {
        dry_run,
        roots: dead,
        embeddings,
        files,
        edges,
        keyword_rows: 0,
    })
}
