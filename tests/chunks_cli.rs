mod common;

use common::HermeticEnv;

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use serde_json::Value;

fn fixture(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures")
        .join(name)
}

fn chunks(args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_cidx"))
        .hermetic()
        .arg("chunks")
        .arg(fixture("chunks.rs"))
        .args(args)
        .output()
        .unwrap()
}

#[test]
fn chunk_report_identifies_tokenizer_and_counts_continuation_context() {
    let tokenizer = fixture("word-level-tokenizer.json");
    let output = chunks(&[
        "--tokenizer",
        tokenizer.to_str().unwrap(),
        "--max-tokens",
        "20",
    ]);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let report: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(
        report["tokenizer_sha256"],
        "584bad4ba4748f8d46479908315c00c31627ba7f5f6a94c2e340cdb0d54ae8bb"
    );
    assert_eq!(report["has_syntax_errors"], false);
    let source = include_str!("fixtures/chunks.rs").trim_end();
    let windows = report["chunks"].as_array().unwrap();
    assert!(windows.len() > 1);
    let mut next = 0;
    for (index, window) in windows.iter().enumerate() {
        let end = window["end_byte"].as_u64().unwrap() as usize;
        assert_eq!(window["start_byte"], next);
        assert_eq!(window["declaration_start_byte"], 0);
        assert!(window.get("heading_level").is_none());
        let title = if index == 0 {
            "work"
        } else {
            "pub fn work() -> u32"
        };
        assert_eq!(window["document_title"], title);
        let tokens =
            source[next..end].split_whitespace().count() + title.split_whitespace().count() + 4; // BOS, title:, |, text:
        assert_eq!(window["tokens"], tokens);
        assert!(tokens <= 20);
        next = end;
    }
    assert_eq!(next, source.len());
}

#[test]
fn rejects_conflicting_tokenizer_sources_and_oversized_budget() {
    let tokenizer = fixture("word-level-tokenizer.json");
    let path = tokenizer.to_str().unwrap();
    let conflict = chunks(&["--tokenizer", path, "--model-dir", "."]);
    assert_eq!(conflict.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&conflict.stderr).contains("cannot be used with"));

    let oversized = chunks(&["--tokenizer", path, "--max-tokens", "2049"]);
    assert_eq!(oversized.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&oversized.stderr).contains("2049"));
}

#[test]
fn chunks_extensionless_text_at_line_boundaries_with_file_context() {
    let scratch = tempfile::tempdir().unwrap();
    let file = scratch.path().join("Makefile");
    let first = "build: café\n";
    let second = "\tprintf 🌊\n";
    std::fs::write(&file, format!("{first}{second}")).unwrap();

    let output = Command::new(env!("CARGO_BIN_EXE_cidx"))
        .hermetic()
        .arg("chunks")
        .arg(file)
        .arg("--tokenizer")
        .arg(fixture("word-level-tokenizer.json"))
        .args(["--max-tokens", "8"])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let report: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(report["has_syntax_errors"], false);
    let chunks = report["chunks"].as_array().unwrap();
    assert_eq!(chunks.len(), 2);
    let ranges = [(0, first.len()), (first.len(), first.len() + second.len())];
    for (index, (chunk, (start, end))) in chunks.iter().zip(ranges).enumerate() {
        assert_eq!(chunk["kind"], "text");
        assert!(chunk.get("declaration_start_byte").is_none());
        assert_eq!(chunk["document_title"], "Makefile");
        assert_eq!(chunk["start_byte"], start);
        assert_eq!(chunk["end_byte"], end);
        assert_eq!(chunk["start_line"], index + 1);
        assert_eq!(chunk["end_line"], index + 1);
        assert_eq!(chunk["tokens"], 7);
    }
}
