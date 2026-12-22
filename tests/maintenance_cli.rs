mod common;

use common::HermeticEnv;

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
    command.hermetic();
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
    // The fixture writes rows without the summaries an index write records, which only warns.
    assert!(String::from_utf8_lossy(&check.stdout).contains("[warn] summaries"));

    std::fs::write(fixture.repository.join("a.rs"), "fn changed() {}\n").unwrap();
    std::fs::write(fixture.repository.join("c.rs"), "fn c() {}\n").unwrap();
    let report = json(&fixture.run("status", &["--json"]));
    assert_eq!(report["state"], "stale");
    assert_eq!(report["working_tree"]["changed"], 1);
    assert_eq!(report["working_tree"]["added"], 1);
    let text = String::from_utf8(fixture.run("status", &[]).stdout).unwrap();
    assert!(text.contains("State: Stale"), "{text}");
    let warned = fixture.run("check", &["--skip-model"]);
    assert!(warned.status.success());
    assert!(String::from_utf8_lossy(&warned.stdout).contains("[warn] freshness"));
    assert!(
        !fixture
            .run("check", &["--skip-model", "--max-stale-files", "0"])
            .status
            .success()
    );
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
    assert_eq!(health["schema_version"], 10);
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
fn registers_a_shared_index_exports_one_snapshot_and_requires_force_to_purge() {
    let fixture = Fixture::new();
    let root = fixture.repository.to_str().unwrap();
    let db = fixture.db.to_str().unwrap();
    let run = |args: &[&str]| {
        let mut command = vec!["repo", "--db", db];
        command.extend_from_slice(args);
        cidx(&command)
    };
    let nested = fixture.repository.join("src");
    std::fs::create_dir(&nested).unwrap();
    let rejected = run(&["add", nested.to_str().unwrap(), "--name", "nested"]);
    assert!(!rejected.status.success());
    assert!(String::from_utf8_lossy(&rejected.stderr).contains("worktree top level"));
    let entry = json(&run(&["add", root, "--name", "fixture"]));
    assert_eq!(entry["name"], "fixture");
    assert_eq!(entry["root"], root);
    assert_eq!(json(&run(&["status", "fixture"]))["indexed"], false);

    fixture.store(
        &[("a.rs", "fn a() {}\n"), ("b.md", "# private marker\n")],
        "rules",
    );
    let status = json(&run(&["status", "fixture"]));
    assert_eq!(status["indexed_files"], 2);
    assert_eq!(
        status["revision"],
        git(&fixture.repository, &["rev-parse", "HEAD"])
    );
    assert_eq!(
        json(&cidx(&[
            "status", "--repo", "fixture", "--db", db, "--json"
        ]))["repo"],
        "fixture"
    );

    let manifest = json(&fixture.run("manifest", &[]));
    assert_eq!(
        manifest["indexed"]["files"]["paths"],
        serde_json::json!(["a.rs", "b.md"])
    );

    let destination = fixture._scratch.path().join("portable.db");
    let out = destination.to_str().unwrap();
    let export = || {
        fixture.run(
            "export",
            &["--out", out, "--exclude", "*.md", "--redact-commits"],
        )
    };
    assert_eq!(json(&export())["files"], 1);
    assert!(!export().status.success());
    let portable = rusqlite::Connection::open(&destination).unwrap();
    let row: (String, i64) = portable
        .query_row("SELECT key, length(embedding) FROM embeddings", [], |row| {
            Ok((row.get(0)?, row.get(1)?))
        })
        .unwrap();
    assert_eq!(row, ("a.rs".to_owned(), 0));
    let revision: Option<String> = portable
        .query_row("SELECT revision FROM files", [], |row| row.get(0))
        .unwrap();
    assert_eq!(revision, None);
    let second_export = fixture._scratch.path().join("second-export.db");
    let refused = cidx(&[
        "export",
        root,
        "--db",
        out,
        "--out",
        second_export.to_str().unwrap(),
        "--include-embeddings",
    ]);
    assert!(!refused.status.success());
    let stderr = String::from_utf8_lossy(&refused.stderr);
    assert!(
        stderr.contains("source snapshot has redacted embeddings"),
        "{stderr}"
    );
    assert!(!second_export.exists());

    assert!(!run(&["purge", "fixture"]).status.success());
    assert!(run(&["remove", "fixture"]).status.success());
    assert_eq!(json(&run(&["list"])), serde_json::json!([]));
    assert!(!run(&["purge", "fixture", "--force"]).status.success());
    assert_eq!(json(&fixture.run("health", &[]))["files"], 2);
    assert!(run(&["add", root, "--name", "fixture"]).status.success());
    assert!(run(&["purge", "fixture", "--force"]).status.success());
    assert_eq!(
        json(&fixture.run("status", &["--json"]))["state"],
        "not_indexed"
    );
}

#[cfg(feature = "inference")]
#[test]
fn changed_search_merges_registered_roots_with_a_global_result_limit() {
    let fixture = Fixture::new();
    let other = Fixture::new();
    fixture.store(&[("a.rs", "fn a() {}\n")], "rules");
    let db = fixture.db.to_str().unwrap();
    let project = fixture.repository.to_str().unwrap();
    let remote = other.repository.to_str().unwrap();
    for (path, name) in [(project, "first"), (remote, "second")] {
        assert!(
            cidx(&["repo", "add", path, "--db", db, "--name", name])
                .status
                .success()
        );
    }
    let conn = rusqlite::Connection::open(&fixture.db).unwrap();
    conn.execute(
        "INSERT INTO repositories (root, backend, fingerprint, dimensions, rules_sha256)
         VALUES (?1, 'fixture', 'one', 2, 'rules')",
        [remote],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO files (root, path, sha256, chunks, indexed_at)
         VALUES (?1, 'a.rs', 'file', 1, 2000)",
        [remote],
    )
    .unwrap();
    conn.execute("UPDATE repositories SET summaries = 1", [])
        .unwrap();
    for (root, summary) in [(project, "Project summary."), (remote, "Remote summary.")] {
        conn.execute(
            "INSERT INTO directories (root, path, summary) VALUES (?1, '.', ?2)",
            [root, summary],
        )
        .unwrap();
    }
    let changed = |scope, limit| {
        cidx(&[
            "search-changed",
            "--path",
            project,
            "--db",
            db,
            "--scope",
            scope,
            "--changed-since",
            "1970-01-01",
            "--limit",
            limit,
            "--include-summary",
        ])
    };
    let limited = json(&changed("all", "1"));
    assert_eq!(limited["files"][0]["repo"], "second", "{limited}");
    assert_eq!(limited["files"][0]["in_project"], false);
    assert_eq!(limited["truncated"], true);
    assert_eq!(
        limited["summaries"],
        serde_json::json!({"second:.": "Remote summary."})
    );
    let all = json(&changed("all", "10"));
    assert_eq!(all["files"].as_array().unwrap().len(), 2);
    assert_eq!(all["files"][1]["in_project"], true);
    assert_eq!(
        all["summaries"],
        serde_json::json!({
            "first:.": "Project summary.",
            "second:.": "Remote summary."
        })
    );
    let named = json(&changed("first", "10"));
    assert_eq!(named["files"][0]["repo"], "first", "{named}");
    assert_eq!(named["files"][0]["in_project"], true);
    conn.execute(
        "UPDATE repositories SET fingerprint = 'mixed' WHERE root = ?1",
        [remote],
    )
    .unwrap();
    let refused = changed("first,second", "10");
    assert!(!refused.status.success());
    let stderr = String::from_utf8_lossy(&refused.stderr);
    assert!(
        stderr.contains("repository 'second' uses a different embedding model"),
        "{stderr}"
    );
    conn.execute("DELETE FROM repository_registry WHERE name = 'first'", [])
        .unwrap();
    conn.execute(
        "UPDATE repository_registry SET name = 'REPO' WHERE name = 'second'",
        [],
    )
    .unwrap();
    let all = json(&changed("all", "10"));
    assert!(
        all["scope_note"]
            .as_str()
            .unwrap()
            .contains("skips the current project")
    );
    assert_eq!(all["files"][0]["repo"], "REPO");
    let project = json(&changed("project", "10"));
    assert_eq!(project["files"][0]["repo"], "project");
    assert!(project.get("scope_note").is_none());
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
    let omitted = json(&fixture.run("prune", &["--all-roots", "--json"]));
    assert_eq!(omitted["skipped_unregistered"], 3);
    let omitted = fixture.run("prune", &["--all-roots"]);
    assert!(String::from_utf8_lossy(&omitted.stdout).contains("--include-unregistered"));

    let planned = json(&fixture.run(
        "prune",
        &[
            "--all-roots",
            "--include-unregistered",
            "--dry-run",
            "--json",
        ],
    ));
    assert_eq!(planned["dry_run"], true);
    assert_eq!(planned["roots"], serde_json::json!([gone]));
    assert_eq!(planned["unreachable"], serde_json::json!([unmounted]));

    let db = fixture.db.to_str().unwrap();
    let named = json(&cidx(&["prune", gone, "--db", db, "--json"]));
    assert_eq!(named["roots"], serde_json::json!([gone]), "{named}");
    let rejected = fixture.run("prune", &["--all-roots", "--include-unregistered"]);
    assert!(!rejected.status.success());
    assert!(String::from_utf8_lossy(&rejected.stderr).contains("requires --force"));
    let clean = fixture.run(
        "prune",
        &[
            "--all-roots",
            "--include-unregistered",
            "--include-other-hosts",
            "--force",
        ],
    );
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
fn prune_requires_force_to_delete_another_hosts_snapshot() {
    let fixture = Fixture::new();
    fixture.store(&[("a.rs", "fn a() {}\n")], "rules");
    let gone = fixture.repository.with_file_name("remote");
    let gone = gone.to_str().unwrap();
    let db = rusqlite::Connection::open(&fixture.db).unwrap();
    db.execute(
        "INSERT INTO repositories (root, backend, fingerprint, dimensions)
         VALUES (?1, 'fixture', 'one', 2)",
        [gone],
    )
    .unwrap();
    db.execute(
        "INSERT INTO repository_registry (name, root, host, added_at)
         VALUES ('remote', ?1, 'other-host', 1)",
        [gone],
    )
    .unwrap();
    let db_path = fixture.db.to_str().unwrap();
    let skipped = cidx(&["prune", gone, "--db", db_path]);
    assert!(skipped.status.success());
    assert!(String::from_utf8_lossy(&skipped.stdout).contains("owned by host other-host"));
    let skipped = json(&cidx(&["prune", gone, "--db", db_path, "--json"]));
    assert_eq!(skipped["skipped_other_host"], "other-host");
    assert_eq!(skipped["roots"], serde_json::json!([]));

    let skipped = json(&fixture.run("prune", &["--all-roots", "--json"]));
    assert_eq!(skipped["skipped_other_hosts"], 1);
    let skipped = fixture.run("prune", &["--all-roots"]);
    assert!(
        String::from_utf8_lossy(&skipped.stdout).contains("Skipped 1 root owned by another host")
    );

    let root = fixture.repository.to_str().unwrap();
    let add = cidx(&["repo", "add", root, "--db", db_path, "--name", "local"]);
    assert!(
        add.status.success(),
        "{}",
        String::from_utf8_lossy(&add.stderr)
    );
    let local_gone = fixture.repository.with_file_name("local");
    let local_gone = local_gone.to_str().unwrap();
    db.execute(
        "INSERT INTO repositories (root, backend, fingerprint, dimensions)
         VALUES (?1, 'fixture', 'one', 2)",
        [local_gone],
    )
    .unwrap();
    db.execute(
        "UPDATE repository_registry SET root = ?1 WHERE name = 'local'",
        [local_gone],
    )
    .unwrap();

    let prune = |extra: &[&str]| {
        let mut args = vec!["--all-roots", "--include-other-hosts", "--json"];
        args.extend_from_slice(extra);
        fixture.run("prune", &args)
    };
    let rejected = prune(&[]);
    assert!(!rejected.status.success());
    assert!(String::from_utf8_lossy(&rejected.stderr).contains("requires --force"));
    assert_eq!(
        json(&prune(&["--dry-run"]))["roots"],
        serde_json::json!([local_gone, gone])
    );
    assert_eq!(
        json(&prune(&["--force"]))["roots"],
        serde_json::json!([local_gone, gone])
    );
    assert_eq!(json(&prune(&["--dry-run"]))["roots"], serde_json::json!([]));
    let remaining: String = db
        .query_row("SELECT root FROM repository_registry", [], |row| row.get(0))
        .unwrap();
    assert_eq!(remaining, local_gone);
    let count: i64 = db
        .query_row("SELECT count(*) FROM repository_registry", [], |row| {
            row.get(0)
        })
        .unwrap();
    assert_eq!(count, 1);
}

#[test]
fn remove_and_purge_require_matching_host_scope() {
    for (subcommand, flags, keeps_snapshot) in [
        ("remove", &[][..], true),
        ("purge", &["--force"][..], false),
    ] {
        let fixture = Fixture::new();
        fixture.store(&[("a.rs", "fn a() {}\n")], "rules");
        let db_path = fixture.db.to_str().unwrap();
        let root = fixture.repository.to_str().unwrap();
        let add = cidx(&["repo", "add", root, "--db", db_path, "--name", "fixture"]);
        assert!(
            add.status.success(),
            "{}",
            String::from_utf8_lossy(&add.stderr)
        );

        let mut args = vec!["repo", subcommand, "fixture", "--db", db_path];
        args.extend_from_slice(flags);
        let with_other_host = [&args[..], &["--other-host"]].concat();
        let rejected = cidx(&with_other_host);
        assert!(!rejected.status.success(), "{subcommand}");
        let diagnostic = String::from_utf8_lossy(&rejected.stderr);
        assert!(
            diagnostic.contains(&format!("repo {subcommand} fixture")),
            "{diagnostic}"
        );

        let db = rusqlite::Connection::open(&fixture.db).unwrap();
        db.execute(
            "UPDATE repository_registry SET host = 'abcdef1234567890' WHERE name = 'fixture'",
            [],
        )
        .unwrap();
        let rejected = cidx(&args);
        assert!(!rejected.status.success(), "{subcommand}");
        let diagnostic = String::from_utf8_lossy(&rejected.stderr);
        assert!(
            diagnostic.contains("host abcdef123456") && diagnostic.contains("--other-host"),
            "{diagnostic}"
        );

        let removed = cidx(&with_other_host);
        assert!(
            removed.status.success(),
            "{}",
            String::from_utf8_lossy(&removed.stderr)
        );
        assert_eq!(
            json(&removed),
            serde_json::json!({"name": "fixture", "root": root, "host_prefix": "abcdef123456"})
        );
        assert!(
            !db.query_row(
                "SELECT EXISTS(SELECT 1 FROM repository_registry)",
                [],
                |row| row.get::<_, bool>(0)
            )
            .unwrap()
        );
        assert_eq!(
            db.query_row("SELECT EXISTS(SELECT 1 FROM repositories)", [], |row| row
                .get::<_, bool>(
                0
            ))
            .unwrap(),
            keeps_snapshot
        );
    }
}

fn hook_check(fixture: &Fixture) -> Value {
    let doctor = json(&fixture.run("doctor", &["--json"]));
    doctor["checks"]
        .as_array()
        .unwrap()
        .iter()
        .find(|check| check["check"] == "hook")
        .unwrap()
        .clone()
}

#[test]
fn installs_and_removes_a_post_commit_hook() {
    let fixture = Fixture::new();
    let hook = fixture.repository.join(".git/hooks/post-commit");
    let installed = json(&fixture.run("install-hook", &[]));
    assert_eq!(installed["action"], "created");
    let script = std::fs::read_to_string(&hook).unwrap();
    assert!(script.contains("update \"$top\" '--db'"), "{script}");
    assert!(script.contains("--commit \"$commit\""), "{script}");
    assert!(script.trim_end().ends_with('&'), "{script}");
    assert_eq!(hook_check(&fixture)["passed"], true);

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = || std::fs::metadata(&hook).unwrap().permissions().mode() & 0o777;
        std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o644)).unwrap();
        let check = hook_check(&fixture);
        assert_eq!(check["passed"], false);
        assert!(
            check["message"]
                .as_str()
                .unwrap()
                .contains("not executable")
        );
        let repaired = json(&fixture.run("install-hook", &[]));
        assert_eq!(repaired["action"], "updated");
        assert_eq!(mode(), 0o755);
    }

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

    // A cidx hook with lines a user appended is theirs now.
    std::fs::remove_file(&hook).unwrap();
    fixture.run("install-hook", &[]);
    let edited = std::fs::read_to_string(&hook).unwrap() + "echo mine\n";
    std::fs::write(&hook, &edited).unwrap();
    assert!(!fixture.run("install-hook", &[]).status.success());
    assert!(
        !cidx(&["uninstall-hook", fixture.repository.to_str().unwrap()])
            .status
            .success()
    );
    assert_eq!(std::fs::read_to_string(&hook).unwrap(), edited);
}

#[test]
fn leaves_hooks_routed_through_core_hooks_path_to_their_owner() {
    let fixture = Fixture::new();
    let hook = fixture.repository.join(".git/hooks/post-commit");
    assert_eq!(json(&fixture.run("install-hook", &[]))["action"], "created");
    git(
        &fixture.repository,
        &["config", "core.hooksPath", "managed-hooks"],
    );
    let managed = fixture.run("install-hook", &[]);
    assert!(!managed.status.success());
    let message = String::from_utf8_lossy(&managed.stderr);
    assert!(message.contains("core.hooksPath"), "{message}");
    assert!(message.contains("update \"$top\""), "{message}");

    let check = hook_check(&fixture);
    assert_eq!(check["passed"], false);
    assert!(
        check["message"]
            .as_str()
            .unwrap()
            .contains("Git does not run the cidx hook"),
        "{check}"
    );
    let removed = cidx(&["uninstall-hook", fixture.repository.to_str().unwrap()]);
    assert_eq!(json(&removed)["action"], "removed");
    assert!(!hook.exists());
}

/// Commits in `worktree` and returns what the hook's background update wrote to the log. The
/// log is a FIFO, so reading it to the end waits for the update to exit.
#[cfg(unix)]
fn commit_and_read_hook_log(worktree: &Path, name: &str) -> String {
    let log = git(
        worktree,
        &[
            "rev-parse",
            "--path-format=absolute",
            "--git-path",
            "cidx-post-commit.log",
        ],
    );
    let status = Command::new("mkfifo").arg(&log).status().unwrap();
    assert!(status.success());
    let (sender, receiver) = std::sync::mpsc::channel();
    let reader = std::thread::spawn(move || {
        let _ = sender.send(std::fs::read_to_string(&log).unwrap());
    });
    std::fs::write(worktree.join(name), "fn changed() {}\n").unwrap();
    git(worktree, &["add", name]);
    git(worktree, &["commit", "-qm", name]);
    let output = receiver
        .recv_timeout(std::time::Duration::from_secs(60))
        .expect("the hook's update should exit");
    reader.join().unwrap();
    output
}

#[cfg(unix)]
#[test]
fn runs_the_installed_hook_for_the_worktree_that_commits() {
    let fixture = Fixture::new();
    assert_eq!(json(&fixture.run("install-hook", &[]))["action"], "created");
    let output = commit_and_read_hook_log(&fixture.repository, "a.rs");
    assert!(output.starts_with("cidx: "), "{output}");

    let linked = fixture.repository.with_file_name("linked");
    git(
        &fixture.repository,
        &["worktree", "add", "-q", linked.to_str().unwrap()],
    );
    let output = commit_and_read_hook_log(&linked, "b.rs");
    assert!(output.starts_with("cidx: "), "{output}");
    let main_log = fixture.repository.join(".git/cidx-post-commit.log");
    let linked_log = fixture
        .repository
        .join(".git/worktrees/linked/cidx-post-commit.log");
    assert!(main_log.exists() && linked_log.exists());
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
