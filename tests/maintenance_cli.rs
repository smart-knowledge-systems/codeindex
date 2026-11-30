use std::{
    path::{Path, PathBuf},
    process::{Command, Output},
};

use serde_json::Value;
use sha2::{Digest, Sha256};

/// Git variables that would point a command at another repository, such as a caller's hook.
const GIT_LOCATION_VARIABLES: &[&str] = &[
    "GIT_DIR",
    "GIT_WORK_TREE",
    "GIT_INDEX_FILE",
    "GIT_COMMON_DIR",
    "GIT_OBJECT_DIRECTORY",
    "GIT_CONFIG",
    "GIT_CONFIG_PARAMETERS",
];

/// Keeps the developer's global and system Git configuration, such as hooks, templates or
/// `core.hooksPath`, out of the scratch repositories.
fn isolate(command: &mut Command) -> &mut Command {
    for name in GIT_LOCATION_VARIABLES {
        command.env_remove(name);
    }
    command
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
}

fn git(repository: &Path, args: &[&str]) -> String {
    let output = isolate(&mut Command::new("git"))
        .arg("-C")
        .arg(repository)
        .args([
            "-c",
            "user.name=fixture",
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

fn cidx(args: &[&str]) -> Output {
    isolate(&mut Command::new(env!("CARGO_BIN_EXE_cidx")))
        .env("CIDX_DATA_DIR", "/nonexistent/cidx-test-data")
        .args(args)
        .output()
        .unwrap()
}

fn json(output: &Output) -> Value {
    serde_json::from_slice(&output.stdout).unwrap_or_else(|error| {
        panic!(
            "{error}: {}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        )
    })
}

fn sha256(text: &str) -> String {
    format!("{:x}", Sha256::digest(text.as_bytes()))
}

struct Fixture {
    _scratch: tempfile::TempDir,
    repository: PathBuf,
    db: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        let scratch = tempfile::tempdir().unwrap();
        std::fs::create_dir(scratch.path().join("repo")).unwrap();
        let repository = scratch.path().join("repo").canonicalize().unwrap();
        git(&repository, &["init", "-q"]);
        std::fs::write(repository.join("a.rs"), "fn a() {}\n").unwrap();
        std::fs::write(repository.join("b.md"), "# B\n").unwrap();
        git(&repository, &["add", "."]);
        git(&repository, &["commit", "-qm", "initial"]);
        let db = scratch.path().join("index.db");
        Self {
            _scratch: scratch,
            repository,
            db,
        }
    }

    fn run(&self, command: &str, extra: &[&str]) -> Output {
        let mut args = vec![
            command,
            self.repository.to_str().unwrap(),
            "--db",
            self.db.to_str().unwrap(),
        ];
        args.extend_from_slice(extra);
        cidx(&args)
    }

    /// Stores a snapshot of `files` as if `cidx index` had written them with these rules.
    fn store(&self, files: &[(&str, &str)], rules_sha256: &str) {
        assert!(
            cidx(&["init", "--db", self.db.to_str().unwrap()])
                .status
                .success()
        );
        let connection = rusqlite::Connection::open(&self.db).unwrap();
        let root = self.repository.to_str().unwrap();
        let head = git(&self.repository, &["rev-parse", "HEAD"]);
        connection.execute("DELETE FROM repositories", []).unwrap();
        connection
            .execute(
                "INSERT INTO repositories (root, backend, fingerprint, dimensions, lexical,
                     revision, rules, rules_sha256, eligible_files, indexed_files, indexed_at,
                     updated_at, max_tokens, chunker_version)
                 VALUES (?1, 'fixture', 'one', 2, 1, ?2, '{}', ?3, ?4, ?4, 1000, 1000, 2048, 1)",
                rusqlite::params![root, head, rules_sha256, files.len() as i64],
            )
            .unwrap();
        for (path, content) in files {
            connection
                .execute(
                    "INSERT INTO files (root, path, sha256, chunks, indexed_at, revision)
                     VALUES (?1, ?2, ?3, 1, 1000, ?4)",
                    rusqlite::params![root, path, sha256(content), head],
                )
                .unwrap();
            connection
                .execute(
                    "INSERT INTO embeddings (root, kind, key, ordinal, title, start_line,
                         end_line, content, embedding)
                     VALUES (?1, 'chunk', ?2, 0, ?2, 1, 1, ?3, x'0000803f00000000')",
                    rusqlite::params![root, path, content],
                )
                .unwrap();
        }
    }
}

#[test]
fn reports_status_and_fails_checks_until_the_index_is_current() {
    let fixture = Fixture::new();
    let missing = fixture.run("status", &["--json"]);
    assert!(missing.status.success());
    let report = json(&missing);
    assert_eq!(report["state"], "not_indexed");
    assert!(report["schema_version"].is_null());
    assert!(!fixture.db.exists(), "status must not create an index");

    let check = fixture.run("check", &["--json", "--skip-model"]);
    assert!(!check.status.success());
    let report = json(&check);
    assert_eq!(report["passed"], false);
    assert_eq!(report["results"][0]["policy"], "indexed");
    assert_eq!(report["results"][0]["outcome"], "fail");

    let files = [("a.rs", "fn a() {}\n"), ("b.md", "# B\n")];
    fixture.store(&files, "outdated-rules");
    let report = json(&fixture.run("status", &["--json"]));
    assert_eq!(report["state"], "stale");
    let tree = &report["working_tree"];
    assert_eq!(tree["rules_changed"], true);
    let rules = tree["rules_sha256"].as_str().unwrap().to_owned();

    fixture.store(&files, &rules);
    let report = json(&fixture.run("status", &["--json"]));
    assert_eq!(report["state"], "current", "{report}");
    assert_eq!(report["revision_matches_head"], true);
    assert_eq!(report["counts"]["files"], 2);
    assert_eq!(report["coverage"]["indexed_at"], "1970-01-01T00:00:01.000Z");
    let check = fixture.run("check", &["--skip-model"]);
    assert!(
        check.status.success(),
        "{}",
        String::from_utf8_lossy(&check.stdout)
    );
    assert!(String::from_utf8_lossy(&check.stdout).contains("[ok] freshness"));

    std::fs::write(fixture.repository.join("a.rs"), "fn changed() {}\n").unwrap();
    std::fs::write(fixture.repository.join("c.rs"), "fn c() {}\n").unwrap();
    let report = json(&fixture.run("status", &["--json"]));
    assert_eq!(report["state"], "stale");
    assert_eq!(report["working_tree"]["changed"], 1);
    assert_eq!(report["working_tree"]["added"], 1);
    let text = String::from_utf8(fixture.run("status", &[]).stdout).unwrap();
    assert!(text.contains("State: Stale"), "{text}");
    assert!(
        !fixture
            .run("check", &["--skip-model", "--max-stale-files", "1"])
            .status
            .success()
    );
    assert!(
        fixture
            .run("check", &["--skip-model", "--max-stale-files", "2"])
            .status
            .success()
    );

    let health = json(&fixture.run("health", &[]));
    assert_eq!(health["connection_ok"], true);
    assert_eq!(health["schema_version"], 4);
    assert_eq!(health["files"], 2);

    // A partial snapshot fails coverage even when the working tree matches it.
    std::fs::remove_file(fixture.repository.join("c.rs")).unwrap();
    std::fs::write(fixture.repository.join("a.rs"), "fn a() {}\n").unwrap();
    let connection = rusqlite::Connection::open(&fixture.db).unwrap();
    connection
        .execute("UPDATE repositories SET eligible_files = 261", [])
        .unwrap();
    let report = json(&fixture.run("check", &["--json", "--skip-model"]));
    assert_eq!(report["results"][2]["policy"], "coverage");
    assert_eq!(report["results"][2]["outcome"], "fail");
    assert!(
        report["results"][2]["message"]
            .as_str()
            .unwrap()
            .contains("2 of 261")
    );
}

#[test]
fn prunes_only_the_selected_root_unless_all_roots_are_named() {
    let fixture = Fixture::new();
    fixture.store(&[("a.rs", "fn a() {}\n")], "rules");
    let gone = fixture.repository.with_file_name("gone");
    let gone = gone.to_str().unwrap();
    let unmounted = "/nonexistent/cidx-volume/repo";
    let connection = rusqlite::Connection::open(&fixture.db).unwrap();
    for root in [gone, unmounted] {
        connection
            .execute(
                "INSERT INTO repositories (root, backend, fingerprint, dimensions)
                 VALUES (?1, 'fixture', 'one', 2)",
                [root],
            )
            .unwrap();
    }
    let own = json(&fixture.run("prune", &["--dry-run", "--json"]));
    assert_eq!(own["roots"], serde_json::json!([]), "{own}");

    let planned = json(&fixture.run("prune", &["--all-roots", "--dry-run", "--json"]));
    assert_eq!(planned["dry_run"], true);
    assert_eq!(planned["roots"], serde_json::json!([gone]));
    assert_eq!(planned["unreachable"], serde_json::json!([unmounted]));

    let db = fixture.db.to_str().unwrap();
    let named = json(&cidx(&["prune", gone, "--db", db, "--json"]));
    assert_eq!(named["roots"], serde_json::json!([gone]), "{named}");
    let clean = fixture.run("prune", &["--all-roots"]);
    let text = String::from_utf8_lossy(&clean.stdout);
    assert!(text.starts_with("Nothing to prune.\n"), "{text}");
    assert!(text.contains(unmounted), "{text}");
    let remaining: i64 = connection
        .query_row("SELECT count(*) FROM repositories", [], |row| row.get(0))
        .unwrap();
    assert_eq!(remaining, 2);

    let empty = tempfile::tempdir().unwrap();
    let missing_index = empty.path().join("absent.db");
    let refused = cidx(&["prune", ".", "--db", missing_index.to_str().unwrap()]);
    assert!(!refused.status.success());
    assert!(!missing_index.exists());
}

#[test]
fn installs_and_removes_a_post_commit_hook() {
    let fixture = Fixture::new();
    let hook = fixture.repository.join(".git/hooks/post-commit");
    let installed = json(&fixture.run("install-hook", &[]));
    assert_eq!(installed["action"], "created");
    let script = std::fs::read_to_string(&hook).unwrap();
    assert!(script.contains("update"), "{script}");
    assert!(script.contains("'--db'"), "{script}");
    assert!(script.contains("--commit \"$commit\""), "{script}");
    assert!(script.trim_end().ends_with('&'), "{script}");
    let doctor = json(&fixture.run("doctor", &["--json"]));
    let hook_check = doctor["checks"]
        .as_array()
        .unwrap()
        .iter()
        .find(|check| check["check"] == "hook")
        .unwrap();
    assert_eq!(hook_check["passed"], true, "{doctor}");

    let removed = cidx(&["uninstall-hook", fixture.repository.to_str().unwrap()]);
    assert_eq!(json(&removed)["action"], "removed");
    assert!(!hook.exists());

    std::fs::write(&hook, "#!/bin/sh\necho mine\n").unwrap();
    let refused = fixture.run("install-hook", &[]);
    assert!(!refused.status.success());
    assert!(String::from_utf8_lossy(&refused.stderr).contains("--force"));
    assert_eq!(
        json(&fixture.run("install-hook", &["--force"]))["action"],
        "replaced"
    );
    let restored = cidx(&["uninstall-hook", fixture.repository.to_str().unwrap()]);
    assert_eq!(json(&restored)["action"], "restored");
    assert_eq!(
        std::fs::read_to_string(&hook).unwrap(),
        "#!/bin/sh\necho mine\n"
    );

    git(
        &fixture.repository,
        &["config", "core.hooksPath", "managed-hooks"],
    );
    let managed = fixture.run("install-hook", &[]);
    assert!(!managed.status.success());
    let message = String::from_utf8_lossy(&managed.stderr);
    assert!(message.contains("core.hooksPath"), "{message}");
    assert!(message.contains("update"), "{message}");
}

#[test]
fn doctor_reports_each_missing_requirement() {
    let fixture = Fixture::new();
    let output = fixture.run("doctor", &["--json"]);
    assert!(!output.status.success());
    let report = json(&output);
    let checks: Vec<(&str, bool)> = report["checks"]
        .as_array()
        .unwrap()
        .iter()
        .map(|check| {
            (
                check["check"].as_str().unwrap(),
                check["passed"].as_bool().unwrap(),
            )
        })
        .collect();
    assert_eq!(checks[0], ("git", true));
    assert!(checks.contains(&("database", false)));
    assert!(checks.contains(&("snapshot", false)));
    assert!(checks.contains(&("hook", false)));
}

#[cfg(not(feature = "inference"))]
#[test]
fn update_needs_an_embedding_build() {
    let fixture = Fixture::new();
    let output = fixture.run("update", &[]);
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("--features mlx or inference"));
}

#[cfg(feature = "inference")]
#[test]
fn update_refuses_unsafe_paths_and_a_missing_snapshot_before_loading_a_model() {
    let fixture = Fixture::new();
    let missing_model = fixture.repository.join("no-model");
    let model = missing_model.to_str().unwrap();
    let escaped = fixture.run(
        "update",
        &["--model-dir", model, "--files", "../outside.rs"],
    );
    assert!(!escaped.status.success());
    assert!(String::from_utf8_lossy(&escaped.stderr).contains("invalid path"));
    let unindexed = fixture.run("update", &["--model-dir", model]);
    assert!(!unindexed.status.success());
    let message = String::from_utf8_lossy(&unindexed.stderr);
    assert!(message.contains("Run cidx index first"), "{message}");
}
