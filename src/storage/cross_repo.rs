use std::{collections::BTreeSet, error::Error};

use postgres::IsolationLevel;
use rusqlite::OptionalExtension;

use crate::{
    cross_repo::{Declaration, Reference},
    graph::{EdgeKind, query::QueryError},
    location::Location,
};

use super::{
    SqliteState, Target, connect_postgres, open_existing_sqlite, registry, require_current_version,
    sqlite_state,
};

pub(crate) struct Inventory {
    pub(crate) declarations: Vec<Declaration>,
    pub(crate) references: Vec<Reference>,
    pub(crate) incomplete_graph_repos: Vec<String>,
}

#[derive(Clone, Copy)]
pub(crate) struct SourceRoot<'a> {
    pub(crate) root: &'a str,
    pub(crate) host: &'a str,
    pub(crate) in_project: bool,
}

pub(crate) fn invalid_source_root() -> QueryError {
    QueryError("repoPath must resolve to the project root or a locally registered root".into())
}

impl SourceRoot<'_> {
    fn require_access(self, owner: Option<&str>) -> Result<(), QueryError> {
        if owner.map_or(self.in_project, |owner| owner == self.host) {
            Ok(())
        } else {
            Err(invalid_source_root())
        }
    }
}

fn graph_registry_sql(version: i32, schema: &str, checkout: [&str; 3], source: &str) -> String {
    let selected = registry::selected_registry_sql(version, schema, checkout);
    format!(
        "{selected}, graph_roots AS (
             SELECT name, CASE WHEN root = {source} THEN root ELSE snapshot_root END AS root
             FROM selected
         )"
    )
}

fn declaration_sql(registry: &str, schema: &str, symbols: &str) -> String {
    format!(
        "{registry}
         SELECT DISTINCT e.symbol, rr.name, e.key
         FROM graph_roots rr
         JOIN {schema}embeddings e ON e.root = rr.root
         WHERE e.kind = 'chunk' AND e.symbol IN ({symbols})"
    )
}

fn reference_sql(
    registry: &str,
    schema: &str,
    symbol: &str,
    root: &str,
    backslash: &str,
) -> String {
    let terminal = format!("rtrim(e.target, '/:.' || {backslash})");
    let declaration_match = |symbol: &str| {
        format!(
            "CASE WHEN e.kind = 'import' THEN {symbol} != '*' AND (
                e.qualifier = {symbol} OR (
                    {symbol} != '' AND substr({terminal}, length({terminal}) - length({symbol}) + 1) = {symbol}
                    AND {symbol} = replace(replace(replace(replace({symbol}, '/', ''), ':', ''), '.', ''), {backslash}, '')
                    AND (length({terminal}) = length({symbol}) OR (
                        length({terminal}) > length({symbol})
                        AND substr({terminal}, length({terminal}) - length({symbol}), 1)
                            IN ('/', ':', '.', {backslash})
                    ))
                )
            ) ELSE e.target = {symbol} END"
        )
    };
    let cross_declaration = declaration_match("d.symbol");
    let symbol_match = declaration_match(symbol);
    let cross_candidate = "e.resolution IN ('name', 'unresolved')
        AND (e.kind != 'import' OR substr(e.target, 1, 1) NOT IN ('.', '/'))";
    format!(
        "{registry}
         SELECT DISTINCT rr.name, e.from_path, e.line, e.kind, e.target, e.qualifier,
                         e.to_path, e.resolution IN ('name', 'unresolved')
         FROM graph_roots rr
         JOIN {schema}repositories r ON r.root = rr.root
         JOIN {schema}edges e ON e.root = rr.root
         WHERE r.graph
           AND ({root} IS NULL OR rr.root = {root})
           AND (({cross_candidate}) OR ({symbol} IS NOT NULL AND e.to_path IS NOT NULL))
           AND CASE WHEN {symbol} IS NULL THEN EXISTS (
               SELECT 1 FROM {schema}embeddings d
               JOIN graph_roots other ON other.root = d.root
               WHERE d.root != e.root AND d.kind = 'chunk' AND d.symbol IS NOT NULL
                 AND {cross_declaration}
           ) ELSE {symbol_match} OR (e.kind = 'import' AND EXISTS (
               SELECT 1 FROM {schema}embeddings d
               WHERE d.root = e.root AND d.kind = 'chunk' AND d.key = e.to_path
                 AND d.symbol = {symbol}
           )) END"
    )
}

fn incomplete_sql(registry: &str, schema: &str, root: &str) -> String {
    format!(
        "{registry}
         SELECT rr.name FROM graph_roots rr
         JOIN {schema}repositories r ON rr.root = r.root
         WHERE NOT r.graph AND ({root} IS NULL OR rr.root = {root})"
    )
}

fn declaration_symbols<'a>(
    references: &'a [Reference],
    symbol: Option<&'a str>,
) -> BTreeSet<&'a str> {
    match symbol {
        Some(symbol) => BTreeSet::from([symbol]),
        None => references
            .iter()
            .filter(|reference| reference.name_only)
            .flat_map(|reference| reference.symbols().into_iter().flatten())
            .collect(),
    }
}

pub(crate) fn inventory(
    target: Target<'_>,
    project: Option<&Location>,
    symbol: Option<&str>,
    source: Option<SourceRoot<'_>>,
) -> Result<Inventory, Box<dyn Error>> {
    let source_root = source.map(|source| source.root);
    let checkout = project.and_then(registry::CheckoutSelection::at);
    let project_root = checkout.as_ref().map(|checkout| checkout.root);
    let identity = checkout.as_ref().map(|checkout| checkout.identity);
    let host = checkout.as_ref().map(|checkout| checkout.host.as_str());
    let (mut declarations, mut references, mut incomplete_graph_repos) = match target {
        Target::Sqlite(path) => {
            let mut connection = open_existing_sqlite(path)?;
            let tx = connection.transaction()?;
            let version = match sqlite_state(&tx)? {
                SqliteState::Empty => {
                    return Err(
                        std::io::Error::other("no cidx index in the SQLite database").into(),
                    );
                }
                SqliteState::Owned(version) => {
                    require_current_version("SQLite", version)?;
                    version
                }
            };
            let selected = graph_registry_sql(version, "", ["?1", "?2", "?3"], "?4");
            if let Some(source) = source {
                let owner: Option<String> = tx
                    .query_row(
                        "SELECT host FROM repository_registry WHERE root = ?1",
                        [source.root],
                        |row| row.get(0),
                    )
                    .optional()?;
                source.require_access(owner.as_deref())?;
            }
            let mut references =
                tx.prepare(&reference_sql(&selected, "", "?5", "?4", "char(92)"))?;
            let references = references
                .query_map([project_root, identity, host, source_root, symbol], |row| {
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
            let symbols = declaration_symbols(&references, symbol);
            let symbols = serde_json::to_string(&symbols)?;
            let mut query = tx.prepare(&declaration_sql(
                &selected,
                "",
                "SELECT value FROM json_each(?5)",
            ))?;
            let declarations = query
                .query_map(
                    [project_root, identity, host, source_root, Some(&symbols)],
                    |row| {
                        Ok(Declaration {
                            symbol: row.get(0)?,
                            repo: row.get(1)?,
                            path: row.get(2)?,
                        })
                    },
                )?
                .collect::<Result<Vec<_>, _>>()?;
            let incomplete = tx
                .prepare(&incomplete_sql(&selected, "", "?4"))?
                .query_map([project_root, identity, host, source_root], |row| {
                    row.get(0)
                })?
                .collect::<Result<Vec<_>, _>>()?;
            (declarations, references, incomplete)
        }
        Target::Postgres(connection) => {
            let mut client = connect_postgres(connection)?;
            let mut tx = client
                .build_transaction()
                .read_only(true)
                .isolation_level(IsolationLevel::RepeatableRead)
                .start()?;
            tx.batch_execute("SET LOCAL search_path = pg_catalog")?;
            let version = registry::pg_version(&mut tx)?
                .ok_or_else(|| std::io::Error::other("no cidx index in the PostgreSQL database"))?;
            require_current_version("PostgreSQL", version)?;
            let selected = graph_registry_sql(
                version,
                "cidx_rust.",
                ["$1::text", "$2::text", "$3::text"],
                "$4::text",
            );
            if let Some(source) = source {
                let owner = tx.query_opt(
                    "SELECT host FROM cidx_rust.repository_registry WHERE root = $1",
                    &[&source.root],
                )?;
                source.require_access(owner.as_ref().map(|row| row.try_get(0)).transpose()?)?;
            }
            let references = tx
                .query(
                    &reference_sql(&selected, "cidx_rust.", "$5::text", "$4::text", "chr(92)"),
                    &[&project_root, &identity, &host, &source_root, &symbol],
                )?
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
            let symbols: Vec<_> = declaration_symbols(&references, symbol)
                .into_iter()
                .collect();
            let declarations = tx
                .query(
                    &declaration_sql(&selected, "cidx_rust.", "SELECT unnest($5::text[])"),
                    &[&project_root, &identity, &host, &source_root, &symbols],
                )?
                .iter()
                .map(|row| {
                    Ok(Declaration {
                        symbol: row.try_get(0)?,
                        repo: row.try_get(1)?,
                        path: row.try_get(2)?,
                    })
                })
                .collect::<Result<Vec<_>, postgres::Error>>()?;
            let incomplete = tx
                .query(
                    &incomplete_sql(&selected, "cidx_rust.", "$4::text"),
                    &[&project_root, &identity, &host, &source_root],
                )?
                .iter()
                .map(|row| row.try_get(0))
                .collect::<Result<Vec<_>, postgres::Error>>()?;
            (declarations, references, incomplete)
        }
    };
    declarations.sort_unstable();
    references.sort_unstable();
    incomplete_graph_repos.sort_unstable();
    Ok(Inventory {
        declarations,
        references,
        incomplete_graph_repos,
    })
}
