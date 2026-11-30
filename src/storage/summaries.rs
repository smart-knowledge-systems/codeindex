//! Directory summaries: rebuilt inside each snapshot write and read without a model.

#[cfg(any(feature = "inference", test))]
use std::collections::BTreeSet;
use std::{collections::BTreeMap, error::Error, io};

use rusqlite::{Connection, OpenFlags, OptionalExtension};

use super::{
    POSTGRES_FORMAT_ID, SqliteState, Target, check_sqlite_header, check_version, postgres_config,
    sqlite_state,
};
#[cfg(any(feature = "inference", test))]
use crate::summaries::NamedChunk;

/// The schema that added directory summaries.
pub(super) const SUMMARY_SCHEMA_VERSION: i32 = 6;

/// Chunks that can name something in a summary: declarations, and Markdown windows that may be
/// sections, of files the snapshot stores.
#[cfg(any(feature = "inference", test))]
const NAMED_CHUNKS: &str = "e.kind = 'chunk' AND (e.symbol IS NOT NULL
     OR lower(e.key) LIKE '%.md' OR lower(e.key) LIKE '%.mdx')";

/// Why the summaries of a root cannot be read.
#[derive(Debug)]
pub(crate) enum SummaryFailure {
    MissingSnapshot,
    /// The snapshot was written before directory summaries.
    SummariesRequired,
}

impl std::fmt::Display for SummaryFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::MissingSnapshot => "no snapshot for the selected directory. Run cidx index first",
            Self::SummariesRequired => {
                "the index has no directory summaries. Run cidx update, which builds them from the stored files without re-embedding, or cidx index"
            }
        })
    }
}

impl Error for SummaryFailure {}

/// A root's directory summaries and stored files from one consistent snapshot.
pub(crate) struct StoredSummaries {
    /// The snapshot generation the summaries belong to.
    #[cfg_attr(
        not(any(feature = "inference", test)),
        expect(dead_code, reason = "only search compares it with another read")
    )]
    pub(crate) generation: i64,
    pub(crate) directories: BTreeMap<String, String>,
    pub(crate) files: Vec<String>,
}

/// Reads `root`'s summaries without creating or upgrading an index.
pub(crate) fn read_summaries(
    target: Target<'_>,
    root: &str,
) -> Result<StoredSummaries, Box<dyn Error>> {
    read(target, root, true)
}

pub(crate) fn read_directory_summaries(
    target: Target<'_>,
    root: &str,
) -> Result<BTreeMap<String, String>, Box<dyn Error>> {
    Ok(read(target, root, false)?.directories)
}

fn read(
    target: Target<'_>,
    root: &str,
    include_files: bool,
) -> Result<StoredSummaries, Box<dyn Error>> {
    match target {
        Target::Sqlite(path) => read_sqlite(path, root, include_files),
        Target::Postgres(connection) => read_postgres(connection, root, include_files),
    }
}

/// Fails unless the root has a snapshot whose last write recorded summaries.
pub(super) fn require_summaries(
    version: i32,
    summaries: Option<bool>,
) -> Result<(), SummaryFailure> {
    match summaries {
        None => Err(SummaryFailure::MissingSnapshot),
        Some(true) if version >= SUMMARY_SCHEMA_VERSION => Ok(()),
        Some(_) => Err(SummaryFailure::SummariesRequired),
    }
}

/// The SQLite `summaries` flag, or false before the schema that added it.
pub(super) fn summaries_column(version: i32) -> &'static str {
    if version < SUMMARY_SCHEMA_VERSION {
        "0 <> 0"
    } else {
        "summaries"
    }
}

fn read_sqlite(
    path: &std::path::Path,
    root: &str,
    include_files: bool,
) -> Result<StoredSummaries, Box<dyn Error>> {
    let path = super::resolve_sqlite_search_path(path)?;
    if !path.try_exists()? {
        return Err(SummaryFailure::MissingSnapshot.into());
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
        SqliteState::Empty => return Err(SummaryFailure::MissingSnapshot.into()),
        SqliteState::Owned(version) => version,
    };
    if version > super::SCHEMA_VERSION {
        check_version("SQLite", version)?;
    }
    if version < 2 {
        return Err(SummaryFailure::MissingSnapshot.into());
    }
    let generation = if version >= 4 { "generation" } else { "0" };
    let row: Option<(bool, i64)> = transaction
        .query_row(
            &format!(
                "SELECT {}, {generation} FROM repositories WHERE root = ?1",
                summaries_column(version)
            ),
            [root],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?;
    require_summaries(version, row.map(|(summaries, _)| summaries))?;
    let directories = transaction
        .prepare("SELECT path, summary FROM directories WHERE root = ?1")?
        .query_map([root], |row| Ok((row.get(0)?, row.get(1)?)))?
        .collect::<Result<_, _>>()?;
    let files = if include_files {
        let mut files: Vec<String> = transaction
            .prepare("SELECT path FROM files WHERE root = ?1")?
            .query_map([root], |row| row.get(0))?
            .collect::<Result<_, _>>()?;
        files.sort_unstable();
        files
    } else {
        Vec::new()
    };
    Ok(StoredSummaries {
        generation: row.map_or(0, |(_, generation)| generation),
        directories,
        files,
    })
}

fn read_postgres(
    connection: &str,
    root: &str,
    include_files: bool,
) -> Result<StoredSummaries, Box<dyn Error>> {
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
        return Err(SummaryFailure::MissingSnapshot.into());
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
    if version > super::SCHEMA_VERSION {
        check_version("PostgreSQL", version)?;
    }
    if version < 2 {
        return Err(SummaryFailure::MissingSnapshot.into());
    }
    let generation = if version >= 4 {
        "generation"
    } else {
        "0::bigint"
    };
    let summaries = if version < SUMMARY_SCHEMA_VERSION {
        "false"
    } else {
        "summaries"
    };
    let row = transaction.query_opt(
        &format!("SELECT {summaries}, {generation} FROM cidx_rust.repositories WHERE root = $1"),
        &[&root],
    )?;
    let row: Option<(bool, i64)> = row
        .map(|row| Ok::<_, postgres::Error>((row.try_get(0)?, row.try_get(1)?)))
        .transpose()?;
    require_summaries(version, row.map(|(summaries, _)| summaries))?;
    let directories = transaction
        .query(
            "SELECT path, summary FROM cidx_rust.directories WHERE root = $1",
            &[&root],
        )?
        .iter()
        .map(|row| Ok((row.try_get(0)?, row.try_get(1)?)))
        .collect::<Result<_, postgres::Error>>()?;
    let files = if include_files {
        let mut files: Vec<String> = transaction
            .query("SELECT path FROM cidx_rust.files WHERE root = $1", &[&root])?
            .iter()
            .map(|row| row.try_get(0))
            .collect::<Result<_, _>>()?;
        files.sort_unstable();
        files
    } else {
        Vec::new()
    };
    transaction.commit()?;
    Ok(StoredSummaries {
        generation: row.map_or(0, |(_, generation)| generation),
        directories,
        files,
    })
}

/// Summaries of the root's snapshot as the write leaves it, from its stored files and their
/// named chunks.
#[cfg(any(feature = "inference", test))]
pub(super) fn plan_sqlite(
    transaction: &Connection,
    root: &str,
) -> Result<BTreeMap<String, String>, Box<dyn Error>> {
    let files: BTreeSet<String> = transaction
        .prepare("SELECT path FROM files WHERE root = ?1")?
        .query_map([root], |row| row.get(0))?
        .collect::<Result<_, _>>()?;
    let chunks: Vec<NamedChunk> = transaction
        .prepare(&format!(
            "SELECT e.key, e.ordinal, e.symbol, e.title FROM embeddings e
             JOIN files f ON f.root = e.root AND f.path = e.key
             WHERE e.root = ?1 AND {NAMED_CHUNKS}"
        ))?
        .query_map([root], |row| {
            Ok(NamedChunk {
                path: row.get(0)?,
                ordinal: row.get(1)?,
                symbol: row.get(2)?,
                title: row.get(3)?,
            })
        })?
        .collect::<Result<_, _>>()?;
    Ok(crate::summaries::build(&files, &chunks))
}

#[cfg(any(feature = "inference", test))]
pub(super) fn write_sqlite(
    transaction: &Connection,
    root: &str,
    summaries: &BTreeMap<String, String>,
) -> Result<(), Box<dyn Error>> {
    transaction.execute("DELETE FROM directories WHERE root = ?1", [root])?;
    let mut insert =
        transaction.prepare("INSERT INTO directories (root, path, summary) VALUES (?1, ?2, ?3)")?;
    for (path, summary) in summaries {
        insert.execute(rusqlite::params![root, path, summary])?;
    }
    Ok(())
}

#[cfg(any(feature = "inference", test))]
pub(super) fn plan_postgres(
    transaction: &mut postgres::Transaction<'_>,
    root: &str,
) -> Result<BTreeMap<String, String>, Box<dyn Error>> {
    let files: BTreeSet<String> = transaction
        .query("SELECT path FROM cidx_rust.files WHERE root = $1", &[&root])?
        .iter()
        .map(|row| row.try_get(0))
        .collect::<Result<_, _>>()?;
    let chunks: Vec<NamedChunk> = transaction
        .query(
            &format!(
                "SELECT e.key, e.ordinal, e.symbol, e.title FROM cidx_rust.embeddings e
                 JOIN cidx_rust.files f ON f.root = e.root AND f.path = e.key
                 WHERE e.root = $1 AND {NAMED_CHUNKS}"
            ),
            &[&root],
        )?
        .iter()
        .map(|row| {
            Ok(NamedChunk {
                path: row.try_get(0)?,
                ordinal: row.try_get(1)?,
                symbol: row.try_get(2)?,
                title: row.try_get(3)?,
            })
        })
        .collect::<Result<_, postgres::Error>>()?;
    Ok(crate::summaries::build(&files, &chunks))
}

#[cfg(any(feature = "inference", test))]
pub(super) fn write_postgres(
    transaction: &mut postgres::Transaction<'_>,
    root: &str,
    summaries: &BTreeMap<String, String>,
) -> Result<(), Box<dyn Error>> {
    transaction.execute(
        "DELETE FROM cidx_rust.directories WHERE root = $1",
        &[&root],
    )?;
    let rows: Vec<(&String, &String)> = summaries.iter().collect();
    for batch in rows.chunks(super::graph::POSTGRES_BATCH) {
        let paths: Vec<&str> = batch.iter().map(|(path, _)| path.as_str()).collect();
        let texts: Vec<&str> = batch.iter().map(|(_, text)| text.as_str()).collect();
        transaction.execute(
            "INSERT INTO cidx_rust.directories (root, path, summary)
             SELECT $1, * FROM unnest($2::text[], $3::text[])",
            &[&root, &paths, &texts],
        )?;
    }
    Ok(())
}
