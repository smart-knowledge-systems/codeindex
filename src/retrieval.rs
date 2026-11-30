use serde::Serialize;

#[derive(Serialize)]
pub(crate) struct SearchHit {
    pub(crate) path: String,
    pub(crate) title: String,
    pub(crate) start_line: u64,
    pub(crate) end_line: u64,
    pub(crate) score: f64,
}

#[derive(Debug)]
pub(crate) enum SearchFailure {
    MissingSnapshot,
    /// Carries a description of the loaded model's source.
    ModelMismatch(String),
    IndexUnavailable,
    #[cfg(feature = "inference")]
    ScopeChanged,
    #[cfg(feature = "inference")]
    InvalidQuery(&'static str),
}

impl std::fmt::Display for SearchFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::MissingSnapshot => "no snapshot for the selected directory. Run cidx index first",
            Self::ModelMismatch(source) => {
                return write!(
                    f,
                    "the repository uses a different embedding model or dimensions than {source}"
                );
            }
            Self::IndexUnavailable => {
                "could not open the configured index. Check its location and access"
            }
            #[cfg(feature = "inference")]
            Self::ScopeChanged => {
                "the repository directory changed. Restart search with the intended directory"
            }
            #[cfg(feature = "inference")]
            Self::InvalidQuery(message) => message,
        })
    }
}

impl std::error::Error for SearchFailure {}

#[cfg(feature = "inference")]
mod infer {
    use std::{
        error::Error,
        io,
        path::{Path, PathBuf},
    };

    use gemlet::{FullEmbedder, Input};

    use crate::{
        model,
        storage::{self, IndexIdentity},
        walker::ScanRoot,
    };

    use super::{SearchFailure, SearchHit, Serialize};

    pub(crate) const DEFAULT_LIMIT: u32 = 10;
    pub(crate) const MAX_LIMIT: u32 = 50;
    const MAX_QUERY_BYTES: usize = 16 * 1024;

    #[derive(Serialize)]
    pub(crate) struct SearchReport {
        pub(crate) hits: Vec<SearchHit>,
        truncated: bool,
    }

    pub(crate) struct SearchRequest {
        pub(crate) query: String,
        pub(crate) limit: u32,
    }

    impl SearchRequest {
        pub(crate) fn validate(&self) -> Result<(), SearchFailure> {
            if self.query.trim().is_empty() || self.query.len() > MAX_QUERY_BYTES {
                return Err(SearchFailure::InvalidQuery(
                    "search query must contain text and be at most 16 KiB",
                ));
            }
            if !(1..=MAX_LIMIT).contains(&self.limit) {
                return Err(SearchFailure::InvalidQuery(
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

    pub(crate) struct ResolvedScope {
        root: ScanRoot,
        key: String,
        target: SearchTarget,
        model_dir: Option<PathBuf>,
    }

    enum SearchTarget {
        Sqlite(PathBuf),
        Postgres(String),
    }

    pub(crate) struct SearchSession {
        model: FullEmbedder,
        identity: IndexIdentity,
    }

    impl SearchScope {
        pub(crate) fn resolve(self) -> Result<ResolvedScope, Box<dyn Error>> {
            let root = ScanRoot::open(&self.path)?;
            let key = root
                .path()
                .to_str()
                .ok_or_else(|| io::Error::other("the repository root must be valid UTF-8"))?
                .to_owned();
            let target = if self.postgres {
                let connection = std::env::var("CIDX_DATABASE_URL")
                    .map_err(|_| io::Error::other("--postgres requires CIDX_DATABASE_URL"))?;
                SearchTarget::Postgres(connection)
            } else {
                let path = self.db.unwrap_or_else(|| root.path().join(".cidx-rust.db"));
                SearchTarget::Sqlite(storage::resolve_sqlite_search_path(&path)?)
            };
            Ok(ResolvedScope {
                root,
                key,
                target,
                model_dir: self.model_dir,
            })
        }
    }

    impl ResolvedScope {
        fn model_dir(&self) -> Option<&Path> {
            self.model_dir.as_deref()
        }

        pub(crate) fn ensure_current(&self) -> Result<(), SearchFailure> {
            self.root
                .ensure_current()
                .map_err(|_| SearchFailure::ScopeChanged)
        }
    }

    impl SearchSession {
        pub(crate) fn open(scope: &ResolvedScope) -> Result<Self, Box<dyn Error>> {
            scope.ensure_current()?;
            let (model, identity) = model::load(scope.model_dir())?;
            Ok(Self { model, identity })
        }

        pub(crate) fn indexed_files(
            &self,
            scope: &ResolvedScope,
        ) -> Result<Vec<String>, Box<dyn Error>> {
            scope.ensure_current()?;
            let files = match &scope.target {
                SearchTarget::Sqlite(path) => {
                    storage::indexed_sqlite(path, &scope.key, &self.identity)?
                }
                SearchTarget::Postgres(connection) => {
                    storage::indexed_postgres(connection, &scope.key, &self.identity)?
                }
            };
            scope.ensure_current()?;
            Ok(files)
        }

        pub(crate) fn search(
            &self,
            scope: &ResolvedScope,
            request: &SearchRequest,
        ) -> Result<SearchReport, Box<dyn Error>> {
            request.validate()?;
            scope.ensure_current()?;
            let input = Input::Query(request.query.trim());
            if self.model.token_count(input)? > FullEmbedder::MAX_TOKENS {
                return Err(SearchFailure::InvalidQuery(
                    "search query exceeds the model's token limit",
                )
                .into());
            }
            let mut embedded = model::embed(&self.model, &[input])?;
            let vector = embedded
                .pop()
                .ok_or_else(|| io::Error::other("missing query vector"))?;
            let limit = request.limit as usize;
            let mut hits = match &scope.target {
                SearchTarget::Sqlite(path) => {
                    storage::search_sqlite(path, &scope.key, &self.identity, &vector, limit)?
                }
                SearchTarget::Postgres(connection) => storage::search_postgres(
                    connection,
                    &scope.key,
                    &self.identity,
                    &vector,
                    limit,
                )?,
            };
            scope.ensure_current()?;
            let truncated = hits.len() > limit;
            hits.truncate(limit);
            Ok(SearchReport { hits, truncated })
        }
    }
}

#[cfg(feature = "inference")]
pub(crate) use infer::*;
