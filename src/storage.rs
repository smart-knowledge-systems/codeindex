#[cfg(any(feature = "inference", test))]
mod search;
#[cfg(any(feature = "inference", test))]
pub(crate) use search::{CandidateQuery, SnapshotReader};
#[cfg(feature = "inference")]
pub(crate) use search::{read_postgres, read_sqlite};
pub(crate) mod cross_repo;
pub(crate) mod export;
pub(crate) mod registry;
mod state;
pub(crate) use state::{
    IndexState, SnapshotState, StoredCoverage, StoredFile, StoredIdentity, read_state,
};
mod prune;
pub(crate) use prune::{PruneReport, PruneScope, RootPresence, prune};
mod graph;
#[cfg(any(feature = "inference", test))]
pub(crate) use graph::GraphFailure;
pub(crate) use graph::{EdgeCounts, StoredGraph, read_graph};
mod summaries;
#[cfg(any(feature = "inference", test))]
pub(crate) use summaries::SummaryFailure;
pub(crate) use summaries::{StoredSummaries, read_directory_summaries, read_summaries};

#[cfg(any(feature = "inference", test))]
use std::collections::HashMap;
use std::{
    error::Error,
    fs::OpenOptions,
    io::{self, Read},
    path::{Path, PathBuf},
};

#[cfg(unix)]
use postgres::config::Host;
use postgres::{Client, Config, NoTls};
use rusqlite::{Connection, OpenFlags, TransactionBehavior};
use serde::Serialize;

pub(crate) const SCHEMA_VERSION: i32 = 10;
const SQLITE_APPLICATION_ID: i32 = i32::from_be_bytes(*b"CIRS");
const POSTGRES_FORMAT_ID: &str = "cidx-rust";
const POSTGRES_MIGRATION_LOCK: i64 = i64::from_be_bytes(*b"CIDXRUST");

const SQLITE_METADATA_MIGRATION: &str =
    include_str!("../migrations/0001_index_metadata.sqlite.sql");
const SQLITE_EMBEDDINGS_MIGRATION: &str = include_str!("../migrations/0002_embeddings.sqlite.sql");
const SQLITE_LEXICAL_MIGRATION: &str = include_str!("../migrations/0003_lexical.sqlite.sql");
const SQLITE_FILE_STATE_MIGRATION: &str = include_str!("../migrations/0004_file_state.sqlite.sql");
const SQLITE_GRAPH_MIGRATION: &str = include_str!("../migrations/0005_graph.sqlite.sql");
const SQLITE_SUMMARIES_MIGRATION: &str =
    include_str!("../migrations/0006_directory_summaries.sqlite.sql");
const POSTGRES_METADATA_MIGRATION: &str = include_str!("../migrations/0001_index_metadata.pg.sql");
const POSTGRES_EMBEDDINGS_MIGRATION: &str = include_str!("../migrations/0002_embeddings.pg.sql");
const POSTGRES_LEXICAL_MIGRATION: &str = include_str!("../migrations/0003_lexical.pg.sql");
const POSTGRES_FILE_STATE_MIGRATION: &str = include_str!("../migrations/0004_file_state.pg.sql");
const POSTGRES_GRAPH_MIGRATION: &str = include_str!("../migrations/0005_graph.pg.sql");
const POSTGRES_SUMMARIES_MIGRATION: &str =
    include_str!("../migrations/0006_directory_summaries.pg.sql");

const SQLITE_REGISTRY_MIGRATION: &str =
    include_str!("../migrations/0007_repository_registry.sqlite.sql");

const POSTGRES_REGISTRY_MIGRATION: &str =
    include_str!("../migrations/0007_repository_registry.pg.sql");

const SQLITE_REPOSITORY_IDENTITY_MIGRATION: &str =
    include_str!("../migrations/0008_repository_identity.sqlite.sql");

const POSTGRES_REPOSITORY_IDENTITY_MIGRATION: &str =
    include_str!("../migrations/0008_repository_identity.pg.sql");
const SQLITE_SNAPSHOT_GENERATION_MIGRATION: &str =
    include_str!("../migrations/0009_snapshot_generation.sqlite.sql");
const POSTGRES_SNAPSHOT_GENERATION_MIGRATION: &str =
    include_str!("../migrations/0009_snapshot_generation.pg.sql");
const SQLITE_REEXPORTS_MIGRATION: &str = include_str!("../migrations/0010_reexports.sqlite.sql");
const POSTGRES_REEXPORTS_MIGRATION: &str = include_str!("../migrations/0010_reexports.pg.sql");

#[derive(Serialize)]
pub(super) struct InitReport {
    backend: &'static str,
    schema_version: i32,
}

/// Where an index lives: a SQLite file or the PostgreSQL connection settings.
#[derive(Clone, Copy)]
pub(crate) enum Target<'a> {
    Sqlite(&'a Path),
    Postgres(&'a str),
}

impl Target<'_> {
    pub(crate) fn backend(self) -> &'static str {
        match self {
            Self::Sqlite(_) => "sqlite",
            Self::Postgres(_) => "postgres",
        }
    }
}

#[cfg(any(feature = "inference", test))]
pub(super) struct IndexIdentity {
    pub(super) backend: String,
    pub(super) fingerprint: String,
    pub(super) dimensions: usize,
    /// Where the loaded model came from, for diagnostics. It takes no part in matching.
    pub(super) source: String,
    /// Set on a query model other than the configured index model. Writes ignore it.
    pub(super) pairing: Option<QueryPairing>,
}

/// A query model that searches vectors another model wrote, if it declares that model.
#[cfg(any(feature = "inference", test))]
pub(crate) struct QueryPairing {
    pub(crate) model: String,
    pub(crate) index_model: String,
    pub(crate) compatible: Vec<crate::models::CompatibleModel>,
}

/// Whether a write may replace a repository's stored model identity.
#[cfg(any(feature = "inference", test))]
#[derive(Clone, Copy, Debug, PartialEq)]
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
    /// Commit time in Unix milliseconds. Chunks have none.
    pub(super) committed_at: Option<i64>,
    pub(super) embedding: Vec<f32>,
}

/// The content a snapshot holds for one eligible file.
#[cfg(any(feature = "inference", test))]
pub(crate) struct FileState {
    pub(crate) path: String,
    pub(crate) sha256: String,
    pub(crate) chunks: usize,
}

/// What the walk saw when the snapshot was written.
#[cfg(any(feature = "inference", test))]
pub(crate) struct Coverage {
    /// HEAD when a write last left the snapshot matching every eligible file. A write that
    /// leaves files unprocessed keeps the previous value.
    pub(crate) revision: Option<String>,
    pub(crate) rules: String,
    pub(crate) rules_sha256: String,
    pub(crate) eligible_files: usize,
    pub(crate) max_tokens: usize,
}

/// One transaction's changes to a root's snapshot.
#[cfg(any(feature = "inference", test))]
pub(crate) struct WriteSet {
    /// Replaces every row of the root. Otherwise only the listed files and commits change, and
    /// the root must already hold a snapshot with coverage under the same model.
    pub(crate) full: bool,
    /// Files whose chunks `rows` replace.
    pub(crate) files: Vec<FileState>,
    pub(crate) removed_files: Vec<String>,
    pub(crate) removed_commits: Vec<String>,
    /// Chunks of `files` and commits to add.
    pub(crate) rows: Vec<IndexedEmbedding>,
    /// References of the files they name, replacing those files' stored references.
    pub(crate) references: Vec<(String, Vec<crate::graph::Reference>)>,
    /// `references` covers every file, so no stored reference is kept. Full writes need it.
    pub(crate) references_complete: bool,
    /// The packages of the walked tree. Every write resolves all references against them.
    pub(crate) packages: crate::graph::Packages,
    pub(crate) coverage: Coverage,
    /// HEAD when the write walked the tree, recorded on each file it writes.
    pub(crate) revision: Option<String>,
    /// Unix milliseconds.
    pub(crate) written_at: i64,
    /// The snapshot generation the write was planned from, 0 when the root had no snapshot. The
    /// write fails with `SnapshotChanged` when the stored generation differs. `None` skips the
    /// check.
    pub(crate) base_generation: Option<i64>,
}

#[cfg(any(feature = "inference", test))]
impl WriteSet {
    /// Keys whose rows this write deletes before inserting, by stored kind.
    fn replaced_keys(&self) -> Vec<(&'static str, &str)> {
        let files = self
            .files
            .iter()
            .map(|file| file.path.as_str())
            .chain(self.removed_files.iter().map(String::as_str))
            .map(|path| ("chunk", path));
        let commits = self
            .removed_commits
            .iter()
            .map(String::as_str)
            .chain(
                self.rows
                    .iter()
                    .filter(|row| row.kind == "commit")
                    .map(|row| row.key.as_str()),
            )
            .map(|hash| ("commit", hash));
        files.chain(commits).collect()
    }

    /// Fails unless every chunk row belongs to a listed file and each file's chunk count matches
    /// its rows, so a malformed write cannot leave rows that no file state explains.
    fn validate(&self) -> io::Result<()> {
        let mut counts: HashMap<&str, usize> = HashMap::with_capacity(self.files.len());
        for file in &self.files {
            if counts.insert(file.path.as_str(), 0).is_some() {
                return Err(io::Error::other(format!(
                    "the write lists {} twice",
                    file.path
                )));
            }
        }
        if let Some(path) = self
            .removed_files
            .iter()
            .find(|path| counts.contains_key(path.as_str()))
        {
            return Err(io::Error::other(format!(
                "the write both replaces and removes {path}"
            )));
        }
        for row in self.rows.iter().filter(|row| row.kind == "chunk") {
            let count = counts.get_mut(row.key.as_str()).ok_or_else(|| {
                io::Error::other(format!("chunk rows for {} have no file state", row.key))
            })?;
            *count += 1;
        }
        match self
            .files
            .iter()
            .find(|file| counts[file.path.as_str()] != file.chunks)
        {
            Some(file) => Err(io::Error::other(format!(
                "{} records {} chunks but the write holds {}",
                file.path,
                file.chunks,
                counts[file.path.as_str()]
            ))),
            None => Ok(()),
        }
    }

    fn indexed_at(&self, file: &FileState, prior: &HashMap<String, (String, i64)>) -> i64 {
        prior
            .get(&file.path)
            .filter(|(sha256, _)| *sha256 == file.sha256)
            .map_or(self.written_at, |(_, at)| *at)
    }
}

#[cfg(any(feature = "inference", test))]
impl IndexedEmbedding {
    fn keyword_terms(&self) -> (Vec<String>, Vec<String>) {
        keyword_terms(
            self.kind,
            &self.key,
            self.symbol.as_deref(),
            &self.title,
            &self.content,
        )
    }
}

fn keyword_terms(
    kind: &str,
    key: &str,
    symbol: Option<&str>,
    title: &str,
    content: &str,
) -> (Vec<String>, Vec<String>) {
    let mut budget = (MAX_INDEXED_TERMS, MAX_INDEXED_TERM_BYTES);
    let mut fits = |term: &String| {
        let fit = budget.0 > 0 && term.len() < budget.1;
        if fit {
            budget = (budget.0 - 1, budget.1 - term.len() - 1);
        }
        fit
    };
    let path = (kind == "chunk").then_some(key);
    let names = [path, symbol, Some(title)]
        .into_iter()
        .flatten()
        .flat_map(crate::lexical::terms)
        .take_while(&mut fits)
        .collect();
    let body = crate::lexical::terms(content)
        .into_iter()
        .take_while(&mut fits)
        .collect();
    (names, body)
}

/// PostgreSQL's highest tsvector position. Both backends keep at most this many terms per chunk.
const MAX_INDEXED_TERMS: usize = TSVECTOR_MAX_POSITION;
/// Keeps a chunk's term text, with separators, well under PostgreSQL's 1 MiB tsvector limit.
const MAX_INDEXED_TERM_BYTES: usize = 512 * 1024;

/// One FTS5 token per indexed root. Matching it keeps keyword lookups inside the root through
/// the full-text index, while the UNINDEXED `root` column stays the exact filter.
fn keyword_scope(root: &str) -> String {
    use sha2::{Digest, Sha256};
    format!("root{:x}", Sha256::digest(root.as_bytes()))
}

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

    #[cfg(feature = "inference")]
    /// Fails with a model mismatch unless the stored identity is this one.
    pub(crate) fn require_stored(&self, stored: &StoredIdentity) -> Result<(), Box<dyn Error>> {
        let dimensions = self.validate(&[])?;
        self.require_match(
            (&stored.backend, &stored.fingerprint, stored.dimensions),
            dimensions,
        )?;
        Ok(())
    }

    /// Fails unless a search with this query model would accept the stored identity.
    #[cfg(feature = "inference")]
    pub(crate) fn require_query_stored(
        &self,
        stored: &StoredIdentity,
    ) -> Result<(), Box<dyn Error>> {
        let dimensions = self.validate(&[])?;
        self.require_queryable(
            (&stored.backend, &stored.fingerprint, stored.dimensions),
            dimensions,
        )?;
        Ok(())
    }

    /// Fails unless a search with this query model would accept the vectors `index` writes.
    #[cfg(feature = "inference")]
    pub(crate) fn require_query_index(&self, index: &Self) -> Result<(), Box<dyn Error>> {
        let written = index.validate(&[])?;
        self.require_queryable(
            (&index.backend, &index.fingerprint, written),
            self.validate(&[])?,
        )?;
        Ok(())
    }

    fn require_match(
        &self,
        stored: (&str, &str, i32),
        dimensions: i32,
    ) -> Result<(), crate::retrieval::SearchFailure> {
        if stored == (&self.backend, &self.fingerprint, dimensions) {
            return Ok(());
        }
        Err(crate::retrieval::SearchFailure::ModelMismatch {
            loaded: self.source.clone(),
            stored: describe_stored(stored),
        })
    }

    /// Accepts the index model itself, or vectors of a model the query model declares.
    fn require_queryable(
        &self,
        stored: (&str, &str, i32),
        dimensions: i32,
    ) -> Result<(), crate::retrieval::SearchFailure> {
        let Some(pairing) = &self.pairing else {
            return self.require_match(stored, dimensions);
        };
        let (_, fingerprint, width) = stored;
        if stored == (&self.backend, &self.fingerprint, dimensions)
            || width == dimensions
                && pairing
                    .compatible
                    .iter()
                    .any(|model| model.fingerprint == fingerprint)
        {
            return Ok(());
        }
        Err(crate::retrieval::SearchFailure::QueryModelIncompatible {
            query: pairing.model.clone(),
            index: describe_stored(stored),
            configured_index: pairing.index_model.clone(),
            compatible: crate::models::CompatibleModel::describe_all(&pairing.compatible),
        })
    }
}

/// Names a stored identity for diagnostics.
#[cfg(any(feature = "inference", test))]
fn describe_stored((backend, fingerprint, dimensions): (&str, &str, i32)) -> String {
    format!(
        "model {} on {backend} with {dimensions} dimensions",
        crate::models::short_fingerprint(fingerprint)
    )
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

#[derive(Debug)]
pub(crate) struct UpgradeRequired {
    backend: &'static str,
    version: i32,
}

impl std::fmt::Display for UpgradeRequired {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "the {} index uses schema {} and needs an upgrade to {SCHEMA_VERSION}. Run cidx init",
            self.backend, self.version
        )
    }
}

impl Error for UpgradeRequired {}

fn require_current_version(backend: &'static str, version: i32) -> Result<(), Box<dyn Error>> {
    if version < SCHEMA_VERSION {
        return Err(UpgradeRequired { backend, version }.into());
    }
    Ok(check_version(backend, version)?)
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

fn open_existing_sqlite(path: &Path) -> Result<Connection, Box<dyn Error>> {
    let path = resolve_sqlite_search_path(path)?;
    if !path.try_exists()? {
        return Err(io::Error::other(format!("no cidx index at {}", path.display())).into());
    }
    check_sqlite_header(&path)?;
    let connection = Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NOFOLLOW,
    )?;
    connection.pragma_update(None, "trusted_schema", false)?;
    Ok(connection)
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
    // The index holds plaintext source, so removed rows are overwritten rather than left in
    // free pages.
    connection.pragma_update(None, "secure_delete", true)?;
    Ok(connection)
}

/// Copies a write-ahead log, which can hold removed rows, back into the database and empties
/// it. A database in rollback-journal mode has no log and this does nothing.
fn checkpoint(connection: &Connection) -> rusqlite::Result<()> {
    connection.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |_| Ok(()))
}

fn migrate_sqlite(transaction: &Connection) -> Result<(), Box<dyn Error>> {
    let state = sqlite_state(transaction)?;
    let pending: &[&str] = match state {
        SqliteState::Empty => &[
            SQLITE_METADATA_MIGRATION,
            SQLITE_EMBEDDINGS_MIGRATION,
            SQLITE_LEXICAL_MIGRATION,
            SQLITE_FILE_STATE_MIGRATION,
            SQLITE_GRAPH_MIGRATION,
            SQLITE_SUMMARIES_MIGRATION,
            SQLITE_REGISTRY_MIGRATION,
            SQLITE_REPOSITORY_IDENTITY_MIGRATION,
        ],
        SqliteState::Owned(1) => &[
            SQLITE_EMBEDDINGS_MIGRATION,
            SQLITE_LEXICAL_MIGRATION,
            SQLITE_FILE_STATE_MIGRATION,
            SQLITE_GRAPH_MIGRATION,
            SQLITE_SUMMARIES_MIGRATION,
            SQLITE_REGISTRY_MIGRATION,
            SQLITE_REPOSITORY_IDENTITY_MIGRATION,
        ],
        SqliteState::Owned(2) => &[
            SQLITE_LEXICAL_MIGRATION,
            SQLITE_FILE_STATE_MIGRATION,
            SQLITE_GRAPH_MIGRATION,
            SQLITE_SUMMARIES_MIGRATION,
            SQLITE_REGISTRY_MIGRATION,
            SQLITE_REPOSITORY_IDENTITY_MIGRATION,
        ],
        SqliteState::Owned(3) => &[
            SQLITE_FILE_STATE_MIGRATION,
            SQLITE_GRAPH_MIGRATION,
            SQLITE_SUMMARIES_MIGRATION,
            SQLITE_REGISTRY_MIGRATION,
            SQLITE_REPOSITORY_IDENTITY_MIGRATION,
        ],
        SqliteState::Owned(4) => &[
            SQLITE_GRAPH_MIGRATION,
            SQLITE_SUMMARIES_MIGRATION,
            SQLITE_REGISTRY_MIGRATION,
            SQLITE_REPOSITORY_IDENTITY_MIGRATION,
        ],
        SqliteState::Owned(5) => &[
            SQLITE_SUMMARIES_MIGRATION,
            SQLITE_REGISTRY_MIGRATION,
            SQLITE_REPOSITORY_IDENTITY_MIGRATION,
        ],
        SqliteState::Owned(6) => &[
            SQLITE_REGISTRY_MIGRATION,
            SQLITE_REPOSITORY_IDENTITY_MIGRATION,
        ],
        SqliteState::Owned(7) => &[SQLITE_REPOSITORY_IDENTITY_MIGRATION],
        SqliteState::Owned(8 | 9) => &[],
        SqliteState::Owned(version) => {
            check_version("SQLite", version)?;
            &[]
        }
    };
    let add_generation = matches!(state, SqliteState::Empty | SqliteState::Owned(..=8));
    let add_reexports = matches!(state, SqliteState::Empty | SqliteState::Owned(..=9));
    for migration in pending
        .iter()
        .copied()
        .chain(add_generation.then_some(SQLITE_SNAPSHOT_GENERATION_MIGRATION))
        .chain(add_reexports.then_some(SQLITE_REEXPORTS_MIGRATION))
    {
        transaction.execute_batch(migration)?;
    }
    match sqlite_state(transaction)? {
        SqliteState::Empty => {
            return Err(io::Error::other("SQLite migration lost index metadata").into());
        }
        SqliteState::Owned(version) => check_version("SQLite", version)?,
    }
    transaction
        .prepare(
            "SELECT r.backend, r.fingerprint, r.dimensions, r.lexical, r.revision, r.rules,
                    r.rules_sha256, r.eligible_files, r.indexed_files, r.indexed_at, r.updated_at,
                    r.generation, r.max_tokens, r.chunker_version, r.graph, r.summaries, r.vectors,
                    e.kind, e.key, e.ordinal, e.title, e.start_line, e.end_line, e.symbol,
                    e.content, e.committed_at, e.embedding, t.names, t.body, t.scope,
                    f.path, f.sha256, f.chunks, f.indexed_at, f.revision, f.graph_rank,
                    g.from_path, g.ordinal, g.kind, g.from_symbol, g.line, g.target, g.qualifier,
                    g.imported, g.exported, g.to_path, g.resolution, g.candidates, d.path, d.summary, rr.identity
             FROM repositories r JOIN embeddings e ON e.root = r.root
             JOIN embedding_terms t ON (t.root, t.kind, t.key, t.ordinal)
                 = (e.root, e.kind, e.key, e.ordinal)
             JOIN files f ON f.root = r.root JOIN edges g ON g.root = r.root
             JOIN directories d ON d.root = r.root
             JOIN repository_registry rr ON rr.root = r.root
             WHERE rr.name IS NOT NULL AND rr.host IS NOT NULL AND rr.added_at IS NOT NULL
               AND (SELECT value FROM snapshot_generation WHERE singleton = 1) IS NOT NULL LIMIT 0",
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
            ("file state", POSTGRES_FILE_STATE_MIGRATION),
            ("graph", POSTGRES_GRAPH_MIGRATION),
            ("directory summaries", POSTGRES_SUMMARIES_MIGRATION),
            ("repository registry", POSTGRES_REGISTRY_MIGRATION),
            (
                "repository identity",
                POSTGRES_REPOSITORY_IDENTITY_MIGRATION,
            ),
        ],
        2 => &[
            ("keyword search", POSTGRES_LEXICAL_MIGRATION),
            ("file state", POSTGRES_FILE_STATE_MIGRATION),
            ("graph", POSTGRES_GRAPH_MIGRATION),
            ("directory summaries", POSTGRES_SUMMARIES_MIGRATION),
            ("repository registry", POSTGRES_REGISTRY_MIGRATION),
            (
                "repository identity",
                POSTGRES_REPOSITORY_IDENTITY_MIGRATION,
            ),
        ],
        3 => &[
            ("file state", POSTGRES_FILE_STATE_MIGRATION),
            ("graph", POSTGRES_GRAPH_MIGRATION),
            ("directory summaries", POSTGRES_SUMMARIES_MIGRATION),
            ("repository registry", POSTGRES_REGISTRY_MIGRATION),
            (
                "repository identity",
                POSTGRES_REPOSITORY_IDENTITY_MIGRATION,
            ),
        ],
        4 => &[
            ("graph", POSTGRES_GRAPH_MIGRATION),
            ("directory summaries", POSTGRES_SUMMARIES_MIGRATION),
            ("repository registry", POSTGRES_REGISTRY_MIGRATION),
            (
                "repository identity",
                POSTGRES_REPOSITORY_IDENTITY_MIGRATION,
            ),
        ],
        5 => &[
            ("directory summaries", POSTGRES_SUMMARIES_MIGRATION),
            ("repository registry", POSTGRES_REGISTRY_MIGRATION),
            (
                "repository identity",
                POSTGRES_REPOSITORY_IDENTITY_MIGRATION,
            ),
        ],
        6 => &[
            ("repository registry", POSTGRES_REGISTRY_MIGRATION),
            (
                "repository identity",
                POSTGRES_REPOSITORY_IDENTITY_MIGRATION,
            ),
        ],
        7 => &[(
            "repository identity",
            POSTGRES_REPOSITORY_IDENTITY_MIGRATION,
        )],
        8 | 9 => &[],
        version => {
            check_version("PostgreSQL", version)?;
            &[]
        }
    };
    let pending = pending
        .iter()
        .copied()
        .chain((version <= 8).then_some((
            "snapshot generation",
            POSTGRES_SNAPSHOT_GENERATION_MIGRATION,
        )))
        .chain((version <= 9).then_some(("re-exports", POSTGRES_REEXPORTS_MIGRATION)));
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
            "SELECT r.backend, r.fingerprint, r.dimensions, r.lexical, r.revision, r.rules,
                    r.rules_sha256, r.eligible_files, r.indexed_files, r.indexed_at, r.updated_at,
                    r.generation, r.max_tokens, r.chunker_version, r.graph, r.summaries,
                    e.kind, e.key, e.ordinal, e.title, e.start_line, e.end_line, e.symbol,
                    e.content, e.committed_at, e.terms, e.embedding,
                    f.path, f.sha256, f.chunks, f.indexed_at, f.revision, f.graph_rank,
                    g.from_path, g.ordinal, g.kind, g.from_symbol, g.line, g.target, g.qualifier,
                    g.imported, g.exported, g.to_path, g.resolution, g.candidates, d.path, d.summary, rr.identity
             FROM cidx_rust.repositories r JOIN cidx_rust.embeddings e ON e.root = r.root
             JOIN cidx_rust.files f ON f.root = r.root
             JOIN cidx_rust.edges g ON g.root = r.root
             JOIN cidx_rust.directories d ON d.root = r.root
             JOIN cidx_rust.repository_registry rr ON rr.root = r.root
             WHERE rr.name IS NOT NULL AND rr.host IS NOT NULL AND rr.added_at IS NOT NULL
               AND 'cidx_rust.snapshot_generation'::pg_catalog.regclass IS NOT NULL LIMIT 0",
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
    let path = resolve_sqlite_search_path(path)?;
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
            // Older versions have the same identity columns and upgrade when the snapshot is
            // written.
            if !(2..SCHEMA_VERSION).contains(&version) {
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

/// The repository row fields a write checks before changing a snapshot.
#[cfg(any(feature = "inference", test))]
struct StoredRow<'a> {
    identity: (&'a str, &'a str, i32),
    lexical: bool,
    covered: bool,
    generation: i64,
}

/// Checks the stored repository row a write may change, after any identity upsert.
#[cfg(any(feature = "inference", test))]
fn require_writable(
    identity: &IndexIdentity,
    dimensions: i32,
    write: &WriteSet,
    stored: Option<StoredRow<'_>>,
) -> Result<(), Box<dyn Error>> {
    use crate::retrieval::SearchFailure;

    let Some(stored) = stored else {
        return Err(SearchFailure::MissingSnapshot.into());
    };
    identity.require_match(stored.identity, dimensions)?;
    if !write.full && !stored.lexical {
        return Err(SearchFailure::ReindexRequired.into());
    }
    if !write.full && !stored.covered {
        return Err(SearchFailure::CoverageRequired.into());
    }
    if write
        .base_generation
        .is_some_and(|base| base != stored.generation)
    {
        return Err(SearchFailure::SnapshotChanged.into());
    }
    if write.full && !write.references_complete {
        return Err(io::Error::other("a full write must carry every file's references").into());
    }
    Ok(())
}

#[cfg(any(feature = "inference", test))]
pub(super) fn write_sqlite(
    path: &Path,
    root: &str,
    identity: &IndexIdentity,
    policy: ModelPolicy,
    write: &WriteSet,
    validate_root: impl FnOnce() -> io::Result<()>,
) -> Result<(), Box<dyn Error>> {
    use rusqlite::OptionalExtension;

    let dimensions = identity.validate(&write.rows)?;
    write.validate()?;
    let mut connection = open_sqlite(path)?;
    let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
    migrate_sqlite(&transaction)?;
    let owner: Option<String> = transaction
        .query_row(
            "SELECT host FROM repository_registry WHERE root = ?1",
            [root],
            |row| row.get(0),
        )
        .optional()?;
    registry::require_owner(owner.as_deref())?;
    if write.full {
        transaction.execute(
            &format!(
                "INSERT INTO repositories (root, backend, fingerprint, dimensions)
                 VALUES (?1, ?2, ?3, ?4) ON CONFLICT (root) {}",
                policy.repository_conflict()
            ),
            rusqlite::params![root, identity.backend, identity.fingerprint, dimensions],
        )?;
    }
    let vectors: Option<bool> = transaction
        .query_row(
            "SELECT vectors FROM repositories WHERE root = ?1",
            [root],
            |row| row.get(0),
        )
        .optional()?;
    if vectors == Some(false) && !write.full {
        return Err(crate::retrieval::SearchFailure::VectorsRedacted.into());
    }
    if write.full {
        transaction.execute(
            "UPDATE repositories SET vectors = 1 WHERE root = ?1",
            [root],
        )?;
    }
    let stored: Option<(String, String, i32, bool, bool, i64)> = transaction
        .query_row(
            "SELECT backend, fingerprint, dimensions, lexical, rules_sha256 IS NOT NULL, generation
             FROM repositories WHERE root = ?1",
            [root],
            |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                    row.get(5)?,
                ))
            },
        )
        .optional()?;
    require_writable(
        identity,
        dimensions,
        write,
        stored.as_ref().map(
            |(backend, fingerprint, width, lexical, covered, generation)| StoredRow {
                identity: (backend.as_str(), fingerprint.as_str(), *width),
                lexical: *lexical,
                covered: *covered,
                generation: *generation,
            },
        ),
    )?;
    let prior: HashMap<String, (String, i64)> = {
        let mut statement =
            transaction.prepare("SELECT path, sha256, indexed_at FROM files WHERE root = ?1")?;
        statement
            .query_map([root], |row| Ok((row.get(0)?, (row.get(1)?, row.get(2)?))))?
            .collect::<Result<_, _>>()?
    };
    let scope = keyword_scope(root);
    let scope_match = format!("scope : \"{scope}\"");
    if write.full {
        transaction.execute(
            "DELETE FROM embedding_terms WHERE embedding_terms MATCH ?1 AND root = ?2",
            rusqlite::params![scope_match, root],
        )?;
        transaction.execute("DELETE FROM embeddings WHERE root = ?1", [root])?;
        transaction.execute("DELETE FROM files WHERE root = ?1", [root])?;
    } else {
        transaction.execute_batch(
            "CREATE TEMP TABLE IF NOT EXISTS replaced_keys (
                 kind TEXT NOT NULL, key TEXT NOT NULL, PRIMARY KEY (kind, key)
             );
             DELETE FROM temp.replaced_keys;",
        )?;
        {
            let mut insert = transaction
                .prepare("INSERT OR IGNORE INTO temp.replaced_keys (kind, key) VALUES (?1, ?2)")?;
            for (kind, key) in write.replaced_keys() {
                insert.execute([kind, key])?;
            }
        }
        transaction.execute(
            "DELETE FROM embedding_terms WHERE embedding_terms MATCH ?1 AND root = ?2
             AND (kind, key) IN (SELECT kind, key FROM temp.replaced_keys)",
            rusqlite::params![scope_match, root],
        )?;
        transaction.execute(
            "DELETE FROM embeddings WHERE root = ?1
             AND (kind, key) IN (SELECT kind, key FROM temp.replaced_keys)",
            [root],
        )?;
        transaction.execute(
            "DELETE FROM files WHERE root = ?1
             AND path IN (SELECT key FROM temp.replaced_keys WHERE kind = 'chunk')",
            [root],
        )?;
    }
    {
        let mut insert = transaction.prepare(
            "INSERT INTO embeddings
             (root, kind, key, ordinal, title, start_line, end_line, symbol, content,
              committed_at, embedding)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
        )?;
        let mut insert_terms = transaction.prepare(
            "INSERT INTO embedding_terms (names, body, scope, root, kind, key, ordinal)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
        )?;
        for row in &write.rows {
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
                row.committed_at,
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
        let mut insert_file = transaction.prepare(
            "INSERT INTO files (root, path, sha256, chunks, indexed_at, revision)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
        )?;
        for file in &write.files {
            insert_file.execute(rusqlite::params![
                root,
                file.path,
                file.sha256,
                i64::try_from(file.chunks)?,
                write.indexed_at(file, &prior),
                write.revision,
            ])?;
        }
    }
    let plan = graph::plan(graph::sqlite_inputs(&transaction, root)?, write);
    graph::write_sqlite(&transaction, root, &plan)?;
    summaries::write_sqlite(
        &transaction,
        root,
        &summaries::plan_sqlite(&transaction, root)?,
    )?;
    let coverage = &write.coverage;
    let generation: i64 = transaction.query_row(
        "UPDATE snapshot_generation SET value = value + 1 WHERE singleton = 1 RETURNING value",
        [],
        |row| row.get(0),
    )?;
    transaction.execute(
        "UPDATE repositories SET lexical = 1, revision = ?2, rules = ?3, rules_sha256 = ?4,
             eligible_files = ?5, indexed_files = (SELECT count(*) FROM files WHERE root = ?1),
             updated_at = ?6, indexed_at = CASE WHEN ?7 THEN ?6 ELSE indexed_at END,
             generation = ?11, max_tokens = ?8, chunker_version = ?9, graph = ?10,
             summaries = 1
         WHERE root = ?1",
        rusqlite::params![
            root,
            coverage.revision,
            coverage.rules,
            coverage.rules_sha256,
            i64::try_from(coverage.eligible_files)?,
            write.written_at,
            write.full,
            i64::try_from(coverage.max_tokens)?,
            crate::chunks::CHUNKER_VERSION,
            plan.complete,
            generation,
        ],
    )?;
    validate_root()?;
    transaction.commit()?;
    checkpoint(&connection)?;
    Ok(())
}

#[cfg(any(feature = "inference", test))]
pub(super) fn write_postgres(
    connection: &str,
    root: &str,
    identity: &IndexIdentity,
    policy: ModelPolicy,
    write: &WriteSet,
    validate_root: impl FnOnce() -> io::Result<()>,
) -> Result<(), Box<dyn Error>> {
    let dimensions = identity.validate(&write.rows)?;
    write.validate()?;
    let mut client = connect_postgres(connection)?;
    migrate_postgres(&mut client)?;
    let mut transaction = client.transaction()?;
    transaction.batch_execute("SET LOCAL search_path = pg_catalog")?;
    registry::lock_postgres_root(&mut transaction, root)?;
    let owner = transaction.query_opt(
        "SELECT host FROM cidx_rust.repository_registry WHERE root = $1 FOR SHARE",
        &[&root],
    )?;
    registry::require_owner(owner.as_ref().map(|row| row.get(0)))?;
    if write.full {
        transaction.execute(
            &format!(
                "INSERT INTO cidx_rust.repositories (root, backend, fingerprint, dimensions)
                 VALUES ($1, $2, $3, $4) ON CONFLICT (root) {}",
                policy.repository_conflict()
            ),
            &[&root, &identity.backend, &identity.fingerprint, &dimensions],
        )?;
    }
    // Serialize identity checks and snapshot changes for the same root.
    let stored = transaction.query_opt(
        "SELECT backend, fingerprint, dimensions, lexical, rules_sha256 IS NOT NULL, generation
         FROM cidx_rust.repositories WHERE root = $1 FOR UPDATE",
        &[&root],
    )?;
    let stored = stored
        .as_ref()
        .map(|row| -> Result<_, postgres::Error> {
            Ok(StoredRow {
                identity: (row.try_get(0)?, row.try_get(1)?, row.try_get(2)?),
                lexical: row.try_get(3)?,
                covered: row.try_get(4)?,
                generation: row.try_get(5)?,
            })
        })
        .transpose()?;
    require_writable(identity, dimensions, write, stored)?;
    let prior: HashMap<String, (String, i64)> = transaction
        .query(
            "SELECT path, sha256, indexed_at FROM cidx_rust.files WHERE root = $1",
            &[&root],
        )?
        .iter()
        .map(|row| Ok((row.try_get(0)?, (row.try_get(1)?, row.try_get(2)?))))
        .collect::<Result<_, postgres::Error>>()?;
    if write.full {
        transaction.execute("DELETE FROM cidx_rust.embeddings WHERE root = $1", &[&root])?;
        transaction.execute("DELETE FROM cidx_rust.files WHERE root = $1", &[&root])?;
    } else {
        let keys = write.replaced_keys();
        for kind in ["chunk", "commit"] {
            let selected: Vec<&str> = keys
                .iter()
                .filter(|(stored, _)| *stored == kind)
                .map(|(_, key)| *key)
                .collect();
            transaction.execute(
                "DELETE FROM cidx_rust.embeddings WHERE root = $1 AND kind = $2 AND key = ANY($3)",
                &[&root, &kind, &selected],
            )?;
            if kind == "chunk" {
                transaction.execute(
                    "DELETE FROM cidx_rust.files WHERE root = $1 AND path = ANY($2)",
                    &[&root, &selected],
                )?;
            }
        }
    }
    let insert = transaction.prepare(
        "INSERT INTO cidx_rust.embeddings
         (root, kind, key, ordinal, title, start_line, end_line, symbol, content, committed_at,
          terms, embedding)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11::text::tsvector,
                 $12::text::public.vector)",
    )?;
    for row in &write.rows {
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
                &row.committed_at,
                &tsvector_literal(&names, &body),
                &vector,
            ],
        )?;
    }
    let insert_file = transaction.prepare(
        "INSERT INTO cidx_rust.files (root, path, sha256, chunks, indexed_at, revision)
         VALUES ($1, $2, $3, $4, $5, $6)",
    )?;
    for file in &write.files {
        transaction.execute(
            &insert_file,
            &[
                &root,
                &file.path,
                &file.sha256,
                &i64::try_from(file.chunks)?,
                &write.indexed_at(file, &prior),
                &write.revision,
            ],
        )?;
    }
    let plan = graph::plan(graph::postgres_inputs(&mut transaction, root)?, write);
    graph::write_postgres(&mut transaction, root, &plan)?;
    let directories = summaries::plan_postgres(&mut transaction, root)?;
    summaries::write_postgres(&mut transaction, root, &directories)?;
    let coverage = &write.coverage;
    transaction.execute(
        "UPDATE cidx_rust.repositories SET lexical = true, revision = $2, rules = $3,
             rules_sha256 = $4, eligible_files = $5,
             indexed_files = (SELECT count(*) FROM cidx_rust.files WHERE root = $1),
             updated_at = $6, indexed_at = CASE WHEN $7 THEN $6 ELSE indexed_at END,
             generation = pg_catalog.nextval('cidx_rust.snapshot_generation'),
             max_tokens = $8, chunker_version = $9, graph = $10,
             summaries = true
         WHERE root = $1",
        &[
            &root,
            &coverage.revision,
            &coverage.rules,
            &coverage.rules_sha256,
            &i64::try_from(coverage.eligible_files)?,
            &write.written_at,
            &write.full,
            &i64::try_from(coverage.max_tokens)?,
            &crate::chunks::CHUNKER_VERSION,
            &plan.complete,
        ],
    )?;
    validate_root()?;
    transaction.commit()?;
    Ok(())
}

/// A full write of `rows` whose files hold their chunk rows, for storage tests.
#[cfg(test)]
pub(crate) fn full_write(rows: Vec<IndexedEmbedding>) -> WriteSet {
    let mut files: Vec<FileState> = Vec::new();
    for row in rows.iter().filter(|row| row.kind == "chunk") {
        match files.iter_mut().find(|file| file.path == row.key) {
            Some(file) => file.chunks += 1,
            None => files.push(FileState {
                path: row.key.clone(),
                sha256: format!("sha-{}", row.key),
                chunks: 1,
            }),
        }
    }
    WriteSet {
        full: true,
        coverage: Coverage {
            revision: Some("a".repeat(40)),
            rules: "{}".into(),
            rules_sha256: "rules".into(),
            eligible_files: files.len(),
            max_tokens: 2048,
        },
        files,
        removed_files: Vec::new(),
        removed_commits: Vec::new(),
        rows,
        references: Vec::new(),
        references_complete: true,
        packages: crate::graph::Packages::default(),
        revision: Some("a".repeat(40)),
        written_at: 1_000,
        base_generation: None,
    }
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
            committed_at: None,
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
            pairing: None,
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
            committed_at: None,
            embedding,
        };
        let root = "/fixture";
        write_sqlite(
            &path,
            root,
            &identity,
            ModelPolicy::RequireMatch,
            &full_write(vec![row("first", vec![0.5, -1.0])]),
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
                &full_write(Vec::new()),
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
                &full_write(vec![row("bad", vec![f32::NAN, 0.0])]),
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
                &full_write(vec![row("stale", vec![1.0, 0.0])]),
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
                &full_write(duplicate_key.into()),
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
            &full_write(vec![row("second", vec![1.0, 0.0])]),
            || Ok(()),
        )
        .unwrap();
        let title: String = connection
            .query_row("SELECT title FROM embeddings", [], |result| result.get(0))
            .unwrap();
        assert_eq!(title, "second");

        identity.fingerprint = "replacement".into();
        identity.dimensions = 3;
        let replacement = || full_write(vec![row("replaced", vec![0.0, 0.0, 1.0])]);
        assert!(
            write_sqlite(
                &path,
                root,
                &identity,
                ModelPolicy::RequireMatch,
                &replacement(),
                || Ok(())
            )
            .is_err()
        );
        write_sqlite(
            &path,
            root,
            &identity,
            ModelPolicy::Replace,
            &replacement(),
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
            pairing: None,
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
            &full_write(Vec::new()),
            || Ok(()),
        )
        .unwrap();

        identity.fingerprint = "loaded".into();
        let mismatch =
            check_sqlite_model(&path, root, &identity, ModelPolicy::RequireMatch).unwrap_err();
        assert!(matches!(
            mismatch.downcast_ref(),
            Some(crate::retrieval::SearchFailure::ModelMismatch { .. })
        ));
        check_sqlite_model(&path, root, &identity, ModelPolicy::Replace).unwrap();
        check_sqlite_model(&path, "/other", &identity, ModelPolicy::RequireMatch).unwrap();
    }
}

/// Backend-independent checks of incremental writes, state reads and pruning. The SQLite tests
/// and the scratch PostgreSQL test both run them.
#[cfg(test)]
pub(crate) mod shared_checks {
    use super::*;
    use crate::graph::{EdgeKind, Reference, Resolution};
    use crate::retrieval::SearchFailure;

    pub(crate) fn identity(fingerprint: &str) -> IndexIdentity {
        IndexIdentity {
            backend: "fixture".into(),
            fingerprint: fingerprint.into(),
            dimensions: 2,
            source: "fixture".into(),
            pairing: None,
        }
    }

    pub(crate) fn chunk(key: &str, ordinal: usize, content: &str) -> IndexedEmbedding {
        IndexedEmbedding {
            kind: "chunk",
            key: key.into(),
            ordinal,
            title: key.into(),
            start_line: Some(1),
            end_line: Some(1),
            symbol: None,
            content: content.into(),
            committed_at: None,
            embedding: vec![1.0, 0.0],
        }
    }

    pub(crate) fn commit(hash: &str) -> IndexedEmbedding {
        IndexedEmbedding {
            kind: "commit",
            key: hash.into(),
            ordinal: 0,
            title: format!("subject {hash}"),
            start_line: None,
            end_line: None,
            symbol: None,
            content: String::new(),
            committed_at: Some(1_700_000_000_000),
            embedding: vec![0.0, 1.0],
        }
    }

    pub(crate) fn write(
        target: Target<'_>,
        root: &str,
        identity: &IndexIdentity,
        policy: ModelPolicy,
        write: &WriteSet,
    ) -> Result<(), Box<dyn Error>> {
        match target {
            Target::Sqlite(path) => write_sqlite(path, root, identity, policy, write, || Ok(())),
            Target::Postgres(connection) => {
                write_postgres(connection, root, identity, policy, write, || Ok(()))
            }
        }
    }

    pub(crate) fn check_generation_after_purge(target: Target<'_>) {
        let model = identity("rebuild");
        let repo = registry::Repository {
            name: "generation-rebuild".into(),
            root: "/generation-rebuild".into(),
            host: registry::host().unwrap(),
            identity: None,
            added_at: 1,
        };
        registry::register(target, &repo, false).unwrap();
        let snapshot = || read_state(target, &repo.root).unwrap().unwrap().snapshot;
        let mut rebuild = full_write(vec![chunk("file.rs", 0, "fn sample() {}")]);
        write(
            target,
            &repo.root,
            &model,
            ModelPolicy::RequireMatch,
            &rebuild,
        )
        .unwrap();
        rebuild.base_generation = Some(snapshot().unwrap().generation);

        registry::remove(
            target,
            &repo.name,
            &repo.host,
            registry::Removal::Purge,
            false,
        )
        .unwrap();
        assert!(snapshot().is_none());
        let mut replacement = full_write(vec![chunk("file.rs", 0, "fn newer() {}")]);
        replacement.coverage.max_tokens = 160;
        write(
            target,
            &repo.root,
            &model,
            ModelPolicy::RequireMatch,
            &replacement,
        )
        .unwrap();

        assert!(matches!(
            failure(write(
                target,
                &repo.root,
                &model,
                ModelPolicy::RequireMatch,
                &rebuild
            )),
            SearchFailure::SnapshotChanged
        ));
        assert_eq!(snapshot().unwrap().coverage.unwrap().max_tokens, Some(160));
    }

    fn failure(result: Result<(), Box<dyn Error>>) -> SearchFailure {
        *result
            .expect_err("the write should fail")
            .downcast::<SearchFailure>()
            .expect("a search failure")
    }

    fn change(
        files: &[(&str, &str, usize)],
        removed_files: &[&str],
        rows: Vec<IndexedEmbedding>,
    ) -> WriteSet {
        WriteSet {
            full: false,
            files: files
                .iter()
                .map(|(path, sha256, chunks)| FileState {
                    path: (*path).into(),
                    sha256: (*sha256).into(),
                    chunks: *chunks,
                })
                .collect(),
            removed_files: removed_files.iter().map(|path| (*path).into()).collect(),
            removed_commits: vec!["c1".into()],
            rows,
            references: Vec::new(),
            references_complete: false,
            packages: crate::graph::Packages::default(),
            coverage: Coverage {
                revision: Some("b".repeat(40)),
                rules: "{}".into(),
                rules_sha256: "rules-2".into(),
                eligible_files: 2,
                max_tokens: 2048,
            },
            revision: Some("c".repeat(40)),
            written_at: 5_000,
            base_generation: None,
        }
    }

    /// Replaces one file, removes another and swaps a commit without touching other files.
    /// `keyword_terms` lists each stored chunk of the root with its keyword terms, by key and
    /// ordinal, and `file_revisions` lists each stored file with its recorded revision, by path.
    pub(crate) fn check_incremental_writes(
        target: Target<'_>,
        keyword_terms: impl Fn(&str) -> Vec<(String, i64, String)>,
        file_revisions: impl Fn(&str) -> Vec<(String, Option<String>)>,
    ) {
        let root = "/incremental";
        let model = identity("one");
        let missing = change(&[], &[], Vec::new());
        assert!(matches!(
            failure(write(
                target,
                root,
                &model,
                ModelPolicy::RequireMatch,
                &missing
            )),
            SearchFailure::MissingSnapshot
        ));
        let rows = vec![
            chunk("keep.rs", 0, "fn keep() {}"),
            chunk("edit.rs", 0, "fn before() {}"),
            chunk("edit.rs", 1, "fn before_tail() {}"),
            chunk("gone.rs", 0, "fn gone() {}"),
            commit("c1"),
        ];
        write(
            target,
            root,
            &model,
            ModelPolicy::RequireMatch,
            &full_write(rows),
        )
        .unwrap();
        let before = read_state(target, root).unwrap().unwrap().snapshot.unwrap();
        assert_eq!(before.files.len(), 3);
        assert_eq!(before.chunks, 4);
        assert_eq!(before.commits, ["c1"]);
        let coverage = before.coverage.unwrap();
        assert_eq!(coverage.indexed_files, 3);
        assert_eq!(coverage.indexed_at, Some(1_000));

        let other = identity("two");
        let mut edit = change(
            &[("edit.rs", "sha-edit-2", 1), ("new.rs", "sha-new", 0)],
            &["gone.rs"],
            vec![chunk("edit.rs", 0, "fn after() {}"), commit("c2")],
        );
        assert!(matches!(
            failure(write(
                target,
                root,
                &other,
                ModelPolicy::RequireMatch,
                &edit
            )),
            SearchFailure::ModelMismatch { .. }
        ));
        // A write planned before another landed must not overwrite it.
        edit.base_generation = Some(before.generation - 1);
        assert!(matches!(
            failure(write(
                target,
                root,
                &model,
                ModelPolicy::RequireMatch,
                &edit
            )),
            SearchFailure::SnapshotChanged
        ));
        let unchanged = read_state(target, root).unwrap().unwrap().snapshot.unwrap();
        assert_eq!(
            (unchanged.generation, unchanged.files.len()),
            (before.generation, 3)
        );
        edit.base_generation = Some(before.generation);
        write(target, root, &model, ModelPolicy::RequireMatch, &edit).unwrap();

        let state = read_state(target, root).unwrap().unwrap();
        assert_eq!(state.schema_version, SCHEMA_VERSION);
        let after = state.snapshot.unwrap();
        let files: Vec<(&str, &str, i64)> = after
            .files
            .iter()
            .map(|(path, file)| (path.as_str(), file.sha256.as_str(), file.indexed_at))
            .collect();
        assert_eq!(
            files,
            [
                ("edit.rs", "sha-edit-2", 5_000),
                ("keep.rs", "sha-keep.rs", 1_000),
                ("new.rs", "sha-new", 5_000)
            ]
        );
        let (written, kept) = (Some("c".repeat(40)), Some("a".repeat(40)));
        assert_eq!(
            file_revisions(root),
            [
                ("edit.rs".to_owned(), written.clone()),
                ("keep.rs".to_owned(), kept),
                ("new.rs".to_owned(), written)
            ]
        );
        assert_eq!(
            (after.chunks, after.chunk_files, after.file_chunks),
            (2, 2, 2)
        );
        assert_eq!(after.generation, before.generation + 1);
        let terms = keyword_terms(root);
        let keys: Vec<(&str, i64)> = terms
            .iter()
            .map(|(key, ordinal, _)| (key.as_str(), *ordinal))
            .collect();
        assert_eq!(keys, [("edit.rs", 0), ("keep.rs", 0)]);
        let edited = &terms[0].2;
        assert!(
            edited.contains("after") && !edited.contains("before"),
            "{edited}"
        );
        assert_eq!(after.commits, ["c2"]);
        let coverage = after.coverage.unwrap();
        assert_eq!(
            (
                coverage.revision.as_deref(),
                coverage.rules_sha256.as_str(),
                coverage.eligible_files,
                coverage.indexed_files,
                coverage.indexed_at,
                coverage.updated_at,
            ),
            (
                Some("b".repeat(40).as_str()),
                "rules-2",
                2,
                3,
                Some(1_000),
                Some(5_000)
            )
        );

        // A full rewrite keeps the first-indexed time of content that did not change.
        let mut rewrite = full_write(vec![chunk("keep.rs", 0, "fn keep() {}")]);
        rewrite.written_at = 9_000;
        write(target, root, &model, ModelPolicy::RequireMatch, &rewrite).unwrap();
        let rewritten = read_state(target, root).unwrap().unwrap().snapshot.unwrap();
        assert_eq!(rewritten.files["keep.rs"].indexed_at, 1_000);
        assert_eq!(rewritten.coverage.unwrap().indexed_at, Some(9_000));
    }

    fn declaring(key: &str, ordinal: usize, symbol: &str) -> IndexedEmbedding {
        IndexedEmbedding {
            symbol: Some(symbol.into()),
            ..chunk(key, ordinal, symbol)
        }
    }

    fn reference(
        kind: EdgeKind,
        from: Option<&str>,
        target: &str,
        qualifier: Option<&str>,
    ) -> Reference {
        Reference {
            kind,
            from_symbol: from.map(str::to_owned),
            line: 1,
            target: target.into(),
            qualifier: qualifier.map(str::to_owned),
            imported: None,
            exported: None,
        }
    }

    /// `(from, target, to, resolution)` of every stored edge.
    fn edges(target: Target<'_>, root: &str) -> Vec<(String, String, Option<String>, Resolution)> {
        read_graph(target, root)
            .unwrap()
            .edges
            .into_iter()
            .map(|edge| {
                (
                    edge.from_path,
                    edge.reference.target,
                    edge.to_path,
                    edge.resolution,
                )
            })
            .collect()
    }

    /// Rebuilds edges and ranks in the snapshot write, re-resolving kept files' references when
    /// declarations or files change, and backfills a snapshot written before the graph.
    pub(crate) fn check_graph_writes(target: Target<'_>) {
        use EdgeKind::{Call, Import};

        let root = "/graph";
        let model = identity("one");
        let mut full = full_write(vec![
            declaring("src/app.ts", 0, "main"),
            declaring("src/util.ts", 0, "helper"),
            declaring("src/other.ts", 0, "other"),
        ]);
        full.references = vec![
            (
                "src/app.ts".into(),
                vec![
                    reference(Import, None, "./util", Some("helper")),
                    reference(Call, Some("main"), "helper", None),
                    reference(Call, Some("main"), "other", None),
                ],
            ),
            (
                "src/other.ts".into(),
                vec![reference(Import, None, "./util", None)],
            ),
        ];
        assert!(matches!(
            read_graph(target, root).err().unwrap().downcast_ref(),
            Some(GraphFailure::MissingSnapshot)
        ));
        write(target, root, &model, ModelPolicy::RequireMatch, &full).unwrap();
        let path = |path: &str| Some(path.to_owned());
        assert_eq!(
            edges(target, root),
            [
                (
                    "src/app.ts".into(),
                    "./util".into(),
                    path("src/util.ts"),
                    Resolution::Path
                ),
                (
                    "src/app.ts".into(),
                    "helper".into(),
                    path("src/util.ts"),
                    Resolution::Imported
                ),
                (
                    "src/app.ts".into(),
                    "other".into(),
                    path("src/other.ts"),
                    Resolution::Name
                ),
                (
                    "src/other.ts".into(),
                    "./util".into(),
                    path("src/util.ts"),
                    Resolution::Path
                ),
            ]
        );
        let graph = read_graph(target, root).unwrap();
        // util.ts is referenced by every other file, so ubiquity damping leaves other.ts on top.
        assert_eq!(graph.files["src/other.ts"], 1.0);
        assert!(graph.files["src/util.ts"] < 1.0);
        assert_eq!(graph.files["src/app.ts"], 0.0);
        let state = read_state(target, root).unwrap().unwrap().snapshot.unwrap();
        assert!(state.graph);
        assert_eq!(
            (
                state.edges.imports,
                state.edges.calls,
                state.edges.structural,
                state.edges.name_only
            ),
            (2, 2, 3, 1)
        );

        // Removing util.ts and the declaration of `other` re-resolves app.ts, which is unchanged.
        let update = WriteSet {
            full: false,
            files: vec![FileState {
                path: "src/other.ts".into(),
                sha256: "sha-other-2".into(),
                chunks: 1,
            }],
            removed_files: vec!["src/util.ts".into()],
            rows: vec![chunk("src/other.ts", 0, "renamed")],
            references: vec![("src/other.ts".into(), Vec::new())],
            references_complete: false,
            ..full_write(Vec::new())
        };
        write(target, root, &model, ModelPolicy::RequireMatch, &update).unwrap();
        assert_eq!(
            edges(target, root),
            [
                (
                    "src/app.ts".into(),
                    "./util".into(),
                    None,
                    Resolution::Unresolved
                ),
                (
                    "src/app.ts".into(),
                    "helper".into(),
                    None,
                    Resolution::Unresolved
                ),
                (
                    "src/app.ts".into(),
                    "other".into(),
                    None,
                    Resolution::Unresolved
                ),
            ]
        );
        assert!(
            read_graph(target, root)
                .unwrap()
                .files
                .values()
                .all(|rank| *rank == 0.0)
        );

        // A barrel keeps its exported names in storage, so an update that moves a declaration and
        // one that renames a package re-resolve the importers it did not read again.
        let packages = |name: &str| {
            let manifest = format!(r#"{{"name": "{name}", "exports": "./index.ts"}}"#);
            crate::graph::Packages::new([("kit/package.json", manifest.as_str())])
        };
        let barrel = "/graph-barrel";
        let mut full = full_write(vec![
            declaring("app.ts", 0, "main"),
            declaring("kit/old.ts", 0, "draw"),
            declaring("kit/new.ts", 0, "other"),
            chunk("kit/index.ts", 0, "exports"),
        ]);
        full.packages = packages("@fixture/kit");
        full.references = vec![
            (
                "app.ts".into(),
                vec![
                    reference(Import, None, "@fixture/kit", Some("paint")),
                    reference(Call, Some("main"), "paint", None),
                ],
            ),
            (
                "kit/index.ts".into(),
                ["./old", "./new"]
                    .map(|module| Reference {
                        imported: Some("draw".into()),
                        exported: Some("paint".into()),
                        ..reference(Import, None, module, None)
                    })
                    .into(),
            ),
        ];
        write(target, barrel, &model, ModelPolicy::RequireMatch, &full).unwrap();
        let painted = || {
            edges(target, barrel)
                .into_iter()
                .find(|(_, name, _, _)| name == "paint")
                .map(|(_, _, to, resolution)| (to, resolution))
                .unwrap()
        };
        assert_eq!(painted(), (path("kit/old.ts"), Resolution::Imported));
        let moved = WriteSet {
            full: false,
            files: ["kit/old.ts", "kit/new.ts"]
                .map(|path| FileState {
                    path: path.into(),
                    sha256: "sha-2".into(),
                    chunks: 1,
                })
                .into(),
            rows: vec![
                declaring("kit/old.ts", 0, "other"),
                declaring("kit/new.ts", 0, "draw"),
            ],
            references_complete: false,
            packages: packages("@fixture/kit"),
            ..full_write(Vec::new())
        };
        write(target, barrel, &model, ModelPolicy::RequireMatch, &moved).unwrap();
        assert_eq!(painted(), (path("kit/new.ts"), Resolution::Imported));
        let renamed = WriteSet {
            full: false,
            references_complete: false,
            packages: packages("@fixture/renamed"),
            ..full_write(Vec::new())
        };
        write(target, barrel, &model, ModelPolicy::RequireMatch, &renamed).unwrap();
        assert_eq!(painted(), (None, Resolution::Unresolved));

        // An update without every file's references keeps a snapshot without the graph unread.
        let legacy = "/graph-legacy";
        let mut without = full_write(vec![declaring("a.py", 0, "a")]);
        write(target, legacy, &model, ModelPolicy::RequireMatch, &without).unwrap();
        match target {
            Target::Sqlite(path) => {
                Connection::open(path)
                    .unwrap()
                    .execute(
                        "UPDATE repositories SET graph = 0 WHERE root = ?1",
                        [legacy],
                    )
                    .unwrap();
            }
            Target::Postgres(connection) => {
                connect_postgres(connection)
                    .unwrap()
                    .execute(
                        "UPDATE cidx_rust.repositories SET graph = false WHERE root = $1",
                        &[&legacy],
                    )
                    .unwrap();
            }
        }
        assert!(matches!(
            read_graph(target, legacy).err().unwrap().downcast_ref(),
            Some(GraphFailure::GraphRequired)
        ));
        without.full = false;
        without.references_complete = false;
        write(target, legacy, &model, ModelPolicy::RequireMatch, &without).unwrap();
        assert!(read_graph(target, legacy).is_err());
        let ranked: i64 = match target {
            Target::Sqlite(path) => Connection::open(path)
                .unwrap()
                .query_row(
                    "SELECT count(graph_rank) FROM files WHERE root = ?1",
                    [legacy],
                    |row| row.get(0),
                )
                .unwrap(),
            Target::Postgres(connection) => connect_postgres(connection)
                .unwrap()
                .query_one(
                    "SELECT count(graph_rank) FROM cidx_rust.files WHERE root = $1",
                    &[&legacy],
                )
                .unwrap()
                .get(0),
        };
        assert_eq!(ranked, 0, "an incomplete graph clears every file's rank");
        without.references_complete = true;
        write(target, legacy, &model, ModelPolicy::RequireMatch, &without).unwrap();
        assert!(read_graph(target, legacy).unwrap().edges.is_empty());
    }

    fn summary_failure(target: Target<'_>, root: &str) -> SummaryFailure {
        *read_summaries(target, root)
            .err()
            .expect("summaries should be unreadable")
            .downcast::<SummaryFailure>()
            .expect("a summary failure")
    }

    /// Sets the root's snapshot back to the state the schema 6 upgrade leaves: no summaries.
    pub(crate) fn clear_summaries(target: Target<'_>, root: &str) {
        match target {
            Target::Sqlite(path) => Connection::open(path)
                .unwrap()
                .execute_batch(&format!(
                    "DELETE FROM directories WHERE root = '{root}';
                     UPDATE repositories SET summaries = 0 WHERE root = '{root}';"
                ))
                .unwrap(),
            Target::Postgres(connection) => connect_postgres(connection)
                .unwrap()
                .batch_execute(&format!(
                    "DELETE FROM cidx_rust.directories WHERE root = '{root}';
                     UPDATE cidx_rust.repositories SET summaries = false WHERE root = '{root}';"
                ))
                .unwrap(),
        }
    }

    /// Rebuilds directory summaries in every write so they follow the snapshot through full,
    /// incremental and removing writes, and restores them on any write after the upgrade.
    pub(crate) fn check_summary_writes(target: Target<'_>) {
        let root = "/summaries";
        let model = identity("one");
        assert!(matches!(
            summary_failure(target, root),
            SummaryFailure::MissingSnapshot
        ));
        let mut full = full_write(vec![
            declaring("src/app.rs", 0, "run"),
            declaring("src/app.rs", 1, "parse"),
            declaring("src/store/db.rs", 0, "Pool"),
            chunk("README.md", 0, "intro"),
        ]);
        full.rows[3].title = "Overview".into();
        write(target, root, &model, ModelPolicy::RequireMatch, &full).unwrap();
        let stored = read_summaries(target, root).unwrap();
        let summaries: Vec<(&str, &str)> = stored
            .directories
            .iter()
            .map(|(path, summary)| (path.as_str(), summary.as_str()))
            .collect();
        assert_eq!(
            summaries,
            [
                (
                    ".",
                    "1 file (md 1); 1 subdirectory (src). Sections: Overview."
                ),
                (
                    "src",
                    "1 file (rs 1); 1 subdirectory (store). Declares: run, parse."
                ),
                ("src/store", "1 file (rs 1). Declares: Pool."),
            ]
        );
        assert_eq!(stored.files, ["README.md", "src/app.rs", "src/store/db.rs"]);
        let state = read_state(target, root).unwrap().unwrap().snapshot.unwrap();
        assert!(state.summaries);
        assert_eq!(state.directories, 3);
        assert_eq!(stored.generation, state.generation);

        // An update that replaces one file and removes another rewrites only what changed and
        // drops the directory left empty.
        let update = WriteSet {
            full: false,
            files: vec![
                FileState {
                    path: "src/app.rs".into(),
                    sha256: "sha-app-2".into(),
                    chunks: 1,
                },
                FileState {
                    path: "lib/util.rs".into(),
                    sha256: "sha-util".into(),
                    chunks: 1,
                },
            ],
            removed_files: vec!["src/store/db.rs".into()],
            rows: vec![
                declaring("src/app.rs", 0, "serve"),
                declaring("lib/util.rs", 0, "helper"),
            ],
            references_complete: false,
            ..full_write(Vec::new())
        };
        write(target, root, &model, ModelPolicy::RequireMatch, &update).unwrap();
        let stored = read_summaries(target, root).unwrap();
        assert_eq!(
            stored.directories.keys().collect::<Vec<_>>(),
            [".", "lib", "src"]
        );
        assert_eq!(stored.directories["src"], "1 file (rs 1). Declares: serve.");
        assert!(stored.directories["."].contains("2 subdirectories (lib, src)"));

        // An upgraded snapshot has none until its next write, which needs no changed file.
        let other = "/summaries-other";
        write(
            target,
            other,
            &model,
            ModelPolicy::RequireMatch,
            &full_write(vec![declaring("x.rs", 0, "x")]),
        )
        .unwrap();
        clear_summaries(target, root);
        assert!(matches!(
            summary_failure(target, root),
            SummaryFailure::SummariesRequired
        ));
        assert!(
            !read_state(target, root)
                .unwrap()
                .unwrap()
                .snapshot
                .unwrap()
                .summaries
        );
        assert_eq!(read_summaries(target, other).unwrap().directories.len(), 1);
        let nothing_changed = WriteSet {
            full: false,
            references_complete: false,
            ..full_write(Vec::new())
        };
        write(
            target,
            root,
            &model,
            ModelPolicy::RequireMatch,
            &nothing_changed,
        )
        .unwrap();
        assert_eq!(
            read_summaries(target, root).unwrap().directories,
            stored.directories
        );
    }

    /// Upgrades an index whose `/legacy` root holds a schema 3 snapshot with keyword data and one
    /// chunk, and checks that the snapshot survives without coverage and refuses an update.
    pub(crate) fn check_keyword_snapshot_upgrade(target: Target<'_>, upgrade: impl FnOnce()) {
        let legacy = read_state(target, "/legacy").unwrap().unwrap();
        assert_eq!(legacy.schema_version, 3);
        let snapshot = legacy.snapshot.unwrap();
        assert!(snapshot.lexical && snapshot.coverage.is_none());
        assert_eq!(snapshot.chunk_files, 1);

        upgrade();
        let upgraded = read_state(target, "/legacy").unwrap().unwrap();
        assert_eq!(upgraded.schema_version, SCHEMA_VERSION);
        let snapshot = upgraded.snapshot.unwrap();
        assert!(snapshot.lexical && snapshot.coverage.is_none());
        assert_eq!((snapshot.chunks, snapshot.generation), (1, 0));
        assert!(!snapshot.summaries && snapshot.directories == 0);
        assert!(matches!(
            summary_failure(target, "/legacy"),
            SummaryFailure::SummariesRequired
        ));
        let update = WriteSet {
            full: false,
            ..full_write(Vec::new())
        };
        assert!(matches!(
            failure(write(
                target,
                "/legacy",
                &identity("one"),
                ModelPolicy::RequireMatch,
                &update
            )),
            SearchFailure::CoverageRequired
        ));
    }

    pub(crate) const REGISTRY_UPGRADE_ROOT: &str = "/legacy-v6";

    pub(crate) fn registry_upgrade_fixture(schema: &str, vector: &str) -> String {
        let root = REGISTRY_UPGRADE_ROOT;
        format!(
            "INSERT INTO {schema}repositories
                (root, backend, fingerprint, dimensions, lexical, revision, rules_sha256,
                 eligible_files, indexed_files, graph, summaries)
             VALUES ('{root}', 'fixture', 'one', 2, true, 'fixture-revision', 'rules',
                 1, 1, true, true);
             INSERT INTO {schema}files (root, path, sha256, chunks, indexed_at)
             VALUES ('{root}', 'app.rs', 'sha', 1, 1000);
             INSERT INTO {schema}embeddings
                (root, kind, key, ordinal, title, symbol, embedding)
             VALUES ('{root}', 'chunk', 'app.rs', 0, 'app', 'app', {vector});
             INSERT INTO {schema}edges
                (root, from_path, ordinal, kind, line, target, resolution, candidates)
             VALUES ('{root}', 'app.rs', 0, 'call', 1, 'helper', 'unresolved', 0);
             INSERT INTO {schema}directories (root, path, summary)
             VALUES ('{root}', '.', 'Stored summary.');"
        )
    }

    pub(crate) fn check_registry_upgrade(target: Target<'_>, upgrade: impl FnOnce()) {
        let stored = || read_state(target, REGISTRY_UPGRADE_ROOT).unwrap().unwrap();
        assert_eq!(stored().schema_version, 6);
        assert!(
            registry::repositories(target)
                .unwrap_err()
                .is::<UpgradeRequired>()
        );
        assert!(
            crate::cross_repo::report(target, None, 10, None)
                .unwrap_err()
                .is::<UpgradeRequired>()
        );
        assert!(
            crate::cross_repo::xref(target, None, "app", 10, true)
                .unwrap_err()
                .is::<UpgradeRequired>()
        );
        for action in [registry::Removal::Unregister, registry::Removal::Purge] {
            assert!(
                registry::remove(target, "fixture", "fixture-host", action, false)
                    .unwrap_err()
                    .is::<UpgradeRequired>()
            );
        }
        upgrade();
        let state = stored();
        assert_eq!(state.schema_version, SCHEMA_VERSION);
        let snapshot = state.snapshot.unwrap();
        assert!(snapshot.vectors && snapshot.lexical && snapshot.summaries);
        assert!(
            !snapshot.graph,
            "stored references predate re-exports, so the next update reads them again"
        );
        assert_eq!((snapshot.chunks, snapshot.directories), (1, 1));
        assert_eq!(snapshot.files["app.rs"].sha256, "sha");
        assert_eq!(
            snapshot.coverage.unwrap().revision.as_deref(),
            Some("fixture-revision")
        );
        assert_eq!(
            read_summaries(target, REGISTRY_UPGRADE_ROOT)
                .unwrap()
                .directories["."],
            "Stored summary."
        );
        assert!(registry::repositories(target).unwrap().is_empty());
    }

    /// Prunes only the selected root unless every root is in scope, removes a root whose
    /// directory is gone, and keeps one whose parent directory is gone too.
    pub(crate) fn check_prune(target: Target<'_>, orphan_chunk: impl FnOnce()) {
        let all_local = PruneScope {
            root: None,
            host: &registry::host,
            include_unregistered: false,
            include_other_hosts: false,
        };
        let previously_skipped = prune(target, all_local, true, |_| RootPresence::Present)
            .unwrap()
            .skipped_unregistered;
        let model = identity("one");
        let snapshots: [(&str, &[&str]); 3] = [
            ("/gone", &["a.rs", "b.rs"]),
            ("/offline", &["a.rs"]),
            ("/present", &["a.rs"]),
        ];
        for (root, paths) in snapshots {
            let rows = paths.iter().map(|path| chunk(path, 0, path)).collect();
            write(
                target,
                root,
                &model,
                ModelPolicy::RequireMatch,
                &full_write(rows),
            )
            .unwrap();
        }
        orphan_chunk();
        let presence = |root: &str| match root {
            "/gone" => RootPresence::Missing,
            "/offline" => RootPresence::Unreachable,
            _ => RootPresence::Present,
        };
        let snapshot = |root| read_state(target, root).unwrap().unwrap().snapshot;
        let counts = |report: &PruneReport| {
            (
                report.roots.clone(),
                report.unreachable.clone(),
                report.embeddings,
                report.files,
            )
        };

        let own = prune(
            target,
            PruneScope {
                root: Some("/present"),
                host: &|| panic!("unregistered roots do not need a host identity"),
                include_unregistered: false,
                include_other_hosts: false,
            },
            false,
            presence,
        )
        .unwrap();
        assert_eq!(counts(&own), (vec![], vec![], 1, 0));
        assert!(snapshot("/gone").is_some());
        let present = snapshot("/present").unwrap();
        assert_eq!((present.chunks, present.files.len()), (1, 1));

        let local = prune(target, all_local, false, presence).unwrap();
        assert!(local.is_clean());
        assert_eq!(local.skipped_unregistered, previously_skipped + 3);

        let planned = prune(
            target,
            PruneScope {
                root: None,
                host: &registry::host,
                include_unregistered: true,
                include_other_hosts: false,
            },
            true,
            presence,
        )
        .unwrap();
        assert_eq!(
            counts(&planned),
            (vec!["/gone".into()], vec!["/offline".into()], 2, 2)
        );
        assert!(snapshot("/gone").is_some());
        let pruned = prune(
            target,
            PruneScope {
                root: None,
                host: &registry::host,
                include_unregistered: true,
                include_other_hosts: false,
            },
            false,
            presence,
        )
        .unwrap();
        assert_eq!(counts(&pruned), counts(&planned));
        assert_eq!(pruned.keyword_rows, planned.keyword_rows);
        assert!(snapshot("/gone").is_none());
        assert!(matches!(
            summary_failure(target, "/gone"),
            SummaryFailure::MissingSnapshot
        ));
        assert!(read_summaries(target, "/offline").is_ok());
        assert!(snapshot("/offline").is_some());
        assert!(
            prune(
                target,
                PruneScope {
                    root: None,
                    host: &registry::host,
                    include_unregistered: true,
                    include_other_hosts: false
                },
                false,
                presence
            )
            .unwrap()
            .is_clean()
        );
    }
}

#[cfg(test)]
mod file_state_tests {
    use super::shared_checks::*;
    use super::*;

    #[test]
    fn replaces_changed_files_and_prunes_orphans_in_sqlite() {
        let scratch = tempfile::tempdir().unwrap();
        let path = scratch.path().join("index.db");
        assert!(
            read_state(Target::Sqlite(&path), "/incremental")
                .unwrap()
                .is_none()
        );
        check_incremental_writes(
            Target::Sqlite(&path),
            |root| {
                let connection = Connection::open(&path).unwrap();
                let mut statement = connection
                    .prepare(
                        "SELECT key, ordinal, body FROM embedding_terms
                     WHERE root = ?1 AND kind = 'chunk' ORDER BY key, ordinal",
                    )
                    .unwrap();
                statement
                    .query_map([root], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))
                    .unwrap()
                    .collect::<Result<_, _>>()
                    .unwrap()
            },
            |root| {
                let connection = Connection::open(&path).unwrap();
                let mut statement = connection
                    .prepare("SELECT path, revision FROM files WHERE root = ?1 ORDER BY path")
                    .unwrap();
                statement
                    .query_map([root], |row| Ok((row.get(0)?, row.get(1)?)))
                    .unwrap()
                    .collect::<Result<_, _>>()
                    .unwrap()
            },
        );
        check_graph_writes(Target::Sqlite(&path));
        check_summary_writes(Target::Sqlite(&path));
        check_prune(Target::Sqlite(&path), || {
            let connection = Connection::open(&path).unwrap();
            connection
                .execute(
                    "INSERT INTO embeddings (root, kind, key, ordinal, title, embedding)
                     VALUES ('/present', 'chunk', 'stray.rs', 0, 'stray', x'0000803f00000000')",
                    [],
                )
                .unwrap();
        });
        let connection = Connection::open(&path).unwrap();
        let counts: (i64, i64) = connection
            .query_row(
                "SELECT (SELECT count(*) FROM embeddings), (SELECT count(*) FROM embedding_terms)",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(counts.0, counts.1);
    }

    #[test]
    fn overwrites_the_text_of_removed_chunks() {
        let scratch = tempfile::tempdir().unwrap();
        let path = scratch.path().join("index.db");
        let target = Target::Sqlite(&path);
        let model = identity("one");
        let removed = r#"let token = "zqremovedterm";"#;
        let rows = vec![
            chunk("keep.rs", 0, "fn keep() {}"),
            chunk("gone.rs", 0, removed),
        ];
        write(
            target,
            "/r",
            &model,
            ModelPolicy::RequireMatch,
            &full_write(rows),
        )
        .unwrap();
        let contains = |needle: &str| {
            std::fs::read(&path)
                .unwrap()
                .windows(needle.len())
                .any(|window| window == needle.as_bytes())
        };
        assert!(contains(removed) && contains("zqremovedterm"));
        let removal = WriteSet {
            full: false,
            files: Vec::new(),
            removed_files: vec!["gone.rs".into()],
            removed_commits: Vec::new(),
            rows: Vec::new(),
            ..full_write(Vec::new())
        };
        write(target, "/r", &model, ModelPolicy::RequireMatch, &removal).unwrap();
        // Neither the chunk text nor its keyword term survives in free pages or index segments.
        assert!(!contains("zqremovedterm"));
    }

    #[test]
    fn refuses_chunk_rows_that_disagree_with_file_state() {
        let scratch = tempfile::tempdir().unwrap();
        let path = scratch.path().join("index.db");
        let target = Target::Sqlite(&path);
        let model = identity("one");
        let mut unlisted = full_write(vec![chunk("a.rs", 0, "a")]);
        unlisted.rows.push(chunk("stray.rs", 0, "stray"));
        let mut miscounted = full_write(vec![chunk("a.rs", 0, "a")]);
        miscounted.files[0].chunks = 2;
        let mut contradictory = full_write(vec![chunk("a.rs", 0, "a")]);
        contradictory.removed_files.push("a.rs".into());
        for invalid in [unlisted, miscounted, contradictory] {
            assert!(write(target, "/r", &model, ModelPolicy::RequireMatch, &invalid).is_err());
        }
        assert!(!path.exists(), "validation runs before the index is opened");
    }

    #[test]
    fn upgrades_a_populated_v6_index_without_registering_its_snapshot() {
        let scratch = tempfile::tempdir().unwrap();
        let path = scratch.path().join("index.db");
        let db = Connection::open(&path).unwrap();
        db.execute_batch(
            &[
                SQLITE_METADATA_MIGRATION,
                SQLITE_EMBEDDINGS_MIGRATION,
                SQLITE_LEXICAL_MIGRATION,
                SQLITE_FILE_STATE_MIGRATION,
                SQLITE_GRAPH_MIGRATION,
                SQLITE_SUMMARIES_MIGRATION,
            ]
            .concat(),
        )
        .unwrap();
        db.execute_batch(&registry_upgrade_fixture("", "x'0000803f00000000'"))
            .unwrap();
        drop(db);
        check_registry_upgrade(Target::Sqlite(&path), || {
            init_sqlite(&path).unwrap();
        });
    }

    #[test]
    fn upgrades_a_keyword_index_without_losing_its_snapshot() {
        let scratch = tempfile::tempdir().unwrap();
        let path = scratch.path().join("index.db");
        let connection = Connection::open(&path).unwrap();
        connection
            .execute_batch(
                &[
                    SQLITE_METADATA_MIGRATION,
                    SQLITE_EMBEDDINGS_MIGRATION,
                    SQLITE_LEXICAL_MIGRATION,
                ]
                .concat(),
            )
            .unwrap();
        connection
            .execute(
                "INSERT INTO repositories (root, backend, fingerprint, dimensions, lexical)
                 VALUES ('/legacy', 'fixture', 'one', 2, 1)",
                [],
            )
            .unwrap();
        connection
            .execute(
                "INSERT INTO embeddings (root, kind, key, ordinal, title, embedding)
                 VALUES ('/legacy', 'chunk', 'a.rs', 0, 'a', x'0000803f00000000')",
                [],
            )
            .unwrap();
        drop(connection);
        check_keyword_snapshot_upgrade(Target::Sqlite(&path), || {
            init_sqlite(&path).unwrap();
        });
    }
}
