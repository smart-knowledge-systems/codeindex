use std::{
    io::{BufRead, BufReader, Write},
    path::{Path, PathBuf},
    process::{Child, Command, Output, Stdio},
    sync::mpsc,
    thread,
    time::Duration,
};

use clap::Parser;
use serde_json::{Value, json};

use crate::{
    Cli, hint, run,
    storage::{
        IndexIdentity, ModelPolicy, Target, full_write,
        registry::{self, Repository},
        shared_checks,
    },
    test_env::HermeticEnv,
};

const CHILD_ARGS: &str = "CIDX_TEST_SCOPED_RETRIEVAL_CHILD_ARGS";

pub(super) fn model_identity() -> IndexIdentity {
    IndexIdentity {
        backend: "fixture".into(),
        fingerprint: "scoped-search".into(),
        dimensions: 2,
        source: "synthetic tokenizer".into(),
        pairing: None,
    }
}

fn git_command(path: &Path) -> Command {
    let mut command = Command::new("git");
    command
        .current_dir(path)
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_INDEX_FILE")
        .env_remove("GIT_COMMON_DIR")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1");
    command
}

fn git_root(base: &Path, name: &str) -> PathBuf {
    let path = base.join(name);
    std::fs::create_dir(&path).unwrap();
    let status = git_command(&path)
        .args(["init", "--quiet", "--template="])
        .status()
        .unwrap();
    assert!(status.success());
    path.canonicalize().unwrap()
}

fn write_fixture(target: Target<'_>, root: &Path, rows: &[(&str, &str, [f32; 2])]) {
    let chunks = rows
        .iter()
        .map(|(path, text, vector)| {
            let file = root.join(path);
            std::fs::create_dir_all(file.parent().unwrap()).unwrap();
            std::fs::write(file, text).unwrap();
            let mut chunk = shared_checks::chunk(path, 0, text);
            chunk.embedding = vector.to_vec();
            chunk
        })
        .collect();
    let key = root.to_str().unwrap();
    shared_checks::write(
        target,
        key,
        &model_identity(),
        ModelPolicy::RequireMatch,
        &full_write(chunks),
    )
    .unwrap();
}

fn seed(target: Target<'_>, root: &Path, rows: &[(&str, &str, [f32; 2])]) {
    write_fixture(target, root, rows);
    registry::register(
        target,
        &Repository {
            name: root.file_name().unwrap().to_str().unwrap().into(),
            root: root.to_str().unwrap().into(),
            host: "fixture-host".into(),
            identity: None,
            added_at: 1,
        },
        false,
    )
    .unwrap();
}

fn command(args: &[&str], root: &Path, db: &Path) -> Command {
    let mut args = args.to_vec();
    args.extend([
        "--path",
        root.to_str().unwrap(),
        "--db",
        db.to_str().unwrap(),
        "--model-dir",
        concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/fixtures/word-level-tokenizer.json"
        ),
    ]);
    let mut child = Command::new(std::env::current_exe().unwrap());
    child
        .hermetic()
        .args([
            "--exact",
            "retrieval::scoped_tests::scoped_search",
            "--nocapture",
        ])
        .env(CHILD_ARGS, serde_json::to_string(&args).unwrap())
        .env("CIDX_DATA_DIR", db.parent().unwrap());
    child
}

fn report(output: Output) -> Value {
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = std::str::from_utf8(&output.stdout).unwrap();
    serde_json::from_str(&stdout[stdout.find('{').unwrap()..]).unwrap()
}

struct McpChild(Child);

impl Drop for McpChild {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn mcp_search(root: &Path, db: &Path) -> (Value, Value) {
    let mut child = McpChild(
        command(&["mcp"], root, db)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap(),
    );
    let stdout = child.0.stdout.take().unwrap();
    let (send, output) = mpsc::channel();
    let reader = thread::spawn(move || {
        for line in BufReader::new(stdout).lines().map_while(Result::ok) {
            if line.starts_with('{') && send.send(line).is_err() {
                break;
            }
        }
    });
    let receive = |id| {
        let line = output.recv_timeout(Duration::from_secs(10)).unwrap();
        let value: Value = serde_json::from_str(&line).unwrap();
        assert_eq!(value["id"], id);
        assert!(value["error"].is_null(), "{value}");
        value["result"].clone()
    };
    let input = child.0.stdin.as_mut().unwrap();
    writeln!(
        input,
        "{}",
        json!({
            "jsonrpc": "2.0", "id": 1, "method": "initialize",
            "params": {
                "protocolVersion": "2025-11-25", "capabilities": {},
                "clientInfo": {"name": "test", "version": "1"}
            }
        })
    )
    .unwrap();
    assert!(receive(1)["capabilities"]["tools"].is_object());
    writeln!(
        input,
        "{}",
        json!({"jsonrpc": "2.0", "method": "notifications/initialized"})
    )
    .unwrap();
    writeln!(
        input,
        "{}",
        json!({
            "jsonrpc": "2.0", "id": 2, "method": "tools/call",
            "params": {"name": "search", "arguments": {
                "query": "needle", "scope": ["second", "first"], "limit": 2,
                "include_summary": true, "explain": true
            }}
        })
    )
    .unwrap();
    let single = receive(2);
    assert_eq!(single["isError"], false, "{single}");
    writeln!(
        input,
        "{}",
        json!({
            "jsonrpc": "2.0", "id": 3, "method": "tools/call",
            "params": {"name": "batchSearch", "arguments": {
                "queries": ["needle", "needle"], "scope": ["second", "first"], "limit": 2,
                "include_summary": true, "explain": true
            }}
        })
    )
    .unwrap();
    let batch = receive(3);
    assert_eq!(batch["isError"], false, "{batch}");
    drop(child.0.stdin.take());
    assert!(child.0.wait().unwrap().success());
    reader.join().unwrap();
    (
        single["structuredContent"].clone(),
        batch["structuredContent"].clone(),
    )
}

#[test]
fn scoped_search() {
    if let Some(args) = std::env::var_os(CHILD_ARGS) {
        let args: Vec<String> = serde_json::from_str(args.to_str().unwrap()).unwrap();
        // Exit after the command so the test harness cannot append text to its JSON output.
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

    let scratch = tempfile::tempdir().unwrap();
    let project = git_root(scratch.path(), "first");
    let second = git_root(scratch.path(), "second");
    let db = scratch.path().join("shared.db");
    let target = Target::Sqlite(&db);
    seed(
        target,
        &project,
        &[
            ("src/first.rs", "fn needle() {}", [0.8, 0.6]),
            ("old/third.rs", "fn unrelated() {}", [0.4, 0.9165]),
        ],
    );
    seed(
        target,
        &second,
        &[(
            "src/second.rs",
            "fn needle() {} // one two three four five six seven eight nine ten",
            [1.0, 0.0],
        )],
    );
    let search = |scope: &str| {
        command(
            &[
                "search",
                "needle",
                "--scope",
                scope,
                "--json",
                "--top-n",
                "2",
                "--include-summary",
                "--explain",
            ],
            &project,
            &db,
        )
        .output()
        .unwrap()
    };

    let all = report(search("all"));
    assert_eq!(all["truncated"], true);
    assert!(all.get("scope_note").is_none());
    let hits = all["hits"].as_array().unwrap();
    assert_eq!(hits.len(), 2);
    for (hit, root, path, in_project) in [
        (&hits[0], "second", "src/second.rs", false),
        (&hits[1], "first", "src/first.rs", true),
    ] {
        assert_eq!(hit["repo"], root);
        assert_eq!(hit["path"], path);
        assert_eq!(hit["in_project"], in_project);
        assert_eq!(hit["explain"]["keyword"], 1.0, "{hit}");
    }
    assert!(
        hits[0]["score"].as_f64().unwrap() > hits[1]["score"].as_f64().unwrap(),
        "{all}"
    );
    let summaries = all["summaries"].as_object().unwrap();
    assert_eq!(
        summaries.keys().collect::<Vec<_>>(),
        ["first:src", "second:src"]
    );

    let named = report(search("second"));
    assert_eq!(named["hits"], json!([hits[0]]));
    assert_eq!(named["truncated"], false);
    assert_eq!(
        named["summaries"],
        json!({"second:src": summaries["second:src"]})
    );
    let (mcp_single, mcp_batch) = mcp_search(&project, &db);
    assert_eq!(mcp_single, all);

    let batch = |scope: &str| {
        report(
            command(
                &[
                    "batch-search",
                    "needle",
                    "needle",
                    "--scope",
                    scope,
                    "--json",
                    "--top-n",
                    "2",
                    "--include-summary",
                    "--explain",
                ],
                &project,
                &db,
            )
            .output()
            .unwrap(),
        )
    };
    let mut expected = named.clone();
    expected["query"] = json!("needle");
    assert_eq!(batch("second")["results"], json!([expected, expected]));
    let mut expected = all;
    expected["query"] = json!("needle");
    let across_roots = batch("all");
    assert_eq!(across_roots["results"], json!([expected, expected]));
    assert_eq!(mcp_batch, across_roots);

    let sqlite = rusqlite::Connection::open(&db).unwrap();
    sqlite
        .execute("DELETE FROM repository_registry WHERE name = 'first'", [])
        .unwrap();
    let unregistered = report(search("all"));
    assert_eq!(unregistered["hits"], named["hits"]);
    assert!(
        unregistered["scope_note"]
            .as_str()
            .unwrap()
            .contains("skips the current project")
    );

    sqlite
        .execute(
            "UPDATE repositories SET fingerprint = 'different' WHERE root = ?1",
            [second.to_str().unwrap()],
        )
        .unwrap();
    assert!(report(search("project"))["hits"].as_array().unwrap().len() == 2);
    let mismatch = search("all");
    assert!(!mismatch.status.success());
    let stderr = String::from_utf8(mismatch.stderr).unwrap();
    assert!(
        stderr.contains("repository 'second'") && stderr.contains("different embedding model"),
        "{stderr}"
    );
}

#[test]
fn scopes_prefer_the_current_checkout_of_a_registered_repository() {
    let scratch = tempfile::tempdir().unwrap();
    let main = git_root(scratch.path(), "main");
    let checkout = git_root(scratch.path(), "checkout");
    for root in [&main, &checkout] {
        assert!(
            git_command(root)
                .args([
                    "remote",
                    "add",
                    "origin",
                    "https://example.invalid/team/repo"
                ])
                .status()
                .unwrap()
                .success()
        );
    }
    let db = scratch.path().join("shared.db");
    let target = Target::Sqlite(&db);
    write_fixture(target, &main, &[("main.rs", "fn needle() {}", [1.0, 0.0])]);
    registry::register(
        target,
        &Repository {
            name: "cidx-test".into(),
            root: main.to_str().unwrap().into(),
            host: registry::host().unwrap(),
            identity: crate::location::checkout_identity(&main),
            added_at: 1,
        },
        false,
    )
    .unwrap();

    let search = |scope: &str| {
        command(
            &["search", "needle", "--scope", scope, "--json"],
            &checkout,
            &db,
        )
        .output()
        .unwrap()
    };
    let missing = search("cidx-test");
    assert!(!missing.status.success());
    assert!(String::from_utf8_lossy(&missing.stderr).contains("has no snapshot"));

    write_fixture(
        target,
        &checkout,
        &[("checkout.rs", "fn needle() {}", [1.0, 0.0])],
    );
    for scope in ["project", "all", "cidx-test"] {
        let results = report(search(scope));
        let hits = results["hits"].as_array().unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0]["path"], "checkout.rs");
        assert_eq!(hits[0]["repo"], "cidx-test");
        assert_eq!(hits[0]["in_project"], true);
    }
}
