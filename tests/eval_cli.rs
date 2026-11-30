use std::{fs, process::Command};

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
