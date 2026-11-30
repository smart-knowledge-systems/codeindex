use std::{fs, path::Path, process::Command};

use serde_json::{Value, json};

#[test]
fn offline_scores_rankings_and_reports_partial_coverage() {
    let scratch = tempfile::tempdir().unwrap();
    let dataset = scratch.path().join("dataset.json");
    let results = scratch.path().join("results.json");
    let corpus = json!({"repo": "fixture", "revision": "1234567"});
    fs::write(
        &dataset,
        json!({
            "corpus": corpus,
            "queries": [
                {"id": "natural", "query": "edit a file", "kind": "nl", "expected_files": ["a.rs", "missing.rs"], "rationale": "fixture"},
                {"id": "symbol", "query": "EditFile", "kind": "ident", "expected_files": ["b.rs"], "rationale": "fixture"}
            ]
        }).to_string(),
    ).unwrap();
    let mut run = json!({
        "corpus": corpus,
        "indexed_files": ["a.rs", "b.rs", "other.rs"],
        "queries": [
            {"id": "symbol", "ranked_paths": ["other.rs", "other.rs", "b.rs"], "latency_ms": 80},
            {"id": "natural", "ranked_paths": ["a.rs"], "latency_ms": 20}
        ]
    });
    let score = || {
        fs::write(&results, run.to_string()).unwrap();
        Command::new(env!("CARGO_BIN_EXE_cidx"))
            .args(["eval", "--dataset"])
            .arg(&dataset)
            .arg("--results")
            .arg(&results)
            .args(["--k", "1,2"])
            .output()
            .unwrap()
    };
    let output = score();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(String::from_utf8_lossy(&output.stderr).contains("PARTIAL INDEX"));
    let report: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(report["overall"]["coverage"]["status"], "partial");
    assert_eq!(
        report["overall"]["coverage"]["missing_files"],
        json!(["missing.rs"])
    );
    assert_eq!(report["nl"]["at_k"]["1"]["recall"], 0.5);
    assert_eq!(report["ident"]["at_k"]["2"]["recall"], 1.0);
    assert_eq!(report["ident"]["mrr_at_10"], 0.5);
    assert_eq!(report["ident"]["latency"]["cold_ms"], 80.0);
    assert_eq!(report["nl"]["latency"]["warm_p95_ms"], 20.0);

    run["queries"].as_array_mut().unwrap().pop();
    fs::write(&results, run.to_string()).unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_cidx"))
        .args(["eval", "--dataset"])
        .arg(&dataset)
        .arg("--results")
        .arg(&results)
        .output()
        .unwrap();
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("missing result"));
}

fn git(root: &Path, args: &[&str]) -> String {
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
    String::from_utf8(output.stdout).unwrap().trim().to_owned()
}

#[test]
fn live_eval_requires_the_checkout_at_the_labeled_revision() {
    let scratch = tempfile::tempdir().unwrap();
    let corpus = scratch.path().join("corpus");
    fs::create_dir(&corpus).unwrap();
    git(&corpus, &["init", "--quiet", "--template="]);
    git(
        &corpus,
        &["commit", "--quiet", "--allow-empty", "-m", "labeled"],
    );
    let labeled = git(&corpus, &["rev-parse", "HEAD"]);
    git(
        &corpus,
        &["commit", "--quiet", "--allow-empty", "-m", "later"],
    );
    let head = git(&corpus, &["rev-parse", "HEAD"]);
    let dataset = scratch.path().join("dataset.json");
    let live = |revision: &str| {
        fs::write(
            &dataset,
            json!({
                "corpus": {"repo": "fixture", "revision": revision},
                "queries": [{"id": "q", "query": "edit a file", "kind": "nl", "expected_files": ["a.rs"], "rationale": "fixture"}]
            })
            .to_string(),
        )
        .unwrap();
        let output = Command::new(env!("CARGO_BIN_EXE_cidx"))
            .args(["eval", "--dataset"])
            .arg(&dataset)
            .arg("--path")
            .arg(&corpus)
            .arg("--db")
            .arg(scratch.path().join("missing.db"))
            .output()
            .unwrap();
        assert!(!output.status.success());
        String::from_utf8(output.stderr).unwrap()
    };

    let stale = live(&labeled);
    assert!(stale.contains(&format!("checked out at {head}")), "{stale}");
    let unknown = live("deadbeef");
    assert!(unknown.contains("unknown or ambiguous"), "{unknown}");
    let prefix = live(&head[..12]);
    assert!(
        !prefix.contains("checked out at") && !prefix.contains("unknown or ambiguous"),
        "{prefix}"
    );
}
