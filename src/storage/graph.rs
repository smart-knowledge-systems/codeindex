//! Stored edges and file ranks: rebuilt inside each snapshot write and read without a model.

#[cfg(any(feature = "inference", test))]
use std::collections::BTreeSet;
use std::{collections::BTreeMap, error::Error, io};

use rusqlite::{Connection, OpenFlags};
use serde::Serialize;

use super::{
    POSTGRES_FORMAT_ID, SqliteState, Target, check_sqlite_header, check_version, postgres_config,
    sqlite_state,
};
use crate::graph::{Edge, EdgeKind, Reference, Resolution};

/// The schema whose edges hold everything resolution needs. An older graph counts as incomplete,
/// so the next update reads every file's references again.
pub(super) const GRAPH_SCHEMA_VERSION: i32 = 10;
const EDGE_COLUMNS: &str = "from_path, kind, from_symbol, line, target, qualifier, imported,
    exported, to_path, resolution, candidates";

/// Edge rows by kind and how they resolved.
#[derive(Clone, Default, Serialize)]
pub(crate) struct EdgeCounts {
    pub(crate) imports: u64,
    pub(crate) calls: u64,
    pub(crate) inherits: u64,
    /// Rows resolved by path, module, same-file declaration or an import binding.
    pub(crate) structural: u64,
    pub(crate) name_only: u64,
    pub(crate) unresolved: u64,
}

impl EdgeCounts {
    pub(crate) fn total(&self) -> u64 {
        self.imports + self.calls + self.inherits
    }

    fn add(&mut self, kind: EdgeKind, resolution: Resolution, count: u64) {
        match kind {
            EdgeKind::Import => self.imports += count,
            EdgeKind::Call => self.calls += count,
            EdgeKind::Inherits => self.inherits += count,
        }
        match resolution {
            Resolution::Name => self.name_only += count,
            Resolution::Unresolved => self.unresolved += count,
            _ => self.structural += count,
        }
    }

    pub(crate) fn from_edges(edges: &[Edge]) -> Self {
        let mut counts = Self::default();
        for edge in edges {
            counts.add(edge.reference.kind, edge.resolution, 1);
        }
        counts
    }

    pub(crate) fn from_rows(
        rows: impl IntoIterator<Item = (String, String, i64)>,
    ) -> Result<Self, Box<dyn Error>> {
        let mut counts = Self::default();
        for (kind, resolution, count) in rows {
            counts.add(
                parse_kind(&kind)?,
                parse_resolution(&resolution)?,
                u64::try_from(count)?,
            );
        }
        Ok(counts)
    }
}

fn invalid_edge() -> io::Error {
    io::Error::other("index contains an invalid graph edge")
}

fn parse_kind(kind: &str) -> io::Result<EdgeKind> {
    EdgeKind::parse(kind).ok_or_else(invalid_edge)
}

fn parse_resolution(resolution: &str) -> io::Result<Resolution> {
    Resolution::parse(resolution).ok_or_else(invalid_edge)
}

/// One stored edge row as the backends return it.
type EdgeRow = (
    String,
    String,
    Option<String>,
    i64,
    String,
    Option<String>,
    Option<String>,
    Option<String>,
    Option<String>,
    String,
    i64,
);

fn edge_from_row(row: EdgeRow) -> Result<Edge, Box<dyn Error>> {
    let (
        from_path,
        kind,
        from_symbol,
        line,
        target,
        qualifier,
        imported,
        exported,
        to_path,
        resolution,
        candidates,
    ) = row;
    Ok(Edge {
        from_path,
        reference: Reference {
            kind: parse_kind(&kind)?,
            from_symbol,
            line: u32::try_from(line)?,
            target,
            qualifier,
            imported,
            exported,
        },
        to_path,
        resolution: parse_resolution(&resolution)?,
        candidates: u32::try_from(candidates)?,
    })
}

fn sqlite_edge_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<EdgeRow> {
    Ok((
        row.get(0)?,
        row.get(1)?,
        row.get(2)?,
        row.get(3)?,
        row.get(4)?,
        row.get(5)?,
        row.get(6)?,
        row.get(7)?,
        row.get(8)?,
        row.get(9)?,
        row.get(10)?,
    ))
}

fn postgres_edge_row(row: &postgres::Row) -> Result<EdgeRow, postgres::Error> {
    Ok((
        row.try_get(0)?,
        row.try_get(1)?,
        row.try_get(2)?,
        row.try_get(3)?,
        row.try_get(4)?,
        row.try_get(5)?,
        row.try_get(6)?,
        row.try_get(7)?,
        row.try_get(8)?,
        row.try_get(9)?,
        row.try_get(10)?,
    ))
}

/// The stored files, declarations and edges a graph rebuild starts from.
#[cfg(any(feature = "inference", test))]
pub(super) struct GraphInputs {
    pub(super) files: BTreeSet<String>,
    pub(super) declarations: Vec<(String, String)>,
    pub(super) stored: Vec<Edge>,
    pub(super) complete: bool,
}

/// The edges and ranks of a snapshot after a write, and whether every file has its edges. An
/// incomplete graph has no ranks.
#[cfg(any(feature = "inference", test))]
pub(super) struct GraphPlan {
    pub(super) edges: Vec<Edge>,
    pub(super) ranks: BTreeMap<String, f64>,
    pub(super) complete: bool,
}

/// Resolves the written files' references together with the stored references of files the
/// write keeps, so a new or removed declaration or file changes every edge it affects.
#[cfg(any(feature = "inference", test))]
pub(super) fn plan(inputs: GraphInputs, write: &super::WriteSet) -> GraphPlan {
    let replaced: BTreeSet<&str> = write
        .references
        .iter()
        .map(|(path, _)| path.as_str())
        .chain(write.files.iter().map(|file| file.path.as_str()))
        .chain(write.removed_files.iter().map(String::as_str))
        .collect();
    let kept: Vec<Edge> = if write.references_complete {
        Vec::new()
    } else {
        inputs
            .stored
            .into_iter()
            .filter(|edge| !replaced.contains(edge.from_path.as_str()))
            .collect()
    };
    let mut references = crate::graph::references_of(&kept);
    references.extend(
        write
            .references
            .iter()
            .filter(|(path, _)| inputs.files.contains(path))
            .cloned(),
    );
    references.retain(|(path, _)| inputs.files.contains(path));
    let declarations = crate::graph::Declarations::new(inputs.declarations);
    let edges = crate::graph::resolve(&inputs.files, &write.packages, &declarations, &references);
    let complete = inputs.complete || write.references_complete;
    // Ranks over a partial graph would favor whichever files happen to have edges.
    let ranks = if complete {
        crate::graph::rank_files(&inputs.files, &edges)
    } else {
        BTreeMap::new()
    };
    GraphPlan {
        edges,
        ranks,
        complete,
    }
}

/// Edge rows with an ordinal per source file, in insertion order.
#[cfg(any(feature = "inference", test))]
fn numbered(edges: &[Edge]) -> impl Iterator<Item = (i64, &Edge)> {
    let mut next: BTreeMap<&str, i64> = BTreeMap::new();
    edges.iter().map(move |edge| {
        let ordinal = next.entry(edge.from_path.as_str()).or_default();
        let current = *ordinal;
        *ordinal += 1;
        (current, edge)
    })
}

#[cfg(any(feature = "inference", test))]
pub(super) fn sqlite_inputs(
    transaction: &Connection,
    root: &str,
) -> Result<GraphInputs, Box<dyn Error>> {
    let files = transaction
        .prepare("SELECT path FROM files WHERE root = ?1")?
        .query_map([root], |row| row.get(0))?
        .collect::<Result<_, _>>()?;
    let declarations = transaction
        .prepare(
            "SELECT DISTINCT key, symbol FROM embeddings
             WHERE root = ?1 AND kind = 'chunk' AND symbol IS NOT NULL",
        )?
        .query_map([root], |row| Ok((row.get(0)?, row.get(1)?)))?
        .collect::<Result<_, _>>()?;
    let stored = transaction
        .prepare(&format!("SELECT {EDGE_COLUMNS} FROM edges WHERE root = ?1"))?
        .query_map([root], sqlite_edge_row)?
        .map(|row| edge_from_row(row?))
        .collect::<Result<_, _>>()?;
    let complete = transaction.query_row(
        "SELECT graph FROM repositories WHERE root = ?1",
        [root],
        |row| row.get(0),
    )?;
    Ok(GraphInputs {
        files,
        declarations,
        stored,
        complete,
    })
}

#[cfg(any(feature = "inference", test))]
pub(super) fn write_sqlite(
    transaction: &Connection,
    root: &str,
    plan: &GraphPlan,
) -> Result<(), Box<dyn Error>> {
    transaction.execute("DELETE FROM edges WHERE root = ?1", [root])?;
    let mut insert = transaction.prepare(&format!(
        "INSERT INTO edges (root, ordinal, {EDGE_COLUMNS})
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13)"
    ))?;
    for (ordinal, edge) in numbered(&plan.edges) {
        let reference = &edge.reference;
        insert.execute(rusqlite::params![
            root,
            ordinal,
            edge.from_path,
            reference.kind.as_str(),
            reference.from_symbol,
            i64::from(reference.line),
            reference.target,
            reference.qualifier,
            reference.imported,
            reference.exported,
            edge.to_path,
            edge.resolution.as_str(),
            i64::from(edge.candidates),
        ])?;
    }
    transaction.execute("UPDATE files SET graph_rank = NULL WHERE root = ?1", [root])?;
    let mut rank =
        transaction.prepare("UPDATE files SET graph_rank = ?3 WHERE root = ?1 AND path = ?2")?;
    for (path, score) in &plan.ranks {
        rank.execute(rusqlite::params![root, path, score])?;
    }
    Ok(())
}

#[cfg(any(feature = "inference", test))]
pub(super) fn postgres_inputs(
    transaction: &mut postgres::Transaction<'_>,
    root: &str,
) -> Result<GraphInputs, Box<dyn Error>> {
    let files = transaction
        .query("SELECT path FROM cidx_rust.files WHERE root = $1", &[&root])?
        .iter()
        .map(|row| row.try_get(0))
        .collect::<Result<_, _>>()?;
    let declarations = transaction
        .query(
            "SELECT DISTINCT key, symbol FROM cidx_rust.embeddings
             WHERE root = $1 AND kind = 'chunk' AND symbol IS NOT NULL",
            &[&root],
        )?
        .iter()
        .map(|row| Ok((row.try_get(0)?, row.try_get(1)?)))
        .collect::<Result<_, postgres::Error>>()?;
    let stored = transaction
        .query(
            &format!("SELECT {EDGE_COLUMNS} FROM cidx_rust.edges WHERE root = $1"),
            &[&root],
        )?
        .iter()
        .map(|row| edge_from_row(postgres_edge_row(row)?))
        .collect::<Result<_, _>>()?;
    let complete = transaction
        .query_one(
            "SELECT graph FROM cidx_rust.repositories WHERE root = $1",
            &[&root],
        )?
        .try_get(0)?;
    Ok(GraphInputs {
        files,
        declarations,
        stored,
        complete,
    })
}

/// Rows per statement, so one bind message stays small on large repositories.
#[cfg(any(feature = "inference", test))]
pub(super) const POSTGRES_BATCH: usize = 5_000;

#[cfg(any(feature = "inference", test))]
pub(super) fn write_postgres(
    transaction: &mut postgres::Transaction<'_>,
    root: &str,
    plan: &GraphPlan,
) -> Result<(), Box<dyn Error>> {
    transaction.execute("DELETE FROM cidx_rust.edges WHERE root = $1", &[&root])?;
    let insert = transaction.prepare(&format!(
        "INSERT INTO cidx_rust.edges (root, ordinal, {EDGE_COLUMNS})
         SELECT $1, * FROM unnest($2::bigint[], $3::text[], $4::text[], $5::text[],
             $6::bigint[], $7::text[], $8::text[], $9::text[], $10::text[], $11::text[],
             $12::text[], $13::bigint[])"
    ))?;
    let rows: Vec<(i64, &Edge)> = numbered(&plan.edges).collect();
    for batch in rows.chunks(POSTGRES_BATCH) {
        let column = |field: fn(&(i64, &Edge)) -> Option<String>| -> Vec<Option<String>> {
            batch.iter().map(field).collect()
        };
        let ordinals: Vec<i64> = batch.iter().map(|(ordinal, _)| *ordinal).collect();
        let lines: Vec<i64> = batch
            .iter()
            .map(|(_, edge)| i64::from(edge.reference.line))
            .collect();
        let candidates: Vec<i64> = batch
            .iter()
            .map(|(_, edge)| i64::from(edge.candidates))
            .collect();
        transaction.execute(
            &insert,
            &[
                &root,
                &ordinals,
                &column(|(_, edge)| Some(edge.from_path.clone())),
                &column(|(_, edge)| Some(edge.reference.kind.as_str().to_owned())),
                &column(|(_, edge)| edge.reference.from_symbol.clone()),
                &lines,
                &column(|(_, edge)| Some(edge.reference.target.clone())),
                &column(|(_, edge)| edge.reference.qualifier.clone()),
                &column(|(_, edge)| edge.reference.imported.clone()),
                &column(|(_, edge)| edge.reference.exported.clone()),
                &column(|(_, edge)| edge.to_path.clone()),
                &column(|(_, edge)| Some(edge.resolution.as_str().to_owned())),
                &candidates,
            ],
        )?;
    }
    transaction.execute(
        "UPDATE cidx_rust.files SET graph_rank = NULL WHERE root = $1",
        &[&root],
    )?;
    let ranks: Vec<(&String, &f64)> = plan.ranks.iter().collect();
    for batch in ranks.chunks(POSTGRES_BATCH) {
        let paths: Vec<&str> = batch.iter().map(|(path, _)| path.as_str()).collect();
        let scores: Vec<f64> = batch.iter().map(|(_, score)| **score).collect();
        transaction.execute(
            "UPDATE cidx_rust.files f SET graph_rank = r.rank
             FROM unnest($2::text[], $3::float8[]) AS r(path, rank)
             WHERE f.root = $1 AND f.path = r.path",
            &[&root, &paths, &scores],
        )?;
    }
    Ok(())
}

/// Why the graph of a root cannot be read.
#[derive(Debug)]
pub(crate) enum GraphFailure {
    MissingSnapshot,
    /// The snapshot was written before the graph recorded what it needs now, or an update since could not read every stored
    /// file's references from its stored content.
    GraphRequired,
}

impl std::fmt::Display for GraphFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::MissingSnapshot => "no snapshot for the selected directory. Run cidx index first",
            Self::GraphRequired => {
                "the index has no complete import and call graph. Run cidx update, which reads the references of unchanged files and re-embeds changed ones, or cidx index"
            }
        })
    }
}

impl Error for GraphFailure {}

/// A root's stored files, ranks and edges.
pub(crate) struct StoredGraph {
    /// Indexed paths and their graph ranks.
    pub(crate) files: BTreeMap<String, f64>,
    pub(crate) edges: Vec<Edge>,
}

/// Reads `root`'s graph from one consistent snapshot without creating or upgrading an index.
pub(crate) fn read_graph(target: Target<'_>, root: &str) -> Result<StoredGraph, Box<dyn Error>> {
    match target {
        Target::Sqlite(path) => read_sqlite_graph(path, root),
        Target::Postgres(connection) => read_postgres_graph(connection, root),
    }
}

fn require_graph(version: i32, graph: Option<bool>) -> Result<(), GraphFailure> {
    match graph {
        None => Err(GraphFailure::MissingSnapshot),
        Some(false) => Err(GraphFailure::GraphRequired),
        Some(true) if version < GRAPH_SCHEMA_VERSION => Err(GraphFailure::GraphRequired),
        Some(true) => Ok(()),
    }
}

fn read_sqlite_graph(path: &std::path::Path, root: &str) -> Result<StoredGraph, Box<dyn Error>> {
    use rusqlite::OptionalExtension;

    let path = super::resolve_sqlite_search_path(path)?;
    if !path.try_exists()? {
        return Err(GraphFailure::MissingSnapshot.into());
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
        SqliteState::Empty => return Err(GraphFailure::MissingSnapshot.into()),
        SqliteState::Owned(version) => version,
    };
    if version > super::SCHEMA_VERSION {
        check_version("SQLite", version)?;
    }
    let graph: Option<bool> = if version < 2 {
        None
    } else {
        let column = if version < GRAPH_SCHEMA_VERSION {
            "0"
        } else {
            "graph"
        };
        transaction
            .query_row(
                &format!("SELECT {column} FROM repositories WHERE root = ?1"),
                [root],
                |row| row.get(0),
            )
            .optional()?
    };
    require_graph(version, graph)?;
    let files = transaction
        .prepare("SELECT path, coalesce(graph_rank, 0) FROM files WHERE root = ?1")?
        .query_map([root], |row| Ok((row.get(0)?, row.get(1)?)))?
        .collect::<Result<_, _>>()?;
    let edges = transaction
        .prepare(&format!(
            "SELECT {EDGE_COLUMNS} FROM edges WHERE root = ?1 ORDER BY from_path, ordinal"
        ))?
        .query_map([root], sqlite_edge_row)?
        .map(|row| edge_from_row(row?))
        .collect::<Result<_, _>>()?;
    Ok(StoredGraph { files, edges })
}

fn read_postgres_graph(connection: &str, root: &str) -> Result<StoredGraph, Box<dyn Error>> {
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
        return Err(GraphFailure::MissingSnapshot.into());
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
    let graph = if version < GRAPH_SCHEMA_VERSION {
        let exists = version >= 2
            && transaction
                .query_one(
                    "SELECT EXISTS (SELECT 1 FROM cidx_rust.repositories WHERE root = $1)",
                    &[&root],
                )?
                .try_get(0)?;
        exists.then_some(false)
    } else {
        transaction
            .query_opt(
                "SELECT graph FROM cidx_rust.repositories WHERE root = $1",
                &[&root],
            )?
            .map(|row| row.try_get(0))
            .transpose()?
    };
    require_graph(version, graph)?;
    let files = transaction
        .query(
            "SELECT path, coalesce(graph_rank, 0) FROM cidx_rust.files WHERE root = $1",
            &[&root],
        )?
        .iter()
        .map(|row| Ok((row.try_get(0)?, row.try_get(1)?)))
        .collect::<Result<_, postgres::Error>>()?;
    let edges = transaction
        .query(
            &format!(
                "SELECT {EDGE_COLUMNS} FROM cidx_rust.edges WHERE root = $1
                 ORDER BY from_path COLLATE \"C\", ordinal"
            ),
            &[&root],
        )?
        .iter()
        .map(|row| edge_from_row(postgres_edge_row(row)?))
        .collect::<Result<_, _>>()?;
    transaction.commit()?;
    Ok(StoredGraph { files, edges })
}
