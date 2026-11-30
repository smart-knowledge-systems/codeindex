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

use crate::secrets::{contains_credential_filename, rules_in};
use crate::source::SourceKind;

const MAX_FILE_BYTES: u64 = 512 * 1024;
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
}

impl ScanReport {
    pub(super) fn eligible_files(&self) -> usize {
        self.files.len()
    }

    pub(super) fn rules(&self) -> &Rules {
        &self.rules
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

fn default_ignores(root: &Path) -> Result<Gitignore, ignore::Error> {
    let mut defaults = GitignoreBuilder::new(root);
    for pattern in DEFAULT_IGNORES {
        defaults.add_line(None, pattern)?;
    }
    defaults.build()
}

fn is_ignored<'a>(path: &Path, is_dir: bool, rules: impl Iterator<Item = &'a Gitignore>) -> bool {
    rules
        .map(|rules| rules.matched(path, is_dir))
        .find(|matched| !matched.is_none())
        .is_some_and(|matched| matched.is_ignore())
}

#[cfg(feature = "inference")]
fn ineligible_markdown() -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, "expected indexable Markdown")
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

    #[cfg(unix)]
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

    pub(super) fn resolve_root_file(&self, name: &str) -> io::Result<PathBuf> {
        if !self.dir.symlink_metadata(name)?.is_symlink() {
            return Ok(PathBuf::from(name));
        }
        let target = self.dir.read_link_contents(name)?;
        let relative = if target.is_absolute() {
            target.strip_prefix(&self.path).map_err(|_| {
                io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "symlink points outside the repository",
                )
            })?
        } else {
            &target
        };
        self.dir.canonicalize(relative)
    }

    #[cfg(feature = "inference")]
    pub(super) fn read_indexable_markdown(
        &self,
        relative: &Path,
        root_alias: Option<&str>,
    ) -> Result<String, Box<dyn Error>> {
        let (directory, name) = self.indexable_markdown_entry(relative)?;
        let resolved = root_alias
            .map(|name| self.resolve_root_file(name))
            .transpose()?;
        let (directory, name) = match resolved.as_deref() {
            Some(path) if path != relative => self.indexable_markdown_entry(path)?,
            _ => (directory, name),
        };
        Ok(read_candidate(&directory, name)?.map_err(|_| ineligible_markdown())?)
    }

    #[cfg(feature = "inference")]
    fn indexable_markdown_entry<'a>(
        &self,
        relative: &'a Path,
    ) -> Result<(Dir, &'a OsStr), Box<dyn Error>> {
        if !relative
            .extension()
            .is_some_and(|ext| ext.eq_ignore_ascii_case("md"))
        {
            return Err(ineligible_markdown().into());
        }

        let index_rules =
            load_ignore(&self.dir, &self.path, ".indexignore")?.map(|(rules, _)| rules);
        let defaults = default_ignores(&self.path)?;
        let mut directory = self.dir.try_clone()?;
        let mut parent = PathBuf::new();
        let mut git_rules = Vec::new();
        let mut parts = relative.components().peekable();
        while let Some(part) = parts.next() {
            let std::path::Component::Normal(name) = part else {
                return Err(ineligible_markdown().into());
            };
            let is_dir = parts.peek().is_some();
            let path = parent.join(name);
            if is_hard_ignored(name) || contains_credential_filename(&path) {
                return Err(ineligible_markdown().into());
            }
            if let Some((rules, _)) =
                load_ignore(&directory, &self.path.join(&parent), ".gitignore")?
            {
                git_rules.push(rules);
            }
            let rules = index_rules
                .iter()
                .chain(git_rules.iter().rev())
                .chain(std::iter::once(&defaults));
            if is_ignored(&self.path.join(&path), is_dir, rules) {
                return Err(ineligible_markdown().into());
            }
            if !is_dir {
                return Ok((directory, name));
            }
            directory = directory.open_dir_nofollow(name)?;
            parent = path;
        }
        Err(ineligible_markdown().into())
    }

    pub(super) fn visit(
        &self,
        accept: impl FnMut(&str, &str) -> Result<(), Box<dyn Error>>,
    ) -> Result<ScanReport, Box<dyn Error>> {
        visit(&self.path, self.dir.try_clone()?, accept)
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
    let defaults = default_ignores(root)?;
    let mut report = ScanReport {
        files: Vec::new(),
        skipped: Vec::new(),
        rules: Rules::default(),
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
        let rules = index_rules
            .iter()
            .chain(
                directories
                    .iter()
                    .rev()
                    .filter_map(|dir| dir.rules.as_ref()),
            )
            .chain(std::iter::once(&defaults));
        if is_ignored(&path, kind.is_dir(), rules) {
            continue;
        }

        let relative = path.strip_prefix(root)?;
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
