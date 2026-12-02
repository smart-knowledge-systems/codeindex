mod common;

use common::HermeticEnv;

use std::process::Command;

fn expected_features() -> &'static str {
    if cfg!(feature = "mlx") {
        "mlx"
    } else if cfg!(feature = "inference") {
        "inference"
    } else {
        "none"
    }
}

#[test]
fn version_names_package_build_commit_and_features() {
    let output = Command::new(env!("CARGO_BIN_EXE_cidx"))
        .hermetic()
        .arg("--version")
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let package = env!("CARGO_PKG_VERSION");
    let features = expected_features();
    let expected = match option_env!("CIDX_BUILD_COMMIT").filter(|commit| !commit.is_empty()) {
        Some(commit) => format!(
            "cidx {package} (commit {}, features {features})\n",
            &commit[..12]
        ),
        None => format!("cidx {package} (features {features})\n"),
    };
    assert_eq!(String::from_utf8(output.stdout).unwrap(), expected);
}
