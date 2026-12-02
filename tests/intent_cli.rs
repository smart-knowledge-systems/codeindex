mod common;

use common::HermeticEnv;

use std::{
    path::{Path, PathBuf},
    process::{Command, Output},
};

use serde_json::Value;

/// Git variables that would point a command at another repository, such as a caller's hook.
const GIT_LOCATION_VARIABLES: &[&str] = &[
    "GIT_DIR",
    "GIT_WORK_TREE",
    "GIT_INDEX_FILE",
    "GIT_COMMON_DIR",
    "GIT_OBJECT_DIRECTORY",
    "GIT_CONFIG",
    "GIT_CONFIG_PARAMETERS",
];

fn command(program: &str) -> Command {
    let mut command = Command::new(program);
    command.hermetic();
    for name in GIT_LOCATION_VARIABLES {
        command.env_remove(name);
    }
    command
}

fn cidx(args: &[&str]) -> Output {
    command(env!("CARGO_BIN_EXE_cidx"))
        .env("CIDX_DATA_DIR", "/nonexistent/cidx-test-data")
        .args(args)
        .output()
        .unwrap()
}

fn stdout(output: &Output) -> String {
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout.clone()).unwrap()
}

fn json(output: &Output) -> Value {
    serde_json::from_str(&stdout(output)).unwrap()
}

fn failure(output: &Output) -> String {
    assert!(!output.status.success());
    String::from_utf8_lossy(&output.stderr).into_owned()
}

const SUMMARIES: [(&str, &str); 3] = [
    (
        ".",
        "1 file (md 1); 1 subdirectory (src). Sections: Overview.",
    ),
    (
        "src",
        "2 files (rs 2); 1 subdirectory (store). Declares: run, parse.",
    ),
    ("src/store", "1 file (rs 1). Declares: Pool, save."),
];

/// An index whose snapshot holds summaries the way `cidx index` stores them.
struct Fixture {
    _scratch: tempfile::TempDir,
    root: PathBuf,
    db: PathBuf,
}

impl Fixture {
    fn new(summaries: bool) -> Self {
        let scratch = tempfile::tempdir().unwrap();
        let root = scratch.path().join("repo");
        std::fs::create_dir(&root).unwrap();
        let root = root.canonicalize().unwrap();
        let db = scratch.path().join("index.db");
        assert!(
            cidx(&["init", "--db", db.to_str().unwrap()])
                .status
                .success()
        );
        let connection = rusqlite::Connection::open(&db).unwrap();
        let key = root.to_str().unwrap();
        connection
            .execute(
                "INSERT INTO repositories (root, backend, fingerprint, dimensions, lexical,
                     rules, rules_sha256, eligible_files, indexed_files, graph, summaries)
                 VALUES (?1, 'fixture', 'one', 2, 1, '{}', 'rules', 5, 5, 1, ?2)",
                rusqlite::params![key, summaries],
            )
            .unwrap();
        for path in [
            "AGENTS.md",
            "README.md",
            "src/app.rs",
            "src/cli.rs",
            "src/store/db.rs",
        ] {
            connection
                .execute(
                    "INSERT INTO files (root, path, sha256, chunks, indexed_at)
                     VALUES (?1, ?2, 'sha', 1, 1000)",
                    rusqlite::params![key, path],
                )
                .unwrap();
        }
        if summaries {
            for (path, summary) in SUMMARIES {
                connection
                    .execute(
                        "INSERT INTO directories (root, path, summary) VALUES (?1, ?2, ?3)",
                        rusqlite::params![key, path, summary],
                    )
                    .unwrap();
            }
        }
        Self {
            _scratch: scratch,
            root,
            db,
        }
    }

    fn scoped_command(&self, mut process: Command, args: &[&str]) -> Command {
        process
            .env("CIDX_DATA_DIR", "/nonexistent/cidx-test-data")
            .args(args)
            .arg("--path")
            .arg(&self.root)
            .arg("--db")
            .arg(&self.db);
        process
    }

    fn run(&self, args: &[&str]) -> Output {
        self.scoped_command(command(env!("CARGO_BIN_EXE_cidx")), args)
            .output()
            .unwrap()
    }

    fn set_summary(&self, path: &str, summary: &str) {
        rusqlite::Connection::open(&self.db)
            .unwrap()
            .execute(
                "UPDATE directories SET summary = ?2 WHERE path = ?1",
                [path, summary],
            )
            .unwrap();
    }
}

fn statuses(report: &Value) -> Vec<(String, String)> {
    report["sections"]
        .as_array()
        .unwrap()
        .iter()
        .map(|section| {
            (
                section["path"].as_str().unwrap().to_owned(),
                section["status"].as_str().unwrap().to_owned(),
            )
        })
        .collect()
}

fn pairs(items: &[(&str, &str)]) -> Vec<(String, String)> {
    items
        .iter()
        .map(|(left, right)| ((*left).to_owned(), (*right).to_owned()))
        .collect()
}

#[test]
fn intent_writes_agents_md_that_drift_compares_with_the_index() {
    let fixture = Fixture::new(true);
    let markdown = stdout(&fixture.run(&["intent"]));
    assert!(markdown.starts_with("# AGENTS.md\n"), "{markdown}");
    assert!(markdown.contains("\n**Files:** README.md\n"), "{markdown}");
    let sections: Vec<&str> = markdown
        .lines()
        .filter(|line| line.starts_with("## "))
        .collect();
    assert_eq!(sections, ["## ./", "## src/", "## src/store/"]);
    assert!(
        markdown.contains("\n**Files:** app.rs, cli.rs\n"),
        "{markdown}"
    );
    let report = json(&fixture.run(&["intent", "--json"]));
    assert_eq!(report["markdown"], markdown.as_str());
    assert_eq!(
        (&report["total"], &report["truncated"]),
        (&3.into(), &false.into())
    );

    let limited = fixture.run(&["intent", "--limit", "2"]);
    assert!(String::from_utf8_lossy(&limited.stderr).contains("wrote 2 of 3 directories"));
    assert!(stdout(&limited).contains("omitted 1 more directories"));

    let agents_md = fixture.root.join("AGENTS.md");
    let missing = failure(&fixture.run(&["drift"]));
    assert!(
        missing.contains("AGENTS.md not found. Generate it with cidx intent --out AGENTS.md"),
        "{missing}"
    );
    let out = agents_md.to_str().unwrap();
    assert!(stdout(&fixture.run(&["intent", "--out", out])).is_empty());
    assert_eq!(std::fs::read_to_string(&agents_md).unwrap(), markdown);

    let fresh = json(&fixture.run(&["drift", "--json"]));
    assert_eq!(
        statuses(&fresh),
        pairs(&[(".", "fresh"), ("src", "fresh"), ("src/store", "fresh")])
    );
    assert_eq!(fresh["agents_md"], "AGENTS.md");
    assert_eq!(fresh["undocumented_total"], 0);
    let table = stdout(&fixture.run(&["drift"]));
    assert!(table.contains("src/store/"), "{table}");
    assert!(table.contains("3 fresh, 0 stale, 0 missing"), "{table}");

    fixture.set_summary(
        "src/store",
        "2 files (rs 2). Declares: Pool, save, Cache, evict, refresh.",
    );
    fixture.set_summary("src", "1 file (rs 1). Declares: run.");
    rusqlite::Connection::open(&fixture.db)
        .unwrap()
        .execute(
            "INSERT INTO directories (root, path, summary) VALUES (?1, 'lib', '1 file (rs 1).')",
            [fixture.root.to_str().unwrap()],
        )
        .unwrap();
    let drifted = json(&fixture.run(&["drift", "--json"]));
    assert_eq!(
        statuses(&drifted),
        pairs(&[(".", "fresh"), ("src", "stale"), ("src/store", "stale")])
    );
    assert_eq!(drifted["undocumented"], serde_json::json!(["lib"]));
    let lenient = json(&fixture.run(&["drift", "--json", "--threshold", "0.6"]));
    assert_eq!(lenient["stale"], 1, "{lenient}");

    // An explicit AGENTS.md path is read as given, and --out writes the JSON report.
    let elsewhere = fixture._scratch.path().join("other.md");
    std::fs::write(&elsewhere, "## src/store\n\nHand-written notes.\n").unwrap();
    let report_path = fixture._scratch.path().join("drift.json");
    let written = fixture.run(&[
        "drift",
        "--agents-md",
        elsewhere.to_str().unwrap(),
        "--out",
        report_path.to_str().unwrap(),
    ]);
    assert!(stdout(&written).is_empty());
    let saved: Value =
        serde_json::from_str(&std::fs::read_to_string(&report_path).unwrap()).unwrap();
    assert_eq!(statuses(&saved), pairs(&[("src/store", "stale")]));
    assert!(saved["sections"][0]["similarity"].as_f64().unwrap() < 0.7);
}

#[test]
fn intent_suggests_a_higher_limit_when_some_omissions_can_be_recovered() {
    let fixture = Fixture::new(true);
    rusqlite::Connection::open(&fixture.db)
        .unwrap()
        .execute(
            "WITH RECURSIVE dirs(n) AS (
                 SELECT 1 UNION ALL SELECT n + 1 FROM dirs WHERE n < 5000
             )
             INSERT INTO directories (root, path, summary)
             SELECT ?1, 'dir' || n, '1 file (rs 1).' FROM dirs",
            [fixture.root.to_str().unwrap()],
        )
        .unwrap();
    for (limit, raises_limit) in [("2", true), ("5000", false)] {
        let output = fixture.run(&["intent", "--limit", limit]);
        let markdown = stdout(&output);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert_eq!(markdown.contains("Raise --limit"), raises_limit);
        assert_eq!(stderr.contains("Raise --limit"), raises_limit);
    }
}

#[test]
fn drift_refuses_an_explicit_directory() {
    let fixture = Fixture::new(true);
    let path = fixture.root.to_str().unwrap();
    let stderr = failure(&fixture.run(&["drift", "--agents-md", path]));
    assert!(stderr.contains(path), "{stderr}");
    assert!(stderr.contains("expected a regular file"), "{stderr}");
}

#[cfg(unix)]
#[test]
fn drift_refuses_fifos_without_blocking() {
    let fixture = Fixture::new(true);
    let explicit = fixture.root.join("pipe.md");
    let default = fixture.root.join("AGENTS.md");
    for fifo in [&explicit, &default] {
        assert!(command("mkfifo").arg(fifo).status().unwrap().success());
    }
    let explicit = explicit.to_str().unwrap();
    assert_drift_refuses_fifo(&fixture, &["drift", "--agents-md", explicit], explicit);
    assert_drift_refuses_fifo(&fixture, &["drift"], "AGENTS.md");
}

#[cfg(unix)]
fn assert_drift_refuses_fifo(fixture: &Fixture, args: &[&str], path: &str) {
    use std::{io::Read, process::Stdio, sync::mpsc, thread, time::Duration};

    let mut child = fixture
        .scoped_command(command(env!("CARGO_BIN_EXE_cidx")), args)
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stderr = child.stderr.take().unwrap();
    let (result, received) = mpsc::channel();
    let reader = thread::spawn(move || {
        let mut text = String::new();
        let read = stderr.read_to_string(&mut text).map(|_| text);
        let _ = result.send(read);
    });
    let diagnostic = received.recv_timeout(Duration::from_secs(10));
    if diagnostic.is_err() {
        let _ = child.kill();
    }
    let status = child.wait().unwrap();
    reader.join().unwrap();
    let stderr = diagnostic.expect("drift blocked on a FIFO").unwrap();
    assert!(!status.success());
    assert!(stderr.contains(path), "{stderr}");
    assert!(stderr.contains("expected a regular file"), "{stderr}");
}

#[cfg(unix)]
#[test]
fn drift_follows_root_agents_md_only_inside_the_repository() {
    use std::os::unix::fs::symlink;

    let fixture = Fixture::new(true);
    let link = fixture.root.join("AGENTS.md");
    let target = fixture.root.join("CLAUDE.md");
    std::fs::write(&target, stdout(&fixture.run(&["intent"]))).unwrap();
    symlink("CLAUDE.md", &link).unwrap();

    let path = link.to_str().unwrap();
    let explicit = json(&fixture.run(&["drift", "--json", "--agents-md", path]));
    let default = json(&fixture.run(&["drift", "--json"]));
    assert_eq!(default["sections"], explicit["sections"]);
    assert_eq!(default["fresh"], 3);

    std::fs::remove_file(&link).unwrap();
    let outside = fixture._scratch.path().join("outside.md");
    std::fs::rename(target, &outside).unwrap();
    symlink(outside, &link).unwrap();
    for args in [&["drift"][..], &["drift", "--agents-md", path]] {
        let rejected = failure(&fixture.run(args));
        assert!(rejected.contains("AGENTS.md"), "{rejected}");
        assert!(
            rejected
                .contains("absolute symlink target must begin with the canonical repository path"),
            "{rejected}"
        );
    }

    std::fs::remove_file(&link).unwrap();
    symlink("missing.md", &link).unwrap();
    for args in [&["drift"][..], &["drift", "--agents-md", path]] {
        let rejected = failure(&fixture.run(args));
        assert!(
            rejected.contains("AGENTS.md symlink target is missing"),
            "{rejected}"
        );
        assert!(!rejected.contains("Generate it"), "{rejected}");
    }
}

#[cfg(unix)]
#[test]
fn new_intent_output_respects_the_child_umask() {
    use std::os::unix::fs::PermissionsExt;

    let fixture = Fixture::new(true);
    let output = fixture.root.join("AGENTS.md");
    let mut process = command("sh");
    process.args([
        "-c",
        r#"umask 027 && exec "$@""#,
        "cidx-test",
        env!("CARGO_BIN_EXE_cidx"),
    ]);
    stdout(
        &fixture
            .scoped_command(process, &["intent", "--out", output.to_str().unwrap()])
            .output()
            .unwrap(),
    );
    assert_eq!(
        output.metadata().unwrap().permissions().mode() & 0o777,
        0o640
    );
}

#[test]
fn explicit_outputs_keep_files_that_cidx_did_not_write() {
    let fixture = Fixture::new(true);
    let agents_md = fixture.root.join("AGENTS.md");
    let authored = "# Project guide\n\nWritten by the maintainers.\n";
    std::fs::write(&agents_md, authored).unwrap();
    let out = agents_md.to_str().unwrap();
    let refused = failure(&fixture.run(&["intent", "--out", out]));
    assert!(refused.contains("refusing to replace"), "{refused}");
    assert!(refused.contains("--force"), "{refused}");
    let refused = failure(&fixture.run(&["drift", "--out", out]));
    assert!(refused.contains("refusing to replace"), "{refused}");
    assert_eq!(std::fs::read_to_string(&agents_md).unwrap(), authored);

    assert!(failure(&fixture.run(&["intent", "--force"])).contains("--out"));
    assert!(
        fixture
            .run(&["intent", "--out", out, "--force"])
            .status
            .success()
    );
    let generated = std::fs::read_to_string(&agents_md).unwrap();
    assert!(generated.contains("Generated by `cidx intent`"));
    assert!(fixture.run(&["intent", "--out", out]).status.success());

    #[cfg(unix)]
    {
        let link = fixture.root.join("linked.md");
        std::os::unix::fs::symlink(&agents_md, &link).unwrap();
        let refused = failure(&fixture.run(&["intent", "--out", link.to_str().unwrap()]));
        assert!(refused.contains("refusing to replace"), "{refused}");
        assert!(link.symlink_metadata().unwrap().is_symlink());
        std::fs::remove_file(link).unwrap();
    }

    let leftovers: Vec<String> = std::fs::read_dir(&fixture.root)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .collect();
    assert_eq!(leftovers, ["AGENTS.md"]);
}

#[cfg(feature = "inference")]
#[test]
fn postgres_cli_reads_intent_drift_and_changed_file_summaries() {
    let Ok(connection) = std::env::var("CIDX_TEST_SCRATCH_DATABASE_URL") else {
        eprintln!("skipping: CIDX_TEST_SCRATCH_DATABASE_URL is not set");
        return;
    };
    let scratch = tempfile::tempdir().unwrap();
    let root = scratch.path().canonicalize().unwrap();
    let key = root.to_str().unwrap();
    let run = |args: &[&str]| {
        let mut command = command(env!("CARGO_BIN_EXE_cidx"));
        command
            .env("CIDX_DATABASE_URL", &connection)
            .env("CIDX_DATA_DIR", scratch.path())
            .args(args)
            .arg("--postgres");
        if args[0] != "init" {
            command.args(["--path", key]);
        }
        command.output().unwrap()
    };

    stdout(&run(&["init"]));
    let mut client = postgres::Client::connect(&connection, postgres::NoTls).unwrap();
    client
        .execute(
            "INSERT INTO cidx_rust.repositories
                 (root, backend, fingerprint, dimensions, lexical, rules, rules_sha256,
                  eligible_files, indexed_files, graph, summaries)
             VALUES ($1, 'fixture', 'one', 2, true, '{}', 'rules', 1, 1, true, true)",
            &[&key],
        )
        .unwrap();
    client
        .execute(
            "INSERT INTO cidx_rust.files (root, path, sha256, chunks, indexed_at)
             VALUES ($1, 'src/app.rs', 'sha', 1, 1000)",
            &[&key],
        )
        .unwrap();
    for (path, summary) in SUMMARIES.iter().take(2) {
        client
            .execute(
                "INSERT INTO cidx_rust.directories (root, path, summary) VALUES ($1, $2, $3)",
                &[&key, path, summary],
            )
            .unwrap();
    }

    let report = json(&run(&["intent", "--json"]));
    assert_eq!(report["directories"], 2);
    assert!(
        report["markdown"]
            .as_str()
            .unwrap()
            .contains(SUMMARIES[1].1)
    );
    let agents_md = root.join("AGENTS.md");
    stdout(&run(&["intent", "--out", agents_md.to_str().unwrap()]));
    let drift = json(&run(&["drift", "--json"]));
    assert_eq!(statuses(&drift), pairs(&[(".", "fresh"), ("src", "fresh")]));
    let changed = json(&run(&[
        "search",
        "--changed-since",
        "1970-01-01",
        "--include-summary",
        "--json",
    ]));
    assert_eq!(changed["files"][0]["path"], "src/app.rs");
    assert_eq!(
        changed["summaries"],
        serde_json::json!({"src": SUMMARIES[1].1})
    );
}

#[test]
fn rejects_bad_requests_and_snapshots_without_summaries() {
    let fixture = Fixture::new(true);
    for (args, message) in [
        (
            &["intent", "--limit", "0"][..],
            "limit must be from 1 to 5000",
        ),
        (
            &["drift", "--threshold", "1.5"],
            "threshold must be from 0 to 1",
        ),
        (
            &["drift", "--threshold", "NaN"],
            "threshold must be from 0 to 1",
        ),
        (
            &["intent", "--json", "--out", "x.md"],
            "cannot be used with",
        ),
        (
            &["drift", "--json", "--out", "x.json"],
            "cannot be used with",
        ),
    ] {
        let stderr = failure(&fixture.run(args));
        assert!(stderr.contains(message), "{args:?}: {stderr}");
    }

    let legacy = Fixture::new(false);
    for args in [&["intent"][..], &["drift"]] {
        let stderr = failure(&legacy.run(args));
        assert!(
            stderr.contains("no directory summaries. Run cidx update"),
            "{stderr}"
        );
    }
    let status = json(&cidx(&[
        "status",
        legacy.root.to_str().unwrap(),
        "--db",
        legacy.db.to_str().unwrap(),
        "--json",
    ]));
    assert_eq!(status["summaries"], false);
    let summarized = json(&cidx(&[
        "status",
        fixture.root.to_str().unwrap(),
        "--db",
        fixture.db.to_str().unwrap(),
        "--json",
    ]));
    assert_eq!(summarized["summaries"], true);
    assert_eq!(summarized["counts"]["directories"], 3);

    let empty = tempfile::tempdir().unwrap();
    let missing = empty.path().join("absent.db");
    let output = cidx(&[
        "intent",
        "--path",
        fixture.root.to_str().unwrap(),
        "--db",
        missing.to_str().unwrap(),
    ]);
    assert!(failure(&output).contains("Run cidx index first"));
    assert!(!missing.exists(), "intent must not create an index");
    assert!(Path::new(&fixture.db).exists());
}

#[cfg(feature = "inference")]
mod mcp {
    use std::{
        io::{BufRead, BufReader, Write},
        process::{Child, Stdio},
        sync::mpsc::{self, Receiver},
        thread,
        time::Duration,
    };

    use serde_json::{Value, json};

    use super::{Fixture, command, json as cli_json, stdout};

    struct McpChild(Child);

    impl Drop for McpChild {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    fn call(child: &mut McpChild, output: &Receiver<String>, id: u32, message: Value) -> Value {
        let input = child.0.stdin.as_mut().unwrap();
        writeln!(input, "{message}").unwrap();
        input.flush().unwrap();
        let line = output.recv_timeout(Duration::from_secs(10)).unwrap();
        let reply: Value = serde_json::from_str(&line).unwrap();
        assert_eq!(reply["id"], id);
        assert!(reply["error"].is_null(), "{reply}");
        reply["result"].clone()
    }

    #[test]
    fn intent_and_drift_tools_return_the_cli_reports() {
        let fixture = Fixture::new(true);
        let scratch = fixture._scratch.path();
        std::fs::write(
            fixture.root.join("AGENTS.md"),
            stdout(&fixture.run(&["intent"])),
        )
        .unwrap();
        std::fs::create_dir(fixture.root.join("docs")).unwrap();
        std::fs::create_dir(fixture.root.join(".git")).unwrap();
        std::fs::write(fixture.root.join("docs/.gitignore"), "ignored.md\n").unwrap();
        for path in [
            ".env",
            ".git/config",
            "docs/ignored.md",
            "docs/unindexed.md",
            "docs/x.md",
        ] {
            std::fs::write(fixture.root.join(path), "## src\n\nNotes.\n").unwrap();
        }
        rusqlite::Connection::open(&fixture.db)
            .unwrap()
            .execute(
                "INSERT INTO files (root, path, sha256, chunks, indexed_at)
                 VALUES (?1, 'docs/x.md', 'sha', 1, 1000)",
                [fixture.root.to_str().unwrap()],
            )
            .unwrap();
        let mut child = McpChild(
            command(env!("CARGO_BIN_EXE_cidx"))
                .env("CIDX_DATA_DIR", "/nonexistent/cidx-test-data")
                .args(["mcp", "--path"])
                .arg(&fixture.root)
                .arg("--db")
                .arg(&fixture.db)
                .arg("--model-dir")
                .arg(scratch.join("model-not-installed"))
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .spawn()
                .unwrap(),
        );
        let stdout_pipe = child.0.stdout.take().unwrap();
        let (lines, output) = mpsc::channel();
        let reader = thread::spawn(move || {
            for line in BufReader::new(stdout_pipe).lines() {
                let Ok(line) = line else { break };
                if lines.send(line).is_err() {
                    break;
                }
            }
        });
        let initialized = call(
            &mut child,
            &output,
            1,
            json!({
                "jsonrpc": "2.0", "id": 1, "method": "initialize",
                "params": {
                    "protocolVersion": "2025-11-25",
                    "capabilities": {},
                    "clientInfo": {"name": "test", "version": "1"}
                }
            }),
        );
        assert!(initialized["capabilities"]["tools"].is_object());
        let input = child.0.stdin.as_mut().unwrap();
        writeln!(
            input,
            "{}",
            json!({"jsonrpc": "2.0", "method": "notifications/initialized"})
        )
        .unwrap();
        let mut id = 2;
        let mut tool = |name: &str, arguments: Value| {
            let reply = call(
                &mut child,
                &output,
                id,
                json!({
                    "jsonrpc": "2.0", "id": id, "method": "tools/call",
                    "params": {"name": name, "arguments": arguments}
                }),
            );
            id += 1;
            reply
        };

        let intent = tool("intent", json!({"limit": 2}));
        assert_eq!(
            intent["structuredContent"],
            cli_json(&fixture.run(&["intent", "--json", "--limit", "2"]))
        );
        let drift = tool("drift", json!({"threshold": 0.3}));
        let cli = cli_json(&fixture.run(&["drift", "--json"]));
        assert_eq!(drift["structuredContent"], cli);
        assert_eq!(drift["structuredContent"]["fresh"], 3);
        let nested = tool("drift", json!({"agentsMdPath": "docs/x.md"}));
        assert_eq!(nested["structuredContent"]["agents_md"], "docs/x.md");
        assert_eq!(nested["structuredContent"]["stale"], 1);

        for path in [
            ".env",
            ".git/config",
            "docs/ignored.md",
            "docs/unindexed.md",
            "DOCS/X.md",
            "./docs/x.md",
            "docs//x.md",
            "docs/x.md/",
            "docs/x.MD",
        ] {
            let rejected = tool("drift", json!({"agents_md_path": path}));
            assert_eq!(rejected["isError"], true, "{path}: {rejected}");
            assert_eq!(
                rejected["content"][0]["text"],
                format!(
                    "{path} is not an indexed Markdown file in this repository. \
                     Run cidx update after creating or changing it; \
                     MCP drift reads only indexed regular Markdown files \
                     (symlinks are not indexed)."
                )
            );
        }
        for (name, arguments, message) in [
            (
                "intent",
                json!({"limit": 0}),
                "limit must be from 1 to 5000",
            ),
            ("intent", json!({"repoPath": "/"}), "unknown field"),
            (
                "drift",
                json!({"threshold": 2.0}),
                "threshold must be from 0 to 1",
            ),
            (
                "drift",
                json!({"agents_md_path": "../outside.md"}),
                "invalid path",
            ),
            (
                "drift",
                json!({"agents_md_path": "/etc/hosts"}),
                "invalid path",
            ),
            (
                "search",
                json!({"query": "parse", "includeSummary": true}),
                "could not load the embedding model",
            ),
        ] {
            let rejected = tool(name, arguments);
            assert_eq!(rejected["isError"], true, "{rejected}");
            let text = rejected["content"][0]["text"].as_str().unwrap_or_default();
            assert!(text.contains(message), "{name}: {text}");
            assert!(!text.contains(scratch.to_str().unwrap()), "{text}");
        }
        let stored_path = fixture.root.join("docs/x.md");
        std::fs::remove_file(&stored_path).unwrap();
        let missing = tool("drift", json!({"agents_md_path": "docs/x.md"}));
        assert_eq!(missing["isError"], true, "{missing}");
        assert_eq!(missing["content"][0]["text"], "docs/x.md not found on disk");

        #[cfg(unix)]
        {
            let target = fixture.root.join("docs/unindexed.md");
            std::os::unix::fs::symlink(&target, &stored_path).unwrap();
            let symlink = tool("drift", json!({"agents_md_path": "docs/x.md"}));
            assert_eq!(symlink["isError"], true, "{symlink}");
            std::fs::remove_file(&stored_path).unwrap();

            assert!(
                command("mkfifo")
                    .arg(&stored_path)
                    .status()
                    .unwrap()
                    .success()
            );
            let fifo = tool("drift", json!({"agents_md_path": "docs/x.md"}));
            assert_eq!(fifo["isError"], true, "{fifo}");
            std::fs::remove_file(&stored_path).unwrap();

            std::fs::write(&stored_path, "## src\n\nNotes.\n").unwrap();
            std::fs::rename(fixture.root.join("docs"), scratch.join("docs")).unwrap();
            std::os::unix::fs::symlink(scratch.join("docs"), fixture.root.join("docs")).unwrap();
            let rejected = tool("drift", json!({"agents_md_path": "docs/x.md"}));
            assert_eq!(rejected["isError"], true, "{rejected}");
            std::fs::remove_file(fixture.root.join("docs")).unwrap();
        }
        for (path, expected) in [
            ("docs/x.md", "docs/x.md not found on disk"),
            (
                "AGENTS.md",
                "AGENTS.md not found on disk. Generate it with cidx intent --out AGENTS.md",
            ),
        ] {
            if path == "AGENTS.md" {
                std::fs::remove_file(fixture.root.join(path)).unwrap();
            } else {
                std::fs::remove_dir_all(fixture.root.join("docs")).unwrap_or_else(|error| {
                    assert_eq!(error.kind(), std::io::ErrorKind::NotFound);
                });
            }
            let rejected = tool("drift", json!({"agents_md_path": path}));
            assert_eq!(rejected["isError"], true, "{rejected}");
            assert_eq!(rejected["content"][0]["text"], expected);
        }

        let listed = tool(
            "searchChanged",
            json!({"changed_since": "1970-01-01", "include_summary": true, "limit": 1}),
        );
        let summaries = &listed["structuredContent"]["summaries"];
        assert_eq!(summaries.as_object().unwrap().len(), 1, "{listed}");
        drop(child.0.stdin.take());
        assert!(child.0.wait().unwrap().success());
        reader.join().unwrap();
    }
}
