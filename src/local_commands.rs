use std::env;
use std::error::Error;
use std::io;
use std::path::{self, Path, PathBuf};

use clap::Args;
use serde_json::json;

use crate::{StoreArgs, write_report};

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
