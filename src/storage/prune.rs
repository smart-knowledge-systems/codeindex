use std::{error::Error, io};

use rusqlite::TransactionBehavior;
use serde::Serialize;

use super::{
    POSTGRES_FORMAT_ID, SqliteState, Target, checkpoint, connect_postgres, open_sqlite,
    require_current_version, resolve_sqlite_search_path, sqlite_state,
};

/// Whether an indexed root's directory is still on this machine.
#[derive(Clone, Copy, PartialEq)]
pub(crate) enum RootPresence {
    Present,
    /// The directory is gone while its parent directory exists.
    Missing,
    /// Neither the directory nor its parent can be found, as on an unmounted volume. Prune keeps
    /// such a snapshot because the directory may come back.
    Unreachable,
}

/// The roots a prune examines.
#[derive(Clone, Copy)]
pub(crate) struct PruneScope<'a> {
    pub(crate) root: Option<&'a str>,
    pub(crate) host: &'a dyn Fn() -> io::Result<String>,
    pub(crate) include_unregistered: bool,
    pub(crate) include_other_hosts: bool,
}

/// Rows a prune removed, or would remove with `dry_run`.
#[derive(Serialize)]
pub(crate) struct PruneReport {
    pub(crate) dry_run: bool,
    pub(crate) all_roots: bool,
    pub(crate) skipped_unregistered: usize,
    pub(crate) skipped_other_hosts: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) skipped_other_host: Option<String>,
    /// Indexed roots whose directory no longer exists.
    pub(crate) roots: Vec<String>,
    /// Indexed roots kept because their parent directory is missing too.
    pub(crate) unreachable: Vec<String>,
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

/// Splits the scoped roots into those to remove and those to keep as unreachable.
fn classify(
    roots: Vec<String>,
    presence: impl Fn(&str) -> RootPresence,
) -> (Vec<String>, Vec<String>) {
    let mut dead = Vec::new();
    let mut unreachable = Vec::new();
    for root in roots {
        match presence(&root) {
            RootPresence::Present => {}
            RootPresence::Missing => dead.push(root),
            RootPresence::Unreachable => unreachable.push(root),
        }
    }
    (dead, unreachable)
}

struct SelectedRoots {
    roots: Vec<String>,
    skipped_unregistered: usize,
    skipped_other_hosts: usize,
    local_host: Option<String>,
    skipped_other_host: Option<String>,
}

fn select_roots(
    scope: PruneScope<'_>,
    candidates: Vec<(String, Option<String>)>,
) -> io::Result<SelectedRoots> {
    let mut selected = SelectedRoots {
        roots: Vec::new(),
        skipped_unregistered: 0,
        skipped_other_hosts: 0,
        local_host: None,
        skipped_other_host: None,
    };
    for (root, owner) in candidates {
        let include = match owner {
            None if scope.root.is_some() || scope.include_unregistered => true,
            None => {
                selected.skipped_unregistered += 1;
                false
            }
            Some(owner) => {
                if selected.local_host.is_none() {
                    selected.local_host = Some((scope.host)()?);
                }
                if selected.local_host.as_deref() == Some(owner.as_str())
                    || scope.include_other_hosts
                {
                    true
                } else {
                    selected.skipped_other_hosts += 1;
                    if scope.root.is_some() {
                        selected.skipped_other_host =
                            Some(super::registry::host_prefix(&owner).to_owned());
                    }
                    false
                }
            }
        };
        if include {
            selected.roots.push(root);
        }
    }
    Ok(selected)
}

/// Removes the scoped roots whose directory is missing, then the scoped rows that no stored
/// parent explains: chunks and graph edges of a root without file state, and rows of roots that
/// are gone. With `dry_run` the same deletions run and roll back, so the counts match a real
/// prune.
pub(crate) fn prune(
    target: Target<'_>,
    scope: PruneScope<'_>,
    dry_run: bool,
    presence: impl Fn(&str) -> RootPresence,
) -> Result<PruneReport, Box<dyn Error>> {
    match target {
        Target::Sqlite(path) => prune_sqlite(path, scope, dry_run, presence),
        Target::Postgres(connection) => prune_postgres(connection, scope, dry_run, presence),
    }
}

fn prune_sqlite(
    path: &std::path::Path,
    scope: PruneScope<'_>,
    dry_run: bool,
    presence: impl Fn(&str) -> RootPresence,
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
        SqliteState::Owned(version) => require_current_version("SQLite", version)?,
    }
    let all = scope.root.is_none();
    transaction.execute_batch(
        "CREATE TEMP TABLE IF NOT EXISTS dead_roots (root TEXT PRIMARY KEY);
         CREATE TEMP TABLE IF NOT EXISTS scope_roots (root TEXT PRIMARY KEY);
         DELETE FROM temp.dead_roots;
         DELETE FROM temp.scope_roots;",
    )?;
    let candidates = transaction
        .prepare(
            "SELECT candidates.root, rr.host FROM (
                 SELECT root FROM repository_registry
                 UNION SELECT root FROM repositories
                 UNION SELECT root FROM embeddings WHERE ?2
                 UNION SELECT root FROM files WHERE ?2
                 UNION SELECT root FROM edges WHERE ?2
                 UNION SELECT root FROM embedding_terms WHERE ?2
             ) AS candidates LEFT JOIN repository_registry rr ON rr.root = candidates.root
             WHERE (?1 IS NULL OR candidates.root = ?1)",
        )?
        .query_map(
            rusqlite::params![scope.root, !all || scope.include_unregistered],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )?
        .collect::<Result<_, _>>()?;
    let SelectedRoots {
        roots: scoped,
        local_host,
        skipped_unregistered,
        skipped_other_hosts,
        skipped_other_host,
    } = select_roots(scope, candidates)?;
    {
        let mut insert = transaction.prepare("INSERT INTO temp.scope_roots (root) VALUES (?1)")?;
        for root in &scoped {
            insert.execute([root])?;
        }
    }
    let roots: Vec<String> = transaction
        .prepare(
            "SELECT root FROM repositories
             WHERE root IN (SELECT root FROM temp.scope_roots) ORDER BY root",
        )?
        .query_map([], |row| row.get(0))?
        .collect::<Result<_, _>>()?;
    let (dead, unreachable) = classify(roots, presence);
    {
        let mut insert = transaction.prepare("INSERT INTO temp.dead_roots (root) VALUES (?1)")?;
        for root in &dead {
            insert.execute([root])?;
        }
    }
    let mut embeddings = transaction.execute(
        "DELETE FROM embeddings WHERE kind = 'chunk'
         AND root IN (SELECT root FROM temp.scope_roots)
         AND root IN (SELECT root FROM repositories WHERE rules_sha256 IS NOT NULL)
         AND NOT EXISTS (
             SELECT 1 FROM files f WHERE f.root = embeddings.root AND f.path = embeddings.key
         )",
        [],
    )?;
    embeddings += transaction.execute(
        "DELETE FROM embeddings WHERE root IN (SELECT root FROM temp.dead_roots)
         OR (root IN (SELECT root FROM temp.scope_roots)
             AND root NOT IN (SELECT root FROM repositories))",
        [],
    )?;
    let edges = transaction.execute(
        "DELETE FROM edges WHERE root IN (SELECT root FROM temp.dead_roots)
         OR (root IN (SELECT root FROM temp.scope_roots)
             AND NOT EXISTS (
                 SELECT 1 FROM files f WHERE f.root = edges.root AND f.path = edges.from_path
             ))",
        [],
    )?;
    let files = transaction.execute(
        "DELETE FROM files WHERE root IN (SELECT root FROM temp.dead_roots)
         OR (root IN (SELECT root FROM temp.scope_roots)
             AND root NOT IN (SELECT root FROM repositories))",
        [],
    )?;
    transaction.execute(
        "DELETE FROM repositories WHERE root IN (SELECT root FROM temp.dead_roots)",
        [],
    )?;
    if scope.include_other_hosts
        && let Some(host) = local_host
    {
        transaction.execute(
            "DELETE FROM repository_registry
             WHERE host != ?1 AND root IN (SELECT root FROM temp.dead_roots)",
            [&host],
        )?;
    }
    let keyword_rows = transaction.execute(
        "DELETE FROM embedding_terms WHERE rowid IN (
             SELECT t.rowid FROM embedding_terms t
             WHERE (t.root IN (SELECT root FROM temp.scope_roots)
                    OR t.root IN (SELECT root FROM temp.dead_roots))
             AND NOT EXISTS (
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
        checkpoint(&connection)?;
    }
    Ok(PruneReport {
        dry_run,
        all_roots: all,
        skipped_unregistered,
        skipped_other_hosts,
        skipped_other_host,
        roots: dead,
        unreachable,
        embeddings: embeddings as u64,
        files: files as u64,
        edges: edges as u64,
        keyword_rows: keyword_rows as u64,
    })
}

fn prune_postgres(
    connection: &str,
    scope: PruneScope<'_>,
    dry_run: bool,
    presence: impl Fn(&str) -> RootPresence,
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
    require_current_version("PostgreSQL", metadata.try_get(1)?)?;
    let all = scope.root.is_none();
    let registry_lock = if scope.include_other_hosts {
        "LOCK TABLE cidx_rust.repository_registry IN SHARE ROW EXCLUSIVE MODE"
    } else {
        "LOCK TABLE cidx_rust.repository_registry IN SHARE MODE"
    };
    transaction.batch_execute(registry_lock)?;
    let candidates = transaction
        .query(
            "SELECT candidates.root, rr.host FROM (
                 SELECT root FROM cidx_rust.repository_registry
                 UNION SELECT root FROM cidx_rust.repositories
                 UNION SELECT root FROM cidx_rust.embeddings WHERE $2
                 UNION SELECT root FROM cidx_rust.files WHERE $2
                 UNION SELECT root FROM cidx_rust.edges WHERE $2
             ) AS candidates LEFT JOIN cidx_rust.repository_registry rr ON rr.root = candidates.root
             WHERE ($1::text IS NULL OR candidates.root = $1)",
            &[&scope.root, &(!all || scope.include_unregistered)],
        )?
        .iter()
        .map(|row| Ok((row.try_get(0)?, row.try_get(1)?)))
        .collect::<Result<_, postgres::Error>>()?;
    let SelectedRoots {
        roots: scoped,
        local_host,
        skipped_unregistered,
        skipped_other_hosts,
        skipped_other_host,
    } = select_roots(scope, candidates)?;
    if scope.include_other_hosts {
        // Index writes lock the registration before the snapshot.
        transaction.query(
            "SELECT root FROM cidx_rust.repository_registry WHERE root = ANY($1)
             ORDER BY root COLLATE \"C\" FOR UPDATE",
            &[&scoped],
        )?;
    }
    let roots: Vec<String> = transaction
        .query(
            "SELECT root FROM cidx_rust.repositories WHERE root = ANY($1)
             ORDER BY root COLLATE \"C\" FOR UPDATE",
            &[&scoped],
        )?
        .iter()
        .map(|row| row.try_get(0))
        .collect::<Result<_, _>>()?;
    let (dead, unreachable) = classify(roots, presence);
    let mut embeddings = transaction.execute(
        "DELETE FROM cidx_rust.embeddings e WHERE e.kind = 'chunk'
         AND e.root = ANY($1)
         AND e.root IN (SELECT root FROM cidx_rust.repositories WHERE rules_sha256 IS NOT NULL)
         AND NOT EXISTS (SELECT 1 FROM cidx_rust.files f WHERE f.root = e.root AND f.path = e.key)",
        &[&scoped],
    )?;
    embeddings += transaction.execute(
        "DELETE FROM cidx_rust.embeddings WHERE root = ANY($2)
         OR ((root = ANY($1))
             AND root NOT IN (SELECT root FROM cidx_rust.repositories))",
        &[&scoped, &dead],
    )?;
    let edges = transaction.execute(
        "DELETE FROM cidx_rust.edges g WHERE g.root = ANY($2)
         OR (g.root = ANY($1) AND NOT EXISTS (
             SELECT 1 FROM cidx_rust.files f WHERE f.root = g.root AND f.path = g.from_path
         ))",
        &[&scoped, &dead],
    )?;
    let files = transaction.execute(
        "DELETE FROM cidx_rust.files WHERE root = ANY($2)
         OR ((root = ANY($1))
             AND root NOT IN (SELECT root FROM cidx_rust.repositories))",
        &[&scoped, &dead],
    )?;
    transaction.execute(
        "DELETE FROM cidx_rust.repositories WHERE root = ANY($1)",
        &[&dead],
    )?;
    if scope.include_other_hosts
        && let Some(host) = local_host
    {
        transaction.execute(
            "DELETE FROM cidx_rust.repository_registry WHERE host != $2 AND root = ANY($1)",
            &[&dead, &host],
        )?;
    }
    if dry_run {
        transaction.rollback()?;
    } else {
        transaction.commit()?;
    }
    Ok(PruneReport {
        dry_run,
        all_roots: all,
        skipped_unregistered,
        skipped_other_hosts,
        skipped_other_host,
        roots: dead,
        unreachable,
        embeddings,
        files,
        edges,
        keyword_rows: 0,
    })
}
