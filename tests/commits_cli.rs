mod common;

use common::HermeticEnv;

use std::path::Path;
use std::process::Command;

use serde_json::Value;

fn git(root: &Path, args: &[&str]) {
    let output = Command::new("git")
        .current_dir(root)
        .env_clear()
        .env("PATH", std::env::var_os("PATH").unwrap_or_default())
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", root.join("fixture.gitconfig"))
        .args([
            "-c",
            "commit.gpgsign=false",
            "-c",
            "user.name=cidx fixture",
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

#[test]
fn commit_subjects_are_redacted_before_cli_output() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    git(root, &["init", "--quiet", "--template="]);
    let sample = format!("gh{}_{}", "p", "a".repeat(36));
    let subject = format!("café: rotate {sample}; see runbook");
    git(
        root,
        &["commit", "--quiet", "--allow-empty", "-m", "fix: keep this"],
    );
    git(
        root,
        &["commit", "--quiet", "--allow-empty", "-m", &subject],
    );

    let output = Command::new(env!("CARGO_BIN_EXE_cidx"))
        .hermetic()
        .args(["commits", "--limit", "2"])
        .arg(root)
        .env("GIT_DIR", root.join("unrelated-git-directory"))
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(output.stderr.is_empty());
    let stdout = String::from_utf8(output.stdout).unwrap();
    assert!(!stdout.contains(&sample));
    let report: Value = serde_json::from_str(&stdout).unwrap();
    assert_eq!(report.as_array().unwrap().len(), 2);
    assert_eq!(report[0]["subject"], "café: rotate [REDACTED]; see runbook");
    assert_eq!(report[1]["subject"], "fix: keep this");
    assert!(
        report[0]["hash"]
            .as_str()
            .is_some_and(|hash| hash.len() >= 40)
    );
}

#[test]
fn dry_run_chunks_only_sources_that_pass_secret_scanning() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    git(root, &["init", "--quiet", "--template="]);
    git(
        root,
        &["commit", "--quiet", "--allow-empty", "-m", "prepare index"],
    );
    std::fs::write(root.join("safe.rs"), "fn safe() {}\n").unwrap();
    std::fs::write(root.join("app.PY"), "def app():\n    pass\n").unwrap();
    std::fs::write(root.join("README.md"), "# Guide\n").unwrap();
    std::fs::write(root.join("Makefile"), "build:\n\tcargo build\n").unwrap();
    let sample = format!("gh{}_{}", "p", "a".repeat(36));
    std::fs::write(root.join("excluded.py"), format!("key = \"{sample}\"\n")).unwrap();
    let tokenizer =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/word-level-tokenizer.json");

    let output = Command::new(env!("CARGO_BIN_EXE_cidx"))
        .hermetic()
        .args(["index", "--dry-run", "--tokenizer"])
        .arg(tokenizer)
        .arg(root)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let report: Value = serde_json::from_slice(&output.stdout).unwrap();
    let files: Vec<_> = report["sources"]["files"]
        .as_array()
        .unwrap()
        .iter()
        .map(|file| file["path"].as_str().unwrap())
        .collect();
    assert_eq!(files, ["Makefile", "README.md", "app.PY", "safe.rs"]);
    assert_eq!(
        report["sources"]["skipped"][0]["reason"],
        "credential_content"
    );
    assert_eq!(report["sources"]["skipped"][0]["path"], "excluded.py");
    assert_eq!(report["files_with_chunks"], 4);
    assert_eq!(report["chunks"], 4);
    assert_eq!(report["document_tokens"], 31);
    assert_eq!(report["commit_subjects"], 1);
}

#[test]
fn distinguishes_an_unborn_repository_from_an_invalid_root() {
    let directory = tempfile::tempdir().unwrap();
    let run = || {
        Command::new(env!("CARGO_BIN_EXE_cidx"))
            .hermetic()
            .arg("commits")
            .arg(directory.path())
            .env(
                "GIT_CEILING_DIRECTORIES",
                directory.path().parent().unwrap(),
            )
            .output()
            .unwrap()
    };
    let invalid = run();
    assert!(!invalid.status.success());
    assert!(invalid.stdout.is_empty());

    git(directory.path(), &["init", "--quiet", "--template="]);
    let empty = run();
    assert!(
        empty.status.success(),
        "{}",
        String::from_utf8_lossy(&empty.stderr)
    );
    assert_eq!(
        serde_json::from_slice::<Value>(&empty.stdout).unwrap(),
        serde_json::json!([])
    );
}
