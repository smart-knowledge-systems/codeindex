mod chunks;

use std::error::Error;
use std::ffi::OsStr;
use std::io::{self, Write};
use std::path::PathBuf;
use std::process::ExitCode;

use clap::{Parser, Subcommand};

#[derive(Parser)]
#[command(version, about = "Search tooling for codebases")]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Inspect named declaration spans in a Rust source file.
    Chunks { path: PathBuf },
}

fn run() -> Result<(), Box<dyn Error>> {
    match Cli::parse().command {
        Command::Chunks { path } => {
            if path.extension() != Some(OsStr::new("rs")) {
                return Err(io::Error::other("chunks requires a .rs source file").into());
            }
            let source = std::fs::read_to_string(&path).map_err(|err| {
                io::Error::new(
                    err.kind(),
                    format!("could not read {}: {err}", path.display()),
                )
            })?;
            let report = chunks::extract(&source)?;
            let mut stdout = io::stdout().lock();
            serde_json::to_writer_pretty(&mut stdout, &report)?;
            writeln!(stdout)?;
            Ok(())
        }
    }
}

fn main() -> ExitCode {
    if let Err(err) = run() {
        eprintln!("cidx: {err}");
        return ExitCode::FAILURE;
    }
    ExitCode::SUCCESS
}
