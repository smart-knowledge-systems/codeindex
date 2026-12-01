use std::fs;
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

#[cfg(feature = "inference")]
#[test]
fn mcp_config_uses_absolute_paths_and_inherits_postgres_credentials() {
    let scratch = TempDir::new().unwrap();
    let root = scratch.path().canonicalize().unwrap();
    let output = cidx(&root, &["mcp-config"])
        .env_remove("CIDX_DATA_DIR")
        .output()
        .unwrap();
    let server = &json(&output)["mcpServers"]["codeindex"];
    let executable = Path::new(server["command"].as_str().unwrap());
    assert!(executable.is_absolute());
    assert_eq!(
        executable.canonicalize().unwrap(),
        Path::new(env!("CARGO_BIN_EXE_cidx"))
            .canonicalize()
            .unwrap()
    );
    assert_eq!(server["args"], serde_json::json!(["mcp", "--path", root]));

    assert!(server.get("env").is_none());
    let missing = cidx(&root, &["mcp-config", "repo"]).output().unwrap();
    assert!(!missing.status.success());
    fs::create_dir(root.join("repo")).unwrap();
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
            "--path",
            root.join("repo"),
            "--db",
            root.join("my index.db"),
            "--model-dir",
            root.join("model")
        ])
    );
    assert_eq!(
        server["env"],
        serde_json::json!({"CIDX_DATA_DIR": root.join("data")})
    );

    let output = cidx(&root, &["mcp-config", "--postgres"])
        .env_remove("CIDX_DATA_DIR")
        .env("CIDX_DATABASE_URL", "postgres://dbuser:secret@invalid/db")
        .output()
        .unwrap();
    assert!(!stdout(&output).contains("secret"));
    let server = &json(&output)["mcpServers"]["codeindex"];
    assert_eq!(
        server["args"],
        serde_json::json!(["mcp", "--path", root, "--postgres"])
    );
    assert!(server.get("env").is_none());
    let note = String::from_utf8_lossy(&output.stderr);
    assert!(note.contains("CIDX_DATABASE_URL"));
    assert!(!note.contains("secret"));
}

#[cfg(not(feature = "inference"))]
#[test]
fn mcp_config_requires_inference() {
    let scratch = TempDir::new().unwrap();
    let output = cidx(scratch.path(), &["mcp-config"]).output().unwrap();
    assert!(!output.status.success());
    assert!(output.stdout.is_empty());
}

#[test]
fn config_reports_sources_and_reads_schema_without_creating_an_index() {
    let scratch = TempDir::new().unwrap();
    let root = scratch.path().canonicalize().unwrap();
    let default_db = root.join(".cidx-rust.db");
    let output = cidx(&root, &["config", "--json"]).output().unwrap();
    let report = json(&output);
    assert_eq!(report["database_backend"]["value"], "sqlite");
    assert_eq!(report["database_path"]["source"], "default");
    assert_eq!(
        report["database_path"]["value"],
        default_db.to_str().unwrap()
    );
    assert_eq!(report["schema_version"], Value::Null);
    assert!(!default_db.exists());
    assert!(!root.join("data").exists());

    let output = cidx(&root, &["init", "--db", "other.db"]).output().unwrap();
    let schema = json(&output)["schema_version"].clone();
    assert!(schema.is_number());
    let db = root.join("other.db");
    let before = fs::read(&db).unwrap();
    let output = cidx(
        &root,
        &[
            "config",
            "--json",
            "--db",
            "other.db",
            "--model-dir",
            "model",
        ],
    )
    .env("CIDX_MODEL_BASE_URL", "https://models.example.invalid")
    .output()
    .unwrap();
    let report = json(&output);
    assert_eq!(report["schema_version"], schema);
    assert_eq!(report["database_backend"]["source"], "--db");
    assert_eq!(
        report["default_sqlite_path"]["value"],
        default_db.to_str().unwrap()
    );
    assert_eq!(report["database_path"]["source"], "--db");
    assert_eq!(report["database_path"]["value"], db.to_str().unwrap());
    assert_eq!(report["model_dir"]["source"], "--model-dir");
    assert_eq!(
        report["model_dir"]["value"],
        root.join("model").to_str().unwrap()
    );
    assert_eq!(report["model_id"]["value"], "embeddinggemma-2/1");
    assert_eq!(report["model_base_url"]["source"], "CIDX_MODEL_BASE_URL");
    assert_eq!(
        report["model_base_url"]["value"],
        "https://models.example.invalid"
    );
    assert_eq!(fs::read(&db).unwrap(), before);
}

#[test]
fn config_keeps_credentials_out_of_json_and_text() {
    let scratch = TempDir::new().unwrap();
    for url in [
        "postgres://fixture-user:fixture-password@example.invalid/db",
        "host=example.invalid dbname=db password=fixture-password",
        "postgres://example.invalid/db?password=fixture-password",
        "postgres://fixture-user:fixture%2Dpassword@example.invalid/db",
    ] {
        for flags in [
            &["config", "--postgres", "--json"][..],
            &["config", "--postgres"],
        ] {
            let output = cidx(scratch.path(), flags)
                .env("CIDX_DATABASE_URL", url)
                .env(
                    "CIDX_MODEL_BASE_URL",
                    "https://fixture-user:fixture-password@example.invalid",
                )
                .output()
                .unwrap();
            let shown = stdout(&output);
            assert!(shown.contains("CIDX_DATABASE_URL"));
            assert!(!shown.contains("fixture-user"));
            assert!(!shown.contains("fixture-password"));
            assert!(!shown.contains("fixture%2Dpassword"));
            assert!(output.stderr.is_empty());
            if flags.contains(&"--json") {
                let report = json(&output);
                assert_eq!(report["database_url_present"]["value"], true);
                assert_eq!(report["database_backend"]["value"], "postgres");
                assert_eq!(report["database_backend"]["source"], "--postgres");
            } else {
                assert!(shown.contains("database_backend = postgres (--postgres)"));
            }
        }
    }
}

#[test]
fn llm_prints_the_embedded_agent_guide() {
    let scratch = TempDir::new().unwrap();
    let output = cidx(scratch.path(), &["--llm"]).output().unwrap();
    assert_eq!(stdout(&output), include_str!("../llm.txt"));
}

#[test]
fn setup_previews_and_requires_noninteractive_approval() {
    let scratch = TempDir::new().unwrap();
    let root = scratch.path();
    let output = cidx(root, &["setup", "future", "--dry-run", "--install-hook"])
        .output()
        .unwrap();
    let plan = stdout(&output);
    let directory = root.canonicalize().unwrap().join("future");
    assert!(plan.contains(&format!(
        "Set up {}\n  doctor\n  init (SQLite at {})\n  model fetch (if no local model is found)\n  index\n  install-hook\n",
        directory.display(),
        directory.join(".cidx-rust.db").display()
    )));

    let output = cidx(root, &["setup", "future", "--install-hook"])
        .output()
        .unwrap();
    assert!(!output.status.success());
    assert_eq!(std::str::from_utf8(&output.stdout).unwrap(), plan);
    assert!(String::from_utf8_lossy(&output.stderr).contains("Pass --yes"));
    assert_eq!(fs::read_dir(root).unwrap().count(), 0);
}

#[cfg(feature = "inference")]
#[test]
fn setup_with_a_tokenizer_reaches_indexing_before_installing_a_hook() {
    let scratch = TempDir::new().unwrap();
    let root = scratch.path();
    let git = Command::new("git")
        .args(["init", "--quiet", "--template="])
        .current_dir(root)
        .output()
        .unwrap();
    assert!(
        git.status.success(),
        "{}",
        String::from_utf8_lossy(&git.stderr)
    );
    let model = root.join("model");
    fs::create_dir(&model).unwrap();
    fs::write(
        model.join("tokenizer.json"),
        include_bytes!("fixtures/word-level-tokenizer.json"),
    )
    .unwrap();

    let output = cidx(
        root,
        &["setup", "--yes", "--model-dir", "model", "--install-hook"],
    )
    .output()
    .unwrap();
    assert!(
        !output.status.success(),
        "the fixture supplies only a tokenizer"
    );
    let shown = String::from_utf8_lossy(&output.stdout);
    assert!(shown.contains("[ok] model"), "{shown}");
    assert!(root.join(".cidx-rust.db").is_file(), "{shown}");
    assert!(!root.join(".git/hooks/post-commit").exists());
    assert!(!root.join("data").exists());
}
