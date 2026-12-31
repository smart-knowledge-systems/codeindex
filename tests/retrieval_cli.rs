#![cfg(feature = "inference")]

mod common;

use common::HermeticEnv;

use std::{
    io::{BufRead, BufReader, Write},
    process::{Child, Command, Stdio},
    sync::mpsc::{self, Receiver},
    thread,
    time::Duration,
};

use serde_json::{Value, json};

struct McpChild(Child);

impl Drop for McpChild {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn send(child: &mut McpChild, message: Value) {
    let input = child.0.stdin.as_mut().unwrap();
    writeln!(input, "{message}").unwrap();
    input.flush().unwrap();
}

fn result(output: &Receiver<String>, id: u32) -> Value {
    let line = output.recv_timeout(Duration::from_secs(10)).unwrap();
    let reply: Value = serde_json::from_str(&line).unwrap();
    assert_eq!(reply["id"], id);
    assert!(reply["error"].is_null(), "{reply}");
    reply["result"].clone()
}

fn initialize(command: &mut Command) -> (McpChild, Receiver<String>, thread::JoinHandle<()>) {
    let mut child = McpChild(
        command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap(),
    );
    let stdout = child.0.stdout.take().unwrap();
    let (send_line, output) = mpsc::channel();
    let reader = thread::spawn(move || {
        for line in BufReader::new(stdout).lines() {
            let Ok(line) = line else { break };
            if send_line.send(line).is_err() {
                break;
            }
        }
    });
    send(
        &mut child,
        json!({
            "jsonrpc": "2.0", "id": 1, "method": "initialize",
            "params": {
                "protocolVersion": "2025-11-25",
                "capabilities": {},
                "clientInfo": {"name": "test", "version": "1"}
            }
        }),
    );
    assert!(result(&output, 1)["capabilities"]["tools"].is_object());
    send(
        &mut child,
        json!({"jsonrpc": "2.0", "method": "notifications/initialized"}),
    );
    (child, output, reader)
}

#[test]
fn validates_search_inputs_and_keeps_the_mcp_scope_fixed() {
    let scratch = tempfile::tempdir().unwrap();
    let repository = scratch.path().join("repo");
    std::fs::create_dir(&repository).unwrap();
    let missing_model = scratch.path().join("model-not-installed");
    let binary = env!("CARGO_BIN_EXE_cidx");
    let cli = Command::new(binary)
        .hermetic()
        .args(["search", " ", "--model-dir"])
        .arg(&missing_model)
        .output()
        .unwrap();
    assert!(!cli.status.success());
    let diagnostic = String::from_utf8(cli.stderr).unwrap();

    let (mut child, output, reader) = initialize(
        Command::new(binary)
            .hermetic()
            .args(["mcp", "--path"])
            .arg(&repository)
            .arg("--model-dir")
            .arg(&missing_model),
    );
    send(
        &mut child,
        json!({"jsonrpc": "2.0", "id": 2, "method": "tools/list"}),
    );
    let tools = result(&output, 2);
    let tools = tools["tools"].as_array().unwrap();
    for tool in tools {
        let writes = tool["name"] == "reindexFiles";
        assert_eq!(tool["annotations"]["readOnlyHint"], !writes, "{tool}");
    }

    send(
        &mut child,
        json!({
            "jsonrpc": "2.0", "id": 3, "method": "tools/call",
            "params": {"name": "search", "arguments": {"query": " "}}
        }),
    );
    let rejected = result(&output, 3);
    assert_eq!(rejected["isError"], true);
    let message = rejected["content"][0]["text"].as_str().unwrap();
    assert!(
        message.contains("search query must contain text"),
        "{message}"
    );
    assert!(diagnostic.contains(message), "{diagnostic}");

    std::fs::rename(&repository, scratch.path().join("moved")).unwrap();
    std::fs::create_dir(&repository).unwrap();
    send(
        &mut child,
        json!({
            "jsonrpc": "2.0", "id": 4, "method": "tools/call",
            "params": {"name": "search", "arguments": {"query": "parse source"}}
        }),
    );
    let rejected = result(&output, 4);
    assert_eq!(rejected["isError"], true);
    assert!(
        rejected["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("repository directory changed"),
        "{rejected}"
    );

    drop(child.0.stdin.take());
    assert_eq!(
        output.recv_timeout(Duration::from_secs(10)),
        Err(mpsc::RecvTimeoutError::Disconnected),
    );
    assert!(child.0.wait().unwrap().success());
    reader.join().unwrap();
}

#[test]
fn shares_search_option_validation_between_the_cli_and_both_mcp_tools() {
    let scratch = tempfile::tempdir().unwrap();
    let missing_model = scratch.path().join("model-not-installed");
    let binary = env!("CARGO_BIN_EXE_cidx");
    let cli = |flags: &[&str]| {
        let output = Command::new(binary)
            .hermetic()
            .args(["search", "parse source"])
            .args(flags)
            .arg("--model-dir")
            .arg(&missing_model)
            .output()
            .unwrap();
        assert!(!output.status.success(), "{flags:?}");
        String::from_utf8(output.stderr).unwrap()
    };
    let cases = [
        (
            &["--min-score", "3"][..],
            json!({"min_score": 3.0}),
            "minimum score must be between 0 and 2",
        ),
        (
            &["--min-score", "-0.5"][..],
            json!({"min_score": -0.5}),
            "minimum score must be between 0 and 2",
        ),
        (
            &["--top-n", "0"][..],
            json!({"limit": 0}),
            "search limit must be between 1 and 50",
        ),
        (
            &["--dir", "src,../x"][..],
            json!({"dir": ["src", "../x"]}),
            "directories must be relative",
        ),
        (
            &["--lang", "r s"][..],
            json!({"lang": ["r s"]}),
            "languages must be names",
        ),
        (
            &["--lang", "rust,r s"][..],
            json!({"lang": "rust,r s"}),
            "languages must be names",
        ),
        (
            &["--dir", "src,/abs"][..],
            json!({"dir": "src,/abs"}),
            "directories must be relative",
        ),
        (
            &["--since", "2024-01-01"][..],
            json!({"since": "2024-01-01"}),
            "the since option is not supported yet",
        ),
        (
            &["--changed-since", "yesterday"][..],
            json!({"changedSince": "yesterday"}),
            "changed_since must be a duration",
        ),
        (
            &["--include-skeleton"][..],
            json!({"includeSkeleton": true}),
            "the include_skeleton option is not supported yet",
        ),
        (
            &["--scope", "one,"][..],
            json!({"scope": ["one", ""]}),
            "invalid search scope",
        ),
    ];
    for (flags, _, message) in &cases {
        let diagnostic = cli(flags);
        assert!(diagnostic.contains(message), "{diagnostic}");
    }
    assert!(cli(&["--format", "compact", "--pretty"]).contains("cannot be used with"));
    let aliases = cli(&[
        "--limit", "5", "--json", "--lang", "rust,md", "--dir", "src",
    ]);
    assert!(!aliases.contains("unexpected argument"), "{aliases}");
    assert!(!aliases.contains("must be"), "{aliases}");
    for format in ["compact", "pretty", "json"] {
        let parsed = cli(&["--format", format, "--top-n", "50"]);
        assert!(!parsed.contains("invalid value"), "{parsed}");
        assert!(!parsed.contains("must be"), "{parsed}");
    }
    assert!(cli(&["--format", "table"]).contains("invalid value"));
    assert!(cli(&["--top-n", "51"]).contains("search limit must be between 1 and 50"));

    let (mut child, output, reader) = initialize(
        Command::new(binary)
            .hermetic()
            .args(["mcp", "--path"])
            .arg(scratch.path())
            .arg("--model-dir")
            .arg(&missing_model),
    );
    send(
        &mut child,
        json!({"jsonrpc": "2.0", "id": 2, "method": "tools/list"}),
    );
    let tools = result(&output, 2);
    let mut names: Vec<&str> = tools["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|tool| tool["name"].as_str().unwrap())
        .collect();
    names.sort_unstable();
    assert_eq!(
        names,
        [
            "batchSearch",
            "check",
            "drift",
            "findCallers",
            "findImplementors",
            "findReferences",
            "getCrossRepoEdges",
            "getDependencies",
            "getImporters",
            "health",
            "impact",
            "intent",
            "listRepositories",
            "reindexFiles",
            "search",
            "searchChanged",
            "status",
            "traceImportChain"
        ]
    );
    let search_tools = tools["tools"].as_array().unwrap().iter().filter(|tool| {
        ["search", "batchSearch", "searchChanged"].contains(&tool["name"].as_str().unwrap())
    });
    assert!(search_tools.clone().count() == 3);
    assert!(search_tools.into_iter().all(|tool| {
        tool["inputSchema"]["properties"]
            .as_object()
            .is_some_and(|properties| {
                properties.contains_key("limit")
                    && properties.contains_key("scope")
                    && !properties.contains_key("unknown")
            })
    }));
    let mut id = 3;
    let mut call = |name: &str, arguments: Value| {
        send(
            &mut child,
            json!({
                "jsonrpc": "2.0", "id": id, "method": "tools/call",
                "params": {"name": name, "arguments": arguments}
            }),
        );
        let reply = result(&output, id);
        id += 1;
        assert_eq!(reply["isError"], true, "{reply}");
        reply["content"][0]["text"].as_str().unwrap().to_owned()
    };
    for (_, options, message) in &cases {
        let mut search = options.clone();
        search["query"] = json!("parse source");
        assert!(call("search", search).contains(message));
        let mut batch = options.clone();
        batch["queries"] = json!(["parse source", "parse source"]);
        assert!(call("batchSearch", batch).contains(message));
    }
    for (name, mut arguments) in [
        ("search", json!({"query": "parse source"})),
        ("batchSearch", json!({"queries": ["parse source"]})),
    ] {
        arguments["includeSummary"] = json!(true);
        let accepted = call(name, arguments.clone());
        assert!(
            accepted.contains("could not load the embedding model"),
            "{accepted}"
        );
        arguments.as_object_mut().unwrap().remove("includeSummary");
        arguments["top"] = json!(5);
        assert!(call(name, arguments).contains("unknown search option top"));
    }
    assert!(
        call("searchChanged", json!({"query": "parse source"})).contains("requires changed_since")
    );
    let message = call(
        "searchChanged",
        json!({"changed_since": "7d", "query": "parse source"}),
    );
    assert!(
        message.contains("could not load the embedding model"),
        "{message}"
    );
    let unindexed = call("searchChanged", json!({"changed_since": "7d"}));
    assert!(unindexed.contains("no snapshot"), "{unindexed}");
    for paths in [json!([]), json!(["../outside.rs"]), json!(["/etc/passwd"])] {
        let message = call("reindexFiles", json!({ "paths": paths }));
        assert!(
            message.contains("between 1 and 50 paths") || message.contains("invalid path"),
            "{message}"
        );
    }
    for _ in 0..5 {
        let message = call("reindexFiles", json!({"paths": ["src/a.rs"]}));
        assert!(message.contains("Run cidx index first"), "{message}");
    }
    let limited = call("reindexFiles", json!({"paths": ["src/a.rs"]}));
    assert!(limited.contains("rate limit exceeded"), "{limited}");
    let too_many = vec!["q"; 11];
    for queries in [json!([]), json!(too_many), json!(["ok", " "])] {
        let message = call("batchSearch", json!({ "queries": queries }));
        assert!(
            message.contains("between 1 and 10 queries")
                || message.contains("search query must contain text"),
            "{message}"
        );
    }

    for (name, field, expected) in [
        ("status", "state", json!("not_indexed")),
        ("health", "connection_ok", json!(true)),
    ] {
        send(
            &mut child,
            json!({
                "jsonrpc": "2.0", "id": id, "method": "tools/call",
                "params": {"name": name, "arguments": {}}
            }),
        );
        let reply = result(&output, id);
        id += 1;
        assert_eq!(reply["isError"], false, "{reply}");
        assert_eq!(reply["structuredContent"][field], expected, "{reply}");
    }
    send(
        &mut child,
        json!({
            "jsonrpc": "2.0", "id": id, "method": "tools/call",
            "params": {"name": "check", "arguments": {"max_stale_files": 2}}
        }),
    );
    let reply = result(&output, id);
    assert_eq!(reply["structuredContent"]["passed"], false, "{reply}");

    drop(child.0.stdin.take());
    assert!(child.0.wait().unwrap().success());
    reader.join().unwrap();
}

#[test]
fn mcp_reports_a_failed_cache_verification_without_its_path() {
    let scratch = tempfile::tempdir().unwrap();
    let repository = scratch.path().join("repo");
    std::fs::create_dir(&repository).unwrap();
    let cached = scratch.path().join("data/models/embeddinggemma-2/1");
    std::fs::create_dir_all(&cached).unwrap();
    std::fs::write(
        cached.join(".verified"),
        json!({"files": [{
            "path": "weights",
            "size": 0,
            "sha256": "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        }]})
        .to_string(),
    )
    .unwrap();
    std::fs::write(cached.join("weights"), b"x").unwrap();

    let (mut child, output, reader) = initialize(
        Command::new(env!("CARGO_BIN_EXE_cidx"))
            .hermetic()
            .env("CIDX_DATA_DIR", scratch.path().join("data"))
            .args(["mcp", "--path"])
            .arg(&repository),
    );
    send(
        &mut child,
        json!({
            "jsonrpc": "2.0", "id": 2, "method": "tools/call",
            "params": {"name": "search", "arguments": {"query": "parse source"}}
        }),
    );
    let rejected = result(&output, 2);
    assert_eq!(rejected["isError"], true);
    let message = rejected["content"][0]["text"].as_str().unwrap();
    assert!(message.contains("size mismatch for weights"), "{message}");
    assert!(message.contains("run cidx model fetch"), "{message}");
    assert!(
        !message.contains(scratch.path().to_str().unwrap()),
        "{message}"
    );
    drop(child.0.stdin.take());
    assert!(child.0.wait().unwrap().success());
    reader.join().unwrap();
}

/// Flags, environment variables and the expected diagnostic.
type Case<'a> = (&'a [&'a str], &'a [(&'a str, &'a str)], &'a str);

fn cidx_with_models(data: &std::path::Path, env: &[(&str, &str)]) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_cidx"));
    command.hermetic().env("CIDX_DATA_DIR", data);
    command.envs(env.iter().copied());
    command
}

#[test]
fn cli_and_mcp_resolve_the_same_query_model_from_flags_and_environment() {
    let scratch = tempfile::tempdir().unwrap();
    let repository = scratch.path().join("repo");
    std::fs::create_dir(&repository).unwrap();
    let data = scratch.path().join("data");
    let light = "model embeddinggemma-2-qqi/v64k-e8-l6-1 is not installed";
    let cases: [Case; 4] = [
        (&["--model-level", "light"], &[], light),
        (&[], &[("CIDX_MODEL_LEVEL", "hybrid")], light),
        (
            &["--query-model", "other/2"],
            &[("CIDX_MODEL_LEVEL", "hybrid")],
            "model other/2 is not installed",
        ),
        (
            &[],
            &[("CIDX_QUERY_MODEL", "other/3")],
            "model other/3 is not installed",
        ),
    ];
    for (flags, env, expected) in cases {
        let cli = cidx_with_models(&data, env)
            .args(["search", "parse source", "--path"])
            .arg(&repository)
            .args(flags)
            .output()
            .unwrap();
        assert!(!cli.status.success());
        let diagnostic = String::from_utf8(cli.stderr).unwrap();
        assert!(
            diagnostic.contains(expected),
            "{flags:?} {env:?}: {diagnostic}"
        );

        let (mut child, output, reader) = initialize(
            cidx_with_models(&data, env)
                .args(["mcp", "--path"])
                .arg(&repository)
                .args(flags),
        );
        send(
            &mut child,
            json!({
                "jsonrpc": "2.0", "id": 2, "method": "tools/call",
                "params": {"name": "search", "arguments": {"query": "parse source"}}
            }),
        );
        let rejected = result(&output, 2);
        assert_eq!(rejected["isError"], true);
        let message = rejected["content"][0]["text"].as_str().unwrap();
        assert!(message.contains(expected), "{flags:?} {env:?}: {message}");
        assert!(!message.contains(data.to_str().unwrap()), "{message}");
        drop(child.0.stdin.take());
        assert!(child.0.wait().unwrap().success());
        reader.join().unwrap();
    }

    let listing = cidx_with_models(&data, &[("CIDX_INDEX_MODEL", "no-version")])
        .args(["search", "--changed-since", "7d", "--path"])
        .arg(&repository)
        .output()
        .unwrap();
    let diagnostic = String::from_utf8_lossy(&listing.stderr);
    assert!(!diagnostic.contains("CIDX_INDEX_MODEL"), "{diagnostic}");
    for command in ["search", "search-changed"] {
        let flagged = cidx_with_models(&data, &[])
            .args([command, "--changed-since", "7d", "--query-model", "other/1"])
            .arg("--path")
            .arg(&repository)
            .output()
            .unwrap();
        assert!(!flagged.status.success(), "{command}");
        let diagnostic = String::from_utf8_lossy(&flagged.stderr);
        assert!(
            diagnostic.contains("'--query-model' cannot be used with '--changed-since'"),
            "{command}: {diagnostic}"
        );
    }

    for command in ["search", "mcp"] {
        let invalid = cidx_with_models(&data, &[])
            .args([command, "--model-level", "tiny"])
            .output()
            .unwrap();
        assert!(!invalid.status.success());
        let query: &[&str] = if command == "search" { &["q"] } else { &[] };
        let invalid = cidx_with_models(&data, &[("CIDX_INDEX_MODEL", "no-version")])
            .arg(command)
            .args(query)
            .arg("--path")
            .arg(&repository)
            .stdin(Stdio::null())
            .output()
            .unwrap();
        assert!(!invalid.status.success());
        assert!(
            String::from_utf8_lossy(&invalid.stderr).contains("CIDX_INDEX_MODEL"),
            "{invalid:?}"
        );
    }
}

#[test]
fn mcp_config_pins_the_models_a_flag_or_variable_chose() {
    let scratch = tempfile::tempdir().unwrap();
    let repository = scratch.path().join("repo");
    std::fs::create_dir(&repository).unwrap();
    let data = scratch.path().join("data");
    let args = |flags: &[&str], env: &[(&str, &str)]| {
        let output = cidx_with_models(&data, env)
            .arg("mcp-config")
            .arg(&repository)
            .args(flags)
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        let config: Value = serde_json::from_slice(&output.stdout).unwrap();
        config["mcpServers"]["codeindex"]["args"].clone()
    };
    let root = repository.canonicalize().unwrap();
    let root = root.to_str().unwrap();
    assert_eq!(args(&[], &[]), json!(["mcp", "--path", root]));
    assert_eq!(
        args(&[], &[("CIDX_MODEL_LEVEL", "hybrid")]),
        json!([
            "mcp",
            "--path",
            root,
            "--index-model",
            "embeddinggemma-2/1",
            "--query-model",
            "embeddinggemma-2-qqi/v64k-e8-l6-1"
        ])
    );
    assert_eq!(
        args(&["--query-model", "other/1"], &[]),
        json!(["mcp", "--path", root, "--query-model", "other/1"])
    );
    let following = json!([
        "mcp",
        "--path",
        root,
        "--index-model",
        "other/2",
        "--query-model",
        "other/2"
    ]);
    assert_eq!(args(&[], &[("CIDX_INDEX_MODEL", "other/2")]), following);
    assert_eq!(
        args(
            &["--index-model", "other/2"],
            &[
                ("CIDX_QUERY_MODEL", "other/1"),
                ("CIDX_MODEL_LEVEL", "full")
            ]
        ),
        following
    );
}
