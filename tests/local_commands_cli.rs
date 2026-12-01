use std::path::Path;
use std::process::{Command, Output, Stdio};

use serde_json::Value;
use tempfile::TempDir;

fn cidx(scratch: &Path, args: &[&str]) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_cidx"));
    command
        .current_dir(scratch)
        .env_remove("CIDX_DATABASE_URL")
        .env_remove("CIDX_MODEL_BASE_URL")
        .env("CIDX_DATA_DIR", scratch.join("data"))
        .stdin(Stdio::null())
        .args(args);
    command
}

fn stdout(output: &Output) -> &str {
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    std::str::from_utf8(&output.stdout).unwrap()
}

fn json(output: &Output) -> Value {
    serde_json::from_str(stdout(output)).unwrap()
}

#[cfg(feature = "inference")]
#[test]
fn serve_is_an_alias_for_mcp() {
    let scratch = TempDir::new().unwrap();
    let mcp = cidx(scratch.path(), &["mcp", "--help"]).output().unwrap();
    let serve = cidx(scratch.path(), &["serve", "--help"]).output().unwrap();
    assert_eq!(stdout(&mcp), stdout(&serve));
}

#[test]
fn mcp_config_uses_absolute_paths_and_placeholders() {
    let scratch = TempDir::new().unwrap();
    let root = scratch.path().canonicalize().unwrap();
    let output = cidx(&root, &["mcp-config"]).output().unwrap();
    let server = &json(&output)["mcpServers"]["codeindex"];
    let executable = Path::new(server["command"].as_str().unwrap());
    assert!(executable.is_absolute());
    assert_eq!(
        executable.canonicalize().unwrap(),
        Path::new(env!("CARGO_BIN_EXE_cidx"))
            .canonicalize()
            .unwrap()
    );
    assert_eq!(server["args"], serde_json::json!(["mcp", root]));

    let output = cidx(
        &root,
        &[
            "mcp-config",
            "repo",
            "--db",
            "my index.db",
            "--model-dir",
            "model",
            "--name",
            "project",
        ],
    )
    .output()
    .unwrap();
    let server = &json(&output)["mcpServers"]["project"];
    assert_eq!(
        server["args"],
        serde_json::json!([
            "mcp",
            root.join("repo"),
            "--db",
            root.join("my index.db"),
            "--model-dir",
            root.join("model")
        ])
    );
    assert!(server.get("env").is_none());

    let output = cidx(&root, &["mcp-config", "--postgres"])
        .env("CIDX_DATABASE_URL", "postgres://dbuser:secret@invalid/db")
        .output()
        .unwrap();
    assert!(!stdout(&output).contains("secret"));
    let server = &json(&output)["mcpServers"]["codeindex"];
    assert_eq!(
        server["args"],
        serde_json::json!(["mcp", root, "--postgres"])
    );
    assert_eq!(server["env"]["CIDX_DATABASE_URL"], "<set this>");
}
