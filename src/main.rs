mod chunks;
mod commits;
mod cross_repo;
mod evaluation;
mod freshness;
mod graph;
mod health;
mod hooks;
mod index_input;
mod intent;
mod lexical;
mod local_commands;
mod location;
#[cfg(feature = "inference")]
mod mcp;
#[cfg(feature = "inference")]
mod model;
mod model_settings;
mod models;
#[cfg(any(feature = "inference", test))]
mod ranking;
mod references;
#[cfg(any(feature = "inference", test))]
mod retrieval;
#[cfg(any(feature = "inference", test))]
mod retrieval_scope;
mod runtime;
mod secrets;
mod source;
mod storage;
mod summaries;
#[cfg(all(test, feature = "inference"))]
mod test_env;
mod timestamp;
mod walker;

use std::error::Error;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use clap::{Args, Parser, Subcommand};
use gemlet::FullTokenizer;
use model_settings::{MODEL_FLAGS, ModelFlags, ModelSettings};
use serde::Serialize;

#[derive(Parser)]
#[command(
    version = env!("CIDX_VERSION"),
    about = "Search tooling for codebases",
    arg_required_else_help = true,
    args_conflicts_with_subcommands = true
)]
struct Cli {
    /// Print the agent usage guide.
    #[arg(long)]
    llm: bool,
    #[command(subcommand)]
    command: Option<Command>,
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
        /// Local SQLite database path (default: .cidx-rust.db in the main checkout).
        #[arg(long, conflicts_with_all = ["postgres", "primary"])]
        db: Option<PathBuf>,
        /// Use the local PostgreSQL socket configured in CIDX_DATABASE_URL.
        #[arg(long, conflicts_with = "primary")]
        postgres: bool,
        /// Designate this Git checkout as the home of the repo's default SQLite database.
        #[arg(long)]
        primary: bool,
    },
    /// Embed eligible repository sources and recent commit subjects.
    Index {
        #[arg(default_value = ".")]
        path: PathBuf,
        /// Select a registered repository by name.
        #[arg(long, conflicts_with_all = ["path", "dry_run"])]
        repo: Option<String>,
        /// Analyze index inputs locally with the full model's tokenizer.
        #[arg(long, conflicts_with_all = MODEL_FLAGS)]
        dry_run: bool,
        /// Local SQLite index path (default: .cidx-rust.db in the main checkout).
        #[arg(long, conflicts_with_all = ["postgres", "dry_run"])]
        db: Option<PathBuf>,
        /// Use the local PostgreSQL socket configured in CIDX_DATABASE_URL.
        #[arg(long, conflicts_with = "dry_run")]
        postgres: bool,
        /// Replace the directory's stored model identity and whole snapshot when the model differs.
        #[arg(long, conflicts_with = "dry_run")]
        replace_model: bool,
        /// Confirm a full rebuild of an existing snapshot without prompting.
        #[arg(long, conflicts_with = "dry_run")]
        yes: bool,
        #[command(flatten)]
        tokenizer: TokenizerOptions,
        #[command(flatten)]
        models: ModelFlags,
    },
    /// Re-embed changed files and remove deleted or newly excluded ones.
    Update {
        #[arg(default_value = ".")]
        path: PathBuf,
        /// Select a registered repository by name.
        #[arg(long, conflicts_with = "path")]
        repo: Option<String>,
        /// Repository-relative files to consider instead of every file.
        #[arg(long, num_args = 1..)]
        files: Vec<String>,
        /// Also consider the files this commit changed against its first parent.
        #[arg(long)]
        commit: Option<String>,
        #[command(flatten)]
        store: StoreArgs,
        /// Choose a model directory instead of discovering one.
        #[arg(long)]
        model_dir: Option<PathBuf>,
        #[command(flatten)]
        models: ModelFlags,
        /// Token budget per chunk, from 1 to 2048. Defaults to, and must equal, the value the
        /// index recorded.
        #[arg(long, value_parser = clap::value_parser!(u16).range(1..=FullTokenizer::MAX_TOKENS as i64))]
        max_tokens: Option<u16>,
    },
    /// Report the snapshot's coverage, model and staleness against the working tree.
    Status {
        #[arg(default_value = ".")]
        path: PathBuf,
        /// Select a registered repository by name.
        #[arg(long, conflicts_with = "path")]
        repo: Option<String>,
        #[command(flatten)]
        store: StoreArgs,
        /// Print JSON instead of text.
        #[arg(long)]
        json: bool,
    },
    /// Export one root's snapshot as a standalone SQLite database.
    Export {
        #[arg(default_value = ".")]
        path: PathBuf,
        #[arg(long, default_value = ".cidx-export.db")]
        out: PathBuf,
        #[arg(long)]
        include_embeddings: bool,
        #[arg(long)]
        redact_commits: bool,
        /// Repository-relative gitignore globs to exclude, separated by commas.
        #[arg(long, value_delimiter = ',')]
        exclude: Vec<String>,
        #[command(flatten)]
        store: StoreArgs,
    },
    /// Audit the indexed paths, skipped files and credential flags in the current working tree.
    Manifest {
        #[arg(default_value = ".")]
        path: PathBuf,
        #[command(flatten)]
        store: StoreArgs,
    },
    /// Register and inspect repositories in one index.
    Repo {
        #[command(subcommand)]
        command: RepoCommand,
        /// Select the directory that holds the default SQLite index.
        #[arg(long, global = true)]
        path: Option<PathBuf>,
        #[arg(long, global = true, conflicts_with = "postgres")]
        db: Option<PathBuf>,
        #[arg(long, global = true)]
        postgres: bool,
    },
    /// Run index health policies and fail when a required one fails.
    Check {
        #[arg(default_value = ".")]
        path: PathBuf,
        #[command(flatten)]
        store: StoreArgs,
        /// Working-tree files that may differ from the index before freshness fails. Without it,
        /// differing files only warn.
        #[arg(long)]
        max_stale_files: Option<usize>,
        /// Choose the model to compare with the index instead of discovering one.
        #[arg(long, conflicts_with = "skip_model")]
        model_dir: Option<PathBuf>,
        /// Skip loading the model to compare it with the index.
        #[arg(long, conflicts_with_all = MODEL_FLAGS)]
        skip_model: bool,
        #[command(flatten)]
        models: ModelFlags,
        /// Print JSON instead of text.
        #[arg(long)]
        json: bool,
    },
    /// Report stored index counts and timestamps without scanning the working tree.
    Health {
        #[arg(default_value = ".")]
        path: PathBuf,
        #[command(flatten)]
        store: StoreArgs,
    },
    /// Check the Git repository, model, index database and hook.
    Doctor {
        #[arg(default_value = ".")]
        path: PathBuf,
        #[command(flatten)]
        store: StoreArgs,
        /// Choose a model directory instead of discovering one.
        #[arg(long)]
        model_dir: Option<PathBuf>,
        #[command(flatten)]
        models: ModelFlags,
        /// Print JSON instead of text.
        #[arg(long)]
        json: bool,
    },
    /// Remove this directory's rows that no snapshot explains, or its snapshot once it is gone.
    Prune {
        /// The indexed directory, which may no longer exist.
        #[arg(default_value = ".")]
        path: PathBuf,
        #[command(flatten)]
        store: StoreArgs,
        /// Prune every root in the index, removing those whose directory is gone.
        #[arg(long)]
        all_roots: bool,
        /// Also examine snapshots that have no registry entry when using --all-roots.
        #[arg(long, requires = "all_roots")]
        include_unregistered: bool,
        /// Also examine roots owned by other hosts. Paths are checked on this machine.
        #[arg(long)]
        include_other_hosts: bool,
        /// Permit deletion when including unregistered or other-host roots.
        #[arg(long)]
        force: bool,
        /// Report what would be removed without removing it.
        #[arg(long)]
        dry_run: bool,
        /// Print JSON instead of text.
        #[arg(long)]
        json: bool,
    },
    /// Install a post-commit hook that runs cidx update in the background.
    InstallHook {
        #[arg(default_value = ".")]
        path: PathBuf,
        #[command(flatten)]
        store: StoreArgs,
        /// Model directory for the hook's updates.
        #[arg(long)]
        model_dir: Option<PathBuf>,
        #[command(flatten)]
        models: ModelFlags,
        /// Move a post-commit hook that cidx did not install aside and install anyway.
        #[arg(long)]
        force: bool,
    },
    /// Remove the cidx post-commit hook and restore any hook it replaced.
    UninstallHook {
        #[arg(default_value = ".")]
        path: PathBuf,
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
    /// Fetch and inspect the MLX runtime that an mlx build loads.
    Runtime {
        #[command(subcommand)]
        command: RuntimeCommand,
    },
    /// Find indexed files and commits with semantic, keyword and symbol ranking.
    #[cfg(feature = "inference")]
    Search {
        /// Search text. With --changed-since alone, lists the changed files instead.
        query: Option<String>,
        #[command(flatten)]
        options: SearchFlags,
        #[command(flatten)]
        scope: SearchArgs,
    },
    /// Find results for several queries with shared options.
    #[cfg(feature = "inference")]
    BatchSearch {
        #[arg(required = true, num_args = 1..=10)]
        queries: Vec<String>,
        #[command(flatten)]
        options: SearchFlags,
        #[command(flatten)]
        scope: SearchArgs,
    },
    /// Find files indexed since a date, with optional semantic ranking.
    #[cfg(feature = "inference")]
    SearchChanged {
        query: Option<String>,
        #[command(flatten)]
        options: SearchFlags,
        #[command(flatten)]
        scope: SearchArgs,
    },
    /// Serve semantic search and graph tools over MCP stdio.
    #[cfg(feature = "inference")]
    #[command(alias = "serve")]
    Mcp {
        #[command(flatten)]
        scope: SearchArgs,
    },
    /// Print an MCP stdio configuration snippet for an agent.
    #[cfg(feature = "inference")]
    McpConfig(local_commands::McpConfig),
    /// Report effective settings and their sources without writing an index.
    #[command(
        long_about = "Report effective settings and their sources without writing an index. Rust has no persisted tunables. Legacy config writes and scoring keys are unsupported."
    )]
    Config(local_commands::Config),
    /// Check, initialize and index a Git repository.
    Setup(local_commands::Setup),
    /// List definitions of a symbol and files that consume it across registered repositories.
    Xref {
        symbol: String,
        #[arg(long, value_enum, default_value = "table")]
        format: XrefFormat,
        #[arg(long, default_value_t = graph::query::DEFAULT_LIMIT)]
        limit: usize,
        /// Select the directory that holds the default SQLite index.
        #[arg(long)]
        path: Option<PathBuf>,
        #[command(flatten)]
        store: StoreArgs,
    },
    /// Summarize name-only dependency edges between registered repositories.
    CrossRepo {
        #[arg(long, default_value_t = graph::query::DEFAULT_LIMIT)]
        limit: usize,
        /// Select the directory that holds the default SQLite index.
        #[arg(long)]
        path: Option<PathBuf>,
        #[command(flatten)]
        store: StoreArgs,
    },
    /// Draw the repository's file import graph from the index.
    Graph {
        /// Output format.
        #[arg(long, value_enum, default_value = "mermaid")]
        format: GraphFormat,
        /// Most import links to draw, heaviest first, from 1 to 5000.
        #[arg(long, default_value_t = graph::query::DEFAULT_GRAPH_LIMIT)]
        limit: usize,
        #[command(flatten)]
        scope: GraphScope,
    },
    /// List the call sites of a symbol, such as save, Store::save or store.save.
    Callers {
        symbol: String,
        /// Keep only calls resolved to this repository-relative file.
        #[arg(long)]
        file: Option<String>,
        #[command(flatten)]
        list: ListArgs,
    },
    /// List the type-checked uses of a TypeScript or JavaScript declaration, without an index.
    References {
        symbol: String,
        /// The file that declares the symbol.
        #[arg(long)]
        file: PathBuf,
        /// Keep only the declaration on this line of the file.
        #[arg(long)]
        line: Option<usize>,
        /// The project directory. A relative --file and the reported paths start here.
        #[arg(long, default_value = ".")]
        path: PathBuf,
        /// Most references to return, from 1 to 500.
        #[arg(long, default_value_t = references::DEFAULT_LIMIT)]
        limit: usize,
        /// The TypeScript 7 compiler to run (default: the file's node_modules, then PATH).
        #[arg(long)]
        tsc: Option<PathBuf>,
    },
    /// List types that extend, implement or mix in a name.
    Implementors {
        name: String,
        /// Keep only references resolved to this repository-relative file.
        #[arg(long)]
        file: Option<String>,
        #[command(flatten)]
        list: ListArgs,
    },
    /// List the edges from other files into a file.
    Dependents {
        file: String,
        /// Edge kinds to include: import, call, inherits. Defaults to all.
        #[arg(long, value_delimiter = ',')]
        kind: Vec<String>,
        #[command(flatten)]
        list: ListArgs,
    },
    /// List a file's edges to other files and the references that reached none.
    Dependencies {
        file: String,
        /// Edge kinds to include: import, call, inherits. Defaults to all.
        #[arg(long, value_delimiter = ',')]
        kind: Vec<String>,
        #[command(flatten)]
        list: ListArgs,
    },
    /// List what reaches a file or symbol through at most --depth edges.
    Impact {
        /// A repository-relative indexed file, or a symbol.
        subject: String,
        /// Edges to follow, from 1 to 10.
        #[arg(long, default_value_t = graph::query::DEFAULT_DEPTH)]
        depth: usize,
        #[command(flatten)]
        list: ListArgs,
    },
    /// Write AGENTS.md sections from the index's directory summaries.
    Intent {
        /// Most directory sections, shallowest first, from 1 to 5000.
        #[arg(long, default_value_t = intent::DEFAULT_LIMIT)]
        limit: usize,
        /// Print a JSON report that holds the Markdown instead of the Markdown itself.
        #[arg(long, conflicts_with = "out")]
        json: bool,
        /// Write the Markdown to this file instead of stdout.
        #[arg(long)]
        out: Option<PathBuf>,
        /// Replace an --out file that cidx intent did not generate.
        #[arg(long, requires = "out")]
        force: bool,
        #[command(flatten)]
        scope: GraphScope,
    },
    /// Compare AGENTS.md sections with the index's directory summaries.
    Drift {
        /// The AGENTS.md to compare (default: AGENTS.md in the --path directory).
        #[arg(long)]
        agents_md: Option<PathBuf>,
        /// Largest drift, 1 minus similarity, that a section may have and stay fresh, from 0 to 1.
        #[arg(long, default_value_t = intent::DEFAULT_THRESHOLD)]
        threshold: f64,
        /// Print JSON instead of a table.
        #[arg(long, conflicts_with = "out")]
        json: bool,
        /// Write the JSON report to this file instead of stdout.
        #[arg(long)]
        out: Option<PathBuf>,
        /// Replace an --out file that is not a cidx drift report.
        #[arg(long, requires = "out")]
        force: bool,
        #[command(flatten)]
        scope: GraphScope,
    },
    /// Follow a file's resolved imports, or its importers, breadth first.
    Trace {
        file: String,
        /// dependencies or importers.
        #[arg(long, default_value = "dependencies")]
        direction: String,
        /// Import levels to follow, from 1 to 10.
        #[arg(long, default_value_t = graph::query::MAX_DEPTH)]
        depth: usize,
        #[command(flatten)]
        list: ListArgs,
    },
}

#[derive(Clone, Copy, clap::ValueEnum)]
enum XrefFormat {
    Table,
    Json,
}

#[derive(Clone, Copy, clap::ValueEnum)]
enum GraphFormat {
    Mermaid,
    Dot,
    Json,
}

/// The indexed directory and store a graph command reads.
#[derive(Args)]
struct GraphScope {
    /// Scan root used when indexing.
    #[arg(long, default_value = ".")]
    path: PathBuf,
    #[command(flatten)]
    store: StoreArgs,
}

impl GraphScope {
    fn read(&self) -> Result<storage::StoredGraph, Box<dyn Error>> {
        let location = self.store.locate(&self.path)?;
        storage::read_graph(location.target(), &location.key)
    }
}

/// Reads an explicit AGENTS.md path, or AGENTS.md at the root of the indexed directory.
fn read_agents_md(
    location: &location::Location,
    explicit: Option<&Path>,
) -> Result<(String, String), Box<dyn Error>> {
    let shown = explicit.map_or_else(
        || intent::AGENTS_MD.to_owned(),
        |path| path.display().to_string(),
    );
    let explicit_root_path = explicit.is_some_and(|path| {
        path.file_name()
            .is_some_and(|name| name == intent::AGENTS_MD)
            && path.parent().is_some_and(|parent| {
                let parent = if parent.as_os_str().is_empty() {
                    Path::new(".")
                } else {
                    parent
                };
                parent
                    .canonicalize()
                    .is_ok_and(|parent| parent == location.root.path())
            })
    });
    let file = match explicit {
        Some(path) if !explicit_root_path => open_explicit_agents_md(path).map_err(|error| {
            io::Error::new(error.kind(), format!("could not read {shown}: {error}"))
        })?,
        _ => {
            let root = &location.root;
            let name = intent::AGENTS_MD;
            let is_link = root
                .dir()
                .symlink_metadata(name)
                .map_err(|error| root_agents_md_error(&shown, error, false))?
                .is_symlink();
            let path = if is_link {
                root.resolve_root_link(name)
            } else {
                Ok(PathBuf::from(name))
            };
            path.and_then(|path| root.open_file(&path))
                .map_err(|error| root_agents_md_error(&shown, error, is_link))?
                .into_std()
        }
    };
    Ok((intent::read_bounded(file)?, shown))
}

fn open_explicit_agents_md(path: &Path) -> io::Result<std::fs::File> {
    let not_regular = || io::Error::other("expected a regular file");
    if !path.metadata()?.is_file() {
        return Err(not_regular());
    }
    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        // A file can become a FIFO between the metadata check and open.
        options.custom_flags(libc::O_NONBLOCK);
    }
    let file = options.open(path)?;
    if !file.metadata()?.is_file() {
        return Err(not_regular());
    }
    Ok(file)
}

fn root_agents_md_error(path: &str, error: io::Error, is_link: bool) -> io::Error {
    let message = if error.kind() == io::ErrorKind::NotFound {
        if is_link {
            format!("{path} symlink target is missing")
        } else {
            format!("{path} not found. Generate it with cidx intent --out AGENTS.md")
        }
    } else {
        format!("could not open {path} as a regular file inside the repository: {error}")
    };
    io::Error::new(error.kind(), message)
}

#[derive(Args)]
struct ListArgs {
    /// Most results to return, from 1 to 500.
    #[arg(long, default_value_t = graph::query::DEFAULT_LIMIT)]
    limit: usize,
    #[command(flatten)]
    scope: GraphScope,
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
    /// Write a local model as <out>/<name>/<version>/ with a manifest that fetch accepts.
    Package {
        /// `ollama:NAME:TAG` for an Ollama library model, or a directory whose visible files are packaged.
        #[arg(long, value_name = "SOURCE", required_unless_present = "files")]
        from: Option<models::PackageSource>,
        /// Add FILE at PATH inside the package. Repeat for each file.
        #[arg(long = "file", id = "files", value_name = "PATH=FILE")]
        files: Vec<models::PackageFile>,
        /// Directory that receives <name>/<version>/.
        #[arg(long)]
        out: PathBuf,
        #[arg(long, default_value = models::DEFAULT_NAME)]
        name: String,
        #[arg(long, default_value = models::DEFAULT_VERSION)]
        version: String,
        /// Record the gemlet runtime that loads the package. Omitted means full.
        #[arg(long, value_enum)]
        backend: Option<models::ModelBackend>,
        /// Record the longest input the model embeds, prompt and special tokens included.
        #[arg(long, value_parser = clap::value_parser!(u32).range(1..))]
        max_tokens: Option<u32>,
        /// Record an index model whose vectors this model can query, by name and the fingerprint
        /// an index records for it. cidx trusts this claim. Repeat for each model.
        #[arg(long, value_name = "MODEL=FINGERPRINT")]
        query_compatible_with: Vec<models::CompatibleModel>,
    },
}

#[derive(Subcommand)]
enum RuntimeCommand {
    /// Download and verify the MLX runtime package this cidx loads from its data directory.
    Fetch {
        /// Override the runtimes sibling of CIDX_MODEL_BASE_URL and the default CDN URL.
        #[arg(long)]
        base_url: Option<String>,
    },
    /// Report the runtime this build would load, without loading it, and the cached packages.
    Status,
    /// Verify all cached runtime packages and fail if any is invalid.
    Verify,
    /// Delete a fetched runtime package, or what interrupted fetches left, from the data
    /// directory.
    Remove {
        /// The package version, such as mlx-c-0.8.0-1.
        #[arg(required_unless_present = "staged", conflicts_with = "staged")]
        version: Option<String>,
        /// Delete the staging directories of interrupted fetches instead. Run it only while no
        /// fetch is running.
        #[arg(long)]
        staged: bool,
    },
    /// Write an MLX runtime as <out>/mlx/<version>/ with a manifest that fetch accepts.
    #[cfg(feature = "mlx")]
    Package {
        /// A runtime directory holding libmlxc.dylib, libmlx.dylib and mlx.metallib. Defaults to
        /// Ollama's.
        #[arg(long, value_name = "DIR")]
        from: Option<PathBuf>,
        /// Add FILE at PATH inside the package, such as a license the source lacks. Repeat for
        /// each file.
        #[arg(long = "file", value_name = "PATH=FILE")]
        files: Vec<models::PackageFile>,
        /// Directory that receives mlx/<version>/.
        #[arg(long)]
        out: PathBuf,
        #[arg(long, default_value = runtime::VERSION)]
        version: String,
    },
}

#[derive(Serialize)]
struct RuntimeStatus {
    runtime: runtime::RuntimeReport,
    /// Every file besides `manifest.json` that the package this build fetches must hold.
    #[cfg(feature = "mlx")]
    package_files: Vec<&'static str>,
    cached: Vec<models::ModelStatus>,
}

#[derive(Serialize)]
struct RuntimeRemoved {
    name: &'static str,
    version: String,
    path: PathBuf,
    removed: bool,
}

#[derive(Serialize)]
struct StagedRemoved {
    name: &'static str,
    removed: Vec<PathBuf>,
}

#[derive(Subcommand)]
enum RepoCommand {
    Add {
        #[arg(id = "root")]
        path: PathBuf,
        #[arg(long)]
        name: Option<String>,
        /// Allow registering a PostgreSQL snapshot whose writing host is unknown.
        #[arg(long)]
        force: bool,
    },
    Remove {
        name: String,
        /// Permit removal of a registration owned by another host.
        #[arg(long)]
        other_host: bool,
    },
    List,
    Status {
        name: Option<String>,
    },
    Purge {
        name: String,
        #[arg(long)]
        force: bool,
        /// Permit deletion of a registration and snapshot owned by another host.
        #[arg(long)]
        other_host: bool,
    },
}

#[derive(Args)]
struct StoreArgs {
    /// SQLite index path (default: .cidx-rust.db in the main checkout).
    #[arg(long, conflicts_with = "postgres")]
    db: Option<PathBuf>,
    /// Use the local PostgreSQL socket configured in CIDX_DATABASE_URL.
    #[arg(long)]
    postgres: bool,
}

impl StoreArgs {
    fn locate(&self, path: &Path) -> Result<location::Location, Box<dyn Error>> {
        location::Location::open(path, self.db.as_deref(), self.postgres)
    }

    fn locate_cross_repo(&self, path: Option<&Path>) -> Result<location::Location, Box<dyn Error>> {
        let selected = location::select_root(path.unwrap_or_else(|| Path::new(".")))?;
        if self.db.is_none() && !self.postgres {
            hooks::worktree_top(&selected).map_err(|error| {
                io::Error::other(format!(
                    "{error}. Pass --db or --postgres outside a Git repository"
                ))
            })?;
        }
        self.locate(selected.path())
    }
}

fn with_store<T>(
    path: Option<&Path>,
    db: Option<&Path>,
    postgres: bool,
    run: impl FnOnce(storage::Target<'_>) -> Result<T, Box<dyn Error>>,
) -> Result<T, Box<dyn Error>> {
    if postgres {
        run(storage::Target::Postgres(&location::database_url()?))
    } else if let Some(db) = db {
        run(storage::Target::Sqlite(db))
    } else {
        let selected = location::select_root(path.unwrap_or_else(|| Path::new(".")))?;
        hooks::worktree_top(&selected).map_err(|error| {
            io::Error::other(format!(
                "{error}. Pass --db or --postgres outside a Git repository"
            ))
        })?;
        run(storage::Target::Sqlite(&location::default_sqlite_path(
            &selected,
        )?))
    }
}

fn repository_path(
    path: PathBuf,
    name: Option<&str>,
    db: Option<&Path>,
    postgres: bool,
) -> Result<PathBuf, Box<dyn Error>> {
    let Some(name) = name else { return Ok(path) };
    if db.is_none() && !postgres {
        return Err(io::Error::other("--repo requires --db or --postgres").into());
    }
    storage::registry::validate_name(name)?;
    let root = location::select_root(&path)?;
    let location = location::Location::open(root.path(), db, postgres)?;
    let entry = storage::registry::checkout_repositories(&location, false)?
        .into_iter()
        .find(|entry| entry.repository.name.eq_ignore_ascii_case(name))
        .ok_or_else(|| io::Error::other(format!("repository '{name}' is not registered")))?;
    Ok(entry.snapshot_root.into())
}

fn run_repo(target: storage::Target<'_>, command: RepoCommand) -> Result<(), Box<dyn Error>> {
    use storage::registry::{self, Removal, Repository};

    match command {
        RepoCommand::Add { path, name, force } => {
            let root = walker::ScanRoot::open(&path)?;
            if hooks::worktree_top(&root)? != root.path() {
                return Err(
                    io::Error::other("repository path must be the Git worktree top level").into(),
                );
            }
            let name = name
                .or_else(|| root.path().file_name()?.to_str().map(str::to_owned))
                .ok_or_else(|| io::Error::other("use --name to name this repository"))?;
            let repository = Repository {
                name,
                root: root
                    .path()
                    .to_str()
                    .ok_or_else(|| io::Error::other("the repository root must be valid UTF-8"))?
                    .to_owned(),
                host: registry::host()?,
                added_at: timestamp::now_ms(),
                identity: location::checkout_identity(root.path()),
            };
            root.ensure_current()?;
            registry::register(target, &repository, force)?;
            write_report(&registry::named(target, &repository.name)?.repository)
        }
        RepoCommand::Status { name: Some(name) } => {
            let local_host = if matches!(target, storage::Target::Postgres(_)) {
                registry::host().ok()
            } else {
                None
            };
            write_report(&registry::named(target, &name)?.report(
                target,
                local_host.as_deref(),
                true,
            ))
        }
        RepoCommand::List | RepoCommand::Status { name: None } => {
            let include_status = matches!(command, RepoCommand::Status { .. });
            let local_host = if matches!(target, storage::Target::Postgres(_)) {
                registry::host().ok()
            } else {
                None
            };
            write_report(
                &registry::repositories(target)?
                    .into_iter()
                    .map(|entry| entry.report(target, local_host.as_deref(), include_status))
                    .collect::<Vec<_>>(),
            )
        }
        RepoCommand::Purge { force: false, .. } => {
            Err(io::Error::other("repo purge requires --force").into())
        }
        RepoCommand::Remove { name, other_host } => {
            report_repo_removal(target, &name, Removal::Unregister, other_host)
        }
        RepoCommand::Purge {
            name,
            force: true,
            other_host,
        } => report_repo_removal(target, &name, Removal::Purge, other_host),
    }
}

fn report_repo_removal(
    target: storage::Target<'_>,
    name: &str,
    action: storage::registry::Removal,
    other_host: bool,
) -> Result<(), Box<dyn Error>> {
    use storage::registry;
    let (root, host) = registry::remove(target, name, &registry::host()?, action, other_host)?;
    write_report(&serde_json::json!({
        "name": name,
        "root": root,
        "host_prefix": registry::host_prefix(&host),
    }))
}

#[cfg(feature = "inference")]
#[derive(Args)]
struct SearchArgs {
    /// Scan root used when indexing.
    #[arg(long, default_value = ".")]
    path: PathBuf,
    /// SQLite database path (default: .cidx-rust.db in the main checkout).
    #[arg(long, conflicts_with = "postgres")]
    db: Option<PathBuf>,
    /// Use the local PostgreSQL socket configured in CIDX_DATABASE_URL.
    #[arg(long)]
    postgres: bool,
    /// Choose a model directory instead of discovering one.
    #[arg(long)]
    model_dir: Option<PathBuf>,
    #[command(flatten)]
    models: ModelFlags,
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
    #[arg(long, default_value_t = retrieval::DEFAULT_MIN_SCORE, allow_negative_numbers = true)]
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
    /// Search project, all registered repositories, or comma-separated repository names.
    #[arg(long)]
    scope: Option<String>,
    #[arg(long, hide = true)]
    since: Option<String>,
    /// Keep files whose current content was indexed since a duration such as 7d, 2w or 3m, or
    /// an ISO 8601 date or UTC time.
    #[arg(long)]
    changed_since: Option<String>,
    /// Attach the stored summary of each directory that holds a file result.
    #[arg(long)]
    include_summary: bool,
    #[arg(long, hide = true)]
    include_skeleton: bool,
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

    /// Legacy flags parse so they fail with the same message as the MCP option.
    fn reject_unsupported(&self) -> Result<(), retrieval::SearchFailure> {
        [
            ("since", self.since.is_some()),
            ("include_skeleton", self.include_skeleton),
        ]
        .into_iter()
        .find(|(_, set)| *set)
        .map_or(Ok(()), |(name, _)| Err(retrieval::reject_option(name)))
    }

    fn into_options(self, now: i64) -> Result<retrieval::SearchOptions, Box<dyn Error>> {
        let changed_since = self
            .changed_since
            .map(|since| timestamp::parse_since(&since, now))
            .transpose()
            .map_err(retrieval::SearchFailure::InvalidQuery)?;
        Ok(retrieval::SearchOptions {
            limit: self.top_n,
            min_score: self.min_score,
            languages: self.lang,
            directories: self.dir,
            include_snippet: self.include_snippet,
            explain: self.explain,
            include_summary: self.include_summary,
            changed_since,
            scope: retrieval_scope::Scope::parse(self.scope.as_deref())?,
        })
    }
}

#[cfg(feature = "inference")]
impl retrieval::SearchScope {
    /// A scope that lists changed files, which needs no model, so the model variables go unread
    /// and the model flags are refused.
    fn without_model(args: SearchArgs) -> io::Result<Self> {
        if let Some(flag) = args.models.first_given() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!(
                    "the argument '{flag}' cannot be used with '--changed-since' without a query, which loads no model"
                ),
            ));
        }
        Ok(Self {
            models: ModelSettings::unused(),
            path: args.path,
            db: args.db,
            postgres: args.postgres,
            model_dir: args.model_dir,
        })
    }
}

#[cfg(feature = "inference")]
impl TryFrom<SearchArgs> for retrieval::SearchScope {
    type Error = io::Error;

    fn try_from(args: SearchArgs) -> io::Result<Self> {
        Ok(Self {
            models: ModelSettings::resolve(&args.models, args.model_dir.as_deref())?,
            path: args.path,
            db: args.db,
            postgres: args.postgres,
            model_dir: args.model_dir,
        })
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
    /// Token budget per chunk, including the document prompt, from 1 to 2048. Defaults to the
    /// index model's limit, and indexing refuses a budget above it.
    #[arg(long, value_parser = clap::value_parser!(u16).range(1..=FullTokenizer::MAX_TOKENS as i64))]
    max_tokens: Option<u16>,
}

impl TokenizerOptions {
    /// The budget for commands that measure with the full model's tokenizer.
    fn full_budget(&self) -> usize {
        self.max_tokens
            .map_or(FullTokenizer::MAX_TOKENS, usize::from)
    }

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

fn run(command: Command) -> Result<(), Box<dyn Error>> {
    match command {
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
            let max_tokens = tokenizer.full_budget();
            let tokenizer = tokenizer.load()?;
            let report = chunks::with_tokenizer(&path, &source, max_tokens, &tokenizer)?;
            let output = ChunkOutput {
                tokenizer_sha256: tokenizer.fingerprint(),
                report,
            };
            write_report(&output)
        }
        Command::Init {
            db,
            postgres,
            primary,
        } => {
            if postgres {
                write_report(&initialize(storage::Target::Postgres(
                    &location::database_url()?,
                ))?)
            } else if let Some(db) = db {
                write_report(&initialize(storage::Target::Sqlite(&db))?)
            } else if primary {
                write_report(&location::initialize_primary(Path::new("."))?)
            } else {
                let location = location::Location::open(Path::new("."), None, false)?;
                let report = initialize(location.target())?;
                location.claim_primary()?;
                write_report(&report)
            }
        }
        Command::Index {
            path,
            repo,
            dry_run,
            db,
            postgres,
            replace_model,
            yes,
            tokenizer,
            models,
        } => {
            if dry_run {
                ModelSettings::resolve(&models, tokenizer.model_dir.as_deref())?
                    .require_full_index("index --dry-run")?;
                let max_tokens = tokenizer.full_budget();
                let tokenizer = tokenizer.load()?;
                let root = location::select_root(&path)?;
                return write_report(&index_input::preview(root.path(), &tokenizer, max_tokens)?);
            }
            let models = ModelSettings::resolve(&models, tokenizer.model_dir.as_deref())?
                .for_workload(model_settings::Workload::Sustained);
            let path = repository_path(path, repo.as_deref(), db.as_deref(), postgres)?;
            write_index(path, db, postgres, replace_model, yes, tokenizer, &models)
        }
        #[cfg(feature = "inference")]
        Command::Update {
            path,
            repo,
            files,
            commit,
            store,
            model_dir,
            models,
            max_tokens,
        } => {
            let models = ModelSettings::resolve(&models, model_dir.as_deref())?;
            let path = repository_path(path, repo.as_deref(), store.db.as_deref(), store.postgres)?;
            let location = store.locate(&path)?;
            let request = index_input::UpdateRequest {
                files,
                commit,
                max_tokens: max_tokens.map(usize::from),
            };
            let models = models.for_workload(request.workload());
            run_update(&location, &models, model_dir.as_deref(), &request)
        }
        #[cfg(not(feature = "inference"))]
        Command::Update { .. } => Err(embedding_unavailable()),
        Command::Status {
            path,
            repo,
            store,
            json,
        } => {
            let path = repository_path(path, repo.as_deref(), store.db.as_deref(), store.postgres)?;
            let report = health::status(&store.locate(&path)?)?;
            if json {
                write_report(&report)
            } else {
                write_text(&report.text())
            }
        }
        Command::Export {
            path,
            out,
            include_embeddings,
            redact_commits,
            exclude,
            store,
        } => {
            let location = store.locate(&path)?;
            let mut patterns = ignore::gitignore::GitignoreBuilder::new(location.root.path());
            for pattern in &exclude {
                patterns.add_line(None, pattern)?;
            }
            let options = storage::export::Options {
                include_embeddings,
                redact_commits,
                exclude: &patterns.build()?,
            };
            write_report(&storage::export::snapshot(
                location.target(),
                &location.key,
                &out,
                &options,
            )?)
        }
        Command::Manifest { path, store } => {
            write_report(&health::manifest(&store.locate(&path)?)?)
        }
        Command::Repo {
            command,
            path,
            db,
            postgres,
        } => with_store(path.as_deref(), db.as_deref(), postgres, |target| {
            run_repo(target, command)
        }),
        Command::Check {
            path,
            store,
            max_stale_files,
            model_dir,
            skip_model,
            models,
            json,
        } => {
            let location = store.locate(&path)?;
            let status = health::status(&location)?;
            let model = if skip_model {
                health::ModelCheck::Skipped("--skip-model was passed")
            } else {
                let models = ModelSettings::resolve(&models, model_dir.as_deref())?;
                model_check(&status, &models, model_dir.as_deref())
            };
            let options = health::CheckOptions { max_stale_files };
            let report = health::evaluate(&status, &model, &options, timestamp::now_ms());
            if json {
                write_report(&report)?;
            } else {
                write_text(&report.text())?;
            }
            if report.passed {
                Ok(())
            } else {
                Err(io::Error::other("a required health policy failed").into())
            }
        }
        Command::Health { path, store } => write_report(&health::health(&store.locate(&path)?)),
        Command::Doctor {
            path,
            store,
            model_dir,
            models,
            json,
        } => {
            let models = ModelSettings::resolve(&models, model_dir.as_deref())?;
            let location = store.locate(&path)?;
            let runtime = doctor_runtime(&models, model_dir.as_deref());
            let report = health::doctor(&location, describe_models(&models, model_dir), runtime);
            if json {
                write_report(&report)?;
            } else {
                write_text(&report.text())?;
            }
            if report.passed {
                Ok(())
            } else {
                Err(io::Error::other("a required check failed").into())
            }
        }
        Command::Prune {
            path,
            store,
            all_roots,
            include_unregistered,
            include_other_hosts,
            force,
            dry_run,
            json,
        } => {
            if force && !(include_unregistered || include_other_hosts) {
                return Err(io::Error::other(
                    "prune --force requires --include-unregistered or --include-other-hosts",
                )
                .into());
            }
            if !dry_run && !force && (include_other_hosts || include_unregistered) {
                let flag = if include_other_hosts {
                    "--include-other-hosts"
                } else {
                    "--include-unregistered"
                };
                return Err(io::Error::other(format!(
                    "prune {flag} requires --force unless --dry-run is set because paths are checked on this machine"
                )).into());
            }
            let location = path.is_dir().then(|| store.locate(&path)).transpose()?;
            let key = match &location {
                Some(location) => location.key.clone(),
                None => prune_key(&path)?,
            };
            let db = store
                .db
                .or_else(|| location.as_ref()?.sqlite_path().map(Path::to_owned));
            let connection;
            let target = if store.postgres {
                connection = location::database_url()?;
                storage::Target::Postgres(&connection)
            } else {
                storage::Target::Sqlite(db.as_deref().ok_or_else(|| {
                    io::Error::other("the checkout is gone; pass --db for its index")
                })?)
            };
            let scope = storage::PruneScope {
                root: (!all_roots).then_some(key.as_str()),
                host: &storage::registry::host,
                include_unregistered,
                include_other_hosts,
            };
            let report = storage::prune(target, scope, dry_run, root_presence)?;
            if json {
                write_report(&report)
            } else {
                write_text(&(prune_text(&report) + &unreachable_text(&report)))
            }
        }
        Command::InstallHook {
            path,
            store,
            model_dir,
            models,
            force,
        } => {
            let models = ModelSettings::resolve(&models, model_dir.as_deref())?;
            let location = store.locate(&path)?;
            #[cfg(feature = "inference")]
            require_hook_model(&location, &models, model_dir.as_deref())?;
            install_hook(&location, &store, model_dir.as_deref(), &models, force)
        }
        Command::UninstallHook { path } => {
            let root = walker::ScanRoot::open(&path)?;
            write_report(&hooks::uninstall(&hooks::locate(&root)?)?)
        }
        Command::Commits { path, limit } => write_report(&commits::recent(&path, limit as usize)?),
        Command::Scan { path } => write_report(&walker::scan(&path)?),
        Command::Eval(args) => evaluation::run(args),
        Command::Model { command } => run_model(command),
        Command::Runtime { command } => run_runtime(command),
        #[cfg(feature = "inference")]
        Command::Search {
            query,
            options,
            scope,
        } => run_search(query, options, scope),
        #[cfg(feature = "inference")]
        Command::SearchChanged {
            query,
            options,
            scope,
        } => {
            if options.changed_since.is_none() {
                return Err(retrieval::SearchFailure::InvalidQuery(
                    "search-changed requires --changed-since",
                )
                .into());
            }
            run_search(query, options, scope)
        }
        #[cfg(feature = "inference")]
        Command::BatchSearch {
            queries,
            options,
            scope,
        } => {
            options.reject_unsupported()?;
            let format = options.format();
            let options = options.into_options(timestamp::now_ms())?;
            let filter = options.validate()?;
            retrieval::validate_queries(&queries)?;
            let scope = retrieval::SearchScope::try_from(scope)?.resolve()?;
            let roots = scope.roots(&options)?;
            let session = retrieval::SearchSession::open(&scope)?;
            let results = session.search_batch(&scope, &roots, &queries, &options)?;
            for (position, result) in results.iter().enumerate() {
                if result.report.hits.is_empty() {
                    eprintln!(
                        "cidx: batch query {}: {}",
                        position + 1,
                        result.report.empty_reason(&filter)
                    );
                }
            }
            match format {
                OutputFormat::Json => write_report(&serde_json::json!({ "results": results })),
                OutputFormat::Pretty | OutputFormat::Compact => {
                    for result in results {
                        write_text(&format!("{}\n", result.query))?;
                        write_search_text(format, &result.report)?;
                    }
                    Ok(())
                }
            }
        }
        #[cfg(feature = "inference")]
        Command::Mcp { scope } => {
            let scope = retrieval::SearchScope::try_from(scope)?;
            mcp::serve(retrieval::SearchScope {
                models: scope
                    .models
                    .for_workload(model_settings::Workload::Sustained),
                ..scope
            })
        }
        #[cfg(feature = "inference")]
        Command::McpConfig(args) => args.run(),
        Command::Config(args) => args.run(),
        Command::Setup(args) => args.run(),
        Command::Xref {
            symbol,
            format,
            limit,
            path,
            store,
        } => {
            let location = store.locate_cross_repo(path.as_deref())?;
            write_text(&cross_repo::xref(
                location.target(),
                Some(&location),
                &symbol,
                limit,
                matches!(format, XrefFormat::Json),
            )?)
        }
        Command::CrossRepo { limit, path, store } => {
            let location = store.locate_cross_repo(path.as_deref())?;
            write_report(&cross_repo::report(
                location.target(),
                Some(&location),
                limit,
                None,
            )?)
        }
        Command::Graph {
            format,
            limit,
            scope,
        } => {
            let limit = graph::query::graph_limit(limit)?;
            let imports = graph::query::import_graph(&scope.read()?, limit);
            match format {
                GraphFormat::Json => write_report(&imports),
                GraphFormat::Mermaid => write_text(&imports.mermaid()),
                GraphFormat::Dot => write_text(&imports.dot()),
            }
        }
        Command::Callers { symbol, file, list } => {
            let limit = graph::query::limit(list.limit)?;
            let graph = list.scope.read()?;
            write_report(&graph::query::callers(
                &graph,
                &symbol,
                file.as_deref(),
                limit,
            )?)
        }
        Command::References {
            symbol,
            file,
            line,
            path,
            limit,
            tsc,
        } => write_report(&references::find(&references::Request {
            root: &path,
            file: &file,
            symbol: &symbol,
            line,
            limit,
            tsc: tsc.as_deref(),
        })?),
        Command::Implementors { name, file, list } => {
            let limit = graph::query::limit(list.limit)?;
            let graph = list.scope.read()?;
            write_report(&graph::query::implementors(
                &graph,
                &name,
                file.as_deref(),
                limit,
            )?)
        }
        Command::Dependents { file, kind, list } => {
            let limit = graph::query::limit(list.limit)?;
            let kinds = graph::query::KindFilter::parse(&kind)?;
            let graph = list.scope.read()?;
            write_report(&graph::query::dependents(&graph, &file, &kinds, limit)?)
        }
        Command::Dependencies { file, kind, list } => {
            let limit = graph::query::limit(list.limit)?;
            let kinds = graph::query::KindFilter::parse(&kind)?;
            let graph = list.scope.read()?;
            write_report(&graph::query::dependencies(&graph, &file, &kinds, limit)?)
        }
        Command::Impact {
            subject,
            depth,
            list,
        } => {
            let (depth, limit) = (
                graph::query::depth(depth)?,
                graph::query::limit(list.limit)?,
            );
            let graph = list.scope.read()?;
            write_report(&graph::query::impact(&graph, &subject, depth, limit)?)
        }
        Command::Intent {
            limit,
            json,
            out,
            force,
            scope,
        } => {
            let limit = intent::limit(limit)?;
            let location = scope.store.locate(&scope.path)?;
            let stored = storage::read_summaries(location.target(), &location.key)?;
            let report = intent::intent(&stored, limit);
            if report.truncated {
                let advice = if limit < intent::MAX_LIMIT {
                    ". Raise --limit to include more"
                } else {
                    ""
                };
                eprintln!(
                    "cidx: wrote {} of {} directories{advice}",
                    report.directories, report.total
                );
            }
            match out {
                Some(path) => {
                    intent::write_output(&path, &report.markdown, intent::Output::Intent, force)?;
                    eprintln!("cidx: wrote {}", path.display());
                    Ok(())
                }
                None if json => write_report(&report),
                None => write_text(&report.markdown),
            }
        }
        Command::Drift {
            agents_md,
            threshold,
            json,
            out,
            force,
            scope,
        } => {
            let threshold = intent::threshold(threshold)?;
            let location = scope.store.locate(&scope.path)?;
            let summaries = storage::read_directory_summaries(location.target(), &location.key)?;
            let (text, shown) = read_agents_md(&location, agents_md.as_deref())?;
            let report = intent::drift(&summaries, &text, shown, threshold);
            match out {
                Some(path) => {
                    let encoded = serde_json::to_string_pretty(&report)? + "\n";
                    intent::write_output(&path, &encoded, intent::Output::Drift, force)?;
                    eprintln!("cidx: wrote {}", path.display());
                    Ok(())
                }
                None if json => write_report(&report),
                None => write_text(&report.text()),
            }
        }
        Command::Trace {
            file,
            direction,
            depth,
            list,
        } => {
            let direction = graph::query::Direction::parse(&direction)?;
            let (depth, limit) = (
                graph::query::depth(depth)?,
                graph::query::limit(list.limit)?,
            );
            let graph = list.scope.read()?;
            write_report(&graph::query::trace(
                &graph, &file, direction, depth, limit,
            )?)
        }
    }
}

#[cfg(feature = "inference")]
fn run_search(
    query: Option<String>,
    flags: SearchFlags,
    scope: SearchArgs,
) -> Result<(), Box<dyn Error>> {
    flags.reject_unsupported()?;
    let format = flags.format();
    let options = flags.into_options(timestamp::now_ms())?;
    let filter = options.validate()?;
    if let Some(query) = &query {
        retrieval::validate_query(query)?;
    } else if options.changed_since.is_none() {
        return Err(retrieval::SearchFailure::InvalidQuery(
            "search needs a query unless --changed-since lists changed files",
        )
        .into());
    }
    let scope = if query.is_some() {
        retrieval::SearchScope::try_from(scope)?
    } else {
        retrieval::SearchScope::without_model(scope)?
    }
    .resolve()?;
    let roots = scope.roots(&options)?;
    let Some(query) = query else {
        let report = scope.changed(&roots, &options)?;
        return match format {
            OutputFormat::Json => write_report(&report),
            OutputFormat::Pretty | OutputFormat::Compact => {
                if let Some(note) = report.scope_note {
                    eprintln!("cidx: {note}");
                }
                write_text(&report.text())
            }
        };
    };
    let session = retrieval::SearchSession::open(&scope)?;
    let report = session.search_roots(&scope, &roots, &query, &options)?;
    if report.hits.is_empty() {
        eprintln!("cidx: {}", report.empty_reason(&filter));
    }
    write_search_text(format, &report)
}

#[cfg(feature = "inference")]
fn write_search_text(
    format: OutputFormat,
    report: &retrieval::SearchReport,
) -> Result<(), Box<dyn Error>> {
    if !matches!(format, OutputFormat::Json)
        && let Some(note) = report.scope_note
    {
        eprintln!("cidx: {note}");
    }
    match format {
        OutputFormat::Json => write_report(report),
        OutputFormat::Pretty => write_text(&report.pretty()),
        OutputFormat::Compact => write_text(&report.compact()),
    }
}

fn run_model(command: ModelCommand) -> Result<(), Box<dyn Error>> {
    let cache = models::Cache::from_env;
    match command {
        ModelCommand::Fetch {
            name,
            version,
            base_url,
            max_bytes,
        } => write_report(&cache()?.fetch(
            &name,
            &version,
            &models::model_base_url(base_url)?,
            max_bytes,
        )?),
        ModelCommand::Status => write_report(&cache()?.status()?),
        ModelCommand::Package {
            from,
            files,
            out,
            name,
            version,
            backend,
            max_tokens,
            query_compatible_with,
        } => write_report(&models::package(
            from.as_ref(),
            &files,
            &out,
            &name,
            &version,
            models::ModelMetadata {
                backend,
                max_tokens,
                query_compatible_with,
            },
        )?),
        ModelCommand::Verify => verify_cache(&cache()?, "model", "cidx model fetch"),
    }
}

/// Reports every cached version and fails when none is cached or any fails its checks.
fn verify_cache(cache: &models::Cache, kind: &str, fetch: &str) -> Result<(), Box<dyn Error>> {
    let reports = cache.status()?;
    write_report(&reports)?;
    if reports.iter().all(|report| report.staging) {
        return Err(io::Error::other(format!(
            "no cached {kind} versions to verify. Run {fetch} first"
        ))
        .into());
    }
    if reports
        .iter()
        .any(|report| !report.verified && !report.staging)
    {
        return Err(io::Error::other(format!("cached {kind} verification failed")).into());
    }
    Ok(())
}

fn run_runtime(command: RuntimeCommand) -> Result<(), Box<dyn Error>> {
    let cache = models::Cache::runtimes_from_env;
    match command {
        #[cfg(feature = "mlx")]
        RuntimeCommand::Fetch { base_url } => write_report(&cache()?.fetch_checked(
            runtime::NAME,
            runtime::VERSION,
            &runtime::base_url(base_url)?,
            None,
            runtime::check_package,
        )?),
        #[cfg(not(feature = "mlx"))]
        RuntimeCommand::Fetch { .. } => Err(io::Error::other(
            "this cidx was built without mlx and never loads an MLX runtime; fetch one with an mlx build",
        )
        .into()),
        RuntimeCommand::Status => write_report(&RuntimeStatus {
            runtime: runtime::RuntimeReport::current(),
            #[cfg(feature = "mlx")]
            package_files: runtime::package_contents(),
            cached: cache()?.status()?,
        }),
        RuntimeCommand::Verify => verify_cache(&cache()?, "runtime", "cidx runtime fetch"),
        RuntimeCommand::Remove {
            version: Some(version),
            ..
        } => {
            let path = cache()?.remove(runtime::NAME, &version)?;
            write_report(&RuntimeRemoved {
                name: runtime::NAME,
                version,
                path,
                removed: true,
            })
        }
        RuntimeCommand::Remove { version: None, .. } => write_report(&StagedRemoved {
            name: runtime::NAME,
            removed: cache()?.remove_staged(runtime::NAME)?,
        }),
        #[cfg(feature = "mlx")]
        RuntimeCommand::Package {
            from,
            files,
            out,
            version,
        } => write_report(&runtime::package(from.as_deref(), &files, &out, &version)?),
    }
}

fn initialize(target: storage::Target<'_>) -> Result<storage::InitReport, Box<dyn Error>> {
    match target {
        storage::Target::Sqlite(path) => storage::init_sqlite(path),
        storage::Target::Postgres(connection) => storage::init_postgres(connection),
    }
}

#[cfg(feature = "inference")]
fn write_index(
    path: PathBuf,
    db: Option<PathBuf>,
    postgres: bool,
    replace_model: bool,
    yes: bool,
    tokenizer: TokenizerOptions,
    models: &ModelSettings,
) -> Result<(), Box<dyn Error>> {
    if tokenizer.tokenizer.is_some() {
        return Err(io::Error::other(
            "--tokenizer is available for --dry-run; indexing uses the model's tokenizer",
        )
        .into());
    }
    let location = location::Location::open(&path, db.as_deref(), postgres)?;
    let expected_generation = if yes {
        None
    } else {
        let snapshot =
            storage::read_state(location.target(), &location.key)?.and_then(|state| state.snapshot);
        if snapshot.is_some() {
            eprintln!(
                "An index already exists for {}. A full rebuild re-embeds every eligible file. Use cidx update for an incremental refresh.",
                location.key
            );
            local_commands::confirm_on_terminal("index rebuild")?;
        }
        Some(snapshot.map_or(0, |snapshot| snapshot.generation))
    };
    location.claim_primary()?;
    let report = index_input::persist(
        &location,
        models,
        tokenizer.model_dir.as_deref(),
        tokenizer.max_tokens.map(usize::from),
        if replace_model {
            storage::ModelPolicy::Replace
        } else {
            storage::ModelPolicy::RequireMatch
        },
        expected_generation,
        timestamp::now_ms(),
    )?;
    write_report(&report)
}

fn install_hook(
    location: &location::Location,
    store: &StoreArgs,
    model_dir: Option<&Path>,
    models: &ModelSettings,
    force: bool,
) -> Result<(), Box<dyn Error>> {
    let (paths, spec) = prepare_hook(location, store, model_dir, models)?;
    write_report(&hooks::install(&paths, &spec, force)?)
}

/// Loads an index model the hook will pin and requires it to match any stored snapshot, so the
/// hook's background updates do not fail on every commit.
#[cfg(feature = "inference")]
fn require_hook_model(
    location: &location::Location,
    models: &ModelSettings,
    model_dir: Option<&Path>,
) -> Result<(), Box<dyn Error>> {
    if !models.index_model.source.is_explicit() {
        return Ok(());
    }
    let (_, identity) = model::load_index(models, model_dir)?;
    match storage::read_state(location.target(), &location.key)?.and_then(|state| state.snapshot) {
        Some(snapshot) => identity.require_stored(&snapshot.identity),
        None => Ok(()),
    }
}

fn prepare_hook(
    location: &location::Location,
    store: &StoreArgs,
    model_dir: Option<&Path>,
    models: &ModelSettings,
) -> Result<(hooks::HookPaths, hooks::HookSpec), Box<dyn Error>> {
    let spec = hook_spec(location, store, model_dir, models)?;
    hooks::require_default_hooks(&location.root, &spec)?;
    Ok((hooks::locate(&location.root)?, spec))
}

#[cfg(feature = "inference")]
fn run_update(
    location: &location::Location,
    models: &ModelSettings,
    model_dir: Option<&Path>,
    request: &index_input::UpdateRequest,
) -> Result<(), Box<dyn Error>> {
    index_input::check_update(location, request)?;
    let (model, identity) = model::load_index(models, model_dir)?;
    write_report(&index_input::update(
        location,
        &model.with_load(request.load()),
        &identity,
        request,
        timestamp::now_ms(),
    )?)
}

/// Compares the configured index model, and a separate query model, with the stored identity.
#[cfg(feature = "inference")]
fn model_check(
    status: &health::StatusReport,
    models: &ModelSettings,
    model_dir: Option<&Path>,
) -> health::ModelCheck {
    let Some(stored) = &status.model else {
        return health::ModelCheck::Skipped("no stored model to compare");
    };
    let identity = |loaded: Result<(model::Embedder, _), Box<dyn Error>>, role| {
        loaded
            .map(|(_, identity)| identity)
            .map_err(|error| format!("could not load the {role}: {error}"))
    };
    let index = identity(model::load_index(models, model_dir), "embedding model");
    let query = models
        .is_split()
        .then(|| identity(model::load_query(models, model_dir), "query model"));
    health::ModelCheck::compare(
        stored,
        index.as_ref().map_err(Clone::clone),
        query
            .as_ref()
            .map(|query| query.as_ref().map_err(Clone::clone)),
        |error| format!("{error}{}", hint(error)),
    )
}

#[cfg(not(feature = "inference"))]
fn model_check(
    _: &health::StatusReport,
    _: &ModelSettings,
    _: Option<&Path>,
) -> health::ModelCheck {
    health::ModelCheck::Skipped("this build cannot load embedding models")
}

#[cfg(not(feature = "inference"))]
fn embedding_unavailable() -> Box<dyn Error> {
    io::Error::other("writing embeddings requires a build with --features mlx or inference").into()
}

/// Finds the tokenizer of the default or explicit full model, without loading inference weights.
fn describe_model(model_dir: Option<PathBuf>) -> Result<String, String> {
    let options = TokenizerOptions {
        tokenizer: None,
        model_dir,
        max_tokens: None,
    };
    options
        .load()
        .map(|tokenizer| format!("found a model with tokenizer {}", tokenizer.fingerprint()))
        .map_err(|error| format!("{error}. Run cidx model fetch or pass --model-dir"))
}

/// The MLX runtime check for `doctor`: required when a configured model needs MLX, a warning
/// when the light model would only prefer it, and absent when nothing would use it. An invalid
/// `CIDX_QQI_DEVICE` fails the check, since no light model can load until it is fixed.
#[cfg(feature = "mlx")]
fn doctor_runtime(
    models: &ModelSettings,
    model_dir: Option<&Path>,
) -> Option<(bool, Result<String, String>)> {
    let device = match model_settings::qqi_device() {
        Ok(device) => device.value,
        Err(error) => return Some((true, Err(error.to_string()))),
    };
    match runtime::mlx_use(models, model_dir, device) {
        runtime::MlxUse::Unused => None,
        uses => Some((
            uses == runtime::MlxUse::Required,
            runtime::RuntimeReport::current().summary(),
        )),
    }
}

#[cfg(not(feature = "mlx"))]
fn doctor_runtime(
    _models: &ModelSettings,
    _model_dir: Option<&Path>,
) -> Option<(bool, Result<String, String>)> {
    None
}

/// Finds the configured index model, and a separate query model, without loading weights.
fn describe_models(models: &ModelSettings, model_dir: Option<PathBuf>) -> Result<String, String> {
    let index = &models.index_model.value;
    let found = if model_dir.is_some() || index.is_default() {
        describe_model(model_dir)?
    } else {
        installed(index)?
    };
    if !models.is_split() {
        return Ok(found);
    }
    let query = installed(&models.query_model.value)?;
    Ok(format!("{found}; {query}"))
}

/// Confirms that a configured model package is cached, from its verified marker.
fn installed(model: &model_settings::ModelRef) -> Result<String, String> {
    match models::CachedModel::open(model) {
        Ok(Some(cached)) => cached
            .metadata()
            .map(|metadata| {
                format!(
                    "found {} model {model}",
                    match metadata.backend.unwrap_or_default() {
                        models::ModelBackend::Full => "full",
                        models::ModelBackend::Qqi => "QQI",
                    }
                )
            })
            .map_err(|error| error.to_string()),
        Ok(None) => Err(models::NotInstalled(model.clone()).to_string()),
        Err(error) => Err(format!("could not read the cidx model cache: {error}")),
    }
}

/// Leave the default SQLite path out of the hook so updates follow a new primary checkout.
fn hook_spec(
    location: &location::Location,
    store: &StoreArgs,
    model_dir: Option<&Path>,
    models: &ModelSettings,
) -> Result<hooks::HookSpec, Box<dyn Error>> {
    let utf8 = |path: &Path| {
        path.to_str()
            .map(str::to_owned)
            .ok_or_else(|| io::Error::other("hook paths must be valid UTF-8"))
    };
    let mut options = Vec::new();
    match (location.sqlite_path(), &store.db) {
        (Some(db), Some(_)) => options.extend(["--db".to_owned(), utf8(db)?]),
        (Some(_), None) => {}
        (None, _) => options.push("--postgres".to_owned()),
    }
    if let Some(model_dir) = model_dir {
        options.extend(["--model-dir".to_owned(), utf8(&model_dir.canonicalize()?)?]);
    }
    options.extend(models.index_args());
    Ok(hooks::HookSpec {
        cidx: utf8(&std::env::current_exe()?.canonicalize()?)?,
        subdirectory: hooks::worktree_subdirectory(&location.root)?,
        options,
    })
}

/// The snapshot key of `path`: its canonical path, or for a directory that is gone, its
/// canonical parent joined with its name.
fn prune_key(path: &Path) -> Result<String, Box<dyn Error>> {
    let path = std::path::absolute(path)?;
    let resolved = match path.canonicalize() {
        Ok(resolved) => resolved,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            match (path.parent().map(Path::canonicalize), path.file_name()) {
                (Some(Ok(parent)), Some(name)) => parent.join(name),
                _ => path,
            }
        }
        Err(error) => return Err(error.into()),
    };
    Ok(resolved
        .into_os_string()
        .into_string()
        .map_err(|_| io::Error::other("the repository root must be valid UTF-8"))?)
}

/// A root is missing only while its parent directory exists, so an unmounted volume or a
/// removed ancestor does not cost the snapshot.
fn root_presence(root: &str) -> storage::RootPresence {
    let path = Path::new(root);
    match path.try_exists() {
        Ok(true) => storage::RootPresence::Present,
        Ok(false) if path.parent().is_some_and(Path::is_dir) => storage::RootPresence::Missing,
        Ok(false) | Err(_) => storage::RootPresence::Unreachable,
    }
}

fn prune_text(report: &storage::PruneReport) -> String {
    if let Some(host) = &report.skipped_other_host {
        return format!(
            "Skipped the selected root because it is owned by host {host}. Use --include-other-hosts to examine it.\n"
        );
    }
    let mut skipped = if report.skipped_unregistered == 0 {
        String::new()
    } else {
        format!(
            "Skipped {} unregistered roots. Use --include-unregistered to examine them.\n",
            report.skipped_unregistered
        )
    };
    if report.skipped_other_hosts > 0 {
        let noun = if report.skipped_other_hosts == 1 {
            "root"
        } else {
            "roots"
        };
        skipped.push_str(&format!(
            "Skipped {} {noun} owned by another host. Use --include-other-hosts to examine them.\n",
            report.skipped_other_hosts
        ));
    }
    if report.is_clean() {
        if skipped.is_empty() {
            return "Nothing to prune.\n".to_owned();
        }
        return skipped;
    }
    let verb = if report.dry_run {
        "Would remove"
    } else {
        "Removed"
    };
    let mut output = format!(
        "{verb} {} embeddings, {} file states, {} graph edges and {} keyword rows.\n",
        report.embeddings, report.files, report.edges, report.keyword_rows
    );
    for root in &report.roots {
        output.push_str(&format!(
            "{verb} the snapshot of missing directory {root}\n"
        ));
    }
    output.push_str(&skipped);
    output
}

fn unreachable_text(report: &storage::PruneReport) -> String {
    report
        .unreachable
        .iter()
        .map(|root| {
            format!("Kept the snapshot of {root}: its parent directory is missing too, as on an unmounted volume\n")
        })
        .collect()
}

#[cfg(not(feature = "inference"))]
fn write_index(
    _: PathBuf,
    _: Option<PathBuf>,
    _: bool,
    _: bool,
    _: bool,
    _: TokenizerOptions,
    _: &ModelSettings,
) -> Result<(), Box<dyn Error>> {
    Err(embedding_unavailable())
}

fn write_report(report: &impl Serialize) -> Result<(), Box<dyn Error>> {
    let mut stdout = io::stdout().lock();
    serde_json::to_writer_pretty(&mut stdout, report)?;
    writeln!(stdout)?;
    Ok(())
}

fn write_text(text: &str) -> Result<(), Box<dyn Error>> {
    io::stdout().lock().write_all(text.as_bytes())?;
    Ok(())
}

#[cfg(feature = "inference")]
fn hint(err: &(dyn Error + 'static)) -> &'static str {
    if let Some(error) = err.downcast_ref::<retrieval_scope::RepositorySearchError>()
        && let Some(source) = error.source()
    {
        return hint(source);
    }
    match err.downcast_ref() {
        Some(retrieval::SearchFailure::ModelMismatch { .. }) => {
            ". Pass --index-model or --model-dir to choose the model that built the index, or run cidx index --replace-model to rebuild the index with this model"
        }
        Some(retrieval::SearchFailure::QueryModelIncompatible { .. }) => {
            ". Choose a query model that declares the index model with --query-model or --model-level, or rebuild the index with the configured index model and cidx index --replace-model"
        }
        _ => "",
    }
}

#[cfg(not(feature = "inference"))]
fn hint(_: &(dyn Error + 'static)) -> &'static str {
    ""
}

fn main() -> ExitCode {
    // cidx picks and verifies the runtime itself, so gemlet must never load one it found.
    #[cfg(feature = "mlx")]
    gemlet::mlx_runtime::disable_default_search();
    let cli = Cli::parse();
    let result = if cli.llm {
        write_text(local_commands::AGENT_GUIDE)
    } else {
        run(cli.command.expect("clap requires a command or --llm"))
    };
    if let Err(err) = result {
        eprintln!("cidx: {err}{}", hint(err.as_ref()));
        return ExitCode::FAILURE;
    }
    ExitCode::SUCCESS
}
