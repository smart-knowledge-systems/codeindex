//! `cidx runtime` and the MLX runtime resolution that commands share. Each command is its own
//! process, so each resolves a runtime afresh. Reporting commands hash candidates without
//! loading them, so a stub runtime whose constructor writes a marker shows whether one was
//! opened.

mod common;

use common::HermeticEnv;

use std::{
    fs,
    path::{Path, PathBuf},
    process::{Command, Output},
};

use serde_json::Value;
use tempfile::TempDir;

const PACKAGE: [&str; 2] = ["mlx", "mlx-c-0.8.0-1"];

/// cidx with no inherited configuration, so no runtime override, writing only to `data`.
fn cidx(data: &Path) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_cidx"));
    command.hermetic().env("CIDX_DATA_DIR", data);
    command
}

fn json(output: &Output) -> Value {
    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    serde_json::from_slice(&output.stdout).unwrap()
}

fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

fn installed(data: &Path) -> PathBuf {
    data.join("runtimes").join(PACKAGE[0]).join(PACKAGE[1])
}

#[test]
fn verify_fails_without_a_cached_runtime() {
    let data = TempDir::new().unwrap();
    let verify = cidx(data.path())
        .args(["runtime", "verify"])
        .output()
        .unwrap();
    assert!(!verify.status.success());
    assert!(stderr(&verify).contains("Run cidx runtime fetch first"));
}

#[test]
fn remove_deletes_an_installed_package_and_refuses_one_that_is_not() {
    let data = TempDir::new().unwrap();
    let package = installed(data.path());
    fs::create_dir_all(&package).unwrap();
    fs::write(package.join("libmlxc.dylib"), b"synthetic").unwrap();
    let removed = json(
        &cidx(data.path())
            .args(["runtime", "remove", PACKAGE[1]])
            .output()
            .unwrap(),
    );
    assert_eq!(removed["removed"], true);
    assert_eq!(removed["path"], package.to_str().unwrap());
    assert!(!package.exists());
    assert!(package.parent().unwrap().is_dir());

    let again = cidx(data.path())
        .args(["runtime", "remove", PACKAGE[1]])
        .output()
        .unwrap();
    assert!(!again.status.success());
    assert!(
        stderr(&again).contains("is not installed"),
        "{}",
        stderr(&again)
    );
    let stage = package.parent().unwrap().join(".fetch-interrupted");
    fs::create_dir_all(&stage).unwrap();
    fs::write(stage.join("libmlx.dylib"), b"partial").unwrap();
    let staged = json(
        &cidx(data.path())
            .args(["runtime", "remove", "--staged"])
            .output()
            .unwrap(),
    );
    assert_eq!(
        staged["removed"],
        serde_json::json!([stage.to_str().unwrap()])
    );
    assert!(!stage.exists());
    let nothing = json(
        &cidx(data.path())
            .args(["runtime", "remove", "--staged"])
            .output()
            .unwrap(),
    );
    assert_eq!(nothing["removed"], serde_json::json!([]));
    let both = cidx(data.path())
        .args(["runtime", "remove", PACKAGE[1], "--staged"])
        .output()
        .unwrap();
    assert!(!both.status.success());

    let escape = cidx(data.path())
        .args(["runtime", "remove", ".."])
        .output()
        .unwrap();
    assert!(!escape.status.success());
    assert!(stderr(&escape).contains("invalid name or version"));
    assert!(data.path().join("runtimes").is_dir());
}

#[cfg(not(feature = "mlx"))]
#[test]
fn fetch_refuses_in_a_build_without_mlx() {
    let data = TempDir::new().unwrap();
    let fetch = cidx(data.path())
        .args([
            "runtime",
            "fetch",
            "--base-url",
            "http://127.0.0.1:9/runtimes",
        ])
        .output()
        .unwrap();
    assert!(!fetch.status.success());
    assert!(
        stderr(&fetch).contains("built without mlx"),
        "{}",
        stderr(&fetch)
    );
    assert!(!data.path().join("runtimes").exists());
}

#[cfg(feature = "mlx")]
mod resolution {
    use std::{
        ffi::OsStr,
        io::{BufRead, BufReader, Write},
        net::{SocketAddr, TcpListener, TcpStream},
        thread::{self, JoinHandle},
        time::Duration,
    };

    use super::*;

    /// Serves every file below a root at its relative path, as a static host would.
    struct Server {
        addr: SocketAddr,
        worker: Option<JoinHandle<()>>,
    }

    impl Server {
        fn serve_dir(root: &Path) -> Self {
            let mut routes = Vec::new();
            let mut pending = vec![root.to_path_buf()];
            while let Some(dir) = pending.pop() {
                for entry in fs::read_dir(dir).unwrap() {
                    let path = entry.unwrap().path();
                    if path.is_dir() {
                        pending.push(path);
                    } else {
                        let relative = path.strip_prefix(root).unwrap().to_str().unwrap();
                        routes.push((format!("/{relative}"), fs::read(&path).unwrap()));
                    }
                }
            }
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let addr = listener.local_addr().unwrap();
            let worker = thread::spawn(move || {
                for stream in listener.incoming() {
                    let mut stream = stream.unwrap();
                    stream
                        .set_read_timeout(Some(Duration::from_secs(5)))
                        .unwrap();
                    let mut request = BufReader::new(&mut stream);
                    let mut line = String::new();
                    if request.read_line(&mut line).unwrap() == 0 {
                        return;
                    }
                    let target = line.split_whitespace().nth(1).unwrap().to_owned();
                    loop {
                        line.clear();
                        if request.read_line(&mut line).unwrap() == 0 || line == "\r\n" {
                            break;
                        }
                    }
                    match routes.iter().find(|(path, _)| *path == target) {
                        Some((_, body)) => {
                            write!(
                                stream,
                                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                                body.len()
                            )
                            .unwrap();
                            stream.write_all(body).unwrap();
                        }
                        None => stream
                            .write_all(
                                b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                            )
                            .unwrap(),
                    }
                }
            });
            Self {
                addr,
                worker: Some(worker),
            }
        }

        fn url(&self, path: &str) -> String {
            format!("http://{}/{path}", self.addr)
        }
    }

    impl Drop for Server {
        fn drop(&mut self) {
            let _ = TcpStream::connect(self.addr);
            self.worker.take().unwrap().join().unwrap();
        }
    }

    /// Every license `cidx runtime package` requires, from the repository and synthetic text.
    fn license_flags(scratch: &Path) -> Vec<String> {
        let packaging = Path::new(env!("CARGO_MANIFEST_DIR")).join("packaging/mlx-runtime");
        let shipped_by_ollama = [
            "LICENSE-mlx",
            "LICENSE-mlx-c",
            "LICENSE-metal-cpp.txt",
            "LICENSE-fmt",
            "LICENSE-json.txt",
        ];
        let mut flags = Vec::new();
        for name in shipped_by_ollama {
            let path = scratch.join(name);
            fs::write(&path, format!("{name} text\n")).unwrap();
            flags.push(format!("--file={name}={}", path.display()));
        }
        for entry in fs::read_dir(packaging).unwrap() {
            let path = entry.unwrap().path();
            let name = path.file_name().unwrap().to_str().unwrap().to_owned();
            if name.starts_with("LICENSE-") {
                flags.push(format!("--file={name}={}", path.display()));
            }
        }
        flags
    }

    /// A runtime directory whose `libmlxc` writes `opened` beside itself when anything loads it.
    fn stub_runtime(root: &Path, name: &str) -> PathBuf {
        let dir = root.join(name);
        fs::create_dir_all(&dir).unwrap();
        let source = dir.join("stub.c");
        fs::write(
            &source,
            format!(
                "#include <stdio.h>\n\
                 __attribute__((constructor)) static void opened(void) {{\n\
                   FILE *f = fopen({:?}, \"w\"); if (f) fclose(f);\n\
                 }}\n\
                 int mlx_version(void *s) {{ (void)s; return 0; }}\n",
                dir.join("opened").to_str().unwrap()
            ),
        )
        .unwrap();
        let status = Command::new("cc")
            .args(["-dynamiclib", "-o"])
            .arg(dir.join("libmlxc.dylib"))
            .arg(&source)
            .status()
            .expect("cc builds the stub runtime");
        assert!(status.success());
        fs::write(dir.join("libmlx.dylib"), b"synthetic libmlx").unwrap();
        fs::write(dir.join("mlx.metallib"), b"synthetic metallib").unwrap();
        dir
    }

    fn opened(dir: &Path) -> bool {
        dir.join("opened").exists()
    }

    fn status(data: &Path, env: &[(&str, &OsStr)]) -> (Value, String) {
        let output = cidx(data)
            .args(["runtime", "status"])
            .envs(env.iter().copied())
            .output()
            .unwrap();
        (json(&output)["runtime"].clone(), stderr(&output))
    }

    fn error(report: &Value) -> &str {
        report["error"]
            .as_str()
            .unwrap_or_else(|| panic!("{report}"))
    }

    fn skipped(report: &Value) -> Vec<&str> {
        report["skipped"]
            .as_array()
            .map(|notes| notes.iter().map(|note| note.as_str().unwrap()).collect())
            .unwrap_or_default()
    }

    #[test]
    fn status_hashes_candidates_without_loading_and_skips_those_that_differ() {
        let data = TempDir::new().unwrap();
        let scratch = TempDir::new().unwrap();
        let empty = TempDir::new().unwrap();
        let empty = empty.path().as_os_str();

        let (nothing, _) = status(data.path(), &[("GEMLET_MLX_DIR", empty)]);
        assert_eq!(nothing["value"], Value::Null);
        assert_eq!(nothing["loaded"], false);
        assert!(error(&nothing).contains("none found in"));
        assert!(error(&nothing).ends_with("Run cidx runtime fetch to install one"));

        let differing = stub_runtime(scratch.path(), "ollama");
        let package = installed(data.path());
        fs::create_dir_all(package.parent().unwrap()).unwrap();
        let data_stub = stub_runtime(package.parent().unwrap(), PACKAGE[1]);
        assert_eq!(data_stub, package);
        let (both, _) = status(data.path(), &[("GEMLET_MLX_DIR", differing.as_os_str())]);
        let notes = skipped(&both);
        assert_eq!(notes.len(), 2, "{both}");
        assert!(
            notes[0].starts_with(
                "the MLX runtime in GEMLET_MLX_DIR differs from the tested one, so cidx skipped it without loading it"
            ),
            "{}",
            notes[0]
        );
        assert!(notes[1].starts_with("cidx's MLX runtime package differs from the tested one"));
        assert!(
            notes[1]
                .ends_with("remove it with cidx runtime remove mlx-c-0.8.0-1 and fetch it again")
        );
        assert!(error(&both).contains("libmlxc.dylib has SHA-256"));
        assert!(!opened(&differing) && !opened(&package));

        let (cidx_dir_only, _) = status(data.path(), &[("CIDX_MLX_DIR", empty)]);
        assert!(
            error(&cidx_dir_only).contains("CIDX_MLX_DIR is set, so cidx tried only"),
            "{cidx_dir_only}"
        );
        assert!(error(&cidx_dir_only).contains("and no other place"));
        assert!(error(&cidx_dir_only).ends_with(
            "Unset CIDX_MLX_DIR to use Ollama's runtime or the package cidx runtime fetch installs"
        ));
        assert!(skipped(&cidx_dir_only).is_empty());

        let (relative, _) = status(data.path(), &[("CIDX_MLX_DIR", OsStr::new("runtime"))]);
        assert!(
            error(&relative).contains("CIDX_MLX_DIR must name an absolute directory, not runtime"),
            "{relative}"
        );
        assert!(error(&relative).ends_with("Set CIDX_MLX_DIR to an absolute path, or unset it to use Ollama's runtime or the package cidx runtime fetch installs"));

        let (unpinned, warned) = status(data.path(), &[("CIDX_MLX_DIR", differing.as_os_str())]);
        assert_eq!(unpinned["value"], differing.to_str().unwrap());
        assert_eq!(unpinned["source"], "CIDX_MLX_DIR");
        assert_eq!(unpinned["verification"], "unpinned");
        assert_eq!(unpinned["loaded"], false);
        assert_eq!(unpinned["mlx_version"], Value::Null);
        assert!(
            unpinned["warning"]
                .as_str()
                .unwrap()
                .contains("tries no other place")
        );
        assert!(
            warned.contains("cidx: warning: CIDX_MLX_DIR names an unpinned MLX runtime"),
            "{warned}"
        );
        assert!(!opened(&differing), "status loaded the runtime it reports");

        let config = cidx(data.path())
            .args(["config", ".", "--json", "--model-level", "light"])
            .env("GEMLET_MLX_DIR", empty)
            .env("CIDX_DATA_DIR", "")
            .current_dir(scratch.path())
            .output()
            .unwrap();
        let unlocated = &json(&config)["mlx_runtime"];
        assert!(
            skipped(unlocated)[0].ends_with("data directory is unusable: CIDX_DATA_DIR is empty"),
            "{unlocated}"
        );
    }

    /// Publishes a stub runtime as `mlx/mlx-c-0.8.0-1` under `<scratch>/publish/runtimes`, in the
    /// layout a CDN serves, and returns `<scratch>/publish`.
    fn publish_stub_package(data: &Path, scratch: &Path) -> PathBuf {
        let runtime = stub_runtime(scratch, "runtime");
        let publish = scratch.join("publish");
        let mut package = cidx(data);
        package.args([
            "model",
            "package",
            "--name",
            PACKAGE[0],
            "--version",
            PACKAGE[1],
        ]);
        for file in ["libmlxc.dylib", "libmlx.dylib", "mlx.metallib"] {
            package
                .arg("--file")
                .arg(format!("{file}={}", runtime.join(file).display()));
        }
        let license = scratch.join("LICENSE-mlx");
        fs::write(&license, "MIT License\n").unwrap();
        package
            .arg("--file")
            .arg(format!("LICENSE-mlx={}", license.display()));
        json(
            &package
                .arg("--out")
                .arg(publish.join("runtimes"))
                .output()
                .unwrap(),
        );
        publish
    }

    #[test]
    fn fetch_refuses_a_package_that_differs_from_the_pinned_runtime() {
        let data = TempDir::new().unwrap();
        let scratch = TempDir::new().unwrap();
        let publish = publish_stub_package(data.path(), scratch.path());
        let server = Server::serve_dir(&publish);
        let fetched = cidx(data.path())
            .env("CIDX_MODEL_BASE_URL", server.url("models"))
            .args(["runtime", "fetch"])
            .output()
            .unwrap();
        assert!(!fetched.status.success());
        assert!(
            stderr(&fetched).contains("differs from the pinned runtime"),
            "{}",
            stderr(&fetched)
        );
        assert!(stderr(&fetched).contains("loads only the runtime it was tested with"));
        assert!(
            stderr(&fetched).contains("so it installed nothing; fetch mlx/mlx-c-0.8.0-1"),
            "{}",
            stderr(&fetched)
        );
        assert!(!installed(data.path()).exists());
        let cached = json(
            &cidx(data.path())
                .args(["runtime", "status"])
                .output()
                .unwrap(),
        );
        assert_eq!(cached["cached"], Value::Array(Vec::new()));
    }

    /// `scripts/publish-runtime.sh` refuses a package whose manifest differs from this list.
    #[test]
    fn status_lists_every_file_the_package_holds() {
        let data = TempDir::new().unwrap();
        let report = json(
            &cidx(data.path())
                .args(["runtime", "status"])
                .output()
                .unwrap(),
        );
        let mut listed: Vec<&str> = report["package_files"]
            .as_array()
            .unwrap_or_else(|| panic!("{report}"))
            .iter()
            .map(|file| file.as_str().unwrap())
            .collect();
        listed.sort_unstable();
        let packaging = Path::new(env!("CARGO_MANIFEST_DIR")).join("packaging/mlx-runtime");
        let from_packaging: Vec<String> = fs::read_dir(packaging)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .filter(|name| name.starts_with("LICENSE-"))
            .collect();
        let from_ollama = [
            "LICENSE-mlx",
            "LICENSE-mlx-c",
            "LICENSE-metal-cpp.txt",
            "LICENSE-fmt",
            "LICENSE-json.txt",
        ];
        let mut expected: Vec<&str> =
            ["libmlxc.dylib", "libmlx.dylib", "mlx.metallib", "NOTICE.md"]
                .into_iter()
                .chain(from_ollama)
                .chain(from_packaging.iter().map(String::as_str))
                .collect();
        expected.sort_unstable();
        assert_eq!(listed, expected);
    }

    #[test]
    fn auto_falls_back_to_the_cpu_and_a_forced_device_fails_with_the_fetch_hint() {
        let data = TempDir::new().unwrap();
        let empty = TempDir::new().unwrap();
        let scratch = TempDir::new().unwrap();
        let config = |device: Option<&str>, env: &[(&str, &OsStr)]| {
            let mut command = cidx(data.path());
            command
                .args(["config", ".", "--json", "--model-level", "light"])
                .env("GEMLET_MLX_DIR", empty.path())
                .envs(env.iter().copied())
                .current_dir(empty.path());
            if let Some(device) = device {
                command.env("CIDX_QQI_DEVICE", device);
            }
            json(&command.output().unwrap())
        };
        let auto = config(None, &[]);
        assert_eq!(auto["qqi_device"]["sustained"], "cpu");
        assert_eq!(auto["mlx_runtime"]["source"], "none");
        assert!(
            auto["mlx_runtime"]["error"]
                .as_str()
                .unwrap()
                .contains("cidx runtime fetch")
        );
        let forced = config(Some("mlx"), &[]);
        assert!(
            forced["qqi_device"]["error"]
                .as_str()
                .unwrap()
                .starts_with("CIDX_QQI_DEVICE=mlx, but no usable MLX runtime"),
            "{forced}"
        );

        let stub = stub_runtime(scratch.path(), "runtime");
        let unpinned = config(None, &[("CIDX_MLX_DIR", stub.as_os_str())]);
        assert_eq!(unpinned["qqi_device"]["sustained"], "mlx");
        assert_eq!(unpinned["qqi_device"]["fallback"], "cpu");
        assert_eq!(unpinned["mlx_runtime"]["verification"], "unpinned");
        assert!(!opened(&stub), "config loaded the runtime it reports");
    }

    fn git_repository() -> TempDir {
        let repo = TempDir::new().unwrap();
        let git = Command::new("git")
            .args(["init", "-q", "--template="])
            .current_dir(repo.path())
            .env_remove("GIT_DIR")
            .env_remove("GIT_WORK_TREE")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .status()
            .unwrap();
        assert!(git.success());
        fs::write(repo.path().join("lib.rs"), "fn main() {}\n").unwrap();
        repo
    }

    #[test]
    fn doctor_requires_the_runtime_only_where_a_model_needs_it() {
        let data = TempDir::new().unwrap();
        let repo = git_repository();
        let empty = TempDir::new().unwrap();
        let doctor = |flags: &[&str], device: &str| {
            let output = cidx(data.path())
                .args(["doctor", ".", "--json"])
                .args(flags)
                .env("GEMLET_MLX_DIR", empty.path())
                .env("CIDX_QQI_DEVICE", device)
                .current_dir(repo.path())
                .output()
                .unwrap();
            let report: Value = serde_json::from_slice(&output.stdout).unwrap();
            report["checks"]
                .as_array()
                .unwrap()
                .iter()
                .find(|check| check["check"] == "mlx_runtime")
                .cloned()
        };
        let full = doctor(&[], "auto").expect("the full model needs MLX");
        assert_eq!(full["required"], true);
        assert_eq!(full["passed"], false);
        assert!(
            full["message"]
                .as_str()
                .unwrap()
                .contains("cidx runtime fetch")
        );
        let light = doctor(&["--model-level", "light"], "auto").expect("auto prefers MLX");
        assert_eq!(light["required"], false);
        assert_eq!(light["passed"], false);
        let forced = doctor(&["--model-level", "light"], "mlx").expect("mlx needs MLX");
        assert_eq!(forced["required"], true);
        assert_eq!(doctor(&["--model-level", "light"], "cpu"), None);
        let invalid =
            doctor(&["--model-level", "light"], "gpu").expect("an invalid device is reported");
        assert_eq!(invalid["required"], true);
        assert_eq!(invalid["passed"], false);
        assert!(
            invalid["message"]
                .as_str()
                .unwrap()
                .contains("CIDX_QQI_DEVICE: expected auto, cpu or mlx"),
            "{invalid}"
        );
    }

    #[test]
    fn setup_fetches_the_runtime_before_the_model_only_when_none_would_load() {
        let data = TempDir::new().unwrap();
        let repo = git_repository();
        let empty = TempDir::new().unwrap();
        let scratch = TempDir::new().unwrap();
        let plan = |env: &[(&str, &OsStr)]| {
            let output = cidx(data.path())
                .args(["setup", "--dry-run"])
                .env("GEMLET_MLX_DIR", empty.path())
                .env("HOME", scratch.path())
                .envs(env.iter().copied())
                .current_dir(repo.path())
                .output()
                .unwrap();
            assert!(output.status.success(), "{}", stderr(&output));
            String::from_utf8(output.stdout).unwrap()
        };
        let fetching = plan(&[]);
        let runtime = fetching
            .find("runtime fetch mlx/mlx-c-0.8.0-1")
            .unwrap_or_else(|| panic!("{fetching}"));
        let model = fetching.find("model fetch").unwrap();
        assert!(runtime < model, "{fetching}");

        let stub = stub_runtime(scratch.path(), "runtime");
        let overridden = plan(&[("CIDX_MLX_DIR", stub.as_os_str())]);
        assert!(!overridden.contains("runtime fetch"), "{overridden}");
        let missing = plan(&[("CIDX_MLX_DIR", empty.path().as_os_str())]);
        assert!(!missing.contains("runtime fetch"), "{missing}");
        let cpu = plan(&[
            ("CIDX_MODEL_LEVEL", OsStr::new("light")),
            ("CIDX_QQI_DEVICE", OsStr::new("cpu")),
        ]);
        assert!(!cpu.contains("runtime fetch"), "{cpu}");
        assert!(!opened(&stub));
    }

    /// A runtime the pin refuses stops setup before it fetches a model or creates the index.
    #[test]
    fn setup_stops_at_a_refused_runtime_before_the_model_fetch_and_init() {
        let data = TempDir::new().unwrap();
        let repo = git_repository();
        let empty = TempDir::new().unwrap();
        let scratch = TempDir::new().unwrap();
        let publish = publish_stub_package(data.path(), scratch.path());
        let server = Server::serve_dir(&publish);
        let setup = |args: &[&str]| {
            cidx(data.path())
                .arg("setup")
                .args(args)
                .env("GEMLET_MLX_DIR", empty.path())
                .env("HOME", scratch.path())
                .env("CIDX_MODEL_BASE_URL", server.url("models"))
                .current_dir(repo.path())
                .output()
                .unwrap()
        };
        let plan = setup(&["--dry-run"]);
        let plan = String::from_utf8(plan.stdout).unwrap();
        let database = plan
            .lines()
            .find_map(|line| line.trim().strip_prefix("init (SQLite at "))
            .and_then(|rest| rest.strip_suffix(')'))
            .unwrap_or_else(|| panic!("{plan}"));
        assert!(Path::new(database).is_absolute(), "{plan}");
        assert!(plan.contains("runtime fetch mlx/mlx-c-0.8.0-1"), "{plan}");
        assert!(plan.contains("model fetch"), "{plan}");

        let applied = setup(&["--yes"]);
        drop(server);
        assert!(!applied.status.success());
        assert!(
            stderr(&applied).contains("differs from the pinned runtime"),
            "{}",
            stderr(&applied)
        );
        assert!(stderr(&applied).contains("so it installed nothing"));
        assert!(!installed(data.path()).exists());
        assert!(
            !data.path().join("models").exists(),
            "setup fetched a model after the runtime was refused"
        );
        assert!(
            !Path::new(database).exists(),
            "setup created {database} after the runtime was refused"
        );
    }

    /// On `CIDX_QQI_DEVICE=cpu` a custom model counts as light until its manifest arrives, so
    /// setup checks again after fetching it and fetches the runtime for a full model.
    #[test]
    fn setup_fetches_the_runtime_after_a_custom_model_that_is_full() {
        let data = TempDir::new().unwrap();
        let repo = git_repository();
        let empty = TempDir::new().unwrap();
        let scratch = TempDir::new().unwrap();
        let publish = publish_stub_package(data.path(), scratch.path());
        let weights = scratch.path().join("weights.bin");
        fs::write(&weights, "synthetic weights").unwrap();
        let license = scratch.path().join("LICENSE");
        fs::write(&license, "synthetic license").unwrap();
        json(
            &cidx(data.path())
                .args(["model", "package", "--name", "custom", "--version", "1"])
                .args(["--backend", "full", "--file"])
                .arg(format!("weights.bin={}", weights.display()))
                .arg("--file")
                .arg(format!("LICENSE={}", license.display()))
                .arg("--out")
                .arg(publish.join("models"))
                .output()
                .unwrap(),
        );
        let server = Server::serve_dir(&publish);
        let setup = |args: &[&str]| {
            cidx(data.path())
                .arg("setup")
                .args(args)
                .env("GEMLET_MLX_DIR", empty.path())
                .env("HOME", scratch.path())
                .env("CIDX_MODEL_BASE_URL", server.url("models"))
                .env("CIDX_INDEX_MODEL", "custom/1")
                .env("CIDX_QUERY_MODEL", "custom/1")
                .env("CIDX_QQI_DEVICE", "cpu")
                .current_dir(repo.path())
                .output()
                .unwrap()
        };
        let plan = setup(&["--dry-run"]);
        assert!(plan.status.success(), "{}", stderr(&plan));
        let plan = String::from_utf8(plan.stdout).unwrap();
        let model = plan
            .find("  model fetch custom/1\n")
            .unwrap_or_else(|| panic!("{plan}"));
        let runtime = plan
            .find("  runtime fetch mlx/mlx-c-0.8.0-1 if a fetched model is a full model")
            .unwrap_or_else(|| panic!("{plan}"));
        assert!(model < runtime, "{plan}");

        let applied = setup(&["--yes"]);
        drop(server);
        assert!(!applied.status.success());
        assert!(
            String::from_utf8_lossy(&applied.stdout).contains("Fetched model custom/1."),
            "{}",
            stderr(&applied)
        );
        assert!(
            stderr(&applied).contains("differs from the pinned runtime"),
            "{}",
            stderr(&applied)
        );
    }

    #[test]
    fn the_full_model_fails_with_the_fetch_hint_without_a_runtime() {
        let data = TempDir::new().unwrap();
        let repo = git_repository();
        let empty = TempDir::new().unwrap();
        let index = cidx(data.path())
            .args(["index", "."])
            .arg("--db")
            .arg(repo.path().join("index.db"))
            .env("GEMLET_MLX_DIR", empty.path())
            .current_dir(repo.path())
            .output()
            .unwrap();
        assert!(!index.status.success());
        assert!(
            stderr(&index)
                .contains("the full model runs on MLX in this build, but no usable MLX runtime"),
            "{}",
            stderr(&index)
        );
        assert!(stderr(&index).contains("Run cidx runtime fetch to install one"));
    }

    #[test]
    fn package_requires_every_license_and_the_pinned_runtime() {
        let data = TempDir::new().unwrap();
        let scratch = TempDir::new().unwrap();
        let stub = stub_runtime(scratch.path(), "runtime");
        let publish = scratch.path().join("publish");
        let package = |flags: &[String]| {
            cidx(data.path())
                .args(["runtime", "package", "--from"])
                .arg(&stub)
                .args(flags)
                .arg("--out")
                .arg(&publish)
                .output()
                .unwrap()
        };
        let unlicensed = package(&[]);
        assert!(!unlicensed.status.success());
        assert!(
            stderr(&unlicensed).contains("the runtime package needs LICENSE-mlx"),
            "{}",
            stderr(&unlicensed)
        );
        let flags = license_flags(scratch.path());
        let without_pocketfft: Vec<String> = flags
            .iter()
            .filter(|flag| !flag.contains("LICENSE-pocketfft="))
            .cloned()
            .collect();
        let no_pocketfft = package(&without_pocketfft);
        assert!(
            stderr(&no_pocketfft).contains(
                "add it with --file LICENSE-pocketfft=packaging/mlx-runtime/LICENSE-pocketfft"
            ),
            "{}",
            stderr(&no_pocketfft)
        );
        let licensed = package(&flags);
        assert!(!licensed.status.success());
        assert!(
            stderr(&licensed).contains("differs from the pinned runtime"),
            "{}",
            stderr(&licensed)
        );
        assert!(stderr(&licensed).contains("cidx packages only the runtime it was tested with"));
        assert!(!publish.exists());
        assert!(!opened(&stub), "package loaded the runtime it checks");
    }

    /// The pinned runtime this machine offers through Ollama, if any.
    fn pinned_ollama(data: &Path) -> Option<PathBuf> {
        let (report, _) = status(data, &[]);
        (report["source"] == "Ollama" && report["verification"] == "sha256")
            .then(|| PathBuf::from(report["value"].as_str().unwrap()))
    }

    #[test]
    #[ignore = "needs Ollama 0.40.19's MLX runtime in /Applications or ~/Applications; run with --ignored"]
    fn a_fetched_pinned_package_is_selected_verified_and_removable() {
        let data = TempDir::new().unwrap();
        let scratch = TempDir::new().unwrap();
        let ollama = pinned_ollama(data.path())
            .expect("Ollama's pinned MLX runtime, which this test packages");
        let publish = scratch.path().join("publish");
        let packaged = json(
            &cidx(data.path())
                .args(["runtime", "package", "--from"])
                .arg(&ollama)
                .args(license_flags(scratch.path()))
                .arg("--out")
                .arg(publish.join("runtimes"))
                .output()
                .unwrap(),
        );
        assert_eq!(packaged["name"], PACKAGE[0], "{packaged}");
        let notice = fs::read_to_string(
            publish
                .join("runtimes")
                .join(PACKAGE[0])
                .join(PACKAGE[1])
                .join("NOTICE.md"),
        )
        .unwrap();
        assert!(notice.contains("Ollama "), "{notice}");
        let server = Server::serve_dir(&publish);
        let fetched = json(
            &cidx(data.path())
                .env("CIDX_MODEL_BASE_URL", server.url("models"))
                .args(["runtime", "fetch"])
                .output()
                .unwrap(),
        );
        drop(server);
        assert_eq!(fetched["verified"], true);

        let empty = TempDir::new().unwrap();
        let hidden = [("GEMLET_MLX_DIR", empty.path().as_os_str())];
        let (selected, _) = status(data.path(), &hidden);
        assert_eq!(selected["source"], "cidx data dir", "{selected}");
        assert_eq!(selected["value"], installed(data.path()).to_str().unwrap());
        assert_eq!(selected["verification"], "sha256");
        assert_eq!(selected["mlx_version"], "0.32.4-82-gfc344c9");
        json(
            &cidx(data.path())
                .args(["runtime", "verify"])
                .output()
                .unwrap(),
        );

        let metallib = installed(data.path()).join("mlx.metallib");
        let modified = fs::metadata(&metallib).unwrap().modified().unwrap();
        let mut file = fs::File::options()
            .read(true)
            .write(true)
            .open(&metallib)
            .unwrap();
        let mut first = [0_u8; 1];
        std::io::Read::read_exact(&mut file, &mut first).unwrap();
        std::io::Seek::rewind(&mut file).unwrap();
        file.write_all(&[first[0] ^ 1]).unwrap();
        file.set_modified(modified).unwrap();
        drop(file);
        let (tampered, _) = status(data.path(), &hidden);
        assert!(
            error(&tampered).contains("mlx.metallib has SHA-256"),
            "{tampered}"
        );
        let verify = cidx(data.path())
            .args(["runtime", "verify"])
            .output()
            .unwrap();
        assert!(!verify.status.success());

        json(
            &cidx(data.path())
                .args(["runtime", "remove", PACKAGE[1]])
                .output()
                .unwrap(),
        );
        assert!(!installed(data.path()).exists());
    }
}
