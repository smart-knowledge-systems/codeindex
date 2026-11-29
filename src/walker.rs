use std::error::Error;
use std::ffi::OsStr;
use std::fs::{self, File, ReadDir};
use std::io::{self, Read};
use std::path::Path;

use ignore::gitignore::{Gitignore, GitignoreBuilder};
use serde::Serialize;

use crate::secrets::{contains_credential_filename, rules_in};

const MAX_FILE_BYTES: u64 = 512 * 1024;
const DEFAULT_IGNORES: &[&str] = &[
    "node_modules/",
    "target/",
    "dist/",
    "build/",
    ".next/",
    "__pycache__/",
];

#[derive(Serialize)]
pub(super) struct ScanReport {
    files: Vec<ScannedFile>,
    skipped: Vec<SkippedFile>,
}

#[derive(Serialize)]
struct ScannedFile {
    path: String,
    bytes: usize,
}

#[derive(Serialize)]
struct SkippedFile {
    path: String,
    #[serde(flatten)]
    reason: SkipReason,
}

#[derive(Serialize)]
#[serde(tag = "reason", rename_all = "snake_case")]
enum SkipReason {
    CredentialFilename,
    CredentialContent { rules: Vec<&'static str> },
    TooLarge,
    BinaryOrInvalidUtf8,
}

struct Directory {
    entries: ReadDir,
    rules: Option<Gitignore>,
}

impl Directory {
    fn open(path: &Path) -> Result<Self, Box<dyn Error>> {
        Ok(Self {
            entries: fs::read_dir(path)?,
            rules: load_ignore(path, ".gitignore")?,
        })
    }
}

fn load_ignore(root: &Path, name: &str) -> Result<Option<Gitignore>, Box<dyn Error>> {
    let path = root.join(name);
    match fs::symlink_metadata(&path) {
        Ok(metadata) if metadata.is_file() => {}
        Ok(_) => {
            return Err(
                io::Error::other(format!("{} must be a regular file", path.display())).into(),
            );
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(err.into()),
    }
    let mut builder = GitignoreBuilder::new(root);
    let invalid = || io::Error::other(format!("could not read rules from {}", path.display()));
    if builder.add(&path).is_some() {
        return Err(invalid().into());
    }
    Ok(Some(builder.build().map_err(|_| invalid())?))
}

fn is_hard_ignored(name: &OsStr) -> bool {
    [
        ".git",
        ".codeindex.db",
        ".codeindex.db-wal",
        ".codeindex.db-shm",
        ".codeindex.db-journal",
    ]
    .into_iter()
    .any(|excluded| name.eq_ignore_ascii_case(excluded))
}

fn report_path(path: &Path) -> io::Result<String> {
    path.to_str()
        .map(str::to_owned)
        .ok_or_else(|| io::Error::other("repository contains a non-UTF-8 candidate path"))
}

fn read_candidate(path: &Path) -> io::Result<Result<String, SkipReason>> {
    let file = File::open(path)?;
    let mut bytes = Vec::new();
    file.take(MAX_FILE_BYTES + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > MAX_FILE_BYTES {
        return Ok(Err(SkipReason::TooLarge));
    }
    if bytes.contains(&0) {
        return Ok(Err(SkipReason::BinaryOrInvalidUtf8));
    }
    let Ok(source) = String::from_utf8(bytes) else {
        return Ok(Err(SkipReason::BinaryOrInvalidUtf8));
    };
    let rules = rules_in(&source);
    if rules.is_empty() {
        Ok(Ok(source))
    } else {
        Ok(Err(SkipReason::CredentialContent { rules }))
    }
}

pub(super) fn scan(root: &Path) -> Result<ScanReport, Box<dyn Error>> {
    visit(root, |_, _| Ok(()))
}

pub(super) fn visit(
    root: &Path,
    mut accept: impl FnMut(&str, &str) -> Result<(), Box<dyn Error>>,
) -> Result<ScanReport, Box<dyn Error>> {
    let root = root.canonicalize()?;
    let index_rules = load_ignore(&root, ".indexignore")?;
    let mut defaults = GitignoreBuilder::new(&root);
    for pattern in DEFAULT_IGNORES {
        defaults.add_line(None, pattern)?;
    }
    let defaults = defaults.build()?;
    let mut report = ScanReport {
        files: Vec::new(),
        skipped: Vec::new(),
    };
    let mut directories = vec![Directory::open(&root)?];
    while let Some(directory) = directories.last_mut() {
        let Some(entry) = directory.entries.next() else {
            directories.pop();
            continue;
        };
        let entry = entry?;
        if is_hard_ignored(&entry.file_name()) {
            continue;
        }

        let kind = entry.file_type()?;
        if !kind.is_dir() && !kind.is_file() {
            continue;
        }
        let path = entry.path();
        let ignored = index_rules
            .iter()
            .chain(
                directories
                    .iter()
                    .rev()
                    .filter_map(|dir| dir.rules.as_ref()),
            )
            .chain(std::iter::once(&defaults))
            .map(|rules| rules.matched(&path, kind.is_dir()))
            .find(|matched| !matched.is_none())
            .is_some_and(|matched| matched.is_ignore());
        if ignored {
            continue;
        }

        let relative = path.strip_prefix(&root)?;
        if contains_credential_filename(relative) {
            report.skipped.push(SkippedFile {
                path: report_path(relative)?,
                reason: SkipReason::CredentialFilename,
            });
        } else if kind.is_dir() {
            directories.push(Directory::open(&path)?);
        } else if path.extension() == Some(OsStr::new("rs")) {
            match read_candidate(&path)? {
                Ok(source) => {
                    let path = report_path(relative)?;
                    accept(&path, &source)?;
                    report.files.push(ScannedFile {
                        path,
                        bytes: source.len(),
                    });
                }
                Err(reason) => report.skipped.push(SkippedFile {
                    path: report_path(relative)?,
                    reason,
                }),
            }
        }
    }
    report.files.sort_unstable_by(|a, b| a.path.cmp(&b.path));
    report.skipped.sort_unstable_by(|a, b| a.path.cmp(&b.path));
    Ok(report)
}
