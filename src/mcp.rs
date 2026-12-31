use std::{
    collections::{BTreeMap, VecDeque},
    error::Error,
    path::Path,
    sync::{Arc, Mutex},
    thread,
    time::{Duration, Instant},
};

use rmcp::{
    ServiceExt,
    handler::server::wrapper::Parameters,
    model::{CallToolResult, ContentBlock},
    schemars, tool, tool_router,
    transport::stdio_pipes,
};
use tokio::sync::{mpsc, oneshot};

use crate::{
    freshness,
    graph::query::{self, Direction, KindFilter, QueryError},
    health, index_input,
    model::Embedder,
    models::{CacheFailure, NotInstalled},
    references,
    retrieval::{
        DEFAULT_LIMIT, DEFAULT_MIN_SCORE, ResolvedScope, SearchFailure, SearchOptions, SearchScope,
        SearchSession, reject_option, validate_queries, validate_query,
    },
    storage::{self, GraphFailure, IndexIdentity, StoredGraph},
    timestamp,
};

/// Matches the legacy server: at most five reindexFiles calls in any minute.
const REINDEX_LIMIT: usize = 5;
const REINDEX_WINDOW: Duration = Duration::from_secs(60);
const MAX_REINDEX_PATHS: usize = 50;

/// A list given as an array or, like the legacy tools, as one comma-separated string.
#[derive(serde::Deserialize, schemars::JsonSchema)]
#[serde(untagged)]
enum ListParameter {
    Many(Vec<String>),
    One(String),
}

impl From<ListParameter> for Vec<String> {
    fn from(list: ListParameter) -> Self {
        match list {
            ListParameter::Many(items) => items,
            ListParameter::One(item) => vec![item],
        }
    }
}

#[derive(serde::Deserialize, schemars::JsonSchema)]
struct OptionParameters {
    /// Maximum results per query, from 1 to 50. Defaults to 10.
    #[serde(alias = "top_n", alias = "topN")]
    limit: Option<u32>,
    /// Minimum fused score, from 0 to 2. Defaults to 0. Exact symbol matches score above 1.
    #[serde(alias = "minScore")]
    min_score: Option<f64>,
    /// Languages or extensions to include, such as ["rust", "ts"], "rust,ts" or [".proto"].
    lang: Option<ListParameter>,
    /// Repository-relative directory prefixes to include, such as ["src/api", "lib"] or "src/api,lib".
    dir: Option<ListParameter>,
    /// Attach line-numbered text from each file's strongest chunk.
    #[serde(alias = "includeSnippet")]
    include_snippet: Option<bool>,
    /// Attach the query plan and each result's ranking components.
    explain: Option<bool>,
    /// Attach the stored summary of each directory that holds a file result.
    #[serde(alias = "includeSummary")]
    include_summary: Option<bool>,
    /// Keep files whose current content was indexed since a duration such as "7d", "2w" or
    /// "3m", or an ISO 8601 date or UTC time.
    #[serde(alias = "changedSince")]
    changed_since: Option<String>,
    /// Search "project", "all", or repository names as an array or comma-separated string.
    scope: Option<ListParameter>,
    /// Keys no field claims. serde cannot deny unknown fields through `flatten`, so the tools
    /// reject these themselves.
    #[serde(flatten)]
    #[schemars(skip)]
    unknown: BTreeMap<String, serde_json::Value>,
}

impl OptionParameters {
    fn reject_unknown(&self) -> Result<(), SearchFailure> {
        self.unknown
            .keys()
            .next()
            .map_or(Ok(()), |name| Err(reject_option(name)))
    }
}

impl OptionParameters {
    /// Validates the options shared by every search tool, resolving relative times from `now`.
    fn into_options(self, now: i64) -> Result<SearchOptions, Box<dyn Error>> {
        self.reject_unknown()?;
        let changed_since = self
            .changed_since
            .map(|since| timestamp::parse_since(&since, now))
            .transpose()
            .map_err(SearchFailure::InvalidQuery)?;
        let scope = self.scope.map(Vec::from).map(|names| names.join(","));
        let options = SearchOptions {
            limit: self.limit.unwrap_or(DEFAULT_LIMIT),
            min_score: self.min_score.unwrap_or(DEFAULT_MIN_SCORE),
            languages: self.lang.map(Vec::from).unwrap_or_default(),
            directories: self.dir.map(Vec::from).unwrap_or_default(),
            include_snippet: self.include_snippet.unwrap_or_default(),
            explain: self.explain.unwrap_or_default(),
            include_summary: self.include_summary.unwrap_or_default(),
            changed_since,
            scope: crate::retrieval_scope::Scope::parse(scope.as_deref())?,
        };
        options.validate()?;
        Ok(options)
    }
}

#[derive(serde::Deserialize, schemars::JsonSchema)]
struct SearchParameters {
    /// Code-related search text.
    query: String,
    #[serde(flatten)]
    options: OptionParameters,
}

#[derive(serde::Deserialize, schemars::JsonSchema)]
struct BatchParameters {
    /// From 1 to 10 code-related queries. Repeated queries are embedded once.
    queries: Vec<String>,
    #[serde(flatten)]
    options: OptionParameters,
}

#[derive(serde::Deserialize, schemars::JsonSchema)]
struct ChangedParameters {
    /// Optional search text. Without it the tool lists the changed files, newest first.
    query: Option<String>,
    #[serde(flatten)]
    options: OptionParameters,
}

#[derive(serde::Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
struct ReindexParameters {
    /// From 1 to 50 repository-relative paths to re-index or, when no longer eligible, remove.
    paths: Vec<String>,
}

#[derive(serde::Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
struct CheckParameters {
    /// Working-tree files that may differ from the index before freshness fails. Without it,
    /// differing files only warn.
    #[serde(alias = "maxStaleFiles")]
    max_stale_files: Option<usize>,
}

#[derive(serde::Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
struct NoParameters {}

#[derive(serde::Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
struct CrossRepoParameters {
    /// Only include outgoing edges from the project or a locally registered root.
    /// Relative paths start at the project. An empty path selects the project.
    #[serde(rename = "repoPath", alias = "repo_path")]
    repo_path: Option<String>,
    /// Maximum edges to show, from 1 to 500.
    limit: Option<usize>,
}

#[derive(serde::Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
struct FileEdgeParameters {
    /// Repository-relative path of an indexed file.
    #[serde(alias = "filePath")]
    file_path: String,
    /// Edge kinds to include: import, call, inherits. Defaults to all.
    kind: Option<ListParameter>,
    /// Most edges to return, from 1 to 500. Defaults to 50.
    limit: Option<usize>,
}

#[derive(serde::Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
struct TraceParameters {
    /// Repository-relative path of the indexed file to start from.
    #[serde(alias = "filePath")]
    file_path: String,
    /// "dependencies" (default) follows the file's imports, "importers" the files importing it.
    direction: Option<String>,
    /// Import levels to follow, from 1 to 10. Defaults to 10.
    #[serde(alias = "maxDepth", alias = "depth")]
    max_depth: Option<usize>,
    /// Most files to return, from 1 to 500. Defaults to 50.
    limit: Option<usize>,
}

#[derive(serde::Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
struct SymbolParameters {
    /// A name such as save, or a qualified name such as Store::save or store.save.
    symbol: String,
    /// Keep only references resolved to this repository-relative file.
    #[serde(alias = "filePath")]
    file_path: Option<String>,
    /// Most edges to return, from 1 to 500. Defaults to 50.
    limit: Option<usize>,
}

#[derive(serde::Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
struct ReferenceParameters {
    /// The declared name, such as save.
    symbol: String,
    /// The repository-relative TypeScript or JavaScript file that declares it.
    #[serde(alias = "filePath")]
    file_path: String,
    /// Keep only the declaration on this line of the file.
    line: Option<usize>,
    /// Most references to return, from 1 to 500. Defaults to 50.
    limit: Option<usize>,
}

#[derive(serde::Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
struct ImpactParameters {
    /// A repository-relative indexed file, or a symbol name.
    subject: String,
    /// Edges to follow, from 1 to 10. Defaults to 3.
    #[serde(alias = "maxDepth")]
    depth: Option<usize>,
    /// Most entries to return, from 1 to 500. Defaults to 50.
    limit: Option<usize>,
}

#[derive(serde::Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
struct IntentParameters {
    /// Most directory sections, shallowest first, from 1 to 5000. Defaults to 500.
    limit: Option<usize>,
}

#[derive(serde::Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
struct DriftParameters {
    /// Largest drift, 1 minus similarity, that a section may have and stay fresh, from 0 to 1.
    /// Defaults to 0.3.
    threshold: Option<f64>,
    /// Repository-relative path of an indexed Markdown (.md) file. Defaults to AGENTS.md.
    #[serde(alias = "agentsMdPath")]
    agents_md_path: Option<String>,
}

/// A graph question, answered from the stored snapshot without the model.
enum GraphWork {
    Importers(String, KindFilter, usize),
    Dependencies(String, KindFilter, usize),
    Trace(String, Direction, usize, usize),
    Callers(String, Option<String>, usize),
    Implementors(String, Option<String>, usize),
    Impact(String, usize, usize),
}

fn list_limit(limit: Option<usize>) -> Result<usize, QueryError> {
    query::limit(limit.unwrap_or(query::DEFAULT_LIMIT))
}

fn kinds(kind: Option<ListParameter>) -> Result<KindFilter, QueryError> {
    KindFilter::parse(&kind.map(Vec::from).unwrap_or_default())
}

enum Work {
    Search(String, SearchOptions),
    Batch(Vec<String>, SearchOptions),
    /// Changed files since `options.changed_since`, ranked by the query when there is one.
    Changed(Option<String>, SearchOptions),
    Reindex(Vec<String>),
    Status,
    Check(health::CheckOptions),
    Health,
    Graph(GraphWork),
    CrossRepo(Option<String>, usize),
    ListRepositories,
    References(ReferenceParameters),
    Intent(usize),
    /// Compares the repository-relative AGENTS.md with the summaries at a threshold.
    Drift(String, f64),
}

struct Job {
    work: Work,
    reply: oneshot::Sender<Result<serde_json::Value, String>>,
}

#[derive(Clone)]
struct Server {
    worker: mpsc::Sender<Job>,
    reindex_calls: Arc<Mutex<VecDeque<Instant>>>,
}

/// Records a call at `now` unless `limit` calls already fall within `window` before it.
fn admit(calls: &mut VecDeque<Instant>, now: Instant, limit: usize, window: Duration) -> bool {
    while calls
        .front()
        .is_some_and(|call| now.duration_since(*call) >= window)
    {
        calls.pop_front();
    }
    if calls.len() >= limit {
        return false;
    }
    calls.push_back(now);
    true
}

#[tool_router(server_handler)]
impl Server {
    #[tool(
        description = "Search indexed source, documentation and recent commit subjects in the configured repository. Fuses semantic, keyword and exact-symbol ranking and returns the strongest chunk per file with line citations.",
        annotations(read_only_hint = true, open_world_hint = false)
    )]
    async fn search(&self, Parameters(args): Parameters<SearchParameters>) -> CallToolResult {
        let options = match args.options.into_options(timestamp::now_ms()) {
            Ok(options) => options,
            Err(error) => return tool_error(error.to_string()),
        };
        if let Err(error) = validate_query(&args.query) {
            return tool_error(error.to_string());
        }
        self.submit(Work::Search(args.query, options)).await
    }

    #[tool(
        name = "batchSearch",
        description = "Run several searches in one call with shared options. Embeds each distinct query once and returns results in query order.",
        annotations(read_only_hint = true, open_world_hint = false)
    )]
    async fn batch_search(&self, Parameters(args): Parameters<BatchParameters>) -> CallToolResult {
        let options = match args.options.into_options(timestamp::now_ms()) {
            Ok(options) => options,
            Err(error) => return tool_error(error.to_string()),
        };
        if let Err(error) = validate_queries(&args.queries) {
            return tool_error(error.to_string());
        }
        self.submit(Work::Batch(args.queries, options)).await
    }

    #[tool(
        name = "searchChanged",
        description = "Find files whose current content was indexed since changed_since. With a query, ranks only those files like search; without one, lists them newest first.",
        annotations(read_only_hint = true, open_world_hint = false)
    )]
    async fn search_changed(
        &self,
        Parameters(args): Parameters<ChangedParameters>,
    ) -> CallToolResult {
        let options = match args.options.into_options(timestamp::now_ms()) {
            Ok(options) if options.changed_since.is_some() => options,
            Ok(_) => return tool_error("searchChanged requires changed_since"),
            Err(error) => return tool_error(error.to_string()),
        };
        if let Some(query) = &args.query
            && let Err(error) = validate_query(query)
        {
            return tool_error(error.to_string());
        }
        self.submit(Work::Changed(args.query, options)).await
    }

    #[tool(
        name = "reindexFiles",
        description = "Re-embed the named files when their content changed and remove those that are no longer eligible, in one transaction with the configured model. Limited to 5 calls per minute.",
        annotations(
            read_only_hint = false,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = false
        )
    )]
    async fn reindex_files(
        &self,
        Parameters(args): Parameters<ReindexParameters>,
    ) -> CallToolResult {
        if !(1..=MAX_REINDEX_PATHS).contains(&args.paths.len()) {
            return tool_error("reindexFiles takes between 1 and 50 paths");
        }
        if let Err(error) = args
            .paths
            .iter()
            .try_for_each(|path| freshness::normalize_path(path).map(drop))
        {
            return tool_error(error);
        }
        let admitted = self
            .reindex_calls
            .lock()
            .map(|mut calls| admit(&mut calls, Instant::now(), REINDEX_LIMIT, REINDEX_WINDOW))
            .unwrap_or(false);
        if !admitted {
            return tool_error("rate limit exceeded: at most 5 reindexFiles calls per minute");
        }
        self.submit(Work::Reindex(args.paths)).await
    }

    #[tool(
        description = "Report the index's coverage, model, schema and staleness against the working tree, including which files changed, were added or were removed since indexing.",
        annotations(read_only_hint = true, open_world_hint = false)
    )]
    async fn status(&self, Parameters(_): Parameters<NoParameters>) -> CallToolResult {
        self.submit(Work::Status).await
    }

    #[tool(
        description = "Run the index health policies: snapshot present, no reindex required, complete coverage, freshness against the working tree, revision and model match. Returns passed false when a required policy fails.",
        annotations(read_only_hint = true, open_world_hint = false)
    )]
    async fn check(&self, Parameters(args): Parameters<CheckParameters>) -> CallToolResult {
        self.submit(Work::Check(health::CheckOptions {
            max_stale_files: args.max_stale_files,
        }))
        .await
    }

    #[tool(
        description = "Report schema version, index connectivity, stored counts and the last index and update times without scanning the working tree.",
        annotations(read_only_hint = true, open_world_hint = false)
    )]
    async fn health(&self, Parameters(_): Parameters<NoParameters>) -> CallToolResult {
        self.submit(Work::Health).await
    }

    #[tool(
        name = "getImporters",
        description = "List the edges from other files into an indexed file, each with how it was resolved (path, module, imported or name-only). Covers imports, calls and inheritance unless kind narrows it; pass kind import for import-only results. Returns a bounded report with total and truncated. Same operation as cidx dependents.",
        annotations(read_only_hint = true, open_world_hint = false)
    )]
    async fn get_importers(
        &self,
        Parameters(args): Parameters<FileEdgeParameters>,
    ) -> CallToolResult {
        match (kinds(args.kind), list_limit(args.limit)) {
            (Ok(kinds), Ok(limit)) => {
                self.graph(GraphWork::Importers(args.file_path, kinds, limit))
                    .await
            }
            (Err(error), _) | (_, Err(error)) => tool_error(error.to_string()),
        }
    }

    #[tool(
        name = "getDependencies",
        description = "List an indexed file's edges to other files and the references that reached none, such as third-party imports. Covers imports, calls and inheritance unless kind narrows it. Returns a bounded report with total and truncated. Same operation as cidx dependencies.",
        annotations(read_only_hint = true, open_world_hint = false)
    )]
    async fn get_dependencies(
        &self,
        Parameters(args): Parameters<FileEdgeParameters>,
    ) -> CallToolResult {
        match (kinds(args.kind), list_limit(args.limit)) {
            (Ok(kinds), Ok(limit)) => {
                self.graph(GraphWork::Dependencies(args.file_path, kinds, limit))
                    .await
            }
            (Err(error), _) | (_, Err(error)) => tool_error(error.to_string()),
        }
    }

    #[tool(
        name = "traceImportChain",
        description = "Follow an indexed file's resolved imports, or its importers, breadth first up to max_depth levels. Same operation as cidx trace.",
        annotations(read_only_hint = true, open_world_hint = false)
    )]
    async fn trace_import_chain(
        &self,
        Parameters(args): Parameters<TraceParameters>,
    ) -> CallToolResult {
        let request = Direction::parse(args.direction.as_deref().unwrap_or("dependencies"))
            .and_then(|direction| {
                Ok((
                    direction,
                    query::depth(args.max_depth.unwrap_or(query::MAX_DEPTH))?,
                    list_limit(args.limit)?,
                ))
            });
        match request {
            Ok((direction, depth, limit)) => {
                self.graph(GraphWork::Trace(args.file_path, direction, depth, limit))
                    .await
            }
            Err(error) => tool_error(error.to_string()),
        }
    }

    #[tool(
        name = "findCallers",
        description = "List the call sites of a symbol with the calling file, declaration and line. Each edge says whether it was resolved structurally or matched by name only. Same operation as cidx callers.",
        annotations(read_only_hint = true, open_world_hint = false)
    )]
    async fn find_callers(&self, Parameters(args): Parameters<SymbolParameters>) -> CallToolResult {
        match list_limit(args.limit) {
            Ok(limit) => {
                self.graph(GraphWork::Callers(args.symbol, args.file_path, limit))
                    .await
            }
            Err(error) => tool_error(error.to_string()),
        }
    }

    #[tool(
        name = "findReferences",
        description = "List the type-checked uses of a TypeScript or JavaScript declaration with each use's source line. Runs the repository's TypeScript 7 compiler on the current files and needs no index. Prefer it to findCallers for TypeScript. Same operation as cidx references.",
        annotations(read_only_hint = true, open_world_hint = false)
    )]
    async fn find_references(
        &self,
        Parameters(args): Parameters<ReferenceParameters>,
    ) -> CallToolResult {
        self.submit(Work::References(args)).await
    }

    #[tool(
        name = "findImplementors",
        description = "List types that extend, implement, conform to or mix in a name, with how each reference was resolved. Same operation as cidx implementors.",
        annotations(read_only_hint = true, open_world_hint = false)
    )]
    async fn find_implementors(
        &self,
        Parameters(args): Parameters<SymbolParameters>,
    ) -> CallToolResult {
        match list_limit(args.limit) {
            Ok(limit) => {
                self.graph(GraphWork::Implementors(args.symbol, args.file_path, limit))
                    .await
            }
            Err(error) => tool_error(error.to_string()),
        }
    }

    #[tool(
        description = "List the files and declarations that reach an indexed file or a symbol through at most depth edges, nearest first, marking paths that depend on a name-only match. Same operation as cidx impact.",
        annotations(read_only_hint = true, open_world_hint = false)
    )]
    async fn impact(&self, Parameters(args): Parameters<ImpactParameters>) -> CallToolResult {
        let request = query::depth(args.depth.unwrap_or(query::DEFAULT_DEPTH))
            .and_then(|depth| Ok((depth, list_limit(args.limit)?)));
        match request {
            Ok((depth, limit)) => {
                self.graph(GraphWork::Impact(args.subject, depth, limit))
                    .await
            }
            Err(error) => tool_error(error.to_string()),
        }
    }

    #[tool(
        name = "getCrossRepoEdges",
        description = "Summarize name-only import, call and inheritance edges between registered repositories. Returns a bounded edge list with total and truncated.",
        annotations(read_only_hint = true, open_world_hint = false)
    )]
    async fn get_cross_repo_edges(
        &self,
        Parameters(args): Parameters<CrossRepoParameters>,
    ) -> CallToolResult {
        match list_limit(args.limit) {
            Ok(limit) => self.submit(Work::CrossRepo(args.repo_path, limit)).await,
            Err(error) => tool_error(error.to_string()),
        }
    }

    #[tool(
        name = "listRepositories",
        description = "List registered repository names, whether each is the server project, and its stored snapshot coverage status.",
        annotations(read_only_hint = true, open_world_hint = false)
    )]
    async fn list_repositories(&self, Parameters(_): Parameters<NoParameters>) -> CallToolResult {
        self.submit(Work::ListRepositories).await
    }

    #[tool(
        description = "Generate AGENTS.md Markdown with one section per indexed directory, shallowest first, from the deterministic directory summaries the index stores: file counts by extension, subdirectories, declared names and Markdown section titles. Returns {markdown, directories, total, truncated} without writing a file. Returns complete sections up to the requested limit and a 128 KiB Markdown JSON budget.",
        annotations(read_only_hint = true, open_world_hint = false)
    )]
    async fn intent(&self, Parameters(args): Parameters<IntentParameters>) -> CallToolResult {
        match crate::intent::limit(args.limit.unwrap_or(crate::intent::DEFAULT_LIMIT)) {
            Ok(limit) => self.submit(Work::Intent(limit)).await,
            Err(error) => tool_error(error.to_string()),
        }
    }

    #[tool(
        description = "Compare each section of an indexed Markdown (.md) file with the stored summary of its directory. Defaults to AGENTS.md. The path must match the indexed path byte for byte and contain no symlinks. A section is fresh when 1 minus the word similarity rounded to three decimal places is at most threshold, stale otherwise, and missing when it is empty or its directory has no summary. Also lists summarized directories without a section.",
        annotations(read_only_hint = true, open_world_hint = false)
    )]
    async fn drift(&self, Parameters(args): Parameters<DriftParameters>) -> CallToolResult {
        let request =
            crate::intent::threshold(args.threshold.unwrap_or(crate::intent::DEFAULT_THRESHOLD))
                .map_err(|error| error.to_string())
                .and_then(|threshold| {
                    let path = args
                        .agents_md_path
                        .as_deref()
                        .unwrap_or(crate::intent::AGENTS_MD);
                    freshness::normalize_path(path)?;
                    Ok((path.to_owned(), threshold))
                });
        match request {
            Ok((path, threshold)) => self.submit(Work::Drift(path, threshold)).await,
            Err(error) => tool_error(error),
        }
    }
}

impl Server {
    async fn graph(&self, work: GraphWork) -> CallToolResult {
        self.submit(Work::Graph(work)).await
    }

    async fn submit(&self, work: Work) -> CallToolResult {
        let (reply, result) = oneshot::channel();
        match self.worker.try_send(Job { work, reply }) {
            Ok(()) => {}
            Err(mpsc::error::TrySendError::Full(_)) => {
                return tool_error("the server is busy, retry after pending requests finish");
            }
            Err(mpsc::error::TrySendError::Closed(_)) => {
                return tool_error("the worker is unavailable");
            }
        }
        match result.await {
            Ok(Ok(value)) => CallToolResult::structured(value),
            Ok(Err(error)) => tool_error(error),
            Err(_) => tool_error("the worker is unavailable"),
        }
    }
}

fn tool_error(message: impl Into<String>) -> CallToolResult {
    CallToolResult::error(vec![ContentBlock::text(message.into())])
}

fn search_diagnostic(error: &(dyn Error + 'static), fallback: &str) -> String {
    if let Some(failure) = error.downcast_ref::<crate::retrieval_scope::RepositorySearchError>()
        && let Some(source) = failure.source()
    {
        return format!(
            "repository '{}': {}",
            failure.name,
            search_diagnostic(source, fallback)
        );
    }
    if let Some(failure) = error.downcast_ref::<storage::UpgradeRequired>() {
        return failure.to_string();
    }
    if let Some(failure) = error.downcast_ref::<crate::retrieval_scope::ScopeError>() {
        return failure.to_string();
    }
    if let Some(failure) = error.downcast_ref::<GraphFailure>() {
        return failure.to_string();
    }
    if let Some(failure) = error.downcast_ref::<QueryError>() {
        return failure.to_string();
    }
    if let Some(failure) = error.downcast_ref::<storage::SummaryFailure>() {
        return failure.to_string();
    }
    match error.downcast_ref::<SearchFailure>() {
        Some(SearchFailure::ModelMismatch { .. }) => {
            return format!(
                "{error}. Set --index-model or --model-dir in this MCP server's launch arguments to the model that built the index, or run cidx index --replace-model with this model to rebuild the index"
            );
        }
        Some(SearchFailure::QueryModelIncompatible { .. }) => {
            return format!(
                "{error}. Set --query-model or --model-level in this MCP server's launch arguments to a query model that declares the index model"
            );
        }
        Some(error) => return error.to_string(),
        None => {}
    }
    if let Some(failure) = error.downcast_ref::<CacheFailure>() {
        return failure.without_path();
    }
    if let Some(failure) = error.downcast_ref::<NotInstalled>() {
        return failure.to_string();
    }
    fallback.to_owned()
}

const MODEL_UNAVAILABLE: &str = "could not load the embedding model. Check the local weights, runtime, and the model launch arguments";

/// The models the worker loads on first use and keeps for later requests.
#[derive(Default)]
struct Models {
    query: Option<SearchSession>,
    /// The index model when the settings give queries a different one.
    index: Option<(Embedder, IndexIdentity)>,
}

impl Models {
    fn session(&mut self, scope: &ResolvedScope) -> Result<&SearchSession, String> {
        if self.query.is_none() {
            let opened = SearchSession::open(scope)
                .map_err(|error| search_diagnostic(error.as_ref(), MODEL_UNAVAILABLE))?;
            self.query = Some(opened);
        }
        Ok(self.query.as_ref().expect("session was just opened"))
    }

    /// Loads the configured models and compares them with the stored identity.
    fn compare(
        &mut self,
        scope: &ResolvedScope,
        stored: &storage::StoredIdentity,
    ) -> health::ModelCheck {
        let index_loaded = self.index(scope).map(|_| ());
        let query_loaded = scope
            .models()
            .is_split()
            .then(|| self.session(scope).map(|_| ()));
        let session = self.query.as_ref().map(SearchSession::identity);
        let index = index_loaded.map(|()| {
            self.index.as_ref().map_or_else(
                || session.expect("the shared model was loaded"),
                |(_, identity)| identity,
            )
        });
        let query = query_loaded
            .map(|loaded| loaded.map(|()| session.expect("the query model was loaded")));
        health::ModelCheck::compare(stored, index, query, |error| {
            search_diagnostic(error, "the loaded model differs from the index")
        })
    }

    /// The model that writes the index, shared with queries unless the settings split them.
    fn index(&mut self, scope: &ResolvedScope) -> Result<(&Embedder, &IndexIdentity), String> {
        if !scope.models().is_split() {
            let session = self.session(scope)?;
            return Ok((session.model(), session.identity()));
        }
        if self.index.is_none() {
            let loaded = scope
                .load_index_model()
                .map_err(|error| search_diagnostic(error.as_ref(), MODEL_UNAVAILABLE))?;
            self.index = Some(loaded);
        }
        let (model, identity) = self.index.as_ref().expect("index model was just loaded");
        Ok((model, identity))
    }
}

fn json(value: impl serde::Serialize) -> Result<serde_json::Value, Box<dyn Error>> {
    Ok(serde_json::to_value(value)?)
}

fn run(
    work: Work,
    scope: &ResolvedScope,
    active: &mut Models,
) -> Result<serde_json::Value, String> {
    let location = scope.location();
    let fallback = "could not read the configured index";
    let encoded = match work {
        Work::Search(query, options) | Work::Changed(Some(query), options) => {
            let roots = scope
                .roots(&options)
                .map_err(|error| search_diagnostic(error.as_ref(), fallback))?;
            active
                .session(scope)?
                .search_roots(scope, &roots, &query, &options)
                .and_then(json)
        }
        Work::Batch(queries, options) => {
            let roots = scope
                .roots(&options)
                .map_err(|error| search_diagnostic(error.as_ref(), fallback))?;
            active
                .session(scope)?
                .search_batch(scope, &roots, &queries, &options)
                .and_then(|results| Ok(serde_json::json!({ "results": json(results)? })))
        }
        Work::Changed(None, options) => scope
            .roots(&options)
            .and_then(|roots| scope.changed(&roots, &options))
            .and_then(json),
        Work::Reindex(files) => {
            let request = index_input::UpdateRequest {
                files,
                commit: None,
                max_tokens: None,
            };
            index_input::check_update(location, &request)
                .map_err(|error| search_diagnostic(error.as_ref(), fallback))?;
            let (model, identity) = active.index(scope)?;
            scope
                .ensure_current()
                .map_err(Into::into)
                .and_then(|()| {
                    index_input::update(location, model, identity, &request, timestamp::now_ms())
                })
                .and_then(json)
        }
        Work::Status => health::status(location).and_then(json),
        Work::Check(options) => health::status(location).and_then(|status| {
            let model = match &status.model {
                None => health::ModelCheck::Skipped("no stored model to compare"),
                Some(stored) => active.compare(scope, stored),
            };
            json(health::evaluate(
                &status,
                &model,
                &options,
                timestamp::now_ms(),
            ))
        }),
        Work::Health => json(health::health(location)),
        Work::References(args) => references::find(&references::Request {
            root: location.root.path(),
            file: Path::new(&args.file_path),
            symbol: &args.symbol,
            line: args.line,
            limit: args.limit.unwrap_or(references::DEFAULT_LIMIT),
            tsc: None,
        })
        .and_then(json),
        Work::Graph(work) => scope
            .ensure_current()
            .map_err(Into::into)
            .and_then(|()| storage::read_graph(location.target(), &location.key))
            .and_then(|graph| answer(&graph, work)),
        Work::CrossRepo(repo_path, limit) => (|| {
            scope.ensure_current()?;
            let source = repo_path
                .as_deref()
                .map(|path| {
                    let root = location
                        .root
                        .path()
                        .join(path)
                        .canonicalize()
                        .map_err(|_| storage::cross_repo::invalid_source_root())?
                        .into_os_string()
                        .into_string()
                        .map_err(|_| storage::cross_repo::invalid_source_root())?;
                    let host = storage::registry::host()
                        .map_err(|_| storage::cross_repo::invalid_source_root())?;
                    Ok::<_, QueryError>((root, host))
                })
                .transpose()?;
            let source = source
                .as_ref()
                .map(|(root, host)| storage::cross_repo::SourceRoot {
                    root,
                    host,
                    in_project: root == &location.key,
                });
            crate::cross_repo::report(location.target(), Some(location), limit, source)
        })(),
        Work::ListRepositories => (|| {
            scope.ensure_current()?;
            let repositories: Vec<_> = storage::registry::checkout_repositories(location, false)?
                .into_iter()
                .map(|repo| {
                    let coverage = match (repo.indexed, repo.indexed_files, repo.eligible_files) {
                        (false, _, _) => "not_indexed",
                        (true, Some(indexed), Some(eligible)) if indexed == eligible => "covered",
                        (true, Some(_), Some(_)) => "partial",
                        (true, _, _) => "untracked",
                    };
                    serde_json::json!({
                        "name": repo.repository.name,
                        "in_project": repo.snapshot_root == location.key,
                        "coverage": coverage,
                    })
                })
                .collect();
            Ok(serde_json::json!({ "repositories": repositories }))
        })(),
        Work::Intent(limit) => scope
            .ensure_current()
            .map_err(Into::into)
            .and_then(|()| storage::read_summaries(location.target(), &location.key))
            .and_then(|stored| {
                const MAX_INTENT_MARKDOWN_JSON_BYTES: usize = 128 * 1024;
                json(crate::intent::render_intent(
                    &stored,
                    limit,
                    Some(MAX_INTENT_MARKDOWN_JSON_BYTES),
                ))
            }),
        Work::Drift(path, threshold) => scope
            .ensure_current()
            .map_err(Into::into)
            .and_then(|()| storage::read_summaries(location.target(), &location.key))
            .and_then(|stored| {
                let text = read_indexed_markdown(location, &stored.files, &path)?;
                json(crate::intent::drift(
                    &stored.directories,
                    &text,
                    path,
                    threshold,
                ))
            }),
    };
    encoded.map_err(|error| search_diagnostic(error.as_ref(), fallback))
}

fn read_indexed_markdown(
    location: &crate::location::Location,
    files: &[String],
    path: &str,
) -> Result<String, QueryError> {
    if !path.ends_with(".md")
        || files
            .binary_search_by(|file| file.as_str().cmp(path))
            .is_err()
    {
        return Err(QueryError(format!(
            "{path} is not an indexed Markdown file in this repository. \
             Run cidx update after creating or changing it; \
             MCP drift reads only indexed regular Markdown files (symlinks are not indexed)."
        )));
    }
    let file = location
        .root
        .open_file(std::path::Path::new(path))
        .map_err(|error| {
            QueryError(if error.kind() == std::io::ErrorKind::NotFound {
                let hint = if path == crate::intent::AGENTS_MD {
                    ". Generate it with cidx intent --out AGENTS.md"
                } else {
                    ""
                };
                format!("{path} not found on disk{hint}")
            } else {
                format!("could not open {path} as a regular file inside the repository")
            })
        })?;
    crate::intent::read_bounded(file)
        .map_err(|error| QueryError(format!("could not read {path}: {error}")))
}

fn answer(graph: &StoredGraph, work: GraphWork) -> Result<serde_json::Value, Box<dyn Error>> {
    match work {
        GraphWork::Importers(file, kinds, limit) => {
            json(query::dependents(graph, &file, &kinds, limit)?)
        }
        GraphWork::Dependencies(file, kinds, limit) => {
            json(query::dependencies(graph, &file, &kinds, limit)?)
        }
        GraphWork::Trace(file, direction, depth, limit) => {
            json(query::trace(graph, &file, direction, depth, limit)?)
        }
        GraphWork::Callers(symbol, file, limit) => {
            json(query::callers(graph, &symbol, file.as_deref(), limit)?)
        }
        GraphWork::Implementors(symbol, file, limit) => {
            json(query::implementors(graph, &symbol, file.as_deref(), limit)?)
        }
        GraphWork::Impact(subject, depth, limit) => {
            json(query::impact(graph, &subject, depth, limit)?)
        }
    }
}

pub(crate) fn serve(scope: SearchScope) -> Result<(), Box<dyn Error>> {
    let scope = scope.resolve()?;
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let (worker, mut jobs) = mpsc::channel::<Job>(4);
    // Gemlet's MLX model must be loaded and used on the same thread.
    thread::Builder::new()
        .name("cidx-worker".into())
        .spawn(move || {
            let mut active = Models::default();
            while let Some(Job { work, reply }) = jobs.blocking_recv() {
                if reply.is_closed() {
                    continue;
                }
                let _ = reply.send(run(work, &scope, &mut active));
            }
        })?;
    runtime.block_on(async {
        Server {
            worker,
            reindex_calls: Arc::default(),
        }
        .serve(stdio_pipes())
        .await?
        .waiting()
        .await?;
        Ok(())
    })
}

/// The tools the server registers, for checks that documentation names real tools.
#[cfg(test)]
pub(crate) fn registered_tools() -> Vec<rmcp::model::Tool> {
    Server::tool_router().list_all()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn admits_a_limited_number_of_calls_per_window() {
        let start = Instant::now();
        let mut calls = VecDeque::new();
        let window = Duration::from_secs(60);
        for offset in 0..5 {
            assert!(admit(
                &mut calls,
                start + Duration::from_secs(offset),
                5,
                window
            ));
        }
        assert!(!admit(
            &mut calls,
            start + Duration::from_secs(59),
            5,
            window
        ));
        assert!(admit(
            &mut calls,
            start + Duration::from_secs(60),
            5,
            window
        ));
        assert!(!admit(
            &mut calls,
            start + Duration::from_secs(60),
            5,
            window
        ));
        assert_eq!(calls.len(), 5);
    }
}
