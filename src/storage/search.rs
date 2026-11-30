use std::{
    error::Error,
    io,
    path::{Path, PathBuf},
};

use rusqlite::{Connection, OpenFlags, OptionalExtension, auto_extension::RawAutoExtension, ffi};

use crate::retrieval::{SearchFailure, SearchHit};

use super::{IndexIdentity, SqliteState, check_sqlite_header, check_version, sqlite_state};

// Put invalid cosine distances first so a bad stored vector fails the search.
const SQLITE_SEARCH: &str = "
    WITH scores AS (
        SELECT key, title, start_line, end_line, ordinal,
               1.0 - vec_distance_cosine(embedding, ?2) AS score
        FROM embeddings WHERE root = ?1 AND kind = 'chunk'
    ), ranked AS (
        SELECT key, title, start_line, end_line, score,
               row_number() OVER (PARTITION BY key ORDER BY score DESC NULLS FIRST, ordinal) AS rank
        FROM scores
    )
    SELECT key, title, start_line, end_line, score FROM ranked WHERE rank = 1
    ORDER BY score DESC NULLS FIRST, key COLLATE BINARY LIMIT ?3
";

#[cfg(feature = "inference")]
const POSTGRES_SEARCH: &str = "
    WITH scores AS (
        SELECT key, title, start_line, end_line, ordinal,
               1.0 - (embedding OPERATOR(public.<=>) $2::text::public.vector) AS score
        FROM cidx_rust.embeddings WHERE root = $1 AND kind = 'chunk'
    ), ranked AS (
        SELECT key, title, start_line, end_line, score,
               row_number() OVER (PARTITION BY key ORDER BY score DESC NULLS FIRST, ordinal) AS rank
        FROM scores
    )
    SELECT key, title, start_line, end_line, score FROM ranked WHERE rank = 1
    ORDER BY score DESC NULLS FIRST, key COLLATE \"C\" LIMIT $3
";

fn validate_query(
    identity: &IndexIdentity,
    query: &[f32],
    limit: usize,
) -> Result<(i32, i64), Box<dyn Error>> {
    let dimensions = identity.validate(&[])?;
    if query.len() != identity.dimensions
        || query.iter().any(|value| !value.is_finite())
        || query.iter().all(|value| *value == 0.0)
    {
        return Err(io::Error::other("invalid query embedding").into());
    }
    let limit = i64::try_from(limit)?
        .checked_add(1)
        .ok_or_else(|| io::Error::other("invalid search limit"))?;
    Ok((dimensions, limit))
}

fn hit(
    path: String,
    title: String,
    start_line: i64,
    end_line: i64,
    score: Option<f64>,
) -> Result<SearchHit, Box<dyn Error>> {
    let score = score
        .filter(|score| score.is_finite())
        .ok_or_else(|| io::Error::other("index contains an invalid chunk embedding"))?;
    if start_line < 1 || end_line < start_line {
        return Err(io::Error::other("index contains an invalid source citation").into());
    }
    Ok(SearchHit {
        path,
        title,
        start_line: start_line.try_into()?,
        end_line: end_line.try_into()?,
        score: score.clamp(-1.0, 1.0),
    })
}

pub(crate) fn resolve_sqlite_search_path(path: &Path) -> io::Result<PathBuf> {
    let path = std::path::absolute(path)?;
    let name = path
        .file_name()
        .ok_or_else(|| io::Error::other("SQLite index path must name a file"))?;
    // Canonicalize only the parent so SQLite can still refuse a final symlink.
    let parent = path
        .parent()
        .ok_or_else(|| io::Error::other("SQLite index path must have a parent directory"))?;
    Ok(parent.canonicalize()?.join(name))
}

fn open_sqlite_reader(path: &Path) -> Result<Connection, Box<dyn Error>> {
    if resolve_sqlite_search_path(path).ok().as_deref() != Some(path) {
        return Err(SearchFailure::IndexUnavailable.into());
    }
    check_sqlite_header(path)?;
    let flags = OpenFlags::SQLITE_OPEN_READ_ONLY
        | OpenFlags::SQLITE_OPEN_NOFOLLOW
        | OpenFlags::SQLITE_OPEN_NO_MUTEX;
    let connection = Connection::open_with_flags(path, flags).map_err(|error| {
        if error.sqlite_error_code() == Some(rusqlite::ErrorCode::CannotOpen) {
            SearchFailure::IndexUnavailable.into()
        } else {
            Box::<dyn Error>::from(error)
        }
    })?;
    connection.pragma_update(None, "trusted_schema", false)?;
    Ok(connection)
}

fn enable_sqlite_vec(connection: &Connection) -> io::Result<()> {
    let mut error_message = std::ptr::null_mut();
    // The static sqlite-vec build uses the extension ABI and calls SQLite directly.
    let result = unsafe {
        let init: RawAutoExtension = std::mem::transmute(sqlite_vec::sqlite3_vec_init as *const ());
        let result = init(connection.handle(), &mut error_message, std::ptr::null());
        ffi::sqlite3_free(error_message.cast());
        result
    };
    if result == ffi::SQLITE_OK {
        Ok(())
    } else {
        Err(io::Error::other(
            "could not initialize SQLite vector search",
        ))
    }
}

fn check_sqlite_snapshot(
    transaction: &Connection,
    root: &str,
    identity: &IndexIdentity,
    dimensions: i32,
) -> Result<(), Box<dyn Error>> {
    match sqlite_state(transaction)? {
        SqliteState::Owned(version) => check_version("SQLite", version)?,
        SqliteState::Empty => return Err(SearchFailure::MissingSnapshot.into()),
    }
    let (backend, fingerprint, width): (String, String, i32) = transaction
        .query_row(
            "SELECT backend, fingerprint, dimensions FROM repositories WHERE root = ?1",
            [root],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .optional()?
        .ok_or(SearchFailure::MissingSnapshot)?;
    identity.require_match((&backend, &fingerprint, width), dimensions)?;
    Ok(())
}

pub(crate) fn indexed_sqlite(
    path: &Path,
    root: &str,
    identity: &IndexIdentity,
) -> Result<Vec<String>, Box<dyn Error>> {
    let mut connection = open_sqlite_reader(path)?;
    let transaction = connection.transaction()?;
    check_sqlite_snapshot(&transaction, root, identity, identity.validate(&[])?)?;
    let mut statement = transaction
        .prepare("SELECT DISTINCT key FROM embeddings WHERE root = ?1 AND kind = 'chunk'")?;
    Ok(statement
        .query_map([root], |row| row.get(0))?
        .collect::<Result<_, _>>()?)
}

pub(crate) fn search_sqlite(
    path: &Path,
    root: &str,
    identity: &IndexIdentity,
    query: &[f32],
    limit: usize,
) -> Result<Vec<SearchHit>, Box<dyn Error>> {
    let (dimensions, limit) = validate_query(identity, query, limit)?;
    let mut connection = open_sqlite_reader(path)?;
    enable_sqlite_vec(&connection)?;
    let transaction = connection.transaction()?;
    check_sqlite_snapshot(&transaction, root, identity, dimensions)?;
    let query: Vec<u8> = query.iter().flat_map(|value| value.to_le_bytes()).collect();
    let mut statement = transaction.prepare(SQLITE_SEARCH)?;
    let mut rows = statement.query(rusqlite::params![root, query, limit])?;
    let mut hits = Vec::new();
    while let Some(row) = rows.next()? {
        hits.push(hit(
            row.get(0)?,
            row.get(1)?,
            row.get(2)?,
            row.get(3)?,
            row.get(4)?,
        )?);
    }
    Ok(hits)
}

#[cfg(feature = "inference")]
fn open_postgres_reader(connection: &str) -> Result<postgres::Client, Box<dyn Error>> {
    let mut config = super::postgres_config(connection)?;
    config.connect_timeout(std::time::Duration::from_secs(5));
    Ok(config
        .connect(postgres::NoTls)
        .map_err(|_| SearchFailure::IndexUnavailable)?)
}

#[cfg(feature = "inference")]
fn postgres_snapshot<'a>(
    client: &'a mut postgres::Client,
    root: &str,
    identity: &IndexIdentity,
    dimensions: i32,
) -> Result<postgres::Transaction<'a>, Box<dyn Error>> {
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
    let metadata = transaction
        .query_opt(
            "SELECT format_id, schema_version FROM cidx_rust.index_metadata WHERE singleton",
            &[],
        )
        .map_err(|_| SearchFailure::IndexUnavailable)?
        .ok_or(SearchFailure::MissingSnapshot)?;
    if metadata.try_get::<_, &str>(0)? != super::POSTGRES_FORMAT_ID {
        return Err(io::Error::other("PostgreSQL schema does not belong to cidx").into());
    }
    check_version("PostgreSQL", metadata.try_get(1)?)?;
    let stored = transaction
        .query_opt(
            "SELECT backend, fingerprint, dimensions FROM cidx_rust.repositories WHERE root = $1",
            &[&root],
        )?
        .ok_or(SearchFailure::MissingSnapshot)?;
    identity.require_match(
        (stored.try_get(0)?, stored.try_get(1)?, stored.try_get(2)?),
        dimensions,
    )?;
    Ok(transaction)
}

#[cfg(feature = "inference")]
pub(crate) fn indexed_postgres(
    connection: &str,
    root: &str,
    identity: &IndexIdentity,
) -> Result<Vec<String>, Box<dyn Error>> {
    let mut client = open_postgres_reader(connection)?;
    let mut transaction = postgres_snapshot(&mut client, root, identity, identity.validate(&[])?)?;
    Ok(transaction
        .query(
            "SELECT DISTINCT key FROM cidx_rust.embeddings WHERE root = $1 AND kind = 'chunk'",
            &[&root],
        )?
        .iter()
        .map(|row| row.try_get(0))
        .collect::<Result<_, _>>()?)
}

#[cfg(feature = "inference")]
pub(crate) fn search_postgres(
    connection: &str,
    root: &str,
    identity: &IndexIdentity,
    query: &[f32],
    limit: usize,
) -> Result<Vec<SearchHit>, Box<dyn Error>> {
    let (dimensions, limit) = validate_query(identity, query, limit)?;
    let mut client = open_postgres_reader(connection)?;
    let mut transaction = postgres_snapshot(&mut client, root, identity, dimensions)?;
    let components: Vec<_> = query.iter().map(f32::to_string).collect();
    let query = format!("[{}]", components.join(","));
    transaction
        .query(POSTGRES_SEARCH, &[&root, &query, &limit])?
        .into_iter()
        .map(|row| {
            hit(
                row.try_get(0)?,
                row.try_get(1)?,
                row.try_get(2)?,
                row.try_get(3)?,
                row.try_get(4)?,
            )
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::storage::{IndexedEmbedding, ModelPolicy, init_sqlite, write_sqlite};

    #[test]
    fn scopes_results_and_selects_the_strongest_citation_per_file() {
        let scratch = tempfile::tempdir().unwrap();
        let path = resolve_sqlite_search_path(&scratch.path().join("index.db")).unwrap();
        let mut model = IndexIdentity {
            backend: "fixture".into(),
            fingerprint: "one".into(),
            dimensions: 2,
            source: "fixture".into(),
        };
        let root = "/fixture";
        let query = [1.0, 0.0];
        let chunk = |key: &str, ordinal, title: &str, embedding| IndexedEmbedding {
            kind: "chunk",
            key: key.into(),
            ordinal,
            title: title.into(),
            start_line: Some(ordinal + 1),
            end_line: Some(ordinal + 1),
            embedding,
        };
        assert!(search_sqlite(&path, root, &model, &query, 1).is_err());
        assert!(!path.exists());
        init_sqlite(&path).unwrap();
        let missing = search_sqlite(&path, root, &model, &query, 1).err().unwrap();
        assert!(matches!(
            missing.downcast_ref::<SearchFailure>(),
            Some(SearchFailure::MissingSnapshot)
        ));
        let commit = IndexedEmbedding {
            kind: "commit",
            start_line: None,
            end_line: None,
            ..chunk("commit", 0, "ignored", vec![1.0, 0.0])
        };
        write_sqlite(
            &path,
            root,
            &model,
            ModelPolicy::RequireMatch,
            &[
                chunk("b.rs", 0, "b", vec![1.0, 0.0]),
                chunk("a.rs", 0, "weaker", vec![0.0, 1.0]),
                chunk("a.rs", 1, "strongest", vec![1.0, 0.0]),
                chunk("a.rs", 2, "tied later", vec![1.0, 0.0]),
                chunk("d.rs", 0, "d", vec![-1.0, 0.0]),
                commit,
            ],
            || Ok(()),
        )
        .unwrap();
        write_sqlite(
            &path,
            "/other",
            &model,
            ModelPolicy::RequireMatch,
            &[chunk("0.rs", 0, "ignored", vec![1.0, 0.0])],
            || Ok(()),
        )
        .unwrap();
        let mut indexed = indexed_sqlite(&path, root, &model).unwrap();
        indexed.sort();
        assert_eq!(indexed, ["a.rs", "b.rs", "d.rs"]);
        let hits = search_sqlite(&path, root, &model, &query, 1).unwrap();
        assert_eq!(hits.len(), 2);
        assert_eq!(hits[0].path, "a.rs");
        assert_eq!(hits[0].title, "strongest");
        assert_eq!((hits[0].start_line, hits[0].end_line), (2, 2));
        assert!((hits[0].score - 1.0).abs() < f64::EPSILON);
        assert_eq!(hits[1].path, "b.rs");
        model.fingerprint = "two".into();
        let mismatch = search_sqlite(&path, root, &model, &query, 1).err().unwrap();
        assert!(matches!(
            mismatch.downcast_ref::<SearchFailure>(),
            Some(SearchFailure::ModelMismatch(source)) if source == "fixture"
        ));
    }
}
