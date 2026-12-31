mod common;

use common::HermeticEnv;

use std::{
    fs,
    path::Path,
    process::{Command, Output},
};

use serde_json::{Value, json};

fn references(root: &Path, extra: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_cidx"))
        .hermetic()
        .args(["references", "save", "--file", "a.ts", "--path"])
        .arg(root)
        .args(extra)
        .output()
        .unwrap()
}

fn report(output: &Output) -> Value {
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    serde_json::from_slice(&output.stdout).unwrap()
}

fn project() -> tempfile::TempDir {
    let project = tempfile::tempdir().unwrap();
    fs::write(
        project.path().join("a.ts"),
        "export function save(x: number) {}\n",
    )
    .unwrap();
    fs::write(
        project.path().join("b.ts"),
        "import { save as keep } from './a';\n  keep(1);\n",
    )
    .unwrap();
    project
}

/// A language server that sends fixed answers: one of its own requests, then the responses to
/// `initialize`, `textDocument/references` and `shutdown`.
#[cfg(unix)]
fn fake_tsc(directory: &Path, root: &Path) -> std::path::PathBuf {
    use std::os::unix::fs::PermissionsExt;

    let uri = format!(
        "file://{}",
        fs::canonicalize(root).unwrap().join("b.ts").display()
    );
    let location = |line: u32, column: u32| json!({"uri": uri, "range": {"start": {"line": line, "character": column}}});
    let messages = [
        json!({"jsonrpc": "2.0", "id": "register", "method": "client/registerCapability"}),
        json!({"jsonrpc": "2.0", "id": 1, "result": {"capabilities": {}}}),
        json!({"jsonrpc": "2.0", "id": 2, "result": [location(1, 2), location(0, 9)]}),
        json!({"jsonrpc": "2.0", "id": 3, "result": null}),
    ];
    let output: String = messages
        .iter()
        .map(|message| {
            let body = message.to_string();
            format!("Content-Length: {}\r\n\r\n{body}", body.len())
        })
        .collect();
    let answers = directory.join("answers");
    fs::write(&answers, output).unwrap();
    let script = directory.join("tsc");
    fs::write(
        &script,
        format!("#!/bin/sh\ncat '{}'\ncat >/dev/null\n", answers.display()),
    )
    .unwrap();
    fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();
    script
}

#[cfg(unix)]
#[test]
fn references_reports_each_use_with_its_source_line() {
    let project = project();
    let server = tempfile::tempdir().unwrap();
    let tsc = fake_tsc(server.path(), project.path());

    let output = references(
        project.path(),
        &["--tsc", tsc.to_str().unwrap(), "--limit", "1"],
    );

    assert_eq!(
        report(&output),
        json!({
            "symbol": "save",
            "declarations": [{"path": "a.ts", "line": 1}],
            "references": [{
                "path": "b.ts",
                "line": 1,
                "column": 10,
                "declaration_line": 1,
                "text": "import { save as keep } from './a';",
            }],
            "total": 2,
            "truncated": true,
            "unsearched_files": 0,
        })
    );
}

#[cfg(unix)]
#[test]
fn references_names_the_required_compiler_when_the_server_does_not_answer() {
    let project = project();

    let output = references(project.path(), &["--tsc", "/usr/bin/false"]);

    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("TypeScript 7 or later"), "{stderr}");
}

/// Run with `CIDX_TEST_TSC=/path/to/tsc cargo test --test references_cli -- --ignored`.
#[test]
#[ignore = "needs a TypeScript 7 compiler"]
fn references_follow_an_import_alias_into_another_project_with_a_real_compiler() {
    let tsc = std::env::var("CIDX_TEST_TSC").expect("CIDX_TEST_TSC names a TypeScript 7 tsc");
    let project = project();
    fs::write(
        project.path().join("tsconfig.json"),
        r#"{"files":["a.ts","b.ts","c.ts"]}"#,
    )
    .unwrap();
    fs::create_dir(project.path().join("app")).unwrap();
    fs::write(project.path().join("app/tsconfig.json"), "{}").unwrap();
    fs::write(
        project.path().join("app/d.ts"),
        "import { save } from '../a';\nsave(2);\n",
    )
    .unwrap();
    fs::write(project.path().join("c.ts"), "function save() {}\nsave();\n").unwrap();

    let found = report(&references(project.path(), &["--tsc", &tsc]));

    let uses: Vec<_> = found["references"]
        .as_array()
        .unwrap()
        .iter()
        .map(|reference| {
            (
                reference["path"].as_str().unwrap(),
                reference["line"].as_u64().unwrap(),
            )
        })
        .collect();
    assert_eq!(uses, [("app/d.ts", 2), ("b.ts", 1), ("b.ts", 2)]);
}
