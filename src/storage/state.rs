use std::{collections::BTreeMap, error::Error, io};

use rusqlite::{Connection, OpenFlags, OptionalExtension};
use serde::Serialize;

use super::graph::GRAPH_SCHEMA_VERSION;
use super::summaries::SUMMARY_SCHEMA_VERSION;
use super::{
    POSTGRES_FORMAT_ID, SCHEMA_VERSION, SqliteState, Target, check_sqlite_header, check_version,
    postgres_config, sqlite_state,
};

/// What an index holds for one root, read without loading a model.
pub(crate) struct IndexState {
    pub(crate) schema_version: i32,
    pub(crate) snapshot: Option<SnapshotState>,
}

#[derive(Clone, PartialEq, Eq, Serialize)]
pub(crate) struct StoredIdentity {
    pub(crate) backend: String,
    pub(crate) fingerprint: String,
    pub(crate) dimensions: i32,
}

#[derive(Clone, Serialize)]
pub(crate) struct StoredCoverage {
    pub(crate) revision: Option<String>,
    pub(crate) rules_sha256: String,
    pub(crate) eligible_files: u64,
    pub(crate) indexed_files: u64,
    /// Unix milliseconds of the last full index.
    pub(crate) indexed_at: Option<i64>,
    /// Unix milliseconds of the last full index or update.
    pub(crate) updated_at: Option<i64>,
    /// The chunk token budget the snapshot was written with.
    pub(crate) max_tokens: Option<u64>,
    pub(crate) chunker_version: Option<i64>,
}

pub(crate) struct StoredFile {
    pub(crate) sha256: String,
    #[cfg_attr(
        not(any(feature = "inference", test)),
        expect(dead_code, reason = "only search lists recently indexed files")
    )]
    pub(crate) indexed_at: i64,
}

pub(crate) struct SnapshotState {
    pub(crate) identity: StoredIdentity,
    pub(crate) lexical: bool,
    pub(crate) vectors: bool,
    /// Every file's references are stored as edges with everything resolution needs.
    pub(crate) graph: bool,
    pub(crate) edges: super::EdgeCounts,
    /// The last write stored directory summaries.
    pub(crate) summaries: bool,
    /// Stored directory summaries.
    pub(crate) directories: u64,
    pub(crate) coverage: Option<StoredCoverage>,
    pub(crate) chunks: u64,
    /// Distinct files with at least one stored chunk.
    pub(crate) chunk_files: u64,
    /// The chunk counts the file state records, which equal `chunks` in a consistent snapshot.
    pub(crate) file_chunks: u64,
    /// The database-wide generation assigned to the last snapshot write.
    #[cfg_attr(
        not(any(feature = "inference", test)),
        expect(dead_code, reason = "only index and update writes compare generations")
    )]
    pub(crate) generation: i64,
    pub(crate) commits: Vec<String>,
    pub(crate) files: BTreeMap<String, StoredFile>,
}

/// Reads `root`'s snapshot state. Returns `None` when no index exists at the target, and never
/// creates or upgrades one.
pub(crate) fn read_state(
    target: Target<'_>,
    root: &str,
) -> Result<Option<IndexState>, Box<dyn Error>> {
    match target {
        Target::Sqlite(path) => read_sqlite_state(path, root),
        Target::Postgres(connection) => read_postgres_state(connection, root),
    }
}

/// Columns of the repository row, with placeholders for those an older schema lacks.
fn repository_columns(version: i32) -> &'static str {
    match version {
        ..=2 => {
            "backend, fingerprint, dimensions, false, CAST(NULL AS TEXT), CAST(NULL AS TEXT),
             CAST(NULL AS BIGINT), CAST(NULL AS BIGINT), CAST(NULL AS BIGINT),
             CAST(NULL AS BIGINT), CAST(0 AS BIGINT), CAST(NULL AS BIGINT),
             CAST(NULL AS BIGINT)"
        }
        3 => {
            "backend, fingerprint, dimensions, lexical, CAST(NULL AS TEXT), CAST(NULL AS TEXT),
             CAST(NULL AS BIGINT), CAST(NULL AS BIGINT), CAST(NULL AS BIGINT),
             CAST(NULL AS BIGINT), CAST(0 AS BIGINT), CAST(NULL AS BIGINT),
             CAST(NULL AS BIGINT)"
        }
        _ => {
            "backend, fingerprint, dimensions, lexical, revision, rules_sha256, eligible_files,
             indexed_files, indexed_at, updated_at, generation, max_tokens, chunker_version"
        }
    }
}

/// The repository row in `repository_columns` order.
struct RepositoryRow {
    identity: StoredIdentity,
    lexical: bool,
    revision: Option<String>,
    rules_sha256: Option<String>,
    eligible_files: Option<i64>,
    indexed_files: Option<i64>,
    indexed_at: Option<i64>,
    updated_at: Option<i64>,
    generation: i64,
    max_tokens: Option<i64>,
    chunker_version: Option<i64>,
}

impl RepositoryRow {
    fn coverage(&self) -> Result<Option<StoredCoverage>, Box<dyn Error>> {
        let Some(rules_sha256) = &self.rules_sha256 else {
            return Ok(None);
        };
        Ok(Some(StoredCoverage {
            revision: self.revision.clone(),
            rules_sha256: rules_sha256.clone(),
            eligible_files: u64::try_from(self.eligible_files.unwrap_or_default())?,
            indexed_files: u64::try_from(self.indexed_files.unwrap_or_default())?,
            indexed_at: self.indexed_at,
            updated_at: self.updated_at,
            max_tokens: self.max_tokens.map(u64::try_from).transpose()?,
            chunker_version: self.chunker_version,
        }))
    }
}

fn read_sqlite_state(
    path: &std::path::Path,
    root: &str,
) -> Result<Option<IndexState>, Box<dyn Error>> {
    let path = super::resolve_sqlite_search_path(path)?;
    if !path.try_exists()? {
        return Ok(None);
    }
    check_sqlite_header(&path)?;
    let mut connection = Connection::open_with_flags(
        &path,
        OpenFlags::SQLITE_OPEN_READ_ONLY
            | OpenFlags::SQLITE_OPEN_NOFOLLOW
            | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )?;
    connection.pragma_update(None, "trusted_schema", false)?;
    let transaction = connection.transaction()?;
    let version = match sqlite_state(&transaction)? {
        SqliteState::Empty => return Ok(None),
        SqliteState::Owned(version) if version > SCHEMA_VERSION => {
            check_version("SQLite", version)?;
            version
        }
        SqliteState::Owned(version) => version,
    };
    if version < 2 {
        return Ok(Some(IndexState {
            schema_version: version,
            snapshot: None,
        }));
    }
    let repository: Option<RepositoryRow> = transaction
        .query_row(
            &format!(
                "SELECT {} FROM repositories WHERE root = ?1",
                repository_columns(version)
            ),
            [root],
            |row| {
                Ok(RepositoryRow {
                    identity: StoredIdentity {
                        backend: row.get(0)?,
                        fingerprint: row.get(1)?,
                        dimensions: row.get(2)?,
                    },
                    lexical: row.get(3)?,
                    revision: row.get(4)?,
                    rules_sha256: row.get(5)?,
                    eligible_files: row.get(6)?,
                    indexed_files: row.get(7)?,
                    indexed_at: row.get(8)?,
                    updated_at: row.get(9)?,
                    generation: row.get(10)?,
                    max_tokens: row.get(11)?,
                    chunker_version: row.get(12)?,
                })
            },
        )
        .optional()?;
    let Some(repository) = repository else {
        return Ok(Some(IndexState {
            schema_version: version,
            snapshot: None,
        }));
    };
    let vectors = version < 7
        || transaction.query_row(
            "SELECT vectors FROM repositories WHERE root = ?1",
            [root],
            |row| row.get::<_, bool>(0),
        )?;
    let (chunks, chunk_files): (i64, i64) = transaction.query_row(
        "SELECT count(*), count(DISTINCT key) FROM embeddings WHERE root = ?1 AND kind = 'chunk'",
        [root],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )?;
    let commits = transaction
        .prepare("SELECT key FROM embeddings WHERE root = ?1 AND kind = 'commit' ORDER BY key")?
        .query_map([root], |row| row.get(0))?
        .collect::<Result<_, _>>()?;
    let (graph, edges) = if version >= 5 {
        let graph: bool = transaction.query_row(
            "SELECT graph FROM repositories WHERE root = ?1",
            [root],
            |row| row.get(0),
        )?;
        let rows: Vec<(String, String, i64)> = transaction
            .prepare(
                "SELECT kind, resolution, count(*) FROM edges WHERE root = ?1
                 GROUP BY kind, resolution",
            )?
            .query_map([root], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))?
            .collect::<Result<_, _>>()?;
        (
            graph && version >= GRAPH_SCHEMA_VERSION,
            super::EdgeCounts::from_rows(rows)?,
        )
    } else {
        (false, super::EdgeCounts::default())
    };
    let (summaries, directories): (bool, i64) = if version >= SUMMARY_SCHEMA_VERSION {
        transaction.query_row(
            "SELECT summaries, (SELECT count(*) FROM directories WHERE root = ?1)
             FROM repositories WHERE root = ?1",
            [root],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )?
    } else {
        (false, 0)
    };
    let file_chunks: i64 = if version >= 4 {
        transaction.query_row(
            "SELECT coalesce(sum(chunks), 0) FROM files WHERE root = ?1",
            [root],
            |row| row.get(0),
        )?
    } else {
        0
    };
    let files = if version >= 4 {
        let mut statement =
            transaction.prepare("SELECT path, sha256, indexed_at FROM files WHERE root = ?1")?;
        statement
            .query_map([root], |row| {
                Ok((
                    row.get(0)?,
                    StoredFile {
                        sha256: row.get(1)?,
                        indexed_at: row.get(2)?,
                    },
                ))
            })?
            .collect::<Result<_, _>>()?
    } else {
        BTreeMap::new()
    };
    Ok(Some(IndexState {
        schema_version: version,
        snapshot: Some(SnapshotState {
            coverage: repository.coverage()?,
            generation: repository.generation,
            identity: repository.identity,
            lexical: repository.lexical,
            vectors,
            graph,
            edges,
            summaries,
            directories: u64::try_from(directories)?,
            chunks: u64::try_from(chunks)?,
            chunk_files: u64::try_from(chunk_files)?,
            file_chunks: u64::try_from(file_chunks)?,
            commits,
            files,
        }),
    }))
}

fn read_postgres_state(connection: &str, root: &str) -> Result<Option<IndexState>, Box<dyn Error>> {
    let mut config = postgres_config(connection)?;
    config.connect_timeout(std::time::Duration::from_secs(5));
    let mut client = config.connect(postgres::NoTls).map_err(|_| {
        io::Error::other("could not connect to PostgreSQL through the local socket")
    })?;
    let mut transaction = client
        .build_transaction()
        .isolation_level(postgres::IsolationLevel::RepeatableRead)
        .read_only(true)
        .start()?;
    transaction.batch_execute(
        "SET LOCAL search_path = pg_catalog;
         SET LOCAL lock_timeout = '5s';
         SET LOCAL statement_timeout = '30s'",
    )?;
    let exists: bool = transaction
        .query_one(
            "SELECT pg_catalog.to_regclass('cidx_rust.index_metadata') IS NOT NULL",
            &[],
        )?
        .try_get(0)?;
    if !exists {
        return Ok(None);
    }
    let metadata = transaction
        .query_opt(
            "SELECT format_id, schema_version FROM cidx_rust.index_metadata WHERE singleton",
            &[],
        )?
        .ok_or_else(|| io::Error::other("invalid cidx PostgreSQL index metadata"))?;
    if metadata.try_get::<_, &str>(0)? != POSTGRES_FORMAT_ID {
        return Err(io::Error::other("PostgreSQL schema does not belong to cidx").into());
    }
    let version: i32 = metadata.try_get(1)?;
    if version > SCHEMA_VERSION {
        check_version("PostgreSQL", version)?;
    }
    if version < 2 {
        return Ok(Some(IndexState {
            schema_version: version,
            snapshot: None,
        }));
    }
    let repository = transaction.query_opt(
        &format!(
            "SELECT {} FROM cidx_rust.repositories WHERE root = $1",
            repository_columns(version)
        ),
        &[&root],
    )?;
    let Some(row) = repository else {
        return Ok(Some(IndexState {
            schema_version: version,
            snapshot: None,
        }));
    };
    let repository = RepositoryRow {
        identity: StoredIdentity {
            backend: row.try_get(0)?,
            fingerprint: row.try_get(1)?,
            dimensions: row.try_get(2)?,
        },
        lexical: row.try_get(3)?,
        revision: row.try_get(4)?,
        rules_sha256: row.try_get(5)?,
        eligible_files: row.try_get(6)?,
        indexed_files: row.try_get(7)?,
        indexed_at: row.try_get(8)?,
        updated_at: row.try_get(9)?,
        generation: row.try_get(10)?,
        max_tokens: row.try_get(11)?,
        chunker_version: row.try_get(12)?,
    };
    let counts = transaction.query_one(
        "SELECT count(*), count(DISTINCT key) FROM cidx_rust.embeddings
         WHERE root = $1 AND kind = 'chunk'",
        &[&root],
    )?;
    let commits = transaction
        .query(
            "SELECT key FROM cidx_rust.embeddings WHERE root = $1 AND kind = 'commit'
             ORDER BY key COLLATE \"C\"",
            &[&root],
        )?
        .iter()
        .map(|row| row.try_get(0))
        .collect::<Result<_, _>>()?;
    let (graph, edges) = if version >= 5 {
        let graph: bool = transaction
            .query_one(
                "SELECT graph FROM cidx_rust.repositories WHERE root = $1",
                &[&root],
            )?
            .try_get(0)?;
        let rows: Vec<(String, String, i64)> = transaction
            .query(
                "SELECT kind, resolution, count(*) FROM cidx_rust.edges WHERE root = $1
                 GROUP BY kind, resolution",
                &[&root],
            )?
            .iter()
            .map(|row| Ok((row.try_get(0)?, row.try_get(1)?, row.try_get(2)?)))
            .collect::<Result<_, postgres::Error>>()?;
        (
            graph && version >= GRAPH_SCHEMA_VERSION,
            super::EdgeCounts::from_rows(rows)?,
        )
    } else {
        (false, super::EdgeCounts::default())
    };
    let (summaries, directories): (bool, i64) = if version >= SUMMARY_SCHEMA_VERSION {
        let row = transaction.query_one(
            "SELECT summaries, (SELECT count(*) FROM cidx_rust.directories WHERE root = $1)
             FROM cidx_rust.repositories WHERE root = $1",
            &[&root],
        )?;
        (row.try_get(0)?, row.try_get(1)?)
    } else {
        (false, 0)
    };
    let file_chunks: i64 = if version >= 4 {
        transaction
            .query_one(
                "SELECT coalesce(sum(chunks), 0)::bigint FROM cidx_rust.files WHERE root = $1",
                &[&root],
            )?
            .try_get(0)?
    } else {
        0
    };
    let files = if version >= 4 {
        transaction
            .query(
                "SELECT path, sha256, indexed_at FROM cidx_rust.files WHERE root = $1",
                &[&root],
            )?
            .iter()
            .map(|row| {
                Ok((
                    row.try_get(0)?,
                    StoredFile {
                        sha256: row.try_get(1)?,
                        indexed_at: row.try_get(2)?,
                    },
                ))
            })
            .collect::<Result<_, postgres::Error>>()?
    } else {
        BTreeMap::new()
    };
    transaction.commit()?;
    Ok(Some(IndexState {
        schema_version: version,
        snapshot: Some(SnapshotState {
            coverage: repository.coverage()?,
            generation: repository.generation,
            identity: repository.identity,
            lexical: repository.lexical,
            vectors: true,
            graph,
            edges,
            summaries,
            directories: u64::try_from(directories)?,
            chunks: u64::try_from(counts.try_get::<_, i64>(0)?)?,
            chunk_files: u64::try_from(counts.try_get::<_, i64>(1)?)?,
            file_chunks: u64::try_from(file_chunks)?,
            commits,
            files,
        }),
    }))
}
