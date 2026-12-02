mod common;

use common::HermeticEnv;

use std::{
    fs,
    io::{BufRead, BufReader, Write},
    net::{SocketAddr, TcpListener, TcpStream},
    path::{Path, PathBuf},
    process::{Command, Output},
    thread::{self, JoinHandle},
    time::{Duration, UNIX_EPOCH},
};

use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tempfile::TempDir;

const VERSION: &str = "embeddinggemma-2/1";
const TOKENIZER: &[u8] = include_bytes!("fixtures/word-level-tokenizer.json");
const WEIGHTS: &[u8] = b"synthetic weights";

struct Server {
    addr: SocketAddr,
    worker: Option<JoinHandle<()>>,
}

impl Server {
    fn start(manifest: Value, files: &[(&str, &[u8], usize)]) -> Self {
        let manifest = serde_json::to_vec(&manifest).unwrap();
        let length = manifest.len();
        Self::serve(
            [("manifest.json".to_owned(), manifest, length)]
                .into_iter()
                .chain(
                    files
                        .iter()
                        .map(|(path, bytes, length)| ((*path).to_owned(), bytes.to_vec(), *length)),
                )
                .collect(),
        )
    }

    /// Serves every file below `root` byte for byte, as a static host would.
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
                    let bytes = fs::read(&path).unwrap();
                    let length = bytes.len();
                    routes.push((relative.replace('\\', "/"), bytes, length));
                }
            }
        }
        Self::serve(routes)
    }

    fn serve(routes: Vec<(String, Vec<u8>, usize)>) -> Self {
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
                if let Some((_, body, length)) = routes
                    .iter()
                    .find(|(path, _, _)| target == format!("/models/{VERSION}/{path}"))
                {
                    write!(
                        stream,
                        "HTTP/1.1 200 OK\r\nContent-Length: {length}\r\nConnection: close\r\n\r\n"
                    )
                    .unwrap();
                    stream.write_all(body).unwrap();
                } else {
                    stream
                        .write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                        .unwrap();
                }
            }
        });
        Self {
            addr,
            worker: Some(worker),
        }
    }

    fn base_url(&self) -> String {
        format!("http://{}/models", self.addr)
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = TcpStream::connect(self.addr);
        self.worker.take().unwrap().join().unwrap();
    }
}

fn descriptor(path: &str, bytes: &[u8]) -> Value {
    json!({
        "path": path,
        "size": bytes.len(),
        "sha256": format!("{:x}", Sha256::digest(bytes))
    })
}

fn cidx(data: &TempDir) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_cidx"));
    command.hermetic();
    command
        .env("CIDX_DATA_DIR", data.path())
        .env_remove("CIDX_MODEL_BASE_URL");
    command
}

fn model(data: &TempDir, subcommand: &str) -> Output {
    cidx(data).args(["model", subcommand]).output().unwrap()
}

fn version_path(data: &TempDir) -> PathBuf {
    data.path().join("models").join(VERSION)
}

fn report(output: &Output) -> Value {
    serde_json::from_slice(&output.stdout)
        .unwrap_or_else(|err| panic!("{err}: {}", String::from_utf8_lossy(&output.stderr)))
}

#[test]
fn fetch_verify_and_use_the_default_model_cache() {
    let data = tempfile::tempdir().unwrap();
    let mut remote_weights = descriptor("nested/weights", WEIGHTS);
    remote_weights["modified_ns"] = json!(1);
    let server = Server::start(
        json!({"files": [descriptor("tokenizer.json", TOKENIZER), remote_weights]}),
        &[
            ("tokenizer.json", TOKENIZER, TOKENIZER.len()),
            ("nested/weights", WEIGHTS, WEIGHTS.len()),
        ],
    );
    let output = cidx(&data)
        .env("CIDX_MODEL_BASE_URL", server.base_url())
        .args(["model", "fetch"])
        .output()
        .unwrap();
    assert!(output.status.success(), "{:?}", output);
    let fetched = report(&output);
    assert_eq!(fetched["name"], "embeddinggemma-2");
    assert_eq!(fetched["version"], "1");
    assert_eq!(fetched["verified"], true);
    assert_eq!(
        Path::new(fetched["path"].as_str().unwrap()),
        version_path(&data)
    );
    assert_eq!(
        fs::read(version_path(&data).join("nested/weights")).unwrap(),
        WEIGHTS
    );
    let marker: Value =
        serde_json::from_slice(&fs::read(version_path(&data).join(".verified")).unwrap()).unwrap();
    let modified = fs::metadata(version_path(&data).join("nested/weights"))
        .unwrap()
        .modified()
        .unwrap()
        .duration_since(UNIX_EPOCH)
        .unwrap();
    assert_eq!(
        marker["files"][1]["modified_ns"].as_u64().map(u128::from),
        Some(modified.as_nanos()),
        "fetch records the local time instead of the manifest's"
    );

    drop(server);
    assert_eq!(report(&model(&data, "fetch")), fetched);
    for operation in ["status", "verify"] {
        let output = model(&data, operation);
        assert!(output.status.success(), "{:?}", output);
        assert_eq!(report(&output), json!([fetched]));
    }

    let source = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/chunks.rs");
    let chunks = || cidx(&data).arg("chunks").arg(&source).output().unwrap();
    assert_eq!(
        report(&chunks())["tokenizer_sha256"],
        format!("{:x}", Sha256::digest(TOKENIZER))
    );

    fs::write(
        version_path(&data).join("nested/weights"),
        b"changed weights!!",
    )
    .unwrap();
    let status = model(&data, "status");
    assert!(status.status.success());
    assert_eq!(report(&status)[0]["verified"], false);
    let verify = model(&data, "verify");
    assert!(!verify.status.success());
    assert_eq!(report(&verify)[0]["verified"], false);
    assert!(
        chunks().status.success(),
        "chunking reads only the tokenizer"
    );

    fs::write(
        version_path(&data).join("tokenizer.json"),
        [TOKENIZER, b"\n"].concat(),
    )
    .unwrap();
    let chunks_output = chunks();
    assert!(!chunks_output.status.success());
    let stderr = String::from_utf8_lossy(&chunks_output.stderr);
    assert!(stderr.contains("run cidx model fetch"), "{stderr}");

    let explicit = data.path().join("explicit");
    fs::create_dir(&explicit).unwrap();
    fs::write(explicit.join("tokenizer.json"), TOKENIZER).unwrap();
    let bypass = cidx(&data)
        .arg("chunks")
        .arg(&source)
        .arg("--model-dir")
        .arg(&explicit)
        .output()
        .unwrap();
    assert!(bypass.status.success(), "{bypass:?}");
}

#[test]
fn refuses_bad_or_interrupted_downloads() {
    let full = descriptor("nested/weights", WEIGHTS);
    let mut wrong_digest = full.clone();
    wrong_digest["sha256"] = json!("0".repeat(64));
    let mut wrong_size = full.clone();
    wrong_size["size"] = json!(WEIGHTS.len() - 1);
    let mut small_body = full.clone();
    small_body["size"] = json!(WEIGHTS.len() + 1);
    let mut escape = full.clone();
    escape["path"] = json!("../escape");
    let mut absolute = full.clone();
    absolute["path"] = json!("/escape");

    for (file, content, advertised_size, diagnostic) in [
        (wrong_digest, WEIGHTS, WEIGHTS.len(), "SHA-256 mismatch"),
        (wrong_size, WEIGHTS, WEIGHTS.len(), "size mismatch"),
        (small_body, WEIGHTS, WEIGHTS.len(), "size mismatch"),
        (escape, WEIGHTS, WEIGHTS.len(), "invalid manifest path"),
        (absolute, WEIGHTS, WEIGHTS.len(), "invalid manifest path"),
        (full, &WEIGHTS[..2], WEIGHTS.len(), "could not read"),
    ] {
        let data = tempfile::tempdir().unwrap();
        let server = Server::start(
            json!({"files": [descriptor("tokenizer.json", TOKENIZER), file]}),
            &[
                ("tokenizer.json", TOKENIZER, TOKENIZER.len()),
                ("nested/weights", content, advertised_size),
            ],
        );
        let output = cidx(&data)
            .env("CIDX_MODEL_BASE_URL", "invalid")
            .args(["model", "fetch", "--base-url", &server.base_url()])
            .output()
            .unwrap();
        assert!(!output.status.success());
        assert!(
            String::from_utf8_lossy(&output.stderr).contains(diagnostic),
            "{:?}",
            output
        );
        assert_eq!(report(&model(&data, "status")), json!([]));
        assert!(!version_path(&data).exists());
        assert_eq!(
            fs::read_dir(version_path(&data).parent().unwrap())
                .unwrap()
                .count(),
            0
        );
    }
}

#[cfg(unix)]
#[test]
fn verification_rejects_symlinks_to_matching_model_bytes() {
    let data = tempfile::tempdir().unwrap();
    let version = version_path(&data);
    fs::create_dir_all(&version).unwrap();
    let outside = data.path().join("outside");
    fs::write(&outside, WEIGHTS).unwrap();
    std::os::unix::fs::symlink(&outside, version.join("weights")).unwrap();
    fs::write(
        version.join(".verified"),
        json!({"files": [descriptor("weights", WEIGHTS)]}).to_string(),
    )
    .unwrap();

    let output = model(&data, "verify");
    assert!(!output.status.success());
    assert_eq!(report(&output)[0]["verified"], false);
}

#[test]
fn unusable_data_directory_falls_back_to_discovery() {
    let scratch = tempfile::tempdir().unwrap();
    let not_a_directory = scratch.path().join("data");
    fs::write(&not_a_directory, []).unwrap();
    let snapshot = scratch
        .path()
        .join("hub/models--google--embeddinggemma-2/snapshots/fixture");
    fs::create_dir_all(&snapshot).unwrap();
    fs::write(snapshot.join("tokenizer.json"), TOKENIZER).unwrap();

    let output = Command::new(env!("CARGO_BIN_EXE_cidx"))
        .hermetic()
        .env("CIDX_DATA_DIR", &not_a_directory)
        .env("HOME", scratch.path())
        .env("OLLAMA_MODELS", scratch.path().join("ollama"))
        .env("HF_HUB_CACHE", scratch.path().join("hub"))
        .env_remove("HUGGINGFACE_HUB_CACHE")
        .env_remove("HF_HOME")
        .env_remove("XDG_CACHE_HOME")
        .arg("chunks")
        .arg(Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/chunks.rs"))
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    assert_eq!(
        report(&output)["tokenizer_sha256"],
        format!("{:x}", Sha256::digest(TOKENIZER))
    );
    assert!(String::from_utf8_lossy(&output.stderr).contains("skipping the cidx model cache"));
}

#[test]
fn status_reports_a_stray_model_entry_and_continues() {
    let data = tempfile::tempdir().unwrap();
    let version = version_path(&data);
    fs::create_dir_all(&version).unwrap();
    fs::write(version.join("weights"), WEIGHTS).unwrap();
    fs::write(
        version.join(".verified"),
        json!({"files": [descriptor("weights", WEIGHTS)]}).to_string(),
    )
    .unwrap();
    fs::write(data.path().join("models/stray"), []).unwrap();

    let status = model(&data, "status");
    assert!(status.status.success(), "{status:?}");
    let reports = report(&status);
    assert_eq!(reports[0]["name"], "embeddinggemma-2");
    assert_eq!(reports[0]["verified"], true);
    assert_eq!(reports[1]["name"], "stray");
    assert_eq!(reports[1]["verified"], false);
    assert!(reports[1]["error"].is_string());
    let verify = model(&data, "verify");
    assert!(!verify.status.success());
    assert_eq!(report(&verify), reports);
}

#[test]
fn status_lists_leftover_staging_and_verify_needs_a_cached_version() {
    let data = tempfile::tempdir().unwrap();
    let empty = model(&data, "verify");
    assert!(!empty.status.success());
    assert!(String::from_utf8_lossy(&empty.stderr).contains("no cached model versions"));

    let stage = version_path(&data).with_file_name(".fetch-left");
    fs::create_dir_all(&stage).unwrap();
    let status = model(&data, "status");
    assert!(status.status.success(), "{status:?}");
    let reports = report(&status);
    assert_eq!(reports.as_array().unwrap().len(), 1);
    assert_eq!(reports[0]["staging"], true);
    assert_eq!(Path::new(reports[0]["path"].as_str().unwrap()), stage);
    let verify = model(&data, "verify");
    assert!(!verify.status.success());
    assert!(String::from_utf8_lossy(&verify.stderr).contains("no cached model versions"));
}

#[test]
fn fetch_refuses_a_manifest_above_the_total_size_cap() {
    let files: &[(&str, &[u8], usize)] = &[("first", b"123", 3), ("second", b"456", 3)];
    let manifest = json!({"files": [descriptor("first", b"123"), descriptor("second", b"456")]});
    let data = tempfile::tempdir().unwrap();
    let server = Server::start(manifest.clone(), files);
    let capped = cidx(&data)
        .env("CIDX_MODEL_MAX_BYTES", "5")
        .args(["model", "fetch", "--base-url", &server.base_url()])
        .output()
        .unwrap();
    assert!(!capped.status.success());
    assert!(
        String::from_utf8_lossy(&capped.stderr).contains("exceeds 5 bytes in total"),
        "{capped:?}"
    );
    assert!(!version_path(&data).exists());
    drop(server);

    let server = Server::start(manifest, files);
    let raised = cidx(&data)
        .env("CIDX_MODEL_MAX_BYTES", "5")
        .args([
            "model",
            "fetch",
            "--max-bytes",
            "6",
            "--base-url",
            &server.base_url(),
        ])
        .output()
        .unwrap();
    assert!(raised.status.success(), "{raised:?}");
}

#[test]
fn fetch_refuses_redirects() {
    let target = TcpListener::bind("127.0.0.1:0").unwrap();
    target.set_nonblocking(true).unwrap();
    let redirect = TcpListener::bind("127.0.0.1:0").unwrap();
    let base_url = format!("http://{}/models", redirect.local_addr().unwrap());
    let location = format!(
        "http://{}/models/{VERSION}/manifest.json",
        target.local_addr().unwrap()
    );
    let worker = thread::spawn(move || {
        let (mut stream, _) = redirect.accept().unwrap();
        let mut request = BufReader::new(&mut stream);
        let mut line = String::new();
        while request.read_line(&mut line).unwrap() > 0 && line != "\r\n" {
            line.clear();
        }
        write!(
            stream,
            "HTTP/1.1 302 Found\r\nLocation: {location}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
        )
        .unwrap();
    });

    let data = tempfile::tempdir().unwrap();
    let output = cidx(&data)
        .args(["model", "fetch", "--base-url", &base_url])
        .output()
        .unwrap();
    worker.join().unwrap();
    assert!(!output.status.success(), "{output:?}");
    assert_eq!(
        target.accept().unwrap_err().kind(),
        std::io::ErrorKind::WouldBlock,
        "fetch followed the redirect"
    );
    assert!(!version_path(&data).exists());
}

fn blob(media_type: &str, bytes: &[u8]) -> Value {
    json!({
        "mediaType": media_type,
        "digest": format!("sha256:{:x}", Sha256::digest(bytes)),
        "size": bytes.len()
    })
}

/// An Ollama store holding the model gemlet discovers, with synthetic contents.
fn ollama_store(root: &Path) {
    let config = b"{}";
    let mut tokenizer = blob("application/vnd.ollama.image.json", TOKENIZER);
    tokenizer["name"] = json!("tokenizer.json");
    let manifest = json!({
        "schemaVersion": 2,
        "config": blob("application/vnd.docker.container.image.v1+json", config),
        "layers": [blob("application/vnd.ollama.image.tensor", WEIGHTS), tokenizer],
    });
    let manifest_path =
        root.join("manifests/registry.ollama.ai/library/embeddinggemma-2/270m-bf16-text");
    fs::create_dir_all(manifest_path.parent().unwrap()).unwrap();
    fs::write(manifest_path, serde_json::to_vec(&manifest).unwrap()).unwrap();
    fs::create_dir_all(root.join("blobs")).unwrap();
    for bytes in [&config[..], WEIGHTS, TOKENIZER] {
        fs::write(
            root.join(format!("blobs/sha256-{:x}", Sha256::digest(bytes))),
            bytes,
        )
        .unwrap();
    }
}

#[test]
fn package_round_trips_through_fetch_verify_and_the_cached_tokenizer() {
    let scratch = tempfile::tempdir().unwrap();
    let store = scratch.path().join("ollama");
    ollama_store(&store);
    let license = scratch.path().join("Apache-2.0.txt");
    fs::write(&license, b"Synthetic license text.").unwrap();
    let out = scratch.path().join("publish");
    let data = tempfile::tempdir().unwrap();
    let package = || {
        cidx(&data)
            .env("OLLAMA_MODELS", &store)
            .args([
                "model",
                "package",
                "--from",
                "ollama:embeddinggemma-2:270m-bf16-text",
            ])
            .arg("--file")
            .arg(format!("LICENSE={}", license.display()))
            .arg("--out")
            .arg(&out)
            .output()
            .unwrap()
    };
    let output = package();
    assert!(output.status.success(), "{output:?}");
    let packaged = report(&output);
    assert_eq!(
        Path::new(packaged["path"].as_str().unwrap()),
        out.join(VERSION)
    );
    assert_eq!(packaged["files"], 5);
    assert_eq!(packaged["notices"], json!(["LICENSE"]));
    assert!(
        !data.path().join("models").exists(),
        "package leaves the cache alone"
    );

    let again = package();
    assert!(!again.status.success());
    assert!(
        String::from_utf8_lossy(&again.stderr).contains("not empty"),
        "{again:?}"
    );

    let server = Server::serve_dir(&out.join("embeddinggemma-2/1"));
    let fetched = cidx(&data)
        .args(["model", "fetch", "--base-url", &server.base_url()])
        .output()
        .unwrap();
    assert!(fetched.status.success(), "{fetched:?}");
    assert_eq!(report(&fetched)["verified"], true);
    drop(server);
    let verify = model(&data, "verify");
    assert!(verify.status.success(), "{verify:?}");
    assert!(version_path(&data).join("LICENSE").is_file());
    assert!(!version_path(&data).join("manifest.json").exists());

    let source = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/chunks.rs");
    let chunks = cidx(&data)
        .env("OLLAMA_MODELS", scratch.path().join("absent"))
        .arg("chunks")
        .arg(&source)
        .output()
        .unwrap();
    assert!(chunks.status.success(), "{chunks:?}");
    assert_eq!(
        report(&chunks)["tokenizer_sha256"],
        format!("{:x}", Sha256::digest(TOKENIZER)),
        "gemlet loads the fetched Ollama layout"
    );
}

#[test]
fn package_from_a_directory_skips_hidden_entries_and_requires_a_notice() {
    let scratch = tempfile::tempdir().unwrap();
    let source = scratch.path().join("snapshot");
    fs::create_dir_all(source.join(".git")).unwrap();
    fs::write(source.join(".git/HEAD"), b"ref: refs/heads/main").unwrap();
    fs::write(source.join("tokenizer.json"), TOKENIZER).unwrap();
    fs::write(source.join("model.safetensors"), WEIGHTS).unwrap();
    let out = scratch.path().join("publish");
    let data = tempfile::tempdir().unwrap();
    let package = |version: &str| {
        cidx(&data)
            .args(["model", "package", "--version", version, "--from"])
            .arg(&source)
            .arg("--out")
            .arg(&out)
            .output()
            .unwrap()
    };

    let refused = package("1");
    assert!(!refused.status.success());
    assert!(
        String::from_utf8_lossy(&refused.stderr).contains("--file LICENSE=<path>"),
        "{refused:?}"
    );
    assert!(!out.exists());

    fs::write(source.join("LICENSE.txt"), b"Synthetic license text.").unwrap();
    let output = package("2");
    assert!(output.status.success(), "{output:?}");
    let packaged = report(&output);
    assert_eq!(packaged["files"], 3);
    assert_eq!(packaged["notices"], json!(["LICENSE.txt"]));
    assert_eq!(packaged["skipped"], json!([".git/"]));
    assert!(out.join("embeddinggemma-2/2/manifest.json").is_file());
    assert!(!out.join("embeddinggemma-2/2/.git").exists());
}

#[test]
fn package_records_light_model_metadata_that_fetch_keeps_and_config_reports() {
    let scratch = tempfile::tempdir().unwrap();
    let source = scratch.path().join("qqi");
    fs::create_dir_all(source.join("models")).unwrap();
    fs::create_dir_all(source.join("vocab-65536")).unwrap();
    fs::write(source.join("models/v64k-e8-l6.cemb"), WEIGHTS).unwrap();
    fs::write(
        source.join("vocab-65536/tokenizer.bin"),
        b"synthetic tokenizer",
    )
    .unwrap();
    fs::write(source.join("LICENSE"), b"Synthetic license text.").unwrap();
    let out = scratch.path().join("publish");
    let data = tempfile::tempdir().unwrap();
    let fingerprint = "0123456789abcdef".repeat(4);
    let compatible = format!("google/embeddinggemma-2@914f7f8={fingerprint}");
    let package = |extra: &[&str]| {
        cidx(&data)
            .args(["model", "package", "--from"])
            .arg(&source)
            .arg("--out")
            .arg(&out)
            .args([
                "--name",
                "embeddinggemma-2-qqi",
                "--version",
                "v64k-e8-l6-1",
            ])
            .args(extra)
            .output()
            .unwrap()
    };
    let refused = package(&["--query-compatible-with", "google/embeddinggemma-2=abc"]);
    assert!(!refused.status.success());
    assert!(
        String::from_utf8_lossy(&refused.stderr).contains("64 lowercase hexadecimal"),
        "{refused:?}"
    );
    let qqi = [
        "--backend",
        "qqi",
        "--max-tokens",
        "512",
        "--query-compatible-with",
        &compatible,
    ];
    let tokenizer = source.join("vocab-65536/tokenizer.bin");
    let aside = scratch.path().join("tokenizer.bin");
    fs::rename(&tokenizer, &aside).unwrap();
    let incomplete = package(&qqi);
    assert!(!incomplete.status.success());
    assert!(
        String::from_utf8_lossy(&incomplete.stderr)
            .contains("a qqi package needs vocab-65536/tokenizer.bin"),
        "{incomplete:?}"
    );
    assert!(!out.exists());
    fs::rename(&aside, &tokenizer).unwrap();
    let output = package(&qqi);
    assert!(output.status.success(), "{output:?}");
    let version = out.join("embeddinggemma-2-qqi/v64k-e8-l6-1");
    let manifest: Value =
        serde_json::from_slice(&fs::read(version.join("manifest.json")).unwrap()).unwrap();
    let metadata = json!({
        "backend": "qqi",
        "max_tokens": 512,
        "query_compatible_with": [{
            "model": "google/embeddinggemma-2@914f7f8",
            "fingerprint": fingerprint,
        }],
    });
    for (field, value) in metadata.as_object().unwrap() {
        assert_eq!(&manifest[field], value, "{manifest}");
    }

    // The fixture server answers below the default model's path, so nest the package there.
    let server = Server::serve_dir(&out);
    let fetched = cidx(&data)
        .args([
            "model",
            "fetch",
            "--name",
            "embeddinggemma-2-qqi",
            "--version",
            "v64k-e8-l6-1",
            "--base-url",
            &format!("{}/{VERSION}", server.base_url()),
        ])
        .output()
        .unwrap();
    assert!(fetched.status.success(), "{fetched:?}");
    drop(server);
    let verify = model(&data, "verify");
    assert!(verify.status.success(), "{verify:?}");

    let config = |flags: &[&str], env: &[(&str, &str)]| {
        let mut command = cidx(&data);
        for name in ["CIDX_MODEL_LEVEL", "CIDX_INDEX_MODEL", "CIDX_QUERY_MODEL"] {
            command.env_remove(name);
        }
        let output = command
            .args(["config", "--json"])
            .arg(scratch.path())
            .args(flags)
            .envs(env.iter().copied())
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        report(&output)
    };
    let hybrid = config(&[], &[("CIDX_MODEL_LEVEL", "hybrid")]);
    assert_eq!(hybrid["model_level"]["value"], "hybrid");
    assert_eq!(hybrid["model_level"]["source"], "CIDX_MODEL_LEVEL");
    assert_eq!(
        hybrid["index_model"],
        json!({"value": VERSION, "source": "CIDX_MODEL_LEVEL", "installed": false})
    );
    let query = &hybrid["query_model"];
    assert_eq!(query["value"], "embeddinggemma-2-qqi/v64k-e8-l6-1");
    assert_eq!(query["source"], "CIDX_MODEL_LEVEL");
    assert_eq!(query["installed"], true);
    assert_eq!(
        Path::new(query["path"].as_str().unwrap()),
        data.path().join("models/embeddinggemma-2-qqi/v64k-e8-l6-1")
    );
    for (field, value) in metadata.as_object().unwrap() {
        assert_eq!(&query[field], value, "{query}");
    }

    let flagged = config(
        &["--model-level", "full", "--query-model", "other/1"],
        &[("CIDX_MODEL_LEVEL", "light")],
    );
    assert_eq!(flagged["model_level"]["value"], "custom");
    assert_eq!(flagged["model_level"]["source"], "index and query models");
    assert_eq!(flagged["index_model"]["source"], "--model-level");
    assert_eq!(flagged["query_model"]["value"], "other/1");
    assert_eq!(flagged["query_model"]["source"], "--query-model");
    assert_eq!(config(&[], &[])["index_model"]["source"], "default");

    let index_only = config(
        &[],
        &[("CIDX_INDEX_MODEL", "embeddinggemma-2-qqi/v64k-e8-l6-1")],
    );
    assert_eq!(index_only["model_level"]["value"], "light");
    assert_eq!(
        index_only["model_dir"],
        json!({"value": null, "source": "unused: neither configured model is the default"})
    );
    assert_eq!(
        index_only["query_model"]["value"],
        "embeddinggemma-2-qqi/v64k-e8-l6-1"
    );
    assert_eq!(
        index_only["query_model"]["source"],
        "follows CIDX_INDEX_MODEL"
    );
    assert_eq!(
        index_only["model_id"],
        json!({"value": "embeddinggemma-2-qqi/v64k-e8-l6-1", "source": "CIDX_INDEX_MODEL"})
    );

    let index_flag = config(
        &["--index-model", "embeddinggemma-2-qqi/v64k-e8-l6-1"],
        &[("CIDX_MODEL_LEVEL", "full"), ("CIDX_QUERY_MODEL", VERSION)],
    );
    assert_eq!(
        index_flag["query_model"]["value"],
        "embeddinggemma-2-qqi/v64k-e8-l6-1"
    );
    assert_eq!(index_flag["query_model"]["source"], "follows --index-model");
}
