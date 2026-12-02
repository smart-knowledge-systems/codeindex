use std::ffi::OsStr;
use std::process::Command;

/// Prefixes of the variables that choose cidx's data directory, database, models and devices,
/// including those read by gemlet.
const CONFIGURATION_PREFIXES: [&str; 4] = ["CIDX_", "QQI_", "GEMMA_", "GEMLET_"];

fn is_configuration(name: &OsStr) -> bool {
    CONFIGURATION_PREFIXES
        .iter()
        .any(|prefix| name.as_encoded_bytes().starts_with(prefix.as_bytes()))
}

/// Removes every configuration variable, inherited or already set on the command, so a test then
/// sets only the ones it needs. Call it before setting them.
pub trait HermeticEnv {
    fn hermetic(&mut self) -> &mut Self;
}

impl HermeticEnv for Command {
    fn hermetic(&mut self) -> &mut Self {
        let inherited = std::env::vars_os().map(|(name, _)| name);
        let explicit = self
            .get_envs()
            .map(|(name, _)| name.to_owned())
            .collect::<Vec<_>>();
        for name in inherited.chain(explicit) {
            if is_configuration(&name) {
                self.env_remove(name);
            }
        }
        self
    }
}

/// Whether the test process itself carries a configuration variable that code under test would
/// read in place.
#[allow(
    dead_code,
    reason = "only the unit tests, which include this file through src/test_env.rs, read it"
)]
pub fn inherits_configuration() -> bool {
    std::env::vars_os().any(|(name, _)| is_configuration(&name))
}
