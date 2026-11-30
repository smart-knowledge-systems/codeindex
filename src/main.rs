mod chunks;
mod commits;
mod evaluation;
mod index_input;
#[cfg(feature = "inference")]
mod mcp;
#[cfg(feature = "inference")]
mod model;
mod models;
#[cfg(any(feature = "inference", test))]
mod retrieval;
mod secrets;
mod source;
mod storage;
mod walker;

use std::error::Error;
use std::io::{self, Write};
use std::path::PathBuf;
use std::process::ExitCode;

use clap::{Args, Parser, Subcommand};
use gemlet::FullTokenizer;
use serde::Serialize;

#[derive(Parser)]
#[command(version, about = "Search tooling for codebases")]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Split a source or documentation file into model-sized chunks.
    Chunks {
        path: PathBuf,
        #[command(flatten)]
        tokenizer: TokenizerOptions,
    },
    /// Initialize a Rust index database.
    Init {
        /// Local SQLite database path (default: .cidx-rust.db).
        #[arg(long, conflicts_with = "postgres")]
        db: Option<PathBuf>,
        /// Use the local PostgreSQL socket configured in CIDX_DATABASE_URL.
        #[arg(long)]
        postgres: bool,
    },
    /// Embed eligible repository sources and recent commit subjects.
    Index {
        #[arg(default_value = ".")]
        path: PathBuf,
        /// Analyze index inputs locally.
        #[arg(long)]
        dry_run: bool,
        /// Local SQLite index path (default: .cidx-rust.db under the selected directory).
        #[arg(long, conflicts_with_all = ["postgres", "dry_run"])]
        db: Option<PathBuf>,
        /// Use the local PostgreSQL socket configured in CIDX_DATABASE_URL.
        #[arg(long, conflicts_with = "dry_run")]
        postgres: bool,
        /// Replace the directory's stored model identity and whole snapshot when the model differs.
        #[arg(long, conflicts_with = "dry_run")]
        replace_model: bool,
        #[command(flatten)]
        tokenizer: TokenizerOptions,
    },
    /// Inspect files eligible for repository indexing.
    Scan {
        #[arg(default_value = ".")]
        path: PathBuf,
    },
    /// List recent Git commit subjects with detected credentials redacted.
    Commits {
        #[arg(default_value = ".")]
        path: PathBuf,
        #[arg(long, default_value_t = 20, value_parser = clap::value_parser!(u32).range(1..=1000))]
        limit: u32,
    },
    /// Measure file-level retrieval on a labeled corpus.
    Eval(evaluation::EvalArgs),
    /// Fetch and inspect locally cached embedding models.
    Model {
        #[command(subcommand)]
        command: ModelCommand,
    },
    /// Find indexed files by semantic similarity.
    #[cfg(feature = "inference")]
    Search {
        query: String,
        #[arg(long, default_value_t = retrieval::DEFAULT_LIMIT)]
        limit: u32,
        #[command(flatten)]
        scope: SearchArgs,
    },
    /// Serve semantic search for one indexed root over MCP stdio.
    #[cfg(feature = "inference")]
    Mcp {
        #[command(flatten)]
        scope: SearchArgs,
    },
}

#[derive(Subcommand)]
enum ModelCommand {
    /// Download and verify a model version.
    Fetch {
        #[arg(long, default_value = models::DEFAULT_NAME)]
        name: String,
        #[arg(long, default_value = models::DEFAULT_VERSION)]
        version: String,
        /// Override CIDX_MODEL_BASE_URL and the default CDN URL.
        #[arg(long)]
        base_url: Option<String>,
        /// Refuse a manifest whose files total more bytes than this. Overrides CIDX_MODEL_MAX_BYTES.
        #[arg(long, value_name = "BYTES")]
        max_bytes: Option<u64>,
    },
    /// List cached versions and their verification results.
    Status,
    /// Verify all cached versions and fail if any is invalid.
    Verify,
}

#[cfg(feature = "inference")]
#[derive(Args)]
struct SearchArgs {
    /// Scan root used when indexing.
    #[arg(long, default_value = ".")]
    path: PathBuf,
    /// SQLite database path (default: .cidx-rust.db under the selected directory).
    #[arg(long, conflicts_with = "postgres")]
    db: Option<PathBuf>,
    /// Use the local PostgreSQL socket configured in CIDX_DATABASE_URL.
    #[arg(long)]
    postgres: bool,
    /// Choose a model directory instead of discovering one.
    #[arg(long)]
    model_dir: Option<PathBuf>,
}

#[cfg(feature = "inference")]
impl From<SearchArgs> for retrieval::SearchScope {
    fn from(args: SearchArgs) -> Self {
        Self {
            path: args.path,
            db: args.db,
            postgres: args.postgres,
            model_dir: args.model_dir,
        }
    }
}

#[derive(Args)]
struct TokenizerOptions {
    /// Use a standalone EmbeddingGemma 2 tokenizer JSON.
    #[arg(long, conflicts_with = "model_dir")]
    tokenizer: Option<PathBuf>,
    /// Choose the tokenizer's model directory instead of discovering one.
    #[arg(long)]
    model_dir: Option<PathBuf>,
    /// Token budget per chunk, including the document prompt.
    #[arg(long, default_value_t = FullTokenizer::MAX_TOKENS as u16, value_parser = clap::value_parser!(u16).range(1..=FullTokenizer::MAX_TOKENS as i64))]
    max_tokens: u16,
}

impl TokenizerOptions {
    fn load(&self) -> Result<FullTokenizer, Box<dyn Error>> {
        if let Some(path) = &self.tokenizer {
            return Ok(FullTokenizer::from_file(path)?);
        }
        let cached = match self.model_dir {
            Some(_) => None,
            None => models::CachedModel::find(),
        };
        let tokenizer = FullTokenizer::load(
            self.model_dir
                .as_deref()
                .or(cached.as_ref().map(models::CachedModel::path)),
        )?;
        if let Some(cached) = &cached {
            cached.verify_tokenizer(tokenizer.fingerprint())?;
        }
        Ok(tokenizer)
    }
}

#[derive(Serialize)]
struct ChunkOutput<'a> {
    tokenizer_sha256: &'a str,
    #[serde(flatten)]
    report: chunks::ChunkReport,
}

fn run() -> Result<(), Box<dyn Error>> {
    match Cli::parse().command {
        Command::Chunks { path, tokenizer } => {
            if source::SourceKind::for_path(&path).is_none() {
                return Err(io::Error::other(
                    "chunks requires a supported source or documentation file",
                )
                .into());
            }
            let source = std::fs::read_to_string(&path).map_err(|err| {
                io::Error::new(
                    err.kind(),
                    format!("could not read {}: {err}", path.display()),
                )
            })?;
            let max_tokens = usize::from(tokenizer.max_tokens);
            let tokenizer = tokenizer.load()?;
            let report = chunks::with_tokenizer(&path, &source, max_tokens, &tokenizer)?;
            let output = ChunkOutput {
                tokenizer_sha256: tokenizer.fingerprint(),
                report,
            };
            write_report(&output)
        }
        Command::Init { db, postgres } => {
            let report = if postgres {
                let connection = std::env::var("CIDX_DATABASE_URL")
                    .map_err(|_| io::Error::other("--postgres requires CIDX_DATABASE_URL"))?;
                storage::init_postgres(&connection)?
            } else {
                let db = db.unwrap_or_else(|| PathBuf::from(".cidx-rust.db"));
                storage::init_sqlite(&db)?
            };
            write_report(&report)
        }
        Command::Index {
            path,
            dry_run,
            db,
            postgres,
            replace_model,
            tokenizer,
        } => {
            let max_tokens = usize::from(tokenizer.max_tokens);
            if dry_run {
                let tokenizer = tokenizer.load()?;
                return write_report(&index_input::preview(&path, &tokenizer, max_tokens)?);
            }
            write_index(path, db, postgres, replace_model, tokenizer)
        }
        Command::Commits { path, limit } => write_report(&commits::recent(&path, limit as usize)?),
        Command::Scan { path } => write_report(&walker::scan(&path)?),
        Command::Eval(args) => evaluation::run(args),
        Command::Model { command } => run_model(command),
        #[cfg(feature = "inference")]
        Command::Search {
            query,
            limit,
            scope,
        } => {
            let request = retrieval::SearchRequest { query, limit };
            request.validate()?;
            let scope = retrieval::SearchScope::from(scope).resolve()?;
            let session = retrieval::SearchSession::open(&scope)?;
            write_report(&session.search(&scope, &request)?)
        }
        #[cfg(feature = "inference")]
        Command::Mcp { scope } => mcp::serve(scope.into()),
    }
}

fn run_model(command: ModelCommand) -> Result<(), Box<dyn Error>> {
    let cache = models::Cache::from_env()?;
    match command {
        ModelCommand::Fetch {
            name,
            version,
            base_url,
            max_bytes,
        } => write_report(&cache.fetch(&name, &version, base_url, max_bytes)?),
        ModelCommand::Status => write_report(&cache.status()?),
        ModelCommand::Verify => {
            let reports = cache.status()?;
            write_report(&reports)?;
            if reports.iter().all(|report| report.staging) {
                return Err(io::Error::other(
                    "no cached model versions to verify. Run cidx model fetch first",
                )
                .into());
            }
            if reports
                .iter()
                .any(|report| !report.verified && !report.staging)
            {
                return Err(io::Error::other("cached model verification failed").into());
            }
            Ok(())
        }
    }
}

#[cfg(feature = "inference")]
fn write_index(
    path: PathBuf,
    db: Option<PathBuf>,
    postgres: bool,
    replace_model: bool,
    tokenizer: TokenizerOptions,
) -> Result<(), Box<dyn Error>> {
    if tokenizer.tokenizer.is_some() {
        return Err(io::Error::other(
            "--tokenizer is available for --dry-run; indexing uses the model's tokenizer",
        )
        .into());
    }
    let root = walker::ScanRoot::open(&path)?;
    let db = db.unwrap_or_else(|| root.path().join(".cidx-rust.db"));
    let connection;
    let target = if postgres {
        connection = std::env::var("CIDX_DATABASE_URL")
            .map_err(|_| io::Error::other("--postgres requires CIDX_DATABASE_URL"))?;
        index_input::IndexTarget::Postgres(&connection)
    } else {
        index_input::IndexTarget::Sqlite(&db)
    };
    let report = index_input::persist(
        &root,
        tokenizer.model_dir.as_deref(),
        usize::from(tokenizer.max_tokens),
        target,
        if replace_model {
            storage::ModelPolicy::Replace
        } else {
            storage::ModelPolicy::RequireMatch
        },
    )?;
    write_report(&report)
}

#[cfg(not(feature = "inference"))]
fn write_index(
    _: PathBuf,
    _: Option<PathBuf>,
    _: bool,
    _: bool,
    _: TokenizerOptions,
) -> Result<(), Box<dyn Error>> {
    Err(
        io::Error::other("writing embeddings requires a build with --features mlx or inference")
            .into(),
    )
}

fn write_report(report: &impl Serialize) -> Result<(), Box<dyn Error>> {
    let mut stdout = io::stdout().lock();
    serde_json::to_writer_pretty(&mut stdout, report)?;
    writeln!(stdout)?;
    Ok(())
}

#[cfg(feature = "inference")]
fn hint(err: &(dyn Error + 'static)) -> &'static str {
    match err.downcast_ref() {
        Some(retrieval::SearchFailure::ModelMismatch(_)) => {
            ". Pass --model-dir to choose the model that built the index, or run cidx index --replace-model to rebuild the index with this model"
        }
        _ => "",
    }
}

#[cfg(not(feature = "inference"))]
fn hint(_: &(dyn Error + 'static)) -> &'static str {
    ""
}

fn main() -> ExitCode {
    if let Err(err) = run() {
        eprintln!("cidx: {err}{}", hint(err.as_ref()));
        return ExitCode::FAILURE;
    }
    ExitCode::SUCCESS
}
