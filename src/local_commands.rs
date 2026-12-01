use std::env;
use std::error::Error;
use std::io::{self, Write};
use std::path::{self, Path, PathBuf};

use clap::Args;
use serde::Serialize;
use serde_json::json;

use crate::{StoreArgs, location, models, storage, walker, write_report};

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

impl LocalArgs {
    fn launch_args(&self) -> io::Result<Vec<String>> {
        let mut args = vec!["mcp".to_owned(), absolute_arg(&self.path)?];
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

fn absolute_arg(path: &Path) -> io::Result<String> {
    path::absolute(path)?
        .into_os_string()
        .into_string()
        .map_err(|_| io::Error::other("MCP configuration paths must be valid UTF-8"))
}

#[derive(Args)]
pub(crate) struct McpConfig {
    #[command(flatten)]
    local: LocalArgs,
    /// Name of the server in the agent's MCP settings.
    #[arg(long, default_value = "codeindex")]
    name: String,
}

impl McpConfig {
    pub(crate) fn run(self) -> Result<(), Box<dyn Error>> {
        let mut server = json!({
            "command": absolute_arg(&env::current_exe()?)?,
            "args": self.local.launch_args()?,
        });
        if self.local.store.postgres {
            server["env"] = json!({"CIDX_DATABASE_URL": "<set this>"});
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
                        "default"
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
                writeln!(output, "{name} = {} ({source})", field["value"])?;
            } else {
                writeln!(output, "{name} = {field}")?;
            }
        }
        Ok(())
    }
}
