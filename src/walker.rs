use std::error::Error;
use std::ffi::OsStr;
use std::io::{self, BufRead, Read};
use std::path::{Path, PathBuf};

use cap_fs_ext::{DirExt, FollowSymlinks, MetadataExt, OpenOptionsFollowExt};
use cap_std::{
    ambient_authority,
    fs::{Dir, File, OpenOptions, ReadDir},
};

use ignore::gitignore::{Gitignore, GitignoreBuilder};
use serde::Serialize;

use crate::graph::Packages;
use crate::secrets::{contains_credential_filename, rules_in};
use crate::source::SourceKind;

const MAX_FILE_BYTES: u64 = 512 * 1024;
const MANIFEST: &str = "package.json";
const DEFAULT_IGNORES: &[&str] = &[
    "node_modules/",
    "target/",
    "dist/",
    "build/",
    ".next/",
    "__pycache__/",
];

/// Raise when walker eligibility changes in a way the ignore files and the credential pattern
/// digest do not show, such as new extensions, hard exclusions or detection logic, so stored
/// coverage reports the rules as changed.
const RULES_VERSION: u32 = 1;

#[derive(Serialize)]
pub(super) struct ScanReport {
    files: Vec<ScannedFile>,
    pub(crate) skipped: Vec<SkippedFile>,
    #[serde(skip)]
    rules: Rules,
    /// Path and text of each eligible `package.json`. They are not sources, so they take no part
    /// in the counts above.
    #[serde(skip)]
    manifests: Vec<(String, String)>,
}

impl ScanReport {
    pub(super) fn eligible_files(&self) -> usize {
        self.files.len()
    }

    pub(super) fn rules(&self) -> &Rules {
        &self.rules
    }

    pub(super) fn packages(&self) -> Packages {
        let manifests = self.manifests.iter();
        Packages::new(manifests.map(|(path, text)| (path.as_str(), text.as_str())))
    }
}

/// The eligibility rules one walk applied, identified by the ignore files it loaded.
#[derive(Default, Serialize)]
pub(super) struct Rules {
    version: u32,
    max_file_bytes: u64,
    defaults: &'static [&'static str],
    /// Digest of the credential patterns that make a file ineligible.
    secret_rules: String,
    ignore_files: Vec<RuleFile>,
}

#[derive(Serialize)]
struct RuleFile {
    path: String,
    sha256: String,
}

impl Rules {
    pub(super) fn to_json(&self) -> String {
        serde_json::to_string(self).expect("rules serialize")
    }

    pub(super) fn sha256(&self) -> String {
        crate::source::sha256_hex(self.to_json().as_bytes())
    }
}

#[derive(Serialize)]
struct ScannedFile {
    path: String,
    bytes: usize,
}

#[derive(Serialize)]
pub(crate) struct SkippedFile {
    pub(crate) path: String,
    #[serde(flatten)]
    pub(crate) reason: SkipReason,
}

#[derive(Serialize)]
#[serde(tag = "reason", rename_all = "snake_case")]
pub(crate) enum SkipReason {
    CredentialFilename,
    CredentialContent { rules: Vec<&'static str> },
    TooLarge,
    BinaryOrInvalidUtf8,
}

struct Directory {
    dir: Dir,
    path: PathBuf,
    entries: ReadDir,
    rules: Option<Gitignore>,
}

impl Directory {
    /// Opens a directory and records the digest of any `.gitignore` it loads in `rule_files`.
    fn open(
        dir: Dir,
        root: &Path,
        path: PathBuf,
        rule_files: &mut Vec<RuleFile>,
    ) -> Result<Self, Box<dyn Error>> {
        let entries = dir.entries()?;
        let rules = match load_ignore(&dir, &path, ".gitignore")? {
            Some((rules, sha256)) => {
                rule_files.push(RuleFile {
                    path: report_path(&path.strip_prefix(root)?.join(".gitignore"))?,
                    sha256,
                });
                Some(rules)
            }
            None => None,
        };
        Ok(Self {
            dir,
            path,
            entries,
            rules,
        })
    }
}

pub(super) fn open_regular(dir: &Dir, name: &OsStr) -> io::Result<File> {
    let mut options = OpenOptions::new();
    options.read(true).follow(FollowSymlinks::No);
    #[cfg(unix)]
    {
        use cap_std::fs::OpenOptionsExt;
        // A file replaced by a FIFO must not stall the scan before fstat.
        options.custom_flags(libc::O_NONBLOCK);
    }
    let file = dir.open_with(name, &options)?;
    if !file.metadata()?.is_file() {
        return Err(io::Error::other("expected a regular file"));
    }
    Ok(file)
}

fn load_ignore(
    dir: &Dir,
    root: &Path,
    name: &str,
) -> Result<Option<(Gitignore, String)>, Box<dyn Error>> {
    let path = root.join(name);
    let mut file = match open_regular(dir, OsStr::new(name)) {
        Ok(file) => file,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(err) => {
            return Err(io::Error::new(
                err.kind(),
                format!("could not open {}: {err}", path.display()),
            )
            .into());
        }
    };
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes).map_err(|err| {
        io::Error::new(
            err.kind(),
            format!("could not read {}: {err}", path.display()),
        )
    })?;
    let mut builder = GitignoreBuilder::new(root);
    for (index, line) in bytes.as_slice().lines().enumerate() {
        let invalid = || {
            io::Error::other(format!(
                "could not read rule {}:{}",
                path.display(),
                index + 1
            ))
        };
        let line = line.map_err(|_| invalid())?;
        let rule = if index == 0 {
            line.trim_start_matches('\u{feff}')
        } else {
            &line
        };
        builder
            .add_line(Some(path.clone()), rule)
            .map_err(|_| invalid())?;
    }
    let rules = builder.build().map_err(|_| {
        io::Error::other(format!("could not compile rules from {}", path.display()))
    })?;
    Ok(Some((rules, crate::source::sha256_hex(&bytes))))
}

fn is_hard_ignored(name: &OsStr) -> bool {
    [
        ".git",
        ".codeindex.db",
        ".codeindex.db-wal",
        ".codeindex.db-shm",
        ".codeindex.db-journal",
        ".cidx-rust.db",
        ".cidx-rust.db-wal",
        ".cidx-rust.db-shm",
        ".cidx-rust.db-journal",
        ".cidx-export.db",
        ".cidx-export.db-wal",
        ".cidx-export.db-shm",
        ".cidx-export.db-journal",
    ]
    .into_iter()
    .any(|excluded| name.eq_ignore_ascii_case(excluded))
}

fn report_path(path: &Path) -> io::Result<String> {
    path.to_str()
        .map(str::to_owned)
        .ok_or_else(|| io::Error::other("repository contains a non-UTF-8 candidate path"))
}

fn read_candidate(dir: &Dir, name: &OsStr) -> io::Result<Result<String, SkipReason>> {
    let file = open_regular(dir, name)?;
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
    let root = ScanRoot::open(root)?;
    let report = root.visit(|_, _| Ok(()))?;
    root.ensure_current()?;
    Ok(report)
}

pub(super) struct ScanRoot {
    path: PathBuf,
    dir: Dir,
}

impl ScanRoot {
    pub(super) fn open(path: &Path) -> io::Result<Self> {
        let path = path.canonicalize()?;
        if path
            .components()
            .any(|part| part.as_os_str().eq_ignore_ascii_case(".git"))
        {
            return Err(io::Error::other(
                "scan root cannot be inside a .git directory",
            ));
        }
        let dir = Dir::open_ambient_dir(&path, ambient_authority())?;
        let root = Self { path, dir };
        root.ensure_current()?;
        Ok(root)
    }

    pub(super) fn path(&self) -> &Path {
        &self.path
    }

    pub(super) fn dir(&self) -> &Dir {
        &self.dir
    }

    pub(super) fn ensure_current(&self) -> io::Result<()> {
        let current = Dir::open_ambient_dir(&self.path, ambient_authority())?.dir_metadata()?;
        let pinned = self.dir.dir_metadata()?;
        if current.dev() != pinned.dev()
            || current.ino() != pinned.ino()
            || self.path.canonicalize()? != self.path
        {
            return Err(io::Error::other(
                "repository directory changed during the scan",
            ));
        }
        Ok(())
    }

    /// Opens a repository-relative regular file through the pinned root, so neither `..` nor a
    /// symlink can reach outside it.
    pub(super) fn open_file(&self, path: &Path) -> io::Result<File> {
        let (parent, name) = match (path.parent(), path.file_name()) {
            (Some(parent), Some(name)) => (parent, name),
            _ => return Err(io::Error::other("expected a file path")),
        };
        use std::path::Component;

        let directory =
            parent
                .components()
                .try_fold(self.dir.try_clone()?, |dir, part| match part {
                    Component::Normal(part) => dir.open_dir_nofollow(part),
                    _ => Err(io::Error::other("expected a repository-relative file path")),
                })?;
        open_regular(&directory, name)
    }

    pub(super) fn resolve_root_link(&self, name: &str) -> io::Result<PathBuf> {
        let target = self.dir.read_link_contents(name)?;
        let relative = if target.is_absolute() {
            target.strip_prefix(&self.path).map_err(|_| {
                io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "absolute symlink target must begin with the canonical repository path",
                )
            })?
        } else {
            &target
        };
        self.dir.canonicalize(relative)
    }

    pub(super) fn visit(
        &self,
        accept: impl FnMut(&str, &str) -> Result<(), Box<dyn Error>>,
    ) -> Result<ScanReport, Box<dyn Error>> {
        self.visit_matching(|_| true, accept)
    }

    /// Visits only the files whose repository-relative path `wants` returns true for. The others,
    /// apart from package manifests, are neither read nor reported, so the report's coverage is not the whole root's.
    pub(super) fn visit_matching(
        &self,
        wants: impl Fn(&Path) -> bool,
        accept: impl FnMut(&str, &str) -> Result<(), Box<dyn Error>>,
    ) -> Result<ScanReport, Box<dyn Error>> {
        visit(&self.path, self.dir.try_clone()?, wants, accept)
    }
}

#[cfg(all(test, unix))]
#[test]
fn scan_root_rejects_a_replacement_directory() {
    let scratch = tempfile::tempdir().unwrap();
    let path = scratch.path().join("checkout");
    std::fs::create_dir(&path).unwrap();
    std::fs::write(path.join("original.rs"), "fn original() {}").unwrap();
    let root = ScanRoot::open(&path).unwrap();

    std::fs::rename(&path, scratch.path().join("moved")).unwrap();
    std::fs::create_dir(&path).unwrap();
    std::fs::write(path.join("replacement.rs"), "fn replacement() {}").unwrap();
    let mut visited = Vec::new();
    root.visit(|path, _| {
        visited.push(path.to_owned());
        Ok(())
    })
    .unwrap();
    assert_eq!(visited, ["original.rs"]);
    assert!(root.ensure_current().is_err());
}

fn visit(
    root: &Path,
    root_dir: Dir,
    wants: impl Fn(&Path) -> bool,
    mut accept: impl FnMut(&str, &str) -> Result<(), Box<dyn Error>>,
) -> Result<ScanReport, Box<dyn Error>> {
    let mut rule_files = Vec::new();
    let index_rules = load_ignore(&root_dir, root, ".indexignore")?.map(|(rules, sha256)| {
        rule_files.push(RuleFile {
            path: ".indexignore".into(),
            sha256,
        });
        rules
    });
    let mut defaults = GitignoreBuilder::new(root);
    for pattern in DEFAULT_IGNORES {
        defaults.add_line(None, pattern)?;
    }
    let defaults = defaults.build()?;
    let mut report = ScanReport {
        files: Vec::new(),
        skipped: Vec::new(),
        rules: Rules::default(),
        manifests: Vec::new(),
    };
    let mut directories = vec![Directory::open(
        root_dir,
        root,
        root.to_owned(),
        &mut rule_files,
    )?];
    while let Some(entries) = directories
        .last_mut()
        .map(|directory| &mut directory.entries)
    {
        let Some(entry) = entries.next() else {
            directories.pop();
            continue;
        };
        let entry = entry?;
        let name = entry.file_name();
        if is_hard_ignored(&name) {
            continue;
        }

        let kind = entry.file_type()?;
        if !kind.is_dir() && !kind.is_file() {
            continue;
        }
        let directory = directories.last().expect("directory of current entry");
        let path = directory.path.join(&name);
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

        let relative = path.strip_prefix(root)?;
        if kind.is_file() && name == MANIFEST {
            // Resolution only loses this package's imports when its manifest cannot be read.
            if let Ok(Ok(text)) = read_candidate(&directory.dir, &name) {
                report.manifests.push((report_path(relative)?, text));
            }
            continue;
        }
        if kind.is_file() && !wants(relative) {
            continue;
        }
        if contains_credential_filename(relative) {
            report.skipped.push(SkippedFile {
                path: report_path(relative)?,
                reason: SkipReason::CredentialFilename,
            });
        } else if kind.is_dir() {
            let dir = directory.dir.open_dir_nofollow(&name)?;
            directories.push(Directory::open(dir, root, path, &mut rule_files)?);
        } else if SourceKind::for_path(&path).is_some() {
            match read_candidate(&directory.dir, &name)? {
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
    rule_files.sort_unstable_by(|a, b| a.path.cmp(&b.path));
    report.rules = Rules {
        version: RULES_VERSION,
        max_file_bytes: MAX_FILE_BYTES,
        defaults: DEFAULT_IGNORES,
        secret_rules: crate::secrets::rules_sha256(),
        ignore_files: rule_files,
    };
    Ok(report)
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[test]
    fn opened_entries_do_not_follow_symlinks() {
        let root = tempfile::tempdir().unwrap();
        std::fs::write(root.path().join("regular.rs"), "fn visible() {}").unwrap();
        std::os::unix::fs::symlink("regular.rs", root.path().join(".gitignore")).unwrap();
        let dir = Dir::open_ambient_dir(root.path(), ambient_authority()).unwrap();
        assert!(load_ignore(&dir, root.path(), ".gitignore").is_err());
        assert!(open_regular(&dir, OsStr::new(".gitignore")).is_err());
        assert!(open_regular(&dir, OsStr::new("regular.rs")).is_ok());
    }
}
