use std::error::Error;
use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};

use crate::{commits, hooks, models, source::sha256_hex, storage, walker::ScanRoot};

pub(crate) const DEFAULT_SQLITE_NAME: &str = ".cidx-rust.db";

pub(crate) struct Location {
    pub(crate) root: ScanRoot,
    pub(crate) key: String,
    checkout: Option<Checkout>,
    target: OwnedTarget,
    default_sqlite: bool,
}

struct Checkout {
    identity: String,
    main: Option<PathBuf>,
    sqlite_home: SqliteHome,
}

enum Origin {
    Remote(String),
    Local(PathBuf),
}

enum SqliteHome {
    Main,
    LocalOrigin(PathBuf),
    Registered { fallback: Option<PathBuf> },
}

enum OwnedTarget {
    Sqlite(PathBuf),
    Postgres(String),
}

pub(crate) fn database_url() -> io::Result<String> {
    std::env::var("CIDX_DATABASE_URL")
        .map_err(|_| io::Error::other("--postgres requires CIDX_DATABASE_URL"))
}

pub(crate) fn select_root(path: &Path, exact: bool) -> io::Result<ScanRoot> {
    let root = ScanRoot::open(path)?;
    if !exact
        && path == Path::new(".")
        && let Ok(top) = hooks::worktree_top(&root)
    {
        root.ensure_current()?;
        return ScanRoot::open(&top);
    }
    Ok(root)
}

impl Checkout {
    fn at(root: &ScanRoot) -> Result<Option<Self>, Box<dyn Error>> {
        if hooks::worktree_top(root).ok().as_deref() != Some(root.path()) {
            return Ok(None);
        }
        let main = main_worktree(root)?;
        let (identity, sqlite_home) = match read_origin(root)? {
            Some(Origin::Remote(identity)) => (identity, SqliteHome::Registered { fallback: None }),
            Some(Origin::Local(path)) => local_origin(&path)?,
            None => {
                let identity = match &main {
                    Some(main) => format!("local:{}", main.display()),
                    None => format!("git:{}", hooks::git_common_dir(root)?.display()),
                };
                (identity, SqliteHome::Main)
            }
        };
        Ok(Some(Self {
            identity: sha256_hex(identity.as_bytes()),
            main,
            sqlite_home,
        }))
    }

    fn mapping(&self) -> io::Result<PathBuf> {
        Ok(models::data_directory()?
            .join("sqlite-primary")
            .join(&self.identity))
    }

    fn designated_root(&self, checkout_root: &Path) -> Result<PathBuf, Box<dyn Error>> {
        let fallback = match &self.sqlite_home {
            SqliteHome::Main => return Ok(self.main_root()?.to_owned()),
            SqliteHome::LocalOrigin(path) => return Ok(path.clone()),
            SqliteHome::Registered { fallback } => fallback.as_deref(),
        };
        let path = match fs::read(self.mapping()?) {
            Ok(data) => serde_json::from_slice::<PathBuf>(&data)?,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                return Ok(fallback.map_or_else(|| self.main_root(), Ok)?.to_owned());
            }
            Err(error) => return Err(error.into()),
        };
        if path == checkout_root || self.main.as_deref() == Some(&path) {
            return Ok(path);
        }
        let valid = ScanRoot::open(&path)
            .ok()
            .filter(|root| root.path() == path)
            .and_then(|root| Self::at(&root).ok().flatten())
            .is_some_and(|registered| {
                registered.identity == self.identity && registered.main.as_deref() == Some(&path)
            });
        if !valid {
            return Err(io::Error::other(format!(
                "the main cidx checkout at {} is unavailable or has changed. From the intended main checkout run cidx init --primary, or use --db",
                path.display()
            ))
            .into());
        }
        Ok(path)
    }

    fn main_root(&self) -> io::Result<&Path> {
        self.main.as_deref().ok_or_else(|| {
            io::Error::other("the main Git repository is bare. Use --db or --postgres, or designate a standalone checkout with cidx init --primary")
        })
    }

    fn record(&self, root: &Path, replace: bool) -> Result<(), Box<dyn Error>> {
        let path = self.mapping()?;
        let directory = path.parent().expect("mapping parent");
        fs::create_dir_all(directory)?;
        let mut entry = tempfile::NamedTempFile::new_in(directory)?;
        serde_json::to_writer(&mut entry, root)?;
        entry.flush()?;
        entry.as_file().sync_all()?;
        if replace {
            entry.persist(path)?;
        } else if let Err(error) = entry.persist_noclobber(path)
            && error.error.kind() != io::ErrorKind::AlreadyExists
        {
            return Err(error.into());
        }
        Ok(())
    }
}

fn main_worktree(root: &ScanRoot) -> Result<Option<PathBuf>, Box<dyn Error>> {
    let worktrees = commits::git_pinned(root, &["worktree", "list", "--porcelain", "-z"])?;
    let output = std::str::from_utf8(&worktrees.stdout)?;
    let mut fields = output.split('\0');
    let main = fields
        .next()
        .and_then(|entry| entry.strip_prefix("worktree "))
        .filter(|_| worktrees.status.success())
        .ok_or_else(|| io::Error::other("could not identify the main Git worktree"))?;
    let bare = fields
        .take_while(|field| !field.is_empty())
        .any(|field| field == "bare");
    Ok((!bare).then(|| PathBuf::from(main)))
}

fn read_origin(root: &ScanRoot) -> Result<Option<Origin>, Box<dyn Error>> {
    let origin = commits::git_pinned(root, &["remote", "get-url", "origin"])?;
    if !origin.status.success() {
        return Ok(None);
    }
    let origin = std::str::from_utf8(&origin.stdout)?;
    Ok(normalize_origin(
        origin.strip_suffix('\n').unwrap_or(origin),
        root.path(),
    ))
}

fn local_origin(path: &Path) -> Result<(String, SqliteHome), Box<dyn Error>> {
    if let Ok(root) = ScanRoot::open(path)
        && hooks::worktree_top(&root).ok().as_deref() == Some(root.path())
        && let Some(main) = main_worktree(&root)?
    {
        if let Some(Origin::Remote(identity)) = read_origin(&root)? {
            return Ok((
                identity,
                SqliteHome::Registered {
                    fallback: Some(main),
                },
            ));
        }
        return Ok((
            format!("local:{}", main.display()),
            SqliteHome::LocalOrigin(main),
        ));
    }
    Ok((
        format!("local:{}", path.display()),
        SqliteHome::Registered { fallback: None },
    ))
}

pub(crate) fn checkout_identity(path: &Path) -> Option<String> {
    Some(Checkout::at(&ScanRoot::open(path).ok()?).ok()??.identity)
}

fn normalize_origin(origin: &str, root: &Path) -> Option<Origin> {
    let (scheme, address) = origin.split_once("://").unwrap_or(("", origin));
    let ssh = match scheme {
        "" => {
            let separator = address.find(':').and_then(|first| {
                if address[..first].rsplit('@').next()?.starts_with('[')
                    && !address[..first].contains(']')
                {
                    let close = first + address[first..].find(']')?;
                    address[close + 1..].starts_with(':').then_some(close + 1)
                } else {
                    Some(first)
                }
            });
            separator.and_then(|i| {
                let (authority, path) = address.split_at(i);
                (!authority.contains('/')).then_some((authority, &path[1..]))
            })
        }
        "ssh" => address.find('/').map(|i| address.split_at(i)),
        _ => None,
    };
    if let Some((authority, path)) = ssh {
        let (user, host) = authority
            .rsplit_once('@')
            .map_or(("", authority), |(user, host)| (user, host));
        let host = if scheme == "ssh" {
            host.strip_suffix(":22").unwrap_or(host)
        } else {
            host
        };
        let host = host.to_ascii_lowercase();
        if host.is_empty() || path.is_empty() {
            return None;
        }
        if host == "github.com" && user == "git" && !path.trim_start_matches('/').starts_with('~') {
            return web_origin(&host, path);
        }
        return Some(Origin::Remote(format!("ssh:{user}\0{host}\0{path}")));
    }
    let remote = match scheme {
        "http" | "https" | "git" => address.split_once('/'),
        _ => None,
    };
    if let Some((authority, path)) = remote {
        let host = authority.rsplit('@').next()?.to_ascii_lowercase();
        let default_port = match scheme {
            "http" => ":80",
            "https" => ":443",
            "git" => ":9418",
            _ => "",
        };
        let host = host.strip_suffix(default_port).unwrap_or(&host);
        return web_origin(host, path);
    }
    if matches!(scheme, "" | "file") {
        return Some(Origin::Local(root.join(address).canonicalize().ok()?));
    }
    None
}

fn web_origin(host: &str, path: &str) -> Option<Origin> {
    let path = path.trim_matches('/');
    let path = path.strip_suffix(".git").unwrap_or(path);
    (!host.is_empty() && !path.is_empty() && !path.contains(['?', '#', '\r', '\n']))
        .then(|| Origin::Remote(format!("remote:{host}/{path}")))
}

pub(crate) fn default_sqlite_path(root: &ScanRoot) -> Result<PathBuf, Box<dyn Error>> {
    default_sqlite(root, Checkout::at(root)?.as_ref())
}

fn default_sqlite(root: &ScanRoot, checkout: Option<&Checkout>) -> Result<PathBuf, Box<dyn Error>> {
    let directory = match checkout {
        Some(checkout) => checkout.designated_root(root.path())?,
        None => root.path().to_owned(),
    };
    Ok(directory.join(DEFAULT_SQLITE_NAME))
}

impl Location {
    pub(crate) fn open(
        path: &Path,
        db: Option<&Path>,
        postgres: bool,
    ) -> Result<Self, Box<dyn Error>> {
        let root = select_root(path, db.is_some())?;
        let key = root
            .path()
            .to_str()
            .ok_or_else(|| io::Error::other("the repository root must be valid UTF-8"))?
            .to_owned();
        let checkout = Checkout::at(&root)?;
        let target = if postgres {
            OwnedTarget::Postgres(database_url()?)
        } else {
            let path = match db {
                Some(path) => path.to_owned(),
                None => default_sqlite(&root, checkout.as_ref())?,
            };
            OwnedTarget::Sqlite(storage::resolve_sqlite_search_path(&path)?)
        };
        Ok(Self {
            root,
            key,
            checkout,
            target,
            default_sqlite: db.is_none() && !postgres,
        })
    }

    pub(crate) fn target(&self) -> storage::Target<'_> {
        match &self.target {
            OwnedTarget::Sqlite(path) => storage::Target::Sqlite(path),
            OwnedTarget::Postgres(connection) => storage::Target::Postgres(connection),
        }
    }

    pub(crate) fn sqlite_path(&self) -> Option<&Path> {
        match &self.target {
            OwnedTarget::Sqlite(path) => Some(path),
            OwnedTarget::Postgres(_) => None,
        }
    }

    pub(crate) fn identity(&self) -> Option<&str> {
        self.checkout
            .as_ref()
            .map(|checkout| checkout.identity.as_str())
    }

    pub(crate) fn claim_primary(&self) -> Result<(), Box<dyn Error>> {
        if let (true, Some(checkout), Some(db)) =
            (self.default_sqlite, &self.checkout, self.sqlite_path())
            && matches!(checkout.sqlite_home, SqliteHome::Registered { .. })
        {
            self.root.ensure_current()?;
            let primary = db.parent().expect("resolved database parent");
            if !checkout.mapping()?.try_exists()? {
                checkout.record(primary, false)?;
            }
            if checkout.designated_root(self.root.path())? != primary {
                return Err(
                    io::Error::other("the main cidx checkout changed; rerun the command").into(),
                );
            }
        }
        Ok(())
    }
}

pub(crate) fn initialize_primary(path: &Path) -> Result<storage::InitReport, Box<dyn Error>> {
    let root = select_root(path, false)?;
    let checkout = Checkout::at(&root)?
        .ok_or_else(|| io::Error::other("--primary requires a Git checkout"))?;
    if checkout.main_root()? != root.path() {
        return Err(io::Error::other(
            "run cidx init --primary from the intended main Git checkout",
        )
        .into());
    }
    if let SqliteHome::LocalOrigin(source) = &checkout.sqlite_home
        && source != root.path()
    {
        return Err(io::Error::other(format!(
            "this clone uses the local origin checkout at {}; run cidx init there or use --db",
            source.display()
        ))
        .into());
    }
    let report = storage::init_sqlite(&root.path().join(DEFAULT_SQLITE_NAME))?;
    if matches!(checkout.sqlite_home, SqliteHome::Registered { .. }) {
        checkout.record(root.path(), true)?;
    }
    Ok(report)
}
