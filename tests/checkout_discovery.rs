mod common;

use std::env;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use common::HermeticEnv;
use serde_json::Value;

const DB: &str = ".cidx-rust.db";

fn isolated(program: &str, directory: &Path) -> Command {
    let mut command = Command::new(program);
    command.hermetic();
    for (key, _) in env::vars_os() {
        if key.as_encoded_bytes().starts_with(b"GIT_") {
            command.env_remove(key);
        }
    }
    command
        .current_dir(directory)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1");
    command
}

fn succeeded(output: Output) -> Vec<u8> {
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    output.stdout
}

fn git(directory: &Path, args: &[&str]) {
    succeeded(
        isolated("git", directory)
            .args([
                "-c",
                "user.name=fixture",
                "-c",
                "user.email=fixture@example.invalid",
            ])
            .args(args)
            .output()
            .unwrap(),
    );
}

struct Fixture {
    scratch: tempfile::TempDir,
    main: PathBuf,
    linked: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        let scratch = tempfile::tempdir().unwrap();
        let root = scratch.path().canonicalize().unwrap();
        let main = root.join("main");
        let linked = root.join("linked");
        std::fs::create_dir_all(main.join("src")).unwrap();
        git(&main, &["init", "-q"]);
        std::fs::write(main.join("src/example.rs"), "fn example() {}\n").unwrap();
        git(&main, &["add", "src/example.rs"]);
        git(&main, &["commit", "-qm", "initial"]);
        git(&main, &["worktree", "add", "-q", "../linked"]);
        Self {
            scratch,
            main,
            linked,
        }
    }

    fn clone_repo(&self) -> PathBuf {
        let clone = self.main.with_file_name("clone");
        git(
            self.main.parent().unwrap(),
            &["clone", "-q", "main", "clone"],
        );
        clone
    }

    fn cidx(&self, directory: &Path, args: &[&str]) -> Value {
        let stdout = succeeded(
            isolated(env!("CARGO_BIN_EXE_cidx"), directory)
                .env("CIDX_DATA_DIR", self.scratch.path().join("cidx-data"))
                .args(args)
                .output()
                .unwrap(),
        );
        serde_json::from_slice(&stdout).unwrap()
    }

    fn config(&self, directory: &Path, args: &[&str]) -> Value {
        let mut command = vec!["config", "--json"];
        command.extend(args);
        self.cidx(directory, &command)
    }
}

#[test]
fn worktrees_and_clones_share_the_primary_database_but_keep_checkout_snapshots() {
    let fixture = Fixture::new();
    git(
        &fixture.main,
        &[
            "remote",
            "add",
            "origin",
            "https://github.com/team/repo.git",
        ],
    );
    let clone = fixture.clone_repo();
    git(
        &clone,
        &["remote", "set-url", "origin", "git@github.com:team/repo"],
    );
    let database = fixture.main.join(DB);
    fixture.cidx(&fixture.main, &["init"]);
    assert!(database.is_file());

    let connection = rusqlite::Connection::open(&database).unwrap();
    connection
        .execute(
            "INSERT INTO repositories (root, backend, fingerprint, dimensions)
             VALUES (?1, 'fixture', 'test', 2)",
            [fixture.main.to_str().unwrap()],
        )
        .unwrap();

    for checkout in [&fixture.main, &fixture.linked, &clone] {
        let nested = checkout.join("src");
        let config = fixture.config(&nested, &[]);
        assert_eq!(config["checkout_root"], checkout.to_str().unwrap());
        assert_eq!(config["database_path"]["value"], database.to_str().unwrap());
        let health = fixture.cidx(&nested, &["health"]);
        assert_eq!(health["connection_ok"], true);
        assert_eq!(health["indexed"], checkout == &fixture.main);
        assert!(health["schema_version"].is_number());
    }

    fixture.cidx(&fixture.linked, &["init"]);
    fixture.cidx(&clone, &["init"]);
    assert!(!fixture.linked.join(DB).exists());
    assert!(!clone.join(DB).exists());

    let db = database.to_str().unwrap();
    fixture.cidx(
        &fixture.main,
        &[
            "repo",
            "--db",
            db,
            "add",
            fixture.main.to_str().unwrap(),
            "--name",
            "example",
        ],
    );
    let status = fixture.cidx(
        &clone.join("src"),
        &["status", "--json", "--db", db, "--repo", "example"],
    );
    assert_eq!(status["root"], clone.to_str().unwrap());

    let override_path = fixture
        .scratch
        .path()
        .canonicalize()
        .unwrap()
        .join("override.db");
    let config = fixture.config(&clone, &["--db", override_path.to_str().unwrap()]);
    assert_eq!(
        config["database_path"]["value"],
        override_path.to_str().unwrap()
    );
    assert_eq!(config["database_path"]["source"], "--db");

    fixture.cidx(&clone, &["init", "--primary"]);
    assert!(clone.join(DB).is_file());
    assert!(database.is_file());
    assert_eq!(
        fixture.config(&fixture.linked, &[])["database_path"]["value"],
        clone.join(DB).to_str().unwrap()
    );
}

#[test]
fn generic_ssh_origins_preserve_account_and_path() {
    let fixture = Fixture::new();
    let configure_origin = |root: &Path, origin: &str| {
        git(root, &["config", "remote.origin.url", origin]);
    };
    let relative = "alice@example.invalid:team/repo.git";
    configure_origin(&fixture.main, relative);
    fixture.cidx(&fixture.main, &["init"]);

    let clone = fixture.clone_repo();
    for origin in [
        "bob@example.invalid:team/repo.git",
        "alice@example.invalid:/team/repo.git",
        "ssh://alice@example.invalid/team/repo.git",
        "https://example.invalid/team/repo.git",
    ] {
        configure_origin(&clone, origin);
        assert_eq!(
            fixture.config(&clone, &[])["database_path"]["value"],
            clone.join(DB).to_str().unwrap(),
            "{origin}"
        );
    }
    configure_origin(&clone, relative);
    assert_eq!(
        fixture.config(&clone, &[])["database_path"]["value"],
        fixture.main.join(DB).to_str().unwrap()
    );
}

#[test]
fn a_worktree_without_a_remote_and_its_local_clone_find_the_main_database() {
    let fixture = Fixture::new();
    fixture.cidx(&fixture.linked.join("src"), &["init"]);
    assert!(fixture.main.join(DB).is_file());
    assert!(!fixture.linked.join(DB).exists());
    assert!(!fixture.linked.join("src").join(DB).exists());

    let clone = fixture.clone_repo();
    fixture.cidx(&clone, &["init"]);
    assert!(!clone.join(DB).exists());
}

#[cfg(feature = "inference")]
#[test]
fn mcp_config_pins_the_checkout_from_a_subdirectory() {
    let fixture = Fixture::new();
    let config = fixture.cidx(&fixture.linked.join("src"), &["mcp-config"]);
    assert_eq!(
        config["mcpServers"]["codeindex"]["args"],
        serde_json::json!(["mcp", "--path", fixture.linked])
    );
}
