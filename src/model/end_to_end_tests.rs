//! Commands run end to end with fixture model packages in a scratch cache, so each test reaches
//! the real settings, cache lookup, manifest metadata and storage checks.

use std::{
    io::{BufRead, BufReader, Write},
    path::{Path, PathBuf},
    process::{Command, Output, Stdio},
    sync::mpsc,
    thread,
    time::Duration,
};

use clap::Parser;
use serde_json::{Value, json};

use crate::{
    Cli, hint,
    location::Location,
    model_settings::ModelRef,
    models::{CompatibleModel, ModelBackend, ModelMetadata, install_fixture},
    run, storage,
    test_env::HermeticEnv,
};

const CHILD_ARGS: &str = "CIDX_TEST_MODEL_END_TO_END_CHILD_ARGS";
const FULL: &str = "test-full/1";
const OTHER: &str = "test-other/1";
const LIGHT: &str = "test-light/1";

/// Runs one cidx command in this test binary when the parent passes its arguments.
#[test]
fn model_end_to_end_child() {
    let Some(args) = std::env::var_os(CHILD_ARGS) else {
        return;
    };
    let args: Vec<String> = serde_json::from_str(args.to_str().unwrap()).unwrap();
    // Exit after the command so the test harness cannot append text to its output.
    match run(
        Cli::parse_from(std::iter::once("cidx").chain(args.iter().map(String::as_str)))
            .command
            .unwrap(),
    ) {
        Ok(()) => std::process::exit(0),
        Err(error) => {
            eprintln!("cidx: {error}{}", hint(error.as_ref()));
            std::process::exit(1);
        }
    }
}

/// A committed scratch repository, a scratch index and a cache holding three fixture packages:
/// two unrelated full models and a light model that declares it can query the first.
struct Fixture {
    _scratch: tempfile::TempDir,
    repository: PathBuf,
    db: PathBuf,
    data: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        let scratch = tempfile::tempdir().unwrap();
        let repository = scratch.path().join("repo");
        std::fs::create_dir(&repository).unwrap();
        git(&repository, &["init", "-q", "--template="]);
        std::fs::create_dir(repository.join(".git/hooks")).unwrap();
        std::fs::write(repository.join("a.rs"), "fn alpha() {}\n").unwrap();
        std::fs::write(repository.join("b.md"), "# Beta\n").unwrap();
        git(&repository, &["add", "."]);
        git(&repository, &["commit", "-qm", "initial"]);
        let repository = repository.canonicalize().unwrap();
        let data = scratch.path().join("data");
        let full: ModelRef = FULL.parse().unwrap();
        install_fixture(&data, &full, ModelMetadata::default());
        install_fixture(&data, &OTHER.parse().unwrap(), ModelMetadata::default());
        install_fixture(
            &data,
            &LIGHT.parse().unwrap(),
            ModelMetadata {
                backend: Some(ModelBackend::Qqi),
                max_tokens: Some(512),
                query_compatible_with: vec![CompatibleModel {
                    model: FULL.to_owned(),
                    fingerprint: super::fixture_fingerprint(&full),
                }],
            },
        );
        Self {
            db: scratch.path().join("index.db"),
            _scratch: scratch,
            repository,
            data,
        }
    }

    fn command(&self, args: &[&str]) -> Command {
        let mut child = Command::new(std::env::current_exe().unwrap());
        child
            .hermetic()
            .args([
                "--exact",
                "model::end_to_end_tests::model_end_to_end_child",
                "--nocapture",
            ])
            .env(CHILD_ARGS, serde_json::to_string(args).unwrap())
            .env("CIDX_DATA_DIR", &self.data);
        child
    }

    /// Runs a command on the scratch repository and index.
    fn cidx(&self, command: &str, args: &[&str]) -> Output {
        self.cidx_command(command, args).output().unwrap()
    }

    fn cidx_command(&self, command: &str, args: &[&str]) -> Command {
        let repository = self.repository.to_str().unwrap();
        let db = self.db.to_str().unwrap();
        let mut full = vec![command];
        if matches!(command, "search" | "mcp") {
            full.extend(args);
            full.extend(["--path", repository]);
        } else {
            full.push(repository);
            full.extend(args);
        }
        full.extend(["--db", db]);
        self.command(&full)
    }

    fn location(&self) -> Location {
        Location::open(&self.repository, Some(&self.db), false).unwrap()
    }

    /// The stored identity, generation and budget, which a refused write must leave as they were.
    fn snapshot(&self) -> Value {
        let location = self.location();
        let snapshot = storage::read_state(location.target(), &location.key)
            .unwrap()
            .and_then(|state| state.snapshot)
            .unwrap();
        json!({
            "fingerprint": snapshot.identity.fingerprint,
            "generation": snapshot.generation,
            "max_tokens": snapshot.coverage.and_then(|coverage| coverage.max_tokens),
            "files": snapshot.files.len(),
        })
    }

    fn fingerprint(&self, model: &str) -> String {
        super::fixture_fingerprint(&model.parse().unwrap())
    }
}

fn git(repository: &Path, args: &[&str]) {
    let output = Command::new("git")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_INDEX_FILE")
        .env_remove("GIT_COMMON_DIR")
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

fn succeeded(output: &Output) -> Value {
    let stdout = std::str::from_utf8(&output.stdout).unwrap();
    assert!(
        output.status.success(),
        "{stdout}{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let start = stdout.find(['{', '[']).unwrap_or(stdout.len());
    serde_json::Deserializer::from_str(&stdout[start..])
        .into_iter::<Value>()
        .next()
        .map_or(Value::Null, Result::unwrap)
}

fn failed(output: &Output) -> String {
    assert!(!output.status.success(), "{output:?}");
    String::from_utf8_lossy(&output.stderr).into_owned()
}

/// Sends tool calls to an MCP server over stdio and returns each result in order.
fn mcp_calls(fixture: &Fixture, flags: &[&str], calls: &[Value]) -> Vec<Value> {
    let repository = fixture.repository.to_str().unwrap();
    let db = fixture.db.to_str().unwrap();
    let args: Vec<&str> = ["mcp", "--path", repository, "--db", db]
        .into_iter()
        .chain(flags.iter().copied())
        .collect();
    let mut child = fixture
        .command(&args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let stdout = child.stdout.take().unwrap();
    let (send, lines) = mpsc::channel();
    let reader = thread::spawn(move || {
        for line in BufReader::new(stdout).lines().map_while(Result::ok) {
            if line.starts_with('{') && send.send(line).is_err() {
                break;
            }
        }
    });
    let mut input = child.stdin.take().unwrap();
    let mut send = |message: Value| writeln!(input, "{message}").unwrap();
    let receive = |id: usize| {
        let line = lines.recv_timeout(Duration::from_secs(30)).unwrap();
        let reply: Value = serde_json::from_str(&line).unwrap();
        assert_eq!(reply["id"], id, "{reply}");
        assert!(reply["error"].is_null(), "{reply}");
        reply["result"].clone()
    };
    send(json!({
        "jsonrpc": "2.0", "id": 0, "method": "initialize",
        "params": {
            "protocolVersion": "2025-11-25", "capabilities": {},
            "clientInfo": {"name": "test", "version": "1"}
        }
    }));
    receive(0);
    send(json!({"jsonrpc": "2.0", "method": "notifications/initialized"}));
    let results = calls
        .iter()
        .enumerate()
        .map(|(position, call)| {
            let id = position + 1;
            send(json!({
                "jsonrpc": "2.0", "id": id, "method": "tools/call", "params": call
            }));
            receive(id)
        })
        .collect();
    drop(input);
    assert!(child.wait().unwrap().success());
    reader.join().unwrap();
    results
}

fn tool_text(result: &Value) -> &str {
    result["content"][0]["text"].as_str().unwrap()
}

#[test]
fn an_invalid_thread_count_fails_the_post_commit_update_before_it_writes() {
    let fixture = Fixture::new();
    let threads = |count: &str, command: &str, args: &[&str]| {
        fixture
            .cidx_command(command, args)
            .env("CIDX_EMBED_THREADS", count)
            .output()
            .unwrap()
    };
    succeeded(&threads("2", "index", &["--index-model", FULL]));
    let before = fixture.snapshot();
    std::fs::write(fixture.repository.join("a.rs"), "fn changed() {}\n").unwrap();
    git(&fixture.repository, &["commit", "-qam", "change"]);
    let hook_update = ["--commit", "HEAD", "--index-model", FULL];

    let refused = failed(&threads("0", "update", &hook_update));
    assert!(
        refused.contains("CIDX_EMBED_THREADS: expected a whole number of threads from 1"),
        "{refused}"
    );
    assert_eq!(fixture.snapshot(), before);
    let updated = succeeded(&fixture.cidx("update", &hook_update));
    assert_eq!(updated["files_embedded"], json!(["a.rs"]), "{updated}");
    assert_ne!(fixture.snapshot(), before);
}

#[test]
fn index_requires_confirmation_only_when_rebuilding() {
    let fixture = Fixture::new();
    succeeded(&fixture.cidx("index", &["--index-model", FULL]));
    let before = fixture.snapshot();

    let refusal = failed(&fixture.cidx("index", &["--index-model", FULL]));
    assert!(refusal.contains("Use cidx update"), "{refusal}");
    assert!(refusal.contains("Pass --yes"), "{refusal}");
    assert_eq!(fixture.snapshot(), before);

    succeeded(&fixture.cidx("index", &["--index-model", FULL, "--yes"]));
    assert_eq!(
        fixture.snapshot()["generation"].as_i64().unwrap(),
        before["generation"].as_i64().unwrap() + 1
    );
}

#[test]
fn every_write_refuses_a_different_index_model_before_writing() {
    let fixture = Fixture::new();
    succeeded(&fixture.cidx("index", &["--index-model", FULL]));
    let before = fixture.snapshot();
    assert_eq!(before["fingerprint"], fixture.fingerprint(FULL));
    std::fs::write(fixture.repository.join("a.rs"), "fn changed() {}\n").unwrap();
    git(&fixture.repository, &["commit", "-qam", "change"]);
    let mismatch = "the repository uses a different embedding model";

    let index = failed(&fixture.cidx("index", &["--index-model", OTHER, "--yes"]));
    assert!(index.contains(mismatch), "{index}");
    assert!(index.contains("--replace-model"), "{index}");
    let update = failed(&fixture.cidx("update", &["--index-model", OTHER]));
    assert!(update.contains(mismatch), "{update}");
    let setup = failed(&fixture.cidx("setup", &["--yes", "--index-model", OTHER]));
    assert!(setup.contains("Pass --replace-model"), "{setup}");

    let hook = failed(&fixture.cidx("install-hook", &["--index-model", OTHER]));
    assert!(hook.contains(mismatch), "{hook}");
    let missing = failed(&fixture.cidx("install-hook", &["--index-model", "test-missing/1"]));
    assert!(missing.contains("is not installed"), "{missing}");
    let hook_path = fixture.repository.join(".git/hooks/post-commit");
    assert!(!hook_path.exists());
    succeeded(&fixture.cidx("install-hook", &["--index-model", FULL]));
    let hook = std::fs::read_to_string(hook_path).unwrap();
    assert!(
        hook.contains(&format!("'--index-model' '{FULL}'")),
        "{hook}"
    );
    let committed = failed(&fixture.cidx("update", &["--commit", "HEAD", "--index-model", OTHER]));
    assert!(committed.contains(mismatch), "{committed}");

    let [reindex] = &mcp_calls(
        &fixture,
        &["--index-model", OTHER],
        &[json!({"name": "reindexFiles", "arguments": {"paths": ["a.rs"]}})],
    )[..] else {
        unreachable!("one call");
    };
    assert_eq!(reindex["isError"], true, "{reindex}");
    assert!(tool_text(reindex).contains(mismatch), "{reindex}");

    assert_eq!(fixture.snapshot(), before);
}

#[test]
fn search_and_check_accept_only_a_query_model_that_declares_the_index_model() {
    let fixture = Fixture::new();
    succeeded(&fixture.cidx("index", &["--index-model", FULL]));
    let incompatible = ["--index-model", FULL, "--query-model", OTHER];
    let compatible = ["--index-model", FULL, "--query-model", LIGHT];

    let refused = failed(&fixture.cidx(
        "search",
        &[&["alpha", "--json"][..], &incompatible].concat(),
    ));
    assert!(
        refused.contains(&format!("query model {OTHER} cannot search this index")),
        "{refused}"
    );
    assert!(
        refused.contains(&format!("configured index model is {FULL}")),
        "{refused}"
    );
    assert!(refused.contains("Choose a query model"), "{refused}");
    let found =
        succeeded(&fixture.cidx("search", &[&["alpha", "--json"][..], &compatible].concat()));
    assert_eq!(found["hits"][0]["path"], "a.rs", "{found}");

    let search = json!({"name": "search", "arguments": {"query": "alpha"}});
    let [refused] = &mcp_calls(&fixture, &incompatible, std::slice::from_ref(&search))[..] else {
        unreachable!("one call");
    };
    assert_eq!(refused["isError"], true, "{refused}");
    assert!(
        tool_text(refused).contains("cannot search this index"),
        "{refused}"
    );
    assert!(tool_text(refused).contains("--query-model"), "{refused}");
    let [found] = &mcp_calls(&fixture, &compatible, &[search])[..] else {
        unreachable!("one call");
    };
    assert_eq!(found["isError"], false, "{found}");

    let cli_model_policy = |flags: &[&str]| {
        let output = fixture.cidx("check", &[&["--json"][..], flags].concat());
        model_policy(
            &serde_json::from_slice(
                &output.stdout[output.stdout.iter().position(|b| *b == b'{').unwrap()..],
            )
            .unwrap(),
        )
    };
    let mismatched = cli_model_policy(&incompatible);
    assert_eq!(mismatched["outcome"], "fail", "{mismatched}");
    assert!(
        mismatched["message"]
            .as_str()
            .unwrap()
            .contains("cannot search this index"),
        "{mismatched}"
    );
    assert_eq!(cli_model_policy(&compatible)["outcome"], "pass");
}

fn model_policy(report: &Value) -> Value {
    report["results"]
        .as_array()
        .unwrap()
        .iter()
        .find(|result| result["policy"] == "model")
        .unwrap()
        .clone()
}

fn mcp_model_policy(result: &Value) -> Value {
    assert_eq!(result["isError"], false, "{result}");
    model_policy(&serde_json::from_str(tool_text(result)).unwrap())
}

#[test]
fn mcp_checks_a_split_pair_and_reindexes_with_the_separate_index_model() {
    let fixture = Fixture::new();
    succeeded(&fixture.cidx("index", &["--index-model", FULL]));
    let before = fixture.snapshot();
    std::fs::write(fixture.repository.join("a.rs"), "fn changed() {}\n").unwrap();
    let check = json!({"name": "check", "arguments": {}});
    let compatible = ["--index-model", FULL, "--query-model", LIGHT];

    let [mismatched] = &mcp_calls(
        &fixture,
        &["--index-model", FULL, "--query-model", OTHER],
        std::slice::from_ref(&check),
    )[..] else {
        unreachable!("one call");
    };
    let mismatched = mcp_model_policy(mismatched);
    assert_eq!(mismatched["outcome"], "fail", "{mismatched}");
    assert_eq!(mismatched["severity"], "error", "{mismatched}");

    let [matched, reindexed, found] = &mcp_calls(
        &fixture,
        &compatible,
        &[
            check.clone(),
            json!({"name": "reindexFiles", "arguments": {"paths": ["a.rs"]}}),
            json!({"name": "search", "arguments": {"query": "changed"}}),
        ],
    )[..] else {
        unreachable!("three calls");
    };
    assert_eq!(mcp_model_policy(matched)["outcome"], "pass");
    assert_eq!(reindexed["isError"], false, "{reindexed}");
    assert_eq!(found["isError"], false, "{found}");
    let after = fixture.snapshot();
    assert_eq!(after["fingerprint"], fixture.fingerprint(FULL));
    assert_ne!(after["generation"], before["generation"]);

    std::fs::remove_dir_all(fixture.data.join("models/test-full")).unwrap();
    let [query_only] = &mcp_calls(&fixture, &compatible, &[check])[..] else {
        unreachable!("one call");
    };
    let output = fixture.cidx("check", &[&["--json"][..], &compatible].concat());
    let cli: Value = serde_json::from_slice(
        &output.stdout[output.stdout.iter().position(|b| *b == b'{').unwrap()..],
    )
    .unwrap();
    for policy in [mcp_model_policy(query_only), model_policy(&cli)] {
        assert_eq!(policy["outcome"], "fail", "{policy}");
        assert_eq!(policy["severity"], "warning", "{policy}");
        let message = policy["message"].as_str().unwrap();
        assert!(message.contains("can search the index"), "{message}");
        assert!(message.contains(FULL), "{message}");
    }
}

#[test]
fn setup_refuses_a_query_model_that_cannot_search_the_index_before_writing() {
    let fixture = Fixture::new();
    let refused = failed(&fixture.cidx(
        "setup",
        &["--yes", "--index-model", FULL, "--query-model", OTHER],
    ));
    assert!(
        refused.contains(&format!("query model {OTHER} cannot search this index")),
        "{refused}"
    );
    assert!(!fixture.db.exists());
    succeeded_text(&fixture.cidx(
        "setup",
        &["--yes", "--index-model", FULL, "--query-model", LIGHT],
    ));
    assert_eq!(fixture.snapshot()["fingerprint"], fixture.fingerprint(FULL));
}

#[test]
fn the_light_budget_holds_through_index_update_and_setup_replacement() {
    let fixture = Fixture::new();
    let refused = failed(&fixture.cidx("index", &["--index-model", LIGHT, "--max-tokens", "1024"]));
    assert!(refused.contains("limit of 512 tokens"), "{refused}");
    succeeded(&fixture.cidx("index", &["--index-model", LIGHT]));
    assert_eq!(fixture.snapshot()["max_tokens"], 512);

    std::fs::write(fixture.repository.join("a.rs"), "fn changed() {}\n").unwrap();
    succeeded(&fixture.cidx("update", &["--index-model", LIGHT]));
    assert_eq!(fixture.snapshot()["max_tokens"], 512);
    let refused =
        failed(&fixture.cidx("update", &["--index-model", LIGHT, "--max-tokens", "1024"]));
    assert!(refused.contains("differs from the 512"), "{refused}");

    let to_full = ["--yes", "--replace-model", "--index-model", FULL];
    let plan = succeeded_text(&fixture.cidx("setup", &[&["--dry-run"][..], &to_full].concat()));
    assert!(
        plan.contains("replacing the model that wrote it) (2048 tokens per chunk)"),
        "{plan}"
    );
    succeeded_text(&fixture.cidx("setup", &to_full));
    let full = fixture.snapshot();
    assert_eq!(full["fingerprint"], fixture.fingerprint(FULL));
    assert_eq!(full["max_tokens"], 2048);

    let to_light = ["--yes", "--replace-model", "--index-model", LIGHT];
    let plan = succeeded_text(&fixture.cidx("setup", &[&["--dry-run"][..], &to_light].concat()));
    assert!(plan.contains("(512 tokens per chunk)"), "{plan}");
    succeeded_text(&fixture.cidx("setup", &to_light));
    let light = fixture.snapshot();
    assert_eq!(light["fingerprint"], fixture.fingerprint(LIGHT));
    assert_eq!(light["max_tokens"], 512);
}

fn succeeded_text(output: &Output) -> String {
    let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
    assert!(
        output.status.success(),
        "{stdout}{}",
        String::from_utf8_lossy(&output.stderr)
    );
    stdout
}
