use std::error::Error;

use postgres::IsolationLevel;
use rusqlite::{Connection, OpenFlags};

use crate::{
    cross_repo::{Declaration, Reference},
    graph::EdgeKind,
};

use super::{
    SCHEMA_VERSION, SqliteState, Target, check_sqlite_header, check_version, connect_postgres,
    registry, resolve_sqlite_search_path, sqlite_state,
};

fn declaration_sql(schema: &str, symbol: &str) -> String {
    format!(
        "SELECT DISTINCT e.symbol, rr.name, e.key
         FROM {schema}repository_registry rr
         JOIN {schema}embeddings e ON e.root = rr.root
         WHERE e.kind = 'chunk' AND e.symbol IS NOT NULL
           AND ({symbol} IS NULL OR e.symbol = {symbol})"
    )
}

fn reference_sql(schema: &str, symbol: &str) -> String {
    format!(
        "SELECT DISTINCT rr.name, e.from_path, e.line, e.kind, e.target, e.qualifier,
                         CASE WHEN {symbol} IS NOT NULL THEN e.to_path END,
                         e.resolution IN ('name', 'unresolved')
         FROM {schema}repository_registry rr
         JOIN {schema}repositories r ON r.root = rr.root
         JOIN {schema}edges e ON e.root = rr.root
         WHERE r.graph AND (e.kind = 'import' OR {symbol} IS NULL OR e.target = {symbol})
           AND ({symbol} IS NOT NULL OR e.resolution IN ('name', 'unresolved'))"
    )
}

pub(crate) fn inventory(
    target: Target<'_>,
    symbol: Option<&str>,
) -> Result<(Vec<Declaration>, Vec<Reference>), Box<dyn Error>> {
    let (mut declarations, mut references) = match target {
        Target::Sqlite(path) => {
            let path = resolve_sqlite_search_path(path)?;
            if !path.try_exists()? {
                return Ok(Default::default());
            }
            check_sqlite_header(&path)?;
            let mut connection = Connection::open_with_flags(
                path,
                OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NOFOLLOW,
            )?;
            connection.pragma_update(None, "trusted_schema", false)?;
            let tx = connection.transaction()?;
            match sqlite_state(&tx)? {
                SqliteState::Empty => return Ok(Default::default()),
                SqliteState::Owned(version) if version < SCHEMA_VERSION => {
                    return Ok(Default::default());
                }
                SqliteState::Owned(version) => check_version("SQLite", version)?,
            }
            let mut declarations = tx.prepare(&declaration_sql("", "?1"))?;
            let declarations = declarations
                .query_map([symbol], |row| {
                    Ok(Declaration {
                        symbol: row.get(0)?,
                        repo: row.get(1)?,
                        path: row.get(2)?,
                    })
                })?
                .collect::<Result<Vec<_>, _>>()?;
            let mut references = tx.prepare(&reference_sql("", "?1"))?;
            let references = references
                .query_map([symbol], |row| {
                    let kind: String = row.get(3)?;
                    Ok(Reference {
                        repo: row.get(0)?,
                        path: row.get(1)?,
                        line: row.get(2)?,
                        kind: EdgeKind::parse(&kind).ok_or(rusqlite::Error::InvalidQuery)?,
                        target: row.get(4)?,
                        qualifier: row.get(5)?,
                        local_path: row.get(6)?,
                        name_only: row.get(7)?,
                    })
                })?
                .collect::<Result<Vec<_>, _>>()?;
            (declarations, references)
        }
        Target::Postgres(connection) => {
            let mut client = connect_postgres(connection)?;
            let mut tx = client
                .build_transaction()
                .read_only(true)
                .isolation_level(IsolationLevel::RepeatableRead)
                .start()?;
            tx.batch_execute("SET LOCAL search_path = pg_catalog")?;
            let Some(version) = registry::pg_version(&mut tx)? else {
                return Ok(Default::default());
            };
            if version < SCHEMA_VERSION {
                return Ok(Default::default());
            }
            check_version("PostgreSQL", version)?;
            let declarations = tx
                .query(&declaration_sql("cidx_rust.", "$1::text"), &[&symbol])?
                .iter()
                .map(|row| {
                    Ok(Declaration {
                        symbol: row.try_get(0)?,
                        repo: row.try_get(1)?,
                        path: row.try_get(2)?,
                    })
                })
                .collect::<Result<Vec<_>, postgres::Error>>()?;
            let references = tx
                .query(&reference_sql("cidx_rust.", "$1::text"), &[&symbol])?
                .iter()
                .map(|row| {
                    let kind = EdgeKind::parse(row.try_get(3)?)
                        .ok_or_else(|| std::io::Error::other("invalid stored edge kind"))?;
                    Ok::<_, Box<dyn Error>>(Reference {
                        repo: row.try_get(0)?,
                        path: row.try_get(1)?,
                        line: u32::try_from(row.try_get::<_, i64>(2)?)?,
                        kind,
                        target: row.try_get(4)?,
                        qualifier: row.try_get(5)?,
                        local_path: row.try_get(6)?,
                        name_only: row.try_get(7)?,
                    })
                })
                .collect::<Result<Vec<_>, _>>()?;
            (declarations, references)
        }
    };
    declarations.sort_unstable();
    references.sort_unstable();
    Ok((declarations, references))
}
