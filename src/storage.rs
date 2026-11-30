#[cfg(any(feature = "inference", test))]
mod search;
#[cfg(any(feature = "inference", test))]
pub(crate) use search::{CandidateQuery, SnapshotReader};
#[cfg(feature = "inference")]
pub(crate) use search::{read_postgres, read_sqlite, resolve_sqlite_search_path};

use std::{
    error::Error,
    fs::OpenOptions,
    io::{self, Read},
    path::Path,
};

#[cfg(unix)]
use postgres::config::Host;
use postgres::{Client, Config, NoTls};
use rusqlite::{Connection, OpenFlags, TransactionBehavior};
use serde::Serialize;

const SCHEMA_VERSION: i32 = 3;
const SQLITE_APPLICATION_ID: i32 = i32::from_be_bytes(*b"CIRS");
const POSTGRES_FORMAT_ID: &str = "cidx-rust";
const POSTGRES_MIGRATION_LOCK: i64 = i64::from_be_bytes(*b"CIDXRUST");

const SQLITE_METADATA_MIGRATION: &str =
    include_str!("../migrations/0001_index_metadata.sqlite.sql");
const SQLITE_EMBEDDINGS_MIGRATION: &str = include_str!("../migrations/0002_embeddings.sqlite.sql");
const SQLITE_LEXICAL_MIGRATION: &str = include_str!("../migrations/0003_lexical.sqlite.sql");
const POSTGRES_METADATA_MIGRATION: &str = include_str!("../migrations/0001_index_metadata.pg.sql");
const POSTGRES_EMBEDDINGS_MIGRATION: &str = include_str!("../migrations/0002_embeddings.pg.sql");
const POSTGRES_LEXICAL_MIGRATION: &str = include_str!("../migrations/0003_lexical.pg.sql");

#[derive(Serialize)]
pub(super) struct InitReport {
    backend: &'static str,
    schema_version: i32,
}

#[cfg(any(feature = "inference", test))]
pub(super) struct IndexIdentity {
    pub(super) backend: String,
    pub(super) fingerprint: String,
    pub(super) dimensions: usize,
    /// Where the loaded model came from, for diagnostics. It takes no part in matching.
    pub(super) source: String,
}

/// Whether a write may replace a repository's stored model identity.
#[cfg(any(feature = "inference", test))]
#[derive(Clone, Copy, PartialEq)]
pub(crate) enum ModelPolicy {
    RequireMatch,
    Replace,
}

#[cfg(any(feature = "inference", test))]
impl ModelPolicy {
    fn repository_conflict(self) -> &'static str {
        match self {
            Self::RequireMatch => "DO NOTHING",
            Self::Replace => {
                "DO UPDATE SET backend = excluded.backend, fingerprint = excluded.fingerprint,
                 dimensions = excluded.dimensions"
            }
        }
    }
}

#[cfg(any(feature = "inference", test))]
pub(super) struct IndexedEmbedding {
    pub(super) kind: &'static str,
    pub(super) key: String,
    pub(super) ordinal: usize,
    pub(super) title: String,
    pub(super) start_line: Option<usize>,
    pub(super) end_line: Option<usize>,
    pub(super) symbol: Option<String>,
    pub(super) content: String,
    pub(super) embedding: Vec<f32>,
}

#[cfg(any(feature = "inference", test))]
impl IndexedEmbedding {
    /// Terms from the path, declaration and title, which outrank body terms.
    fn name_terms(&self) -> Vec<String> {
        let path = (self.kind == "chunk").then_some(self.key.as_str());
        [path, self.symbol.as_deref(), Some(self.title.as_str())]
            .into_iter()
            .flatten()
            .flat_map(crate::lexical::terms)
            .collect()
    }

    fn body_terms(&self) -> Vec<String> {
        crate::lexical::terms(&self.content)
    }

    /// Name and body terms within the shared limits, names first, so SQLite and PostgreSQL
    /// index the same terms.
    fn keyword_terms(&self) -> (Vec<String>, Vec<String>) {
        let mut budget = (MAX_INDEXED_TERMS, MAX_INDEXED_TERM_BYTES);
        let mut fits = |term: &String| {
            let fit = budget.0 > 0 && term.len() < budget.1;
            if fit {
                budget = (budget.0 - 1, budget.1 - term.len() - 1);
            }
            fit
        };
        let names = self
            .name_terms()
            .into_iter()
            .take_while(&mut fits)
            .collect();
        let body = self
            .body_terms()
            .into_iter()
            .take_while(&mut fits)
            .collect();
        (names, body)
    }
}

/// PostgreSQL's highest tsvector position. Both backends keep at most this many terms per chunk.
#[cfg(any(feature = "inference", test))]
const MAX_INDEXED_TERMS: usize = TSVECTOR_MAX_POSITION;
/// Keeps a chunk's term text, with separators, well under PostgreSQL's 1 MiB tsvector limit.
#[cfg(any(feature = "inference", test))]
const MAX_INDEXED_TERM_BYTES: usize = 512 * 1024;

/// One FTS5 token per indexed root. Matching it keeps keyword lookups inside the root through
/// the full-text index, while the UNINDEXED `root` column stays the exact filter.
#[cfg(any(feature = "inference", test))]
fn keyword_scope(root: &str) -> String {
    use sha2::{Digest, Sha256};
    format!("root{:x}", Sha256::digest(root.as_bytes()))
}

#[cfg(any(feature = "inference", test))]
const TSVECTOR_MAX_POSITION: usize = 16_383;
#[cfg(any(feature = "inference", test))]
const TSVECTOR_MAX_POSITIONS_PER_LEXEME: usize = 255;

/// Builds tsvector input text directly so PostgreSQL's parser cannot re-split code terms.
#[cfg(any(feature = "inference", test))]
fn tsvector_literal(names: &[String], body: &[String]) -> String {
    let mut positions: std::collections::BTreeMap<&str, Vec<String>> =
        std::collections::BTreeMap::new();
    let labelled = names
        .iter()
        .map(|term| (term, "A"))
        .chain(body.iter().map(|term| (term, "")));
    for (index, (term, label)) in labelled.enumerate().take(TSVECTOR_MAX_POSITION) {
        let entry = positions.entry(term).or_default();
        if entry.len() < TSVECTOR_MAX_POSITIONS_PER_LEXEME {
            entry.push(format!("{}{label}", index + 1));
        }
    }
    positions
        .into_iter()
        .map(|(term, positions)| {
            let escaped = term.replace('\\', "\\\\").replace('\'', "''");
            format!("'{escaped}':{}", positions.join(","))
        })
        .collect::<Vec<_>>()
        .join(" ")
}

#[cfg(any(feature = "inference", test))]
impl IndexIdentity {
    fn validate(&self, rows: &[IndexedEmbedding]) -> io::Result<i32> {
        if !(1..=16_000).contains(&self.dimensions) {
            return Err(io::Error::other(
                "embedding dimensions must be in 1..=16000",
            ));
        }
        if rows.iter().any(|row| {
            row.embedding.len() != self.dimensions
                || row.embedding.iter().any(|value| !value.is_finite())
        }) {
            return Err(io::Error::other("invalid embedding width or component"));
        }
        i32::try_from(self.dimensions).map_err(io::Error::other)
    }

    fn require_match(
        &self,
        stored: (&str, &str, i32),
        dimensions: i32,
    ) -> Result<(), crate::retrieval::SearchFailure> {
        if stored == (&self.backend, &self.fingerprint, dimensions) {
            return Ok(());
        }
        Err(crate::retrieval::SearchFailure::ModelMismatch(
            self.source.clone(),
        ))
    }
}

enum SqliteState {
    Empty,
    Owned(i32),
}

fn check_version(backend: &str, version: i32) -> io::Result<()> {
    if version == SCHEMA_VERSION {
        return Ok(());
    }
    Err(io::Error::other(format!(
        "unsupported cidx {backend} schema version {version} (expected {SCHEMA_VERSION})"
    )))
}

fn sqlite_state(connection: &Connection) -> Result<SqliteState, Box<dyn Error>> {
    let id: i32 = connection.pragma_query_value(None, "application_id", |row| row.get(0))?;
    let version: i32 = connection.pragma_query_value(None, "user_version", |row| row.get(0))?;
    if id == SQLITE_APPLICATION_ID {
        return Ok(SqliteState::Owned(version));
    }
    if id == 0 && version == 0 {
        let pages: i64 = connection.pragma_query_value(None, "page_count", |row| row.get(0))?;
        let has_schema: bool =
            connection.query_row("SELECT EXISTS (SELECT 1 FROM sqlite_schema)", [], |row| {
                row.get(0)
            })?;
        if pages <= 1 && !has_schema {
            return Ok(SqliteState::Empty);
        }
    }
    Err(io::Error::other("SQLite database does not belong to cidx").into())
}

fn check_sqlite_header(path: &Path) -> io::Result<()> {
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    let file = match options.open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error),
    };
    if !file.metadata()?.is_file() {
        return Err(io::Error::other("SQLite index path must be a regular file"));
    }
    let mut header = Vec::new();
    file.take(100).read_to_end(&mut header)?;
    // Inspect the application ID before SQLite can attempt journal recovery.
    if header.is_empty()
        || (header.starts_with(b"SQLite format 3\0")
            && header.get(68..72) == Some(&SQLITE_APPLICATION_ID.to_be_bytes()))
    {
        return Ok(());
    }
    Err(io::Error::other("SQLite database does not belong to cidx"))
}

fn open_sqlite(path: &Path) -> Result<Connection, Box<dyn Error>> {
    let path = std::path::absolute(path)?;
    let name = path
        .file_name()
        .ok_or_else(|| io::Error::other("SQLite index path must name a file"))?;
    let parent = path
        .parent()
        .ok_or_else(|| io::Error::other("SQLite index path must have a parent directory"))?;
    // SQLite's no-follow flag may reject ancestors such as the macOS /var alias.
    let path = parent.canonicalize()?.join(name);
    check_sqlite_header(&path)?;
    let flags = OpenFlags::SQLITE_OPEN_NOFOLLOW | OpenFlags::SQLITE_OPEN_NO_MUTEX;
    let connection = Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_CREATE | flags,
    )?;
    connection.pragma_update(None, "foreign_keys", true)?;
    Ok(connection)
}

fn migrate_sqlite(transaction: &Connection) -> Result<(), Box<dyn Error>> {
    match sqlite_state(transaction)? {
        SqliteState::Empty => transaction.execute_batch(
            &[
                SQLITE_METADATA_MIGRATION,
                SQLITE_EMBEDDINGS_MIGRATION,
                SQLITE_LEXICAL_MIGRATION,
            ]
            .concat(),
        )?,
        SqliteState::Owned(1) => transaction
            .execute_batch(&[SQLITE_EMBEDDINGS_MIGRATION, SQLITE_LEXICAL_MIGRATION].concat())?,
        SqliteState::Owned(2) => transaction.execute_batch(SQLITE_LEXICAL_MIGRATION)?,
        SqliteState::Owned(version) => check_version("SQLite", version)?,
    }
    match sqlite_state(transaction)? {
        SqliteState::Empty => {
            return Err(io::Error::other("SQLite migration lost index metadata").into());
        }
        SqliteState::Owned(version) => check_version("SQLite", version)?,
    }
    transaction
        .prepare(
            "SELECT r.backend, r.fingerprint, r.dimensions, r.lexical, e.kind, e.key,
                    e.ordinal, e.title, e.start_line, e.end_line, e.symbol, e.content,
                    e.embedding, t.names, t.body, t.scope
             FROM repositories r JOIN embeddings e ON e.root = r.root
             JOIN embedding_terms t ON (t.root, t.kind, t.key, t.ordinal)
                 = (e.root, e.kind, e.key, e.ordinal) LIMIT 0",
        )
        .map_err(|_| io::Error::other("incomplete SQLite snapshot schema"))?;
    Ok(())
}

pub(super) fn init_sqlite(path: &Path) -> Result<InitReport, Box<dyn Error>> {
    let mut connection = open_sqlite(path)?;
    let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
    migrate_sqlite(&transaction)?;
    transaction.commit()?;
    Ok(InitReport {
        backend: "sqlite",
        schema_version: SCHEMA_VERSION,
    })
}

#[cfg(unix)]
fn uses_unix_sockets(config: &Config) -> bool {
    !config.get_hosts().is_empty()
        && config
            .get_hosts()
            .iter()
            .all(|host| matches!(host, Host::Unix(path) if path.is_absolute()))
        && config.get_hostaddrs().is_empty()
}

#[cfg(not(unix))]
fn uses_unix_sockets(_: &Config) -> bool {
    false
}

fn postgres_config(connection: &str) -> Result<Config, Box<dyn Error>> {
    let config: Config = connection
        .parse()
        .map_err(|_| io::Error::other("invalid PostgreSQL connection settings"))?;
    if !uses_unix_sockets(&config) {
        return Err(io::Error::other(
            "PostgreSQL index requires an explicit Unix socket directory",
        )
        .into());
    }
    Ok(config)
}

fn connect_postgres(connection: &str) -> Result<Client, Box<dyn Error>> {
    let client = postgres_config(connection)?.connect(NoTls).map_err(|_| {
        io::Error::other("could not connect to PostgreSQL through the local socket")
    })?;
    Ok(client)
}

fn migrate_postgres(client: &mut Client) -> Result<(), Box<dyn Error>> {
    let mut transaction = client.transaction()?;
    transaction.batch_execute("SET LOCAL search_path = pg_catalog")?;
    transaction.query_one(
        "SELECT pg_catalog.pg_advisory_xact_lock($1)",
        &[&POSTGRES_MIGRATION_LOCK],
    )?;

    let exists: bool = transaction
        .query_one(
            "SELECT EXISTS (SELECT 1 FROM pg_catalog.pg_namespace WHERE nspname = 'cidx_rust')",
            &[],
        )?
        .try_get(0)?;
    if !exists {
        transaction.batch_execute(POSTGRES_METADATA_MIGRATION)?;
    }
    let metadata = transaction
        .query_one(
            "SELECT format_id, schema_version FROM cidx_rust.index_metadata WHERE singleton",
            &[],
        )
        .map_err(|_| io::Error::other("invalid cidx PostgreSQL index metadata"))?;
    let format_id: &str = metadata.try_get(0)?;
    if format_id != POSTGRES_FORMAT_ID {
        return Err(io::Error::other("PostgreSQL schema does not belong to cidx").into());
    }
    let version: i32 = metadata.try_get(1)?;
    let pending: &[(&str, &str)] = match version {
        1 => &[
            ("embeddings", POSTGRES_EMBEDDINGS_MIGRATION),
            ("keyword search", POSTGRES_LEXICAL_MIGRATION),
        ],
        2 => &[("keyword search", POSTGRES_LEXICAL_MIGRATION)],
        version => {
            check_version("PostgreSQL", version)?;
            &[]
        }
    };
    for (purpose, migration) in pending {
        transaction.batch_execute(migration).map_err(|error| {
            let message = error
                .as_db_error()
                .map_or("migration failed", |db| db.message());
            io::Error::other(format!(
                "could not migrate the PostgreSQL index to {purpose}: {message}"
            ))
        })?;
    }
    transaction
        .prepare(
            "SELECT r.backend, r.fingerprint, r.dimensions, r.lexical, e.kind, e.key,
                    e.ordinal, e.title, e.start_line, e.end_line, e.symbol, e.content,
                    e.terms, e.embedding
             FROM cidx_rust.repositories r JOIN cidx_rust.embeddings e ON e.root = r.root LIMIT 0",
        )
        .map_err(|_| io::Error::other("incomplete PostgreSQL snapshot schema"))?;
    transaction.commit()?;
    Ok(())
}

pub(super) fn init_postgres(connection: &str) -> Result<InitReport, Box<dyn Error>> {
    migrate_postgres(&mut connect_postgres(connection)?)?;
    Ok(InitReport {
        backend: "postgres",
        schema_version: SCHEMA_VERSION,
    })
}

/// Reads the stored identity without writing so a mismatch fails before any embedding work.
#[cfg(any(feature = "inference", test))]
pub(super) fn check_sqlite_model(
    path: &Path,
    root: &str,
    identity: &IndexIdentity,
    policy: ModelPolicy,
) -> Result<(), Box<dyn Error>> {
    use rusqlite::OptionalExtension;

    if policy == ModelPolicy::Replace {
        return Ok(());
    }
    let dimensions = identity.validate(&[])?;
    let path = search::resolve_sqlite_search_path(path)?;
    if !path.try_exists()? {
        return Ok(());
    }
    check_sqlite_header(&path)?;
    let connection = Connection::open_with_flags(
        &path,
        OpenFlags::SQLITE_OPEN_READ_ONLY
            | OpenFlags::SQLITE_OPEN_NOFOLLOW
            | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )?;
    connection.pragma_update(None, "trusted_schema", false)?;
    let stored: Option<(String, String, i32)> = match sqlite_state(&connection)? {
        SqliteState::Empty | SqliteState::Owned(1) => None,
        SqliteState::Owned(version) => {
            // Version 2 has the same identity columns and upgrades when the snapshot is written.
            if version != 2 {
                check_version("SQLite", version)?;
            }
            connection
                .query_row(
                    "SELECT backend, fingerprint, dimensions FROM repositories WHERE root = ?1",
                    [root],
                    |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
                )
                .optional()?
        }
    };
    if let Some((backend, fingerprint, width)) = stored {
        identity.require_match((&backend, &fingerprint, width), dimensions)?;
    }
    Ok(())
}

/// Reads the stored identity without writing so a mismatch fails before any embedding work.
#[cfg(feature = "inference")]
pub(super) fn check_postgres_model(
    connection: &str,
    root: &str,
    identity: &IndexIdentity,
    policy: ModelPolicy,
) -> Result<(), Box<dyn Error>> {
    if policy == ModelPolicy::Replace {
        return Ok(());
    }
    let dimensions = identity.validate(&[])?;
    let mut client = connect_postgres(connection)?;
    let mut transaction = client.build_transaction().read_only(true).start()?;
    transaction.batch_execute("SET LOCAL search_path = pg_catalog")?;
    let exists: bool = transaction
        .query_one(
            "SELECT pg_catalog.to_regclass('cidx_rust.repositories') IS NOT NULL",
            &[],
        )?
        .try_get(0)?;
    let stored = if exists {
        transaction.query_opt(
            "SELECT backend, fingerprint, dimensions FROM cidx_rust.repositories WHERE root = $1",
            &[&root],
        )?
    } else {
        None
    };
    if let Some(stored) = stored {
        identity.require_match(
            (stored.try_get(0)?, stored.try_get(1)?, stored.try_get(2)?),
            dimensions,
        )?;
    }
    transaction.commit()?;
    Ok(())
}

#[cfg(any(feature = "inference", test))]
pub(super) fn write_sqlite(
    path: &Path,
    root: &str,
    identity: &IndexIdentity,
    policy: ModelPolicy,
    rows: &[IndexedEmbedding],
    validate_root: impl FnOnce() -> io::Result<()>,
) -> Result<(), Box<dyn Error>> {
    let dimensions = identity.validate(rows)?;
    let mut connection = open_sqlite(path)?;
    let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
    migrate_sqlite(&transaction)?;
    transaction.execute(
        &format!(
            "INSERT INTO repositories (root, backend, fingerprint, dimensions)
             VALUES (?1, ?2, ?3, ?4) ON CONFLICT (root) {}",
            policy.repository_conflict()
        ),
        rusqlite::params![root, identity.backend, identity.fingerprint, dimensions],
    )?;
    let (backend, fingerprint, width): (String, String, i32) = transaction.query_row(
        "SELECT backend, fingerprint, dimensions FROM repositories WHERE root = ?1",
        [root],
        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
    )?;
    identity.require_match((&backend, &fingerprint, width), dimensions)?;
    transaction.execute(
        "UPDATE repositories SET lexical = 1 WHERE root = ?1",
        [root],
    )?;
    let scope = keyword_scope(root);
    transaction.execute(
        "DELETE FROM embedding_terms WHERE embedding_terms MATCH ?1 AND root = ?2",
        rusqlite::params![format!("scope : \"{scope}\""), root],
    )?;
    transaction.execute("DELETE FROM embeddings WHERE root = ?1", [root])?;
    {
        let mut insert = transaction.prepare(
            "INSERT INTO embeddings
             (root, kind, key, ordinal, title, start_line, end_line, symbol, content, embedding)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
        )?;
        let mut insert_terms = transaction.prepare(
            "INSERT INTO embedding_terms (names, body, scope, root, kind, key, ordinal)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
        )?;
        for row in rows {
            let bytes: Vec<u8> = row
                .embedding
                .iter()
                .flat_map(|value| value.to_le_bytes())
                .collect();
            let ordinal = i64::try_from(row.ordinal)?;
            insert.execute(rusqlite::params![
                root,
                row.kind,
                row.key,
                ordinal,
                row.title,
                row.start_line.map(i64::try_from).transpose()?,
                row.end_line.map(i64::try_from).transpose()?,
                row.symbol,
                row.content,
                bytes,
            ])?;
            let (names, body) = row.keyword_terms();
            insert_terms.execute(rusqlite::params![
                names.join(" "),
                body.join(" "),
                scope,
                root,
                row.kind,
                row.key,
                ordinal,
            ])?;
        }
    }
    validate_root()?;
    transaction.commit()?;
    Ok(())
}

#[cfg(any(feature = "inference", test))]
pub(super) fn write_postgres(
    connection: &str,
    root: &str,
    identity: &IndexIdentity,
    policy: ModelPolicy,
    rows: &[IndexedEmbedding],
    validate_root: impl FnOnce() -> io::Result<()>,
) -> Result<(), Box<dyn Error>> {
    let dimensions = identity.validate(rows)?;
    let mut client = connect_postgres(connection)?;
    migrate_postgres(&mut client)?;
    let mut transaction = client.transaction()?;
    transaction.batch_execute("SET LOCAL search_path = pg_catalog")?;
    transaction.execute(
        &format!(
            "INSERT INTO cidx_rust.repositories (root, backend, fingerprint, dimensions)
             VALUES ($1, $2, $3, $4) ON CONFLICT (root) {}",
            policy.repository_conflict()
        ),
        &[&root, &identity.backend, &identity.fingerprint, &dimensions],
    )?;
    // Serialize identity checks and snapshot replacement for the same root.
    let stored = transaction.query_one(
        "SELECT backend, fingerprint, dimensions FROM cidx_rust.repositories
         WHERE root = $1 FOR UPDATE",
        &[&root],
    )?;
    identity.require_match(
        (stored.try_get(0)?, stored.try_get(1)?, stored.try_get(2)?),
        dimensions,
    )?;
    transaction.execute(
        "UPDATE cidx_rust.repositories SET lexical = true WHERE root = $1",
        &[&root],
    )?;
    transaction.execute("DELETE FROM cidx_rust.embeddings WHERE root = $1", &[&root])?;
    let insert = transaction.prepare(
        "INSERT INTO cidx_rust.embeddings
         (root, kind, key, ordinal, title, start_line, end_line, symbol, content, terms, embedding)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10::text::tsvector,
                 $11::text::public.vector)",
    )?;
    for row in rows {
        let components: Vec<_> = row.embedding.iter().map(f32::to_string).collect();
        let vector = format!("[{}]", components.join(","));
        let (names, body) = row.keyword_terms();
        transaction.execute(
            &insert,
            &[
                &root,
                &row.kind,
                &row.key,
                &i64::try_from(row.ordinal)?,
                &row.title,
                &row.start_line.map(i64::try_from).transpose()?,
                &row.end_line.map(i64::try_from).transpose()?,
                &row.symbol,
                &row.content,
                &tsvector_literal(&names, &body),
                &vector,
            ],
        )?;
    }
    validate_root()?;
    transaction.commit()?;
    Ok(())
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::{fs, os::unix::fs::symlink};

    #[test]
    fn resolves_parent_aliases_but_refuses_a_final_symlink() {
        let scratch = tempfile::tempdir().unwrap();
        let physical = scratch.path().join("physical");
        let alias = scratch.path().join("alias");
        fs::create_dir(&physical).unwrap();
        symlink(&physical, &alias).unwrap();

        init_sqlite(&alias.join("index.db")).unwrap();
        assert!(physical.join("index.db").is_file());

        symlink("index.db", alias.join("link.db")).unwrap();
        assert!(init_sqlite(&alias.join("link.db")).is_err());
    }
}

#[cfg(test)]
mod snapshot_tests {
    use super::*;

    #[test]
    fn writes_weighted_tsvector_text_without_reparsing_terms() {
        let terms = |items: &[&str]| {
            items
                .iter()
                .map(|item| (*item).to_owned())
                .collect::<Vec<_>>()
        };
        assert_eq!(
            tsvector_literal(&terms(&["src", "it's"]), &terms(&["a\\b", "src"])),
            "'a\\\\b':3 'it''s':2A 'src':1A,4"
        );
        let repeated = terms(&["x"; TSVECTOR_MAX_POSITION + 10]);
        let literal = tsvector_literal(&[], &repeated);
        assert_eq!(
            literal.split(',').count(),
            TSVECTOR_MAX_POSITIONS_PER_LEXEME
        );
        let distinct: Vec<String> = (0..TSVECTOR_MAX_POSITION + 10)
            .map(|index| format!("t{index}"))
            .collect();
        let literal = tsvector_literal(&[], &distinct);
        assert_eq!(literal.split(' ').count(), TSVECTOR_MAX_POSITION);
        assert!(literal.contains(&format!(":{TSVECTOR_MAX_POSITION}")));
        assert!(tsvector_literal(&[], &[]).is_empty());
    }

    #[test]
    fn caps_indexed_terms_by_count_and_bytes_with_names_first() {
        let row = |title: &str, content: String| IndexedEmbedding {
            kind: "chunk",
            key: "a.rs".into(),
            ordinal: 0,
            title: title.into(),
            start_line: Some(1),
            end_line: Some(1),
            symbol: None,
            content,
            embedding: vec![1.0],
        };
        let many = (0..MAX_INDEXED_TERMS + 10)
            .map(|index| format!("t{index}"))
            .collect::<Vec<_>>()
            .join(" ");
        let (names, body) = row("title", many).keyword_terms();
        assert_eq!(names, ["rs", "title"]);
        assert_eq!(names.len() + body.len(), MAX_INDEXED_TERMS);
        assert_eq!(body[0], "t0");

        let long_terms = format!("{} ", "x".repeat(60)).repeat(MAX_INDEXED_TERMS);
        let (names, body) = row("title", long_terms).keyword_terms();
        let bytes: usize = names.iter().chain(&body).map(|term| term.len() + 1).sum();
        assert!(bytes <= MAX_INDEXED_TERM_BYTES);
        assert!(body.len() < MAX_INDEXED_TERMS - names.len());
    }

    #[test]
    fn upgrades_metadata_and_preserves_snapshots_after_rejected_updates() {
        let scratch = tempfile::tempdir().unwrap();
        let path = scratch.path().join("index.db");
        let connection = Connection::open(&path).unwrap();
        connection.execute_batch(SQLITE_METADATA_MIGRATION).unwrap();
        drop(connection);

        let mut identity = IndexIdentity {
            backend: "fixture".into(),
            fingerprint: "first".into(),
            dimensions: 2,
            source: "fixture".into(),
        };
        let row = |title: &str, embedding| IndexedEmbedding {
            kind: "chunk",
            key: "src/main.rs".into(),
            ordinal: 0,
            title: title.into(),
            start_line: Some(1),
            end_line: Some(2),
            symbol: None,
            content: String::new(),
            embedding,
        };
        let root = "/fixture";
        write_sqlite(
            &path,
            root,
            &identity,
            ModelPolicy::RequireMatch,
            &[row("first", vec![0.5, -1.0])],
            || Ok(()),
        )
        .unwrap();
        identity.fingerprint = "second".into();
        assert!(
            write_sqlite(
                &path,
                root,
                &identity,
                ModelPolicy::RequireMatch,
                &[],
                || Ok(())
            )
            .is_err()
        );
        identity.fingerprint = "first".into();
        assert!(
            write_sqlite(
                &path,
                root,
                &identity,
                ModelPolicy::RequireMatch,
                &[row("bad", vec![f32::NAN, 0.0])],
                || Ok(())
            )
            .is_err()
        );
        assert!(
            write_sqlite(
                &path,
                root,
                &identity,
                ModelPolicy::RequireMatch,
                &[row("stale", vec![1.0, 0.0])],
                || {
                    Err(io::Error::other(
                        "repository directory changed during the scan",
                    ))
                }
            )
            .is_err()
        );
        let duplicate_key = [row("second", vec![1.0, 0.0]), row("third", vec![0.0, 1.0])];
        assert!(
            write_sqlite(
                &path,
                root,
                &identity,
                ModelPolicy::RequireMatch,
                &duplicate_key,
                || Ok(())
            )
            .is_err()
        );

        let connection = Connection::open(&path).unwrap();
        let embedding: (String, Vec<u8>) = connection
            .query_row("SELECT title, embedding FROM embeddings", [], |result| {
                Ok((result.get(0)?, result.get(1)?))
            })
            .unwrap();
        assert_eq!(
            embedding,
            (
                "first".into(),
                [0.5_f32.to_le_bytes(), (-1.0_f32).to_le_bytes()].concat()
            )
        );
        let version: i32 = connection
            .pragma_query_value(None, "user_version", |result| result.get(0))
            .unwrap();
        assert_eq!(version, SCHEMA_VERSION);

        write_sqlite(
            &path,
            root,
            &identity,
            ModelPolicy::RequireMatch,
            &[row("second", vec![1.0, 0.0])],
            || Ok(()),
        )
        .unwrap();
        let title: String = connection
            .query_row("SELECT title FROM embeddings", [], |result| result.get(0))
            .unwrap();
        assert_eq!(title, "second");

        identity.fingerprint = "replacement".into();
        identity.dimensions = 3;
        let replacement = [row("replaced", vec![0.0, 0.0, 1.0])];
        assert!(
            write_sqlite(
                &path,
                root,
                &identity,
                ModelPolicy::RequireMatch,
                &replacement,
                || Ok(())
            )
            .is_err()
        );
        write_sqlite(
            &path,
            root,
            &identity,
            ModelPolicy::Replace,
            &replacement,
            || Ok(()),
        )
        .unwrap();
        let stored: (String, i32, String, i64) = connection
            .query_row(
                "SELECT r.fingerprint, r.dimensions, e.title, count(*) OVER ()
                 FROM repositories r JOIN embeddings e ON e.root = r.root",
                [],
                |result| {
                    Ok((
                        result.get(0)?,
                        result.get(1)?,
                        result.get(2)?,
                        result.get(3)?,
                    ))
                },
            )
            .unwrap();
        assert_eq!(stored, ("replacement".into(), 3, "replaced".into(), 1));
    }

    #[test]
    fn checks_the_stored_model_without_writing() {
        let scratch = tempfile::tempdir().unwrap();
        let path = scratch.path().join("index.db");
        let mut identity = IndexIdentity {
            backend: "fixture".into(),
            fingerprint: "stored".into(),
            dimensions: 2,
            source: "fixture".into(),
        };
        let root = "/fixture";
        check_sqlite_model(&path, root, &identity, ModelPolicy::RequireMatch).unwrap();
        assert!(!path.exists());
        init_sqlite(&path).unwrap();
        check_sqlite_model(&path, root, &identity, ModelPolicy::RequireMatch).unwrap();
        write_sqlite(
            &path,
            root,
            &identity,
            ModelPolicy::RequireMatch,
            &[],
            || Ok(()),
        )
        .unwrap();

        identity.fingerprint = "loaded".into();
        let mismatch =
            check_sqlite_model(&path, root, &identity, ModelPolicy::RequireMatch).unwrap_err();
        assert!(matches!(
            mismatch.downcast_ref(),
            Some(crate::retrieval::SearchFailure::ModelMismatch(_))
        ));
        check_sqlite_model(&path, root, &identity, ModelPolicy::Replace).unwrap();
        check_sqlite_model(&path, "/other", &identity, ModelPolicy::RequireMatch).unwrap();
    }
}
