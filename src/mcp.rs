use std::{collections::BTreeMap, error::Error, thread};

use rmcp::{
    ServiceExt,
    handler::server::wrapper::Parameters,
    model::{CallToolResult, ContentBlock},
    schemars, tool, tool_router,
    transport::stdio_pipes,
};
use tokio::sync::{mpsc, oneshot};

use crate::{
    models::CacheFailure,
    retrieval::{
        DEFAULT_LIMIT, DEFAULT_MIN_SCORE, SearchFailure, SearchOptions, SearchScope, SearchSession,
        reject_option, validate_queries, validate_query,
    },
};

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

impl From<OptionParameters> for SearchOptions {
    fn from(parameters: OptionParameters) -> Self {
        Self {
            limit: parameters.limit.unwrap_or(DEFAULT_LIMIT),
            min_score: parameters.min_score.unwrap_or(DEFAULT_MIN_SCORE),
            languages: parameters.lang.map(Vec::from).unwrap_or_default(),
            directories: parameters.dir.map(Vec::from).unwrap_or_default(),
            include_snippet: parameters.include_snippet.unwrap_or_default(),
            explain: parameters.explain.unwrap_or_default(),
        }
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

enum Work {
    Search(String),
    Batch(Vec<String>),
}

struct Job {
    work: Work,
    options: SearchOptions,
    reply: oneshot::Sender<Result<serde_json::Value, String>>,
}

#[derive(Clone)]
struct Server {
    worker: mpsc::Sender<Job>,
}

#[tool_router(server_handler)]
impl Server {
    #[tool(
        description = "Search indexed source, documentation and recent commit subjects in the configured repository. Fuses semantic, keyword and exact-symbol ranking and returns the strongest chunk per file with line citations.",
        annotations(read_only_hint = true, open_world_hint = false)
    )]
    async fn search(&self, Parameters(args): Parameters<SearchParameters>) -> CallToolResult {
        if let Err(error) = args.options.reject_unknown() {
            return tool_error(error.to_string());
        }
        if let Err(error) = validate_query(&args.query) {
            return tool_error(error.to_string());
        }
        self.submit(Work::Search(args.query), args.options.into())
            .await
    }

    #[tool(
        name = "batchSearch",
        description = "Run several searches in one call with shared options. Embeds each distinct query once and returns results in query order.",
        annotations(read_only_hint = true, open_world_hint = false)
    )]
    async fn batch_search(&self, Parameters(args): Parameters<BatchParameters>) -> CallToolResult {
        if let Err(error) = args.options.reject_unknown() {
            return tool_error(error.to_string());
        }
        if let Err(error) = validate_queries(&args.queries) {
            return tool_error(error.to_string());
        }
        self.submit(Work::Batch(args.queries), args.options.into())
            .await
    }
}

impl Server {
    async fn submit(&self, work: Work, options: SearchOptions) -> CallToolResult {
        if let Err(error) = options.validate() {
            return tool_error(error.to_string());
        }
        let (reply, result) = oneshot::channel();
        let job = Job {
            work,
            options,
            reply,
        };
        match self.worker.try_send(job) {
            Ok(()) => {}
            Err(mpsc::error::TrySendError::Full(_)) => {
                return tool_error("search is busy, retry after pending requests finish");
            }
            Err(mpsc::error::TrySendError::Closed(_)) => {
                return tool_error("search worker is unavailable");
            }
        }
        match result.await {
            Ok(Ok(value)) => CallToolResult::structured(value),
            Ok(Err(error)) => tool_error(error),
            Err(_) => tool_error("search worker is unavailable"),
        }
    }
}

fn tool_error(message: impl Into<String>) -> CallToolResult {
    CallToolResult::error(vec![ContentBlock::text(message.into())])
}

fn search_diagnostic(error: &(dyn Error + 'static), fallback: &str) -> String {
    match error.downcast_ref::<SearchFailure>() {
        Some(SearchFailure::ModelMismatch(_)) => {
            return format!(
                "{error}. Set --model-dir in this MCP server's launch arguments to the model that built the index, or run cidx index --replace-model with this model to rebuild the index"
            );
        }
        Some(error) => return error.to_string(),
        None => {}
    }
    if let Some(failure) = error.downcast_ref::<CacheFailure>() {
        return failure.without_path();
    }
    fallback.to_owned()
}

pub(crate) fn serve(scope: SearchScope) -> Result<(), Box<dyn Error>> {
    let scope = scope.resolve()?;
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let (worker, mut jobs) = mpsc::channel::<Job>(4);
    // Gemlet's MLX model must be loaded and used on the same thread.
    thread::Builder::new()
        .name("cidx-search".into())
        .spawn(move || {
            let mut session = None;
            while let Some(Job {
                work,
                options,
                reply,
            }) = jobs.blocking_recv()
            {
                if reply.is_closed() {
                    continue;
                }
                let active = match &session {
                    Some(active) => active,
                    None => match SearchSession::open(&scope) {
                        Ok(opened) => session.insert(opened),
                        Err(error) => {
                            let _ = reply.send(Err(search_diagnostic(
                                error.as_ref(),
                                "could not load the embedding model. Check the local weights, runtime, and the --model-dir launch argument",
                            )));
                            continue;
                        }
                    },
                };
                let encoded = match work {
                    Work::Search(query) => active
                        .search(&scope, &query, &options)
                        .and_then(|report| Ok(serde_json::to_value(report)?)),
                    Work::Batch(queries) => active
                        .search_batch(&scope, &queries, &options)
                        .and_then(|results| {
                            Ok(serde_json::json!({ "results": serde_json::to_value(results)? }))
                        }),
                };
                let result = encoded.map_err(|error| {
                    search_diagnostic(error.as_ref(), "could not search the configured index")
                });
                let _ = reply.send(result);
            }
        })?;
    runtime.block_on(async {
        Server { worker }
            .serve(stdio_pipes())
            .await?
            .waiting()
            .await?;
        Ok(())
    })
}
