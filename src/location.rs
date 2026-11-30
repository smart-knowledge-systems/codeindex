use std::{
    error::Error,
    io,
    path::{Path, PathBuf},
};

use crate::{storage, walker::ScanRoot};

/// SQLite index file name under the selected directory when `--db` is absent.
pub(crate) const DEFAULT_SQLITE_NAME: &str = ".cidx-rust.db";

/// A pinned scan root and the index that holds its snapshot.
pub(crate) struct Location {
    pub(crate) root: ScanRoot,
    /// The root's canonical path, which identifies its snapshot.
    pub(crate) key: String,
    target: OwnedTarget,
}

enum OwnedTarget {
    Sqlite(PathBuf),
    Postgres(String),
}

pub(crate) fn database_url() -> io::Result<String> {
    std::env::var("CIDX_DATABASE_URL")
        .map_err(|_| io::Error::other("--postgres requires CIDX_DATABASE_URL"))
}

impl Location {
    pub(crate) fn open(
        path: &Path,
        db: Option<&Path>,
        postgres: bool,
    ) -> Result<Self, Box<dyn Error>> {
        let root = ScanRoot::open(path)?;
        let key = root
            .path()
            .to_str()
            .ok_or_else(|| io::Error::other("the repository root must be valid UTF-8"))?
            .to_owned();
        let target = if postgres {
            OwnedTarget::Postgres(database_url()?)
        } else {
            let path = db.map_or_else(|| root.path().join(DEFAULT_SQLITE_NAME), Path::to_owned);
            OwnedTarget::Sqlite(storage::resolve_sqlite_search_path(&path)?)
        };
        Ok(Self { root, key, target })
    }

    pub(crate) fn target(&self) -> storage::Target<'_> {
        match &self.target {
            OwnedTarget::Sqlite(path) => storage::Target::Sqlite(path),
            OwnedTarget::Postgres(connection) => storage::Target::Postgres(connection),
        }
    }

    /// The SQLite index path, which a hook passes back to `cidx update`.
    pub(crate) fn sqlite_path(&self) -> Option<&Path> {
        match &self.target {
            OwnedTarget::Sqlite(path) => Some(path),
            OwnedTarget::Postgres(_) => None,
        }
    }
}
