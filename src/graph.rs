//! Import, call and inheritance edges between repository files.

mod packages;
pub(crate) mod query;
#[cfg(any(feature = "inference", test))]
mod rank;
mod resolve;

use serde::Serialize;

pub use packages::Packages;
#[cfg(any(feature = "inference", test))]
pub(crate) use rank::rank_files;
pub(crate) use resolve::{Declarations, resolve, trace};

/// Most references kept per file, so one generated file cannot dominate the edge table.
pub(crate) const MAX_REFERENCES_PER_FILE: usize = 4096;

#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum EdgeKind {
    Import,
    Call,
    /// A type that extends, implements, conforms to or mixes in another.
    Inherits,
}

impl EdgeKind {
    pub(crate) const ALL: [Self; 3] = [Self::Import, Self::Call, Self::Inherits];

    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Import => "import",
            Self::Call => "call",
            Self::Inherits => "inherits",
        }
    }

    pub(crate) fn parse(text: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|kind| kind.as_str() == text)
    }
}

/// A reference as written in one file, before resolution.
#[derive(Clone, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub(crate) struct Reference {
    pub(crate) kind: EdgeKind,
    /// The innermost enclosing declaration, or the declaring type for an inheritance.
    pub(crate) from_symbol: Option<String>,
    /// One-based line of the first occurrence.
    pub(crate) line: u32,
    /// An import's module path or specifier, or the called or inherited name.
    pub(crate) target: String,
    /// For calls and inheritance, the receiver or path before the name. For imports, the local
    /// name the import binds, or `*` for a glob.
    pub(crate) qualifier: Option<String>,
    /// For TS and JS imports, the name inside the imported module when it differs from the name
    /// bound or exported here, `default`, or `*` for the whole module.
    pub(crate) imported: Option<String>,
    /// For TS and JS, the name under which the file exports what it imports, or `*` for all of it.
    pub(crate) exported: Option<String>,
}

fn parent(path: &str) -> &str {
    path.rsplit_once('/').map_or("", |(dir, _)| dir)
}

/// The directories that hold the file at `path`, nearest first, ending with the root.
fn ancestors(path: &str) -> impl Iterator<Item = &str> {
    std::iter::successors(Some(parent(path)), |dir| {
        (!dir.is_empty()).then(|| parent(dir))
    })
}

/// How a reference reached its target file, strongest first.
#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Resolution {
    /// A relative path or include that names the file.
    Path,
    /// A module, package or namespace path mapped to repository files by layout conventions.
    Module,
    /// A name declared in the referencing file.
    Local,
    /// A name bound by a structurally resolved import, or a member that an imported receiver's
    /// file declares.
    Imported,
    /// Only a declaration with the same name links the two files, or an import matched only a
    /// path suffix.
    Name,
    /// No repository file matched, such as a standard library or third-party module.
    Unresolved,
}

impl Resolution {
    pub(crate) const ALL: [Self; 6] = [
        Self::Path,
        Self::Module,
        Self::Local,
        Self::Imported,
        Self::Name,
        Self::Unresolved,
    ];

    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Path => "path",
            Self::Module => "module",
            Self::Local => "local",
            Self::Imported => "imported",
            Self::Name => "name",
            Self::Unresolved => "unresolved",
        }
    }

    pub(crate) fn parse(text: &str) -> Option<Self> {
        Self::ALL
            .into_iter()
            .find(|resolution| resolution.as_str() == text)
    }

    /// Whether the syntax ties the reference to its target rather than a shared name.
    pub(crate) fn is_structural(self) -> bool {
        matches!(
            self,
            Self::Path | Self::Module | Self::Local | Self::Imported
        )
    }
}

/// One stored edge. A reference that reaches several files, such as a Go package import or an
/// ambiguous name, stores one edge per file.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Edge {
    pub(crate) from_path: String,
    pub(crate) reference: Reference,
    pub(crate) to_path: Option<String>,
    pub(crate) resolution: Resolution,
    /// How many files the reference reached before any cap. Zero when unresolved.
    pub(crate) candidates: u32,
}

/// Recovers the distinct references of stored edges, for re-resolving files an update keeps.
#[cfg(any(feature = "inference", test))]
pub(crate) fn references_of(edges: &[Edge]) -> Vec<(String, Vec<Reference>)> {
    let mut grouped: std::collections::BTreeMap<&str, std::collections::BTreeSet<&Reference>> =
        std::collections::BTreeMap::new();
    for edge in edges {
        grouped
            .entry(edge.from_path.as_str())
            .or_default()
            .insert(&edge.reference);
    }
    grouped
        .into_iter()
        .map(|(path, references)| (path.to_owned(), references.into_iter().cloned().collect()))
        .collect()
}
