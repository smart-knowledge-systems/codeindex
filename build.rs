use std::env;

const BUILD_COMMIT_VAR: &str = "CIDX_BUILD_COMMIT";

fn main() {
    if let Some(dir) = env::var_os("DEP_GEMLET_MLX_RUNTIME_DIR") {
        println!(
            "cargo::rustc-link-arg=-Wl,-rpath,{}",
            std::path::Path::new(&dir).display()
        );
    }
    println!("cargo::rerun-if-env-changed={BUILD_COMMIT_VAR}");
    println!("cargo::rustc-env=CIDX_VERSION={}", version_string());
}

fn version_string() -> String {
    let package = env::var("CARGO_PKG_VERSION").expect("cargo sets CARGO_PKG_VERSION");
    let features = feature_label();
    match build_commit() {
        Some(commit) => format!("{package} (commit {}, features {features})", &commit[..12]),
        None => format!("{package} (features {features})"),
    }
}

fn feature_label() -> &'static str {
    if env::var_os("CARGO_FEATURE_MLX").is_some() {
        "mlx"
    } else if env::var_os("CARGO_FEATURE_INFERENCE").is_some() {
        "inference"
    } else {
        "none"
    }
}

fn build_commit() -> Option<String> {
    let commit = env::var(BUILD_COMMIT_VAR)
        .ok()
        .filter(|value| !value.is_empty())?;
    assert!(
        commit.len() == 40
            && commit
                .bytes()
                .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f')),
        "{BUILD_COMMIT_VAR} must be a full 40-character lowercase hexadecimal Git commit"
    );
    Some(commit)
}
