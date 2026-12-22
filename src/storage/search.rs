use std::{
    collections::{BTreeMap, HashMap},
    error::Error,
    io,
    path::Path,
};

use rusqlite::{Connection, OpenFlags, OptionalExtension, auto_extension::RawAutoExtension, ffi};

use crate::{
    lexical::QueryPlan,
    ranking::{Candidate, EntryKind, PathFilter},
    retrieval::SearchFailure,
};

use super::{
    IndexIdentity, SCHEMA_VERSION, SqliteState, check_sqlite_header, resolve_sqlite_search_path,
    sqlite_state,
    summaries::{require_summaries, summaries_column},
};

const SEMANTIC_POOL: usize = 400;
const KEYWORD_POOL: usize = 400;
const SYMBOL_POOL: usize = 100;
const COMMIT_POOL: usize = 50;
#[cfg(any(feature = "inference", test))]
const POSTGRES_FETCH_ROWS: i32 = 256;

// Every pool sorts by score before its cut and puts invalid cosine distances first so a bad
// stored vector fails the search.
const SQLITE_SEMANTIC: &str = "
    SELECT key, ordinal, title, start_line, end_line,
           1.0 - vec_distance_cosine(embedding, ?2) AS score, 0.0
    FROM embeddings WHERE root = ?1 AND kind = ?3
    ORDER BY score DESC NULLS FIRST, key COLLATE BINARY, ordinal
";

// FTS5 bm25 is lower for better matches. The path, declaration and title column counts triple,
// and the root scope token adds nothing.
const SQLITE_KEYWORD: &str = "
    SELECT t.key, t.ordinal, e.title, e.start_line, e.end_line,
           1.0 - vec_distance_cosine(e.embedding, ?2) AS score,
           -bm25(embedding_terms, 3.0, 1.0, 0.0) AS keyword
    FROM embedding_terms t
    JOIN embeddings e
      ON e.root = t.root AND e.kind = t.kind AND e.key = t.key AND e.ordinal = t.ordinal
    WHERE embedding_terms MATCH ?3 AND t.root = ?1 AND t.kind = ?4
    ORDER BY keyword DESC, t.key COLLATE BINARY, t.ordinal
";

const SQLITE_SYMBOL: &str = "
    SELECT key, ordinal, title, start_line, end_line,
           1.0 - vec_distance_cosine(embedding, ?2) AS score, 0.0
    FROM embeddings WHERE root = ?1 AND kind = 'chunk' AND symbol = ?3
    ORDER BY score DESC NULLS FIRST, key COLLATE BINARY, ordinal
";

const SQLITE_INDEXED_FILES: &str =
    "SELECT DISTINCT key FROM embeddings WHERE root = ?1 AND kind = 'chunk'";

const SQLITE_CHANGED: &str =
    "SELECT path, indexed_at FROM files WHERE root = ?1 AND indexed_at >= ?2
     ORDER BY indexed_at DESC, path COLLATE BINARY";

const SQLITE_CONTENT: &str = "SELECT content FROM embeddings WHERE root = ?1 AND kind = 'chunk' AND key = ?2 AND ordinal = ?3";

#[cfg(any(feature = "inference", test))]
const POSTGRES_SEMANTIC: &str = "
    SELECT key, ordinal, title, start_line, end_line,
           1.0 - (embedding OPERATOR(public.<=>) $2::text::public.vector) AS score,
           0.0::float8
    FROM cidx_rust.embeddings WHERE root = $1 AND kind = $3
    ORDER BY score DESC NULLS FIRST, key COLLATE \"C\", ordinal
";

// Weights {D, C, B, A}: path, declaration and title lexemes carry A and count triple.
#[cfg(any(feature = "inference", test))]
const POSTGRES_KEYWORD: &str = "
    SELECT key, ordinal, title, start_line, end_line,
           1.0 - (embedding OPERATOR(public.<=>) $2::text::public.vector) AS score,
           ts_rank('{0.1, 0.1, 0.1, 0.3}'::real[], terms, $4::text::tsquery, 1)::float8
               AS keyword
    FROM cidx_rust.embeddings
    WHERE root = $1 AND kind = $3 AND terms @@ $4::text::tsquery
    ORDER BY keyword DESC, key COLLATE \"C\", ordinal
";

#[cfg(any(feature = "inference", test))]
const POSTGRES_SYMBOL: &str = "
    SELECT key, ordinal, title, start_line, end_line,
           1.0 - (embedding OPERATOR(public.<=>) $2::text::public.vector) AS score,
           0.0::float8
    FROM cidx_rust.embeddings WHERE root = $1 AND kind = 'chunk' AND symbol = $3
    ORDER BY score DESC NULLS FIRST, key COLLATE \"C\", ordinal
";

#[cfg(any(feature = "inference", test))]
const POSTGRES_INDEXED_FILES: &str =
    "SELECT DISTINCT key FROM cidx_rust.embeddings WHERE root = $1 AND kind = 'chunk'";

#[cfg(any(feature = "inference", test))]
const POSTGRES_CHANGED: &str = "SELECT path, indexed_at FROM cidx_rust.files
     WHERE root = $1 AND indexed_at >= $2 ORDER BY indexed_at DESC, path COLLATE \"C\"";

#[cfg(any(feature = "inference", test))]
const POSTGRES_CONTENT: &str = "SELECT content FROM cidx_rust.embeddings
     WHERE root = $1 AND kind = 'chunk' AND key = $2 AND ordinal = $3";

/// One query's inputs to every retrieval channel.
pub(crate) struct CandidateQuery<'a> {
    pub(crate) vector: &'a [f32],
    pub(crate) plan: &'a QueryPlan,
    pub(crate) filter: &'a PathFilter,
}

impl CandidateQuery<'_> {
    /// Commits have no path, so a language or directory filter excludes them.
    fn includes_commits(&self) -> bool {
        self.filter.is_empty()
    }

    fn sqlite_match(&self, root: &str) -> Option<String> {
        let terms: Vec<String> = self
            .plan
            .terms
            .iter()
            .map(|term| format!("\"{}\"", term.replace('"', "\"\"")))
            .collect();
        (!terms.is_empty()).then(|| {
            format!(
                "scope : \"{}\" AND {{names body}} : ({})",
                super::keyword_scope(root),
                terms.join(" OR ")
            )
        })
    }

    #[cfg(any(feature = "inference", test))]
    fn postgres_query(&self) -> Option<String> {
        let terms: Vec<String> = self
            .plan
            .terms
            .iter()
            .map(|term| format!("'{}'", term.replace('\\', "\\\\").replace('\'', "''")))
            .collect();
        (!terms.is_empty()).then(|| terms.join(" | "))
    }
}

/// Reads candidates and chunk text from one repository snapshot.
pub(crate) trait SnapshotReader {
    fn candidates(&mut self, query: &CandidateQuery<'_>) -> Result<Vec<Candidate>, Box<dyn Error>>;
    fn chunk_content(&mut self, key: &str, ordinal: i64) -> Result<String, Box<dyn Error>>;
    /// Repository-relative paths of every file with at least one stored chunk.
    fn indexed_files(&mut self) -> Result<Vec<String>, Box<dyn Error>>;
    /// Files whose current content was first indexed at or after `since`, in Unix milliseconds,
    /// newest first.
    fn changed_files(&mut self, since: i64) -> Result<Vec<(String, i64)>, Box<dyn Error>>;
    /// Graph ranks of the given files that have one. Empty before schema 5.
    fn graph_ranks(&mut self, paths: &[&str]) -> Result<HashMap<String, f64>, Box<dyn Error>>;
    /// The stored summaries of the given directories. Fails with
    /// `SummaryFailure::SummariesRequired` when the snapshot has none.
    fn directory_summaries(
        &mut self,
        directories: &[&str],
    ) -> Result<BTreeMap<String, String>, Box<dyn Error>>;
}

struct Row {
    key: String,
    ordinal: i64,
    title: String,
    start_line: Option<i64>,
    end_line: Option<i64>,
    score: Option<f64>,
    keyword: Option<f64>,
}

impl Row {
    fn candidate(self, kind: EntryKind, symbol: Option<&str>) -> Result<Candidate, Box<dyn Error>> {
        let cosine = self
            .score
            .filter(|score| score.is_finite())
            .ok_or_else(|| io::Error::other("index contains an invalid embedding"))?;
        let keyword = self
            .keyword
            .filter(|score| score.is_finite())
            .unwrap_or(0.0);
        let lines = match (kind, self.start_line, self.end_line) {
            (EntryKind::Commit, None, None) => None,
            (EntryKind::File, Some(start), Some(end)) if start >= 1 && end >= start => {
                Some((start.try_into()?, end.try_into()?))
            }
            _ => return Err(io::Error::other("index contains an invalid source citation").into()),
        };
        Ok(Candidate {
            kind,
            key: self.key,
            ordinal: self.ordinal,
            title: self.title,
            lines,
            cosine,
            keyword,
            symbol: symbol.map(str::to_owned),
            graph: 0.0,
        })
    }
}

fn stored_kind(kind: EntryKind) -> &'static str {
    match kind {
        EntryKind::File => "chunk",
        EntryKind::Commit => "commit",
    }
}

/// Collects up to `pool` rows whose file passes the filter, stopping at the first full pool.
fn collect_pool(
    rows: impl Iterator<Item = Result<Row, Box<dyn Error>>>,
    kind: EntryKind,
    symbol: Option<&str>,
    filter: &PathFilter,
    pool: usize,
    output: &mut Vec<Candidate>,
) -> Result<(), Box<dyn Error>> {
    let mut taken = 0;
    for row in rows {
        if taken == pool {
            break;
        }
        let row = row?;
        if kind == EntryKind::File && !filter.includes(&row.key) {
            continue;
        }
        output.push(row.candidate(kind, symbol)?);
        taken += 1;
    }
    Ok(())
}

fn validate_query(identity: &IndexIdentity, query: &[f32]) -> Result<i32, Box<dyn Error>> {
    let dimensions = identity.validate(&[])?;
    if query.len() != identity.dimensions
        || query.iter().any(|value| !value.is_finite())
        || query.iter().all(|value| *value == 0.0)
    {
        return Err(io::Error::other("invalid query embedding").into());
    }
    Ok(dimensions)
}

/// The first schema with keyword search. Later schemas add state that search does not need.
const LEXICAL_SCHEMA_VERSION: i32 = 3;
/// The first schema that records file state.
const FILE_STATE_SCHEMA_VERSION: i32 = 4;
/// The schema that added file graph ranks.
const GRAPH_SCHEMA_VERSION: i32 = 5;

fn check_search_version(backend: &str, version: i32) -> Result<(), Box<dyn Error>> {
    if (1..LEXICAL_SCHEMA_VERSION).contains(&version) {
        return Err(SearchFailure::ReindexRequired.into());
    }
    if !(LEXICAL_SCHEMA_VERSION..=SCHEMA_VERSION).contains(&version) {
        super::check_version(backend, version)?;
    }
    Ok(())
}

fn require_coverage(covered: bool) -> Result<(), SearchFailure> {
    if covered {
        Ok(())
    } else {
        Err(SearchFailure::CoverageRequired)
    }
}

fn require_snapshot(
    identity: &IndexIdentity,
    stored: (&str, &str, i32),
    lexical: bool,
) -> Result<(), Box<dyn Error>> {
    let dimensions = identity.validate(&[])?;
    identity.require_queryable(stored, dimensions)?;
    if !lexical {
        return Err(SearchFailure::ReindexRequired.into());
    }
    Ok(())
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

struct SqliteReader<'a> {
    transaction: rusqlite::Transaction<'a>,
    root: &'a str,
    identity: &'a IndexIdentity,
    covered: bool,
    ranked: bool,
    version: i32,
}

fn sqlite_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<Row> {
    Ok(Row {
        key: row.get(0)?,
        ordinal: row.get(1)?,
        title: row.get(2)?,
        start_line: row.get(3)?,
        end_line: row.get(4)?,
        score: row.get(5)?,
        keyword: row.get(6)?,
    })
}

impl SqliteReader<'_> {
    fn pool(
        &self,
        sql: &str,
        params: &[&dyn rusqlite::ToSql],
        (kind, symbol): (EntryKind, Option<&str>),
        filter: &PathFilter,
        pool: usize,
        output: &mut Vec<Candidate>,
    ) -> Result<(), Box<dyn Error>> {
        let mut statement = self.transaction.prepare(sql)?;
        let rows = statement.query_map(params, sqlite_row)?;
        collect_pool(
            rows.map(|row| row.map_err(Box::<dyn Error>::from)),
            kind,
            symbol,
            filter,
            pool,
            output,
        )
    }
}

impl SnapshotReader for SqliteReader<'_> {
    fn candidates(&mut self, query: &CandidateQuery<'_>) -> Result<Vec<Candidate>, Box<dyn Error>> {
        validate_query(self.identity, query.vector)?;
        let vector: Vec<u8> = query
            .vector
            .iter()
            .flat_map(|value| value.to_le_bytes())
            .collect();
        let root = self.root;
        let filter = query.filter;
        let mut kinds = vec![(EntryKind::File, SEMANTIC_POOL, KEYWORD_POOL)];
        if query.includes_commits() {
            kinds.push((EntryKind::Commit, COMMIT_POOL, COMMIT_POOL));
        }
        let mut output = Vec::new();
        let expression = query.sqlite_match(root);
        for (kind, semantic_pool, keyword_pool) in kinds {
            let stored = stored_kind(kind);
            self.pool(
                SQLITE_SEMANTIC,
                rusqlite::params![root, vector, stored],
                (kind, None),
                filter,
                semantic_pool,
                &mut output,
            )?;
            if let Some(expression) = &expression {
                self.pool(
                    SQLITE_KEYWORD,
                    rusqlite::params![root, vector, expression, stored],
                    (kind, None),
                    filter,
                    keyword_pool,
                    &mut output,
                )?;
            }
        }
        for symbol in query.plan.symbol_names() {
            self.pool(
                SQLITE_SYMBOL,
                rusqlite::params![root, vector, symbol],
                (EntryKind::File, Some(symbol)),
                filter,
                SYMBOL_POOL,
                &mut output,
            )?;
        }
        Ok(output)
    }

    fn chunk_content(&mut self, key: &str, ordinal: i64) -> Result<String, Box<dyn Error>> {
        Ok(self.transaction.query_row(
            SQLITE_CONTENT,
            rusqlite::params![self.root, key, ordinal],
            |row| row.get(0),
        )?)
    }

    fn indexed_files(&mut self) -> Result<Vec<String>, Box<dyn Error>> {
        let mut statement = self.transaction.prepare(SQLITE_INDEXED_FILES)?;
        Ok(statement
            .query_map([self.root], |row| row.get(0))?
            .collect::<Result<_, _>>()?)
    }

    fn changed_files(&mut self, since: i64) -> Result<Vec<(String, i64)>, Box<dyn Error>> {
        require_coverage(self.covered)?;
        let mut statement = self.transaction.prepare(SQLITE_CHANGED)?;
        Ok(statement
            .query_map(rusqlite::params![self.root, since], |row| {
                Ok((row.get(0)?, row.get(1)?))
            })?
            .collect::<Result<_, _>>()?)
    }

    fn graph_ranks(&mut self, paths: &[&str]) -> Result<HashMap<String, f64>, Box<dyn Error>> {
        if !self.ranked {
            return Ok(HashMap::new());
        }
        let mut statement = self.transaction.prepare_cached(
            "SELECT graph_rank FROM files WHERE root = ?1 AND path = ?2 AND graph_rank IS NOT NULL",
        )?;
        let mut ranks = HashMap::new();
        for path in paths {
            if let Some(rank) = statement
                .query_row(rusqlite::params![self.root, path], |row| row.get(0))
                .optional()?
            {
                ranks.insert((*path).to_owned(), rank);
            }
        }
        Ok(ranks)
    }

    fn directory_summaries(
        &mut self,
        directories: &[&str],
    ) -> Result<BTreeMap<String, String>, Box<dyn Error>> {
        let summarized = self.transaction.query_row(
            &format!(
                "SELECT {} FROM repositories WHERE root = ?1",
                summaries_column(self.version)
            ),
            [self.root],
            |row| row.get(0),
        )?;
        require_summaries(self.version, Some(summarized))?;
        let mut statement = self
            .transaction
            .prepare_cached("SELECT summary FROM directories WHERE root = ?1 AND path = ?2")?;
        let mut summaries = BTreeMap::new();
        for directory in directories {
            if let Some(summary) = statement
                .query_row(rusqlite::params![self.root, directory], |row| row.get(0))
                .optional()?
            {
                summaries.insert((*directory).to_owned(), summary);
            }
        }
        Ok(summaries)
    }
}

/// Runs `read` against one consistent SQLite snapshot of `root`.
pub(crate) fn read_sqlite<T>(
    path: &Path,
    root: &str,
    identity: &IndexIdentity,
    read: impl FnOnce(&mut dyn SnapshotReader) -> Result<T, Box<dyn Error>>,
) -> Result<T, Box<dyn Error>> {
    let mut connection = open_sqlite_reader(path)?;
    enable_sqlite_vec(&connection)?;
    let transaction = connection.transaction()?;
    let version = match sqlite_state(&transaction)? {
        SqliteState::Owned(version) => {
            check_search_version("SQLite", version)?;
            version
        }
        SqliteState::Empty => return Err(SearchFailure::MissingSnapshot.into()),
    };
    let covered = if version >= FILE_STATE_SCHEMA_VERSION {
        "rules_sha256 IS NOT NULL"
    } else {
        "0"
    };
    let (backend, fingerprint, width, lexical, covered): (String, String, i32, bool, bool) =
        transaction
            .query_row(
                &format!(
                    "SELECT backend, fingerprint, dimensions, lexical, {covered}
                     FROM repositories WHERE root = ?1"
                ),
                [root],
                |row| {
                    Ok((
                        row.get(0)?,
                        row.get(1)?,
                        row.get(2)?,
                        row.get(3)?,
                        row.get(4)?,
                    ))
                },
            )
            .optional()?
            .ok_or(SearchFailure::MissingSnapshot)?;
    if version >= 7
        && !transaction.query_row(
            "SELECT vectors FROM repositories WHERE root = ?1",
            [root],
            |row| row.get::<_, bool>(0),
        )?
    {
        return Err(SearchFailure::VectorsRedacted.into());
    }
    require_snapshot(identity, (&backend, &fingerprint, width), lexical)?;
    let mut reader = SqliteReader {
        transaction,
        root,
        identity,
        covered,
        ranked: version >= GRAPH_SCHEMA_VERSION,
        version,
    };
    read(&mut reader)
}

#[cfg(any(feature = "inference", test))]
struct PostgresReader<'a, 'client> {
    transaction: postgres::Transaction<'client>,
    root: &'a str,
    identity: &'a IndexIdentity,
    covered: bool,
    ranked: bool,
    version: i32,
}

#[cfg(any(feature = "inference", test))]
fn postgres_row(row: &postgres::Row) -> Result<Row, Box<dyn Error>> {
    Ok(Row {
        key: row.try_get(0)?,
        ordinal: row.try_get(1)?,
        title: row.try_get(2)?,
        start_line: row.try_get(3)?,
        end_line: row.try_get(4)?,
        score: row.try_get(5)?,
        keyword: row.try_get(6)?,
    })
}

#[cfg(any(feature = "inference", test))]
impl PostgresReader<'_, '_> {
    fn pool(
        &mut self,
        sql: &str,
        params: &[&(dyn postgres::types::ToSql + Sync)],
        (kind, symbol): (EntryKind, Option<&str>),
        filter: &PathFilter,
        pool: usize,
        output: &mut Vec<Candidate>,
    ) -> Result<(), Box<dyn Error>> {
        let portal = self.transaction.bind(sql, params)?;
        let start = output.len();
        loop {
            let rows = self
                .transaction
                .query_portal(&portal, POSTGRES_FETCH_ROWS)?;
            let fetched = rows.len();
            let wanted = pool - (output.len() - start);
            collect_pool(
                rows.iter().map(postgres_row),
                kind,
                symbol,
                filter,
                wanted,
                output,
            )?;
            if output.len() - start == pool || fetched < POSTGRES_FETCH_ROWS as usize {
                return Ok(());
            }
        }
    }
}

#[cfg(any(feature = "inference", test))]
impl SnapshotReader for PostgresReader<'_, '_> {
    fn candidates(&mut self, query: &CandidateQuery<'_>) -> Result<Vec<Candidate>, Box<dyn Error>> {
        validate_query(self.identity, query.vector)?;
        let components: Vec<_> = query.vector.iter().map(f32::to_string).collect();
        let vector = format!("[{}]", components.join(","));
        let root = self.root;
        let filter = query.filter;
        let mut kinds = vec![(EntryKind::File, SEMANTIC_POOL, KEYWORD_POOL)];
        if query.includes_commits() {
            kinds.push((EntryKind::Commit, COMMIT_POOL, COMMIT_POOL));
        }
        let mut output = Vec::new();
        let expression = query.postgres_query();
        for (kind, semantic_pool, keyword_pool) in kinds {
            let stored = stored_kind(kind);
            self.pool(
                POSTGRES_SEMANTIC,
                &[&root, &vector, &stored],
                (kind, None),
                filter,
                semantic_pool,
                &mut output,
            )?;
            if let Some(expression) = &expression {
                self.pool(
                    POSTGRES_KEYWORD,
                    &[&root, &vector, &stored, expression],
                    (kind, None),
                    filter,
                    keyword_pool,
                    &mut output,
                )?;
            }
        }
        for symbol in query.plan.symbol_names() {
            self.pool(
                POSTGRES_SYMBOL,
                &[&root, &vector, &symbol],
                (EntryKind::File, Some(symbol)),
                filter,
                SYMBOL_POOL,
                &mut output,
            )?;
        }
        Ok(output)
    }

    fn chunk_content(&mut self, key: &str, ordinal: i64) -> Result<String, Box<dyn Error>> {
        Ok(self
            .transaction
            .query_one(POSTGRES_CONTENT, &[&self.root, &key, &ordinal])?
            .try_get(0)?)
    }

    fn indexed_files(&mut self) -> Result<Vec<String>, Box<dyn Error>> {
        self.transaction
            .query(POSTGRES_INDEXED_FILES, &[&self.root])?
            .iter()
            .map(|row| Ok(row.try_get(0)?))
            .collect()
    }

    fn changed_files(&mut self, since: i64) -> Result<Vec<(String, i64)>, Box<dyn Error>> {
        require_coverage(self.covered)?;
        self.transaction
            .query(POSTGRES_CHANGED, &[&self.root, &since])?
            .iter()
            .map(|row| Ok((row.try_get(0)?, row.try_get(1)?)))
            .collect()
    }

    fn graph_ranks(&mut self, paths: &[&str]) -> Result<HashMap<String, f64>, Box<dyn Error>> {
        if !self.ranked {
            return Ok(HashMap::new());
        }
        self.transaction
            .query(
                "SELECT path, graph_rank FROM cidx_rust.files
                 WHERE root = $1 AND path = ANY($2) AND graph_rank IS NOT NULL",
                &[&self.root, &paths],
            )?
            .iter()
            .map(|row| Ok((row.try_get(0)?, row.try_get(1)?)))
            .collect()
    }

    fn directory_summaries(
        &mut self,
        directories: &[&str],
    ) -> Result<BTreeMap<String, String>, Box<dyn Error>> {
        let summarized = if self.version < super::summaries::SUMMARY_SCHEMA_VERSION {
            false
        } else {
            self.transaction
                .query_one(
                    "SELECT summaries FROM cidx_rust.repositories WHERE root = $1",
                    &[&self.root],
                )?
                .try_get(0)?
        };
        require_summaries(self.version, Some(summarized))?;
        self.transaction
            .query(
                "SELECT path, summary FROM cidx_rust.directories
                 WHERE root = $1 AND path = ANY($2)",
                &[&self.root, &directories],
            )?
            .iter()
            .map(|row| Ok((row.try_get(0)?, row.try_get(1)?)))
            .collect()
    }
}

/// Runs `read` against one repeatable-read PostgreSQL snapshot of `root`.
#[cfg(any(feature = "inference", test))]
pub(crate) fn read_postgres<T>(
    connection: &str,
    root: &str,
    identity: &IndexIdentity,
    read: impl FnOnce(&mut dyn SnapshotReader) -> Result<T, Box<dyn Error>>,
) -> Result<T, Box<dyn Error>> {
    let mut config = super::postgres_config(connection)?;
    config.connect_timeout(std::time::Duration::from_secs(5));
    let mut client = config
        .connect(postgres::NoTls)
        .map_err(|_| SearchFailure::IndexUnavailable)?;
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
    let version: i32 = metadata.try_get(1)?;
    check_search_version("PostgreSQL", version)?;
    let covered = if version >= FILE_STATE_SCHEMA_VERSION {
        "rules_sha256 IS NOT NULL"
    } else {
        "false"
    };
    let stored = transaction
        .query_opt(
            &format!(
                "SELECT backend, fingerprint, dimensions, lexical, {covered}
                 FROM cidx_rust.repositories WHERE root = $1"
            ),
            &[&root],
        )?
        .ok_or(SearchFailure::MissingSnapshot)?;
    require_snapshot(
        identity,
        (stored.try_get(0)?, stored.try_get(1)?, stored.try_get(2)?),
        stored.try_get(3)?,
    )?;
    let mut reader = PostgresReader {
        transaction,
        root,
        identity,
        covered: stored.try_get(4)?,
        ranked: version >= GRAPH_SCHEMA_VERSION,
        version,
    };
    read(&mut reader)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        retrieval::{SearchOptions, SearchReport, run_query},
        storage::{
            IndexedEmbedding, ModelPolicy, check_sqlite_model, full_write, init_postgres,
            init_sqlite, write_postgres, write_sqlite,
        },
    };

    const ROOT: &str = "/fixture";
    const QUERY: [f32; 2] = [1.0, 0.0];

    fn identity(fingerprint: &str) -> IndexIdentity {
        IndexIdentity {
            backend: "fixture".into(),
            fingerprint: fingerprint.into(),
            dimensions: 2,
            source: "fixture".into(),
            pairing: None,
        }
    }

    fn chunk(
        key: &str,
        ordinal: usize,
        (start, end): (usize, usize),
        symbol: Option<&str>,
        content: &str,
        embedding: [f32; 2],
    ) -> IndexedEmbedding {
        IndexedEmbedding {
            kind: "chunk",
            key: key.into(),
            ordinal,
            title: symbol.unwrap_or(key).into(),
            start_line: Some(start),
            end_line: Some(end),
            symbol: symbol.map(str::to_owned),
            content: content.into(),
            committed_at: None,
            embedding: embedding.to_vec(),
        }
    }

    fn snapshot() -> Vec<IndexedEmbedding> {
        vec![
            chunk(
                "src/search.rs",
                0,
                (10, 12),
                Some("search_sqlite"),
                "fn search_sqlite() {\n    rank()\n}\n",
                [0.0, 1.0],
            ),
            chunk(
                "src/search.rs",
                1,
                (13, 13),
                None,
                "// helpers\n",
                [0.6, 0.8],
            ),
            chunk(
                "src/rank.rs",
                0,
                (1, 1),
                Some("rank"),
                "fn rank() { fuse(); }\n",
                [1.0, 0.0],
            ),
            chunk(
                "docs/guide.md",
                0,
                (1, 2),
                None,
                "# Guide\nHow search ranking works\n",
                [0.8, 0.6],
            ),
            IndexedEmbedding {
                kind: "commit",
                key: "abc123".into(),
                ordinal: 0,
                title: "add search ranking".into(),
                start_line: None,
                end_line: None,
                symbol: None,
                content: String::new(),
                committed_at: Some(1_700_000_000_000),
                embedding: vec![1.0, 0.0],
            },
        ]
    }

    fn paths(report: &SearchReport) -> Vec<&str> {
        report.hits.iter().map(|hit| hit.path.as_str()).collect()
    }

    /// Checks one backend through the shared query operation.
    fn check_ranking(
        search: impl Fn(&str, &SearchOptions) -> Result<SearchReport, Box<dyn Error>>,
    ) {
        let prose = search("how does ranking work", &SearchOptions::default()).unwrap();
        assert_eq!(
            paths(&prose),
            ["docs/guide.md", "src/rank.rs", "abc123", "src/search.rs"]
        );
        assert_eq!(prose.hits[2].kind, EntryKind::Commit);
        assert_eq!(prose.hits[2].start_line, None);
        assert_eq!(prose.hits[3].start_line, Some(13));
        assert!(!prose.truncated);

        let symbol = search("search_sqlite", &SearchOptions::default()).unwrap();
        assert_eq!(symbol.hits[0].path, "src/search.rs");
        assert_eq!(symbol.hits[0].title, "search_sqlite");
        assert!(symbol.hits[0].score > 1.0);

        let filtered = search(
            "how does ranking work",
            &SearchOptions {
                languages: vec!["md".into()],
                ..SearchOptions::default()
            },
        )
        .unwrap();
        assert_eq!(paths(&filtered), ["docs/guide.md"]);

        let options = SearchOptions {
            limit: 1,
            directories: vec!["src".into()],
            include_snippet: true,
            explain: true,
            ..SearchOptions::default()
        };
        let detailed = search("how does ranking work", &options).unwrap();
        assert_eq!(paths(&detailed), ["src/rank.rs"]);
        assert!(detailed.truncated);
        let hit = &detailed.hits[0];
        assert_eq!(hit.snippet.as_deref(), Some("1 | fn rank() { fuse(); }"));
        let components = hit.explain.as_ref().unwrap();
        assert!((components.semantic - 1.0).abs() < 1e-6);
        assert!(
            detailed
                .explain
                .as_ref()
                .unwrap()
                .terms
                .contains(&"ranking".to_owned())
        );
        assert_eq!(detailed.compact(), "src/rank.rs:1:1.000\n");
        assert!(detailed.pretty().contains("[explain] semantic=1.000"));

        let strict = SearchOptions {
            min_score: 0.82,
            ..SearchOptions::default()
        };
        assert_eq!(
            paths(&search("how does ranking work", &strict).unwrap()),
            ["docs/guide.md"]
        );

        let unfiltered = PathFilter::default();
        let cutoff = SearchOptions {
            min_score: 2.0,
            ..SearchOptions::default()
        };
        let empty = search("how does ranking work", &cutoff).unwrap();
        assert!(empty.hits.is_empty());
        assert!(empty.empty_reason(&unfiltered).contains("--min-score"));
        let proto = SearchOptions {
            languages: vec!["proto".into()],
            ..SearchOptions::default()
        };
        let empty = search("how does ranking work", &proto).unwrap();
        assert!(empty.hits.is_empty());
        assert!(
            empty
                .empty_reason(&proto.validate().unwrap())
                .contains("filters")
        );
    }

    const RANKED_ROOT: &str = "/ranked";

    /// A snapshot where `app.ts` imports `store.ts`, so only `store.ts` has a graph rank.
    fn ranked_write() -> crate::storage::WriteSet {
        use crate::graph::{EdgeKind, Reference};
        let mut write = full_write(vec![
            // A third file keeps store.ts below the share of referrers that ubiquity damping
            // zeroes.
            chunk(
                "src/other.ts",
                0,
                (1, 1),
                Some("other"),
                "fn other() {}",
                [0.0, 1.0],
            ),
            chunk(
                "src/app.ts",
                0,
                (1, 1),
                Some("run"),
                "fn run() {}",
                [1.0, 0.0],
            ),
            chunk(
                "src/store.ts",
                0,
                (1, 1),
                Some("save"),
                "fn save() {}",
                [1.0, 0.0],
            ),
        ]);
        write.references = vec![(
            "src/app.ts".into(),
            vec![Reference {
                kind: EdgeKind::Import,
                from_symbol: None,
                line: 1,
                target: "./store".into(),
                qualifier: Some("store".into()),
                imported: None,
                exported: None,
            }],
        )];
        write
    }

    /// The stored graph rank reaches the fused score and its explanation as a small bonus.
    fn check_graph_component(
        search: impl Fn(&str, &SearchOptions) -> Result<SearchReport, Box<dyn Error>>,
    ) {
        let options = SearchOptions {
            explain: true,
            ..SearchOptions::default()
        };
        let report = search("persist records", &options).unwrap();
        assert_eq!(paths(&report)[..2], ["src/store.ts", "src/app.ts"]);
        let components: Vec<_> = report
            .hits
            .iter()
            .map(|hit| hit.explain.as_ref().unwrap())
            .collect();
        assert_eq!(components[0].graph, Some(1.0));
        assert_eq!(components[1].graph, Some(0.0));
        let bonus = report.hits[0].score - report.hits[1].score;
        assert!(
            (bonus - crate::ranking::GRAPH_WEIGHT).abs() < 1e-6,
            "{bonus}"
        );
    }

    /// `full_write` indexes every file at 1000 ms.
    fn check_changed_since(
        search: impl Fn(&str, &SearchOptions) -> Result<SearchReport, Box<dyn Error>>,
    ) {
        let since = |changed_since| SearchOptions {
            changed_since: Some(changed_since),
            ..SearchOptions::default()
        };
        let recent = search("how does ranking work", &since(1_000)).unwrap();
        assert_eq!(
            paths(&recent),
            ["docs/guide.md", "src/rank.rs", "src/search.rs"]
        );
        let none = search("how does ranking work", &since(1_001)).unwrap();
        assert!(none.hits.is_empty());
        assert!(
            none.empty_reason(&PathFilter::default())
                .contains("this directory")
        );
    }

    /// Attaches the summaries of the file hits' directories from the same snapshot, and refuses
    /// a snapshot without summaries instead of answering without them.
    fn check_include_summary(
        target: crate::storage::Target<'_>,
        search: impl Fn(&str, &SearchOptions) -> Result<SearchReport, Box<dyn Error>>,
    ) {
        let options = SearchOptions {
            include_summary: true,
            ..SearchOptions::default()
        };
        let report = search("how does ranking work", &options).unwrap();
        let summaries = report.summaries.as_ref().unwrap();
        assert_eq!(summaries.keys().collect::<Vec<_>>(), ["docs", "src"]);
        assert_eq!(
            summaries["src"],
            "2 files (rs 2). Declares: rank, search_sqlite."
        );
        let plain = search("how does ranking work", &SearchOptions::default()).unwrap();
        assert!(plain.summaries.is_none());
        assert!(!serde_json::to_string(&plain).unwrap().contains("summaries"));
        crate::storage::shared_checks::clear_summaries(target, ROOT);
        let refused = search("how does ranking work", &options)
            .err()
            .expect("search should refuse missing summaries");
        assert!(matches!(
            refused.downcast_ref(),
            Some(crate::storage::SummaryFailure::SummariesRequired)
        ));
        assert!(search("how does ranking work", &SearchOptions::default()).is_ok());
    }

    const SAME_NAME_ROOT: &str = "/same-name";

    /// More same-name declarations than the symbol pool holds. The closest one sorts last by path.
    fn same_name_snapshot() -> Vec<IndexedEmbedding> {
        let declaration = |key: &str, embedding| {
            chunk(
                key,
                0,
                (1, 1),
                Some("open_index"),
                "fn open_index() {}",
                embedding,
            )
        };
        let method = |key: &str, ordinal, symbol, embedding| {
            chunk(
                key,
                ordinal,
                (1, 1),
                Some(symbol),
                "fn open() {}",
                embedding,
            )
        };
        (0..SYMBOL_POOL + 50)
            .map(|index| declaration(&format!("a/{index:03}.rs"), [0.0, 1.0]))
            .chain([declaration("z/defines.rs", [1.0, 0.0])])
            .chain((0..5).map(|index| method(&format!("m/{index}.rs"), 0, "open", [0.6, 0.8])))
            .chain([
                method("z/session.rs", 0, "SearchSession", [0.0, 1.0]),
                method("z/session.rs", 1, "open", [0.0, 1.0]),
            ])
            .collect()
    }

    fn check_same_name_pool(
        search: impl Fn(&str, &SearchOptions) -> Result<SearchReport, Box<dyn Error>>,
    ) {
        let report = search("open_index", &SearchOptions::default()).unwrap();
        assert_eq!(report.hits[0].path, "z/defines.rs");
        assert!(report.hits[0].score >= 1.0);
        let qualified = search("SearchSession::open", &SearchOptions::default()).unwrap();
        assert_eq!(
            (
                qualified.hits[0].path.as_str(),
                qualified.hits[0].start_line
            ),
            ("z/session.rs", Some(1))
        );
        assert!(qualified.hits[1..].iter().all(|hit| hit.score < 1.0));
    }

    const INDEXED_FILES: [&str; 3] = ["docs/guide.md", "src/rank.rs", "src/search.rs"];

    fn sorted(mut files: Vec<String>) -> Vec<String> {
        files.sort();
        files
    }

    fn sqlite_search(
        path: &Path,
        model: &IndexIdentity,
        query: &str,
        options: &SearchOptions,
    ) -> Result<SearchReport, Box<dyn Error>> {
        sqlite_search_at(path, ROOT, model, query, options)
    }

    fn sqlite_search_at(
        path: &Path,
        root: &str,
        model: &IndexIdentity,
        query: &str,
        options: &SearchOptions,
    ) -> Result<SearchReport, Box<dyn Error>> {
        let filter = options.validate()?;
        read_sqlite(path, root, model, |reader| {
            run_query(reader, query, &QUERY, options, &filter)
        })
    }

    /// Which query models a search accepts against a snapshot that `identity("one")` wrote.
    fn check_query_pairing(
        search: impl Fn(&IndexIdentity) -> Result<SearchReport, Box<dyn Error>>,
    ) {
        use crate::{models::CompatibleModel, storage::QueryPairing};

        let declares = |fingerprints: &[&str]| {
            fingerprints
                .iter()
                .map(|fingerprint| CompatibleModel {
                    model: format!("index model {fingerprint}"),
                    fingerprint: (*fingerprint).into(),
                })
                .collect()
        };
        let query_model = |fingerprint: &str, dimensions, compatible| IndexIdentity {
            backend: "qqi/f32".into(),
            fingerprint: fingerprint.into(),
            dimensions,
            source: "fixture query model".into(),
            pairing: Some(QueryPairing {
                model: "light/1".into(),
                index_model: "full/1".into(),
                compatible,
            }),
        };
        assert!(search(&query_model("light", 2, declares(&["other", "one"]))).is_ok());
        assert!(
            search(&IndexIdentity {
                pairing: query_model("one", 2, Vec::new()).pairing,
                ..identity("one")
            })
            .is_ok(),
            "a query model that is the stored model needs no declaration"
        );
        match failure(search(&query_model("light", 2, declares(&["other"])))) {
            SearchFailure::QueryModelIncompatible {
                query,
                index,
                configured_index,
                compatible,
            } => {
                assert_eq!(query, "light/1");
                assert_eq!(index, "model one on fixture with 2 dimensions");
                assert_eq!(configured_index, "full/1");
                assert_eq!(compatible, "index model other (other)");
            }
            other => panic!("unexpected failure: {other}"),
        }
        assert!(matches!(
            failure(search(&query_model("light", 3, declares(&["one"])))),
            SearchFailure::QueryModelIncompatible { .. }
        ));
        let mismatch = failure(search(&identity("two")));
        assert!(
            matches!(&mismatch, SearchFailure::ModelMismatch { stored, .. } if stored.contains("model one")),
            "{mismatch}"
        );
    }

    fn failure<T>(result: Result<T, Box<dyn Error>>) -> SearchFailure {
        let error = result.err().expect("search should fail");
        match error.downcast::<SearchFailure>() {
            Ok(failure) => *failure,
            Err(error) => panic!("unexpected error: {error}"),
        }
    }

    #[test]
    fn fuses_channels_against_a_sqlite_snapshot() {
        let scratch = tempfile::tempdir().unwrap();
        let path = resolve_sqlite_search_path(&scratch.path().join("index.db")).unwrap();
        let model = identity("one");
        let options = SearchOptions::default();
        assert!(sqlite_search(&path, &model, "rank", &options).is_err());
        assert!(!path.exists());
        init_sqlite(&path).unwrap();
        assert!(matches!(
            failure(sqlite_search(&path, &model, "rank", &options)),
            SearchFailure::MissingSnapshot
        ));
        write_sqlite(
            &path,
            ROOT,
            &model,
            ModelPolicy::RequireMatch,
            &full_write(snapshot()),
            || Ok(()),
        )
        .unwrap();
        check_query_pairing(|query_model| sqlite_search(&path, query_model, "rank", &options));
        let other = chunk("src/zzz.rs", 0, (1, 1), Some("rank"), "rank", [1.0, 0.0]);
        write_sqlite(
            &path,
            "/other",
            &model,
            ModelPolicy::RequireMatch,
            &full_write(vec![other]),
            || Ok(()),
        )
        .unwrap();
        let files = read_sqlite(&path, ROOT, &model, |reader| reader.indexed_files());
        assert_eq!(sorted(files.unwrap()), INDEXED_FILES);
        check_ranking(|query, options| sqlite_search(&path, &model, query, options));
        write_sqlite(
            &path,
            RANKED_ROOT,
            &model,
            ModelPolicy::RequireMatch,
            &ranked_write(),
            || Ok(()),
        )
        .unwrap();
        check_graph_component(|query, options| {
            let filter = options.validate()?;
            read_sqlite(&path, RANKED_ROOT, &model, |reader| {
                run_query(reader, query, &QUERY, options, &filter)
            })
        });
        write_sqlite(
            &path,
            SAME_NAME_ROOT,
            &model,
            ModelPolicy::RequireMatch,
            &full_write(same_name_snapshot()),
            || Ok(()),
        )
        .unwrap();
        check_same_name_pool(|query, options| {
            sqlite_search_at(&path, SAME_NAME_ROOT, &model, query, options)
        });

        write_sqlite(
            &path,
            ROOT,
            &model,
            ModelPolicy::RequireMatch,
            &full_write(snapshot().drain(2..3).collect()),
            || Ok(()),
        )
        .unwrap();
        let replaced = sqlite_search(&path, &model, "search_sqlite", &options).unwrap();
        assert_eq!(paths(&replaced), ["src/rank.rs"]);
        let connection = Connection::open(&path).unwrap();
        let counts: (i64, i64) = connection
            .query_row(
                "SELECT (SELECT count(*) FROM embeddings), (SELECT count(*) FROM embedding_terms)",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(counts.0, counts.1);
        drop(connection);
        let replacement = identity("two");
        assert!(matches!(
            failure(sqlite_search(&path, &replacement, "rank", &options)),
            SearchFailure::ModelMismatch { .. }
        ));
        write_sqlite(
            &path,
            ROOT,
            &replacement,
            ModelPolicy::Replace,
            &full_write(snapshot()),
            || Ok(()),
        )
        .unwrap();
        check_ranking(|query, options| sqlite_search(&path, &replacement, query, options));
        check_changed_since(|query, options| sqlite_search(&path, &replacement, query, options));
        check_include_summary(crate::storage::Target::Sqlite(&path), |query, options| {
            sqlite_search(&path, &replacement, query, options)
        });
        assert!(matches!(
            failure(sqlite_search(&path, &model, "rank", &options)),
            SearchFailure::ModelMismatch { .. }
        ));
    }

    #[test]
    fn asks_for_a_reindex_when_a_snapshot_predates_keyword_search() {
        let scratch = tempfile::tempdir().unwrap();
        let path = resolve_sqlite_search_path(&scratch.path().join("index.db")).unwrap();
        let connection = Connection::open(&path).unwrap();
        connection
            .execute_batch(
                &[
                    super::super::SQLITE_METADATA_MIGRATION,
                    super::super::SQLITE_EMBEDDINGS_MIGRATION,
                ]
                .concat(),
            )
            .unwrap();
        connection
            .execute(
                "INSERT INTO repositories VALUES (?1, 'fixture', 'one', 2)",
                [ROOT],
            )
            .unwrap();
        let vector: Vec<u8> = QUERY.iter().flat_map(|value| value.to_le_bytes()).collect();
        connection
            .execute(
                "INSERT INTO embeddings VALUES (?1, 'chunk', 'a.rs', 0, 'a', 1, 1, ?2)",
                rusqlite::params![ROOT, vector],
            )
            .unwrap();
        drop(connection);
        let model = identity("one");
        let options = SearchOptions::default();
        check_sqlite_model(&path, ROOT, &model, ModelPolicy::RequireMatch).unwrap();
        assert!(
            check_sqlite_model(&path, ROOT, &identity("two"), ModelPolicy::RequireMatch).is_err()
        );
        assert!(matches!(
            failure(sqlite_search(&path, &model, "a", &options)),
            SearchFailure::ReindexRequired
        ));
        init_sqlite(&path).unwrap();
        assert!(matches!(
            failure(sqlite_search(&path, &model, "a", &options)),
            SearchFailure::ReindexRequired
        ));
        assert!(matches!(
            failure(read_sqlite(&path, ROOT, &model, |reader| reader.indexed_files())),
            SearchFailure::ReindexRequired
        ));
        write_sqlite(
            &path,
            ROOT,
            &model,
            ModelPolicy::RequireMatch,
            &full_write(snapshot()),
            || Ok(()),
        )
        .unwrap();
        assert_eq!(
            sqlite_search(&path, &model, "search_sqlite", &options)
                .unwrap()
                .hits[0]
                .path,
            "src/search.rs"
        );
    }

    /// Runs only against an empty scratch database named by `CIDX_TEST_SCRATCH_DATABASE_URL`.
    #[test]
    fn fuses_channels_against_a_postgres_snapshot() {
        let Ok(connection) = std::env::var("CIDX_TEST_SCRATCH_DATABASE_URL") else {
            eprintln!("skipping: CIDX_TEST_SCRATCH_DATABASE_URL is not set");
            return;
        };
        let mut client = super::super::connect_postgres(&connection).unwrap();
        let existing: bool = client
            .query_one(
                "SELECT EXISTS (SELECT 1 FROM pg_catalog.pg_namespace WHERE nspname = 'cidx_rust')",
                &[],
            )
            .unwrap()
            .get(0);
        assert!(
            !existing,
            "the scratch database must not contain a cidx schema"
        );
        client
            .batch_execute(
                &[
                    super::super::POSTGRES_METADATA_MIGRATION,
                    super::super::POSTGRES_EMBEDDINGS_MIGRATION,
                ]
                .concat(),
            )
            .unwrap();
        client
            .execute(
                "INSERT INTO cidx_rust.repositories VALUES ($1, 'fixture', 'one', 2)",
                &[&ROOT],
            )
            .unwrap();
        client
            .execute(
                "INSERT INTO cidx_rust.embeddings
                 VALUES ($1, 'chunk', 'a.rs', 0, 'a', 1, 1, '[1,0]'::text::public.vector)",
                &[&ROOT],
            )
            .unwrap();
        client
            .batch_execute(super::super::POSTGRES_LEXICAL_MIGRATION)
            .unwrap();
        client
            .batch_execute(
                "INSERT INTO cidx_rust.repositories (root, backend, fingerprint, dimensions, lexical)
                 VALUES ('/legacy', 'fixture', 'one', 2, true);
                 INSERT INTO cidx_rust.embeddings
                     (root, kind, key, ordinal, title, start_line, end_line, embedding)
                 VALUES ('/legacy', 'chunk', 'a.rs', 0, 'a', 1, 1, '[1,0]'::text::public.vector)",
            )
            .unwrap();
        drop(client);
        let model = identity("one");
        let search = |query: &str, options: &SearchOptions| {
            let filter = options.validate()?;
            read_postgres(&connection, ROOT, &model, |reader| {
                run_query(reader, query, &QUERY, options, &filter)
            })
        };
        assert!(matches!(
            failure(search("a", &SearchOptions::default())),
            SearchFailure::ReindexRequired
        ));
        let target = crate::storage::Target::Postgres(&connection);
        crate::storage::shared_checks::check_keyword_snapshot_upgrade(target, || {
            use crate::storage::{
                POSTGRES_FILE_STATE_MIGRATION, POSTGRES_GRAPH_MIGRATION,
                POSTGRES_SUMMARIES_MIGRATION,
                shared_checks::{check_registry_upgrade, registry_upgrade_fixture},
            };
            let mut db = super::super::connect_postgres(&connection).unwrap();
            db.batch_execute(
                &[
                    POSTGRES_FILE_STATE_MIGRATION,
                    POSTGRES_GRAPH_MIGRATION,
                    POSTGRES_SUMMARIES_MIGRATION,
                ]
                .concat(),
            )
            .unwrap();
            db.batch_execute(&registry_upgrade_fixture(
                "cidx_rust.",
                "'[1,0]'::public.vector",
            ))
            .unwrap();
            check_registry_upgrade(target, || {
                init_postgres(&connection).unwrap();
            });
            let has_vectors_column: bool = db
                .query_one(
                    "SELECT EXISTS (SELECT 1 FROM information_schema.columns
                 WHERE table_schema = 'cidx_rust' AND table_name = 'repositories'
                   AND column_name = 'vectors')",
                    &[],
                )
                .unwrap()
                .get(0);
            assert!(!has_vectors_column);
        });
        assert!(matches!(
            failure(search("a", &SearchOptions::default())),
            SearchFailure::ReindexRequired
        ));
        let indexed_files =
            || read_postgres(&connection, ROOT, &model, |reader| reader.indexed_files());
        assert!(matches!(
            failure(indexed_files()),
            SearchFailure::ReindexRequired
        ));
        write_postgres(
            &connection,
            ROOT,
            &model,
            ModelPolicy::RequireMatch,
            &full_write(snapshot()),
            || Ok(()),
        )
        .unwrap();
        let other = chunk("src/zzz.rs", 0, (1, 1), Some("rank"), "rank", [1.0, 0.0]);
        write_postgres(
            &connection,
            "/other",
            &model,
            ModelPolicy::RequireMatch,
            &full_write(vec![other]),
            || Ok(()),
        )
        .unwrap();
        assert_eq!(sorted(indexed_files().unwrap()), INDEXED_FILES);
        check_query_pairing(|query_model| {
            let options = SearchOptions::default();
            let filter = options.validate()?;
            read_postgres(&connection, ROOT, query_model, |reader| {
                run_query(reader, "rank", &QUERY, &options, &filter)
            })
        });
        check_ranking(search);
        write_postgres(
            &connection,
            RANKED_ROOT,
            &model,
            ModelPolicy::RequireMatch,
            &ranked_write(),
            || Ok(()),
        )
        .unwrap();
        check_graph_component(|query, options| {
            let filter = options.validate()?;
            read_postgres(&connection, RANKED_ROOT, &model, |reader| {
                run_query(reader, query, &QUERY, options, &filter)
            })
        });
        write_postgres(
            &connection,
            SAME_NAME_ROOT,
            &model,
            ModelPolicy::RequireMatch,
            &full_write(same_name_snapshot()),
            || Ok(()),
        )
        .unwrap();
        check_same_name_pool(|query, options| {
            let filter = options.validate()?;
            read_postgres(&connection, SAME_NAME_ROOT, &model, |reader| {
                run_query(reader, query, &QUERY, options, &filter)
            })
        });
        let replacement = identity("two");
        assert!(
            write_postgres(
                &connection,
                ROOT,
                &replacement,
                ModelPolicy::RequireMatch,
                &full_write(Vec::new()),
                || Ok(())
            )
            .is_err()
        );
        write_postgres(
            &connection,
            ROOT,
            &replacement,
            ModelPolicy::Replace,
            &full_write(snapshot()),
            || Ok(()),
        )
        .unwrap();
        assert!(matches!(
            failure(search("rank", &SearchOptions::default())),
            SearchFailure::ModelMismatch { .. }
        ));
        check_ranking(|query, options| {
            let filter = options.validate()?;
            read_postgres(&connection, ROOT, &replacement, |reader| {
                run_query(reader, query, &QUERY, options, &filter)
            })
        });
        check_changed_since(|query, options| {
            let filter = options.validate()?;
            read_postgres(&connection, ROOT, &replacement, |reader| {
                run_query(reader, query, &QUERY, options, &filter)
            })
        });
        check_include_summary(
            crate::storage::Target::Postgres(&connection),
            |query, options| {
                let filter = options.validate()?;
                read_postgres(&connection, ROOT, &replacement, |reader| {
                    run_query(reader, query, &QUERY, options, &filter)
                })
            },
        );

        let target = crate::storage::Target::Postgres(&connection);
        crate::storage::shared_checks::check_incremental_writes(
            target,
            |root| {
                let mut client = super::super::connect_postgres(&connection).unwrap();
                client
                    .query(
                        "SELECT key, ordinal::bigint,
                                array_to_string(tsvector_to_array(terms), ' ')
                         FROM cidx_rust.embeddings WHERE root = $1 AND kind = 'chunk'
                         ORDER BY key COLLATE \"C\", ordinal",
                        &[&root],
                    )
                    .unwrap()
                    .iter()
                    .map(|row| (row.get(0), row.get(1), row.get(2)))
                    .collect()
            },
            |root| {
                let mut client = super::super::connect_postgres(&connection).unwrap();
                client
                    .query(
                        "SELECT path, revision FROM cidx_rust.files WHERE root = $1
                         ORDER BY path COLLATE \"C\"",
                        &[&root],
                    )
                    .unwrap()
                    .iter()
                    .map(|row| (row.get(0), row.get(1)))
                    .collect()
            },
        );
        crate::storage::shared_checks::check_graph_writes(target);
        crate::storage::shared_checks::check_summary_writes(target);
        crate::storage::registry::tests::check_registry(target);
        crate::storage::export::tests::check_generation(target);
        crate::storage::shared_checks::check_prune(target, || {
            let mut client = super::super::connect_postgres(&connection).unwrap();
            client
                .execute(
                    "INSERT INTO cidx_rust.embeddings (root, kind, key, ordinal, title, embedding)
                     VALUES ('/present', 'chunk', 'stray.rs', 0, 'stray', '[1,0]'::text::public.vector)",
                    &[],
                )
                .unwrap();
        });
    }
}
