use std::{
    error::Error,
    fs::OpenOptions,
    io::{self, Read},
    path::Path,
};

#[cfg(unix)]
use postgres::config::Host;
use postgres::{Config, NoTls};
use rusqlite::{Connection, OpenFlags, TransactionBehavior};
use serde::Serialize;

const SCHEMA_VERSION: i32 = 1;
const SQLITE_APPLICATION_ID: i32 = i32::from_be_bytes(*b"CIRS");
const POSTGRES_FORMAT_ID: &str = "cidx-rust";
const POSTGRES_MIGRATION_LOCK: i64 = i64::from_be_bytes(*b"CIDXRUST");

const SQLITE_MIGRATION: &str = include_str!("../migrations/0001_index_metadata.sqlite.sql");
const POSTGRES_MIGRATION: &str = include_str!("../migrations/0001_index_metadata.pg.sql");

#[derive(Serialize)]
pub(super) struct InitReport {
    backend: &'static str,
    schema_version: i32,
}

#[derive(PartialEq, Eq)]
enum SqliteState {
    Empty,
    Current,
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
        check_version("SQLite", version)?;
        return Ok(SqliteState::Current);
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

pub(super) fn init_sqlite(path: &Path) -> Result<InitReport, Box<dyn Error>> {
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
    let mut connection = Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_CREATE | flags,
    )?;
    let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
    if sqlite_state(&transaction)? == SqliteState::Empty {
        transaction.execute_batch(SQLITE_MIGRATION)?;
        if sqlite_state(&transaction)? != SqliteState::Current {
            return Err(io::Error::other("SQLite migration did not set index metadata").into());
        }
    }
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

pub(super) fn init_postgres(connection: &str) -> Result<InitReport, Box<dyn Error>> {
    let config: Config = connection
        .parse()
        .map_err(|_| io::Error::other("invalid PostgreSQL connection settings"))?;
    if !uses_unix_sockets(&config) {
        return Err(io::Error::other(
            "PostgreSQL initialization requires an explicit Unix socket directory",
        )
        .into());
    }
    let mut client = config.connect(NoTls).map_err(|_| {
        io::Error::other("could not connect to PostgreSQL through the local socket")
    })?;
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
        transaction.batch_execute(POSTGRES_MIGRATION)?;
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
    check_version("PostgreSQL", metadata.try_get(1)?)?;
    transaction.commit()?;

    Ok(InitReport {
        backend: "postgres",
        schema_version: SCHEMA_VERSION,
    })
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
