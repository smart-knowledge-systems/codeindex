use std::env;
use std::error::Error;
use std::io::{self, IsTerminal, Write};
use std::path::{self, Path, PathBuf};

use clap::Args;
use serde::Serialize;
#[cfg(feature = "inference")]
use serde_json::json;

use crate::{StoreArgs, health, location, models, storage, walker, write_report, write_text};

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
}

#[cfg(feature = "inference")]
impl LocalArgs {
    fn launch_args(&self) -> io::Result<Vec<String>> {
        let root = walker::ScanRoot::open(&self.path)?;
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
    #[arg(long, default_value = "codeindex")]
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
    database_backend: Setting<&'static str>,
    database_path: Option<Setting<PathBuf>>,
    database_url_present: Setting<bool>,
    default_sqlite_path: Setting<PathBuf>,
    model_dir: Setting<Option<PathBuf>>,
    model_id: Setting<String>,
    model_base_url: Setting<String>,
    schema_version: Option<i32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    schema_error: Option<&'static str>,
}

impl Config {
    pub(crate) fn run(self) -> Result<(), Box<dyn Error>> {
        let root = walker::ScanRoot::open(&self.local.path)?;
        let key = root
            .path()
            .to_str()
            .ok_or_else(|| io::Error::other("the repository root must be valid UTF-8"))?;
        let default_sqlite_path = root.path().join(location::DEFAULT_SQLITE_NAME);

        // The connection can contain credentials in URI or keyword syntax, so report presence only.
        let connection = env::var_os("CIDX_DATABASE_URL");
        let database_url_present = Setting::new(connection.is_some(), "CIDX_DATABASE_URL");
        let (database_backend, database_path, schema) = if self.local.store.postgres {
            let schema = match connection {
                Some(url) => url
                    .into_string()
                    .map_err(|_| "CIDX_DATABASE_URL must use UTF-8")
                    .and_then(|url| read_schema(storage::Target::Postgres(&url), key)),
                None => Ok(None),
            };
            (Setting::new("postgres", "--postgres"), None, schema)
        } else {
            let (db, source) = match self.local.store.db {
                Some(db) => (storage::resolve_sqlite_search_path(&db)?, "--db"),
                None => (default_sqlite_path.clone(), "default"),
            };
            let schema = read_schema(storage::Target::Sqlite(&db), key);
            (
                Setting::new("sqlite", source),
                Some(Setting::new(db, source)),
                schema,
            )
        };
        let model_dir = match self.local.model_dir {
            Some(dir) => Setting::new(Some(path::absolute(dir)?), "--model-dir"),
            None => match models::CachedModel::find() {
                Some(cached) => Setting::new(
                    Some(cached.path().to_owned()),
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
            database_backend,
            database_path,
            database_url_present,
            default_sqlite_path: Setting::new(default_sqlite_path, "default"),
            model_dir,
            model_id: Setting::new(
                format!("{}/{}", models::DEFAULT_NAME, models::DEFAULT_VERSION),
                "default",
            ),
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

fn read_schema(target: storage::Target<'_>, key: &str) -> Result<Option<i32>, &'static str> {
    storage::read_state(target, key)
        .map(|state| state.map(|state| state.schema_version))
        .map_err(|_| "could not read the index schema")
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
            if let Some(source) = field.get("source").and_then(serde_json::Value::as_str) {
                let value = &field["value"];
                if let Some(text) = value.as_str() {
                    writeln!(output, "{name} = {text} ({source})")?;
                } else {
                    writeln!(output, "{name} = {value} ({source})")?;
                }
            } else {
                writeln!(output, "{name} = {field}")?;
            }
        }
        Ok(())
    }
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
}

impl Setup {
    pub(crate) fn run(self) -> Result<(), Box<dyn Error>> {
        write_text(&self.plan()?)?;
        if self.dry_run {
            return Ok(());
        }
        if !self.yes {
            confirm()?;
        }

        let location = self.local.store.locate(&self.local.path)?;
        let doctor = health::doctor(
            &location,
            crate::describe_model(self.local.model_dir.clone()),
        );
        write_text(&doctor.text())?;
        if doctor
            .checks
            .iter()
            .any(|check| !check.passed && matches!(check.check, "git" | "embedding"))
        {
            return Err(
                io::Error::other("setup requires Git and an inference-enabled build").into(),
            );
        }
        #[cfg(feature = "inference")]
        self.apply(&location, &doctor)?;
        Ok(())
    }

    fn plan(&self) -> io::Result<String> {
        let root = path::absolute(&self.local.path)?;
        let database = if self.local.store.postgres {
            "PostgreSQL using CIDX_DATABASE_URL".to_owned()
        } else {
            let db = match &self.local.store.db {
                Some(db) => path::absolute(db)?,
                None => root.join(location::DEFAULT_SQLITE_NAME),
            };
            format!("SQLite at {}", db.display())
        };
        let mut plan = format!("Set up {}\n  doctor\n  init ({database})\n", root.display());
        match &self.local.model_dir {
            Some(model) => {
                plan.push_str(&format!(
                    "  index (model directory {})\n",
                    path::absolute(model)?.display()
                ));
            }
            None => plan.push_str("  model fetch (if no local model is found)\n  index\n"),
        }
        if self.install_hook {
            plan.push_str("  install-hook\n");
        }
        Ok(plan)
    }

    #[cfg(feature = "inference")]
    fn apply(
        &self,
        location: &location::Location,
        doctor: &health::DoctorReport,
    ) -> Result<(), Box<dyn Error>> {
        let model_dir = self.local.model_dir.as_deref();
        let found_model = doctor
            .checks
            .iter()
            .any(|check| check.check == "model" && check.passed);
        if !found_model && (model_dir.is_some() || models::CachedModel::find().is_some()) {
            return Err(io::Error::other("setup could not use the selected model").into());
        }
        location.root.ensure_current()?;
        crate::initialize(location.target())?;
        if !found_model {
            crate::run_model(crate::ModelCommand::Fetch {
                name: models::DEFAULT_NAME.to_owned(),
                version: models::DEFAULT_VERSION.to_owned(),
                base_url: None,
                max_bytes: None,
            })?;
        }
        crate::index_at(
            location,
            model_dir,
            gemlet::FullTokenizer::MAX_TOKENS,
            false,
        )?;
        if self.install_hook {
            crate::install_hook(location, &self.local.store, model_dir, false)?;
        }
        Ok(())
    }
}

fn confirm() -> io::Result<()> {
    let stdin = io::stdin();
    if !stdin.is_terminal() {
        return Err(io::Error::other(
            "setup requires a terminal for confirmation. Pass --yes to continue",
        ));
    }
    {
        let mut stderr = io::stderr().lock();
        write!(stderr, "Continue with setup? [y/N] ")?;
        stderr.flush()?;
    }
    let mut answer = String::new();
    stdin.read_line(&mut answer)?;
    match answer.trim().to_ascii_lowercase().as_str() {
        "y" | "yes" => Ok(()),
        _ => Err(io::Error::other("setup cancelled")),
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

        let cli = crate::Cli::parse_from([
            "cidx",
            "mcp-config",
            ".",
            "--postgres",
            "--model-dir",
            "model",
        ]);
        let Some(crate::Command::McpConfig(config)) = cli.command else {
            panic!("expected mcp-config");
        };
        let args = config.local.launch_args().unwrap();
        crate::Cli::command()
            .try_get_matches_from(std::iter::once("cidx").chain(args.iter().map(String::as_str)))
            .unwrap();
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
}
