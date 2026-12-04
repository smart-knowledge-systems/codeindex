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
const LOG_NAME: &str = "cidx-post-commit.log";
const HOOK_MODE: u32 = 0o755;

/// Where a repository keeps its post-commit hook and this worktree's hook log.
pub(crate) struct HookPaths {
    /// The hook in the repository's own hooks directory, whatever `core.hooksPath` says.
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

pub(crate) fn git_common_dir(root: &ScanRoot) -> Result<PathBuf, Box<dyn Error>> {
    rev_parse_path(root, &["--git-common-dir"])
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

/// The hook at the repository's default location, shared by its worktrees, and this worktree's
/// log.
pub(crate) fn locate(root: &ScanRoot) -> Result<HookPaths, Box<dyn Error>> {
    Ok(HookPaths {
        hook: git_common_dir(root)?.join("hooks/post-commit"),
        log: git_path(root, LOG_NAME)?,
    })
}

/// The `core.hooksPath` setting, which routes hooks away from the default location.
pub(crate) fn hooks_path_override(root: &ScanRoot) -> Result<Option<String>, Box<dyn Error>> {
    let configured = commits::git_pinned(root, &["config", "--get", "core.hooksPath"])?;
    match configured.status.code() {
        Some(0) => Ok(Some(
            String::from_utf8_lossy(&configured.stdout)
                .trim()
                .to_owned(),
        )),
        Some(1) => Ok(None),
        _ => {
            Err(io::Error::other("could not read core.hooksPath from the Git configuration").into())
        }
    }
}

pub(crate) fn worktree_top(root: &ScanRoot) -> Result<PathBuf, Box<dyn Error>> {
    Ok(rev_parse_path(root, &["--show-toplevel"])?.canonicalize()?)
}

/// The indexed directory relative to the worktree's top level, empty for the top level itself.
pub(crate) fn worktree_subdirectory(root: &ScanRoot) -> Result<String, Box<dyn Error>> {
    let top = worktree_top(root)?;
    let relative = root.path().strip_prefix(&top).map_err(|_| {
        io::Error::other("the directory is not inside the Git worktree it belongs to")
    })?;
    relative
        .to_str()
        .map(str::to_owned)
        .ok_or_else(|| io::Error::other("hook paths must be valid UTF-8").into())
}

fn quote(text: &str) -> String {
    format!("'{}'", text.replace('\'', "'\\''"))
}

/// What a hook runs: the cidx binary, the indexed directory relative to the top level of the
/// worktree that commits, and the store and model options passed to `cidx update`.
#[derive(Debug, PartialEq)]
pub(crate) struct HookSpec {
    pub(crate) cidx: String,
    pub(crate) subdirectory: String,
    pub(crate) options: Vec<String>,
}

const COMMIT_LINE: &str = "commit=$(git rev-parse --verify --quiet HEAD) || exit 0";
/// Git runs a post-commit hook from the top of the committing worktree, so these name that
/// worktree's directory and its own log even when the hook is shared by linked worktrees.
const WORKTREE_LINES: &str = "top=$(git rev-parse --show-toplevel) || exit 0\nlog=$(git rev-parse --path-format=absolute --git-path cidx-post-commit.log) || exit 0";
const ROOT_WORD: &str = "\"$top\"";
const TAIL: [&str; 6] = [
    "--commit",
    "\"$commit\"",
    ">>\"$log\"",
    "2>&1",
    "</dev/null",
    "&",
];

impl HookSpec {
    /// The lines after the marker, which a hook routed through `core.hooksPath` can include.
    pub(crate) fn body(&self) -> String {
        let mut words = vec![quote(&self.cidx), "update".to_owned()];
        words.push(match self.subdirectory.as_str() {
            "" => ROOT_WORD.to_owned(),
            subdirectory => format!("{ROOT_WORD}/{}", quote(subdirectory)),
        });
        words.extend(self.options.iter().map(|option| quote(option)));
        words.extend(TAIL.map(str::to_owned));
        format!("{COMMIT_LINE}\n{WORKTREE_LINES}\n{}\n", words.join(" "))
    }

    /// A hook that appends each background update's output to the committing worktree's log, so
    /// the commit returns immediately.
    pub(crate) fn script(&self) -> String {
        format!("#!/bin/sh\n{HOOK_MARKER}\n{}", self.body())
    }

    fn parse(words: &[String]) -> Option<Self> {
        let (head, tail) = words.split_at_checked(words.len().checked_sub(TAIL.len())?)?;
        let [cidx, update, root, options @ ..] = head else {
            return None;
        };
        let subdirectory = match root.strip_prefix(ROOT_WORD)? {
            "" => "",
            rest => rest.strip_prefix('/')?,
        };
        (update == "update" && tail.iter().eq(TAIL.iter())).then(|| Self {
            cidx: cidx.clone(),
            subdirectory: subdirectory.to_owned(),
            options: options.to_vec(),
        })
    }
}

/// The script the first cidx hook wrote, which ran one baked directory and truncated one log.
fn previous_script(cidx: &str, root: &str, options: &[String], log: &str) -> String {
    let mut words = vec![quote(cidx), "update".to_owned(), quote(root)];
    words.extend(options.iter().map(|option| quote(option)));
    words.extend(["--commit".to_owned(), "\"$commit\"".to_owned()]);
    format!(
        "#!/bin/sh\n{HOOK_MARKER}\n{COMMIT_LINE}\n{} >{} 2>&1 </dev/null &\n",
        words.join(" "),
        quote(log)
    )
}

/// Splits a line into words with the single-quote and backslash rules `quote` relies on.
fn shell_words(line: &str) -> Option<Vec<String>> {
    let mut words = Vec::new();
    let mut word: Option<String> = None;
    let mut chars = line.chars();
    while let Some(next) = chars.next() {
        match next {
            ' ' => words.extend(word.take()),
            '\'' => {
                let word = word.get_or_insert_default();
                loop {
                    match chars.next()? {
                        '\'' => break,
                        quoted => word.push(quoted),
                    }
                }
            }
            '\\' => word.get_or_insert_default().push(chars.next()?),
            other => word.get_or_insert_default().push(other),
        }
    }
    words.extend(word);
    Some(words)
}

/// A hook cidx wrote, identified by being byte-equal to the script that cidx would write for
/// the options it names.
#[derive(Debug, PartialEq)]
enum Recognized {
    Current(HookSpec),
    /// A hook from an earlier cidx, which still runs but bakes in one worktree.
    Previous {
        cidx: String,
        options: Vec<String>,
    },
}

fn recognize(text: &str) -> Option<Recognized> {
    let words = shell_words(text.lines().last()?)?;
    if let Some(spec) = HookSpec::parse(&words) {
        return (spec.script() == text).then_some(Recognized::Current(spec));
    }
    let (head, tail) = words.split_at_checked(words.len().checked_sub(TAIL.len())?)?;
    let [cidx, update, root, options @ ..] = head else {
        return None;
    };
    let log = tail.get(2)?.strip_prefix('>')?;
    let options = options.to_vec();
    let matches = update == "update" && previous_script(cidx, root, &options, log) == text;
    matches.then(|| Recognized::Previous {
        cidx: cidx.clone(),
        options,
    })
}

enum Existing {
    Absent,
    Ours {
        hook: Recognized,
        content: String,
        mode: Option<u32>,
    },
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
    #[cfg(unix)]
    let mode = {
        use std::os::unix::fs::PermissionsExt;
        Some(metadata.permissions().mode() & 0o777)
    };
    #[cfg(not(unix))]
    let mode = None;
    let Ok(content) = String::from_utf8(fs::read(hook)?) else {
        return Ok(Existing::Foreign);
    };
    Ok(match recognize(&content) {
        Some(hook) => Existing::Ours {
            hook,
            content,
            mode,
        },
        None => Existing::Foreign,
    })
}

fn backup_path(hook: &Path) -> PathBuf {
    let mut name = hook.as_os_str().to_owned();
    name.push(BACKUP_SUFFIX);
    PathBuf::from(name)
}

#[cfg(unix)]
fn make_executable(file: &fs::File) -> io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    file.set_permissions(fs::Permissions::from_mode(HOOK_MODE))
}

#[cfg(not(unix))]
fn make_executable(_: &fs::File) -> io::Result<()> {
    Ok(())
}

/// Writes through a sibling file so a reader never sees a partial hook.
fn write_executable(path: &Path, content: &str) -> io::Result<()> {
    let parent = path
        .parent()
        .ok_or_else(|| io::Error::other("the hook path has no parent directory"))?;
    fs::create_dir_all(parent)?;
    let mut file = tempfile::NamedTempFile::new_in(parent)?;
    io::Write::write_all(&mut file, content.as_bytes())?;
    make_executable(file.as_file())?;
    file.persist(path).map_err(|error| error.error)?;
    Ok(())
}

#[derive(Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum InstallAction {
    Created,
    /// The hook's content or its executable mode changed.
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

/// Refuses when `core.hooksPath` routes hooks elsewhere, which cidx leaves to its owner.
pub(crate) fn require_default_hooks(
    root: &ScanRoot,
    spec: &HookSpec,
) -> Result<(), Box<dyn Error>> {
    match hooks_path_override(root)? {
        Some(value) => Err(io::Error::other(format!(
            "core.hooksPath is set to {value}, so cidx will not install a hook. Add these lines to that post-commit hook instead:\n{}",
            spec.body()
        ))
        .into()),
        None => Ok(()),
    }
}

#[cfg(feature = "inference")]
pub(crate) fn require_replaceable_hook(paths: &HookPaths) -> Result<(), Box<dyn Error>> {
    if matches!(existing(&paths.hook)?, Existing::Foreign) {
        return Err(foreign_hook_error(&paths.hook).into());
    }
    Ok(())
}

fn foreign_hook_error(hook: &Path) -> io::Error {
    io::Error::other(format!(
        "{} exists and was not installed by cidx. Pass --force to move it to {} and install the cidx hook; cidx uninstall-hook restores it",
        hook.display(),
        backup_path(hook).display()
    ))
}

pub(crate) fn install(
    paths: &HookPaths,
    spec: &HookSpec,
    force: bool,
) -> Result<InstallReport, Box<dyn Error>> {
    let content = spec.script();
    let report = |action, backup| InstallReport {
        hook: paths.hook.clone(),
        action,
        backup,
        command: spec.body(),
    };
    match existing(&paths.hook)? {
        Existing::Ours {
            content: current,
            mode,
            ..
        } if current == content => {
            if mode.is_none_or(|mode| mode == HOOK_MODE) {
                return Ok(report(InstallAction::Unchanged, None));
            }
            make_executable(&fs::File::open(&paths.hook)?)?;
            Ok(report(InstallAction::Updated, None))
        }
        Existing::Ours { .. } => {
            write_executable(&paths.hook, &content)?;
            Ok(report(InstallAction::Updated, None))
        }
        Existing::Absent => {
            write_executable(&paths.hook, &content)?;
            Ok(report(InstallAction::Created, None))
        }
        Existing::Foreign => {
            if !force {
                return Err(foreign_hook_error(&paths.hook).into());
            }
            let backup = backup_path(&paths.hook);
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
        Existing::Ours { .. } => {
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

/// Whether Git will run a working cidx hook after each commit, or why it will not.
pub(crate) fn diagnose(root: &ScanRoot) -> Result<String, String> {
    let paths = locate(root).map_err(|error| error.to_string())?;
    let routed = hooks_path_override(root).map_err(|error| error.to_string())?;
    let existing = existing(&paths.hook).map_err(|error| error.to_string())?;
    let hook = paths.hook.display();
    let (hook_spec, mode) = match (existing, routed) {
        (Existing::Ours { .. }, Some(value)) => {
            return Err(format!(
                "core.hooksPath is set to {value}, so Git does not run the cidx hook at {hook}. Run cidx install-hook for the lines to add there"
            ));
        }
        (_, Some(value)) => {
            return Err(format!(
                "core.hooksPath is set to {value}. Run cidx install-hook for the lines to add to its post-commit hook"
            ));
        }
        (Existing::Absent, None) => {
            return Err(
                "no cidx post-commit hook. Run cidx install-hook to update after each commit"
                    .to_owned(),
            );
        }
        (Existing::Foreign, None) => {
            return Err(format!("{hook} was not installed by cidx"));
        }
        (Existing::Ours { hook, mode, .. }, None) => (hook, mode),
    };
    let (cidx, options) = match hook_spec {
        Recognized::Current(spec) => (spec.cidx, spec.options),
        Recognized::Previous { .. } => {
            return Err(format!(
                "{hook} was written by an earlier cidx. Run cidx install-hook to update it"
            ));
        }
    };
    if mode.is_some_and(|mode| mode & 0o100 == 0) {
        return Err(format!(
            "{hook} is not executable, so Git skips it. Run cidx install-hook to restore its mode"
        ));
    }
    if !Path::new(&cidx).is_file() {
        return Err(format!(
            "the hook runs {cidx}, which no longer exists. Run cidx install-hook from the current build"
        ));
    }
    if options.iter().any(|option| option == "--postgres")
        && std::env::var_os("CIDX_DATABASE_URL").is_none()
    {
        return Err(
            "the hook uses --postgres but CIDX_DATABASE_URL is not set here. Set it in the environment that commits"
                .to_owned(),
        );
    }
    Ok("the post-commit hook runs cidx update".to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn spec(options: &[&str]) -> HookSpec {
        HookSpec {
            cidx: "/opt/cidx".into(),
            subdirectory: String::new(),
            options: options.iter().map(|option| (*option).to_owned()).collect(),
        }
    }

    #[test]
    fn quotes_every_argument_and_recognizes_only_its_own_scripts() {
        let nested = HookSpec {
            cidx: "/opt/it's/cidx".into(),
            subdirectory: "src/it's here".into(),
            options: vec!["--db".into(), "/data/index.db".into()],
        };
        let script = nested.script();
        assert!(script.starts_with(&format!("#!/bin/sh\n{HOOK_MARKER}\n")));
        assert!(script.ends_with(
            r#"'/opt/it'\''s/cidx' update "$top"/'src/it'\''s here' '--db' '/data/index.db' --commit "$commit" >>"$log" 2>&1 </dev/null &
"#
        ));
        assert_eq!(recognize(&script), Some(Recognized::Current(nested)));
        let top = spec(&["--postgres"]);
        assert_eq!(recognize(&top.script()), Some(Recognized::Current(top)));

        let options = vec!["--db".to_owned(), "/r/.cidx-rust.db".to_owned()];
        let previous = previous_script("/opt/cidx", "/r", &options, "/r/.git/cidx-post-commit.log");
        assert_eq!(
            recognize(&previous),
            Some(Recognized::Previous {
                cidx: "/opt/cidx".into(),
                options
            })
        );

        let appended = format!("{}echo mine\n", spec(&[]).script());
        let edited = spec(&[]).script().replace("2>&1", "2>/dev/null");
        for foreign in [appended, edited, "#!/bin/sh\necho mine\n".to_owned()] {
            assert_eq!(recognize(&foreign), None, "{foreign}");
        }
    }

    #[test]
    fn replaces_a_foreign_hook_only_when_forced_and_restores_it() {
        let scratch = tempfile::tempdir().unwrap();
        let paths = HookPaths {
            hook: scratch.path().join("hooks/post-commit"),
            log: scratch.path().join(LOG_NAME),
        };
        let first = spec(&[]);
        let created = install(&paths, &first, false).unwrap();
        assert!(matches!(created.action, InstallAction::Created));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = || fs::metadata(&paths.hook).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode(), HOOK_MODE);
            fs::set_permissions(&paths.hook, fs::Permissions::from_mode(0o644)).unwrap();
            assert!(matches!(
                install(&paths, &first, false).unwrap().action,
                InstallAction::Updated
            ));
            assert_eq!(mode(), HOOK_MODE);
        }
        assert!(matches!(
            install(&paths, &first, false).unwrap().action,
            InstallAction::Unchanged
        ));
        assert!(matches!(
            install(&paths, &spec(&["--postgres"]), false)
                .unwrap()
                .action,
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
        let refused = install(&paths, &first, false).err().unwrap();
        assert!(refused.to_string().contains("--force"), "{refused}");
        assert!(uninstall(&paths).is_err());
        let replaced = install(&paths, &first, true).unwrap();
        assert!(matches!(replaced.action, InstallAction::Replaced));
        fs::write(&paths.hook, "#!/bin/sh\necho edited\n").unwrap();
        assert!(install(&paths, &first, true).is_err());
        fs::write(&paths.hook, first.script()).unwrap();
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
