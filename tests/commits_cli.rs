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
fn distinguishes_an_unborn_repository_from_an_invalid_root() {
    let directory = tempfile::tempdir().unwrap();
    let run = || {
        Command::new(env!("CARGO_BIN_EXE_cidx"))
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
