use std::{collections::BTreeMap, error::Error, fmt::Write};

use serde::Serialize;

use crate::{
    lexical::{self, QueryPlan},
    ranking::{self, Components, EntryKind, PathFilter},
    storage::{CandidateQuery, SnapshotReader},
};

pub(crate) const DEFAULT_LIMIT: u32 = 10;
pub(crate) const MAX_LIMIT: u32 = 50;
/// EmbeddingGemma 2 scores unrelated code near cosine 0.6, so no fixed threshold separates
/// relevance across queries. Callers opt in to a cutoff, and 1 keeps only exact symbols.
pub(crate) const DEFAULT_MIN_SCORE: f64 = 0.0;
pub(crate) const MAX_BATCH_QUERIES: usize = 10;
const MAX_QUERY_BYTES: usize = 16 * 1024;
const MAX_MIN_SCORE: f64 = 2.0;

/// Legacy options that search does not implement yet, by snake_case name.
#[cfg(feature = "inference")]
const UNSUPPORTED_OPTIONS: &[(&str, &str)] = &[
    ("since", "the since option is not supported yet"),
    (
        "include_skeleton",
        "the include_skeleton option is not supported yet",
    ),
];

#[derive(Clone, Serialize)]
pub(crate) struct SearchHit {
    #[serde(rename = "type")]
    pub(crate) kind: EntryKind,
    pub(crate) path: String,
    pub(crate) title: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) repo: Option<String>,
    pub(crate) in_project: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) start_line: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) end_line: Option<u64>,
    pub(crate) score: f64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) snippet: Option<String>,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub(crate) snippet_truncated: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) explain: Option<Components>,
}

#[derive(Clone, Serialize)]
pub(crate) struct SearchReport {
    pub(crate) hits: Vec<SearchHit>,
    pub(crate) truncated: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) scope_note: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) explain: Option<QueryPlan>,
    /// The summary of each directory that holds a file hit, by directory path with `.` for the
    /// root. Present when the request asks for summaries.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) summaries: Option<BTreeMap<String, String>>,
    /// Ranked results that the minimum score removed.
    #[serde(skip)]
    pub(crate) below_min_score: usize,
}

#[cfg(feature = "inference")]
#[derive(Serialize)]
pub(crate) struct BatchEntry {
    pub(crate) query: String,
    #[serde(flatten)]
    pub(crate) report: SearchReport,
}

#[derive(Debug)]
pub(crate) enum SearchFailure {
    MissingSnapshot,
    VectorsRedacted,
    /// Names the loaded model's source and the stored model.
    ModelMismatch {
        loaded: String,
        stored: String,
    },
    /// A query model that neither is the index model nor declares it.
    QueryModelIncompatible {
        query: String,
        index: String,
        configured_index: String,
        compatible: String,
    },
    IndexUnavailable,
    ReindexRequired,
    /// The snapshot was written before cidx recorded file state and coverage.
    CoverageRequired,
    /// Another write changed the snapshot after this one read it. Retrying plans again.
    SnapshotChanged,
    #[cfg(feature = "inference")]
    ScopeChanged,
    InvalidQuery(&'static str),
    #[cfg(feature = "inference")]
    UnknownOption(String),
}

impl std::fmt::Display for SearchFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::VectorsRedacted => "embeddings were redacted from this snapshot. Run cidx index to make it searchable",
            Self::MissingSnapshot => "no snapshot for the selected directory. Run cidx index first",
            Self::ModelMismatch { loaded, stored } => {
                return write!(
                    f,
                    "the repository uses a different embedding model or dimensions than {loaded}: the index holds {stored}"
                );
            }
            Self::QueryModelIncompatible {
                query,
                index,
                configured_index,
                compatible,
            } => {
                return write!(
                    f,
                    "query model {query} cannot search this index, which holds vectors from {index}. {query} declares compatibility with {compatible}, and the configured index model is {configured_index}"
                );
            }
            Self::IndexUnavailable => {
                "could not open the configured index. Check its location and access"
            }
            Self::ReindexRequired => {
                "the index predates keyword search. Run cidx index again to rebuild it"
            }
            Self::CoverageRequired => {
                "the index predates file tracking. Run cidx index again to record it"
            }
            Self::SnapshotChanged => {
                "another write changed the snapshot while this one was prepared. Run the command again"
            }
            #[cfg(feature = "inference")]
            Self::ScopeChanged => {
                "the repository directory changed. Restart search with the intended directory"
            }
            Self::InvalidQuery(message) => message,
            #[cfg(feature = "inference")]
            Self::UnknownOption(name) => {
                return write!(f, "unknown search option {name}");
            }
        })
    }
}

impl std::error::Error for SearchFailure {}

/// Options shared by the CLI and both MCP search tools.
pub(crate) struct SearchOptions {
    pub(crate) limit: u32,
    pub(crate) min_score: f64,
    pub(crate) languages: Vec<String>,
    pub(crate) directories: Vec<String>,
    pub(crate) include_snippet: bool,
    pub(crate) explain: bool,
    /// Attach the stored summary of each directory that holds a file hit.
    pub(crate) include_summary: bool,
    /// Keeps only files whose current content was indexed at or after this Unix millisecond.
    pub(crate) changed_since: Option<i64>,
    #[cfg(feature = "inference")]
    pub(crate) scope: crate::retrieval_scope::Scope,
}

impl Default for SearchOptions {
    fn default() -> Self {
        Self {
            limit: DEFAULT_LIMIT,
            min_score: DEFAULT_MIN_SCORE,
            languages: Vec::new(),
            directories: Vec::new(),
            include_snippet: false,
            explain: false,
            include_summary: false,
            changed_since: None,
            #[cfg(feature = "inference")]
            scope: crate::retrieval_scope::Scope::default(),
        }
    }
}

impl SearchOptions {
    pub(crate) fn validate(&self) -> Result<PathFilter, SearchFailure> {
        if !(1..=MAX_LIMIT).contains(&self.limit) {
            return Err(SearchFailure::InvalidQuery(
                "search limit must be between 1 and 50",
            ));
        }
        if !(0.0..=MAX_MIN_SCORE).contains(&self.min_score) {
            return Err(SearchFailure::InvalidQuery(
                "minimum score must be between 0 and 2",
            ));
        }
        PathFilter::new(&self.languages, &self.directories).map_err(SearchFailure::InvalidQuery)
    }
}

/// Rejects an option that search does not accept, written in snake_case or camelCase.
#[cfg(feature = "inference")]
pub(crate) fn reject_option(name: &str) -> SearchFailure {
    let snake = name.chars().fold(String::new(), |mut snake, c| {
        if c.is_ascii_uppercase() {
            snake.push('_');
        }
        snake.push(c.to_ascii_lowercase());
        snake
    });
    UNSUPPORTED_OPTIONS
        .iter()
        .find(|(option, _)| *option == snake)
        .map_or_else(
            || SearchFailure::UnknownOption(name.to_owned()),
            |(_, message)| SearchFailure::InvalidQuery(message),
        )
}

pub(crate) fn validate_query(query: &str) -> Result<&str, SearchFailure> {
    let trimmed = query.trim();
    if trimmed.is_empty() || query.len() > MAX_QUERY_BYTES {
        return Err(SearchFailure::InvalidQuery(
            "search query must contain text and be at most 16 KiB",
        ));
    }
    Ok(trimmed)
}

pub(crate) fn validate_queries(queries: &[String]) -> Result<(), SearchFailure> {
    if !(1..=MAX_BATCH_QUERIES).contains(&queries.len()) {
        return Err(SearchFailure::InvalidQuery(
            "batch search takes between 1 and 10 queries",
        ));
    }
    queries
        .iter()
        .try_for_each(|query| validate_query(query).map(drop))
}

/// Distinct trimmed queries in first-seen order, and the position of each request's answer.
#[cfg(any(feature = "inference", test))]
pub(crate) fn distinct_queries(queries: &[String]) -> (Vec<&str>, Vec<usize>) {
    let mut unique: Vec<&str> = Vec::new();
    let positions = queries
        .iter()
        .map(|query| {
            let query = query.trim();
            unique
                .iter()
                .position(|seen| *seen == query)
                .unwrap_or_else(|| {
                    unique.push(query);
                    unique.len() - 1
                })
        })
        .collect();
    (unique, positions)
}

/// Ranks one embedded query against an open snapshot.
pub(crate) fn run_query(
    reader: &mut dyn SnapshotReader,
    query: &str,
    vector: &[f32],
    options: &SearchOptions,
    filter: &PathFilter,
) -> Result<SearchReport, Box<dyn Error>> {
    let restricted;
    let filter = match options.changed_since {
        Some(since) => {
            let changed = reader.changed_files(since)?;
            restricted = filter.restricted_to(changed.into_iter().map(|(path, _)| path).collect());
            &restricted
        }
        None => filter,
    };
    let plan = lexical::plan(query);
    let mut candidates = reader.candidates(&CandidateQuery {
        vector,
        plan: &plan,
        filter,
    })?;
    let files: std::collections::BTreeSet<&str> = candidates
        .iter()
        .filter(|candidate| candidate.kind == EntryKind::File)
        .map(|candidate| candidate.key.as_str())
        .collect();
    let ranks = reader.graph_ranks(&files.into_iter().collect::<Vec<_>>())?;
    for candidate in &mut candidates {
        if candidate.kind == EntryKind::File {
            candidate.graph = ranks.get(&candidate.key).copied().unwrap_or_default();
        }
    }
    let (ranked, below): (Vec<_>, Vec<_>) = ranking::rank(
        candidates,
        plan.keyword_weight,
        &plan.symbols,
        ranking::GRAPH_WEIGHT,
    )
    .into_iter()
    .partition(|entry| entry.score >= options.min_score);
    let limit = options.limit as usize;
    let truncated = ranked.len() > limit;
    let mut hits = Vec::with_capacity(limit.min(ranked.len()));
    for entry in ranked.into_iter().take(limit) {
        let (snippet, snippet_truncated) = match (options.include_snippet, entry.lines) {
            (true, Some((start, _))) => {
                let content = reader.chunk_content(&entry.key, entry.ordinal)?;
                let (text, truncated) = ranking::snippet(&content, start);
                (Some(text), truncated)
            }
            _ => (None, false),
        };
        hits.push(SearchHit {
            kind: entry.kind,
            path: entry.key,
            title: entry.title,
            repo: None,
            in_project: true,
            start_line: entry.lines.map(|(start, _)| start),
            end_line: entry.lines.map(|(_, end)| end),
            score: entry.score,
            snippet,
            snippet_truncated,
            explain: options.explain.then_some(entry.components),
        });
    }
    let summaries = if options.include_summary {
        let directories: std::collections::BTreeSet<&str> = hits
            .iter()
            .filter(|hit| hit.kind == EntryKind::File)
            .map(|hit| crate::intent::parent(&hit.path))
            .collect();
        Some(reader.directory_summaries(&directories.into_iter().collect::<Vec<_>>())?)
    } else {
        None
    };
    Ok(SearchReport {
        hits,
        truncated,
        scope_note: None,
        explain: options.explain.then_some(plan),
        summaries,
        below_min_score: below.len(),
    })
}

impl SearchHit {
    fn repo_prefix(&self) -> String {
        self.repo
            .as_ref()
            .filter(|_| !self.in_project)
            .map(|repo| format!("{repo}:"))
            .unwrap_or_default()
    }
}

impl SearchReport {
    /// Names the cause of an empty result without blaming a cutoff or filter that removed nothing.
    pub(crate) fn empty_reason(&self, filter: &PathFilter) -> &'static str {
        if self.below_min_score > 0 {
            "no results reached --min-score. Lower it to see weaker matches"
        } else if !filter.is_empty() {
            "no indexed files match the --lang, --dir and --changed-since filters"
        } else {
            "the index holds no files or commits for this directory"
        }
    }

    /// One `path:line:score` line per hit, or `hash:score` for a commit.
    pub(crate) fn compact(&self) -> String {
        self.hits.iter().fold(String::new(), |mut output, hit| {
            let line = hit
                .start_line
                .map(|line| format!(":{line}"))
                .unwrap_or_default();
            let repo = hit.repo_prefix();
            let _ = writeln!(output, "{repo}{}{line}:{:.3}", hit.path, hit.score);
            output
        })
    }

    pub(crate) fn pretty(&self) -> String {
        let mut output = String::new();
        if let Some(plan) = &self.explain {
            let _ = writeln!(
                output,
                "[query] identifier_density={:.3} keyword_weight={:.3} terms={} symbols={}",
                plan.identifier_density,
                plan.keyword_weight,
                plan.terms.join(","),
                plan.symbols
                    .iter()
                    .map(ToString::to_string)
                    .collect::<Vec<_>>()
                    .join(","),
            );
        }
        for hit in &self.hits {
            let lines = match (hit.start_line, hit.end_line) {
                (Some(start), Some(end)) => format!(" L{start}-L{end}"),
                _ => String::new(),
            };
            let kind = match hit.kind {
                EntryKind::File => "file",
                EntryKind::Commit => "commit",
            };
            let repo = hit.repo_prefix();
            let _ = writeln!(
                output,
                "{repo}{}{lines}  ({kind})  score={:.3}  {}",
                hit.path, hit.score, hit.title
            );
            if let Some(components) = &hit.explain {
                let _ = writeln!(
                    output,
                    "  [explain] semantic={:.3} keyword={:.3} keyword_weight={:.3} exact_symbol={}{}{}",
                    components.semantic,
                    components.keyword,
                    components.keyword_weight,
                    components.exact_symbol,
                    components
                        .graph
                        .zip(components.graph_weight)
                        .map(|(graph, weight)| format!(
                            " graph={graph:.3} graph_weight={weight:.3}"
                        ))
                        .unwrap_or_default(),
                    components
                        .commit_weight
                        .map(|weight| format!(" commit_weight={weight:.3}"))
                        .unwrap_or_default(),
                );
            }
            if let Some(snippet) = &hit.snippet {
                for line in snippet.lines() {
                    let _ = writeln!(output, "  {line}");
                }
                if hit.snippet_truncated {
                    let _ = writeln!(output, "  ...");
                }
            }
        }
        for (directory, summary) in self.summaries.iter().flatten() {
            let _ = writeln!(output, "[summary] {directory}: {summary}");
        }
        if self.truncated {
            let _ = writeln!(output, "(more results omitted; raise --top-n)");
        }
        output
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_shared_search_options_before_any_model_work() {
        assert!(SearchOptions::default().validate().unwrap().is_empty());
        let invalid = [
            SearchOptions {
                limit: 0,
                ..SearchOptions::default()
            },
            SearchOptions {
                limit: MAX_LIMIT + 1,
                ..SearchOptions::default()
            },
            SearchOptions {
                min_score: f64::NAN,
                ..SearchOptions::default()
            },
            SearchOptions {
                min_score: -0.1,
                ..SearchOptions::default()
            },
            SearchOptions {
                directories: vec!["../outside".into()],
                ..SearchOptions::default()
            },
        ];
        assert!(invalid.iter().all(|options| options.validate().is_err()));
        assert_eq!(validate_query("  needle \n").unwrap(), "needle");
        assert!(validate_query(" ").is_err());
        assert!(validate_query(&"x".repeat(MAX_QUERY_BYTES + 1)).is_err());
        assert!(validate_queries(&[]).is_err());
        assert!(validate_queries(&vec!["q".to_owned(); MAX_BATCH_QUERIES + 1]).is_err());
        assert!(validate_queries(&["a".into(), " ".into()]).is_err());
        assert!(validate_queries(&["a".into(), "a".into()]).is_ok());
        assert_eq!(DEFAULT_LIMIT, SearchOptions::default().limit);
    }

    #[test]
    fn answers_each_batch_query_in_request_order_from_distinct_queries() {
        let queries = ["b".into(), " a".into(), "b ".into(), "a".into(), "c".into()];
        assert_eq!(
            distinct_queries(&queries),
            (vec!["b", "a", "c"], vec![0, 1, 0, 1, 2])
        );
    }
}

#[cfg(feature = "inference")]
mod infer {
    use std::{
        error::Error,
        io,
        path::{Path, PathBuf},
    };

    use gemlet::Input;

    use crate::{
        location::Location,
        model::{self, Embedder},
        model_settings::ModelSettings,
        retrieval_scope::{Scope, SearchRoot},
        storage::{self, IndexIdentity},
    };

    use super::{
        BatchEntry, SearchFailure, SearchOptions, SearchReport, distinct_queries, run_query,
        validate_queries, validate_query,
    };

    pub(crate) struct SearchScope {
        pub(crate) path: PathBuf,
        pub(crate) db: Option<PathBuf>,
        pub(crate) postgres: bool,
        pub(crate) model_dir: Option<PathBuf>,
        pub(crate) models: ModelSettings,
    }

    pub(crate) struct ResolvedScope {
        location: Location,
        model_dir: Option<PathBuf>,
        models: ModelSettings,
    }

    enum QueryModel {
        Loaded(Embedder),
        #[cfg(test)]
        Fixture(Box<gemlet::FullTokenizer>),
    }

    pub(crate) struct SearchSession {
        model: QueryModel,
        identity: IndexIdentity,
    }

    impl SearchScope {
        pub(crate) fn resolve(self) -> Result<ResolvedScope, Box<dyn Error>> {
            Ok(ResolvedScope {
                location: Location::open(&self.path, self.db.as_deref(), self.postgres)?,
                model_dir: self.model_dir,
                models: self.models,
            })
        }
    }

    impl ResolvedScope {
        fn model_dir(&self) -> Option<&Path> {
            self.model_dir.as_deref()
        }

        /// Loads the model that writes this index, for updates.
        pub(crate) fn load_index_model(&self) -> Result<(Embedder, IndexIdentity), Box<dyn Error>> {
            model::load_index(&self.models, self.model_dir())
        }

        pub(crate) fn models(&self) -> &ModelSettings {
            &self.models
        }

        pub(crate) fn location(&self) -> &Location {
            &self.location
        }

        pub(crate) fn ensure_current(&self) -> Result<(), SearchFailure> {
            self.location
                .root
                .ensure_current()
                .map_err(|_| SearchFailure::ScopeChanged)
        }

        pub(crate) fn roots(
            &self,
            options: &SearchOptions,
        ) -> Result<Vec<SearchRoot>, Box<dyn Error>> {
            self.ensure_current()?;
            SearchRoot::for_scope(&self.location, &options.scope)
        }

        pub(crate) fn changed(
            &self,
            roots: &[SearchRoot],
            options: &SearchOptions,
        ) -> Result<crate::health::ChangedReport, Box<dyn Error>> {
            use crate::{health, intent, timestamp};

            let since = options
                .changed_since
                .ok_or(SearchFailure::InvalidQuery("changed_since is required"))?;
            let limit = options.limit as usize;
            let mut combined = health::ChangedReport {
                identity: None,
                since: timestamp::format_iso(since),
                files: Vec::new(),
                truncated: false,
                scope_note: SearchRoot::scope_note(&options.scope, roots),
                summaries: options.include_summary.then(Default::default),
            };
            for root in roots {
                let report = health::changed(
                    self.location.target(),
                    &root.key,
                    since,
                    limit,
                    options.include_summary,
                )
                .map_err(|error| root.context(&options.scope, error))?;
                if combined.identity.is_some() && report.identity != combined.identity {
                    return Err(crate::retrieval_scope::ScopeError(
                        format!("repository '{}' uses a different embedding model from the other selected repositories", root.name),
                    )
                    .into());
                }
                combined.identity = report.identity;
                combined.truncated |= report.truncated;
                combined
                    .files
                    .extend(report.files.into_iter().map(|mut file| {
                        file.repo = Some(root.name.clone());
                        file.in_project = root.in_project;
                        file
                    }));
                if let (Some(combined), Some(summaries)) =
                    (&mut combined.summaries, report.summaries)
                {
                    combined.extend(
                        summaries.into_iter().map(|(dir, summary)| {
                            (root.summary_key(&dir, &options.scope), summary)
                        }),
                    );
                }
            }
            combined.files.sort_by(|a, b| {
                b.at.cmp(&a.at)
                    .then_with(|| b.in_project.cmp(&a.in_project))
                    .then_with(|| a.repo.cmp(&b.repo))
                    .then_with(|| a.path.cmp(&b.path))
            });
            combined.truncated |= combined.files.len() > limit;
            combined.files.truncate(limit);
            if let (Some(summaries), false) =
                (&mut combined.summaries, options.scope == Scope::Project)
            {
                let directories: std::collections::BTreeSet<_> = combined
                    .files
                    .iter()
                    .filter_map(|file| {
                        Some(format!(
                            "{}:{}",
                            file.repo.as_ref()?,
                            intent::parent(&file.path)
                        ))
                    })
                    .collect();
                summaries.retain(|dir, _| directories.contains(dir));
            }
            self.ensure_current()?;
            Ok(combined)
        }

        fn read<T>(
            &self,
            key: &str,
            identity: &IndexIdentity,
            read: impl FnOnce(&mut dyn storage::SnapshotReader) -> Result<T, Box<dyn Error>>,
        ) -> Result<T, Box<dyn Error>> {
            match self.location.target() {
                storage::Target::Sqlite(path) => storage::read_sqlite(path, key, identity, read),
                storage::Target::Postgres(connection) => {
                    storage::read_postgres(connection, key, identity, read)
                }
            }
        }
    }

    impl SearchSession {
        pub(crate) fn open(scope: &ResolvedScope) -> Result<Self, Box<dyn Error>> {
            scope.ensure_current()?;
            #[cfg(test)]
            if let Some(path) = scope.model_dir()
                && path
                    .file_name()
                    .is_some_and(|name| name == "word-level-tokenizer.json")
            {
                return Ok(Self {
                    model: QueryModel::Fixture(Box::new(gemlet::FullTokenizer::from_file(path)?)),
                    identity: super::scoped_tests::model_identity(),
                });
            }
            let (model, identity) = model::load_query(&scope.models, scope.model_dir())?;
            Ok(Self {
                model: QueryModel::Loaded(model),
                identity,
            })
        }

        /// The query model, which also writes the index unless the settings split them.
        pub(crate) fn model(&self) -> &Embedder {
            match &self.model {
                QueryModel::Loaded(model) => model,
                #[cfg(test)]
                QueryModel::Fixture(_) => panic!("search fixture cannot embed documents"),
            }
        }

        pub(crate) fn identity(&self) -> &IndexIdentity {
            &self.identity
        }

        /// Lists the snapshot's files under the same model and reindex checks as search.
        pub(crate) fn indexed_files(
            &self,
            scope: &ResolvedScope,
        ) -> Result<Vec<String>, Box<dyn Error>> {
            scope.ensure_current()?;
            let files = scope.read(&scope.location.key, &self.identity, |reader| {
                reader.indexed_files()
            })?;
            scope.ensure_current()?;
            Ok(files)
        }

        pub(crate) fn search(
            &self,
            scope: &ResolvedScope,
            query: &str,
            options: &SearchOptions,
        ) -> Result<SearchReport, Box<dyn Error>> {
            self.search_roots(scope, &scope.roots(options)?, query, options)
        }

        pub(crate) fn search_roots(
            &self,
            scope: &ResolvedScope,
            roots: &[SearchRoot],
            query: &str,
            options: &SearchOptions,
        ) -> Result<SearchReport, Box<dyn Error>> {
            let query = validate_query(query)?;
            let mut reports = self.run(scope, roots, &[query], options)?;
            reports
                .pop()
                .ok_or_else(|| io::Error::other("missing search report").into())
        }

        /// Embeds each distinct query once and answers every query in its original order.
        pub(crate) fn search_batch(
            &self,
            scope: &ResolvedScope,
            roots: &[SearchRoot],
            queries: &[String],
            options: &SearchOptions,
        ) -> Result<Vec<BatchEntry>, Box<dyn Error>> {
            validate_queries(queries)?;
            let (unique, positions) = distinct_queries(queries);
            let reports = self.run(scope, roots, &unique, options)?;
            Ok(queries
                .iter()
                .zip(positions)
                .map(|(query, position)| BatchEntry {
                    query: query.clone(),
                    report: reports[position].clone(),
                })
                .collect())
        }

        fn run(
            &self,
            scope: &ResolvedScope,
            roots: &[SearchRoot],
            queries: &[&str],
            options: &SearchOptions,
        ) -> Result<Vec<SearchReport>, Box<dyn Error>> {
            let filter = options.validate()?;
            scope.ensure_current()?;
            let scope_note = SearchRoot::scope_note(&options.scope, roots);
            if roots.is_empty() {
                return Ok(queries
                    .iter()
                    .map(|query| SearchReport {
                        hits: Vec::new(),
                        truncated: false,
                        scope_note,
                        explain: options.explain.then(|| crate::lexical::plan(query)),
                        summaries: options.include_summary.then(Default::default),
                        below_min_score: 0,
                    })
                    .collect());
            }
            let inputs: Vec<Input<'_>> = queries.iter().map(|query| Input::Query(query)).collect();
            for input in &inputs {
                let (count, limit) = match &self.model {
                    QueryModel::Loaded(model) => (model.token_count(*input)?, model.max_tokens()),
                    #[cfg(test)]
                    QueryModel::Fixture(tokenizer) => (
                        tokenizer.token_count(*input)?,
                        gemlet::FullTokenizer::MAX_TOKENS,
                    ),
                };
                if count > limit {
                    return Err(SearchFailure::InvalidQuery(
                        "search query exceeds the model's token limit",
                    )
                    .into());
                }
            }
            let vectors = match &self.model {
                QueryModel::Loaded(model) => model.embed(&inputs)?,
                #[cfg(test)]
                QueryModel::Fixture(_) => vec![vec![1.0, 0.0]; inputs.len()],
            };
            let read = |reader: &mut dyn storage::SnapshotReader| {
                queries
                    .iter()
                    .zip(&vectors)
                    .map(|(query, vector)| run_query(reader, query, vector, options, &filter))
                    .collect::<Result<Vec<_>, _>>()
            };
            let mut combined: Vec<SearchReport> = Vec::new();
            for root in roots {
                let reports = scope
                    .read(&root.key, &self.identity, read)
                    .map_err(|error| root.context(&options.scope, error))?;
                for (position, mut report) in reports.into_iter().enumerate() {
                    for hit in &mut report.hits {
                        hit.repo = Some(root.name.clone());
                        hit.in_project = root.in_project;
                    }
                    if let Some(summaries) = &mut report.summaries {
                        *summaries = std::mem::take(summaries)
                            .into_iter()
                            .map(|(directory, summary)| {
                                (root.summary_key(&directory, &options.scope), summary)
                            })
                            .collect();
                    }
                    if let Some(existing) = combined.get_mut(position) {
                        existing.hits.extend(report.hits);
                        existing.truncated |= report.truncated;
                        existing.below_min_score += report.below_min_score;
                        if let (Some(existing), Some(summaries)) =
                            (&mut existing.summaries, report.summaries)
                        {
                            existing.extend(summaries);
                        }
                    } else {
                        combined.push(report);
                    }
                }
            }
            if options.scope != Scope::Project {
                for report in &mut combined {
                    report.scope_note = scope_note;
                    report.hits.sort_by(|a, b| {
                        b.score
                            .total_cmp(&a.score)
                            .then_with(|| b.in_project.cmp(&a.in_project))
                            .then_with(|| a.repo.cmp(&b.repo))
                    });
                    let limit = options.limit as usize;
                    report.truncated |= report.hits.len() > limit;
                    report.hits.truncate(limit);
                    if let Some(summaries) = &mut report.summaries {
                        let directories: std::collections::BTreeSet<_> = report
                            .hits
                            .iter()
                            .filter(|hit| hit.kind == crate::ranking::EntryKind::File)
                            .filter_map(|hit| {
                                Some(format!(
                                    "{}:{}",
                                    hit.repo.as_ref()?,
                                    crate::intent::parent(&hit.path)
                                ))
                            })
                            .collect();
                        summaries.retain(|directory, _| directories.contains(directory));
                    }
                }
            }
            scope.ensure_current()?;
            Ok(combined)
        }
    }
}

#[cfg(feature = "inference")]
pub(crate) use infer::*;

#[cfg(all(test, feature = "inference"))]
mod scoped_tests;
