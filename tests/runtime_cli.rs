//! `cidx runtime` and the MLX runtime resolution that commands share. Each command is its own
//! process, so each resolves and loads a runtime afresh.

use std::{
    fs,
    io::{BufRead, BufReader, Write},
    net::{SocketAddr, TcpListener, TcpStream},
    path::{Path, PathBuf},
    process::{Command, Output},
    thread::{self, JoinHandle},
    time::Duration,
};

use serde_json::Value;
use tempfile::TempDir;

const PACKAGE: [&str; 2] = ["mlx", "mlx-c-0.8.0-1"];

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

/// cidx with no inherited `CIDX_*` setting and no runtime override, writing only to `data`.
fn cidx(data: &Path) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_cidx"));
    for (key, _) in std::env::vars_os() {
        if key.to_str().is_some_and(|key| key.starts_with("CIDX_")) {
            command.env_remove(key);
        }
    }
    command
        .env_remove("GEMLET_MLX_DIR")
        .env("CIDX_DATA_DIR", data);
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

/// A runtime directory whose files are `libmlxc` (the given bytes), `libmlx` and the metallib.
fn runtime_dir(root: &Path, libmlxc: &[u8]) -> PathBuf {
    let dir = root.join("runtime");
    fs::create_dir_all(&dir).unwrap();
    fs::write(dir.join("libmlxc.dylib"), libmlxc).unwrap();
    fs::write(dir.join("libmlx.dylib"), b"synthetic libmlx").unwrap();
    fs::write(dir.join("mlx.metallib"), b"synthetic metallib").unwrap();
    dir
}

/// Publishes `runtime` as `<publish>/runtimes/mlx/<version>/` through the model packager, which
/// writes the same layout, and installs it with `cidx runtime fetch` over loopback.
fn install(data: &Path, scratch: &Path, runtime: &Path) -> Value {
    let publish = scratch.join("publish");
    let license = scratch.join("LICENSE-mlx");
    fs::write(&license, "MIT License\n").unwrap();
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
    package
        .arg("--file")
        .arg(format!("LICENSE-mlx={}", license.display()))
        .arg("--out")
        .arg(publish.join("runtimes"));
    json(&package.output().unwrap());
    let server = Server::serve_dir(&publish);
    let fetched = cidx(data)
        .env("CIDX_MODEL_BASE_URL", server.url("models"))
        .args(["runtime", "fetch"])
        .output()
        .unwrap();
    json(&fetched)
}

#[test]
fn fetch_installs_and_verifies_a_runtime_package_from_the_models_sibling() {
    let data = TempDir::new().unwrap();
    let scratch = TempDir::new().unwrap();
    let runtime = runtime_dir(scratch.path(), b"synthetic libmlxc");
    let fetched = install(data.path(), scratch.path(), &runtime);
    let installed = data
        .path()
        .join("runtimes")
        .join(PACKAGE[0])
        .join(PACKAGE[1]);
    assert_eq!(fetched["verified"], true);
    assert_eq!(fetched["path"], installed.to_str().unwrap());
    assert_eq!(
        fs::read(installed.join("libmlxc.dylib")).unwrap(),
        b"synthetic libmlxc"
    );

    let status = json(
        &cidx(data.path())
            .args(["runtime", "status"])
            .output()
            .unwrap(),
    );
    assert_eq!(status["runtime"]["package"], PACKAGE.join("/"));
    assert_eq!(status["cached"][0]["verified"], true);
    json(
        &cidx(data.path())
            .args(["runtime", "verify"])
            .output()
            .unwrap(),
    );

    fs::write(installed.join("mlx.metallib"), b"tampered metallib").unwrap();
    let verify = cidx(data.path())
        .args(["runtime", "verify"])
        .output()
        .unwrap();
    assert!(!verify.status.success());
    assert!(stderr(&verify).contains("cached runtime verification failed"));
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

fn installed(data: &Path) -> PathBuf {
    data.join("runtimes").join(PACKAGE[0]).join(PACKAGE[1])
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
    let escape = cidx(data.path())
        .args(["runtime", "remove", ".."])
        .output()
        .unwrap();
    assert!(!escape.status.success());
    assert!(stderr(&escape).contains("invalid name or version"));
    assert!(data.path().join("runtimes").is_dir());
}

#[cfg(feature = "mlx")]
mod resolution {
    use std::ffi::OsStr;

    use super::*;

    /// A library that exports one mlx-c symbol, so gemlet refuses it as incompatible.
    fn stub_libmlxc(scratch: &Path) -> Vec<u8> {
        let source = scratch.join("stub.c");
        fs::write(&source, "int mlx_version(void *s) { (void)s; return 0; }\n").unwrap();
        let library = scratch.join("stub.dylib");
        let status = Command::new("cc")
            .args(["-dynamiclib", "-o"])
            .arg(&library)
            .arg(&source)
            .status()
            .expect("cc builds the stub runtime");
        assert!(status.success());
        fs::read(library).unwrap()
    }

    fn runtime(data: &Path, env: &[(&str, &OsStr)]) -> Value {
        let mut command = cidx(data);
        command
            .args(["runtime", "status"])
            .envs(env.iter().copied());
        json(&command.output().unwrap())["runtime"].clone()
    }

    fn error(report: &Value) -> &str {
        report["error"]
            .as_str()
            .unwrap_or_else(|| panic!("{report}"))
    }

    #[test]
    fn resolution_tries_cidx_dir_alone_else_gemlet_search_then_the_data_dir() {
        let data = TempDir::new().unwrap();
        let scratch = TempDir::new().unwrap();
        let empty = TempDir::new().unwrap();
        let empty = empty.path().as_os_str();
        let stub = runtime_dir(scratch.path(), &stub_libmlxc(scratch.path()));
        let installed = data
            .path()
            .join("runtimes")
            .join(PACKAGE[0])
            .join(PACKAGE[1]);

        let nothing = runtime(data.path(), &[("GEMLET_MLX_DIR", empty)]);
        assert_eq!(nothing["value"], Value::Null);
        assert!(error(&nothing).contains("none found in"));
        assert!(error(&nothing).ends_with("Run cidx runtime fetch to install one"));

        install(data.path(), scratch.path(), &stub);
        let from_data = runtime(data.path(), &[("GEMLET_MLX_DIR", empty)]);
        assert!(
            error(&from_data).contains(&format!("the MLX runtime in {}", installed.display())),
            "{from_data}"
        );

        let cidx_dir_only = runtime(data.path(), &[("CIDX_MLX_DIR", empty)]);
        assert!(error(&cidx_dir_only).contains("none found in"));
        assert!(!error(&cidx_dir_only).contains(installed.to_str().unwrap()));

        let gemlet_first = runtime(data.path(), &[("GEMLET_MLX_DIR", stub.as_os_str())]);
        assert!(
            error(&gemlet_first).contains(&format!("the MLX runtime in {}", stub.display())),
            "{gemlet_first}"
        );
    }

    #[test]
    fn auto_falls_back_to_the_cpu_and_a_forced_device_fails_with_the_fetch_hint() {
        let data = TempDir::new().unwrap();
        let empty = TempDir::new().unwrap();
        let config = |device: Option<&str>| {
            let mut command = cidx(data.path());
            command
                .args(["config", ".", "--json", "--model-level", "light"])
                .env("GEMLET_MLX_DIR", empty.path())
                .current_dir(empty.path());
            if let Some(device) = device {
                command.env("CIDX_QQI_DEVICE", device);
            }
            json(&command.output().unwrap())
        };
        let auto = config(None);
        assert_eq!(auto["qqi_device"]["sustained"], "cpu");
        assert_eq!(auto["mlx_runtime"]["source"], "none");
        assert!(
            auto["mlx_runtime"]["error"]
                .as_str()
                .unwrap()
                .contains("cidx runtime fetch")
        );
        let forced = config(Some("mlx"));
        assert!(
            forced["qqi_device"]["error"]
                .as_str()
                .unwrap()
                .starts_with("CIDX_QQI_DEVICE=mlx, but no usable MLX runtime"),
            "{forced}"
        );
    }

    #[test]
    fn the_full_model_fails_with_the_fetch_hint_without_a_runtime() {
        let data = TempDir::new().unwrap();
        let repo = TempDir::new().unwrap();
        let empty = TempDir::new().unwrap();
        let git = Command::new("git")
            .args(["init", "-q"])
            .current_dir(repo.path())
            .env_remove("GIT_DIR")
            .env_remove("GIT_WORK_TREE")
            .status()
            .unwrap();
        assert!(git.success());
        fs::write(repo.path().join("lib.rs"), "fn main() {}\n").unwrap();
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
    fn package_refuses_a_runtime_these_bindings_cannot_load() {
        let data = TempDir::new().unwrap();
        let scratch = TempDir::new().unwrap();
        let stub = runtime_dir(scratch.path(), &stub_libmlxc(scratch.path()));
        let package = cidx(data.path())
            .args(["runtime", "package", "--from"])
            .arg(&stub)
            .arg("--out")
            .arg(scratch.path().join("publish"))
            .output()
            .unwrap();
        assert!(!package.status.success());
        assert!(stderr(&package).contains("is incompatible with gemlet's bindings"));
        assert!(!scratch.path().join("publish").exists());
    }
}
