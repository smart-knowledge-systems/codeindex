use std::{error::Error, io, path::Path};

use ignore::gitignore::Gitignore;
use postgres::{IsolationLevel, fallible_iterator::FallibleIterator, types::Type};
use rusqlite::{Connection, OpenFlags, params_from_iter, types::Value};
use serde::Serialize;

use super::{
    SqliteState, Target, check_sqlite_header, check_version, connect_postgres,
    graph::GRAPH_SCHEMA_VERSION, keyword_scope, keyword_terms, migrate_sqlite, open_sqlite,
    registry, resolve_sqlite_search_path, sqlite_state, summaries,
};

pub(crate) struct Options<'a> {
    pub(crate) include_embeddings: bool,
    pub(crate) redact_commits: bool,
    pub(crate) exclude: &'a Gitignore,
}

#[derive(Serialize)]
pub(crate) struct Report {
    pub(crate) output: std::path::PathBuf,
    pub(crate) files: usize,
    pub(crate) embeddings_included: bool,
    pub(crate) commits_redacted: bool,
}

enum Source<'a, 'client> {
    Sqlite(&'a rusqlite::Transaction<'client>),
    Postgres(&'a mut postgres::Transaction<'client>),
}

impl Source<'_, '_> {
    fn rows(
        &mut self,
        table: &str,
        columns: &str,
        root: &str,
        mut visit: impl FnMut(Vec<Value>) -> Result<(), Box<dyn Error>>,
    ) -> Result<(), Box<dyn Error>> {
        match self {
            Self::Sqlite(tx) => {
                let mut query =
                    tx.prepare(&format!("SELECT {columns} FROM {table} WHERE root = ?1"))?;
                let width = query.column_count();
                let mut rows = query.query([root])?;
                while let Some(row) = rows.next()? {
                    visit(
                        (0..width)
                            .map(|index| row.get(index))
                            .collect::<Result<_, _>>()?,
                    )?;
                }
            }
            Self::Postgres(tx) => {
                let columns = columns.replace(", embedding", ", embedding::text AS vector_text");
                let sql = format!("SELECT {columns} FROM cidx_rust.{table} WHERE root = $1");
                let mut rows = tx.query_raw(&sql, [root])?;
                while let Some(row) = rows.next()? {
                    visit(
                        row.columns()
                            .iter()
                            .enumerate()
                            .map(|(index, column)| {
                                if column.name() == "vector_text" {
                                    let text: &str = row.try_get(index)?;
                                    let vector: Vec<f32> = serde_json::from_str(text)?;
                                    return Ok(Value::Blob(
                                        vector
                                            .iter()
                                            .flat_map(|value| value.to_le_bytes())
                                            .collect(),
                                    ));
                                }
                                macro_rules! optional {
                                    ($type:ty, $convert:expr) => {
                                        row.try_get::<_, Option<$type>>(index)?
                                            .map_or(Value::Null, $convert)
                                    };
                                }
                                Ok::<_, Box<dyn Error>>(match *column.type_() {
                                    Type::TEXT => optional!(String, Value::Text),
                                    Type::BOOL => {
                                        optional!(bool, |value| Value::Integer(i64::from(value)))
                                    }
                                    Type::INT4 => {
                                        optional!(i32, |value| Value::Integer(i64::from(value)))
                                    }
                                    Type::INT8 => optional!(i64, Value::Integer),
                                    Type::FLOAT8 => optional!(f64, Value::Real),
                                    _ => {
                                        return Err(io::Error::other(
                                            "unsupported PostgreSQL snapshot column",
                                        )
                                        .into());
                                    }
                                })
                            })
                            .collect::<Result<_, _>>()?,
                    )?;
                }
            }
        }
        Ok(())
    }
}

fn text(value: &Value) -> &str {
    match value {
        Value::Text(text) => text,
        _ => "",
    }
}

fn excluded(options: &Options<'_>, path: &str) -> bool {
    options
        .exclude
        .matched_path_or_any_parents(path, false)
        .is_ignore()
}

fn placeholders(columns: &str) -> String {
    columns
        .split(',')
        .map(|_| "?")
        .collect::<Vec<_>>()
        .join(", ")
}

fn copy(
    source: &mut Source<'_, '_>,
    destination: &Connection,
    root: &str,
    version: i32,
    options: &Options<'_>,
) -> Result<usize, Box<dyn Error>> {
    const REPOSITORY: &str = "root, backend, fingerprint, dimensions, lexical, revision,
        rules, rules_sha256, eligible_files, indexed_files, indexed_at, updated_at, generation,
        max_tokens, chunker_version, graph, summaries";
    const FILES: &str = "root, path, sha256, chunks, indexed_at, revision, graph_rank";
    const EMBEDDINGS: &str =
        "root, kind, key, ordinal, title, start_line, end_line, symbol, content, committed_at";
    const EDGES: &str = "root, from_path, ordinal, kind, from_symbol, line, target, qualifier, to_path, resolution, candidates";
    let current_graph = version >= GRAPH_SCHEMA_VERSION;
    let edges = if current_graph {
        format!("{EDGES}, imported, exported")
    } else {
        EDGES.to_owned()
    };

    let filtering = !options.exclude.is_empty();
    let mut found = false;
    source.rows("repositories", REPOSITORY, root, |mut row| {
        found = true;
        if options.redact_commits {
            row[5] = Value::Null;
        }
        if filtering || !current_graph {
            row[15] = Value::Integer(0);
        }
        destination.execute(
            &format!(
                "INSERT INTO repositories ({REPOSITORY}, vectors) VALUES ({}, ?)",
                placeholders(REPOSITORY)
            ),
            params_from_iter(
                row.into_iter()
                    .chain([Value::Integer(i64::from(options.include_embeddings))]),
            ),
        )?;
        Ok(())
    })?;
    if !found {
        return Err(io::Error::other(
            "no snapshot for the selected directory. Run cidx index first",
        )
        .into());
    }

    let mut files = 0;
    let mut insert_file = destination.prepare(&format!(
        "INSERT INTO files ({FILES}) VALUES ({})",
        placeholders(FILES)
    ))?;
    source.rows("files", FILES, root, |mut row| {
        if !excluded(options, text(&row[1])) {
            if options.redact_commits {
                row[5] = Value::Null;
            }
            if filtering {
                row[6] = Value::Null;
            }
            insert_file.execute(params_from_iter(row))?;
            files += 1;
        }
        Ok(())
    })?;

    let mut insert_embedding = destination.prepare(&format!(
        "INSERT INTO embeddings ({EMBEDDINGS}, embedding) VALUES ({}, ?)",
        placeholders(EMBEDDINGS),
    ))?;
    let mut insert_terms = destination.prepare(
        "INSERT INTO embedding_terms (names, body, scope, root, kind, key, ordinal)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
    )?;
    let scope = keyword_scope(root);
    let columns = if options.include_embeddings {
        format!("{EMBEDDINGS}, embedding")
    } else {
        EMBEDDINGS.to_owned()
    };
    source.rows("embeddings", &columns, root, |mut row| {
        let kind = text(&row[1]);
        let key = text(&row[2]);
        if (kind == "commit" && options.redact_commits)
            || (kind == "chunk" && excluded(options, key))
        {
            return Ok(());
        }
        let symbol = match &row[7] {
            Value::Text(symbol) => Some(symbol.as_str()),
            _ => None,
        };
        let (names, body) = keyword_terms(kind, key, symbol, text(&row[4]), text(&row[8]));
        insert_terms.execute(rusqlite::params![
            names.join(" "),
            body.join(" "),
            scope,
            root,
            kind,
            key,
            row[3]
        ])?;
        if !options.include_embeddings {
            row.push(Value::Blob(Vec::new()));
        }
        insert_embedding.execute(params_from_iter(row))?;
        Ok(())
    })?;

    if filtering {
        // Stored graph targets can name excluded files even when the source file was kept.
        destination.execute(
            "UPDATE repositories
             SET eligible_files = CASE WHEN eligible_files IS NOT NULL THEN ?2 END,
                 indexed_files = CASE WHEN indexed_files IS NOT NULL THEN ?2 END
             WHERE root = ?1",
            rusqlite::params![root, i64::try_from(files)?],
        )?;
        let summaries = summaries::plan_sqlite(destination, root)?;
        summaries::write_sqlite(destination, root, &summaries)?;
    } else {
        let mut insert_edge = destination.prepare(&format!(
            "INSERT INTO edges ({edges}) VALUES ({})",
            placeholders(&edges)
        ))?;
        source.rows("edges", &edges, root, |row| {
            insert_edge.execute(params_from_iter(row))?;
            Ok(())
        })?;
        let mut insert_dir = destination
            .prepare("INSERT INTO directories (root, path, summary) VALUES (?1, ?2, ?3)")?;
        source.rows("directories", "root, path, summary", root, |row| {
            insert_dir.execute(params_from_iter(row))?;
            Ok(())
        })?;
    }
    Ok(files)
}

fn check_source_version(backend: &str, version: i32) -> Result<(), Box<dyn Error>> {
    if version != 6 {
        check_version(backend, version)?;
    }
    Ok(())
}

pub(crate) fn snapshot(
    target: Target<'_>,
    root: &str,
    output: &Path,
    options: &Options<'_>,
) -> Result<Report, Box<dyn Error>> {
    let output = resolve_sqlite_search_path(output)?;
    if output.symlink_metadata().is_ok() {
        return Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            "export destination already exists",
        )
        .into());
    }
    let directory = output
        .parent()
        .ok_or_else(|| io::Error::other("export path has no parent"))?;
    let temp = tempfile::NamedTempFile::new_in(directory)?;
    let mut db = open_sqlite(temp.path())?;
    let destination = db.transaction()?;
    migrate_sqlite(&destination)?;
    let files = match target {
        Target::Sqlite(path) => {
            let path = resolve_sqlite_search_path(path)?;
            check_sqlite_header(&path)?;
            let mut db = Connection::open_with_flags(
                path,
                OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NOFOLLOW,
            )?;
            db.pragma_update(None, "trusted_schema", false)?;
            let tx = db.transaction()?;
            let SqliteState::Owned(version) = sqlite_state(&tx)? else {
                return Err(io::Error::other("no cidx snapshot to export").into());
            };
            check_source_version("SQLite", version)?;
            if version >= 7 && options.include_embeddings {
                use rusqlite::OptionalExtension;
                let vectors = tx
                    .query_row(
                        "SELECT vectors FROM repositories WHERE root = ?1",
                        [root],
                        |row| row.get(0),
                    )
                    .optional()?;
                if vectors == Some(false) {
                    return Err(
                        io::Error::other("the source snapshot has redacted embeddings").into(),
                    );
                }
            }
            copy(
                &mut Source::Sqlite(&tx),
                &destination,
                root,
                version,
                options,
            )?
        }
        Target::Postgres(connection) => {
            let mut db = connect_postgres(connection)?;
            let mut tx = db
                .build_transaction()
                .read_only(true)
                .isolation_level(IsolationLevel::RepeatableRead)
                .start()?;
            tx.batch_execute("SET LOCAL search_path = pg_catalog")?;
            let version = registry::pg_version(&mut tx)?
                .ok_or_else(|| io::Error::other("no cidx snapshot to export"))?;
            check_source_version("PostgreSQL", version)?;
            copy(
                &mut Source::Postgres(&mut tx),
                &destination,
                root,
                version,
                options,
            )?
        }
    };
    destination.execute(
        "UPDATE snapshot_generation SET value = (SELECT max(generation) FROM repositories)
         WHERE singleton = 1",
        [],
    )?;
    destination.commit()?;
    drop(db);
    temp.persist_noclobber(&output)
        .map_err(|error| error.error)?;
    Ok(Report {
        output,
        files,
        embeddings_included: options.include_embeddings,
        commits_redacted: options.redact_commits,
    })
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use crate::retrieval::SearchFailure;
    use crate::storage::{ModelPolicy, full_write, read_state, shared_checks};

    #[test]
    fn sqlite_export_preserves_snapshot_generation() {
        let scratch = tempfile::tempdir().unwrap();
        check_generation(Target::Sqlite(&scratch.path().join("source.db")));
    }

    pub(in crate::storage) fn check_generation(source: Target<'_>) {
        let root = "/export-generation";
        let scratch = tempfile::tempdir().unwrap();
        let output = scratch.path().join("export.db");
        let model = shared_checks::identity("export");
        let policy = ModelPolicy::RequireMatch;
        let mut rebuild = full_write(vec![shared_checks::chunk("lib.rs", 0, "fn sample() {}")]);
        let generation = |target| {
            read_state(target, root)
                .unwrap()
                .unwrap()
                .snapshot
                .unwrap()
                .generation
        };
        shared_checks::write(source, root, &model, policy, &rebuild).unwrap();
        snapshot(
            source,
            root,
            &output,
            &Options {
                include_embeddings: true,
                redact_commits: false,
                exclude: &Gitignore::empty(),
            },
        )
        .unwrap();

        let exported = Target::Sqlite(&output);
        let original = generation(source);
        assert_eq!(generation(exported), original);
        rebuild.base_generation = Some(original);
        shared_checks::write(exported, root, &model, policy, &rebuild).unwrap();
        assert!(generation(exported) > original);
        let stale = shared_checks::write(exported, root, &model, policy, &rebuild).unwrap_err();
        assert!(matches!(
            stale.downcast_ref::<SearchFailure>(),
            Some(SearchFailure::SnapshotChanged)
        ));
    }
}
