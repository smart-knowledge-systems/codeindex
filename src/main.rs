mod chunks;
mod commits;
mod secrets;
mod walker;

use std::error::Error;
use std::ffi::OsStr;
use std::io::{self, Write};
use std::path::PathBuf;
use std::process::ExitCode;

use clap::{Parser, Subcommand};
use gemlet::{FullTokenizer, Input};
use serde::Serialize;

#[derive(Parser)]
#[command(version, about = "Search tooling for codebases")]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Split Rust declarations into model-sized document chunks.
    Chunks {
        path: PathBuf,
        /// Use a standalone EmbeddingGemma 2 tokenizer JSON.
        #[arg(long, conflicts_with = "model_dir")]
        tokenizer: Option<PathBuf>,
        /// Locate the tokenizer in an Ollama store or Hugging Face snapshot.
        #[arg(long)]
        model_dir: Option<PathBuf>,
        /// Token budget per chunk, including the document prompt.
        #[arg(long, default_value_t = FullTokenizer::MAX_TOKENS as u16, value_parser = clap::value_parser!(u16).range(1..=FullTokenizer::MAX_TOKENS as i64))]
        max_tokens: u16,
    },
    /// Inspect Rust files eligible for repository indexing.
    Scan {
        #[arg(default_value = ".")]
        path: PathBuf,
    },
    /// List recent Git commit subjects with detected credentials redacted.
    Commits {
        #[arg(default_value = ".")]
        path: PathBuf,
        #[arg(long, default_value_t = 20, value_parser = clap::value_parser!(u32).range(1..=1000))]
        limit: u32,
    },
}

#[derive(Serialize)]
struct ChunkOutput<'a> {
    tokenizer_sha256: &'a str,
    #[serde(flatten)]
    report: chunks::ChunkReport,
}

fn run() -> Result<(), Box<dyn Error>> {
    match Cli::parse().command {
        Command::Chunks {
            path,
            tokenizer,
            model_dir,
            max_tokens,
        } => {
            if path.extension() != Some(OsStr::new("rs")) {
                return Err(io::Error::other("chunks requires a .rs source file").into());
            }
            let source = std::fs::read_to_string(&path).map_err(|err| {
                io::Error::new(
                    err.kind(),
                    format!("could not read {}: {err}", path.display()),
                )
            })?;
            let tokenizer = match tokenizer {
                Some(path) => FullTokenizer::from_file(&path)?,
                None => FullTokenizer::load(model_dir.as_deref())?,
            };
            let report = chunks::extract(&source, usize::from(max_tokens), |title, text| {
                tokenizer.token_count(Input::Document {
                    text,
                    title: Some(title),
                })
            })?;
            let output = ChunkOutput {
                tokenizer_sha256: tokenizer.fingerprint(),
                report,
            };
            write_report(&output)
        }
        Command::Commits { path, limit } => write_report(&commits::recent(&path, limit as usize)?),
        Command::Scan { path } => write_report(&walker::scan(&path)?),
    }
}

fn write_report(report: &impl Serialize) -> Result<(), Box<dyn Error>> {
    let mut stdout = io::stdout().lock();
    serde_json::to_writer_pretty(&mut stdout, report)?;
    writeln!(stdout)?;
    Ok(())
}

fn main() -> ExitCode {
    if let Err(err) = run() {
        eprintln!("cidx: {err}");
        return ExitCode::FAILURE;
    }
    ExitCode::SUCCESS
}
