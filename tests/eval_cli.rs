mod common;

use common::HermeticEnv;

use std::{fs, path::Path, process::Command};

use serde_json::{Value, json};

#[test]
fn offline_scores_rankings_and_fails_incomplete_coverage_unless_allowed() {
    let scratch = tempfile::tempdir().unwrap();
    let dataset = scratch.path().join("dataset.json");
    let results = scratch.path().join("results.json");
    let corpus = json!({"repo": "fixture", "revision": "1234567890abcdef1234567890abcdef12345678"});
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
    let score = |run: &Value, extra: &[&str]| {
        fs::write(&results, run.to_string()).unwrap();
        Command::new(env!("CARGO_BIN_EXE_cidx"))
            .hermetic()
            .args(["eval", "--dataset"])
            .arg(&dataset)
            .arg("--results")
            .arg(&results)
            .args(["--k", "1,2"])
            .args(extra)
            .output()
            .unwrap()
    };
    let strict = score(&run, &[]);
    assert!(!strict.status.success());
    assert!(String::from_utf8_lossy(&strict.stderr).contains("--allow-partial"));
    let output = score(&run, &["--allow-partial"]);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(output.stdout, strict.stdout);
    assert!(String::from_utf8_lossy(&output.stderr).contains("PARTIAL INDEX"));
    let report: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(
        report["index"],
        json!({"indexed_files": 3, "eligible_files": null, "unindexed_eligible_files": []})
    );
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

    run.as_object_mut().unwrap().remove("indexed_files");
    let unknown = score(&run, &[]);
    assert!(!unknown.status.success());
    let report: Value = serde_json::from_slice(&unknown.stdout).unwrap();
    assert_eq!(report["overall"]["coverage"]["status"], "unknown");
    run["indexed_files"] = json!(["a.rs", "b.rs", "missing.rs", "other.rs"]);
    assert!(score(&run, &[]).status.success());

    run["queries"].as_array_mut().unwrap().pop();
    let output = score(&run, &[]);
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
fn live_eval_requires_the_checkout_at_the_labeled_commit_id() {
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
            .hermetic()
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
    let abbreviated = live(&head[..12]);
    assert!(abbreviated.contains("requires a corpus"), "{abbreviated}");
    let current = live(&head);
    assert!(
        !current.contains("checked out at") && !current.contains("uncommitted"),
        "{current}"
    );
    fs::write(corpus.join("untracked.rs"), "fn untracked() {}").unwrap();
    let dirty = live(&head);
    assert!(dirty.contains("uncommitted or untracked"), "{dirty}");
}
