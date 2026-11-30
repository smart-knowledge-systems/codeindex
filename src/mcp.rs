use std::{error::Error, thread};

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
        DEFAULT_LIMIT, SearchFailure, SearchReport, SearchRequest, SearchScope, SearchSession,
    },
};

#[derive(serde::Deserialize, schemars::JsonSchema)]
struct SearchParameters {
    /// Code-related search text.
    query: String,
    /// Maximum files to return, from 1 to 50. Defaults to 10.
    limit: Option<u32>,
}

struct Job {
    request: SearchRequest,
    reply: oneshot::Sender<Result<SearchReport, String>>,
}

#[derive(Clone)]
struct Server {
    worker: mpsc::Sender<Job>,
}

#[tool_router(server_handler)]
impl Server {
    #[tool(
        description = "Search indexed source and documentation in the configured repository. Returns the strongest matching chunk per file with line citations.",
        annotations(read_only_hint = true, open_world_hint = false)
    )]
    async fn search(&self, Parameters(args): Parameters<SearchParameters>) -> CallToolResult {
        let request = SearchRequest {
            query: args.query,
            limit: args.limit.unwrap_or(DEFAULT_LIMIT),
        };
        if let Err(error) = request.validate() {
            return tool_error(error.to_string());
        }
        let (reply, result) = oneshot::channel();
        match self.worker.try_send(Job { request, reply }) {
            Ok(()) => {}
            Err(mpsc::error::TrySendError::Full(_)) => {
                return tool_error("search is busy, retry after pending requests finish");
            }
            Err(mpsc::error::TrySendError::Closed(_)) => {
                return tool_error("search worker is unavailable");
            }
        }
        match result.await {
            Ok(Ok(report)) => match serde_json::to_value(report) {
                Ok(value) => CallToolResult::structured(value),
                Err(_) => tool_error("could not encode the search result"),
            },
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
            while let Some(Job { request, reply }) = jobs.blocking_recv() {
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
                let result = active.search(&scope, &request).map_err(|error| {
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
