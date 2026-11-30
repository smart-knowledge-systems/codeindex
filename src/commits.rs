use std::error::Error;
use std::io::{self, Read};
use std::path::Path;
use std::process::{Command, Output, Stdio};

use serde::Serialize;

use crate::secrets::redact_subject;

const GIT_OUTPUT_LIMIT: u64 = 8 * 1024 * 1024;

#[derive(Serialize)]
pub(super) struct CommitSubject {
    hash: String,
    subject: String,
}

impl CommitSubject {
    fn from_raw(hash: &str, subject: &str) -> Self {
        Self {
            hash: hash.to_owned(),
            subject: redact_subject(subject),
        }
    }

    #[cfg(feature = "inference")]
    pub(super) fn into_redacted(self) -> (String, String) {
        (self.hash, self.subject)
    }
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
        return Err(io::Error::other(
            "Git commit history exceeded the output limit",
        ));
    }
    Ok(Output {
        status,
        stdout,
        stderr: Vec::new(),
    })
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
        commits.push(CommitSubject::from_raw(hash, subject));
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
