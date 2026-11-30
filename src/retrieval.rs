use serde::Serialize;

#[derive(Serialize)]
pub(crate) struct SearchHit {
    pub(crate) path: String,
    pub(crate) title: String,
    pub(crate) start_line: u64,
    pub(crate) end_line: u64,
    pub(crate) score: f64,
}

#[cfg(feature = "inference")]
mod infer {
    use std::{error::Error, io, path::PathBuf};

    use gemlet::{FullEmbedder, Input};

    use crate::{
        index_input::IndexTarget,
        model,
        storage::{self, IndexIdentity},
    };

    use super::{SearchHit, Serialize};

    pub(crate) const DEFAULT_LIMIT: u32 = 10;
    pub(crate) const MAX_LIMIT: u32 = 50;
    const MAX_QUERY_BYTES: usize = 16 * 1024;

    #[derive(Serialize)]
    pub(crate) struct SearchReport {
        hits: Vec<SearchHit>,
        truncated: bool,
    }

    pub(crate) struct SearchRequest {
        pub(crate) query: String,
        pub(crate) limit: u32,
    }

    impl SearchRequest {
        pub(crate) fn validate(&self) -> io::Result<()> {
            if self.query.trim().is_empty() || self.query.len() > MAX_QUERY_BYTES {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "search query must contain text and be at most 16 KiB",
                ));
            }
            if !(1..=MAX_LIMIT).contains(&self.limit) {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "search limit must be between 1 and 50",
                ));
            }
            Ok(())
        }
    }

    pub(crate) struct SearchScope {
        pub(crate) path: PathBuf,
        pub(crate) db: Option<PathBuf>,
        pub(crate) postgres: bool,
        pub(crate) model_dir: Option<PathBuf>,
    }

    pub(crate) struct SearchSession {
        root: String,
        db: PathBuf,
        connection: Option<String>,
        model: FullEmbedder,
        identity: IndexIdentity,
    }

    impl SearchSession {
        pub(crate) fn open(scope: &SearchScope) -> Result<Self, Box<dyn Error>> {
            let root = scope.path.canonicalize()?;
            let db = scope
                .db
                .clone()
                .unwrap_or_else(|| root.join(".cidx-rust.db"));
            let root = root
                .into_os_string()
                .into_string()
                .map_err(|_| io::Error::other("the repository root must be valid UTF-8"))?;
            let connection = scope
                .postgres
                .then(|| std::env::var("CIDX_DATABASE_URL"))
                .transpose()
                .map_err(|_| io::Error::other("--postgres requires CIDX_DATABASE_URL"))?;
            let (model, identity) = model::load(scope.model_dir.as_deref())?;
            Ok(Self {
                root,
                db,
                connection,
                model,
                identity,
            })
        }

        pub(crate) fn search(
            &self,
            request: &SearchRequest,
        ) -> Result<SearchReport, Box<dyn Error>> {
            request.validate()?;
            let input = Input::Query(request.query.trim());
            if self.model.token_count(input)? > FullEmbedder::MAX_TOKENS {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "search query exceeds the model's token limit",
                )
                .into());
            }
            let mut embedded = model::embed(&self.model, &[input])?;
            let vector = embedded
                .pop()
                .ok_or_else(|| io::Error::other("missing query vector"))?;
            let limit = request.limit as usize;
            let target = self
                .connection
                .as_deref()
                .map_or(IndexTarget::Sqlite(&self.db), IndexTarget::Postgres);
            let mut hits = match target {
                IndexTarget::Sqlite(path) => {
                    storage::search_sqlite(path, &self.root, &self.identity, &vector, limit)?
                }
                IndexTarget::Postgres(connection) => storage::search_postgres(
                    connection,
                    &self.root,
                    &self.identity,
                    &vector,
                    limit,
                )?,
            };
            let truncated = hits.len() > limit;
            hits.truncate(limit);
            Ok(SearchReport { hits, truncated })
        }
    }
}

#[cfg(feature = "inference")]
pub(crate) use infer::*;
