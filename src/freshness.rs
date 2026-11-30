//! Compares stored file state with the working tree.

#[cfg(any(feature = "inference", test))]
use std::path::{Component, Path};
use std::{
    collections::{BTreeMap, BTreeSet},
    error::Error,
};

use serde::Serialize;

use crate::{source::sha256_hex, storage::StoredFile, walker};

/// The eligible files of one walk, by repository-relative path, with their content digests.
pub(crate) struct LiveTree {
    pub(crate) files: BTreeMap<String, String>,
    pub(crate) report: walker::ScanReport,
}

impl LiveTree {
    pub(crate) fn walk(root: &walker::ScanRoot) -> Result<Self, Box<dyn Error>> {
        let mut files = BTreeMap::new();
        let report = root.visit(|path, source| {
            files.insert(path.to_owned(), sha256_hex(source.as_bytes()));
            Ok(())
        })?;
        root.ensure_current()?;
        Ok(Self { files, report })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Change {
    Changed,
    Added,
    Removed,
}

/// Files whose working-tree state differs from the snapshot, in path order.
#[derive(Default)]
pub(crate) struct Drift {
    pub(crate) changes: Vec<(String, Change)>,
}

impl Drift {
    pub(crate) fn count(&self, kind: Change) -> usize {
        self.changes
            .iter()
            .filter(|(_, change)| *change == kind)
            .count()
    }
}

pub(crate) fn drift(
    stored: &BTreeMap<String, StoredFile>,
    live: &BTreeMap<String, String>,
) -> Drift {
    let paths: BTreeSet<&String> = stored.keys().chain(live.keys()).collect();
    let changes = paths
        .into_iter()
        .filter_map(|path| {
            let change = match (stored.get(path), live.get(path)) {
                (Some(file), Some(sha256)) if file.sha256 == *sha256 => return None,
                (Some(_), Some(_)) => Change::Changed,
                (None, Some(_)) => Change::Added,
                (Some(_), None) => Change::Removed,
                (None, None) => return None,
            };
            Some((path.clone(), change))
        })
        .collect();
    Drift { changes }
}

#[cfg(any(feature = "inference", test))]
/// The files an update may change: every file, or the named paths.
pub(crate) enum Candidates {
    All,
    Paths(BTreeSet<String>),
}

#[cfg(any(feature = "inference", test))]
impl Candidates {
    pub(crate) fn contains(&self, path: &str) -> bool {
        match self {
            Self::All => true,
            Self::Paths(paths) => paths.contains(path),
        }
    }
}

#[cfg(any(feature = "inference", test))]
/// What an update does with the files it considers.
#[derive(Default, Serialize)]
pub(crate) struct UpdatePlan {
    /// Eligible candidates whose content differs from the snapshot.
    pub(crate) embed: Vec<String>,
    /// Stored candidates that are no longer eligible.
    pub(crate) remove: Vec<String>,
    pub(crate) unchanged: usize,
    /// Named paths that are neither eligible nor stored, such as a typo or an excluded file.
    pub(crate) unknown: Vec<String>,
}

#[cfg(any(feature = "inference", test))]
pub(crate) fn plan_update(
    stored: &BTreeMap<String, StoredFile>,
    live: &BTreeMap<String, String>,
    candidates: &Candidates,
) -> UpdatePlan {
    let mut plan = UpdatePlan::default();
    for (path, sha256) in live.iter().filter(|(path, _)| candidates.contains(path)) {
        match stored.get(path) {
            Some(file) if file.sha256 == *sha256 => plan.unchanged += 1,
            _ => plan.embed.push(path.clone()),
        }
    }
    plan.remove = stored
        .keys()
        .filter(|path| candidates.contains(path) && !live.contains_key(*path))
        .cloned()
        .collect();
    if let Candidates::Paths(paths) = candidates {
        plan.unknown = paths
            .iter()
            .filter(|path| !live.contains_key(*path) && !stored.contains_key(*path))
            .cloned()
            .collect();
    }
    plan
}

#[cfg(any(feature = "inference", test))]
/// How much of the walked tree a write leaves the snapshot matching.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum Reach {
    /// The snapshot holds every eligible file with the content the write walked.
    Complete,
    /// The snapshot holds every eligible file, but this many keep content the write did not
    /// process.
    Held(usize),
    /// This many files differ, and some eligible files are missing from the snapshot or stored
    /// files are gone from the tree, so the write cannot tell its own gaps from earlier ones.
    Gapped(usize),
}

#[cfg(feature = "inference")]
impl Reach {
    pub(crate) fn unprocessed(self) -> usize {
        match self {
            Self::Complete => 0,
            Self::Held(count) | Self::Gapped(count) => count,
        }
    }
}

#[cfg(any(feature = "inference", test))]
/// The coverage a write records.
#[derive(Debug, PartialEq)]
pub(crate) struct Accounting {
    pub(crate) reach: Reach,
    /// The eligible files the snapshot answers for. A write that reaches every eligible file
    /// records the walk's count. A gapped write carries the previous difference between this
    /// count and the stored files, so an earlier deficit stays visible until a write closes it.
    pub(crate) eligible_files: usize,
}

#[cfg(any(feature = "inference", test))]
/// Accounts for a write from the snapshot `before` it, the coverage count recorded with that
/// snapshot, the file digests the write leaves stored `after` it, and the `live` files the walk
/// saw that are still present.
pub(crate) fn account(
    before: &BTreeMap<String, StoredFile>,
    recorded_eligible: usize,
    after: &BTreeMap<String, String>,
    live: &BTreeMap<String, String>,
) -> Accounting {
    let differing = after
        .iter()
        .filter(|(path, sha256)| live.get(*path) != Some(*sha256))
        .count()
        + live
            .keys()
            .filter(|path| !after.contains_key(*path))
            .count();
    let same_paths = after.keys().eq(live.keys());
    match (differing, same_paths) {
        (0, _) => Accounting {
            reach: Reach::Complete,
            eligible_files: live.len(),
        },
        (unprocessed, true) => Accounting {
            reach: Reach::Held(unprocessed),
            eligible_files: live.len(),
        },
        (unprocessed, false) => Accounting {
            reach: Reach::Gapped(unprocessed),
            eligible_files: (recorded_eligible + after.len()).saturating_sub(before.len()),
        },
    }
}

#[cfg(any(feature = "inference", test))]
/// Normalizes a repository-relative path to the walker's slash-separated form.
pub(crate) fn normalize_path(path: &str) -> Result<String, String> {
    let invalid = || {
        format!(
            "invalid path {path:?}: paths must be relative to the repository root and stay inside it"
        )
    };
    // Backslash separates paths only on Windows. Elsewhere it is an ordinary name character.
    if path.is_empty() || (cfg!(windows) && path.contains('\\')) {
        return Err(invalid());
    }
    let parts = Path::new(path)
        .components()
        .filter(|component| *component != Component::CurDir)
        .map(|component| match component {
            Component::Normal(part) => part.to_str().ok_or_else(invalid),
            _ => Err(invalid()),
        })
        .collect::<Result<Vec<_>, _>>()?;
    if parts.is_empty() {
        return Err(invalid());
    }
    Ok(parts.join("/"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn stored(entries: &[(&str, &str)]) -> BTreeMap<String, StoredFile> {
        entries
            .iter()
            .map(|(path, sha256)| {
                (
                    (*path).to_owned(),
                    StoredFile {
                        sha256: (*sha256).to_owned(),
                        indexed_at: 0,
                    },
                )
            })
            .collect()
    }

    fn live(entries: &[(&str, &str)]) -> BTreeMap<String, String> {
        entries
            .iter()
            .map(|(path, sha256)| ((*path).to_owned(), (*sha256).to_owned()))
            .collect()
    }

    #[test]
    fn reports_changed_added_and_removed_files_in_path_order() {
        let stored = stored(&[("a.rs", "1"), ("b.rs", "2"), ("c.rs", "3")]);
        let live = live(&[("a.rs", "1"), ("b.rs", "x"), ("d.rs", "4")]);
        let drift = drift(&stored, &live);
        let changes: Vec<_> = drift
            .changes
            .iter()
            .map(|(path, change)| (path.as_str(), serde_json::to_value(change).unwrap()))
            .collect();
        assert_eq!(
            changes,
            [
                ("b.rs", "changed".into()),
                ("c.rs", "removed".into()),
                ("d.rs", "added".into())
            ]
        );
        assert_eq!(drift.count(Change::Removed), 1);
    }

    #[test]
    fn plans_only_candidates_and_skips_unchanged_content() {
        let stored = stored(&[
            ("a.rs", "1"),
            ("b.rs", "2"),
            ("gone.rs", "3"),
            ("kept.rs", "4"),
        ]);
        let live = live(&[
            ("a.rs", "1"),
            ("b.rs", "x"),
            ("new.rs", "5"),
            ("kept.rs", "4"),
        ]);
        let all = plan_update(&stored, &live, &Candidates::All);
        assert_eq!(all.embed, ["b.rs", "new.rs"]);
        assert_eq!(all.remove, ["gone.rs"]);
        assert_eq!(all.unchanged, 2);
        assert!(all.unknown.is_empty());

        let named = Candidates::Paths(
            ["a.rs", "gone.rs", "new.rs", "missing.rs"]
                .map(str::to_owned)
                .into(),
        );
        let some = plan_update(&stored, &live, &named);
        assert_eq!(some.embed, ["new.rs"]);
        assert_eq!(some.remove, ["gone.rs"]);
        assert_eq!(some.unchanged, 1);
        assert_eq!(some.unknown, ["missing.rs"]);
    }

    #[test]
    fn accounts_for_reached_files_and_carries_an_unclosed_gap() {
        let before = stored(&[("a.rs", "1"), ("b.rs", "2")]);
        let complete = account(&before, 3, &live(&[("a.rs", "1")]), &live(&[("a.rs", "1")]));
        assert_eq!(
            complete,
            Accounting {
                reach: Reach::Complete,
                eligible_files: 1
            }
        );
        let held = account(
            &before,
            3,
            &live(&[("a.rs", "1"), ("b.rs", "2")]),
            &live(&[("a.rs", "1"), ("b.rs", "x")]),
        );
        assert_eq!(
            held,
            Accounting {
                reach: Reach::Held(1),
                eligible_files: 2
            }
        );
        // One file was missing before the write, and the write adds c.rs but leaves d.rs.
        let gapped = account(
            &before,
            3,
            &live(&[("a.rs", "1"), ("b.rs", "2"), ("c.rs", "3")]),
            &live(&[("a.rs", "1"), ("b.rs", "2"), ("c.rs", "3"), ("d.rs", "4")]),
        );
        assert_eq!(
            gapped,
            Accounting {
                reach: Reach::Gapped(1),
                eligible_files: 4
            }
        );
    }

    #[test]
    fn normalizes_relative_paths_and_rejects_escapes() {
        assert_eq!(normalize_path("./src//a.rs").unwrap(), "src/a.rs");
        assert_eq!(normalize_path("src/a.rs/").unwrap(), "src/a.rs");
        for invalid in ["", ".", "../a.rs", "src/../../a.rs", "/etc/passwd"] {
            assert!(normalize_path(invalid).is_err(), "{invalid}");
        }
        #[cfg(unix)]
        assert_eq!(normalize_path("src/a\\b.rs").unwrap(), "src/a\\b.rs");
    }
}
