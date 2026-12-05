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

fn git(root: &Path, args: &[&str]) {
    let output = command("git")
        .arg("-C")
        .arg(root)
        .args([
            "-c",
            "commit.gpgsign=false",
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

fn cidx(args: &[&str]) -> Output {
    command(env!("CARGO_BIN_EXE_cidx"))
        .env("CIDX_DATA_DIR", "/nonexistent/cidx-test-data")
        .args(args)
        .output()
        .unwrap()
}

fn json(output: &Output) -> Value {
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    serde_json::from_slice(&output.stdout).unwrap()
}

fn repository(files: &[(&str, &str)]) -> (tempfile::TempDir, PathBuf) {
    let scratch = tempfile::tempdir().unwrap();
    let root = scratch.path().join("repo");
    std::fs::create_dir(&root).unwrap();
    let root = root.canonicalize().unwrap();
    git(&root, &["init", "--quiet", "--template="]);
    for (path, content) in files {
        let path = root.join(path);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, content).unwrap();
    }
    git(&root, &["add", "."]);
    git(&root, &["commit", "--quiet", "-m", "fixture"]);
    (scratch, root)
}

#[test]
fn dry_run_reports_the_edges_the_index_would_store() {
    let (_scratch, root) = repository(&[
        (
            "src/app.ts",
            "import { save } from './store';\nimport express from 'express';\nexport function run() { save(); other(); }\n",
        ),
        (
            "src/store.ts",
            "export class Store extends Base {}\nexport function save() {}\n",
        ),
        ("lib/other.py", "def other():\n    pass\n"),
    ]);
    let tokenizer =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/word-level-tokenizer.json");
    let report = json(&cidx(&[
        "index",
        "--dry-run",
        "--tokenizer",
        tokenizer.to_str().unwrap(),
        root.to_str().unwrap(),
    ]));
    let edges = &report["edges"];
    assert_eq!(edges["imports"], 2, "{report}");
    assert_eq!(edges["calls"], 2);
    assert_eq!(edges["inherits"], 1);
    // The relative import and the imported call resolve, `other` matches only a Python
    // declaration of the same name, and `express` and `Base` reach no file.
    assert_eq!(edges["structural"], 2);
    assert_eq!(edges["name_only"], 1);
    assert_eq!(edges["unresolved"], 2);
}

/// An index whose snapshot holds the given edges, written the way `cidx index` stores them.
struct Fixture {
    _scratch: tempfile::TempDir,
    root: PathBuf,
    db: PathBuf,
}

type EdgeRow<'a> = (
    &'a str,
    Option<&'a str>,
    &'a str,
    &'a str,
    Option<&'a str>,
    Option<&'a str>,
    &'a str,
);

impl Fixture {
    fn new(graph: bool) -> Self {
        let (scratch, root) = repository(&[("a.rs", "fn a() {}\n")]);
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
                     rules, rules_sha256, eligible_files, indexed_files, graph)
                 VALUES (?1, 'fixture', 'one', 2, 1, '{}', 'rules', 4, 4, ?2)",
                rusqlite::params![key, graph],
            )
            .unwrap();
        for (path, rank) in [
            ("src/app.rs", 0.1),
            ("src/store.rs", 1.0),
            ("src/db.rs", 0.6),
            ("src/cli.rs", 0.0),
        ] {
            connection
                .execute(
                    "INSERT INTO files (root, path, sha256, chunks, indexed_at, graph_rank)
                     VALUES (?1, ?2, 'sha', 1, 1000, ?3)",
                    rusqlite::params![key, path, rank],
                )
                .unwrap();
        }
        let edges: [EdgeRow<'_>; 7] = [
            (
                "src/app.rs",
                None,
                "import",
                "crate::store",
                None,
                Some("src/store.rs"),
                "module",
            ),
            (
                "src/app.rs",
                Some("run"),
                "call",
                "save",
                Some("store"),
                Some("src/store.rs"),
                "imported",
            ),
            (
                "src/app.rs",
                None,
                "import",
                "serde",
                None,
                None,
                "unresolved",
            ),
            (
                "src/store.rs",
                None,
                "import",
                "crate::db",
                None,
                Some("src/db.rs"),
                "module",
            ),
            (
                "src/store.rs",
                Some("save"),
                "call",
                "write",
                Some("db"),
                Some("src/db.rs"),
                "imported",
            ),
            (
                "src/cli.rs",
                Some("main"),
                "call",
                "save",
                None,
                Some("src/store.rs"),
                "name",
            ),
            (
                "src/db.rs",
                Some("Pool"),
                "inherits",
                "Store",
                None,
                Some("src/store.rs"),
                "imported",
            ),
        ];
        for (ordinal, (from, symbol, kind, target, qualifier, to, resolution)) in
            edges.into_iter().enumerate()
        {
            connection
                .execute(
                    "INSERT INTO edges (root, from_path, ordinal, kind, from_symbol, line, target,
                         qualifier, to_path, resolution, candidates)
                     VALUES (?1, ?2, ?3, ?4, ?5, 3, ?6, ?7, ?8, ?9, 1)",
                    rusqlite::params![
                        key,
                        from,
                        ordinal as i64,
                        kind,
                        symbol,
                        target,
                        qualifier,
                        to,
                        resolution
                    ],
                )
                .unwrap();
        }
        Self {
            _scratch: scratch,
            root,
            db,
        }
    }

    fn run(&self, args: &[&str]) -> Output {
        let mut all = args.to_vec();
        all.extend([
            "--path",
            self.root.to_str().unwrap(),
            "--db",
            self.db.to_str().unwrap(),
        ]);
        cidx(&all)
    }
}

fn hits(report: &Value) -> Vec<(String, String)> {
    report["edges"]
        .as_array()
        .unwrap()
        .iter()
        .map(|edge| {
            (
                edge["from_path"].as_str().unwrap().to_owned(),
                edge["resolution"].as_str().unwrap().to_owned(),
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
fn cross_repository_references_use_registered_declarations_and_preserve_provenance() {
    let fixture = Fixture::new(true);
    let (_other, target) = repository(&[("lib.rs", "pub fn save() {}\n")]);
    let target = target.to_str().unwrap();
    let db = fixture.db.to_str().unwrap();
    for (root, name) in [
        (fixture.root.to_str().unwrap(), "client"),
        (target, "library"),
    ] {
        json(&cidx(&["repo", "add", root, "--db", db, "--name", name]));
    }
    let connection = rusqlite::Connection::open(&fixture.db).unwrap();
    connection.execute(
        "INSERT INTO repositories (root, backend, fingerprint, dimensions) VALUES (?1, 'fixture', 'one', 2)",
        [target],
    ).unwrap();
    connection
        .execute(
            "INSERT INTO embeddings (root, kind, key, ordinal, title, symbol, embedding)
         VALUES (?1, 'chunk', 'lib.rs', 0, 'save', 'save', x'0000803f00000000')",
            [target],
        )
        .unwrap();
    let report = json(&cidx(&["cross-repo", "--db", db]));
    assert_eq!(report["total"], 1);
    assert_eq!(
        report["incomplete_graph_repos"],
        serde_json::json!(["library"])
    );
    let edge = &report["edges"][0];
    assert_eq!(edge["source_file"], "src/cli.rs", "{edge}");
    assert_eq!(edge["target_repo"], "library");
    assert_eq!(edge["target_file"], "lib.rs");
    assert_eq!(edge["provenance"], "cross_repo");
    let report = json(&cidx(&[
        "xref", "save", "--db", db, "--format", "json", "--limit", "1",
    ]));
    assert_eq!(report["total"], 2);
    assert_eq!(report["truncated"], true);
    assert_eq!(report["matches"][0]["match_type"], "definition");
    assert_eq!(
        report["incomplete_graph_repos"],
        serde_json::json!(["library"])
    );
    let local = fixture.root.to_str().unwrap();
    connection
        .execute(
            "INSERT INTO embeddings (root, kind, key, ordinal, title, symbol, embedding)
         VALUES (?1, 'chunk', 'src/store.rs', 0, 'save', 'save', x'0000803f00000000')",
            [local],
        )
        .unwrap();
    connection
        .execute(
            "UPDATE edges SET to_path = NULL, resolution = 'unresolved', candidates = 0
             WHERE root = ?1 AND from_path = 'src/cli.rs' AND target = 'save'",
            [local],
        )
        .unwrap();
    assert_eq!(json(&cidx(&["cross-repo", "--db", db]))["total"], 0);
    let unresolved = json(&cidx(&["xref", "save", "--db", db, "--format", "json"]));
    assert!(
        !unresolved["matches"]
            .as_array()
            .unwrap()
            .iter()
            .any(|hit| hit["provenance"] == "cross_repo")
    );
    connection
        .execute(
            "UPDATE edges SET to_path = 'src/store.rs', resolution = 'name', candidates = 1
             WHERE root = ?1 AND from_path = 'src/cli.rs' AND target = 'save'",
            [local],
        )
        .unwrap();
    let xref = json(&cidx(&["xref", "save", "--db", db, "--format", "json"]));
    assert!(
        xref["matches"]
            .as_array()
            .unwrap()
            .iter()
            .any(|hit| hit["provenance"] == "local")
    );
    assert!(
        !xref["matches"]
            .as_array()
            .unwrap()
            .iter()
            .any(|hit| hit["provenance"] == "cross_repo")
    );
}

#[test]
fn cross_repository_reports_select_the_current_checkout() {
    let fixture = Fixture::new(true);
    let (_library, library) = repository(&[("lib.rs", "pub fn save() {}\n")]);
    let checkout = fixture.root.with_file_name("linked");
    git(
        &fixture.root,
        &[
            "worktree",
            "add",
            "--quiet",
            "--detach",
            checkout.to_str().unwrap(),
        ],
    );
    let db = fixture.db.to_str().unwrap();
    for (root, name) in [(&fixture.root, "client"), (&library, "library")] {
        json(&cidx(&[
            "repo",
            "add",
            root.to_str().unwrap(),
            "--db",
            db,
            "--name",
            name,
        ]));
    }
    let connection = rusqlite::Connection::open(&fixture.db).unwrap();
    connection
        .execute(
            "INSERT INTO repositories (root, backend, fingerprint, dimensions, graph)
             VALUES (?1, 'fixture', 'one', 2, 1)",
            [checkout.to_str().unwrap()],
        )
        .unwrap();
    connection
        .execute(
            "UPDATE edges SET root = ?1 WHERE root = ?2",
            [&checkout, &fixture.root].map(|path| path.to_str().unwrap()),
        )
        .unwrap();
    connection
        .execute(
            "DELETE FROM repositories WHERE root = ?1",
            [fixture.root.to_str().unwrap()],
        )
        .unwrap();
    connection
        .execute(
            "INSERT INTO repositories (root, backend, fingerprint, dimensions)
             VALUES (?1, 'fixture', 'one', 2)",
            [library.to_str().unwrap()],
        )
        .unwrap();
    connection
        .execute(
            "INSERT INTO embeddings (root, kind, key, ordinal, title, symbol, embedding)
             VALUES (?1, 'chunk', 'lib.rs', 0, 'save', 'save', x'0000803f00000000')",
            [library.to_str().unwrap()],
        )
        .unwrap();
    let nested = checkout.join("src");
    std::fs::create_dir(&nested).unwrap();
    let from_checkout = |args: &[&str]| {
        json(
            &command(env!("CARGO_BIN_EXE_cidx"))
                .current_dir(&nested)
                .args(args)
                .args(["--db", db])
                .output()
                .unwrap(),
        )
    };
    let report = from_checkout(&["cross-repo"]);
    assert_eq!(report["total"], 1);
    assert_eq!(report["edges"][0]["source_repo"], "client");
    assert_eq!(report["edges"][0]["source_file"], "src/cli.rs");
    let xref = from_checkout(&["xref", "save", "--format", "json"]);
    assert_eq!(xref["total"], 2);
    assert_eq!(xref["matches"][1]["repo"], "client");
}

#[test]
fn answers_graph_questions_within_a_budget() {
    let fixture = Fixture::new(true);

    let callers = json(&fixture.run(&["callers", "save"]));
    assert_eq!(callers["subject"], "save");
    assert_eq!(
        hits(&callers),
        pairs(&[("src/app.rs", "imported"), ("src/cli.rs", "name")])
    );
    assert_eq!(callers["edges"][0]["from_symbol"], "run");
    assert_eq!(callers["edges"][0]["line"], 3);
    assert_eq!(callers["truncated"], false);
    let limited = json(&fixture.run(&["callers", "store::save", "--limit", "1"]));
    assert_eq!(
        (&limited["total"], &limited["truncated"]),
        (&Value::from(2), &Value::from(true))
    );

    let dependents =
        json(&fixture.run(&["dependents", "src/store.rs", "--kind", "import,inherits"]));
    assert_eq!(
        hits(&dependents),
        pairs(&[("src/app.rs", "module"), ("src/db.rs", "imported")])
    );
    let dependencies = json(&fixture.run(&["dependencies", "src/app.rs"]));
    let targets: Vec<&Value> = dependencies["edges"]
        .as_array()
        .unwrap()
        .iter()
        .map(|edge| &edge["to_path"])
        .collect();
    assert_eq!(
        targets,
        [
            &Value::from("src/store.rs"),
            &Value::from("src/store.rs"),
            &Value::Null
        ]
    );

    let implementors = json(&fixture.run(&["implementors", "Store"]));
    assert_eq!(implementors["edges"][0]["from_symbol"], "Pool");

    let impact = json(&fixture.run(&["impact", "src/db.rs", "--depth", "2"]));
    assert_eq!(impact["subject_kind"], "file");
    let reached: Vec<(String, u64, String)> = impact["affected"]
        .as_array()
        .unwrap()
        .iter()
        .map(|entry| {
            (
                entry["path"].as_str().unwrap().to_owned(),
                entry["depth"].as_u64().unwrap(),
                entry["provenance"].as_str().unwrap().to_owned(),
            )
        })
        .collect();
    assert_eq!(
        reached,
        [
            ("src/store.rs".into(), 1, "structural".into()),
            ("src/app.rs".into(), 2, "structural".into()),
            ("src/cli.rs".into(), 2, "name_only".into()),
        ]
    );
    let symbol = json(&fixture.run(&["impact", "write"]));
    assert_eq!(symbol["subject_kind"], "symbol");
    assert_eq!(symbol["affected"][0]["symbol"], "save");

    let chain = json(&fixture.run(&["trace", "src/db.rs", "--direction", "importers"]));
    let files: Vec<&str> = chain["chain"]
        .as_array()
        .unwrap()
        .iter()
        .map(|entry| entry["path"].as_str().unwrap())
        .collect();
    assert_eq!(files, ["src/db.rs", "src/store.rs", "src/app.rs"]);

    let mermaid = fixture.run(&["graph"]);
    let mermaid = String::from_utf8(json_free(&mermaid)).unwrap();
    assert!(mermaid.starts_with("graph TD\n"), "{mermaid}");
    assert!(mermaid.contains("[\"src/app.rs\"]"));
    let dot = String::from_utf8(json_free(
        &fixture.run(&["graph", "--format", "dot", "--limit", "1"]),
    ))
    .unwrap();
    assert!(
        dot.contains("// truncated: showing 1 of 2 import links"),
        "{dot}"
    );
    let graph = json(&fixture.run(&["graph", "--format", "json"]));
    assert_eq!(graph["total_edges"], 2);
    assert_eq!(graph["nodes"].as_array().unwrap().len(), 3);
}

fn json_free(output: &Output) -> Vec<u8> {
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    output.stdout.clone()
}

#[test]
fn rejects_bad_requests_and_snapshots_without_a_graph() {
    let fixture = Fixture::new(true);
    for (args, message) in [
        (
            &["callers", "save", "--limit", "0"][..],
            "limit must be from 1 to 500",
        ),
        (
            &["impact", "save", "--depth", "11"],
            "depth must be from 1 to 10",
        ),
        (
            &["dependents", "src/missing.rs"],
            "src/missing.rs is not an indexed file",
        ),
        (&["dependents", "../outside.rs"], "invalid path"),
        (
            &["dependents", "src/app.rs", "--kind", "calls"],
            "unknown edge kind",
        ),
        (
            &["trace", "src/app.rs", "--direction", "sideways"],
            "direction must be",
        ),
    ] {
        let output = fixture.run(args);
        assert!(!output.status.success(), "{args:?}");
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(stderr.contains(message), "{args:?}: {stderr}");
    }

    let legacy = Fixture::new(false);
    let output = legacy.run(&["callers", "save"]);
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("no complete import and call graph"));
    let status = json(&cidx(&[
        "status",
        legacy.root.to_str().unwrap(),
        "--db",
        legacy.db.to_str().unwrap(),
        "--json",
    ]));
    assert_eq!(status["graph"], false);
    assert_eq!(status["counts"]["edges"]["calls"], 3);

    let empty = tempfile::tempdir().unwrap();
    let missing = empty.path().join("absent.db");
    let output = cidx(&[
        "callers",
        "save",
        "--path",
        fixture.root.to_str().unwrap(),
        "--db",
        missing.to_str().unwrap(),
    ]);
    assert!(String::from_utf8_lossy(&output.stderr).contains("Run cidx index first"));
    assert!(!missing.exists(), "graph commands must not create an index");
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

    use super::{Fixture, cidx, command, json as cli_json, repository};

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

    fn tool(
        child: &mut McpChild,
        output: &Receiver<String>,
        id: u32,
        name: &str,
        arguments: Value,
    ) -> Value {
        call(
            child,
            output,
            id,
            json!({
                "jsonrpc": "2.0", "id": id, "method": "tools/call",
                "params": {"name": name, "arguments": arguments}
            }),
        )
    }

    #[test]
    fn graph_tools_return_the_cli_reports() {
        let fixture = Fixture::new(true);
        let (_outside, outside) = repository(&[("lib.rs", "pub fn lib() {}")]);
        for (root, name) in [(&fixture.root, "fixture"), (&outside, "outside")] {
            cli_json(&cidx(&[
                "repo",
                "add",
                root.to_str().unwrap(),
                "--db",
                fixture.db.to_str().unwrap(),
                "--name",
                name,
            ]));
        }
        let (_foreign, foreign) = repository(&[("lib.rs", "pub fn foreign() {}")]);
        let db = rusqlite::Connection::open(&fixture.db).unwrap();
        let foreign = foreign.to_str().unwrap();
        db.execute(
            "INSERT INTO repository_registry (name, root, host, added_at)
             VALUES ('foreign', ?1, 'foreign-host', 1)",
            [foreign],
        )
        .unwrap();
        db.execute(
            "INSERT INTO repositories (root, backend, fingerprint, dimensions)
             VALUES (?1, 'fixture', 'one', 2)",
            [foreign],
        )
        .unwrap();
        db.execute(
            "INSERT INTO embeddings (root, kind, key, ordinal, title, symbol, embedding)
             VALUES (?1, 'chunk', 'lib.rs', 0, 'save', 'save', x'0000803f00000000')",
            [foreign],
        )
        .unwrap();
        let mut child = McpChild(
            command(env!("CARGO_BIN_EXE_cidx"))
                .env("CIDX_DATA_DIR", "/nonexistent/cidx-test-data")
                .args(["mcp", "--path"])
                .arg(&fixture.root)
                .arg("--db")
                .arg(&fixture.db)
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .spawn()
                .unwrap(),
        );
        let stdout = child.0.stdout.take().unwrap();
        let (lines, output) = mpsc::channel();
        let reader = thread::spawn(move || {
            for line in BufReader::new(stdout).lines() {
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

        let callers = tool(
            &mut child,
            &output,
            2,
            "findCallers",
            json!({"symbol": "save", "limit": 1}),
        );
        assert_eq!(
            callers["structuredContent"],
            cli_json(&fixture.run(&["callers", "save", "--limit", "1"]))
        );
        let importers = tool(
            &mut child,
            &output,
            3,
            "getImporters",
            json!({"filePath": "src/store.rs", "kind": "import"}),
        );
        assert_eq!(
            importers["structuredContent"],
            cli_json(&fixture.run(&["dependents", "src/store.rs", "--kind", "import"]))
        );
        let chain = tool(
            &mut child,
            &output,
            4,
            "traceImportChain",
            json!({"filePath": "src/app.rs", "maxDepth": 1}),
        );
        assert_eq!(
            chain["structuredContent"],
            cli_json(&fixture.run(&["trace", "src/app.rs", "--depth", "1"]))
        );
        assert_eq!(
            chain["structuredContent"]["chain"]
                .as_array()
                .unwrap()
                .len(),
            2
        );
        // The reused legacy names return the same bounded reports as the CLI, over every edge
        // kind unless `kind` narrows them.
        let matched: [(u32, &str, Value, &[&str]); 5] = [
            (
                7,
                "getImporters",
                json!({"file_path": "src/store.rs"}),
                &["dependents", "src/store.rs"],
            ),
            (
                8,
                "getDependencies",
                json!({"filePath": "src/app.rs", "limit": 2}),
                &["dependencies", "src/app.rs", "--limit", "2"],
            ),
            (
                9,
                "findImplementors",
                json!({"symbol": "Store"}),
                &["implementors", "Store"],
            ),
            (
                10,
                "impact",
                json!({"subject": "write", "depth": 3}),
                &["impact", "write", "--depth", "3"],
            ),
            (
                11,
                "impact",
                json!({"subject": "src/db.rs", "limit": 2}),
                &["impact", "src/db.rs", "--limit", "2"],
            ),
        ];
        for (id, name, arguments, cli) in matched {
            let reply = tool(&mut child, &output, id, name, arguments);
            assert_eq!(
                reply["structuredContent"],
                cli_json(&fixture.run(cli)),
                "{name}"
            );
        }
        let importers = tool(
            &mut child,
            &output,
            12,
            "getImporters",
            json!({"filePath": "src/store.rs"}),
        );
        assert_eq!(importers["structuredContent"]["total"], 4);
        for (id, name, arguments, message) in [
            (
                5,
                "impact",
                json!({"subject": "save", "depth": 11}),
                "depth must be from 1 to 10",
            ),
            (
                6,
                "getDependencies",
                json!({"filePath": "src/none.rs"}),
                "is not an indexed file",
            ),
        ] {
            let rejected = tool(&mut child, &output, id, name, arguments);
            assert_eq!(rejected["isError"], true);
            let text = rejected["content"][0]["text"].as_str().unwrap();
            assert!(text.contains(message), "{text}");
        }
        let repos = tool(&mut child, &output, 13, "listRepositories", json!({}));
        assert_eq!(
            repos["structuredContent"],
            json!({"repositories": [
                {"name": "fixture", "in_project": true, "coverage": "covered"},
                {"name": "foreign", "in_project": false, "coverage": "untracked"},
                {"name": "outside", "in_project": false, "coverage": "not_indexed"}
            ]})
        );
        let report = cli_json(&cidx(&["cross-repo", "--db", fixture.db.to_str().unwrap()]));
        let unfiltered = tool(&mut child, &output, 14, "getCrossRepoEdges", json!({}));
        assert_eq!(unfiltered["structuredContent"], report);
        assert_eq!(report["incomplete_graph_repos"], json!(["foreign"]));
        assert_eq!(report["total"], 1);
        for (id, path, total) in [
            (15, outside.to_str().unwrap(), 0),
            (16, "", 1),
            (17, "./", 1),
        ] {
            let filtered = tool(
                &mut child,
                &output,
                id,
                "getCrossRepoEdges",
                json!({"repoPath": path}),
            );
            assert_eq!(filtered["isError"], false);
            assert_eq!(filtered["structuredContent"]["total"], total);
            assert_eq!(
                filtered["structuredContent"]["incomplete_graph_repos"],
                json!([])
            );
        }
        let unregistered = tool(
            &mut child,
            &output,
            18,
            "getCrossRepoEdges",
            json!({"repoPath": "/unregistered"}),
        );
        assert_eq!(unregistered["isError"], true);
        assert_eq!(
            unregistered["content"][0]["text"],
            "repoPath must resolve to the project root or a locally registered root"
        );
        let foreign = tool(
            &mut child,
            &output,
            19,
            "getCrossRepoEdges",
            json!({"repoPath": foreign}),
        );
        assert_eq!(foreign, unregistered);
        drop(child.0.stdin.take());
        assert!(child.0.wait().unwrap().success());
        reader.join().unwrap();
    }
}

#[test]
fn repository_reports_find_the_worktree_index_and_require_it_to_exist() {
    let (scratch, root) = repository(&[("src/app.ts", "export function run() {}")]);
    let outside = scratch.path().join("outside");
    std::fs::create_dir(&outside).unwrap();
    let db = root.join(".cidx-rust.db");
    let nested = root.join("src");
    let reports: [&[&str]; 3] = [
        &["repo", "list"],
        &["xref", "run", "--format", "json"],
        &["cross-repo"],
    ];
    let run = |dir: &Path, args: &[&str], extra: &[&str]| {
        command(env!("CARGO_BIN_EXE_cidx"))
            .current_dir(dir)
            .args(args)
            .args(extra)
            .output()
            .unwrap()
    };
    for args in reports {
        let missing = run(&nested, args, &[]);
        let stderr = String::from_utf8_lossy(&missing.stderr);
        assert!(
            !missing.status.success() && stderr.contains("no cidx index at"),
            "{stderr}"
        );
        assert!(stderr.contains(db.to_str().unwrap()), "{stderr}");
        let no_repository = run(&outside, args, &[]);
        let stderr = String::from_utf8_lossy(&no_repository.stderr);
        assert!(
            !no_repository.status.success() && stderr.contains("Pass --db or --postgres"),
            "{stderr}"
        );
    }
    assert!(!db.exists());
    assert!(!nested.join(".cidx-rust.db").exists());
    assert!(!outside.join(".cidx-rust.db").exists());

    json(&cidx(&["init", "--db", db.to_str().unwrap()]));
    for args in reports {
        json(&run(&nested, args, &[]));
        json(&run(&outside, args, &["--path", root.to_str().unwrap()]));
        json(&run(&outside, args, &["--db", db.to_str().unwrap()]));
    }
}
