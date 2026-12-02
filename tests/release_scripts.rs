//! Offline tests of scripts/release.sh and scripts/install.sh. The release functions run from a
//! sourced copy of the script, against stubs, a loopback server or scratch repositories; the
//! installer runs whole against a loopback server, with uname, sysctl and sw_vers stubbed. Both scripts support only macOS. They run under the system's
//! /bin/bash 3.2 and /bin/sh, which release hosts and installing Macs use, and tests that need jq
//! skip when it is missing.
#![cfg(target_os = "macos")]

mod common;

use common::HermeticEnv;

use std::{
    fs,
    io::{self, BufRead, BufReader, Write},
    net::{SocketAddr, TcpListener, TcpStream},
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    process::{Command, Output},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    thread::{self, JoinHandle},
    time::Duration,
};

use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tempfile::TempDir;

const REPOSITORY: &str = env!("CARGO_MANIFEST_DIR");
const VERSION: &str = "9.9.9";
const FIXTURE_BINARY: &str = "#!/bin/sh\necho 'cidx 9.9.9 (fixture)'\n";

fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

fn stdout(output: &Output) -> String {
    assert!(output.status.success(), "{}", stderr(output));
    String::from_utf8(output.stdout.clone()).unwrap()
}

fn write_executable(path: &Path, text: &str) {
    fs::write(path, text).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
}

const PROXY_VARIABLES: [&str; 6] = [
    "http_proxy",
    "https_proxy",
    "all_proxy",
    "HTTP_PROXY",
    "HTTPS_PROXY",
    "ALL_PROXY",
];

/// A command for `shell` without configuration variables, and with curl reaching loopback servers
/// directly rather than through a proxy from the caller's environment.
fn script_command(shell: &str) -> Command {
    let mut command = Command::new(shell);
    command.hermetic().env("NO_PROXY", "*").env("no_proxy", "*");
    for name in PROXY_VARIABLES {
        command.env_remove(name);
    }
    command
}

/// Keeps git on fixture repositories from reading the caller's GIT_* variables or configuration.
fn isolate_git(command: &mut Command) -> &mut Command {
    for (name, _) in std::env::vars_os() {
        if name.as_encoded_bytes().starts_with(b"GIT_") {
            command.env_remove(name);
        }
    }
    command
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
}

/// Whether jq is missing, in which case the calling test skips.
fn jq_missing() -> bool {
    let missing = !Command::new("jq")
        .arg("--version")
        .output()
        .is_ok_and(|output| output.status.success());
    if missing {
        eprintln!("skipping: release.sh needs jq, which is not installed");
    }
    missing
}

/// Runs `script` in bash after sourcing release.sh, with `stubs` first on PATH.
fn release(script: &str, stubs: Option<&Path>, envs: &[(&str, &Path)]) -> Output {
    release_in(Path::new(REPOSITORY), script, stubs, envs)
}

/// Like `release`, from the copy of release.sh in `repository`, which it treats as its repository.
fn release_in(
    repository: &Path,
    script: &str,
    stubs: Option<&Path>,
    envs: &[(&str, &Path)],
) -> Output {
    let mut command = script_command("/bin/bash");
    isolate_git(&mut command).current_dir(repository);
    if let Some(stubs) = stubs {
        let path = std::env::var("PATH").unwrap();
        command.env("PATH", format!("{}:{path}", stubs.display()));
    }
    command
        .envs(envs.iter().copied())
        .arg("-c")
        .arg(format!("source scripts/release.sh\n{script}"))
        .output()
        .unwrap()
}

#[test]
fn release_accepts_only_strict_versions() {
    let output = release(
        r#"for v in 0.1.0 1.2.3-rc.1 1.0.0-alpha.beta-2 "" 1.2 01.2.3 1.2.3- "1.2.3/../x" $'1.2.3\n4.5.6'; do
               if valid_version "$v"; then echo "accept $v"; else echo "refuse $v"; fi
           done | tr '\n' ' '"#,
        None,
        &[],
    );
    assert_eq!(
        stdout(&output),
        "accept 0.1.0 accept 1.2.3-rc.1 accept 1.0.0-alpha.beta-2 refuse  refuse 1.2 refuse 01.2.3 \
         refuse 1.2.3- refuse 1.2.3/../x refuse 1.2.3 4.5.6 "
    );
}

#[test]
fn release_moves_latest_only_forward_and_to_prereleases_on_request() {
    let output = release(
        r#"for pair in "1.0.0-alpha 1.0.0-alpha.1" "1.0.0-alpha.1 1.0.0-alpha.beta" "1.0.0-alpha.beta 1.0.0-beta" \
                       "1.0.0-beta.2 1.0.0-beta.11" "1.0.0-rc.1 1.0.0" "0.2.0 0.10.0" "1.10.0 1.9.0" "1.0.0 1.0.0"; do
               set -- $pair
               printf '%s ' "$(compare_versions "$1" "$2")"
           done
           echo
           for case in "0.1.0 -" "0.2.0 0.1.0" "0.1.0 0.2.0" "0.2.0-rc.1 0.1.0" "0.1.0 0.1.0"; do
               set -- $case
               version=$1 update_latest=false
               current=$2
               [[ "$current" != - ]] || current=""
               decide_latest "$current" 2>/dev/null
               printf '%s ' "$update_latest"
           done
           echo
           force_latest=true version=0.2.0-rc.1 update_latest=false
           decide_latest 0.1.0
           echo "$update_latest"
           version=0.1.0
           decide_latest 0.2.0"#,
        None,
        &[],
    );
    assert!(!output.status.success());
    assert_eq!(
        String::from_utf8_lossy(&output.stdout),
        "-1 -1 -1 -1 -1 -1 1 0 \ntrue true false false true \ntrue\n"
    );
    assert!(
        stderr(&output).contains("--latest cannot move latest.json back from 0.2.0 to 0.1.0"),
        "{}",
        stderr(&output)
    );
}

#[test]
fn release_uploads_the_installer_only_with_latest_json() {
    let output = release(
        r#"out_dir=/out version=1.0.0
           for update_latest in false true; do
               echo "update_latest=$update_latest"
               pointer_uploads | cut -f 1
           done"#,
        None,
        &[],
    );
    assert_eq!(
        stdout(&output),
        "update_latest=false\nupdate_latest=true\ncidx/install.sh\ncidx/releases/latest.json\n"
    );
}

/// A crate package for the notice fixtures: its files and the metadata cargo would report.
struct Crate<'a> {
    name: &'a str,
    /// The cargo metadata source; `None` is crates.io.
    source: Option<&'a str>,
    license: &'a str,
    links: Option<&'a str>,
    files: &'a [(&'a str, &'a str)],
}

const CRATES_IO: &str = "registry+https://github.com/rust-lang/crates.io-index";
const GIT_SOURCE: &str = "git+ssh://git@example.invalid/vendored?rev=abc123#abc123";

/// Writes the crates under `root` and a cargo metadata document whose root depends on each.
fn write_metadata(root: &Path, crates: &[Crate<'_>]) -> PathBuf {
    let id = |name: &str| format!("registry+fixture#{name}@1.0.0");
    let packages = crates
        .iter()
        .map(|krate| {
            let dir = root.join(krate.name);
            for (path, text) in krate.files {
                let path = dir.join(path);
                fs::create_dir_all(path.parent().unwrap()).unwrap();
                fs::write(path, text).unwrap();
            }
            fs::create_dir_all(&dir).unwrap();
            json!({
                "id": id(krate.name),
                "name": krate.name,
                "version": "1.0.0",
                "source": krate.source.unwrap_or(CRATES_IO),
                "license": krate.license,
                "links": krate.links,
                "manifest_path": dir.join("Cargo.toml"),
                "authors": ["Fixture Author"],
                "repository": "https://example.invalid/fixture",
                "targets": [{"kind": ["lib"]}],
            })
        })
        .chain([json!({
            "id": "path+fixture#cidx@0.1.0",
            "name": "cidx",
            "version": "0.1.0",
            "source": null,
            "license": null,
            "links": null,
            "manifest_path": root.join("cidx/Cargo.toml"),
            "authors": [],
            "repository": null,
            "targets": [{"kind": ["bin"]}],
        })])
        .collect::<Vec<_>>();
    let deps = crates
        .iter()
        .map(|krate| json!({"pkg": id(krate.name), "dep_kinds": [{"kind": null}]}))
        .collect::<Vec<_>>();
    let mut nodes = vec![json!({"id": "path+fixture#cidx@0.1.0", "deps": deps})];
    nodes.extend(
        crates
            .iter()
            .map(|krate| json!({"id": id(krate.name), "deps": []})),
    );
    let metadata = json!({
        "packages": packages,
        "resolve": {"root": "path+fixture#cidx@0.1.0", "nodes": nodes},
    });
    let path = root.join("metadata.json");
    fs::write(&path, serde_json::to_vec(&metadata).unwrap()).unwrap();
    path
}

const PRINT_NOTICES: &str = r#"scratch=$SCRATCH
foreign_code_list=$FOREIGN_LIST
foreign_notices_dir=$FOREIGN_NOTICES
: >"$scratch/standard-licenses"
check_foreign_code_list
table=$(crate_notices_table "$METADATA")
while IFS=$'\x1f' read -r name crate_version key license dir authors repository links; do
    print_crate_license "$name" "$crate_version" "$key" "$license" "$dir" "$authors" "$repository" "$links"
done <<<"$table"
echo "standard: $(sort -u "$scratch/standard-licenses" | tr '\n' ' ')""#;

struct NoticeFixture {
    scratch: TempDir,
    metadata: PathBuf,
}

impl NoticeFixture {
    fn new(crates: &[Crate<'_>]) -> Self {
        let scratch = TempDir::new().unwrap();
        let metadata = write_metadata(&scratch.path().join("crates"), crates);
        fs::create_dir(scratch.path().join("notices")).unwrap();
        fs::write(
            scratch.path().join("notices/vendored.txt"),
            "Vendored library notice\n",
        )
        .unwrap();
        Self { scratch, metadata }
    }

    fn print(&self, foreign_list: &str) -> Output {
        let list = self.scratch.path().join("foreign-code.tsv");
        fs::write(&list, foreign_list).unwrap();
        let notices = self.scratch.path().join("notices");
        release(
            PRINT_NOTICES,
            None,
            &[
                ("SCRATCH", self.scratch.path()),
                ("METADATA", &self.metadata),
                ("FOREIGN_LIST", &list),
                ("FOREIGN_NOTICES", &notices),
            ],
        )
    }
}

#[test]
fn release_notices_use_shipped_files_then_standard_texts_and_gate_foreign_code() {
    if jq_missing() {
        return;
    }
    let fixture = NoticeFixture::new(&[
        Crate {
            name: "shipped",
            source: None,
            license: "MIT",
            links: None,
            files: &[("LICENSE-MIT", "Shipped license text\n")],
        },
        Crate {
            name: "fallback",
            source: None,
            license: "Apache-2.0 OR MIT",
            links: None,
            files: &[("src/lib.rs", "")],
        },
        Crate {
            name: "vendor-sys",
            source: None,
            license: "MIT",
            links: Some("vendor"),
            files: &[
                ("LICENSE", "Binding license\n"),
                ("vendor/COPYING", "Bundled library license\n"),
                ("vendor/lib.c", "int f(void) { return 0; }\n"),
            ],
        },
        Crate {
            name: "shaders",
            source: None,
            license: "MIT",
            links: None,
            files: &[("LICENSE", "Shader crate license\n"), ("src/k.metal", "")],
        },
        Crate {
            name: "pinned",
            source: Some(GIT_SOURCE),
            license: "MIT",
            links: None,
            files: &[("LICENSE", "Pinned license\n"), ("reference/api.h", "")],
        },
        Crate {
            name: "tables",
            source: None,
            license: "MIT",
            links: None,
            files: &[
                (
                    "src/unicode_tables/LICENSE-UNICODE",
                    "Unicode data license\n",
                ),
                ("src/spin/LICENSE", "Vendored spin license\n"),
                ("src/license.rs", "Source, not a license\n"),
                ("tests/data/LICENSE", "Test data license\n"),
                ("benches/LICENSE", "Bench license\n"),
                ("node_modules/tool/LICENSE", "Build tool license\n"),
            ],
        },
    ]);
    let pinned =
        format!("pinned\t{GIT_SOURCE}\tnone\treference holds headers that are not built.\n");
    let reviewed = format!(
        "# reviewed\n\
         vendor-sys\t1.0.0\tfile\tvendor/COPYING\n\
         shaders\t1.0.0\ttext\tvendored.txt\n{pinned}"
    );

    let notices = stdout(&fixture.print(&reviewed));
    for expected in [
        "fallback 1.0.0\nLicense: Apache-2.0 OR MIT\n\nThe crate ships no license file at its root. Copyright Fixture Author (https://example.invalid/fixture). Used under Apache-2.0;",
        "shipped 1.0.0\nLicense: MIT\n\n--- LICENSE-MIT ---\n\nShipped license text\n",
        "--- LICENSE ---\n\nBinding license\n\n--- vendor/COPYING ---\n\nBundled library license\n",
        "--- LICENSE ---\n\nShader crate license\n\n--- bundled code ---\n\nVendored library notice\n",
        "tables 1.0.0\nLicense: MIT\n\nThe crate ships no license file at its root. Copyright Fixture Author (https://example.invalid/fixture). Used under MIT;",
        "\n--- src/spin/LICENSE ---\n\nVendored spin license\n\n--- src/unicode_tables/LICENSE-UNICODE ---\n\nUnicode data license\n",
        "standard: Apache-2.0 MIT \n",
    ] {
        assert!(
            notices.contains(expected),
            "missing {expected:?} in\n{notices}"
        );
    }
    for absent in [
        "Source, not a license",
        "Test data license",
        "Bench license",
        "Build tool license",
        "bundled code: vendor/COPYING",
    ] {
        assert!(!notices.contains(absent), "{absent:?} in\n{notices}");
    }

    let others = "vendor-sys\t1.0.0\tfile\tvendor/COPYING\nshaders\t1.0.0\ttext\tvendored.txt\n";
    let pinned_rev =
        "pinned git+ssh://git@example.invalid/vendored?rev=abc123#abc123 bundles foreign code";
    for (list, error) in [
        (
            format!("shaders\t1.0.0\ttext\tvendored.txt\n{pinned}"),
            "vendor-sys 1.0.0 bundles foreign code and has no reviewed row",
        ),
        (
            format!("vendor-sys\t1.0.0\tfile\tvendor/COPYING\n{pinned}"),
            "shaders 1.0.0 bundles foreign code and has no reviewed row",
        ),
        (
            format!(
                "vendor-sys\t0.9.0\tfile\tvendor/COPYING\nshaders\t1.0.0\ttext\tvendored.txt\n{pinned}"
            ),
            "vendor-sys 1.0.0 bundles foreign code and has no reviewed row",
        ),
        (
            format!("{others}pinned\t1.0.0\tnone\treviewed by version only.\n"),
            pinned_rev,
        ),
        (
            format!("{others}{}", pinned.replace("abc123", "def456")),
            pinned_rev,
        ),
        (
            format!(
                "vendor-sys\t1.0.0\tfile\tvendor/MISSING\nshaders\t1.0.0\ttext\tvendored.txt\n{pinned}"
            ),
            "vendor-sys 1.0.0 has no vendor/MISSING",
        ),
        ("vendor-sys\t1.0.0\tfile\n".to_owned(), "is malformed"),
    ] {
        let output = fixture.print(&list);
        assert!(!output.status.success(), "{list:?} passed");
        assert!(stderr(&output).contains(error), "{}", stderr(&output));
    }
}

#[test]
fn release_notices_leave_out_proc_macros_and_what_only_they_use() {
    if jq_missing() {
        return;
    }
    let package = |name: &str, kinds: &[&str]| {
        json!({
            "id": name,
            "name": name,
            "version": "1.0.0",
            "source": CRATES_IO,
            "license": "MIT",
            "links": null,
            "manifest_path": format!("/crates/{name}/Cargo.toml"),
            "authors": [],
            "repository": null,
            "targets": kinds.iter().map(|kind| json!({"kind": [kind]})).collect::<Vec<_>>(),
        })
    };
    let node = |name: &str, deps: &[&str]| {
        let deps = deps
            .iter()
            .map(|dep| json!({"pkg": dep, "dep_kinds": [{"kind": null}]}))
            .collect::<Vec<_>>();
        json!({"id": name, "deps": deps})
    };
    let metadata = json!({
        "packages": [
            package("cidx", &["bin"]),
            package("derive", &["proc-macro", "custom-build"]),
            package("syn", &["lib"]),
            package("shared", &["lib"]),
            package("runtime", &["lib"]),
        ],
        "resolve": {"root": "cidx", "nodes": [
            node("cidx", &["derive", "shared"]),
            node("derive", &["syn", "shared"]),
            node("syn", &[]),
            node("shared", &["runtime"]),
            node("runtime", &[]),
        ]},
    });
    let scratch = TempDir::new().unwrap();
    let path = scratch.path().join("metadata.json");
    fs::write(&path, serde_json::to_vec(&metadata).unwrap()).unwrap();
    let output = release(
        r#"crate_notices_table "$METADATA" | cut -d $'\x1f' -f 1"#,
        None,
        &[("METADATA", &path)],
    );
    assert_eq!(stdout(&output), "runtime\nshared\n");
}

#[test]
fn release_notices_gate_crates_that_ship_prebuilt_binaries() {
    if jq_missing() {
        return;
    }
    for blob in [
        "lib/libvendor.a",
        "kernels/default.metallib",
        "lib/libvendor.dylib",
    ] {
        let fixture = NoticeFixture::new(&[Crate {
            name: "prebuilt",
            source: None,
            license: "MIT",
            links: None,
            files: &[("LICENSE", "Prebuilt crate license\n"), (blob, "")],
        }]);
        let output = fixture.print("");
        assert!(!output.status.success(), "{blob} passed unreviewed");
        assert!(
            stderr(&output).contains("prebuilt 1.0.0 bundles foreign code"),
            "{}",
            stderr(&output)
        );
        stdout(&fixture.print("prebuilt\t1.0.0\tnone\tThe blob is not linked.\n"));
    }
}

#[test]
fn release_notices_refuse_an_unknown_license_and_a_graph_missing_core_crates() {
    if jq_missing() {
        return;
    }
    let fixture = NoticeFixture::new(&[Crate {
        name: "copyleft",
        source: None,
        license: "GPL-3.0-only",
        links: None,
        files: &[("src/lib.rs", "")],
    }]);
    let output = fixture.print("");
    assert!(!output.status.success());
    assert!(
        stderr(&output).contains(
            "copyleft 1.0.0 ships no license file at its root and declares 'GPL-3.0-only', which has no text"
        ),
        "{}",
        stderr(&output)
    );

    let notices = fixture.scratch.path().join("notices.txt");
    fs::write(&notices, "").unwrap();
    let output = release(
        r#"check_notices "$NOTICES" "$(crate_notices_table "$METADATA")""#,
        None,
        &[("NOTICES", &notices), ("METADATA", &fixture.metadata)],
    );
    assert!(!output.status.success());
    assert!(
        stderr(&output).contains("cargo metadata lists only 1 crates"),
        "{}",
        stderr(&output)
    );
}

#[test]
fn release_refuses_a_failing_otool_and_cargo_metadata() {
    let scratch = TempDir::new().unwrap();
    write_executable(&scratch.path().join("otool"), "#!/bin/sh\nexit 0\n");
    write_executable(&scratch.path().join("cargo"), "#!/bin/sh\nexit 3\n");
    let output = release(
        "check_linkage /bin/ls; echo unreachable",
        Some(scratch.path()),
        &[],
    );
    assert!(
        stderr(&output).contains("otool -L lists no libraries for /bin/ls"),
        "{}",
        stderr(&output)
    );
    let output = release(
        r#"requirements=$(variant_requirements cpu /bin/ls) || echo "capture failed""#,
        Some(scratch.path()),
        &[],
    );
    assert_eq!(stdout(&output), "capture failed\n");
    let output = release(
        r#"write_variant_metadata cpu "$OUT"; echo unreachable"#,
        Some(scratch.path()),
        &[("OUT", &scratch.path().join("metadata.json"))],
    );
    assert!(
        stderr(&output).contains("cargo metadata failed for aarch64-apple-darwin-cpu"),
        "{}",
        stderr(&output)
    );
    assert!(!String::from_utf8_lossy(&output.stdout).contains("unreachable"));
}

/// Compiles `main.c` into `name` under `dir` with `flags`, linking a stub `libmlxc` when asked.
fn compiled_binary(dir: &Path, name: &str, flags: &[&str]) -> std::path::PathBuf {
    let source = dir.join("main.c");
    fs::write(&source, "int main(void) { return 0; }\n").unwrap();
    let binary = dir.join(name);
    let status = Command::new("cc")
        .current_dir(dir)
        .arg("-o")
        .arg(&binary)
        .arg(&source)
        .args(flags)
        .status()
        .expect("cc builds the fixture binary");
    assert!(status.success());
    binary
}

#[test]
fn release_refuses_mlx_linkage_and_any_rpath() {
    let scratch = TempDir::new().unwrap();
    let dir = scratch.path();
    fs::write(
        dir.join("stub.c"),
        "int mlx_version(void *s) { (void)s; return 0; }\n",
    )
    .unwrap();
    let status = Command::new("cc")
        .current_dir(dir)
        .args([
            "-dynamiclib",
            "-install_name",
            "@rpath/libmlxc.dylib",
            "-o",
            "libmlxc.dylib",
            "stub.c",
        ])
        .status()
        .unwrap();
    assert!(status.success());
    let ollama = "/Applications/Ollama.app/Contents/Resources/mlx_metal_v3";
    let cases = [
        (
            compiled_binary(
                dir,
                "linked",
                &["-L.", "-lmlxc", "-Wl,-rpath", &format!("-Wl,{ollama}")],
            ),
            "links @rpath/libmlxc.dylib; the MLX runtime must load at run time",
        ),
        (
            compiled_binary(dir, "rpath", &["-Wl,-rpath", &format!("-Wl,{ollama}")]),
            "has rpaths it must not need: /Applications/Ollama.app/Contents/Resources/mlx_metal_v3",
        ),
    ];
    for (binary, refusal) in cases {
        let output = release(
            r#"check_linkage "$BINARY"; echo unreachable"#,
            None,
            &[("BINARY", &binary)],
        );
        assert!(stderr(&output).contains(refusal), "{}", stderr(&output));
        assert!(!String::from_utf8_lossy(&output.stdout).contains("unreachable"));
    }
    let plain = compiled_binary(dir, "plain", &[]);
    let output = release(
        r#"check_linkage "$BINARY" && echo linked"#,
        None,
        &[("BINARY", &plain)],
    );
    assert_eq!(stdout(&output), "linked\n", "{}", stderr(&output));
}

#[test]
fn release_builds_with_only_the_allowed_caller_variables() {
    let scratch = TempDir::new().unwrap();
    let capture = scratch.path().join("capture");
    write_executable(
        &scratch.path().join("cargo"),
        &format!(
            "#!/bin/sh\n/usr/bin/env >'{0}.env'\nprintf '%s\\n' \"$@\" >'{0}.args'\n",
            capture.display()
        ),
    );
    let output = release(
        "commit=0123456789abcdef source_date_epoch=1700000000\nbuild_variant cpu",
        Some(scratch.path()),
        &[
            ("RUSTFLAGS", Path::new("--cfg evil")),
            ("CARGO_ENCODED_RUSTFLAGS", Path::new("--cfg\u{1f}evil")),
            ("CFLAGS", Path::new("-DEVIL")),
            ("CC", Path::new("/evil/cc")),
            ("MLX_LIB_DIR", Path::new("/evil/mlx")),
            ("CARGO_BUILD_TARGET", Path::new("x86_64-apple-darwin")),
            ("RUSTC_WRAPPER", Path::new("/evil/wrapper")),
            ("SSH_AUTH_SOCK", Path::new("/agent.sock")),
        ],
    );
    assert!(output.status.success(), "{}", stderr(&output));
    let environment = fs::read_to_string(capture.with_extension("env")).unwrap();
    let variables = environment
        .lines()
        .map(|line| line.split_once('=').unwrap())
        .collect::<std::collections::BTreeMap<_, _>>();
    for (name, value) in [
        ("CARGO_ENCODED_RUSTFLAGS", ""),
        ("RUSTC_WRAPPER", ""),
        ("RUSTC_WORKSPACE_WRAPPER", ""),
        ("CIDX_BUILD_COMMIT", "0123456789abcdef"),
        ("SOURCE_DATE_EPOCH", "1700000000"),
        ("SSH_AUTH_SOCK", "/agent.sock"),
    ] {
        assert_eq!(
            variables.get(name),
            Some(&value),
            "{name} in\n{environment}"
        );
    }
    // The stub shell adds PWD, SHLVL and _ itself.
    let allowed = [
        "HOME",
        "PATH",
        "TMPDIR",
        "USER",
        "LOGNAME",
        "CARGO_HOME",
        "RUSTUP_HOME",
        "SSH_AUTH_SOCK",
        "CARGO_ENCODED_RUSTFLAGS",
        "RUSTC_WRAPPER",
        "RUSTC_WORKSPACE_WRAPPER",
        "CIDX_BUILD_COMMIT",
        "SOURCE_DATE_EPOCH",
        "PWD",
        "SHLVL",
        "_",
    ];
    for name in variables.keys() {
        assert!(allowed.contains(name), "{name} reached the build");
    }
    let args = fs::read_to_string(capture.with_extension("args")).unwrap();
    assert!(
        args.contains("build\n") && args.contains("--locked\n--target\naarch64-apple-darwin\n"),
        "{args}"
    );
}

#[test]
fn release_packages_the_same_stage_to_the_same_bytes() {
    let scratch = TempDir::new().unwrap();
    let stage = scratch.path().join("stage");
    fs::create_dir_all(stage.join("bin")).unwrap();
    write_executable(&stage.join("bin/cidx"), FIXTURE_BINARY);
    for doc in ["LICENSE", "README.md", "THIRD-PARTY-LICENSES.txt"] {
        fs::write(stage.join(doc), doc).unwrap();
    }
    let package = |stage: &Path, output: &str| {
        let output = scratch.path().join(output);
        let run = release(
            r#"source_date_epoch=1700000000
               write_tarball "$STAGE" "$OUTPUT"
               [[ "$(tar -tzf "$OUTPUT" | LC_ALL=C sort | tr '\n' ' ')" == "$PACKAGE_ENTRIES" ]] || echo "wrong entries""#,
            None,
            &[("STAGE", stage), ("OUTPUT", &output)],
        );
        assert_eq!(stdout(&run), "");
        fs::read(output).unwrap()
    };
    let first = package(&stage, "first.tar.gz");

    let moved = scratch.path().join("moved");
    fs::rename(&stage, &moved).unwrap();
    for (file, mode) in [("bin/cidx", 0o700), ("LICENSE", 0o600), ("bin", 0o700)] {
        fs::set_permissions(moved.join(file), fs::Permissions::from_mode(mode)).unwrap();
    }
    let touched = Command::new("touch")
        .args(["-t", "202001020304.05"])
        .arg(moved.join("README.md"))
        .arg(moved.join("bin/cidx"))
        .status()
        .unwrap();
    assert!(touched.success());
    assert!(
        first == package(&moved, "second.tar.gz"),
        "the tarballs differ"
    );
}

#[test]
fn release_refuses_wrangler_configs_and_variables() {
    let scratch = TempDir::new().unwrap();
    let nested = scratch.path().join("a/b");
    fs::create_dir_all(&nested).unwrap();
    let check = |envs: &[(&str, &str)]| {
        let mut command = script_command("/bin/bash");
        for (name, _) in std::env::vars_os() {
            let bytes = name.as_encoded_bytes();
            if bytes.starts_with(b"CLOUDFLARE_") || bytes.starts_with(b"WRANGLER_") {
                command.env_remove(name);
            }
        }
        command
            .current_dir(REPOSITORY)
            .env("DIR", &nested)
            .envs(envs.iter().copied())
            .args([
                "-c",
                r#"source scripts/release.sh; check_wrangler_context "$DIR" && echo clean"#,
            ])
            .output()
            .unwrap()
    };
    assert_eq!(stdout(&check(&[])), "clean\n");
    let auth = [
        ("CLOUDFLARE_API_TOKEN", "x"),
        ("CLOUDFLARE_ACCOUNT_ID", "y"),
    ];
    assert_eq!(stdout(&check(&auth)), "clean\n");

    for name in ["WRANGLER_LOG", "CLOUDFLARE_API_BASE_URL"] {
        let output = check(&[(name, "x")]);
        assert!(
            stderr(&output).contains(&format!("unset {name}")),
            "{}",
            stderr(&output)
        );
    }
    for config in ["a/.wrangler/deploy/config.json", "wrangler.toml"] {
        let path = scratch.path().join(config);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, "").unwrap();
        let output = check(&[]);
        assert!(
            stderr(&output).contains(&format!("found {}", path.display())),
            "{}",
            stderr(&output)
        );
        fs::remove_file(path).unwrap();
    }
}

const STUB_CURL: &str = r#"#!/bin/bash
# Serves $FAKE_CDN as https://cdn.fugl.dev: HEAD prints the status, GET copies the file.
url=${@: -1}
key=${url#https://cdn.fugl.dev/}
key=${key%%\?*}
head=false out=""
while (($#)); do
    case $1 in --head) head=true ;; --output) out=$2; shift ;; esac
    shift
done
if $head; then
    if [[ -f "$FAKE_CDN/$key" ]]; then printf 200; else printf 404; fi
    exit 0
fi
[[ -f "$FAKE_CDN/$key" ]] || exit 22
cp "$FAKE_CDN/$key" "$out"
"#;

const STUB_WRANGLER: &str = r#"#!/bin/bash
# Records each put and stores the object in $FAKE_CDN, and fails the put of the key that
# $FAKE_CDN.fail names.
key=${4#fugl-cdn/}
if [[ -f "$FAKE_CDN.fail" && "$(cat "$FAKE_CDN.fail")" == "$key" ]]; then echo "stub put of $key failed" >&2; exit 1; fi
echo "$4" >>"$FAKE_CDN.puts"
mkdir -p "$(dirname "$FAKE_CDN/$key")"
cp "$6" "$FAKE_CDN/$key"
"#;

#[test]
fn release_never_replaces_an_uploaded_object_and_resumes_only_matching_ones() {
    let scratch = TempDir::new().unwrap();
    let stubs = scratch.path().join("stubs");
    fs::create_dir(&stubs).unwrap();
    write_executable(&stubs.join("curl"), STUB_CURL);
    write_executable(&stubs.join("wrangler"), STUB_WRANGLER);
    let cdn = scratch.path().join("cdn");
    let release_key = format!("cidx/releases/{VERSION}");
    let local = scratch.path().join("local");
    fs::create_dir_all(cdn.join(&release_key)).unwrap();
    fs::create_dir(&local).unwrap();
    for name in ["mlx.tar.gz", "cpu.tar.gz", "manifest.json"] {
        fs::write(local.join(name), name).unwrap();
    }
    fs::write(cdn.join(&release_key).join("mlx.tar.gz"), "mlx.tar.gz").unwrap();
    let uploads = format!(
        r#"scratch=$SCRATCH
for name in mlx.tar.gz cpu.tar.gz manifest.json; do
    printf '%s\t%s\tcache\ttype\n' "{release_key}/$name" "$LOCAL/$name"
done | upload_release_objects"#
    );
    let run = |resume: bool| {
        release(
            &format!("resume={resume}\n{uploads}"),
            Some(&stubs),
            &[
                ("SCRATCH", scratch.path()),
                ("LOCAL", &local),
                ("FAKE_CDN", &cdn),
            ],
        )
    };
    let puts = || fs::read_to_string(scratch.path().join("cdn.puts")).unwrap_or_default();

    let output = run(false);
    assert!(!output.status.success());
    assert!(stderr(&output).contains("appeared during this run; refusing to replace it"));
    assert_eq!(puts(), "");

    stdout(&run(true));
    assert_eq!(
        puts(),
        format!("fugl-cdn/{release_key}/cpu.tar.gz\nfugl-cdn/{release_key}/manifest.json\n")
    );

    fs::write(cdn.join(&release_key).join("manifest.json"), "other bytes").unwrap();
    let output = run(true);
    assert!(!output.status.success());
    assert!(
        stderr(&output).contains("manifest.json differs from"),
        "{}",
        stderr(&output)
    );
}

#[test]
fn release_stops_before_the_manifest_when_a_put_fails() {
    let scratch = TempDir::new().unwrap();
    let stubs = scratch.path().join("stubs");
    fs::create_dir(&stubs).unwrap();
    write_executable(&stubs.join("curl"), STUB_CURL);
    write_executable(&stubs.join("wrangler"), STUB_WRANGLER);
    let cdn = scratch.path().join("cdn");
    let local = scratch.path().join("local");
    fs::create_dir(&cdn).unwrap();
    fs::create_dir(&local).unwrap();
    let release_key = format!("cidx/releases/{VERSION}");
    for name in ["mlx.tar.gz", "cpu.tar.gz", "manifest.json"] {
        fs::write(local.join(name), name).unwrap();
    }
    fs::write(
        scratch.path().join("cdn.fail"),
        format!("{release_key}/cpu.tar.gz"),
    )
    .unwrap();
    let output = release(
        &format!(
            r#"resume=false scratch=$SCRATCH
for name in mlx.tar.gz cpu.tar.gz manifest.json; do
    printf '%s\t%s\tcache\ttype\n' "{release_key}/$name" "$LOCAL/$name"
done | upload_release_objects
echo "continued after the failed put""#
        ),
        Some(&stubs),
        &[
            ("SCRATCH", scratch.path()),
            ("LOCAL", &local),
            ("FAKE_CDN", &cdn),
        ],
    );
    assert_fails_with(&output, "stub put of");
    assert!(
        output.stdout.is_empty(),
        "{}",
        String::from_utf8_lossy(&output.stdout)
    );
    assert_eq!(
        fs::read_to_string(scratch.path().join("cdn.puts")).unwrap(),
        format!("fugl-cdn/{release_key}/mlx.tar.gz\n")
    );
    assert!(!cdn.join(&release_key).join("manifest.json").exists());
}

/// A canned response: request path without its query, status and body.
type Route = (String, u16, Vec<u8>);

/// The status and body for a request path without its query.
type Lookup = Box<dyn Fn(&str) -> (u16, Vec<u8>) + Send>;

/// Serves over loopback HTTP until dropped.
struct Server {
    addr: SocketAddr,
    stop: Arc<AtomicBool>,
    worker: Option<JoinHandle<()>>,
}

impl Server {
    /// Serves `routes`, and 404 for any other path.
    fn start(routes: Vec<Route>) -> Self {
        Self::serve(Box::new(move |path| {
            routes
                .iter()
                .find(|(route, _, _)| route == path)
                .map_or((404, Vec::new()), |(_, status, body)| {
                    (*status, body.clone())
                })
        }))
    }

    /// Serves the files under `root` at their relative paths, reading each at request time so
    /// that objects a test adds or removes take effect at once.
    fn serve_dir(root: PathBuf) -> Self {
        Self::serve(Box::new(move |path| {
            let relative = path.trim_start_matches('/');
            if relative.split('/').any(|part| part == "..") {
                return (404, Vec::new());
            }
            fs::read(root.join(relative)).map_or((404, Vec::new()), |body| (200, body))
        }))
    }

    fn serve(lookup: Lookup) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let stopping = Arc::clone(&stop);
        let worker = thread::spawn(move || {
            for stream in listener.incoming() {
                if stopping.load(Ordering::SeqCst) {
                    return;
                }
                // A client that hangs up mid-request fails only its own request.
                if let Ok(stream) = stream {
                    let _ = respond(&stream, &lookup);
                }
            }
        });
        Self {
            addr,
            stop,
            worker: Some(worker),
        }
    }

    fn base_url(&self) -> String {
        format!("http://{}/cidx", self.addr)
    }
}

fn respond(stream: &TcpStream, lookup: &Lookup) -> io::Result<()> {
    stream.set_read_timeout(Some(Duration::from_secs(5)))?;
    let mut request = BufReader::new(stream);
    let mut request_line = String::new();
    request.read_line(&mut request_line)?;
    let mut header = String::new();
    while request.read_line(&mut header)? > 0 && header != "\r\n" {
        header.clear();
    }
    let mut words = request_line.split_whitespace();
    let method = words.next().unwrap_or("");
    let path = words.next().unwrap_or("").split('?').next().unwrap_or("");
    let (status, body) = lookup(path);
    let mut response = stream;
    write!(
        response,
        "HTTP/1.1 {status} Canned\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    )?;
    if method != "HEAD" {
        response.write_all(&body)?;
    }
    Ok(())
}

impl Drop for Server {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        let _ = TcpStream::connect(self.addr);
        let finished = self.worker.take().map(JoinHandle::join);
        // Panicking here while a failed test unwinds would abort the whole test binary.
        if matches!(finished, Some(Err(_))) && !thread::panicking() {
            panic!("the loopback server's worker panicked");
        }
    }
}

const LOOPBACK_CURL: &str = r#"#!/bin/bash
# Sends https://cdn.fugl.dev requests over plain HTTP to the loopback server at $CDN_ORIGIN.
args=()
for arg; do
    case $arg in
    https://cdn.fugl.dev/*) args+=("http://$CDN_ORIGIN/${arg#https://cdn.fugl.dev/}") ;;
    =https) args+=(=http) ;;
    *) args+=("$arg") ;;
    esac
done
exec /usr/bin/curl "${args[@]}"
"#;

/// Runs `script` after sourcing release.sh, with real curl sending its CDN requests to a loopback
/// server for `routes`.
fn release_against_cdn(routes: Vec<Route>, script: &str) -> Output {
    let server = Server::start(routes);
    let stubs = TempDir::new().unwrap();
    write_executable(&stubs.path().join("curl"), LOOPBACK_CURL);
    let origin = server.addr.to_string();
    release(
        script,
        Some(stubs.path()),
        &[("CDN_ORIGIN", Path::new(&origin))],
    )
}

/// Runs `script` after sourcing publish-runtime.sh, with real curl sending its CDN requests to a
/// loopback server for `routes`.
fn publish_runtime_against_cdn(routes: Vec<Route>, script: &str) -> Output {
    let server = Server::start(routes);
    let stubs = TempDir::new().unwrap();
    write_executable(&stubs.path().join("curl"), LOOPBACK_CURL);
    let path = std::env::var("PATH").unwrap();
    script_command("/bin/bash")
        .current_dir(REPOSITORY)
        .env("PATH", format!("{}:{path}", stubs.path().display()))
        .env("CDN_ORIGIN", server.addr.to_string())
        .arg("-c")
        .arg(format!("source scripts/publish-runtime.sh\n{script}"))
        .output()
        .unwrap()
}

#[test]
fn publish_runtime_reports_a_failed_cdn_probe_as_the_failure() {
    let key = "runtimes/mlx/mlx-c-0.8.0-1/libmlxc.dylib";
    let output = publish_runtime_against_cdn(
        vec![(format!("/{key}"), 500, Vec::new())],
        &format!("printf '%s\\tfile\\tcache\\ttype\\n' {key} | pending_uploads"),
    );
    assert_fails_with(&output, "unexpected HTTP 500");
    assert!(
        !stderr(&output).contains("already exists"),
        "{}",
        stderr(&output)
    );
}

fn assert_fails_with(output: &Output, error: &str) {
    assert!(!output.status.success(), "passed: {}", stderr(output));
    assert!(stderr(output).contains(error), "{}", stderr(output));
}

#[test]
fn release_requires_every_release_file_to_be_missing_from_the_cdn() {
    let check = "version=9.9.9 release_dir=/local\ncheck_unpublished && echo unpublished";
    assert_eq!(stdout(&release_against_cdn(vec![], check)), "unpublished\n");
    let manifest = "/cidx/releases/9.9.9/manifest.json";
    for (status, error) in [
        (
            200,
            "https://cdn.fugl.dev/cidx/releases/9.9.9/manifest.json already exists; finish that release with --resume",
        ),
        (
            503,
            "unexpected HTTP 503 from https://cdn.fugl.dev/cidx/releases/9.9.9/manifest.json",
        ),
    ] {
        let output = release_against_cdn(vec![(manifest.into(), status, Vec::new())], check);
        assert_fails_with(&output, error);
    }
}

#[test]
fn release_reads_the_published_latest_version_and_refuses_a_malformed_one() {
    if jq_missing() {
        return;
    }
    let latest = "/cidx/releases/latest.json";
    let check = "published_latest_version; echo \"exit $?\"";
    assert_eq!(stdout(&release_against_cdn(vec![], check)), "exit 0\n");
    let published = br#"{"version": "1.2.3", "manifest": "elsewhere"}"#.to_vec();
    assert_eq!(
        stdout(&release_against_cdn(
            vec![(latest.into(), 200, published)],
            check
        )),
        "1.2.3\nexit 0\n"
    );
    for (status, body, error) in [
        (200, &b"<html>moved</html>"[..], "latest.json is not JSON"),
        (
            200,
            br#"{"version": "1.2"}"#,
            "latest.json names an invalid version '1.2'",
        ),
        (200, b"{}", "latest.json names an invalid version ''"),
        (500, b"", "unexpected HTTP 500"),
    ] {
        let output = release_against_cdn(vec![(latest.into(), status, body.to_vec())], check);
        assert_fails_with(&output, error);
    }
}

#[test]
fn release_resumes_only_a_local_tree_that_matches_its_manifest() {
    if jq_missing() {
        return;
    }
    let scratch = TempDir::new().unwrap();
    let release_dir = scratch.path().join("release");
    fs::create_dir(&release_dir).unwrap();
    let check = "version=9.9.9 commit=c0ffee release_dir=$RELEASE_DIR\n\
                 check_resumable && echo resumable";
    let run = || release(check, None, &[("RELEASE_DIR", &release_dir)]);
    assert_fails_with(&run(), "/manifest.json to resume");

    let targets = ["aarch64-apple-darwin-mlx", "aarch64-apple-darwin-cpu"];
    let write_manifest = |version: &str, commit: &str| {
        let entries = targets
            .iter()
            .map(|target| {
                let tarball = format!("{target} bytes");
                (
                    target.to_string(),
                    json!({"sha256": format!("{:x}", Sha256::digest(tarball.as_bytes()))}),
                )
            })
            .collect::<serde_json::Map<_, _>>();
        let manifest = json!({"version": version, "git_sha": commit, "targets": entries});
        fs::write(
            release_dir.join("manifest.json"),
            serde_json::to_vec(&manifest).unwrap(),
        )
        .unwrap();
    };
    write_manifest("9.9.9", "deadbeef");
    assert_fails_with(&run(), "describes another version or commit");
    write_manifest("9.9.8", "c0ffee");
    assert_fails_with(&run(), "describes another version or commit");

    write_manifest("9.9.9", "c0ffee");
    assert_fails_with(&run(), "error: missing ");
    for target in targets {
        fs::write(
            release_dir.join(format!("cidx-9.9.9-{target}.tar.gz")),
            format!("{target} bytes"),
        )
        .unwrap();
    }
    assert_eq!(stdout(&run()), "resumable\n");
    fs::write(
        release_dir.join("cidx-9.9.9-aarch64-apple-darwin-cpu.tar.gz"),
        "other bytes",
    )
    .unwrap();
    assert_fails_with(&run(), "does not match");
}

fn git(repository: &Path, args: &[&str]) -> String {
    let output = isolate_git(&mut Command::new("git"))
        .current_dir(repository)
        .args([
            "-c",
            "user.name=Fixture",
            "-c",
            "user.email=fixture@example.invalid",
            "-c",
            "core.hooksPath=/dev/null",
        ])
        .args(args)
        .output()
        .unwrap();
    stdout(&output).trim().to_owned()
}

#[test]
fn release_requires_a_pushed_tag_on_a_commit_reachable_from_rust_main() {
    let scratch = TempDir::new().unwrap();
    let origin = scratch.path().join("origin.git");
    let work = scratch.path().join("work");
    fs::create_dir_all(work.join("scripts")).unwrap();
    git(
        scratch.path(),
        &["init", "-q", "--bare", origin.to_str().unwrap()],
    );
    git(&work, &["init", "-q", "-b", "rust/main"]);
    fs::copy(
        Path::new(REPOSITORY).join("scripts/release.sh"),
        work.join("scripts/release.sh"),
    )
    .unwrap();
    git(&work, &["add", "scripts"]);
    git(&work, &["commit", "-q", "-m", "release"]);
    git(
        &work,
        &["remote", "add", "origin", origin.to_str().unwrap()],
    );
    git(&work, &["push", "-q", "origin", "rust/main"]);
    let check = |version: &str| {
        release_in(
            &work,
            &format!(
                "version={version} commit=$(git rev-parse HEAD)\n\
                 check_release_commit && echo releasable"
            ),
            None,
            &[],
        )
    };

    git(&work, &["tag", "v9.9.9"]);
    git(&work, &["push", "-q", "origin", "v9.9.9"]);
    assert_eq!(stdout(&check("9.9.9")), "releasable\n");

    git(&work, &["checkout", "-q", "-b", "side"]);
    git(&work, &["commit", "-q", "--allow-empty", "-m", "unmerged"]);
    assert_fails_with(&check("9.9.8"), "HEAD is not tagged v9.9.8");
    git(&work, &["tag", "v9.9.8"]);
    assert_fails_with(&check("9.9.8"), "origin has no tag v9.9.8 at HEAD");
    git(&work, &["push", "-q", "origin", "v9.9.8"]);
    assert_fails_with(
        &check("9.9.8"),
        "HEAD is not reachable from origin/rust/main",
    );
}

/// A synthetic release on a loopback server, and stubs that make this Mac look like any platform.
struct Install {
    scratch: TempDir,
    server: Server,
}

const TARGET: &str = "aarch64-apple-darwin-mlx";

impl Install {
    fn new(edit_manifest: impl FnOnce(&mut Value)) -> Self {
        Self::with_stage(|_| {}, edit_manifest)
    }

    fn with_stage(edit_stage: impl FnOnce(&Path), edit_manifest: impl FnOnce(&mut Value)) -> Self {
        let scratch = TempDir::new().unwrap();
        let stage = scratch.path().join("stage");
        fs::create_dir_all(stage.join("bin")).unwrap();
        write_executable(&stage.join("bin/cidx"), FIXTURE_BINARY);
        for doc in ["LICENSE", "README.md", "THIRD-PARTY-LICENSES.txt"] {
            fs::write(stage.join(doc), doc).unwrap();
        }
        edit_stage(&stage);
        let file = format!("cidx-{VERSION}-{TARGET}.tar.gz");
        let tarball = scratch.path().join(&file);
        let status = Command::new("tar")
            .env("COPYFILE_DISABLE", "1")
            .arg("-czf")
            .arg(&tarball)
            .arg("-C")
            .arg(&stage)
            .args(["bin", "LICENSE", "README.md", "THIRD-PARTY-LICENSES.txt"])
            .status()
            .unwrap();
        assert!(status.success());
        let bytes = fs::read(&tarball).unwrap();
        let mut manifest = json!({
            "name": "cidx",
            "version": VERSION,
            "targets": {TARGET: {
                "file": file,
                "sha256": format!("{:x}", Sha256::digest(&bytes)),
                "size": bytes.len(),
                "minimum_macos": "11.0",
                "requirements": ["macOS 11.0 or later on Apple Silicon (arm64)"],
            }},
        });
        edit_manifest(&mut manifest);
        let release = format!("/cidx/releases/{VERSION}");
        let server = Server::start(vec![
            (
                "/cidx/releases/latest.json".into(),
                200,
                serde_json::to_vec(&json!({"version": VERSION, "manifest": "ignored"})).unwrap(),
            ),
            (
                format!("{release}/manifest.json"),
                200,
                serde_json::to_vec(&manifest).unwrap(),
            ),
            (format!("{release}/{file}"), 200, bytes),
        ]);

        let stubs = scratch.path().join("stubs");
        fs::create_dir(&stubs).unwrap();
        write_executable(
            &stubs.join("uname"),
            "#!/bin/sh\ncase \"$1\" in -s) echo \"${FAKE_OS:-Darwin}\" ;; -m) echo \"${FAKE_ARCH:-arm64}\" ;; esac\n",
        );
        write_executable(
            &stubs.join("sysctl"),
            "#!/bin/sh\ncase \"$2\" in hw.optional.arm64) echo \"${FAKE_ARM64:-1}\" ;; sysctl.proc_translated) echo \"${FAKE_TRANSLATED:-0}\" ;; *) exit 1 ;; esac\n",
        );
        write_executable(
            &stubs.join("sw_vers"),
            "#!/bin/sh\necho \"${FAKE_MACOS:-15.0}\"\n",
        );
        fs::create_dir(scratch.path().join("tmp")).unwrap();
        Self { scratch, server }
    }

    fn prefix(&self) -> PathBuf {
        self.scratch.path().join("prefix")
    }

    fn run(&self, args: &[&str], envs: &[(&str, &str)]) -> Output {
        self.run_script(
            &Path::new(REPOSITORY).join("scripts/install.sh"),
            args,
            envs,
        )
    }

    fn run_script(&self, script: &Path, args: &[&str], envs: &[(&str, &str)]) -> Output {
        let path = std::env::var("PATH").unwrap();
        script_command("/bin/sh")
            .arg(script)
            .arg("--prefix")
            .arg(self.prefix())
            .args(args)
            .env(
                "PATH",
                format!("{}:{path}", self.scratch.path().join("stubs").display()),
            )
            .env("TMPDIR", self.scratch.path().join("tmp"))
            .env("HOME", self.scratch.path())
            .envs(envs.iter().copied())
            .output()
            .unwrap()
    }

    fn installed(&self) -> bool {
        self.prefix().join("bin/cidx").exists()
    }
}

#[test]
fn install_reads_the_latest_version_and_installs_the_binary_and_notices() {
    let install = Install::new(|_| {});
    let output = install.run(&["--base-url", &install.server.base_url()], &[]);
    assert!(output.status.success(), "{}", stderr(&output));
    assert!(stderr(&output).contains("cidx 9.9.9 (fixture)"));
    let installed = Command::new(install.prefix().join("bin/cidx"))
        .output()
        .unwrap();
    assert_eq!(stdout(&installed), "cidx 9.9.9 (fixture)\n");
    for doc in ["LICENSE", "README.md", "THIRD-PARTY-LICENSES.txt"] {
        assert_eq!(
            fs::read_to_string(install.prefix().join("share/doc/cidx").join(doc)).unwrap(),
            doc
        );
    }
    let leftovers = fs::read_dir(install.prefix().join("bin")).unwrap().count();
    assert_eq!(leftovers, 1);
}

/// `cidx runtime status` output, in the shape an mlx build prints, for each state the installer
/// reports.
const STATUS_VERIFIED: &str = r#"{
  "runtime": {
    "value": "/Applications/Ollama.app/Contents/Resources/mlx_metal_v3",
    "source": "Ollama",
    "verification": "sha256",
    "loaded": false,
    "mlx_version": "0.32.4-82-gfc344c9",
    "package": "mlx/mlx-c-0.8.0-1"
  },
  "cached": []
}"#;
const STATUS_UNPINNED: &str = r#"{
  "runtime": {
    "value": "/opt/mlx",
    "source": "CIDX_MLX_DIR",
    "verification": "unpinned",
    "loaded": false,
    "package": "mlx/mlx-c-0.8.0-1",
    "warning": "CIDX_MLX_DIR names an unpinned MLX runtime in /opt/mlx: cidx runs it without checking its digests and tries no other place"
  },
  "cached": []
}"#;
const STATUS_RELATIVE_MLX_DIR: &str = r#"{
  "runtime": {
    "value": null,
    "source": "none",
    "loaded": false,
    "package": "mlx/mlx-c-0.8.0-1",
    "error": "no usable MLX runtime: CIDX_MLX_DIR must name an absolute directory, not rel. Set CIDX_MLX_DIR to an absolute path, or unset it to use Ollama's runtime or the package cidx runtime fetch installs"
  },
  "cached": []
}"#;
const STATUS_MISSING_MLX_DIR: &str = r#"{
  "runtime": {
    "value": null,
    "source": "none",
    "loaded": false,
    "package": "mlx/mlx-c-0.8.0-1",
    "error": "no usable MLX runtime: CIDX_MLX_DIR is set, so cidx tried only /opt/nope and no other place: no MLX runtime found; looked for libmlxc.dylib in /opt/nope. Unset CIDX_MLX_DIR to use Ollama's runtime or the package cidx runtime fetch installs"
  },
  "cached": []
}"#;
const STATUS_NONE: &str = r#"{
  "runtime": {
    "value": null,
    "source": "none",
    "loaded": false,
    "package": "mlx/mlx-c-0.8.0-1",
    "error": "no usable MLX runtime: none found in /Applications/Ollama.app/Contents/Resources/mlx_metal_v3, /Users/me/.cidx/runtimes/mlx/mlx-c-0.8.0-1. Run cidx runtime fetch to install one"
  },
  "cached": []
}"#;

/// The installer's stderr after installing a cidx whose `runtime status` prints `status` and
/// exits with `code`.
fn install_reporting(status: &str, code: u8) -> String {
    let install = Install::with_stage(
        |stage| {
            write_executable(
                &stage.join("bin/cidx"),
                &format!(
                    "#!/bin/sh\nif [ \"$1 $2\" = 'runtime status' ]; then\n\
                     cat <<'JSON'\n{status}\nJSON\n\
                     [ {code} -eq 0 ] || echo 'cidx: Not a directory (os error 20)' >&2\n\
                     exit {code}\nfi\necho 'cidx 9.9.9 (fixture)'\n"
                ),
            );
        },
        |_| {},
    );
    let output = install.run(&["--base-url", &install.server.base_url()], &[]);
    assert!(output.status.success(), "{}", stderr(&output));
    stderr(&output)
}

#[test]
fn install_reports_whether_the_installed_cidx_finds_the_tested_runtime() {
    let none = install_reporting(STATUS_NONE, 0);
    assert!(
        none.contains("cidx found no MLX runtime that matches the one it was tested with"),
        "{none}"
    );
    assert!(
        none.contains("Run\ncidx-install: cidx runtime fetch"),
        "{none}"
    );

    let verified = install_reporting(STATUS_VERIFIED, 0);
    assert!(
        verified.contains("cidx found an MLX runtime that matches the one it was tested with"),
        "{verified}"
    );
    assert!(!verified.contains("runtime fetch"), "{verified}");

    let unpinned = install_reporting(STATUS_UNPINNED, 0);
    assert!(
        unpinned.contains("CIDX_MLX_DIR names the MLX runtime cidx loads"),
        "{unpinned}"
    );
    assert!(!unpinned.contains("runtime fetch"), "{unpinned}");

    for status in [STATUS_RELATIVE_MLX_DIR, STATUS_MISSING_MLX_DIR] {
        let broken = install_reporting(status, 0);
        assert!(
            broken.contains("cidx cannot use the MLX runtime CIDX_MLX_DIR names"),
            "{broken}"
        );
        assert!(
            !broken.contains("Run\ncidx-install: cidx runtime fetch"),
            "{broken}"
        );
    }

    let failed = install_reporting("", 1);
    assert!(
        failed.contains("warning: cidx runtime status failed"),
        "{failed}"
    );
    assert!(!failed.contains("runtime fetch"), "{failed}");
}

#[test]
fn install_accepts_only_https_and_exact_loopback_base_urls() {
    let install = Install::new(|_| {});
    let refused = |url: &str| {
        let output = install.run(&["--version", VERSION, "--base-url", url], &[]);
        assert!(!output.status.success(), "{url} installed");
        stderr(&output).contains("refusing base URL")
    };
    for url in [
        "https://127.0.0.1:1/cidx",
        "http://127.0.0.1:1/cidx",
        "http://localhost:1",
        "http://[::1]:1/cidx",
    ] {
        assert!(!refused(url), "{url} was refused");
    }
    let port = install.server.addr.port();
    for url in [
        format!("http://localhost:{port}@evil.invalid/cidx"),
        format!("http://127.0.0.1:{port}@evil.invalid/cidx"),
        "https://cdn.fugl.dev@evil.invalid/cidx".to_owned(),
        "http://127.0.0.1.evil.invalid/cidx".to_owned(),
        "http://localhostevil/cidx".to_owned(),
        "http://localhost:80evil/cidx".to_owned(),
        "http://localhost?@evil.invalid/".to_owned(),
        "http://evil.invalid/cidx".to_owned(),
        "ftp://127.0.0.1/cidx".to_owned(),
    ] {
        assert!(refused(&url), "{url} was not refused");
    }
    assert!(!install.installed());
}

#[test]
fn install_refuses_bad_versions_tampered_tarballs_and_old_macos() {
    let install = Install::new(|_| {});
    let base_url = install.server.base_url();
    for version in ["1.2", "01.2.3", "1.2.3\n4.5.6", "../9.9.9"] {
        let output = install.run(&["--version", version, "--base-url", &base_url], &[]);
        assert!(!output.status.success());
        assert!(
            stderr(&output).contains("invalid version"),
            "{}",
            stderr(&output)
        );
    }
    let output = install.run(&["--base-url", &base_url], &[("FAKE_MACOS", "10.15.7")]);
    assert!(!output.status.success());
    assert!(
        stderr(&output).contains("needs macOS 11.0 or later; this Mac runs 10.15.7"),
        "{}",
        stderr(&output)
    );
    let output = install.run(&["--prefix", "", "--base-url", &base_url], &[]);
    assert_fails_with(&output, "--prefix needs a directory");
    assert!(!install.installed());

    let unbounded = Install::new(|manifest| {
        manifest["targets"][TARGET]
            .as_object_mut()
            .unwrap()
            .remove("minimum_macos");
    });
    let output = unbounded.run(&["--base-url", &unbounded.server.base_url()], &[]);
    assert!(!output.status.success());
    assert!(
        stderr(&output).contains("lists no minimum macOS for aarch64-apple-darwin-mlx"),
        "{}",
        stderr(&output)
    );
    assert!(!unbounded.installed());

    let tampered = Install::new(|manifest| {
        manifest["targets"][TARGET]["sha256"] = json!("0".repeat(64));
    });
    let output = tampered.run(&["--base-url", &tampered.server.base_url()], &[]);
    assert!(!output.status.success());
    assert!(
        stderr(&output).contains("sha256 mismatch"),
        "{}",
        stderr(&output)
    );
    assert!(!tampered.installed());
}

#[test]
fn install_checks_the_hardware_rather_than_the_shell_architecture() {
    let install = Install::new(|_| {});
    let base_url = install.server.base_url();
    let output = install.run(
        &["--base-url", &base_url],
        &[("FAKE_ARCH", "x86_64"), ("FAKE_TRANSLATED", "1")],
    );
    assert!(output.status.success(), "{}", stderr(&output));
    assert!(stderr(&output).contains("runs under Rosetta"));

    for envs in [
        &[("FAKE_ARCH", "x86_64"), ("FAKE_ARM64", "0")][..],
        &[("FAKE_OS", "Linux"), ("FAKE_ARCH", "aarch64")][..],
    ] {
        let output = install.run(&["--base-url", &base_url], envs);
        assert!(!output.status.success());
        assert!(
            stderr(&output).contains("unsupported platform"),
            "{}",
            stderr(&output)
        );
    }
}

#[test]
fn install_fails_and_installs_nothing_when_the_script_is_truncated() {
    let install = Install::new(|_| {});
    let base_url = install.server.base_url();
    let script = fs::read_to_string(Path::new(REPOSITORY).join("scripts/install.sh")).unwrap();
    let last_line = script.trim_end().rfind('\n').unwrap() + 1;
    assert_eq!(&script[last_line..], "{ main \"$@\"; }\n");
    let middle = script[..script.len() / 2].rfind('\n').unwrap() + 1;
    let truncated = install.scratch.path().join("truncated.sh");
    for cut in [last_line, last_line + "{ main \"$@\";".len(), middle] {
        fs::write(&truncated, &script[..cut]).unwrap();
        let output = install.run_script(&truncated, &["--base-url", &base_url], &[]);
        assert!(!output.status.success(), "cut at {cut} succeeded");
        assert!(!install.installed(), "cut at {cut} installed");
        if cut == last_line {
            assert!(
                stderr(&output).contains("the installer is incomplete"),
                "{}",
                stderr(&output)
            );
        }
    }
}

#[test]
fn install_refuses_a_tarball_holding_a_link_anywhere() {
    for (member, target) in [("README.md", "/etc/hosts"), ("bin/extra", "/")] {
        let install = Install::with_stage(
            |stage| {
                let link = stage.join(member);
                let _ = fs::remove_file(&link);
                std::os::unix::fs::symlink(target, link).unwrap();
            },
            |_| {},
        );
        let output = install.run(&["--base-url", &install.server.base_url()], &[]);
        assert!(!output.status.success(), "{member} link installed");
        assert!(
            stderr(&output).contains("holds a link or special file"),
            "{}",
            stderr(&output)
        );
        assert!(!install.installed());
    }
}

const STUB_RUNTIME_WRANGLER: &str = r#"#!/bin/bash
# Reports $STUB_WRANGLER_VERSION, and records each put with its cache control and content type
# and stores the object under $FAKE_CDN, which the loopback server serves. It fails the put of
# the key that $FAKE_CDN.fail names.
if [[ $1 == --version ]]; then echo "$STUB_WRANGLER_VERSION"; exit 0; fi
key=${4#fugl-cdn/}
if [[ -f "$FAKE_CDN.fail" && "$(cat "$FAKE_CDN.fail")" == "$key" ]]; then echo "stub put of $key failed" >&2; exit 1; fi
shift 4
while (($#)); do
    case $1 in
    --file) file=$2; shift ;;
    --cache-control) cache=$2; shift ;;
    --content-type) type=$2; shift ;;
    esac
    shift
done
printf '%s\t%s\t%s\n' "$key" "$cache" "$type" >>"$FAKE_CDN.puts"
mkdir -p "$(dirname "$FAKE_CDN/$key")"
cp "$file" "$FAKE_CDN/$key"
"#;

const RUNTIME_FILES: [&str; 3] = ["libmlxc.dylib", "libmlx.dylib", "mlx.metallib"];

/// The files the stub cidx requires a runtime package to hold, besides its manifest.
const STUB_PACKAGE_FILES: [&str; 5] = [
    "libmlxc.dylib",
    "libmlx.dylib",
    "mlx.metallib",
    "LICENSE-mlx",
    "NOTICE.md",
];

/// Lists `names` in `dir`'s manifest with the size and SHA-256 cidx runtime package records.
fn write_runtime_manifest(dir: &Path, names: &[&str]) {
    let files: Vec<Value> = names
        .iter()
        .map(|name| {
            let body = fs::read(dir.join(name)).unwrap();
            json!({
                "path": name,
                "size": body.len(),
                "sha256": format!("{:x}", Sha256::digest(&body)),
            })
        })
        .collect();
    fs::write(
        dir.join("manifest.json"),
        serde_json::to_vec_pretty(&json!({ "files": files })).unwrap(),
    )
    .unwrap();
}

/// A synthetic runtime package in the layout cidx runtime package writes.
fn runtime_package(root: &Path) -> PathBuf {
    let dir = root.join("out/runtimes/mlx/mlx-c-0.8.0-1");
    fs::create_dir_all(&dir).unwrap();
    for name in STUB_PACKAGE_FILES {
        fs::write(dir.join(name), format!("synthetic {name}\n")).unwrap();
    }
    write_runtime_manifest(&dir, &STUB_PACKAGE_FILES);
    dir
}

/// A stand-in for an mlx cidx whose pinned digests are those of `package`'s runtime files now.
/// Like cidx, its runtime status selects the package in its data dir only when the files there
/// match those digests, and lists the files a package must hold. It logs each runtime fetch and
/// verify, with the configuration it received, to `log`.
fn stub_cidx(dir: &Path, log: &Path, package: &Path) -> PathBuf {
    let pins = dir.join("pins");
    let digests: String = RUNTIME_FILES
        .iter()
        .map(|file| {
            let digest = Sha256::digest(fs::read(package.join(file)).unwrap());
            format!("{digest:x}  {file}\n")
        })
        .collect();
    fs::write(&pins, digests).unwrap();
    let package_files = serde_json::to_string(&STUB_PACKAGE_FILES).unwrap();
    let path = dir.join("cidx");
    write_executable(
        &path,
        &format!(
            r#"#!/bin/bash
case "$*" in
--version) echo "cidx 0.1.0 (commit 000000000000, features mlx)" ;;
"runtime status")
    dir=$CIDX_DATA_DIR/runtimes/mlx/mlx-c-0.8.0-1
    runtime='"error":"no MLX runtime"'
    if [[ "$(cd "$dir" 2>/dev/null && shasum -a 256 {runtime_files})" == "$(cat {pins:?})" ]]; then
        runtime="\"value\":\"$dir\",\"source\":\"cidx data dir\",\"verification\":\"sha256\""
    fi
    printf '{{"runtime":{{%s,"package":"mlx/mlx-c-0.8.0-1"}},"package_files":%s,"cached":[]}}\n' \
        "$runtime" '{package_files}' ;;
"runtime fetch "* | "runtime verify")
    echo "$* model_base=${{CIDX_MODEL_BASE_URL-unset}} mlx_dir=${{CIDX_MLX_DIR-unset}}" >>{log:?} ;;
*) exit 2 ;;
esac
"#,
            runtime_files = RUNTIME_FILES.join(" "),
        ),
    );
    path
}

#[test]
fn publish_runtime_uploads_immutably_with_the_manifest_last_and_fetches_it_back() {
    if jq_missing() {
        return;
    }
    let scratch = TempDir::new().unwrap();
    let root = scratch.path();
    let package = runtime_package(root);
    let cdn = root.join("cdn");
    fs::create_dir(&cdn).unwrap();
    let server = Server::serve_dir(cdn.clone());
    let origin = server.addr.to_string();
    let stubs = root.join("stubs");
    fs::create_dir(&stubs).unwrap();
    write_executable(&stubs.join("curl"), LOOPBACK_CURL);
    write_executable(&stubs.join("wrangler"), STUB_RUNTIME_WRANGLER);
    let log = root.join("cidx.log");
    let cidx = stub_cidx(&stubs, &log, &package);
    let runs = root.join("runs");
    fs::create_dir(&runs).unwrap();
    let publish = |args: &[&str], wrangler: &str, path: Option<String>| {
        let mut command = script_command("/bin/bash");
        for (name, _) in std::env::vars_os() {
            let name = name.to_string_lossy().into_owned();
            if name.starts_with("CLOUDFLARE_") || name.starts_with("WRANGLER_") {
                command.env_remove(name);
            }
        }
        let path = path
            .unwrap_or_else(|| format!("{}:{}", stubs.display(), std::env::var("PATH").unwrap()));
        command
            .env("PATH", path)
            .env("CDN_ORIGIN", &origin)
            .env("FAKE_CDN", &cdn)
            .env("STUB_WRANGLER_VERSION", wrangler)
            .env("CIDX_RELEASE_SCRATCH", &runs)
            .env("CIDX_MODEL_BASE_URL", "https://elsewhere.invalid/models")
            .env("CIDX_MLX_DIR", "/elsewhere")
            .arg(Path::new(REPOSITORY).join("scripts/publish-runtime.sh"))
            .args(args)
            .output()
            .unwrap()
    };
    let cidx_flag = cidx.to_str().unwrap();
    let package_arg = package.to_str().unwrap();
    let args = ["--cidx", cidx_flag, package_arg];
    let puts = || fs::read_to_string(root.join("cdn.puts")).unwrap_or_default();
    let logged = || fs::read_to_string(&log).unwrap_or_default();
    let prefix = "runtimes/mlx/mlx-c-0.8.0-1";

    let dry = publish(&[&["--dry-run"][..], &args].concat(), "4.118.0", None);
    let printed = stdout(&dry);
    let keys: Vec<&str> = printed
        .lines()
        .filter_map(|line| line.strip_prefix("wrangler r2 object put fugl-cdn/"))
        .map(|rest| rest.split(' ').next().unwrap())
        .collect();
    let expected: Vec<String> = [
        "libmlxc.dylib",
        "libmlx.dylib",
        "mlx.metallib",
        "LICENSE-mlx",
        "NOTICE.md",
        "manifest.json",
    ]
    .iter()
    .map(|name| format!("{prefix}/{name}"))
    .collect();
    assert_eq!(keys, expected, "{printed}");
    assert!(printed.contains("immutable"), "{printed}");
    assert!(
        printed.contains("runtime fetch --base-url https://cdn.fugl.dev/runtimes"),
        "{printed}"
    );
    assert!(
        stderr(&dry).contains("wrangler 4.118.0"),
        "{}",
        stderr(&dry)
    );
    assert_eq!(puts(), "");
    assert_eq!(logged(), "");

    let jq = Command::new("/bin/sh")
        .args(["-c", "command -v jq"])
        .output()
        .unwrap();
    let no_wrangler = root.join("no-wrangler");
    fs::create_dir(&no_wrangler).unwrap();
    write_executable(&no_wrangler.join("curl"), LOOPBACK_CURL);
    std::os::unix::fs::symlink(
        String::from_utf8(jq.stdout).unwrap().trim(),
        no_wrangler.join("jq"),
    )
    .unwrap();
    let missing = publish(
        &args,
        "4.118.0",
        Some(format!("{}:/usr/bin:/bin", no_wrangler.display())),
    );
    assert_fails_with(&missing, "missing required command: wrangler 4.118.0");
    assert_fails_with(
        &publish(&args, "4.0.0", None),
        "wrangler is 4.0.0; this script is pinned to wrangler 4.118.0",
    );
    assert_fails_with(
        &publish(&["--cidx", "cidx", package_arg], "4.118.0", None),
        "--cidx must be an absolute path to an executable",
    );
    let license = package.join("LICENSE-mlx");
    fs::write(&license, "tampered\n").unwrap();
    assert_fails_with(&publish(&args, "4.118.0", None), "does not have the size");
    fs::write(&license, "synthetic LICENSE-mlx\n").unwrap();

    let rebuilt = package.join("libmlx.dylib");
    fs::write(&rebuilt, "another libmlx\n").unwrap();
    write_runtime_manifest(&package, &STUB_PACKAGE_FILES);
    assert_fails_with(
        &publish(&args, "4.118.0", None),
        "against its pinned digests",
    );
    fs::write(&rebuilt, "synthetic libmlx.dylib\n").unwrap();
    fs::remove_file(&license).unwrap();
    let extra = package.join("LICENSE-extra");
    fs::write(&extra, "unexpected\n").unwrap();
    let mut unlisted = STUB_PACKAGE_FILES.to_vec();
    unlisted.retain(|name| *name != "LICENSE-mlx");
    unlisted.push("LICENSE-extra");
    write_runtime_manifest(&package, &unlisted);
    assert_fails_with(
        &publish(&args, "4.118.0", None),
        "requires: unexpected LICENSE-extra missing LICENSE-mlx",
    );
    fs::remove_file(&extra).unwrap();
    fs::write(&license, "synthetic LICENSE-mlx\n").unwrap();
    write_runtime_manifest(&package, &STUB_PACKAGE_FILES);
    assert_eq!(puts(), "");

    let fail = root.join("cdn.fail");
    fs::write(&fail, format!("{prefix}/mlx.metallib")).unwrap();
    assert_fails_with(&publish(&args, "4.118.0", None), "stub put of");
    let attempted: Vec<String> = puts()
        .lines()
        .map(|line| line.split('\t').next().unwrap().to_owned())
        .collect();
    assert_eq!(attempted, expected[..2]);
    assert!(!cdn.join(prefix).join("manifest.json").exists());
    assert_eq!(logged(), "");
    fs::remove_file(&fail).unwrap();
    fs::remove_dir_all(cdn.join("runtimes")).unwrap();
    fs::remove_file(root.join("cdn.puts")).unwrap();

    let published = publish(&args, "4.118.0", None);
    assert!(published.status.success(), "{}", stderr(&published));
    let put_lines: Vec<String> = puts().lines().map(str::to_owned).collect();
    let put_keys: Vec<&str> = put_lines
        .iter()
        .map(|line| line.split('\t').next().unwrap())
        .collect();
    assert_eq!(put_keys, expected);
    assert!(
        put_lines
            .iter()
            .all(|line| line.contains("\tpublic, max-age=31536000, immutable\t")),
        "{put_lines:?}"
    );
    assert!(put_lines.last().unwrap().ends_with("\tapplication/json"));
    assert_eq!(
        fs::read(cdn.join(prefix).join("mlx.metallib")).unwrap(),
        fs::read(package.join("mlx.metallib")).unwrap()
    );
    assert_eq!(
        logged(),
        "runtime fetch --base-url https://cdn.fugl.dev/runtimes model_base=unset mlx_dir=unset\n\
         runtime verify model_base=unset mlx_dir=unset\n"
    );

    assert_fails_with(
        &publish(&args, "4.118.0", None),
        "runtimes/mlx/mlx-c-0.8.0-1/libmlxc.dylib already exists; finish that upload with --resume",
    );
    fs::remove_file(cdn.join(prefix).join("manifest.json")).unwrap();
    fs::remove_file(cdn.join(prefix).join("libmlx.dylib")).unwrap();
    let before = puts();
    let resumed = publish(&[&["--resume"][..], &args].concat(), "4.118.0", None);
    assert!(resumed.status.success(), "{}", stderr(&resumed));
    let added: Vec<String> = puts()[before.len()..]
        .lines()
        .map(|line| line.split('\t').next().unwrap().to_owned())
        .collect();
    assert_eq!(
        added,
        [
            format!("{prefix}/libmlx.dylib"),
            format!("{prefix}/manifest.json")
        ]
    );
    fs::remove_file(cdn.join(prefix).join("manifest.json")).unwrap();
    let before = puts();
    let resume_dry = [&["--resume", "--dry-run"][..], &args].concat();
    let printed = stdout(&publish(&resume_dry, "4.118.0", None));
    let planned: Vec<&str> = printed
        .lines()
        .filter_map(|line| line.strip_prefix("wrangler r2 object put fugl-cdn/"))
        .map(|rest| rest.split(' ').next().unwrap())
        .collect();
    assert_eq!(planned, [format!("{prefix}/manifest.json")], "{printed}");
    fs::write(cdn.join(prefix).join("NOTICE.md"), "other bytes\n").unwrap();
    assert_fails_with(
        &publish(&resume_dry, "4.118.0", None),
        "NOTICE.md differs from",
    );
    assert_eq!(puts(), before);
    assert_fails_with(
        &publish(&[&["--resume"][..], &args].concat(), "4.118.0", None),
        "NOTICE.md differs from",
    );
    assert_eq!(fs::read_dir(&runs).unwrap().count(), 0);
}
