//! The repository's own `package.json` files, as data for resolving imports by package name.

use std::collections::{BTreeSet, HashMap};

use serde_json::Value;

/// Directories that hold build output rather than source, relative to a package.
const OUTPUT_DIRS: &[&str] = &[
    "dist", "build", "lib", "out", "esm", "cjs", "es", "umd", "types",
];
const OUTPUT_EXTENSIONS: &[&str] = &[
    ".d.ts", ".d.mts", ".d.cts", ".js", ".jsx", ".mjs", ".cjs", ".ts", ".tsx",
];

/// The packages a repository declares, which [`crate::units::relations`] uses to follow imports
/// by package name.
#[derive(Clone, Debug, Default)]
pub struct Packages {
    dirs: BTreeSet<String>,
    /// Packages by name. `None` marks a name that several manifests claim.
    by_name: HashMap<String, Option<Package>>,
}

#[derive(Clone, Debug)]
struct Package {
    dir: String,
    entry: Entry,
}

#[derive(Clone, Debug)]
enum Entry {
    /// Subpath patterns such as `.` and `./*`, each with its targets, best first.
    Exports(Vec<(String, Vec<String>)>),
    /// The targets of `source`, `module`, `main` and `types`, for a package without `exports`.
    Fields(Vec<String>),
}

/// Where a bare specifier leads inside a repository package.
pub(super) struct PackageTarget<'a> {
    pub(super) dir: &'a str,
    /// Paths relative to `dir`, best first.
    pub(super) paths: Vec<String>,
}

impl Packages {
    /// Reads `(path, text)` manifests, given with repository-relative paths. It leaves out one
    /// that is not a JSON object, so a malformed manifest only loses its own package.
    pub(crate) fn new<'a>(manifests: impl IntoIterator<Item = (&'a str, &'a str)>) -> Self {
        let mut packages = Self::default();
        for (path, text) in manifests {
            let Ok(Value::Object(manifest)) = serde_json::from_str(text) else {
                continue;
            };
            let dir = super::parent(path).to_owned();
            packages.dirs.insert(dir.clone());
            let Some(name) = manifest.get("name").and_then(Value::as_str) else {
                continue;
            };
            let entry = match manifest.get("exports") {
                Some(exports) if !exports.is_null() => Entry::Exports(subpaths(exports)),
                _ => Entry::Fields(
                    ["source", "module", "main", "types"]
                        .iter()
                        .filter_map(|field| manifest.get(*field)?.as_str())
                        .map(str::to_owned)
                        .collect(),
                ),
            };
            packages
                .by_name
                .entry(name.to_owned())
                .and_modify(|claimed| *claimed = None)
                .or_insert(Some(Package { dir, entry }));
        }
        packages
    }

    /// The directory of the nearest package that holds the file at `path`.
    pub(super) fn nearest_dir<'a>(&self, path: &'a str) -> Option<&'a str> {
        super::ancestors(path).find(|dir| self.dirs.contains(*dir))
    }

    pub(super) fn target(&self, specifier: &str) -> Option<PackageTarget<'_>> {
        let name_segments = if specifier.starts_with('@') { 2 } else { 1 };
        let name_end = specifier
            .match_indices('/')
            .nth(name_segments - 1)
            .map_or(specifier.len(), |(index, _)| index);
        let (name, subpath) = specifier.split_at(name_end);
        let package = self.by_name.get(name)?.as_ref()?;
        let paths = match &package.entry {
            Entry::Exports(patterns) => exported(patterns, &format!(".{subpath}"))?,
            Entry::Fields(_) if !subpath.is_empty() => vec![format!(".{subpath}")],
            Entry::Fields(fields) if fields.is_empty() => {
                vec!["./index".to_owned(), "./src/index".to_owned()]
            }
            Entry::Fields(fields) => fields.clone(),
        };
        Some(PackageTarget {
            dir: &package.dir,
            paths,
        })
    }
}

/// An `exports` value as subpath patterns. A value without subpath keys describes `.`.
fn subpaths(exports: &Value) -> Vec<(String, Vec<String>)> {
    match exports {
        Value::Object(entries) if entries.keys().any(|key| key.starts_with('.')) => entries
            .iter()
            .map(|(subpath, value)| (subpath.clone(), condition_targets(value)))
            .collect(),
        value => vec![(".".to_owned(), condition_targets(value))],
    }
}

/// Orders the conditions most likely to name source first. A manifest's own order does not
/// survive parsing.
fn condition_rank(condition: &str) -> usize {
    if condition.contains("source") {
        return 0;
    }
    ["import", "module", "default", "require", "types"]
        .iter()
        .position(|known| *known == condition)
        .map_or(6, |position| position + 1)
}

fn condition_targets(value: &Value) -> Vec<String> {
    match value {
        Value::String(target) => vec![target.clone()],
        Value::Array(fallbacks) => fallbacks.iter().flat_map(condition_targets).collect(),
        Value::Object(conditions) => {
            let mut conditions: Vec<_> = conditions.iter().collect();
            conditions.sort_by_key(|(condition, _)| condition_rank(condition));
            conditions
                .into_iter()
                .flat_map(|(_, value)| condition_targets(value))
                .collect()
        }
        _ => Vec::new(),
    }
}

/// The targets of an exact subpath, or of the pattern with the longest prefix, as Node picks one.
fn exported(patterns: &[(String, Vec<String>)], subpath: &str) -> Option<Vec<String>> {
    if let Some((_, targets)) = patterns.iter().find(|(pattern, _)| pattern == subpath) {
        return Some(targets.clone());
    }
    patterns
        .iter()
        .filter_map(|(pattern, targets)| {
            let (prefix, suffix) = pattern.split_once('*')?;
            let matched = subpath.strip_prefix(prefix)?.strip_suffix(suffix)?;
            (!matched.is_empty()).then_some((prefix.len(), matched, targets))
        })
        .max_by_key(|(prefix, _, _)| *prefix)
        .map(|(_, matched, targets)| {
            targets
                .iter()
                .map(|target| target.replace('*', matched))
                .collect()
        })
}

fn segments(target: &str) -> Vec<&str> {
    target
        .split('/')
        .filter(|segment| !matches!(*segment, "" | "."))
        .collect()
}

pub(super) fn is_build_output(target: &str) -> bool {
    segments(target)
        .first()
        .is_some_and(|first| OUTPUT_DIRS.contains(first))
}

/// Extensionless paths a build output could come from: `src/a` and `a` for `dist/esm/a.js`.
pub(super) fn source_stems(target: &str) -> Vec<String> {
    let stem = OUTPUT_EXTENSIONS
        .iter()
        .find_map(|extension| target.strip_suffix(extension))
        .unwrap_or(target);
    let segments = segments(stem);
    let outputs = segments
        .iter()
        .take_while(|segment| OUTPUT_DIRS.contains(segment))
        .count();
    (1..=outputs)
        .map(|skipped| segments[skipped..].join("/"))
        .filter(|rest| !rest.is_empty())
        .flat_map(|rest| [format!("src/{rest}"), rest])
        .collect()
}
