//! The post-commit hook that keeps an index current with `cidx update --commit`.

use std::{
    error::Error,
    fs, io,
    path::{Path, PathBuf},
};

use serde::Serialize;

use crate::{commits, walker::ScanRoot};

/// The line that marks a hook as written by cidx. Changing it orphans installed hooks.
const HOOK_MARKER: &str = "# Installed by cidx install-hook. Remove with cidx uninstall-hook.";
const BACKUP_SUFFIX: &str = ".cidx-backup";

/// Where a repository keeps its post-commit hook and the hook's log.
pub(crate) struct HookPaths {
    pub(crate) hook: PathBuf,
    log: PathBuf,
}

pub(crate) fn git_path(root: &ScanRoot, path: &str) -> Result<PathBuf, Box<dyn Error>> {
    rev_parse_path(root, &["--git-path", path])
}

/// The repository's Git directory, which fails outside a repository.
pub(crate) fn git_dir(root: &ScanRoot) -> Result<PathBuf, Box<dyn Error>> {
    rev_parse_path(root, &["--git-dir"])
}

fn rev_parse_path(root: &ScanRoot, query: &[&str]) -> Result<PathBuf, Box<dyn Error>> {
    let mut args = vec!["rev-parse", "--path-format=absolute"];
    args.extend_from_slice(query);
    let output = commits::git_pinned(root, &args)?;
    let text = std::str::from_utf8(&output.stdout)
        .ok()
        .and_then(|text| text.strip_suffix('\n'))
        .filter(|text| output.status.success() && !text.is_empty());
    let text =
        text.ok_or_else(|| io::Error::other("the directory is not inside a Git repository"))?;
    Ok(PathBuf::from(text))
}

/// Finds the hook unless the repository routes hooks elsewhere, which cidx leaves to its owner.
pub(crate) fn locate(root: &ScanRoot, command: &str) -> Result<HookPaths, Box<dyn Error>> {
    let configured = commits::git_pinned(root, &["config", "--get", "core.hooksPath"])?;
    if configured.status.success() {
        let value = String::from_utf8_lossy(&configured.stdout);
        return Err(io::Error::other(format!(
            "core.hooksPath is set to {}, so cidx will not install a hook. Add this line to that post-commit hook instead: {command}",
            value.trim()
        ))
        .into());
    }
    Ok(HookPaths {
        hook: git_path(root, "hooks/post-commit")?,
        log: git_path(root, "cidx-post-commit.log")?,
    })
}

fn quote(text: &str) -> String {
    format!("'{}'", text.replace('\'', "'\\''"))
}

/// The update command a hook runs, with the commit supplied by the shell variable `commit`.
pub(crate) fn update_command(cidx: &str, arguments: &[String]) -> String {
    let mut words = vec![quote(cidx), "update".to_owned()];
    words.extend(arguments.iter().map(|argument| quote(argument)));
    words.extend(["--commit".to_owned(), "\"$commit\"".to_owned()]);
    words.join(" ")
}

/// A hook that updates the index in the background so the commit returns immediately.
pub(crate) fn script(command: &str, log: &Path) -> io::Result<String> {
    let log = log
        .to_str()
        .ok_or_else(|| io::Error::other("the Git directory path must be valid UTF-8"))?;
    Ok(format!(
        "#!/bin/sh\n{HOOK_MARKER}\ncommit=$(git rev-parse --verify --quiet HEAD) || exit 0\n{command} >{} 2>&1 </dev/null &\n",
        quote(log)
    ))
}

enum Existing {
    Absent,
    Ours(String),
    Foreign,
}

fn existing(hook: &Path) -> io::Result<Existing> {
    let metadata = match fs::symlink_metadata(hook) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Existing::Absent),
        Err(error) => return Err(error),
    };
    if !metadata.is_file() {
        return Ok(Existing::Foreign);
    }
    let content = fs::read(hook)?;
    match String::from_utf8(content) {
        Ok(text) if text.lines().nth(1) == Some(HOOK_MARKER) => Ok(Existing::Ours(text)),
        _ => Ok(Existing::Foreign),
    }
}

fn backup_path(hook: &Path) -> PathBuf {
    let mut name = hook.as_os_str().to_owned();
    name.push(BACKUP_SUFFIX);
    PathBuf::from(name)
}

/// Writes through a sibling file so a reader never sees a partial hook.
fn write_executable(path: &Path, content: &str) -> io::Result<()> {
    let parent = path
        .parent()
        .ok_or_else(|| io::Error::other("the hook path has no parent directory"))?;
    fs::create_dir_all(parent)?;
    let mut file = tempfile::NamedTempFile::new_in(parent)?;
    io::Write::write_all(&mut file, content.as_bytes())?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        file.as_file()
            .set_permissions(fs::Permissions::from_mode(0o755))?;
    }
    file.persist(path).map_err(|error| error.error)?;
    Ok(())
}

#[derive(Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum InstallAction {
    Created,
    Updated,
    Unchanged,
    /// A foreign hook was moved to `backup`.
    Replaced,
}

#[derive(Serialize)]
pub(crate) struct InstallReport {
    hook: PathBuf,
    action: InstallAction,
    #[serde(skip_serializing_if = "Option::is_none")]
    backup: Option<PathBuf>,
    command: String,
}

pub(crate) fn install(
    paths: &HookPaths,
    command: &str,
    force: bool,
) -> Result<InstallReport, Box<dyn Error>> {
    let content = script(command, &paths.log)?;
    let report = |action, backup| InstallReport {
        hook: paths.hook.clone(),
        action,
        backup,
        command: command.to_owned(),
    };
    match existing(&paths.hook)? {
        Existing::Ours(current) if current == content => Ok(report(InstallAction::Unchanged, None)),
        Existing::Ours(_) => {
            write_executable(&paths.hook, &content)?;
            Ok(report(InstallAction::Updated, None))
        }
        Existing::Absent => {
            write_executable(&paths.hook, &content)?;
            Ok(report(InstallAction::Created, None))
        }
        Existing::Foreign => {
            let backup = backup_path(&paths.hook);
            if !force {
                return Err(io::Error::other(format!(
                    "{} exists and was not installed by cidx. Pass --force to move it to {} and install the cidx hook; cidx uninstall-hook restores it",
                    paths.hook.display(),
                    backup.display()
                ))
                .into());
            }
            if fs::symlink_metadata(&backup).is_ok() {
                return Err(io::Error::other(format!(
                    "{} already exists. Move it aside before replacing the hook",
                    backup.display()
                ))
                .into());
            }
            fs::rename(&paths.hook, &backup)?;
            write_executable(&paths.hook, &content)?;
            Ok(report(InstallAction::Replaced, Some(backup)))
        }
    }
}

#[derive(Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum UninstallAction {
    Removed,
    /// The hook that `install --force` replaced is back in place.
    Restored,
    NotInstalled,
}

#[derive(Serialize)]
pub(crate) struct UninstallReport {
    hook: PathBuf,
    action: UninstallAction,
}

pub(crate) fn uninstall(paths: &HookPaths) -> Result<UninstallReport, Box<dyn Error>> {
    let report = |action| UninstallReport {
        hook: paths.hook.clone(),
        action,
    };
    match existing(&paths.hook)? {
        Existing::Foreign => Err(io::Error::other(format!(
            "{} was not installed by cidx. Leaving it in place",
            paths.hook.display()
        ))
        .into()),
        Existing::Absent => Ok(report(UninstallAction::NotInstalled)),
        Existing::Ours(_) => {
            fs::remove_file(&paths.hook)?;
            match fs::remove_file(&paths.log) {
                Err(error) if error.kind() != io::ErrorKind::NotFound => return Err(error.into()),
                _ => {}
            }
            let backup = backup_path(&paths.hook);
            if fs::symlink_metadata(&backup).is_ok() {
                fs::rename(&backup, &paths.hook)?;
                return Ok(report(UninstallAction::Restored));
            }
            Ok(report(UninstallAction::Removed))
        }
    }
}

/// Whether the cidx hook is installed. Repositories that route hooks elsewhere report false.
pub(crate) fn installed(root: &ScanRoot) -> Result<bool, Box<dyn Error>> {
    let paths = locate(root, "")?;
    Ok(matches!(existing(&paths.hook)?, Existing::Ours(_)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quotes_every_argument_for_the_shell() {
        let command = update_command(
            "/opt/cidx",
            &["/repo/it's here".into(), "--postgres".into()],
        );
        assert_eq!(
            command,
            r#"'/opt/cidx' update '/repo/it'\''s here' '--postgres' --commit "$commit""#
        );
        let script = script(&command, Path::new("/repo/.git/cidx-post-commit.log")).unwrap();
        assert!(script.starts_with("#!/bin/sh\n"));
        assert_eq!(script.lines().nth(1), Some(HOOK_MARKER));
        assert!(script.ends_with(" >'/repo/.git/cidx-post-commit.log' 2>&1 </dev/null &\n"));
    }

    #[test]
    fn replaces_a_foreign_hook_only_when_forced_and_restores_it() {
        let scratch = tempfile::tempdir().unwrap();
        let paths = HookPaths {
            hook: scratch.path().join("hooks/post-commit"),
            log: scratch.path().join("cidx-post-commit.log"),
        };
        let created = install(&paths, "cidx update", false).unwrap();
        assert!(matches!(created.action, InstallAction::Created));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(&paths.hook).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o755);
        }
        assert!(matches!(
            install(&paths, "cidx update", false).unwrap().action,
            InstallAction::Unchanged
        ));
        assert!(matches!(
            install(&paths, "cidx update --db x", false).unwrap().action,
            InstallAction::Updated
        ));
        fs::write(&paths.log, "log").unwrap();
        assert!(matches!(
            uninstall(&paths).unwrap().action,
            UninstallAction::Removed
        ));
        assert!(!paths.log.exists() && !paths.hook.exists());
        assert!(matches!(
            uninstall(&paths).unwrap().action,
            UninstallAction::NotInstalled
        ));

        fs::write(&paths.hook, "#!/bin/sh\necho mine\n").unwrap();
        let refused = install(&paths, "cidx update", false).err().unwrap();
        assert!(refused.to_string().contains("--force"), "{refused}");
        assert!(uninstall(&paths).is_err());
        let replaced = install(&paths, "cidx update", true).unwrap();
        assert!(matches!(replaced.action, InstallAction::Replaced));
        fs::write(&paths.hook, "#!/bin/sh\necho edited\n").unwrap();
        assert!(install(&paths, "cidx update", true).is_err());
        fs::write(&paths.hook, script("cidx update", &paths.log).unwrap()).unwrap();
        assert!(matches!(
            uninstall(&paths).unwrap().action,
            UninstallAction::Restored
        ));
        assert_eq!(
            fs::read_to_string(&paths.hook).unwrap(),
            "#!/bin/sh\necho mine\n"
        );
        assert!(!backup_path(&paths.hook).exists());
    }
}
