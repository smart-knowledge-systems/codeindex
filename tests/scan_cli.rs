mod common;

use common::HermeticEnv;

use std::fs;
use std::path::Path;
use std::process::Command;

use serde_json::Value;

fn write(root: &Path, relative: &str, bytes: impl AsRef<[u8]>) {
    let path = root.join(relative);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, bytes).unwrap();
}

#[test]
fn walks_and_scans_without_returning_credentials() {
    let scratch = tempfile::tempdir().unwrap();
    let root = scratch.path();
    write(root, ".gitignore", "/root-blocked.rs\n");
    write(
        root,
        ".indexignore",
        "!/root-blocked.rs\n!/target/\n!/nested/restored.rs\n!/.git/\n",
    );
    write(root, "nested/.gitignore", "*.rs\n!visible.rs\n");
    for path in [
        "root-blocked.rs",
        "nested/visible.rs",
        "nested/restored.rs",
        "nested/blocked.rs",
        "target/override.rs",
        "node_modules/soft-default.rs",
        ".git/never.rs",
        "other.txt",
    ] {
        write(root, path, "fn example() {}\n");
    }
    write(root, "main.PY", "print(42)\n");
    write(root, "README.md", "# Project notes\n");
    write(root, "Makefile", "all:\n\t@echo ok\n");

    write(root, ".env", "PASSWORD=example");
    for path in [".ssh/config", ".aws/config", "deploy/.kube/config"] {
        write(root, path, "Host example\n");
    }
    write(root, "binary.ts", b"\0\xff");
    write(root, "large.rs", vec![b'x'; 512 * 1024 + 1]);
    let sample = format!("gh{}_{}", "p", "a".repeat(36));
    write(root, "sensitive.js", format!("const KEY = \"{sample}\";\n"));
    #[cfg(unix)]
    std::os::unix::fs::symlink(root.join("root-blocked.rs"), root.join("link.rs")).unwrap();

    let output = Command::new(env!("CARGO_BIN_EXE_cidx"))
        .hermetic()
        .arg("scan")
        .current_dir(root)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8(output.stdout).unwrap();
    assert!(!stdout.contains(&sample));
    assert!(output.stderr.is_empty());
    let report: Value = serde_json::from_str(&stdout).unwrap();
    let files: Vec<_> = report["files"]
        .as_array()
        .unwrap()
        .iter()
        .map(|file| file["path"].as_str().unwrap().replace('\\', "/"))
        .collect();
    assert_eq!(
        files,
        [
            "Makefile",
            "README.md",
            "main.PY",
            "nested/restored.rs",
            "nested/visible.rs",
            "root-blocked.rs",
            "target/override.rs"
        ]
    );
    assert_eq!(
        report["skipped"],
        serde_json::json!([
            {"path": ".aws", "reason": "credential_filename"},
            {"path": ".env", "reason": "credential_filename"},
            {"path": ".ssh", "reason": "credential_filename"},
            {"path": "binary.ts", "reason": "binary_or_invalid_utf8"},
            {"path": "deploy/.kube", "reason": "credential_filename"},
            {"path": "large.rs", "reason": "too_large"},
            {"path": "sensitive.js", "reason": "credential_content", "rules": ["github-token"]}
        ])
    );

    let administrative_root = Command::new(env!("CARGO_BIN_EXE_cidx"))
        .hermetic()
        .arg("scan")
        .arg(root.join(".git"))
        .output()
        .unwrap();
    assert!(!administrative_root.status.success());
    assert!(administrative_root.stdout.is_empty());
}
