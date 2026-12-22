use std::{error::Error, io};

use crate::location::Location;
use postgres::{GenericClient, IsolationLevel};
use rusqlite::TransactionBehavior;
use serde::Serialize;

use super::{
    POSTGRES_FORMAT_ID, SCHEMA_VERSION, SqliteState, Target, checkpoint, connect_postgres,
    migrate_sqlite, open_existing_sqlite, open_sqlite, require_current_version,
    resolve_sqlite_search_path, sqlite_state,
};

#[derive(Clone, Debug, Serialize)]
pub(crate) struct Repository {
    pub(crate) name: String,
    pub(crate) root: String,
    #[serde(skip)]
    pub(crate) host: String,
    #[serde(skip)]
    pub(crate) identity: Option<String>,
    pub(crate) added_at: i64,
}

#[derive(Debug)]
pub(crate) struct RepositoryStatus {
    pub(crate) repository: Repository,
    pub(crate) snapshot_root: String,
    pub(crate) indexed: bool,
    pub(crate) revision: Option<String>,
    pub(crate) indexed_files: Option<i64>,
    pub(crate) eligible_files: Option<i64>,
}

impl RepositoryStatus {
    pub(crate) fn report(
        &self,
        target: Target<'_>,
        local_host: Option<&str>,
        include_status: bool,
    ) -> serde_json::Value {
        let mut entry = serde_json::json!({
            "name": self.repository.name,
            "added_at": self.repository.added_at,
        });
        if matches!(target, Target::Sqlite(_)) || local_host == Some(&self.repository.host) {
            entry["root"] = serde_json::json!(self.repository.root);
        }
        if include_status {
            entry["indexed"] = serde_json::json!(self.indexed);
            entry["revision"] = serde_json::json!(self.revision);
            entry["indexed_files"] = serde_json::json!(self.indexed_files);
            entry["eligible_files"] = serde_json::json!(self.eligible_files);
        }
        entry
    }
}

pub(crate) fn validate_name(name: &str) -> io::Result<()> {
    if name.len() <= 64
        && !name.eq_ignore_ascii_case("all")
        && !name.eq_ignore_ascii_case("project")
        && name
            .as_bytes()
            .first()
            .is_some_and(u8::is_ascii_alphanumeric)
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.'))
    {
        Ok(())
    } else {
        Err(io::Error::other(
            "repository names must start with an ASCII letter or digit, use only letters, digits, '.', '_' or '-', and contain at most 64 bytes. 'all' and 'project' are reserved",
        ))
    }
}

pub(crate) fn host() -> io::Result<String> {
    machine_id().map(|id| crate::source::sha256_hex(&id))
}

#[cfg(target_os = "macos")]
fn machine_id() -> io::Result<Vec<u8>> {
    let mut id = [0_u8; 16];
    let timeout = libc::timespec {
        tv_sec: 1,
        tv_nsec: 0,
    };
    // gethostuuid writes exactly 16 bytes into the caller's buffer.
    let result = unsafe { libc::gethostuuid(id.as_mut_ptr(), &timeout) };
    if result == 0 {
        Ok(id.to_vec())
    } else {
        Err(io::Error::last_os_error())
    }
}

#[cfg(target_os = "linux")]
fn machine_id() -> io::Result<Vec<u8>> {
    let id = std::fs::read_to_string("/etc/machine-id")?;
    let id = id.trim();
    if id.len() != 32
        || !id.bytes().all(|byte| byte.is_ascii_hexdigit())
        || id.bytes().all(|byte| byte == b'0')
    {
        return Err(io::Error::other(
            "invalid /etc/machine-id for repository ownership",
        ));
    }
    Ok(id.to_ascii_lowercase().into_bytes())
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
fn machine_id() -> io::Result<Vec<u8>> {
    Err(io::Error::other(
        "repository ownership requires a macOS or Linux machine ID",
    ))
}

#[cfg(any(feature = "inference", test))]
pub(super) fn require_owner(owner: Option<&str>) -> io::Result<()> {
    if let Some(owner) = owner
        && owner != host()?
    {
        return Err(io::Error::other(
            "repository is registered on a different machine",
        ));
    }
    Ok(())
}

pub(crate) fn pg_version(client: &mut impl GenericClient) -> Result<Option<i32>, Box<dyn Error>> {
    let present: bool = client
        .query_one(
            "SELECT pg_catalog.to_regclass('cidx_rust.index_metadata') IS NOT NULL",
            &[],
        )?
        .try_get(0)?;
    if !present {
        return Ok(None);
    }
    let row = client.query_one(
        "SELECT format_id, schema_version FROM cidx_rust.index_metadata WHERE singleton",
        &[],
    )?;
    if row.try_get::<_, &str>(0)? != POSTGRES_FORMAT_ID {
        return Err(io::Error::other("PostgreSQL schema does not belong to cidx").into());
    }
    Ok(Some(row.try_get(1)?))
}

pub(crate) fn repositories(target: Target<'_>) -> Result<Vec<RepositoryStatus>, Box<dyn Error>> {
    read_repositories(target, false, None)
}

pub(super) struct CheckoutSelection<'a> {
    pub(super) root: &'a str,
    pub(super) identity: &'a str,
    pub(super) host: String,
}

impl<'a> CheckoutSelection<'a> {
    pub(super) fn at(location: &'a Location) -> Option<Self> {
        Some(Self {
            root: &location.key,
            identity: location.identity()?,
            host: host().ok()?,
        })
    }
}

pub(crate) fn checkout_repositories(
    location: &Location,
    allow_absent: bool,
) -> Result<Vec<RepositoryStatus>, Box<dyn Error>> {
    read_repositories(
        location.target(),
        allow_absent,
        CheckoutSelection::at(location),
    )
}

pub(super) fn selected_registry_sql(version: i32, schema: &str, parameters: [&str; 3]) -> String {
    let identity = if version == 7 {
        "CAST(NULL AS TEXT) AS identity"
    } else {
        "identity"
    };
    let [checkout, current_identity, host] = parameters;
    format!(
        "WITH registry AS (
             SELECT name, root, host, added_at, {identity} FROM {schema}repository_registry
         ), selected AS (
             SELECT *, CASE
                 WHEN identity = {current_identity} AND host = {host}
                      AND NOT EXISTS (SELECT 1 FROM registry WHERE root = {checkout})
                 THEN {checkout} ELSE root END AS snapshot_root
             FROM registry
         )"
    )
}

fn registry_query(version: i32, schema: &str, parameters: [&str; 3], order: &str) -> String {
    let selected = selected_registry_sql(version, schema, parameters);
    format!(
        "{selected}
         SELECT rr.name, rr.root, rr.host, rr.added_at, rr.identity, rr.snapshot_root,
                r.root IS NOT NULL, r.revision, r.indexed_files, r.eligible_files
         FROM selected rr LEFT JOIN {schema}repositories r ON rr.snapshot_root = r.root
         ORDER BY rr.name {order}"
    )
}

fn registry_available(
    backend: &'static str,
    version: Option<i32>,
    allow_absent: bool,
) -> Result<Option<i32>, Box<dyn Error>> {
    match version {
        None if allow_absent => Ok(None),
        None => Err(io::Error::other(format!("no cidx index in the {backend} database")).into()),
        Some(version) if (7..=SCHEMA_VERSION).contains(&version) => Ok(Some(version)),
        Some(version) if allow_absent && version < 7 => Ok(None),
        Some(version) => {
            require_current_version(backend, version)?;
            Ok(Some(version))
        }
    }
}

fn read_repositories(
    target: Target<'_>,
    allow_absent: bool,
    checkout: Option<CheckoutSelection<'_>>,
) -> Result<Vec<RepositoryStatus>, Box<dyn Error>> {
    let root = checkout.as_ref().map(|checkout| checkout.root);
    let identity = checkout.as_ref().map(|checkout| checkout.identity);
    let host = checkout.as_ref().map(|checkout| checkout.host.as_str());
    match target {
        Target::Sqlite(path) => {
            if allow_absent && !resolve_sqlite_search_path(path)?.try_exists()? {
                return Ok(Vec::new());
            }
            let mut connection = open_existing_sqlite(path)?;
            let tx = connection.transaction()?;
            let version = match sqlite_state(&tx)? {
                SqliteState::Empty => None,
                SqliteState::Owned(version) => Some(version),
            };
            let Some(version) = registry_available("SQLite", version, allow_absent)? else {
                return Ok(Vec::new());
            };
            let mut query = tx.prepare(&registry_query(version, "", ["?1", "?2", "?3"], ""))?;
            Ok(query
                .query_map(rusqlite::params![root, identity, host], |row| {
                    Ok(RepositoryStatus {
                        repository: Repository {
                            name: row.get(0)?,
                            root: row.get(1)?,
                            host: row.get(2)?,
                            added_at: row.get(3)?,
                            identity: row.get(4)?,
                        },
                        snapshot_root: row.get(5)?,
                        indexed: row.get(6)?,
                        revision: row.get(7)?,
                        indexed_files: row.get(8)?,
                        eligible_files: row.get(9)?,
                    })
                })?
                .collect::<Result<_, _>>()?)
        }
        Target::Postgres(connection) => {
            let mut client = connect_postgres(connection)?;
            let mut tx = client
                .build_transaction()
                .read_only(true)
                .isolation_level(IsolationLevel::RepeatableRead)
                .start()?;
            tx.batch_execute("SET LOCAL search_path = pg_catalog")?;
            let version = pg_version(&mut tx)?;
            let Some(version) = registry_available("PostgreSQL", version, allow_absent)? else {
                return Ok(Vec::new());
            };
            Ok(tx
                .query(
                    &registry_query(version, "cidx_rust.", ["$1", "$2", "$3"], "COLLATE \"C\""),
                    &[&root, &identity, &host],
                )?
                .iter()
                .map(|row| {
                    Ok(RepositoryStatus {
                        repository: Repository {
                            name: row.try_get(0)?,
                            root: row.try_get(1)?,
                            host: row.try_get(2)?,
                            added_at: row.try_get(3)?,
                            identity: row.try_get(4)?,
                        },
                        snapshot_root: row.try_get(5)?,
                        indexed: row.try_get(6)?,
                        revision: row.try_get(7)?,
                        indexed_files: row.try_get(8)?,
                        eligible_files: row.try_get(9)?,
                    })
                })
                .collect::<Result<_, postgres::Error>>()?)
        }
    }
}

pub(crate) fn named(target: Target<'_>, name: &str) -> Result<RepositoryStatus, Box<dyn Error>> {
    validate_name(name)?;
    repositories(target)?
        .into_iter()
        .find(|status| status.repository.name.eq_ignore_ascii_case(name))
        .ok_or_else(|| io::Error::other(format!("repository '{name}' is not registered")).into())
}

pub(super) fn lock_postgres_root(
    tx: &mut postgres::Transaction<'_>,
    root: &str,
) -> Result<(), postgres::Error> {
    tx.query_one(
        "SELECT pg_catalog.pg_advisory_xact_lock(pg_catalog.hashtextextended($1, 0))",
        &[&root],
    )?;
    Ok(())
}

fn conflict(root: bool, name: bool, identity: bool) -> Option<io::Error> {
    if identity {
        Some(io::Error::other("logical repository is already registered"))
    } else if root {
        Some(io::Error::other("canonical root is already registered"))
    } else if name {
        Some(io::Error::other("repository name is already registered"))
    } else {
        None
    }
}

fn postgres_conflict(
    tx: &mut postgres::Transaction<'_>,
    repo: &Repository,
) -> Result<Option<io::Error>, postgres::Error> {
    let row = tx.query_one(
        "SELECT EXISTS (SELECT 1 FROM cidx_rust.repository_registry WHERE root = $1),
                EXISTS (SELECT 1 FROM cidx_rust.repository_registry
                        WHERE lower(name COLLATE \"C\") = lower($2 COLLATE \"C\")),
                EXISTS (SELECT 1 FROM cidx_rust.repository_registry
                        WHERE host = $3 AND identity = $4 AND root <> $1)",
        &[&repo.root, &repo.name, &repo.host, &repo.identity],
    )?;
    Ok(conflict(row.try_get(0)?, row.try_get(1)?, row.try_get(2)?))
}

pub(crate) fn register(
    target: Target<'_>,
    repo: &Repository,
    force: bool,
) -> Result<(), Box<dyn Error>> {
    validate_name(&repo.name)?;
    let inserted = match target {
        Target::Sqlite(path) => {
            let mut connection = open_sqlite(path)?;
            let tx = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
            migrate_sqlite(&tx)?;
            let adopted = tx.execute(
                "UPDATE repository_registry SET identity = ?4
                 WHERE root = ?1 AND lower(name) = lower(?2) AND host = ?3
                   AND identity IS NULL AND ?4 IS NOT NULL
                   AND NOT EXISTS (SELECT 1 FROM repository_registry
                                   WHERE host = ?3 AND identity = ?4)",
                rusqlite::params![repo.root, repo.name, repo.host, repo.identity],
            )? != 0;
            let inserted = adopted
                || tx.execute(
                    "INSERT INTO repository_registry (name, root, host, added_at, identity)
                     VALUES (?1, ?2, ?3, ?4, ?5) ON CONFLICT DO NOTHING",
                    rusqlite::params![
                        repo.name,
                        repo.root,
                        repo.host,
                        repo.added_at,
                        repo.identity
                    ],
                )? != 0;
            if !inserted {
                let (root, name, identity) = tx.query_row(
                    "SELECT EXISTS (SELECT 1 FROM repository_registry WHERE root = ?1),
                            EXISTS (SELECT 1 FROM repository_registry WHERE lower(name) = lower(?2)),
                            EXISTS (SELECT 1 FROM repository_registry
                                    WHERE host = ?3 AND identity = ?4 AND root <> ?1)",
                    rusqlite::params![repo.root, repo.name, repo.host, repo.identity],
                    |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
                )?;
                if let Some(error) = conflict(root, name, identity) {
                    return Err(error.into());
                }
            }
            tx.commit()?;
            inserted
        }
        Target::Postgres(connection) => {
            let mut client = connect_postgres(connection)?;
            super::migrate_postgres(&mut client)?;
            let mut tx = client.transaction()?;
            tx.batch_execute("SET LOCAL search_path = pg_catalog")?;
            lock_postgres_root(&mut tx, &repo.root)?;
            if let Some(identity) = &repo.identity {
                lock_postgres_root(
                    &mut tx,
                    &format!("repository identity:{}:{identity}", repo.host),
                )?;
                let adopted = tx.execute(
                    "UPDATE cidx_rust.repository_registry SET identity = $4
                     WHERE root = $1 AND lower(name COLLATE \"C\") = lower($2 COLLATE \"C\") AND host = $3
                       AND identity IS NULL
                       AND NOT EXISTS (SELECT 1 FROM cidx_rust.repository_registry
                                       WHERE host = $3 AND identity = $4)",
                    &[&repo.root, &repo.name, &repo.host, &identity],
                )? != 0;
                if adopted {
                    tx.commit()?;
                    return Ok(());
                }
            }
            if let Some(error) = postgres_conflict(&mut tx, repo)? {
                return Err(error.into());
            }
            if !force
                && tx
                    .query_one(
                        "SELECT EXISTS (SELECT 1 FROM cidx_rust.repositories WHERE root = $1)",
                        &[&repo.root],
                    )?
                    .try_get::<_, bool>(0)?
            {
                return Err(io::Error::other(
                    "a PostgreSQL snapshot already exists at this root and its writing host is unknown. Use repo add --force to register it",
                ).into());
            }
            let inserted = tx.execute(
                "INSERT INTO cidx_rust.repository_registry (name, root, host, added_at, identity)
                 VALUES ($1, $2, $3, $4, $5) ON CONFLICT DO NOTHING",
                &[
                    &repo.name,
                    &repo.root,
                    &repo.host,
                    &repo.added_at,
                    &repo.identity,
                ],
            )? != 0;
            if !inserted && let Some(error) = postgres_conflict(&mut tx, repo)? {
                return Err(error.into());
            }
            tx.commit()?;
            inserted
        }
    };
    if !inserted {
        return Err(
            io::Error::other("repository name or canonical root is already registered").into(),
        );
    }
    Ok(())
}

#[derive(Clone, Copy)]
pub(crate) enum Removal {
    Unregister,
    Purge,
}

fn unregistered() -> io::Error {
    io::Error::other("repository is not registered")
}

pub(crate) fn host_prefix(host: &str) -> &str {
    host.get(..12).unwrap_or(host)
}

fn allow_removal(
    owner: &str,
    local: &str,
    name: &str,
    action: Removal,
    other_host: bool,
) -> io::Result<()> {
    if owner == local && other_host {
        let command = match action {
            Removal::Unregister => format!("repo remove {name}"),
            Removal::Purge => format!("repo purge {name} --force"),
        };
        return Err(io::Error::other(format!(
            "repository is owned by this machine. Use {command} without --other-host"
        )));
    }
    if owner != local && !other_host {
        return Err(io::Error::other(format!(
            "repository is owned by host {}. Use --other-host to remove it",
            host_prefix(owner)
        )));
    }
    Ok(())
}

pub(crate) fn remove(
    target: Target<'_>,
    name: &str,
    host: &str,
    action: Removal,
    other_host: bool,
) -> Result<(String, String), Box<dyn Error>> {
    validate_name(name)?;
    match target {
        Target::Sqlite(path) => {
            let path = resolve_sqlite_search_path(path)?;
            if !path.try_exists()? {
                return Err(unregistered().into());
            }
            let mut connection = open_sqlite(&path)?;
            let tx = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
            match sqlite_state(&tx)? {
                SqliteState::Empty => return Err(unregistered().into()),
                SqliteState::Owned(version) => require_current_version("SQLite", version)?,
            }
            use rusqlite::OptionalExtension;
            let (root, owner): (String, String) = tx
                .query_row(
                    "SELECT root, host FROM repository_registry WHERE lower(name) = lower(?1)",
                    [name],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
                .optional()?
                .ok_or_else(unregistered)?;
            allow_removal(&owner, host, name, action, other_host)?;
            tx.execute("DELETE FROM repository_registry WHERE root = ?1", [&root])?;
            if matches!(action, Removal::Purge) {
                tx.execute("DELETE FROM embedding_terms WHERE root = ?1", [&root])?;
                tx.execute("DELETE FROM repositories WHERE root = ?1", [&root])?;
            }
            tx.commit()?;
            checkpoint(&connection)?;
            Ok((root, owner))
        }
        Target::Postgres(connection) => {
            let mut client = connect_postgres(connection)?;
            let mut tx = client.transaction()?;
            tx.batch_execute("SET LOCAL search_path = pg_catalog")?;
            let version = pg_version(&mut tx)?.ok_or_else(unregistered)?;
            require_current_version("PostgreSQL", version)?;
            tx.batch_execute("LOCK TABLE cidx_rust.repository_registry IN ROW EXCLUSIVE MODE")?;
            let row = tx
                .query_opt(
                    "SELECT root, host FROM cidx_rust.repository_registry
                 WHERE lower(name COLLATE \"C\") = lower($1 COLLATE \"C\") FOR UPDATE",
                    &[&name],
                )?
                .ok_or_else(unregistered)?;
            let root: String = row.try_get(0)?;
            let owner: String = row.try_get(1)?;
            allow_removal(&owner, host, name, action, other_host)?;
            tx.execute(
                "DELETE FROM cidx_rust.repository_registry WHERE root = $1",
                &[&root],
            )?;
            if matches!(action, Removal::Purge) {
                tx.execute(
                    "DELETE FROM cidx_rust.repositories WHERE root = $1",
                    &[&root],
                )?;
            }
            tx.commit()?;
            Ok((root, owner))
        }
    }
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use crate::storage::{
        self, ModelPolicy, PruneScope, RootPresence, full_write, read_state, shared_checks,
    };

    #[test]
    fn validates_repository_display_names() {
        for valid in ["a", "12", "Backend_2.1", "my-project"] {
            assert!(validate_name(valid).is_ok(), "{valid}");
        }
        for invalid in [
            "",
            ".",
            ".hidden",
            "-",
            "é",
            "project",
            "all",
            "ALL",
            "pRoJeCt",
            "a/b",
            "a,b",
            "a b",
            &"a".repeat(65),
        ] {
            assert!(validate_name(invalid).is_err(), "{invalid}");
        }
    }

    #[test]
    fn sqlite_registry_shares_a_database_with_independent_snapshots() {
        let scratch = tempfile::tempdir().unwrap();
        check_registry(Target::Sqlite(&scratch.path().join("shared.db")));
    }

    pub(crate) fn check_registry(target: Target<'_>) {
        shared_checks::check_generation_after_purge(target);
        let root = "/registry-local";
        let foreign = "/registry-foreign";
        let unregistered = "/registry-unregistered";
        let identity = storage::IndexIdentity {
            backend: "fixture".into(),
            fingerprint: "registry".into(),
            dimensions: 2,
            source: "fixture".into(),
            pairing: None,
        };
        let mut consumer = full_write(vec![
            shared_checks::chunk("client.rs", 0, "fn client() { helper(); }"),
            shared_checks::commit("fixture-commit"),
        ]);
        use crate::graph::EdgeKind::{Call, Import};
        consumer.references = vec![(
            "client.rs".into(),
            [
                (Call, "helper", None),
                (Call, "absent", None),
                (Import, "pkg::helper", None),
                (Import, "pkg::another", Some("helper")),
                (Import, "pkg::nothelper", None),
            ]
            .into_iter()
            .map(|(kind, target, qualifier)| crate::graph::Reference {
                kind,
                from_symbol: Some("client".into()),
                line: 1,
                target: target.into(),
                qualifier: qualifier.map(str::to_owned),
                imported: None,
                exported: None,
            })
            .collect(),
        )];
        shared_checks::write(
            target,
            root,
            &identity,
            ModelPolicy::RequireMatch,
            &consumer,
        )
        .unwrap();
        for path in [foreign, unregistered] {
            let mut declaration = shared_checks::chunk("lib.rs", 0, "fn helper() {}");
            declaration.symbol = Some("helper".into());
            shared_checks::write(
                target,
                path,
                &identity,
                ModelPolicy::RequireMatch,
                &full_write(vec![declaration]),
            )
            .unwrap();
        }
        let host = String::from("test-local-host");
        let local = Repository {
            name: "registry-local".into(),
            root: root.into(),
            host: host.clone(),
            identity: None,
            added_at: 1000,
        };
        let remote = Repository {
            name: "registry-remote".into(),
            root: foreign.into(),
            host: "foreign".into(),
            identity: Some("test:shared-repository".into()),
            added_at: 2000,
        };
        match target {
            Target::Sqlite(_) => register(target, &local, false).unwrap(),
            Target::Postgres(_) => {
                let error = register(target, &local, false).unwrap_err();
                assert!(error.to_string().contains("writing host is unknown"));
                assert!(named(target, &local.name).is_err());
                register(target, &local, true).unwrap();
                register(
                    target,
                    &Repository {
                        name: "registry-no-snapshot".into(),
                        root: "/registry-no-snapshot".into(),
                        ..local.clone()
                    },
                    false,
                )
                .unwrap();
            }
        }
        register(target, &remote, true).unwrap();
        let logical = Repository {
            identity: remote.identity.clone(),
            ..local.clone()
        };
        register(target, &logical, false).unwrap();
        let registered = named(target, &logical.name).unwrap();
        assert_eq!(registered.repository.identity, logical.identity);
        assert_eq!(registered.repository.added_at, local.added_at);
        assert!(registered.indexed);
        let clone = Repository {
            name: "registry-clone".into(),
            root: unregistered.into(),
            ..logical
        };
        assert!(
            register(target, &clone, true)
                .unwrap_err()
                .to_string()
                .contains("logical repository is already registered")
        );
        for (checkout, indexed) in [(unregistered, true), ("/registry-new-clone", false)] {
            let entries = read_repositories(
                target,
                false,
                Some(CheckoutSelection {
                    root: checkout,
                    identity: clone.identity.as_deref().unwrap(),
                    host: host.clone(),
                }),
            )
            .unwrap();
            let selected: Vec<_> = entries
                .iter()
                .filter(|entry| entry.snapshot_root == checkout)
                .collect();
            assert_eq!(selected.len(), 1);
            assert_eq!(selected[0].repository.root, root);
            assert_eq!(selected[0].indexed, indexed);
            assert!(entries.iter().any(|entry| entry.snapshot_root == foreign));
        }
        for include_status in [false, true] {
            let entry =
                named(target, &remote.name)
                    .unwrap()
                    .report(target, Some(&host), include_status);
            assert_eq!(
                entry.get("root").is_some(),
                matches!(target, Target::Sqlite(_))
            );
            assert_eq!(entry.get("indexed").is_some(), include_status);
            let own =
                named(target, &local.name)
                    .unwrap()
                    .report(target, Some(&host), include_status);
            assert_eq!(own["root"], local.root);
        }
        let inventory = storage::cross_repo::inventory(target, None, None, None).unwrap();
        let candidates: std::collections::BTreeSet<_> = inventory
            .references
            .iter()
            .map(|reference| reference.target.as_str())
            .collect();
        assert_eq!(candidates, ["helper", "pkg::another", "pkg::helper"].into());
        let edges = crate::cross_repo::report(target, None, 1, None).unwrap();
        assert_eq!(edges["total"], 3);
        assert_eq!(edges["edges"][0]["target_repo"], "registry-remote");
        assert_eq!(edges["edges"][0]["provenance"], "cross_repo");
        let scoped = |root, in_project| {
            crate::cross_repo::report(
                target,
                None,
                1,
                Some(storage::cross_repo::SourceRoot {
                    root,
                    host: &host,
                    in_project,
                }),
            )
        };
        assert_eq!(scoped(root, true).unwrap()["total"], 3);
        assert_eq!(scoped(unregistered, true).unwrap()["total"], 0);
        let missing = scoped(unregistered, false).unwrap_err().to_string();
        assert_eq!(scoped(foreign, false).unwrap_err().to_string(), missing);
        assert_eq!(scoped(foreign, true).unwrap_err().to_string(), missing);
        let xref = |symbol| {
            serde_json::from_str::<serde_json::Value>(
                &crate::cross_repo::xref(target, None, symbol, 10, true).unwrap(),
            )
            .unwrap()
        };
        let matched = xref("helper");
        assert_eq!(matched["total"], 2);
        assert_eq!(matched["matches"][0]["repo"], "registry-remote");
        assert_eq!(matched["matches"][1]["provenance"], "cross_repo");
        assert_eq!(xref("absent")["total"], 0);

        assert!(
            register(
                target,
                &Repository {
                    root: unregistered.into(),
                    ..local.clone()
                },
                true,
            )
            .unwrap_err()
            .to_string()
            .contains("repository name")
        );
        assert!(
            register(
                target,
                &Repository {
                    name: "alias".into(),
                    ..local.clone()
                },
                true,
            )
            .unwrap_err()
            .to_string()
            .contains("canonical root")
        );
        assert!(
            register(
                target,
                &Repository {
                    name: local.name.to_ascii_uppercase(),
                    root: "/registry-case-conflict".into(),
                    ..local.clone()
                },
                false
            )
            .is_err()
        );
        assert!(
            named(target, &local.name.to_ascii_uppercase())
                .unwrap()
                .indexed
        );
        assert!(named(target, &local.name).unwrap().indexed);
        for action in [Removal::Unregister, Removal::Purge] {
            let error = remove(target, &remote.name, &host, action, false).unwrap_err();
            assert!(error.to_string().contains("host foreign. Use --other-host"));
        }
        assert!(
            shared_checks::write(
                target,
                foreign,
                &identity,
                ModelPolicy::RequireMatch,
                &full_write(vec![shared_checks::commit("overwrite")])
            )
            .is_err()
        );

        let preview = storage::prune(
            target,
            PruneScope {
                root: None,
                host: &|| Ok(host.clone()),
                include_unregistered: false,
                include_other_hosts: false,
            },
            true,
            |_| RootPresence::Missing,
        )
        .unwrap();
        assert_eq!(preview.roots, [root]);
        assert_eq!(preview.skipped_other_hosts, 1);
        remove(target, &local.name, &host, Removal::Unregister, false).unwrap();
        assert!(named(target, &local.name).is_err());
        let snapshot = |root| read_state(target, root).unwrap().unwrap().snapshot;
        assert!(snapshot(root).is_some());
        assert!(remove(target, &local.name, &host, Removal::Purge, false).is_err());
        assert!(snapshot(root).is_some());

        register(target, &local, true).unwrap();
        let out = tempfile::tempdir().unwrap();
        let out_path = out.path().join("checkpoint.db");
        let exclude = ignore::gitignore::Gitignore::empty();
        let exported = storage::export::snapshot(
            target,
            root,
            &out_path,
            &storage::export::Options {
                include_embeddings: true,
                redact_commits: false,
                exclude: &exclude,
            },
        )
        .unwrap();
        assert!(exported.embeddings_included);
        let portable = read_state(Target::Sqlite(&out_path), root)
            .unwrap()
            .unwrap()
            .snapshot
            .unwrap();
        assert_eq!(portable.commits, ["fixture-commit"]);
        assert!(
            read_state(Target::Sqlite(&out_path), foreign)
                .unwrap()
                .unwrap()
                .snapshot
                .is_none()
        );
        let db = rusqlite::Connection::open(&out_path).unwrap();
        let bytes: Vec<u8> = db
            .query_row(
                "SELECT embedding FROM embeddings WHERE kind = 'commit'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(bytes, [0_f32, 1.0].map(f32::to_le_bytes).concat());

        remove(target, &local.name, &host, Removal::Purge, false).unwrap();
        assert!(snapshot(root).is_none());
        assert!(snapshot(foreign).is_some());
        assert!(snapshot(unregistered).is_some());
        assert_eq!(
            remove(target, &remote.name, &host, Removal::Unregister, true).unwrap(),
            (remote.root.clone(), remote.host.clone())
        );
        assert!(named(target, &remote.name).is_err());
        assert!(snapshot(foreign).is_some());
        register(target, &remote, true).unwrap();
        assert_eq!(
            remove(target, &remote.name, &host, Removal::Purge, true).unwrap(),
            (remote.root.clone(), remote.host.clone())
        );
        assert!(named(target, &remote.name).is_err());
        assert!(snapshot(foreign).is_none());
        register(target, &remote, true).unwrap();
        shared_checks::write(
            target,
            foreign,
            &identity,
            ModelPolicy::RequireMatch,
            &full_write(vec![shared_checks::commit("overwrite")]),
        )
        .unwrap_err();
        remove(target, &remote.name, &host, Removal::Unregister, true).unwrap();
        shared_checks::write(
            target,
            foreign,
            &identity,
            ModelPolicy::RequireMatch,
            &full_write(vec![shared_checks::commit("replacement")]),
        )
        .unwrap();
        register(target, &remote, true).unwrap();
        shared_checks::write(
            target,
            root,
            &identity,
            ModelPolicy::RequireMatch,
            &full_write(vec![shared_checks::commit("local snapshot")]),
        )
        .unwrap();
        register(target, &local, true).unwrap();
        for dry_run in [true, false] {
            let report = storage::prune(
                target,
                PruneScope {
                    root: None,
                    host: &|| Ok(host.clone()),
                    include_unregistered: false,
                    include_other_hosts: true,
                },
                dry_run,
                |_| RootPresence::Missing,
            )
            .unwrap();
            assert_eq!(report.roots, [foreign, root]);
            assert_eq!(named(target, &remote.name).is_ok(), dry_run);
            assert_eq!(snapshot(foreign).is_some(), dry_run);
            assert!(named(target, &local.name).is_ok());
            assert_eq!(snapshot(root).is_some(), dry_run);
        }
        if let Target::Sqlite(path) = target {
            let db = rusqlite::Connection::open(path).unwrap();
            let count: i64 = db
                .query_row(
                    "SELECT count(*) FROM embedding_terms WHERE root = ?1",
                    [root],
                    |row| row.get(0),
                )
                .unwrap();
            assert_eq!(count, 0);
        }
    }
}
