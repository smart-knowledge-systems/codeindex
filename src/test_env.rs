use std::process::Command;

#[path = "../tests/common/mod.rs"]
mod shared;

pub(crate) use shared::HermeticEnv;

/// Reruns `test` in a child of this test binary without configuration variables, for a unit test
/// that reads the process environment in place. Returns whether it did, in which case the child
/// passed and the caller returns.
pub(crate) fn rerun_hermetic(test: &str) -> bool {
    if !shared::inherits_configuration() {
        return false;
    }
    let output = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", test, "--nocapture"])
        .hermetic()
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    true
}
