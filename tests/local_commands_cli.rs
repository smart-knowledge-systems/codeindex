mod common;

use common::HermeticEnv;

use std::path::Path;
use std::process::{Command, Output, Stdio};
use std::{env, fs};

use serde_json::Value;
use tempfile::TempDir;

/// Runs cidx with model discovery confined to empty directories under `scratch`, so a model in
/// the developer's caches cannot change the result.
fn cidx(scratch: &Path, args: &[&str]) -> Command {
    let mut command = isolated_command(env!("CARGO_BIN_EXE_cidx"), scratch);
    let discovery = scratch.join(".discovery");
    command
        .env_remove("CIDX_DATABASE_URL")
        .env_remove("CIDX_MODEL_BASE_URL")
        .env("CIDX_DATA_DIR", scratch.join("data"))
        .env("HOME", discovery.join("home"))
        .env("OLLAMA_MODELS", discovery.join("ollama"))
        .env("HF_HOME", discovery.join("hf-home"))
        .env("HF_HUB_CACHE", discovery.join("hf-hub"))
        .env("HUGGINGFACE_HUB_CACHE", discovery.join("hf-hub"))
        .env("XDG_CACHE_HOME", discovery.join("cache"))
        .stdin(Stdio::null())
        .args(args);
    command
}

fn isolated_command(program: &str, scratch: &Path) -> Command {
    let mut command = Command::new(program);
    command.hermetic();
    for (key, _) in env::vars_os() {
        if key.as_encoded_bytes().starts_with(b"GIT_") {
            command.env_remove(key);
        }
    }
    command
        .current_dir(scratch)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1");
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
    let unnamed = cidx(&root, &["mcp-config", "--name", ""]).output().unwrap();
    assert!(!unnamed.status.success());
    assert!(unnamed.stdout.is_empty());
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
fn model_dir_refuses_model_flags_and_variables_that_select_another_model() {
    let scratch = TempDir::new().unwrap();
    let root = scratch.path().canonicalize().unwrap();
    fs::create_dir(root.join("model")).unwrap();
    let run = |args: &[&str], env: &[(&str, &str)]| {
        let mut command = cidx(&root, args);
        command.stdin(Stdio::null());
        for name in ["CIDX_MODEL_LEVEL", "CIDX_INDEX_MODEL", "CIDX_QUERY_MODEL"] {
            command.env_remove(name);
        }
        command.envs(env.iter().copied()).output().unwrap()
    };
    git(&root, &["init", "--quiet", "--template="]);
    let corpus = root.join("corpus");
    fs::create_dir(&corpus).unwrap();
    git(&corpus, &["init", "--quiet", "--template="]);
    git(
        &corpus,
        &[
            "-c",
            "user.name=fixture",
            "-c",
            "user.email=fixture@example.invalid",
            "commit",
            "--quiet",
            "--allow-empty",
            "-m",
            "initial",
        ],
    );
    let head = isolated_command("git", &corpus)
        .args(["rev-parse", "HEAD"])
        .output()
        .unwrap();
    fs::write(
        root.join("dataset.json"),
        serde_json::json!({
            "corpus": {"repo": "fixture", "revision": stdout(&head).trim()},
            "queries": [{"id": "q", "query": "parse", "kind": "nl", "expected_files": ["a.rs"], "rationale": "fixture"}]
        })
        .to_string(),
    )
    .unwrap();
    let mut commands = vec![
        &["config", "--json"][..],
        &["index", "."],
        &["check", "."],
        &["doctor", "."],
        &["install-hook", "."],
    ];
    if cfg!(feature = "inference") {
        commands.extend([
            &["update", "."][..],
            &["setup", ".", "--dry-run"],
            &["eval", "--dataset", "dataset.json", "--path", "corpus"],
            &["search", "q"],
            &["batch-search", "q"],
            &["search-changed", "q", "--changed-since", "7d"],
            &["mcp"],
            &["mcp-config", "."],
        ]);
    }
    for command in commands {
        for flag in [
            &["--model-level", "light"][..],
            &["--index-model", "other/1"],
            &["--query-model", "other/1"],
        ] {
            let args: Vec<&str> = command
                .iter()
                .chain(flag)
                .chain(&["--model-dir", "model"])
                .copied()
                .collect();
            let output = run(&args, &[]);
            assert!(!output.status.success(), "{args:?}");
            let stderr = String::from_utf8_lossy(&output.stderr);
            assert!(stderr.contains("cannot be used with"), "{args:?}: {stderr}");
        }
        for (name, value) in [
            ("CIDX_MODEL_LEVEL", "hybrid"),
            ("CIDX_INDEX_MODEL", "other/1"),
            ("CIDX_QUERY_MODEL", "other/1"),
        ] {
            let args: Vec<&str> = command
                .iter()
                .chain(&["--model-dir", "model"])
                .copied()
                .collect();
            let output = run(&args, &[(name, value)]);
            assert!(!output.status.success(), "{args:?} {name}");
            let stderr = String::from_utf8_lossy(&output.stderr);
            assert!(
                stderr.contains(&format!("--model-dir loads the full model from a directory, so it cannot be combined with {name}")),
                "{args:?} {name}: {stderr}"
            );
        }
    }
    let report = json(&run(
        &["config", "--json", "--model-dir", "model"],
        &[("CIDX_MODEL_LEVEL", "full")],
    ));
    assert_eq!(report["index_model"]["source"], "--model-dir");
    assert_eq!(report["index_model"]["installed"], true);
    assert_eq!(
        report["query_model"]["path"],
        root.join("model").to_str().unwrap()
    );
}

#[test]
fn options_that_load_no_model_refuse_the_model_flags() {
    let scratch = TempDir::new().unwrap();
    let root = scratch.path();
    for args in [
        &["index", ".", "--dry-run", "--model-level", "light"][..],
        &["check", ".", "--skip-model", "--index-model", "other/1"],
        &[
            "eval",
            "--results",
            "ranked.json",
            "--query-model",
            "other/1",
        ],
    ] {
        let output = cidx(root, args).output().unwrap();
        assert!(!output.status.success(), "{args:?}");
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(stderr.contains("cannot be used with"), "{args:?}: {stderr}");
    }
    let output = cidx(root, &["index", ".", "--dry-run"])
        .env_remove("CIDX_MODEL_LEVEL")
        .env_remove("CIDX_QUERY_MODEL")
        .env("CIDX_INDEX_MODEL", "other/1")
        .output()
        .unwrap();
    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains(
            "cannot preview index model other/1 from CIDX_INDEX_MODEL. Run it with CIDX_INDEX_MODEL unset"
        ),
        "{stderr}"
    );
    let skipped = cidx(root, &["check", ".", "--skip-model", "--json"])
        .env("CIDX_INDEX_MODEL", "not a model")
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&skipped.stderr);
    assert!(!stderr.contains("CIDX_INDEX_MODEL"), "{stderr}");
    let report: Value = serde_json::from_slice(&skipped.stdout).unwrap();
    let model = report["results"]
        .as_array()
        .unwrap()
        .iter()
        .find(|result| result["policy"] == "model")
        .cloned()
        .unwrap();
    assert_eq!(model["outcome"], "skip", "{model}");
}

#[test]
fn a_hermetic_command_ignores_hostile_configuration_variables() {
    const HOSTILE: [(&str, &str); 6] = [
        ("CIDX_MODEL_LEVEL", "light"),
        ("CIDX_DATA_DIR", "/nonexistent/cidx-hostile-data"),
        ("CIDX_INDEX_MODEL", "bogus/9"),
        ("QQI_MODEL_DIR", "/nonexistent/qqi-hostile-model"),
        ("GEMMA_DEVICE", "bogus"),
        ("GEMLET_WORKERS", "0"),
    ];
    let scratch = TempDir::new().unwrap();
    let root = scratch.path().canonicalize().unwrap();
    let config = || cidx(&root, &["config", "--json"]);

    let clean = config().hermetic().output().unwrap();
    let mut hostile = config();
    hostile.envs(HOSTILE).hermetic();
    for (name, _) in HOSTILE {
        assert!(
            hostile
                .get_envs()
                .any(|(set, value)| set == name && value.is_none()),
            "{name} reaches the command"
        );
    }
    let hostile = hostile.output().unwrap();
    assert_eq!(json(&hostile), json(&clean));

    let leaked = config().envs(HOSTILE).output().unwrap();
    assert_ne!(
        leaked.stdout, clean.stdout,
        "the hostile variables must matter"
    );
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
    .env("CIDX_EMBED_THREADS", "3")
    .output()
    .unwrap();
    let report = json(&output);
    assert_eq!(report["schema_version"], schema);
    assert_eq!(
        report["embed_threads"],
        serde_json::json!({
            "value": 3,
            "source": "CIDX_EMBED_THREADS",
            "applies_to": "cpu",
            "post_commit": 3,
        })
    );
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
    assert_eq!(
        report["model_level"],
        serde_json::json!({"value": "full", "source": "--model-dir"})
    );
    assert_eq!(
        report["model_id"],
        serde_json::json!({"value": "embeddinggemma-2/1", "source": "--model-dir"})
    );
    for model in ["index_model", "query_model"] {
        assert_eq!(report[model]["value"], "embeddinggemma-2/1");
        assert_eq!(report[model]["source"], "--model-dir");
        assert_eq!(report[model]["installed"], false);
        assert_eq!(report[model]["path"], root.join("model").to_str().unwrap());
    }
    assert_eq!(report["model_base_url"]["source"], "CIDX_MODEL_BASE_URL");
    assert_eq!(
        report["model_base_url"]["value"],
        "https://models.example.invalid"
    );
    assert_eq!(fs::read(&db).unwrap(), before);

    let output = cidx(&root, &["config", "--json"])
        .env_remove("CIDX_EMBED_THREADS")
        .output()
        .unwrap();
    let threads = &json(&output)["embed_threads"];
    let every = threads["value"].as_u64().unwrap();
    assert_eq!(threads["source"], "default");
    assert_eq!(threads["post_commit"], (every / 2).max(1));
    let output = cidx(&root, &["config", "--json"])
        .env("CIDX_EMBED_THREADS", "0")
        .output()
        .unwrap();
    assert_eq!(
        json(&output)["embed_threads"],
        serde_json::json!({
            "value": null,
            "source": "CIDX_EMBED_THREADS",
            "applies_to": "cpu",
            "error": "CIDX_EMBED_THREADS: expected a whole number of threads from 1, got \"0\"",
        })
    );

    let device = |value: Option<&str>| {
        let mut command = cidx(&root, &["config", "--json"]);
        match value {
            Some(value) => command.env("CIDX_QQI_DEVICE", value),
            None => command.env_remove("CIDX_QQI_DEVICE"),
        };
        json(&command.output().unwrap())["qqi_device"].clone()
    };
    let no_runtime = "this cidx has no light model runtime; build it with --features inference";
    let unset = device(None);
    assert_eq!(unset["value"], "auto");
    assert_eq!(unset["source"], "default");
    if cfg!(feature = "inference") {
        assert_eq!(unset["one_shot"], "cpu");
        let sustained = if cfg!(feature = "mlx") {
            unset["sustained"].as_str().unwrap()
        } else {
            "cpu"
        };
        assert!(["cpu", "mlx"].contains(&sustained), "{unset}");
        assert_eq!(unset["sustained"], sustained);
        let fallback = (sustained == "mlx").then_some("cpu");
        assert_eq!(unset["fallback"].as_str(), fallback, "{unset}");
    } else {
        assert_eq!(unset["error"], no_runtime);
    }
    let cpu = if cfg!(feature = "inference") {
        serde_json::json!({
            "value": "cpu",
            "source": "CIDX_QQI_DEVICE",
            "one_shot": "cpu",
            "sustained": "cpu",
        })
    } else {
        serde_json::json!({"value": "cpu", "source": "CIDX_QQI_DEVICE", "error": no_runtime})
    };
    assert_eq!(device(Some("cpu")), cpu);
    if cfg!(not(feature = "mlx")) {
        let error = if cfg!(feature = "inference") {
            "CIDX_QQI_DEVICE=mlx needs a cidx built with --features mlx"
        } else {
            no_runtime
        };
        assert_eq!(
            device(Some("mlx")),
            serde_json::json!({"value": "mlx", "source": "CIDX_QQI_DEVICE", "error": error})
        );
    }
    assert_eq!(
        device(Some("gpu")),
        serde_json::json!({
            "value": null,
            "source": "CIDX_QQI_DEVICE",
            "error": "CIDX_QQI_DEVICE: expected auto, cpu or mlx, got \"gpu\"",
        })
    );

    fs::write(root.join("notes.db"), "not a database").unwrap();
    let output = cidx(&root, &["config", "--json", "--db", "notes.db"])
        .output()
        .unwrap();
    let error = json(&output)["schema_error"].as_str().unwrap().to_owned();
    assert!(
        error.starts_with("could not read the index schema: "),
        "{error}"
    );
    assert!(error.len() > "could not read the index schema: ".len());

    let output = cidx(&root, &["config", "--json", "--postgres"])
        .output()
        .unwrap();
    let report = json(&output);
    assert_eq!(report["database_url_present"]["value"], false);
    assert_eq!(report["schema_error"], "CIDX_DATABASE_URL is not set");
}

#[cfg(unix)]
#[test]
fn config_names_a_path_that_is_not_utf8() {
    use std::os::unix::ffi::OsStrExt;

    let scratch = TempDir::new().unwrap();
    let output = cidx(scratch.path(), &["config", "--json", "--model-dir"])
        .arg(std::ffi::OsStr::from_bytes(b"model-\xff"))
        .output()
        .unwrap();
    assert!(!output.status.success());
    assert!(output.stdout.is_empty());
    let error = String::from_utf8_lossy(&output.stderr);
    assert!(error.contains("config cannot report model_dir"), "{error}");
    assert!(error.contains("not valid UTF-8"), "{error}");
}

#[test]
fn config_text_reports_each_model_with_its_details() {
    let scratch = TempDir::new().unwrap();
    let root = scratch.path();
    let unusable = root.join("data-file");
    fs::write(&unusable, b"").unwrap();
    let output = cidx(root, &["config", "--model-level", "hybrid"])
        .env_remove("CIDX_INDEX_MODEL")
        .env_remove("CIDX_QUERY_MODEL")
        .env("CIDX_DATA_DIR", &unusable)
        .output()
        .unwrap();
    let text = stdout(&output);
    for line in [
        "model_level = hybrid (--model-level)\n",
        "index_model = embeddinggemma-2/1 (--model-level)\n",
        "query_model = embeddinggemma-2-qqi/v64k-e8-l6-1 (--model-level)\n",
        "query_model.installed = false\n",
    ] {
        assert!(text.contains(line), "{line:?} in {text}");
    }
    assert!(text.contains("\nquery_model.error = "), "{text}");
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

#[cfg(not(feature = "inference"))]
#[test]
fn setup_checks_the_embedding_build_before_prompting() {
    let scratch = TempDir::new().unwrap();
    let output = cidx(scratch.path(), &["setup", "--dry-run"])
        .output()
        .unwrap();
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("--features mlx or inference"));
    assert!(output.stdout.is_empty());
}

fn git(root: &Path, args: &[&str]) {
    let output = isolated_command("git", root).args(args).output().unwrap();
    stdout(&output);
}

#[cfg(feature = "inference")]
fn init_repository(root: &Path) {
    git(root, &["init", "--quiet", "--template="]);
    fs::create_dir(root.join(".git/hooks")).unwrap();
}

#[cfg(feature = "inference")]
fn setup(root: &Path, flags: &[&str]) -> Command {
    let mut command = cidx(root, &["setup"]);
    command.args(flags);
    command
}

#[cfg(feature = "inference")]
fn no_setup_writes(root: &Path) {
    for path in [".cidx-rust.db", "data", ".git/hooks/post-commit"] {
        assert!(!root.join(path).exists(), "unexpected {path}");
    }
}

#[cfg(feature = "inference")]
#[test]
fn setup_previews_and_requires_noninteractive_approval() {
    let scratch = TempDir::new().unwrap();
    let root = scratch.path();

    let output = setup(root, &["--dry-run"]).output().unwrap();
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("Git repository"));
    assert!(output.stdout.is_empty());

    init_repository(root);
    let output = setup(root, &["--dry-run", "--install-hook"])
        .output()
        .unwrap();
    let plan = stdout(&output);
    assert!(plan.contains("model fetch embeddinggemma-2/1"));
    assert!(plan.contains("init (SQLite at "));
    assert!(plan.contains("index (chunk budget decided after the fetch)"));
    assert!(plan.contains("install-hook"));
    no_setup_writes(root);

    let unusable = root.join("data-file");
    fs::write(&unusable, b"").unwrap();
    let output = setup(root, &["--dry-run"])
        .env("CIDX_DATA_DIR", &unusable)
        .output()
        .unwrap();
    assert!(stdout(&output).contains("model fetch embeddinggemma-2/1"));
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("warning: skipping the cidx model cache"),
        "{output:?}"
    );

    let output = setup(root, &["--install-hook"]).output().unwrap();
    assert!(!output.status.success());
    assert_eq!(std::str::from_utf8(&output.stdout).unwrap(), plan);
    assert!(String::from_utf8_lossy(&output.stderr).contains("Pass --yes"));
    no_setup_writes(root);
}

#[cfg(feature = "inference")]
#[test]
fn setup_preflights_hook_conflicts_without_writing() {
    let scratch = TempDir::new().unwrap();
    let root = scratch.path();
    init_repository(root);

    let hook = root.join(".git/hooks/post-commit");
    let foreign = b"#!/bin/sh\nexit 0\n";
    fs::write(&hook, foreign).unwrap();
    for flag in ["--dry-run", "--yes"] {
        let output = setup(root, &["--install-hook", flag]).output().unwrap();
        assert!(!output.status.success());
        assert!(String::from_utf8_lossy(&output.stderr).contains("was not installed by cidx"));
        assert!(output.stdout.is_empty());
        assert_eq!(fs::read(&hook).unwrap(), foreign);
        assert!(!root.join(".cidx-rust.db").exists());
        assert!(!root.join("data").exists());
    }

    fs::remove_file(hook).unwrap();
    git(
        root,
        &["config", "--local", "core.hooksPath", "custom-hooks"],
    );
    let output = setup(root, &["--dry-run", "--install-hook"])
        .output()
        .unwrap();
    assert!(!output.status.success());
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("core.hooksPath is set to custom-hooks")
    );
    assert!(output.stdout.is_empty());
    no_setup_writes(root);
}

#[cfg(feature = "inference")]
#[test]
fn setup_preserves_the_snapshot_token_budget() {
    let scratch = TempDir::new().unwrap();
    let root = scratch.path().canonicalize().unwrap();
    init_repository(&root);
    let output = setup(&root, &["--dry-run", "--max-tokens", "512"])
        .output()
        .unwrap();
    assert!(stdout(&output).contains("index (512 tokens per chunk)"));
    no_setup_writes(&root);

    let output = cidx(&root, &["init"]).output().unwrap();
    stdout(&output);
    let connection = rusqlite::Connection::open(root.join(".cidx-rust.db")).unwrap();
    connection
        .execute(
            "INSERT INTO repositories (root, backend, fingerprint, dimensions, lexical,
             rules_sha256, max_tokens)
         VALUES (?1, 'fixture', 'one', 2, 1, 'rules', 512)",
            [root.to_str().unwrap()],
        )
        .unwrap();
    drop(connection);

    let output = setup(&root, &["--dry-run"]).output().unwrap();
    let plan = stdout(&output);
    assert!(plan.contains("update if the fetched model wrote the snapshot, otherwise stop"));
    assert!(plan.contains("Pass --replace-model"));
    assert!(plan.contains("512 tokens per chunk"));
    let output = setup(&root, &["--dry-run", "--replace-model"])
        .output()
        .unwrap();
    assert!(
        stdout(&output).contains(
            "otherwise rebuild it with that model (chunk budget decided after the fetch)"
        )
    );
    let output = setup(&root, &["--dry-run", "--max-tokens", "1024"])
        .output()
        .unwrap();
    assert!(!output.status.success());
    assert!(
        String::from_utf8_lossy(&output.stderr)
            .contains("--max-tokens 1024 differs from the 512 the index was built with")
    );
    assert!(output.stdout.is_empty());
    assert!(!root.join("data").exists());
}

#[cfg(feature = "inference")]
#[test]
fn setup_prepares_the_model_before_initializing_the_database() {
    let scratch = TempDir::new().unwrap();
    let root = scratch.path();
    init_repository(root);

    let model = root.join("model");
    fs::create_dir(&model).unwrap();
    fs::write(
        model.join("tokenizer.json"),
        include_bytes!("fixtures/word-level-tokenizer.json"),
    )
    .unwrap();
    let output = setup(root, &["--yes", "--model-dir", "model", "--install-hook"])
        .output()
        .unwrap();
    assert!(
        !output.status.success(),
        "the fixture supplies only a tokenizer"
    );
    assert!(String::from_utf8_lossy(&output.stderr).contains("could not use the selected model"));
    no_setup_writes(root);

    let output = setup(root, &["--yes"])
        .env("CIDX_MODEL_BASE_URL", "invalid-url")
        .output()
        .unwrap();
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stdout).contains("model fetch"));
    assert!(!root.join(".cidx-rust.db").exists());

    let cached = root.join("data/models/embeddinggemma-2/1");
    fs::create_dir_all(cached).unwrap();
    let output = setup(root, &["--dry-run"]).output().unwrap();
    assert!(!output.status.success());
    let error = String::from_utf8_lossy(&output.stderr);
    assert!(error.contains("cached model embeddinggemma-2/1"));
    assert!(error.contains("cidx model fetch"));
    assert!(!root.join(".cidx-rust.db").exists());
}
