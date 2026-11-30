mod chunks;
mod commits;
mod index_input;
#[cfg(any(feature = "inference", test))]
mod lexical;
#[cfg(feature = "inference")]
mod mcp;
#[cfg(feature = "inference")]
mod model;
#[cfg(any(feature = "inference", test))]
mod ranking;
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
    /// Find indexed files and commits with semantic, keyword and symbol ranking.
    #[cfg(feature = "inference")]
    Search {
        query: String,
        #[command(flatten)]
        options: SearchFlags,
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
    /// Locate the matching model in an Ollama store or Hugging Face snapshot.
    #[arg(long)]
    model_dir: Option<PathBuf>,
}

#[cfg(feature = "inference")]
#[derive(Clone, Copy, clap::ValueEnum)]
enum OutputFormat {
    Json,
    Pretty,
    Compact,
}

#[cfg(feature = "inference")]
#[derive(Args)]
struct SearchFlags {
    /// Maximum results, from 1 to 50.
    #[arg(long = "top-n", visible_alias = "limit", default_value_t = retrieval::DEFAULT_LIMIT)]
    top_n: u32,
    /// Minimum fused score, from 0 to 2. Exact symbol matches score above 1.
    #[arg(long, default_value_t = retrieval::DEFAULT_MIN_SCORE)]
    min_score: f64,
    /// Languages or extensions to include, such as rust,ts or .proto.
    #[arg(long, value_delimiter = ',')]
    lang: Vec<String>,
    /// Repository-relative directory prefixes to include, such as src/api,lib.
    #[arg(long, value_delimiter = ',')]
    dir: Vec<String>,
    /// Attach line-numbered text from each file's strongest chunk.
    #[arg(long)]
    include_snippet: bool,
    /// Attach the query plan and each result's ranking components.
    #[arg(long)]
    explain: bool,
    /// Output format. Compact prints path:line:score.
    #[arg(long, value_enum, conflicts_with_all = ["pretty", "json"])]
    format: Option<OutputFormat>,
    /// Alias for --format pretty.
    #[arg(long, conflicts_with = "json")]
    pretty: bool,
    /// Alias for --format json.
    #[arg(long)]
    json: bool,
}

#[cfg(feature = "inference")]
impl SearchFlags {
    fn format(&self) -> OutputFormat {
        match (self.format, self.pretty) {
            (Some(format), _) => format,
            (None, true) => OutputFormat::Pretty,
            (None, false) => OutputFormat::Json,
        }
    }

    fn into_options(self) -> retrieval::SearchOptions {
        retrieval::SearchOptions {
            limit: self.top_n,
            min_score: self.min_score,
            languages: self.lang,
            directories: self.dir,
            include_snippet: self.include_snippet,
            explain: self.explain,
        }
    }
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
    /// Locate the tokenizer in an Ollama store or Hugging Face snapshot.
    #[arg(long)]
    model_dir: Option<PathBuf>,
    /// Token budget per chunk, including the document prompt.
    #[arg(long, default_value_t = FullTokenizer::MAX_TOKENS as u16, value_parser = clap::value_parser!(u16).range(1..=FullTokenizer::MAX_TOKENS as i64))]
    max_tokens: u16,
}

impl TokenizerOptions {
    fn load(&self) -> gemlet::Result<FullTokenizer> {
        match &self.tokenizer {
            Some(path) => FullTokenizer::from_file(path),
            None => FullTokenizer::load(self.model_dir.as_deref()),
        }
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
            tokenizer,
        } => {
            let max_tokens = usize::from(tokenizer.max_tokens);
            if dry_run {
                let tokenizer = tokenizer.load()?;
                return write_report(&index_input::preview(&path, &tokenizer, max_tokens)?);
            }
            write_index(path, db, postgres, tokenizer)
        }
        Command::Commits { path, limit } => write_report(&commits::recent(&path, limit as usize)?),
        Command::Scan { path } => write_report(&walker::scan(&path)?),
        #[cfg(feature = "inference")]
        Command::Search {
            query,
            options,
            scope,
        } => {
            let format = options.format();
            let options = options.into_options();
            retrieval::validate_query(&query)?;
            options.validate()?;
            let scope = retrieval::SearchScope::from(scope).resolve()?;
            let session = retrieval::SearchSession::open(&scope)?;
            let report = session.search(&scope, &query, &options)?;
            if report.hits.is_empty() {
                eprintln!(
                    "cidx: no results scored at least {}. Lower --min-score or widen the filters",
                    options.min_score
                );
            }
            match format {
                OutputFormat::Json => write_report(&report),
                OutputFormat::Pretty => write_text(&report.pretty()),
                OutputFormat::Compact => write_text(&report.compact()),
            }
        }
        #[cfg(feature = "inference")]
        Command::Mcp { scope } => mcp::serve(scope.into()),
    }
}

#[cfg(feature = "inference")]
fn write_index(
    path: PathBuf,
    db: Option<PathBuf>,
    postgres: bool,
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
    )?;
    write_report(&report)
}

#[cfg(not(feature = "inference"))]
fn write_index(
    _: PathBuf,
    _: Option<PathBuf>,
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
fn write_text(text: &str) -> Result<(), Box<dyn Error>> {
    io::stdout().lock().write_all(text.as_bytes())?;
    Ok(())
}

fn main() -> ExitCode {
    if let Err(err) = run() {
        eprintln!("cidx: {err}");
        return ExitCode::FAILURE;
    }
    ExitCode::SUCCESS
}
