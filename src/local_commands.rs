use std::env;
use std::error::Error;
#[cfg(feature = "inference")]
use std::io::IsTerminal;
use std::io::{self, Write};
use std::num::NonZeroUsize;
#[cfg(feature = "inference")]
use std::path::Path;
use std::path::{self, PathBuf};

use clap::Args;
use serde::Serialize;
#[cfg(feature = "inference")]
use serde_json::json;

use crate::model_settings::{
    ConfiguredModel, ModelFlags, ModelSettings, Origin, QQI_DEVICE_ENV, QqiDevice, THREADS_ENV,
    Workload, WriteLoad, embed_threads, qqi_device,
};
use crate::{StoreArgs, location, models, storage, write_report};
#[cfg(feature = "inference")]
use crate::{index_input, model::Embedder, model_settings::ModelRef, write_text};
use gemlet::FullTokenizer;

pub(crate) const AGENT_GUIDE: &str = include_str!("../llm.txt");

#[derive(Args)]
struct LocalArgs {
    /// Repository directory that the index covers.
    #[arg(default_value = ".")]
    path: PathBuf,
    #[command(flatten)]
    store: StoreArgs,
    /// Select a model directory instead of discovering one.
    #[arg(long)]
    model_dir: Option<PathBuf>,
    #[command(flatten)]
    models: ModelFlags,
}

impl LocalArgs {
    fn models(&self) -> io::Result<ModelSettings> {
        ModelSettings::resolve(&self.models, self.model_dir.as_deref())
    }

    #[cfg(feature = "inference")]
    fn launch_args(&self) -> io::Result<Vec<String>> {
        let root = location::select_root(&self.path, self.store.db.is_some())?;
        let mut args = vec![
            "mcp".to_owned(),
            "--path".to_owned(),
            absolute_arg(root.path())?,
        ];
        if let Some(db) = &self.store.db {
            args.extend(["--db".to_owned(), absolute_arg(db)?]);
        }
        if self.store.postgres {
            args.push("--postgres".to_owned());
        }
        if let Some(model) = &self.model_dir {
            args.extend(["--model-dir".to_owned(), absolute_arg(model)?]);
        }
        args.extend(self.models()?.launch_args());
        Ok(args)
    }
}

#[cfg(feature = "inference")]
fn absolute_arg(path: &Path) -> io::Result<String> {
    path::absolute(path)?
        .into_os_string()
        .into_string()
        .map_err(|_| io::Error::other("MCP configuration paths must be valid UTF-8"))
}

#[cfg(feature = "inference")]
#[derive(Args)]
pub(crate) struct McpConfig {
    #[command(flatten)]
    local: LocalArgs,
    /// Name of the server in the agent's MCP settings.
    #[arg(long, default_value = "codeindex", value_parser = clap::builder::NonEmptyStringValueParser::new())]
    name: String,
}

#[cfg(feature = "inference")]
impl McpConfig {
    pub(crate) fn run(self) -> Result<(), Box<dyn Error>> {
        let mut server = json!({
            "command": absolute_arg(&env::current_exe()?)?,
            "args": self.local.launch_args()?,
        });
        if let Some(data_dir) = env::var_os("CIDX_DATA_DIR") {
            server["env"] = json!({"CIDX_DATA_DIR": absolute_arg(Path::new(&data_dir))?});
        }
        if self.local.store.postgres {
            eprintln!("cidx: set CIDX_DATABASE_URL in the agent's environment for PostgreSQL");
        }
        write_report(&json!({"mcpServers": {self.name: server}}))
    }
}

#[derive(Args)]
pub(crate) struct Config {
    #[command(flatten)]
    local: LocalArgs,
    /// Print JSON instead of text.
    #[arg(long)]
    json: bool,
}

#[derive(Serialize)]
struct Setting<T> {
    value: T,
    source: &'static str,
}

impl<T> Setting<T> {
    fn new(value: T, source: &'static str) -> Self {
        Self { value, source }
    }
}

#[derive(Serialize)]
struct ConfigReport {
    checkout_root: String,
    database_backend: Setting<&'static str>,
    database_path: Option<Setting<String>>,
    database_url_present: Setting<bool>,
    default_sqlite_path: Setting<String>,
    model_dir: Setting<Option<String>>,
    /// Deprecated: the index model's value and source, for scripts written before the split.
    model_id: crate::model_settings::Setting<crate::model_settings::ModelRef>,
    /// The preset the index and query models match, or `custom`.
    model_level: crate::model_settings::Setting<&'static str>,
    index_model: ConfiguredModel,
    query_model: ConfiguredModel,
    embed_threads: EmbedThreads,
    qqi_device: LightDevice,
    mlx_runtime: crate::runtime::RuntimeReport,
    model_base_url: Setting<String>,
    schema_version: Option<i32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    schema_error: Option<String>,
}

impl Config {
    pub(crate) fn run(self) -> Result<(), Box<dyn Error>> {
        let models = self.local.models()?;
        let root = location::select_root(&self.local.path, self.local.store.db.is_some())?;
        let key = root
            .path()
            .to_str()
            .ok_or_else(|| io::Error::other("the repository root must be valid UTF-8"))?;
        let default_sqlite_path = match location::default_sqlite_path(&root) {
            Ok(path) => path,
            Err(_) if self.local.store.postgres || self.local.store.db.is_some() => {
                root.path().join(location::DEFAULT_SQLITE_NAME)
            }
            Err(error) => return Err(error),
        };

        // The connection can contain credentials in URI or keyword syntax, so report presence only.
        let connection = env::var_os("CIDX_DATABASE_URL");
        let database_url_present = Setting::new(connection.is_some(), "CIDX_DATABASE_URL");
        let (database_backend, database_path, schema) = if self.local.store.postgres {
            // A PostgreSQL error can echo the connection string, so it is reported generically.
            let schema = match connection {
                Some(url) => url
                    .into_string()
                    .map_err(|_| "CIDX_DATABASE_URL must use UTF-8".to_owned())
                    .and_then(|url| {
                        read_schema(storage::Target::Postgres(&url), key)
                            .map_err(|_| "could not read the index schema".to_owned())
                    }),
                None => Err("CIDX_DATABASE_URL is not set".to_owned()),
            };
            (Setting::new("postgres", "--postgres"), None, schema)
        } else {
            let (db, source) = match self.local.store.db {
                Some(db) => (storage::resolve_sqlite_search_path(&db)?, "--db"),
                None => (default_sqlite_path.clone(), "default"),
            };
            let schema = read_schema(storage::Target::Sqlite(&db), key)
                .map_err(|error| format!("could not read the index schema: {error}"));
            (
                Setting::new("sqlite", source),
                Some(Setting::new(utf8_path("database_path", &db)?, source)),
                schema,
            )
        };
        let model_dir = match &self.local.model_dir {
            Some(dir) => Setting::new(
                Some(utf8_path("model_dir", &path::absolute(dir)?)?),
                "--model-dir",
            ),
            None if !models.index_model.value.is_default()
                && !models.query_model.value.is_default() =>
            {
                Setting::new(None, "unused: neither configured model is the default")
            }
            None => match models::CachedModel::find() {
                Some(cached) => Setting::new(
                    Some(utf8_path("model_dir", cached.path())?),
                    if env::var_os("CIDX_DATA_DIR").is_some() {
                        "CIDX_DATA_DIR"
                    } else {
                        "cache default"
                    },
                ),
                None => Setting::new(None, "Ollama or Hugging Face discovery"),
            },
        };
        let model_base_url = match env::var("CIDX_MODEL_BASE_URL") {
            Ok(url) if models::validate_base_url(&url).is_ok() => {
                Setting::new(url, "CIDX_MODEL_BASE_URL")
            }
            Err(env::VarError::NotPresent) => {
                Setting::new(models::DEFAULT_BASE_URL.to_owned(), "default")
            }
            _ => Setting::new("<invalid URL>".to_owned(), "CIDX_MODEL_BASE_URL"),
        };

        let (schema_version, schema_error) = match schema {
            Ok(version) => (version, None),
            Err(error) => (None, Some(error)),
        };
        let report = ConfigReport {
            checkout_root: key.to_owned(),
            database_backend,
            database_path,
            database_url_present,
            default_sqlite_path: Setting::new(
                utf8_path("default_sqlite_path", &default_sqlite_path)?,
                "default",
            ),
            model_dir,
            model_id: models.index_model.clone(),
            model_level: models.level,
            index_model: ConfiguredModel::new(models.index_model, self.local.model_dir.as_deref()),
            query_model: ConfiguredModel::new(models.query_model, self.local.model_dir.as_deref()),
            embed_threads: EmbedThreads::configured(),
            qqi_device: LightDevice::configured(),
            mlx_runtime: crate::runtime::RuntimeReport::current(),
            model_base_url,
            schema_version,
            schema_error,
        };
        if self.json {
            write_report(&report)
        } else {
            report.write_text()
        }
    }
}

/// The threads a light index write embeds on, and those of a post-commit update.
#[derive(Serialize)]
struct EmbedThreads {
    value: Option<NonZeroUsize>,
    source: Origin,
    /// The light model's device these threads serve; on MLX each batch is one call on one thread.
    applies_to: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    post_commit: Option<NonZeroUsize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<String>,
}

impl EmbedThreads {
    fn configured() -> Self {
        let both = embed_threads(WriteLoad::Foreground)
            .and_then(|every| Ok((every, embed_threads(WriteLoad::PostCommit)?)));
        match both {
            Ok((every, post_commit)) => Self {
                value: Some(every.value),
                source: every.source,
                applies_to: "cpu",
                post_commit: Some(post_commit.value),
                error: None,
            },
            Err(error) => Self {
                value: None,
                source: Origin::Env(THREADS_ENV),
                applies_to: "cpu",
                post_commit: None,
                error: Some(error.to_string()),
            },
        }
    }
}

/// The device `CIDX_QQI_DEVICE` asks for, and the device the light model loads on for one-shot
/// and for sustained commands, or why it cannot load.
#[derive(Serialize)]
struct LightDevice {
    value: Option<QqiDevice>,
    source: Origin,
    #[serde(skip_serializing_if = "Option::is_none")]
    one_shot: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    sustained: Option<&'static str>,
    /// The device a light model retries on when `auto` chose MLX and MLX fails to load it.
    #[serde(skip_serializing_if = "Option::is_none")]
    fallback: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<String>,
}

impl LightDevice {
    fn configured() -> Self {
        let requested = match qqi_device() {
            Ok(requested) => requested,
            Err(error) => {
                return Self {
                    value: None,
                    source: Origin::Env(QQI_DEVICE_ENV),
                    one_shot: None,
                    sustained: None,
                    fallback: None,
                    error: Some(error.to_string()),
                };
            }
        };
        let placed = [Workload::OneShot, Workload::Sustained]
            .map(|workload| Self::resolve(requested.value, workload));
        let [one_shot, sustained] = placed
            .clone()
            .map(|placed| placed.ok().map(|(device, _)| device));
        Self {
            value: Some(requested.value),
            source: requested.source,
            one_shot,
            sustained,
            fallback: placed.iter().flatten().find_map(|&(_, fallback)| fallback),
            error: placed.into_iter().find_map(Result::err),
        }
    }

    /// The device for `workload` and the device it falls back to.
    #[cfg(feature = "inference")]
    fn resolve(
        requested: QqiDevice,
        workload: Workload,
    ) -> Result<(&'static str, Option<&'static str>), String> {
        use crate::model::{device_name, mlx_fallback, planned_light_device};
        let device = planned_light_device(requested, workload)?;
        Ok((
            device_name(device),
            mlx_fallback(requested, device).map(device_name),
        ))
    }

    #[cfg(not(feature = "inference"))]
    fn resolve(
        _requested: QqiDevice,
        _workload: Workload,
    ) -> Result<(&'static str, Option<&'static str>), String> {
        Err("this cidx has no light model runtime; build it with --features inference".to_owned())
    }
}

fn utf8_path(field: &str, path: &path::Path) -> io::Result<String> {
    path.to_str().map(str::to_owned).ok_or_else(|| {
        io::Error::other(format!(
            "config cannot report {field} {} because it is not valid UTF-8",
            path.display()
        ))
    })
}

fn read_schema(target: storage::Target<'_>, key: &str) -> Result<Option<i32>, Box<dyn Error>> {
    Ok(storage::read_state(target, key)?.map(|state| state.schema_version))
}

impl ConfigReport {
    fn write_text(&self) -> Result<(), Box<dyn Error>> {
        let output = io::stdout();
        let mut output = output.lock();
        let fields = serde_json::to_value(self)?;
        for (name, field) in fields
            .as_object()
            .expect("ConfigReport serializes as an object")
        {
            let Some(source) = field.get("source").and_then(serde_json::Value::as_str) else {
                writeln!(output, "{name} = {}", text_value(field))?;
                continue;
            };
            writeln!(
                output,
                "{name} = {} ({source})",
                text_value(&field["value"])
            )?;
            let details = field.as_object().into_iter().flatten();
            for (key, detail) in
                details.filter(|(key, _)| !matches!(key.as_str(), "value" | "source"))
            {
                writeln!(output, "{name}.{key} = {}", text_value(detail))?;
            }
        }
        Ok(())
    }
}

/// A string without JSON quotes, and any other value as JSON.
fn text_value(value: &serde_json::Value) -> String {
    value
        .as_str()
        .map_or_else(|| value.to_string(), str::to_owned)
}

#[derive(Args)]
pub(crate) struct Setup {
    #[command(flatten)]
    local: LocalArgs,
    /// Approve the plan without prompting.
    #[arg(long)]
    yes: bool,
    /// Print the plan without running any steps.
    #[arg(long)]
    dry_run: bool,
    /// Install a post-commit update hook after indexing.
    #[arg(long)]
    install_hook: bool,
    /// Token budget per chunk, from 1 to 2048 and at most the index model's limit. Reuse the
    /// recorded budget, or default to that limit for a new index or a rebuild with
    /// --replace-model.
    #[arg(long, value_parser = clap::value_parser!(u16).range(1..=FullTokenizer::MAX_TOKENS as i64))]
    max_tokens: Option<u16>,
    /// Rebuild a snapshot that a different model wrote, replacing its stored model identity.
    #[arg(long)]
    replace_model: bool,
}

/// The stored snapshot that setup planned against.
#[cfg(feature = "inference")]
struct PlannedSnapshot {
    identity: storage::StoredIdentity,
    generation: i64,
    /// The snapshot records a token budget, the current chunker and both search routes, so an
    /// update can bring it up to date.
    updatable: bool,
}

/// How setup writes the index.
#[cfg(feature = "inference")]
#[derive(Clone, Copy, Debug, PartialEq)]
enum IndexStep {
    /// No snapshot exists yet.
    Build,
    /// Re-embed only the files that changed since the snapshot.
    Update,
    /// Rewrite the whole snapshot under this policy.
    Rebuild(storage::ModelPolicy),
}

/// When setup fetches the MLX runtime.
#[cfg(feature = "inference")]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RuntimeFetch {
    /// A runtime already matches, `CIDX_MLX_DIR` replaces the search, or no model uses MLX.
    Skip,
    /// Before any model loads, because a configured model would use MLX.
    First,
    /// After the model fetches, if a fetched model is a full model. On `CIDX_QQI_DEVICE=cpu` a
    /// model whose manifest is unknown until it is fetched counts as light, and only a full model
    /// would then use MLX.
    IfFetchedModelIsFull,
}

#[cfg(feature = "inference")]
struct SetupPlan {
    fetch_runtime: RuntimeFetch,
    /// Configured models that setup fetches before indexing.
    fetch: Vec<ModelRef>,
    /// The chunk budget the snapshot recorded.
    stored_tokens: Option<usize>,
    budget: PlannedBudget,
    snapshot: Option<PlannedSnapshot>,
    /// `None` when the model that decides the step is fetched during setup.
    step: Option<IndexStep>,
    model: Option<(Embedder, storage::IndexIdentity)>,
}

/// The chunk budget the plan shows.
#[cfg(feature = "inference")]
#[derive(Clone, Copy, Debug, PartialEq)]
enum PlannedBudget {
    Tokens(usize),
    /// The budget depends on a model that setup fetches first.
    AfterFetch,
}

/// The chunk budget a step writes with. Updating or rebuilding a snapshot under its own model
/// keeps the recorded budget, which a request may only repeat. A new snapshot, or one rebuilt
/// with a replacement model, takes the requested budget or else the index model's limit.
#[cfg(feature = "inference")]
fn chunk_budget(
    step: IndexStep,
    stored: Option<usize>,
    requested: Option<usize>,
    limit: usize,
) -> io::Result<usize> {
    match (step, stored) {
        (
            IndexStep::Update | IndexStep::Rebuild(storage::ModelPolicy::RequireMatch),
            Some(stored),
        ) => index_input::require_token_budget(stored, requested)
            .and_then(|budget| index_input::require_within_limit(budget, limit)),
        _ => index_input::index_budget(requested, limit),
    }
}

/// Chooses how to bring an existing snapshot up to date with the selected model. A model change
/// needs `--replace-model`, as it does for `cidx index`.
#[cfg(feature = "inference")]
fn index_step(
    snapshot: &PlannedSnapshot,
    identity: &storage::IndexIdentity,
    replace_model: bool,
) -> io::Result<IndexStep> {
    let same_model = identity.require_stored(&snapshot.identity).is_ok();
    match (same_model, snapshot.updatable, replace_model) {
        (true, true, _) => Ok(IndexStep::Update),
        (true, false, _) => Ok(IndexStep::Rebuild(storage::ModelPolicy::RequireMatch)),
        (false, _, true) => Ok(IndexStep::Rebuild(storage::ModelPolicy::Replace)),
        (false, _, false) => Err(io::Error::other(format!(
            "the index snapshot needs a rebuild because a different model wrote it, and setup loaded {}. Pass --replace-model to rebuild it with this model, or --index-model or --model-dir to select the model that built it",
            identity.source
        ))),
    }
}

impl Setup {
    pub(crate) fn run(self) -> Result<(), Box<dyn Error>> {
        #[cfg(not(feature = "inference"))]
        return Err(crate::embedding_unavailable());

        #[cfg(feature = "inference")]
        {
            let location = self.local.store.locate(&self.local.path)?;
            crate::hooks::git_dir(&location.root)?;
            if self.install_hook {
                let (paths, _) = crate::prepare_hook(
                    &location,
                    &self.local.store,
                    self.local.model_dir.as_deref(),
                    &self.local.models()?,
                )?;
                crate::hooks::require_replaceable_hook(&paths)?;
            }

            let plan = self.plan(&location)?;
            write_text(&self.plan_text(&location, &plan))?;
            if self.dry_run {
                return Ok(());
            }
            if !self.yes {
                confirm_on_terminal("setup")?;
            }
            self.apply(&location, plan)
        }
    }

    #[cfg(feature = "inference")]
    fn plan(&self, location: &location::Location) -> Result<SetupPlan, Box<dyn Error>> {
        let snapshot =
            storage::read_state(location.target(), &location.key)?.and_then(|state| state.snapshot);
        let coverage = snapshot
            .as_ref()
            .and_then(|snapshot| snapshot.coverage.as_ref());
        let models = self.local.models()?;
        let index = &models.index_model.value;
        let installed_index = match &self.local.model_dir {
            Some(_) => None,
            None => models::CachedModel::locate(index)?,
        };
        let stored_tokens = coverage
            .and_then(|coverage| coverage.max_tokens)
            .map(usize::try_from)
            .transpose()?;
        let snapshot = snapshot.map(|snapshot| PlannedSnapshot {
            updatable: snapshot.lexical
                && snapshot.vectors
                && snapshot.coverage.as_ref().is_some_and(|coverage| {
                    coverage.max_tokens.is_some()
                        && coverage.chunker_version == Some(crate::chunks::CHUNKER_VERSION)
                }),
            identity: snapshot.identity,
            generation: snapshot.generation,
        });
        let fetch_index = if self.local.model_dir.is_none() && !index.is_default() {
            installed_index.is_none()
        } else {
            match crate::describe_model(self.local.model_dir.clone()) {
                Ok(_) => false,
                Err(error) if self.local.model_dir.is_some() => {
                    return Err(io::Error::other(format!(
                        "setup could not use the selected model: {error}"
                    ))
                    .into());
                }
                Err(error) if installed_index.is_some() => {
                    return Err(io::Error::other(format!(
                        "setup could not use cached model {index}: {error}"
                    ))
                    .into());
                }
                Err(_) => true,
            }
        };
        let query = &models.query_model.value;
        let fetch_query = models.is_split() && models::CachedModel::locate(query)?.is_none();
        let fetch: Vec<ModelRef> = [(fetch_index, index), (fetch_query, query)]
            .into_iter()
            .filter(|(missing, _)| *missing)
            .map(|(_, model)| model.clone())
            .collect();
        let fetch_runtime = self.runtime_fetch(&models, &fetch)?;
        // Only an existing snapshot needs the model's identity before any write, and a model
        // loaded before the runtime arrives could pick the wrong device.
        let model = match (
            &snapshot,
            fetch_index || fetch_runtime == RuntimeFetch::First,
        ) {
            (Some(_), false) => Some(self.load_model()?),
            _ => None,
        };
        let step = match (&snapshot, &model) {
            (None, _) => Some(IndexStep::Build),
            (Some(snapshot), Some((_, identity))) => {
                Some(index_step(snapshot, identity, self.replace_model)?)
            }
            (Some(_), None) => None,
        };
        let limit = match (&model, &installed_index) {
            _ if fetch_index => None,
            (Some((model, _)), _) => Some(model.max_tokens()),
            (None, Some(cached)) => Some(crate::model::token_limit(&cached.metadata()?)),
            (None, None) => Some(crate::model::token_limit(&models::ModelMetadata::default())),
        };
        let requested = self.max_tokens.map(usize::from);
        // Without a known step and limit, only a snapshot that setup may not replace keeps a
        // budget it can name before the fetch.
        let budget = match (step, limit, stored_tokens) {
            (Some(step), Some(limit), _) => {
                PlannedBudget::Tokens(chunk_budget(step, stored_tokens, requested, limit)?)
            }
            (None, _, Some(stored)) if !self.replace_model => {
                PlannedBudget::Tokens(index_input::require_token_budget(stored, requested)?)
            }
            _ => requested.map_or(PlannedBudget::AfterFetch, PlannedBudget::Tokens),
        };
        Ok(SetupPlan {
            fetch_runtime,
            fetch,
            stored_tokens,
            budget,
            snapshot,
            step,
            model,
        })
    }

    /// Setup fetches the MLX runtime when an `mlx` build would use MLX for these models and no
    /// runtime matches, so indexing never runs on the CPU only for want of a download. It checks
    /// without loading, and never fetches a package that a set `CIDX_MLX_DIR` would not use.
    /// `fetching` lists the models setup fetches, whose backend may be unknown until then.
    #[cfg(feature = "mlx")]
    fn runtime_fetch(
        &self,
        models: &crate::model_settings::ModelSettings,
        fetching: &[ModelRef],
    ) -> io::Result<RuntimeFetch> {
        use crate::runtime::MlxUse;
        let device = qqi_device()?.value;
        if !crate::runtime::probe().wants_package() {
            return Ok(RuntimeFetch::Skip);
        }
        Ok(
            match crate::runtime::mlx_use(models, self.local.model_dir.as_deref(), device) {
                MlxUse::Required | MlxUse::Preferred => RuntimeFetch::First,
                MlxUse::Unused
                    if fetching
                        .iter()
                        .any(|model| !model.is_default() && !model.is_light_preset()) =>
                {
                    RuntimeFetch::IfFetchedModelIsFull
                }
                MlxUse::Unused => RuntimeFetch::Skip,
            },
        )
    }

    #[cfg(all(feature = "inference", not(feature = "mlx")))]
    fn runtime_fetch(
        &self,
        _models: &crate::model_settings::ModelSettings,
        _fetching: &[ModelRef],
    ) -> io::Result<RuntimeFetch> {
        Ok(RuntimeFetch::Skip)
    }

    #[cfg(feature = "mlx")]
    fn fetch_runtime() -> Result<(), Box<dyn Error>> {
        models::Cache::runtimes_from_env()?.fetch_checked(
            crate::runtime::NAME,
            crate::runtime::VERSION,
            &crate::runtime::base_url(None)?,
            None,
            crate::runtime::check_package,
        )?;
        write_text("Fetched the MLX runtime.\n")?;
        Ok(())
    }

    #[cfg(all(feature = "inference", not(feature = "mlx")))]
    fn fetch_runtime() -> Result<(), Box<dyn Error>> {
        unreachable!("a build without mlx never plans a runtime fetch")
    }

    #[cfg(feature = "inference")]
    fn load_model(&self) -> Result<(Embedder, storage::IndexIdentity), Box<dyn Error>> {
        let model_dir = self.local.model_dir.as_deref();
        let models = self.local.models()?.for_workload(Workload::Sustained);
        crate::model::load_index(&models, model_dir).map_err(|error| {
            if model_dir.is_some() {
                io::Error::other(format!("setup could not use the selected model: {error}")).into()
            } else {
                error
            }
        })
    }

    #[cfg(feature = "inference")]
    fn plan_text(&self, location: &location::Location, plan: &SetupPlan) -> String {
        use std::fmt::Write as _;

        let database = match location.target() {
            storage::Target::Postgres(_) => "PostgreSQL using CIDX_DATABASE_URL".to_owned(),
            storage::Target::Sqlite(db) => format!("SQLite at {}", db.display()),
        };
        let mut text = format!("Set up {}\n", location.root.path().display());
        let runtime = format!("{}/{}", crate::runtime::NAME, crate::runtime::VERSION);
        if plan.fetch_runtime == RuntimeFetch::First {
            let _ = writeln!(text, "  runtime fetch {runtime}");
        }
        for model in &plan.fetch {
            let _ = writeln!(text, "  model fetch {model}");
        }
        if plan.fetch_runtime == RuntimeFetch::IfFetchedModelIsFull {
            let _ = writeln!(
                text,
                "  runtime fetch {runtime} if a fetched model is a full model, which runs only on MLX"
            );
        }
        if let Some(model) = &self.local.model_dir {
            let _ = writeln!(text, "  model directory {}", model.display());
        }
        let _ = writeln!(text, "  init ({database})");
        let action = match plan.step {
            Some(IndexStep::Build) => "index",
            Some(IndexStep::Update) => "update",
            Some(IndexStep::Rebuild(storage::ModelPolicy::RequireMatch)) => {
                "index (rebuild the snapshot, which an earlier cidx format wrote)"
            }
            Some(IndexStep::Rebuild(storage::ModelPolicy::Replace)) => {
                "index (rebuild the snapshot with the selected model, replacing the model that wrote it)"
            }
            None if self.replace_model => {
                "update if the index model wrote the snapshot, otherwise rebuild it with that model"
            }
            None => {
                "update if the index model wrote the snapshot, otherwise stop before indexing. Pass --replace-model to rebuild it instead"
            }
        };
        let budget = match plan.budget {
            PlannedBudget::Tokens(tokens) => format!("{tokens} tokens per chunk"),
            PlannedBudget::AfterFetch => "chunk budget decided after the fetch".to_owned(),
        };
        let _ = writeln!(text, "  {action} ({budget})");
        if self.install_hook {
            text.push_str("  install-hook\n");
        }
        text
    }

    #[cfg(feature = "inference")]
    fn apply(&self, location: &location::Location, plan: SetupPlan) -> Result<(), Box<dyn Error>> {
        if plan.fetch_runtime == RuntimeFetch::First {
            Self::fetch_runtime()?;
        }
        for model in &plan.fetch {
            models::Cache::from_env()?.fetch(
                &model.name,
                &model.version,
                &models::model_base_url(None)?,
                None,
            )?;
            if model.is_default() {
                write_text("Fetched the default model.\n")?;
            } else {
                write_text(&format!("Fetched model {model}.\n"))?;
            }
        }
        if plan.fetch_runtime == RuntimeFetch::IfFetchedModelIsFull
            && self.runtime_fetch(&self.local.models()?, &[])? == RuntimeFetch::First
        {
            Self::fetch_runtime()?;
        }
        let (model, identity) = match plan.model {
            Some(loaded) => loaded,
            None => self.load_model()?,
        };
        let models = self.local.models()?;
        if models.is_split() {
            let (_, query) = crate::model::load_query(&models, self.local.model_dir.as_deref())?;
            query.require_query_index(&identity)?;
        }
        let step = match (plan.step, &plan.snapshot) {
            (Some(step), _) => step,
            (None, Some(snapshot)) => index_step(snapshot, &identity, self.replace_model)?,
            (None, None) => unreachable!("setup chooses Build when no snapshot exists"),
        };
        let generation = plan
            .snapshot
            .as_ref()
            .map_or(0, |snapshot| snapshot.generation);
        let max_tokens = chunk_budget(
            step,
            plan.stored_tokens,
            self.max_tokens.map(usize::from),
            model.max_tokens(),
        )?;
        self.index_and_install_hook(location, step, generation, max_tokens, &model, &identity)
    }

    /// Initializes and writes the index, then installs the hook, so a failed write leaves no
    /// hook that would update an index that does not exist.
    #[cfg(feature = "inference")]
    fn index_and_install_hook(
        &self,
        location: &location::Location,
        step: IndexStep,
        generation: i64,
        max_tokens: usize,
        model: &impl index_input::DocumentModel,
        identity: &storage::IndexIdentity,
    ) -> Result<(), Box<dyn Error>> {
        location.root.ensure_current()?;
        location.claim_primary()?;
        crate::initialize(location.target())?;
        write_text(&write_index(
            location, step, generation, max_tokens, model, identity,
        )?)?;
        if self.install_hook {
            let (paths, spec) = crate::prepare_hook(
                location,
                &self.local.store,
                self.local.model_dir.as_deref(),
                &self.local.models()?,
            )?;
            crate::hooks::install(&paths, &spec, false)?;
            write_text("Post-commit hook is ready.\n")?;
        }
        Ok(())
    }
}

/// Writes the index as `step` directs and returns a line for the user. A rebuild refuses to
/// run when a write landed after setup read `generation`.
#[cfg(feature = "inference")]
fn write_index(
    location: &location::Location,
    step: IndexStep,
    generation: i64,
    max_tokens: usize,
    model: &impl index_input::DocumentModel,
    identity: &storage::IndexIdentity,
) -> Result<String, Box<dyn Error>> {
    let policy = match step {
        IndexStep::Update => {
            let request = index_input::UpdateRequest {
                max_tokens: Some(max_tokens),
                ..Default::default()
            };
            let report = index_input::update(
                location,
                model,
                identity,
                &request,
                crate::timestamp::now_ms(),
            )?;
            return Ok(report.summary());
        }
        IndexStep::Build => storage::ModelPolicy::RequireMatch,
        IndexStep::Rebuild(policy) => policy,
    };
    index_input::persist_with(
        location,
        model,
        identity,
        max_tokens,
        policy,
        Some(generation),
        crate::timestamp::now_ms(),
    )?;
    Ok("Built the index.\n".to_owned())
}

#[cfg(feature = "inference")]
pub(crate) fn confirm_on_terminal(action: &str) -> io::Result<()> {
    let stdin = io::stdin();
    if !stdin.is_terminal() {
        return Err(io::Error::other(format!(
            "{action} requires a terminal for confirmation. Pass --yes to continue"
        )));
    }
    confirm(action, &mut stdin.lock(), &mut io::stderr().lock())
}

#[cfg(feature = "inference")]
fn confirm(action: &str, input: &mut impl io::BufRead, prompt: &mut impl Write) -> io::Result<()> {
    write!(prompt, "Continue with {action}? [y/N] ")?;
    prompt.flush()?;
    let mut answer = String::new();
    input.read_line(&mut answer)?;
    match answer.trim().to_ascii_lowercase().as_str() {
        "y" | "yes" => Ok(()),
        _ => Err(io::Error::other(format!("{action} cancelled"))),
    }
}

#[cfg(test)]
mod tests {
    use clap::CommandFactory;

    use super::*;

    #[cfg(feature = "inference")]
    #[test]
    fn mcp_config_launch_arguments_parse() {
        use clap::Parser;

        if crate::test_env::rerun_hermetic(
            "local_commands::tests::mcp_config_launch_arguments_parse",
        ) {
            return;
        }

        let models = [
            ["--model-dir", "model"].as_slice(),
            &["--model-level", "hybrid"],
            &["--index-model", "other/1"],
            &["--model-level", "light", "--query-model", "other/2"],
        ];
        let stores = [["--postgres"].as_slice(), &["--db", "index.db"]];
        for (store, models) in stores
            .into_iter()
            .flat_map(|store| models.map(|m| (store, m)))
        {
            let cli = crate::Cli::parse_from(
                ["cidx", "mcp-config", "."]
                    .into_iter()
                    .chain(store.iter().copied())
                    .chain(models.iter().copied()),
            );
            let Some(crate::Command::McpConfig(config)) = cli.command else {
                panic!("expected mcp-config");
            };
            let args = config.local.launch_args().unwrap();
            assert!(args.iter().any(|arg| arg == store[0]), "{args:?}");
            let served = crate::Cli::parse_from(
                std::iter::once("cidx").chain(args.iter().map(String::as_str)),
            );
            let Some(crate::Command::Mcp { scope }) = served.command else {
                panic!("expected mcp from {args:?}");
            };
            let pair = |models: ModelSettings| (models.index_model.value, models.query_model.value);
            assert_eq!(
                pair(
                    crate::retrieval::SearchScope::try_from(scope)
                        .unwrap()
                        .models
                ),
                pair(config.local.models().unwrap()),
                "{args:?}"
            );
        }
    }

    #[cfg(feature = "inference")]
    fn planned(fingerprint: &str, updatable: bool) -> PlannedSnapshot {
        let identity = storage::shared_checks::identity(fingerprint);
        PlannedSnapshot {
            identity: storage::StoredIdentity {
                backend: identity.backend,
                fingerprint: identity.fingerprint,
                dimensions: i32::try_from(identity.dimensions).unwrap(),
            },
            generation: 3,
            updatable,
        }
    }

    #[cfg(feature = "inference")]
    #[test]
    fn setup_budget_follows_a_replacement_model_and_keeps_the_recorded_one_otherwise() {
        use IndexStep::{Build, Rebuild, Update};
        use storage::ModelPolicy::{Replace, RequireMatch};

        let full_to_light = Rebuild(Replace);
        assert_eq!(
            chunk_budget(full_to_light, Some(2048), None, 512).unwrap(),
            512
        );
        assert_eq!(
            chunk_budget(full_to_light, Some(2048), Some(256), 512).unwrap(),
            256
        );
        let refusal = chunk_budget(full_to_light, Some(2048), Some(1024), 512).unwrap_err();
        assert!(refusal.to_string().contains("limit of 512"), "{refusal}");
        assert_eq!(
            chunk_budget(Rebuild(Replace), Some(512), None, 2048).unwrap(),
            2048
        );
        assert_eq!(chunk_budget(Build, None, None, 512).unwrap(), 512);
        for step in [Update, Rebuild(RequireMatch)] {
            assert_eq!(chunk_budget(step, Some(512), None, 2048).unwrap(), 512);
            let refusal = chunk_budget(step, Some(2048), None, 512).unwrap_err();
            assert!(refusal.to_string().contains("Run cidx index"), "{refusal}");
            let refusal = chunk_budget(step, Some(512), Some(256), 2048).unwrap_err();
            assert!(refusal.to_string().contains("differs"), "{refusal}");
        }
        assert_eq!(
            chunk_budget(Rebuild(RequireMatch), None, None, 512).unwrap(),
            512
        );
    }

    #[cfg(feature = "inference")]
    #[test]
    fn setup_updates_only_a_current_snapshot_from_the_same_model() {
        use storage::ModelPolicy::{Replace, RequireMatch};

        let loaded = storage::shared_checks::identity("one");
        for replace_model in [false, true] {
            assert_eq!(
                index_step(&planned("one", true), &loaded, replace_model).unwrap(),
                IndexStep::Update
            );
            assert_eq!(
                index_step(&planned("one", false), &loaded, replace_model).unwrap(),
                IndexStep::Rebuild(RequireMatch)
            );
        }
        for updatable in [false, true] {
            assert_eq!(
                index_step(&planned("two", updatable), &loaded, true).unwrap(),
                IndexStep::Rebuild(Replace)
            );
            let refusal = index_step(&planned("two", updatable), &loaded, false)
                .unwrap_err()
                .to_string();
            assert!(refusal.contains("needs a rebuild"), "{refusal}");
            assert!(refusal.contains("Pass --replace-model"), "{refusal}");
        }
    }

    #[cfg(feature = "inference")]
    fn git(repository: &Path, args: &[&str]) {
        let output = std::process::Command::new("git")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env_remove("GIT_DIR")
            .env_remove("GIT_WORK_TREE")
            .env_remove("GIT_INDEX_FILE")
            .arg("-C")
            .arg(repository)
            .args([
                "-c",
                "user.name=fixture",
                "-c",
                "user.email=fixture@example.invalid",
            ])
            .args(args)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    #[cfg(feature = "inference")]
    #[test]
    fn setup_installs_the_hook_only_after_indexing() {
        use clap::Parser;

        let scratch = tempfile::tempdir().unwrap();
        let repository = scratch.path().join("repo");
        std::fs::create_dir(&repository).unwrap();
        git(&repository, &["init", "-q", "--template="]);
        std::fs::create_dir(repository.join(".git/hooks")).unwrap();
        std::fs::write(repository.join("a.rs"), "fn a() {}\n").unwrap();
        git(&repository, &["add", "."]);
        git(&repository, &["commit", "-qm", "initial"]);
        let db = scratch.path().join("index.db");
        let cli = crate::Cli::parse_from([
            "cidx".as_ref(),
            "setup".as_ref(),
            repository.as_os_str(),
            "--db".as_ref(),
            db.as_os_str(),
            "--install-hook".as_ref(),
        ]);
        let Some(crate::Command::Setup(setup)) = cli.command else {
            panic!("expected setup");
        };
        let location = setup.local.store.locate(&setup.local.path).unwrap();
        let hook = repository.join(".git/hooks/post-commit");
        let model = index_input::FixtureModel::word_level();
        let identity = storage::shared_checks::identity("one");
        let snapshot = || {
            storage::read_state(location.target(), &location.key)
                .unwrap()
                .and_then(|state| state.snapshot)
        };

        setup
            .index_and_install_hook(&location, IndexStep::Build, 1, 64, &model, &identity)
            .unwrap_err();
        assert!(snapshot().is_none());
        assert!(!hook.exists(), "a failed write must not install the hook");

        setup
            .index_and_install_hook(&location, IndexStep::Build, 0, 64, &model, &identity)
            .unwrap();
        assert!(snapshot().is_some());
        assert!(hook.exists());
    }

    #[cfg(feature = "inference")]
    #[test]
    fn confirm_accepts_only_yes() {
        for (answer, accepted) in [
            ("y\n", true),
            (" YES \r\n", true),
            ("yes", true),
            ("n\n", false),
            ("yep\n", false),
            ("\n", false),
            ("", false),
        ] {
            let mut prompt = Vec::new();
            let result = confirm("index rebuild", &mut answer.as_bytes(), &mut prompt);
            assert_eq!(result.is_ok(), accepted, "{answer:?}");
            if let Err(error) = result {
                assert_eq!(error.to_string(), "index rebuild cancelled");
            }
            assert_eq!(prompt, b"Continue with index rebuild? [y/N] ");
        }
    }

    #[test]
    fn agent_guide_names_valid_commands() {
        let words = regex::Regex::new(r#""([^"]*)"|'([^']*)'|([^\s"']+)"#).unwrap();
        let mut count = 0;
        for example in AGENT_GUIDE.split('`').skip(1).step_by(2) {
            if !example.starts_with("cidx ") {
                continue;
            }
            let mut end = 0;
            let args: Vec<_> = words
                .captures_iter(example)
                .map(|capture| {
                    let span = capture.get(0).unwrap();
                    assert!(example[end..span.start()].trim().is_empty(), "{example}");
                    end = span.end();
                    let word = (1..=3).find_map(|i| capture.get(i)).unwrap().as_str();
                    if word.starts_with('<') && word.ends_with('>') {
                        "sample"
                    } else {
                        word
                    }
                })
                .collect();
            assert!(example[end..].trim().is_empty(), "{example}");
            if !cfg!(feature = "inference")
                && matches!(args[1], "search" | "mcp" | "serve" | "mcp-config")
            {
                continue;
            }
            crate::Cli::command()
                .try_get_matches_from(args)
                .unwrap_or_else(|error| panic!("invalid guide example {example:?}: {error}"));
            count += 1;
        }
        assert!(count > 0, "the guide must include CLI examples");
    }

    #[cfg(feature = "inference")]
    #[test]
    fn agent_guide_names_registered_mcp_tools_and_parameters() {
        let tools = crate::mcp::registered_tools();
        let parameters: std::collections::BTreeSet<&str> = tools
            .iter()
            .filter_map(|tool| tool.input_schema.get("properties")?.as_object())
            .flat_map(|properties| properties.keys().map(String::as_str))
            .collect();
        let (_, mcp_section) = AGENT_GUIDE
            .split_once("\n## MCP\n")
            .expect("the guide has an MCP section");
        let identifier = regex::Regex::new("^[a-z][A-Za-z_]*$").unwrap();
        let named: std::collections::BTreeSet<&str> = mcp_section
            .split('`')
            .skip(1)
            .step_by(2)
            .filter(|word| identifier.is_match(word))
            .collect();
        for word in &named {
            assert!(
                tools.iter().any(|tool| tool.name == *word) || parameters.contains(word),
                "the guide's MCP section names {word:?}, which is neither a registered tool nor a parameter"
            );
        }
        for tool in &tools {
            assert!(
                named.contains(tool.name.as_ref()),
                "the guide's MCP section omits the {} tool",
                tool.name
            );
        }
    }
}
