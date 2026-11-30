use std::error::Error;
use std::io::{self, Read};
use std::path::Path;
use std::process::{Command, Output, Stdio};

use serde::Serialize;

use crate::secrets::redact_subject;
use crate::walker::ScanRoot;

const GIT_OUTPUT_LIMIT: u64 = 8 * 1024 * 1024;

#[derive(Serialize)]
pub(super) struct CommitSubject {
    hash: String,
    subject: String,
    /// Committer time in Unix seconds.
    #[serde(skip)]
    #[cfg_attr(
        not(any(feature = "inference", test)),
        expect(dead_code, reason = "only indexing stores commit times")
    )]
    committed_at: i64,
}

impl CommitSubject {
    fn from_raw(hash: &str, subject: &str, committed_at: i64) -> Self {
        Self {
            hash: hash.to_owned(),
            subject: redact_subject(subject),
            committed_at,
        }
    }

    #[cfg(feature = "inference")]
    pub(super) fn hash(&self) -> &str {
        &self.hash
    }

    /// The hash, redacted subject and committer time in Unix milliseconds.
    #[cfg(feature = "inference")]
    pub(super) fn into_redacted(self) -> (String, String, i64) {
        (self.hash, self.subject, self.committed_at * 1000)
    }
}

fn git(args: &[&str], configure_directory: impl FnOnce(&mut Command)) -> io::Result<Output> {
    let mut command = Command::new("git");
    command.args([
        "--no-pager",
        "--no-replace-objects",
        "--no-optional-locks",
        "-c",
        "core.fsmonitor=false",
    ]);
    configure_directory(&mut command);
    command.args(args);
    // The chosen directory must determine the repository even when called from a Git hook.
    for name in [
        "GIT_ALTERNATE_OBJECT_DIRECTORIES",
        "GIT_COMMON_DIR",
        "GIT_CONFIG",
        "GIT_CONFIG_COUNT",
        "GIT_CONFIG_PARAMETERS",
        "GIT_DIR",
        "GIT_GRAFT_FILE",
        "GIT_IMPLICIT_WORK_TREE",
        "GIT_INDEX_FILE",
        "GIT_NAMESPACE",
        "GIT_OBJECT_DIRECTORY",
        "GIT_PREFIX",
        "GIT_QUARANTINE_PATH",
        "GIT_REPLACE_REF_BASE",
        "GIT_SHALLOW_FILE",
        "GIT_WORK_TREE",
    ] {
        command.env_remove(name);
    }
    let mut child = command
        .env("GIT_NO_LAZY_FETCH", "1")
        .env("GIT_TERMINAL_PROMPT", "0")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()?;
    let mut stdout = Vec::new();
    let read = child
        .stdout
        .take()
        .expect("piped Git stdout")
        .take(GIT_OUTPUT_LIMIT + 1)
        .read_to_end(&mut stdout);
    let oversized = stdout.len() as u64 > GIT_OUTPUT_LIMIT;
    if read.is_err() || oversized {
        let _ = child.kill();
    }
    let status = child.wait()?;
    read?;
    if oversized {
        return Err(io::Error::new(
            io::ErrorKind::FileTooLarge,
            "Git output exceeded the output limit",
        ));
    }
    Ok(Output {
        status,
        stdout,
        stderr: Vec::new(),
    })
}

pub(super) fn is_object_id(id: &[u8]) -> bool {
    matches!(id.len(), 40 | 64)
        && id
            .iter()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
}

/// Resolves `revision` to a full commit ID in the repository containing `root`.
/// Returns `None` when the revision is unknown or ambiguous there.
pub(super) fn resolve_commit(root: &Path, revision: &str) -> io::Result<Option<String>> {
    let commit = format!("{revision}^{{commit}}");
    let output = git(
        &[
            "rev-parse",
            "--verify",
            "--quiet",
            "--end-of-options",
            &commit,
        ],
        |command| {
            command.arg("-C").arg(root);
        },
    )?;
    let id = output.stdout.strip_suffix(b"\n").unwrap_or_default();
    Ok((output.status.success() && is_object_id(id))
        .then(|| String::from_utf8_lossy(id).into_owned()))
}

/// Whether the checkout containing `root` has no staged, unstaged or untracked changes.
pub(super) fn is_clean(root: &Path) -> io::Result<bool> {
    let output = git(
        &["status", "--porcelain", "--untracked-files=normal"],
        |command| {
            command.arg("-C").arg(root);
        },
    )?;
    if !output.status.success() {
        return Err(io::Error::other(format!(
            "could not read the Git status of {}",
            root.display()
        )));
    }
    Ok(output.stdout.is_empty())
}

fn unborn_head(run_git: &dyn Fn(&[&str]) -> io::Result<Output>) -> io::Result<bool> {
    let head = run_git(&["symbolic-ref", "--quiet", "HEAD"])?;
    if !head.status.success() {
        return Ok(false);
    }
    let reference = std::str::from_utf8(&head.stdout)
        .ok()
        .and_then(|output| output.strip_suffix('\n'))
        .filter(|name| name.starts_with("refs/heads/"));
    let Some(reference) = reference else {
        return Ok(false);
    };
    let verify = run_git(&["show-ref", "--verify", "--quiet", reference])?;
    Ok(verify.status.code() == Some(1))
}

pub(super) fn recent(root: &Path, limit: usize) -> Result<Vec<CommitSubject>, Box<dyn Error>> {
    read_recent(limit, &|args| {
        git(args, |command| {
            command.arg("-C").arg(root);
        })
    })
}

pub(super) fn recent_pinned(
    root: &ScanRoot,
    limit: usize,
) -> Result<Vec<CommitSubject>, Box<dyn Error>> {
    with_pinned_git(root, |run_git| read_recent(limit, run_git))
}

/// The commit `HEAD` names in the repository containing `root`, or `None` on an unborn branch or
/// outside a repository.
pub(super) fn head_pinned(root: &ScanRoot) -> Result<Option<String>, Box<dyn Error>> {
    with_pinned_git(root, |run_git| {
        let output = run_git(&[
            "rev-parse",
            "--verify",
            "--quiet",
            "--end-of-options",
            "HEAD^{commit}",
        ])?;
        let id = output.stdout.strip_suffix(b"\n").unwrap_or_default();
        Ok((output.status.success() && is_object_id(id))
            .then(|| String::from_utf8_lossy(id).into_owned()))
    })
}

/// The files a commit changed, as far as an update can name them.
#[cfg(any(feature = "inference", test))]
#[derive(Debug, PartialEq)]
pub(super) enum CommitChanges {
    Paths {
        paths: Vec<String>,
        /// Changed paths that are not valid UTF-8, shown lossily. The index cannot store them.
        non_utf8: Vec<String>,
    },
    /// The diff exceeded the Git output limit, so the caller should consider every file.
    TooLarge,
}

#[cfg(feature = "inference")]
/// Paths under `root`, relative to it, that `revision` changed against its first parent, or
/// against the empty tree for a root commit. Renames appear as a deletion and an addition.
pub(super) fn changed_paths_pinned(
    root: &ScanRoot,
    revision: &str,
) -> Result<CommitChanges, Box<dyn Error>> {
    with_pinned_git(root, |run_git| {
        let commit = format!("{revision}^{{commit}}");
        let resolved = run_git(&[
            "rev-parse",
            "--verify",
            "--quiet",
            "--end-of-options",
            &commit,
        ])?;
        let id = resolved.stdout.strip_suffix(b"\n").unwrap_or_default();
        if !resolved.status.success() || !is_object_id(id) {
            return Err(io::Error::other(format!("unknown commit {revision}")).into());
        }
        let id = String::from_utf8_lossy(id).into_owned();
        let diff = run_git(&[
            "diff-tree",
            "-r",
            "-z",
            "--root",
            "--no-commit-id",
            "--name-only",
            "--no-renames",
            "--no-ext-diff",
            "--no-textconv",
            "--diff-merges=first-parent",
            "--relative",
            &id,
            "--",
        ]);
        commit_changes(diff, revision)
    })
}

#[cfg(any(feature = "inference", test))]
fn commit_changes(
    diff: io::Result<Output>,
    revision: &str,
) -> Result<CommitChanges, Box<dyn Error>> {
    let output = match diff {
        Err(error) if error.kind() == io::ErrorKind::FileTooLarge => {
            return Ok(CommitChanges::TooLarge);
        }
        diff => diff?,
    };
    if !output.status.success() {
        return Err(
            io::Error::other(format!("could not list the files {revision} changed")).into(),
        );
    }
    Ok(parse_paths(&output.stdout))
}

/// Runs one Git command pinned to the root and returns its status and standard output.
pub(super) fn git_pinned(root: &ScanRoot, args: &[&str]) -> Result<Output, Box<dyn Error>> {
    with_pinned_git(root, |run_git| Ok(run_git(args)?))
}

#[cfg(any(feature = "inference", test))]
/// NUL-separated paths from Git's `-z` output, setting aside those that are not UTF-8.
fn parse_paths(output: &[u8]) -> CommitChanges {
    let mut paths = Vec::new();
    let mut non_utf8 = Vec::new();
    for path in output
        .split(|&byte| byte == 0)
        .filter(|path| !path.is_empty())
    {
        match std::str::from_utf8(path) {
            Ok(path) => paths.push(path.to_owned()),
            Err(_) => non_utf8.push(String::from_utf8_lossy(path).into_owned()),
        }
    }
    CommitChanges::Paths { paths, non_utf8 }
}

/// Runs Git with its working directory pinned to the opened root, so a renamed or replaced
/// checkout cannot redirect it.
fn with_pinned_git<T>(
    root: &ScanRoot,
    read: impl FnOnce(&dyn Fn(&[&str]) -> io::Result<Output>) -> Result<T, Box<dyn Error>>,
) -> Result<T, Box<dyn Error>> {
    root.ensure_current()?;
    #[cfg(unix)]
    let result = {
        use std::os::{fd::AsRawFd, unix::process::CommandExt};

        let fd = root.dir().as_raw_fd();
        let path = std::env::var_os("PATH")
            .map(|path| normalize_search_path(&path, &std::env::current_dir()?))
            .transpose()?;
        read(&|args| {
            git(args, |command| {
                if let Some(path) = &path {
                    command.env("PATH", path);
                }
                // The root owns the fd through spawn. fchdir is async-signal-safe after fork.
                unsafe {
                    command.pre_exec(move || {
                        if libc::fchdir(fd) == 0 {
                            Ok(())
                        } else {
                            Err(io::Error::last_os_error())
                        }
                    });
                }
            })
        })?
    };
    #[cfg(not(unix))]
    let result = read(&|args| {
        git(args, |command| {
            command.arg("-C").arg(root.path());
        })
    })?;
    root.ensure_current()?;
    Ok(result)
}

#[cfg(unix)]
fn normalize_search_path(path: &std::ffi::OsStr, cwd: &Path) -> io::Result<std::ffi::OsString> {
    // Resolve relative program search paths before the child changes directory.
    std::env::join_paths(std::env::split_paths(path).map(|entry| cwd.join(entry)))
        .map_err(io::Error::other)
}

fn read_recent(
    limit: usize,
    run_git: &dyn Fn(&[&str]) -> io::Result<Output>,
) -> Result<Vec<CommitSubject>, Box<dyn Error>> {
    let count = format!("--max-count={limit}");
    let output = run_git(&[
        "log",
        "-z",
        "--format=tformat:%H%x00%ct%x00%s",
        &count,
        "--no-decorate",
        "--no-notes",
        "--no-patch",
        "--no-color",
        "--no-show-signature",
        "--encoding=UTF-8",
        "HEAD",
        "--",
    ])?;
    if output.status.success() {
        return Ok(parse_subjects(&output.stdout)?);
    }
    if unborn_head(run_git)? {
        return Ok(Vec::new());
    }
    Err(io::Error::other("could not read Git commit history").into())
}

fn parse_subjects(output: &[u8]) -> io::Result<Vec<CommitSubject>> {
    if output.is_empty() {
        return Ok(Vec::new());
    }
    let invalid = || {
        io::Error::new(
            io::ErrorKind::InvalidData,
            "invalid Git commit history output",
        )
    };
    let data = output.strip_suffix(&[0]).ok_or_else(invalid)?;
    let mut fields = data.split(|&byte| byte == 0);
    let mut commits = Vec::new();
    while let Some(hash) = fields.next() {
        if !is_object_id(hash) {
            return Err(invalid());
        }
        let hash = std::str::from_utf8(hash).map_err(|_| invalid())?;
        let committed_at = std::str::from_utf8(fields.next().ok_or_else(invalid)?)
            .ok()
            .and_then(|seconds| seconds.parse().ok())
            .ok_or_else(invalid)?;
        let subject = std::str::from_utf8(fields.next().ok_or_else(invalid)?).map_err(|_| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                "Git returned a non-UTF-8 commit subject",
            )
        })?;
        commits.push(CommitSubject::from_raw(hash, subject, committed_at));
    }
    Ok(commits)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sets_aside_non_utf8_paths_and_flags_an_oversized_diff() {
        assert_eq!(
            parse_paths(b"src/a.rs\0bad\xff.rs\0docs/b.md\0"),
            CommitChanges::Paths {
                paths: vec!["src/a.rs".into(), "docs/b.md".into()],
                non_utf8: vec!["bad\u{fffd}.rs".into()],
            }
        );
        let oversized = io::Error::new(io::ErrorKind::FileTooLarge, "too large");
        assert_eq!(
            commit_changes(Err(oversized), "HEAD").unwrap(),
            CommitChanges::TooLarge
        );
        assert!(commit_changes(Err(io::Error::other("failed")), "HEAD").is_err());
    }

    #[cfg(unix)]
    #[test]
    fn pinned_git_resolves_relative_program_paths_from_the_caller() {
        let path = normalize_search_path("bin::/usr/bin".as_ref(), Path::new("/caller")).unwrap();
        let entries: Vec<_> = std::env::split_paths(&path).collect();
        assert_eq!(
            entries,
            [
                Path::new("/caller/bin"),
                Path::new("/caller"),
                Path::new("/usr/bin")
            ]
        );
    }

    #[test]
    fn parses_in_order_and_keeps_empty_subjects() {
        let first = "a".repeat(40);
        let second = "b".repeat(64);
        let output = format!("{first}\x001700000000\0révise la recherche\0{second}\x000\0\0");
        let commits = parse_subjects(output.as_bytes()).unwrap();
        assert_eq!(commits.len(), 2);
        assert_eq!(commits[0].hash, first);
        assert_eq!(commits[0].committed_at, 1_700_000_000);
        assert_eq!(commits[0].subject, "révise la recherche");
        assert_eq!(commits[1].hash, second);
        assert!(commits[1].subject.is_empty());
    }

    #[test]
    fn rejects_incomplete_or_invalid_records() {
        let hash = "a".repeat(40);
        for output in [
            format!("{hash}\0"),
            format!("{hash}\x001\0subject"),
            format!("{hash}\0soon\0subject\0"),
            "not-hex\x001\0subject\0".into(),
        ] {
            assert!(parse_subjects(output.as_bytes()).is_err());
        }
    }
}
