use std::path::Path;
use std::process::Command;

use serde_json::Value;

fn git(root: &Path, args: &[&str]) {
    let output = Command::new("git")
        .current_dir(root)
        .args([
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
    git(root, &["init", "--quiet"]);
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
        .args(["commits", "--limit", "2"])
        .arg(root)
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
    git(root, &["init", "--quiet"]);
    git(
        root,
        &["commit", "--quiet", "--allow-empty", "-m", "prepare index"],
    );
    std::fs::write(root.join("safe.rs"), "fn safe() {}\n").unwrap();
    let sample = format!("gh{}_{}", "p", "a".repeat(36));
    std::fs::write(
        root.join("excluded.rs"),
        format!("fn excluded() {{ let _ = \"{sample}\"; }}\n"),
    )
    .unwrap();
    let tokenizer =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/word-level-tokenizer.json");

    let output = Command::new(env!("CARGO_BIN_EXE_cidx"))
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
    assert_eq!(report["sources"]["files"][0]["path"], "safe.rs");
    assert_eq!(report["sources"]["files"].as_array().unwrap().len(), 1);
    assert_eq!(
        report["sources"]["skipped"][0]["reason"],
        "credential_content"
    );
    assert_eq!(report["files_with_chunks"], 1);
    assert_eq!(report["chunks"], 1);
    assert_eq!(report["document_tokens"], 8);
    assert_eq!(report["commit_subjects"], 1);
}
