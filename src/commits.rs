use std::error::Error;
use std::io;
use std::path::Path;
use std::process::{Command, Output};

use serde::Serialize;

use crate::secrets::redact_subject;

#[derive(Serialize)]
pub(super) struct CommitSubject {
    pub(super) hash: String,
    pub(super) subject: String,
}

fn git(root: &Path, args: &[&str]) -> io::Result<Output> {
    let mut command = Command::new("git");
    command
        .args([
            "--no-pager",
            "--no-replace-objects",
            "--no-optional-locks",
            "-c",
            "core.fsmonitor=false",
            "-C",
        ])
        .arg(root)
        .args(args);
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
    command.output()
}

fn unborn_head(root: &Path) -> io::Result<bool> {
    let head = git(root, &["symbolic-ref", "--quiet", "HEAD"])?;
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
    let verify = git(root, &["show-ref", "--verify", "--quiet", reference])?;
    Ok(verify.status.code() == Some(1))
}

pub(super) fn recent(root: &Path, limit: usize) -> Result<Vec<CommitSubject>, Box<dyn Error>> {
    let count = format!("--max-count={limit}");
    let output = git(
        root,
        &[
            "log",
            "-z",
            "--format=tformat:%H%x00%s",
            &count,
            "--no-decorate",
            "--no-notes",
            "--no-patch",
            "--no-color",
            "--no-show-signature",
            "--encoding=UTF-8",
            "HEAD",
            "--",
        ],
    )?;
    if output.status.success() {
        return Ok(parse_subjects(&output.stdout)?);
    }
    if unborn_head(root)? {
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
        if !matches!(hash.len(), 40 | 64)
            || !hash
                .iter()
                .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
        {
            return Err(invalid());
        }
        let hash = std::str::from_utf8(hash).map_err(|_| invalid())?;
        let subject = std::str::from_utf8(fields.next().ok_or_else(invalid)?).map_err(|_| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                "Git returned a non-UTF-8 commit subject",
            )
        })?;
        commits.push(CommitSubject {
            hash: hash.to_owned(),
            subject: redact_subject(subject),
        });
    }
    Ok(commits)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_in_order_and_keeps_empty_subjects() {
        let first = "a".repeat(40);
        let second = "b".repeat(64);
        let output = format!("{first}\0révise la recherche\0{second}\0\0");
        let commits = parse_subjects(output.as_bytes()).unwrap();
        assert_eq!(commits.len(), 2);
        assert_eq!(commits[0].hash, first);
        assert_eq!(commits[0].subject, "révise la recherche");
        assert_eq!(commits[1].hash, second);
        assert!(commits[1].subject.is_empty());
    }

    #[test]
    fn rejects_incomplete_or_invalid_records() {
        let hash = "a".repeat(40);
        for output in [
            format!("{hash}\0"),
            format!("{hash}\0subject"),
            "not-hex\0subject\0".into(),
        ] {
            assert!(parse_subjects(output.as_bytes()).is_err());
        }
    }
}
