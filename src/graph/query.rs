//! Graph questions shared by the CLI and MCP, each answered within a result budget.

use std::{
    collections::{BTreeMap, BTreeSet},
    fmt::Write,
};

use serde::Serialize;

use super::{Edge, EdgeKind, Resolution};
use crate::storage::StoredGraph;

pub(crate) const DEFAULT_LIMIT: usize = 50;
pub(crate) const MAX_LIMIT: usize = 500;
pub(crate) const DEFAULT_DEPTH: usize = 3;
/// Matches the legacy traceImportChain bound.
pub(crate) const MAX_DEPTH: usize = 10;
pub(crate) const DEFAULT_GRAPH_LIMIT: usize = 500;
pub(crate) const MAX_GRAPH_LIMIT: usize = 5_000;

/// A rejected graph, intent or drift request.
#[derive(Debug)]
pub(crate) struct QueryError(pub(crate) String);

impl std::fmt::Display for QueryError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for QueryError {}

fn bounded(name: &str, value: usize, maximum: usize) -> Result<usize, QueryError> {
    if (1..=maximum).contains(&value) {
        Ok(value)
    } else {
        Err(QueryError(format!("{name} must be from 1 to {maximum}")))
    }
}

/// Checks a result limit against the list maximum.
pub(crate) fn limit(value: usize) -> Result<usize, QueryError> {
    bounded("limit", value, MAX_LIMIT)
}

pub(crate) fn depth(value: usize) -> Result<usize, QueryError> {
    bounded("depth", value, MAX_DEPTH)
}

pub(crate) fn graph_limit(value: usize) -> Result<usize, QueryError> {
    bounded("limit", value, MAX_GRAPH_LIMIT)
}

/// One stored edge as the tools report it.
#[derive(Clone, Serialize)]
pub(crate) struct EdgeHit {
    pub(crate) from_path: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) from_symbol: Option<String>,
    pub(crate) line: u32,
    pub(crate) kind: EdgeKind,
    pub(crate) target: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) qualifier: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) imported: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) exported: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) to_path: Option<String>,
    pub(crate) resolution: Resolution,
    /// Files the reference could mean. Above 1 only for name-only and package matches.
    pub(crate) candidates: u32,
}

impl From<&Edge> for EdgeHit {
    fn from(edge: &Edge) -> Self {
        Self {
            from_path: edge.from_path.clone(),
            from_symbol: edge.reference.from_symbol.clone(),
            line: edge.reference.line,
            kind: edge.reference.kind,
            target: edge.reference.target.clone(),
            qualifier: edge.reference.qualifier.clone(),
            imported: edge.reference.imported.clone(),
            exported: edge.reference.exported.clone(),
            to_path: edge.to_path.clone(),
            resolution: edge.resolution,
            candidates: edge.candidates,
        }
    }
}

/// Edges matching one request, strongest first, within the limit.
#[derive(Serialize)]
pub(crate) struct EdgeReport {
    pub(crate) subject: String,
    pub(crate) edges: Vec<EdgeHit>,
    /// Matching edges before the limit.
    pub(crate) total: usize,
    pub(crate) truncated: bool,
}

/// Which edge kinds a request covers. Empty means every kind.
#[derive(Clone, Default)]
pub(crate) struct KindFilter(pub(crate) Vec<EdgeKind>);

impl KindFilter {
    pub(crate) fn parse(kinds: &[String]) -> Result<Self, QueryError> {
        kinds
            .iter()
            .flat_map(|kinds| kinds.split(','))
            .map(str::trim)
            .filter(|kind| !kind.is_empty())
            .map(|kind| {
                EdgeKind::parse(kind).ok_or_else(|| {
                    QueryError(format!(
                        "unknown edge kind {kind:?}. Use import, call or inherits"
                    ))
                })
            })
            .collect::<Result<_, _>>()
            .map(Self)
    }

    fn includes(&self, kind: EdgeKind) -> bool {
        self.0.is_empty() || self.0.contains(&kind)
    }
}

/// A symbol as asked for: `name`, or `Qualifier::name` and `Qualifier.name`.
struct SymbolQuery<'a> {
    name: &'a str,
    qualifier: Option<&'a str>,
}

impl<'a> SymbolQuery<'a> {
    fn parse(symbol: &'a str) -> Result<Self, QueryError> {
        let symbol = symbol.trim();
        if symbol.is_empty() {
            return Err(QueryError("symbol must not be empty".into()));
        }
        let split = symbol
            .rsplit_once("::")
            .or_else(|| symbol.rsplit_once('.'))
            .or_else(|| symbol.rsplit_once('\\'));
        Ok(match split {
            Some((qualifier, name)) if !qualifier.is_empty() && !name.is_empty() => Self {
                name,
                qualifier: qualifier.rsplit([':', '.', '\\']).next(),
            },
            _ => Self {
                name: symbol,
                qualifier: None,
            },
        })
    }

    /// Whether an edge names this symbol. A qualifier must match the edge's receiver or the
    /// stem of the file it resolved to.
    fn matches(&self, edge: &Edge) -> bool {
        if edge.reference.target != self.name {
            return false;
        }
        let Some(wanted) = self.qualifier else {
            return true;
        };
        let receiver = edge
            .reference
            .qualifier
            .as_deref()
            .and_then(|qualifier| qualifier.rsplit([':', '.', '\\']).next());
        let stem = edge.to_path.as_deref().and_then(|path| {
            let file = path.rsplit('/').next()?;
            Some(file.split('.').next().unwrap_or(file))
        });
        receiver == Some(wanted) || stem.is_some_and(|stem| stem.eq_ignore_ascii_case(wanted))
    }
}

pub(crate) fn require_file(graph: &StoredGraph, file: &str) -> Result<String, QueryError> {
    let path = crate::freshness::normalize_path(file).map_err(QueryError)?;
    if graph.files.contains_key(&path) {
        Ok(path)
    } else {
        Err(QueryError(format!("{path} is not an indexed file")))
    }
}

fn rank(graph: &StoredGraph, path: Option<&str>) -> f64 {
    path.and_then(|path| graph.files.get(path))
        .copied()
        .unwrap_or_default()
}

/// Structural edges first, then edges from or to higher-ranked files, then by position.
fn report(
    graph: &StoredGraph,
    subject: String,
    mut edges: Vec<&Edge>,
    ranked_side: impl Fn(&Edge) -> Option<&str>,
    limit: usize,
) -> EdgeReport {
    edges.sort_by(|left, right| {
        left.resolution
            .cmp(&right.resolution)
            .then_with(|| {
                rank(graph, ranked_side(right)).total_cmp(&rank(graph, ranked_side(left)))
            })
            .then_with(|| left.from_path.cmp(&right.from_path))
            .then_with(|| left.reference.line.cmp(&right.reference.line))
            .then_with(|| left.to_path.cmp(&right.to_path))
    });
    let total = edges.len();
    EdgeReport {
        subject,
        edges: edges.into_iter().take(limit).map(EdgeHit::from).collect(),
        total,
        truncated: total > limit,
    }
}

/// Edges from other files into `file`.
pub(crate) fn dependents(
    graph: &StoredGraph,
    file: &str,
    kinds: &KindFilter,
    limit: usize,
) -> Result<EdgeReport, QueryError> {
    let file = require_file(graph, file)?;
    let edges = graph
        .edges
        .iter()
        .filter(|edge| {
            edge.to_path.as_deref() == Some(file.as_str())
                && edge.from_path != file
                && kinds.includes(edge.reference.kind)
        })
        .collect();
    Ok(report(
        graph,
        file,
        edges,
        |edge| Some(&edge.from_path),
        limit,
    ))
}

/// Edges out of `file` to other files, and its references that reached none.
pub(crate) fn dependencies(
    graph: &StoredGraph,
    file: &str,
    kinds: &KindFilter,
    limit: usize,
) -> Result<EdgeReport, QueryError> {
    let file = require_file(graph, file)?;
    let edges = graph
        .edges
        .iter()
        .filter(|edge| {
            edge.from_path == file
                && edge.resolution != Resolution::Local
                && kinds.includes(edge.reference.kind)
        })
        .collect();
    Ok(report(
        graph,
        file,
        edges,
        |edge| edge.to_path.as_deref(),
        limit,
    ))
}

fn named(
    graph: &StoredGraph,
    symbol: &str,
    kind: EdgeKind,
    in_file: Option<&str>,
    limit: usize,
) -> Result<EdgeReport, QueryError> {
    let query = SymbolQuery::parse(symbol)?;
    let in_file = in_file.map(|file| require_file(graph, file)).transpose()?;
    let edges = graph
        .edges
        .iter()
        .filter(|edge| {
            edge.reference.kind == kind
                && query.matches(edge)
                && in_file
                    .as_deref()
                    .is_none_or(|file| edge.to_path.as_deref() == Some(file))
        })
        .collect();
    Ok(report(
        graph,
        symbol.trim().to_owned(),
        edges,
        |edge| Some(&edge.from_path),
        limit,
    ))
}

/// Call sites of `symbol`, optionally only those resolved to `in_file`.
pub(crate) fn callers(
    graph: &StoredGraph,
    symbol: &str,
    in_file: Option<&str>,
    limit: usize,
) -> Result<EdgeReport, QueryError> {
    named(graph, symbol, EdgeKind::Call, in_file, limit)
}

/// Types that extend, implement or mix in `name`.
pub(crate) fn implementors(
    graph: &StoredGraph,
    name: &str,
    in_file: Option<&str>,
    limit: usize,
) -> Result<EdgeReport, QueryError> {
    named(graph, name, EdgeKind::Inherits, in_file, limit)
}

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Provenance {
    /// Every edge on the path was resolved structurally.
    Structural,
    /// At least one edge on the path matched by name only.
    NameOnly,
}

impl Provenance {
    fn of(resolution: Resolution) -> Self {
        if resolution.is_structural() {
            Self::Structural
        } else {
            Self::NameOnly
        }
    }
}

#[derive(Serialize)]
pub(crate) struct Affected {
    pub(crate) path: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) symbol: Option<String>,
    pub(crate) depth: usize,
    /// The kind and resolution of the edge that reached this entry.
    pub(crate) via: EdgeKind,
    pub(crate) resolution: Resolution,
    pub(crate) provenance: Provenance,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum SubjectKind {
    File,
    Symbol,
}

#[derive(Serialize)]
pub(crate) struct ImpactReport {
    pub(crate) subject: String,
    pub(crate) subject_kind: SubjectKind,
    pub(crate) depth: usize,
    pub(crate) affected: Vec<Affected>,
    pub(crate) total: usize,
    pub(crate) truncated: bool,
}

/// A node of the reverse traversal: a file, or a declaration within it.
type Node = (String, Option<String>);

/// How a traversal reached a node: the path's provenance and the edge that ended it.
#[derive(Clone, Copy)]
struct Reach {
    provenance: Provenance,
    via: EdgeKind,
    resolution: Resolution,
}

impl Reach {
    fn strength(self) -> (Provenance, Resolution) {
        (self.provenance, self.resolution)
    }
}

/// Keeps the strongest way to reach `node` within one depth.
fn offer(level: &mut BTreeMap<Node, Reach>, node: Node, reach: Reach) {
    match level.get_mut(&node) {
        Some(current) if reach.strength() < current.strength() => *current = reach,
        Some(_) => {}
        None => {
            level.insert(node, reach);
        }
    }
}

/// Files and declarations that reach `subject` through at most `depth` edges, nearest first.
/// A file subject follows every edge into the file. A symbol subject starts at each declaration
/// that a call or inheritance naming it resolved to, as structural only when that edge was, and
/// also reports the references to it that reached no file. It follows calls and inheritance into
/// each declaration, then into each caller's declaration, and into the file for references made
/// outside any declaration. Each depth keeps the strongest path to every entry before the next
/// depth expands it, and a name-only edge marks everything after it as name-only.
pub(crate) fn impact(
    graph: &StoredGraph,
    subject: &str,
    depth: usize,
    limit: usize,
) -> Result<ImpactReport, QueryError> {
    let as_file = crate::freshness::normalize_path(subject)
        .ok()
        .filter(|path| graph.files.contains_key(path));
    let mut seeds: BTreeMap<Node, Provenance> = BTreeMap::new();
    let mut first = BTreeMap::new();
    let (subject, subject_kind) = match as_file {
        Some(path) => {
            seeds.insert((path.clone(), None), Provenance::Structural);
            (path, SubjectKind::File)
        }
        None => {
            let query = SymbolQuery::parse(subject)?;
            for edge in graph
                .edges
                .iter()
                .filter(|edge| edge.reference.kind != EdgeKind::Import && query.matches(edge))
            {
                let provenance = Provenance::of(edge.resolution);
                match &edge.to_path {
                    Some(path) => {
                        let seed = seeds
                            .entry((path.clone(), Some(query.name.to_owned())))
                            .or_insert(provenance);
                        *seed = (*seed).min(provenance);
                    }
                    None => offer(
                        &mut first,
                        (edge.from_path.clone(), edge.reference.from_symbol.clone()),
                        Reach {
                            provenance,
                            via: edge.reference.kind,
                            resolution: edge.resolution,
                        },
                    ),
                }
            }
            first.retain(|node, _| !seeds.contains_key(node));
            (subject.trim().to_owned(), SubjectKind::Symbol)
        }
    };
    let mut incoming: BTreeMap<&str, Vec<&Edge>> = BTreeMap::new();
    for edge in &graph.edges {
        if let Some(to) = edge.to_path.as_deref() {
            incoming.entry(to).or_default().push(edge);
        }
    }
    let mut settled: BTreeMap<Node, (usize, Reach)> = BTreeMap::new();
    let mut frontier = seeds.clone();
    let mut next = first;
    for level in 1..=depth {
        for ((path, symbol), provenance) in &frontier {
            let into = incoming.get(path.as_str()).into_iter().flatten();
            for edge in into.filter(|edge| match symbol {
                None => edge.from_path != *path,
                Some(name) => {
                    edge.reference.kind != EdgeKind::Import && edge.reference.target == *name
                }
            }) {
                let node = match subject_kind {
                    SubjectKind::File => (edge.from_path.clone(), None),
                    SubjectKind::Symbol => {
                        (edge.from_path.clone(), edge.reference.from_symbol.clone())
                    }
                };
                if seeds.contains_key(&node) || settled.contains_key(&node) {
                    continue;
                }
                let reach = Reach {
                    provenance: (*provenance).max(Provenance::of(edge.resolution)),
                    via: edge.reference.kind,
                    resolution: edge.resolution,
                };
                offer(&mut next, node, reach);
            }
        }
        if next.is_empty() {
            break;
        }
        frontier = next
            .iter()
            .map(|(node, reach)| (node.clone(), reach.provenance))
            .collect();
        settled.extend(
            std::mem::take(&mut next)
                .into_iter()
                .map(|(node, reach)| (node, (level, reach))),
        );
    }
    let mut affected: Vec<Affected> = settled
        .into_iter()
        .map(|((path, symbol), (depth, reach))| Affected {
            path,
            symbol,
            depth,
            via: reach.via,
            resolution: reach.resolution,
            provenance: reach.provenance,
        })
        .collect();
    affected.sort_by(|left, right| {
        (left.depth, left.provenance)
            .cmp(&(right.depth, right.provenance))
            .then_with(|| rank(graph, Some(&right.path)).total_cmp(&rank(graph, Some(&left.path))))
            .then_with(|| (&left.path, &left.symbol).cmp(&(&right.path, &right.symbol)))
    });
    let total = affected.len();
    affected.truncate(limit);
    Ok(ImpactReport {
        subject,
        subject_kind,
        depth,
        affected,
        total,
        truncated: total > limit,
    })
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Direction {
    Dependencies,
    Importers,
}

impl Direction {
    pub(crate) fn parse(direction: &str) -> Result<Self, QueryError> {
        match direction {
            "dependencies" => Ok(Self::Dependencies),
            "importers" | "dependents" => Ok(Self::Importers),
            _ => Err(QueryError(
                "direction must be dependencies or importers".into(),
            )),
        }
    }
}

#[derive(Serialize)]
pub(crate) struct ChainEntry {
    pub(crate) path: String,
    pub(crate) depth: usize,
}

#[derive(Serialize)]
pub(crate) struct ChainReport {
    pub(crate) file: String,
    pub(crate) chain: Vec<ChainEntry>,
    pub(crate) total: usize,
    pub(crate) truncated: bool,
}

/// Files reached from `file` by following resolved imports, breadth first, with the start at
/// depth 0.
pub(crate) fn trace(
    graph: &StoredGraph,
    file: &str,
    direction: Direction,
    depth: usize,
    limit: usize,
) -> Result<ChainReport, QueryError> {
    let file = require_file(graph, file)?;
    let mut adjacent: BTreeMap<&str, BTreeSet<&str>> = BTreeMap::new();
    for edge in graph
        .edges
        .iter()
        .filter(|edge| edge.reference.kind == EdgeKind::Import)
    {
        let Some(to) = edge.to_path.as_deref() else {
            continue;
        };
        let (from, next) = match direction {
            Direction::Dependencies => (edge.from_path.as_str(), to),
            Direction::Importers => (to, edge.from_path.as_str()),
        };
        adjacent.entry(from).or_default().insert(next);
    }
    let mut seen: BTreeSet<&str> = BTreeSet::from([file.as_str()]);
    let mut chain = vec![ChainEntry {
        path: file.clone(),
        depth: 0,
    }];
    let mut frontier = vec![file.as_str()];
    for level in 1..=depth {
        let next: Vec<&str> = frontier
            .iter()
            .flat_map(|path| adjacent.get(path).into_iter().flatten().copied())
            .filter(|path| seen.insert(path))
            .collect();
        chain.extend(next.iter().map(|path| ChainEntry {
            path: (*path).to_owned(),
            depth: level,
        }));
        frontier = next;
    }
    let total = chain.len();
    chain.truncate(limit);
    Ok(ChainReport {
        file,
        chain,
        total,
        truncated: total > limit,
    })
}

#[derive(Serialize)]
pub(crate) struct GraphNode {
    pub(crate) id: usize,
    pub(crate) name: String,
    pub(crate) rank: f64,
}

#[derive(Serialize)]
pub(crate) struct GraphLink {
    pub(crate) source: usize,
    pub(crate) target: usize,
    pub(crate) count: usize,
}

/// The repository's file import graph, heaviest links first.
#[derive(Serialize)]
pub(crate) struct ImportGraph {
    pub(crate) nodes: Vec<GraphNode>,
    pub(crate) edges: Vec<GraphLink>,
    /// Distinct file-to-file import links before the limit.
    pub(crate) total_edges: usize,
    pub(crate) truncated: bool,
}

pub(crate) fn import_graph(graph: &StoredGraph, limit: usize) -> ImportGraph {
    let mut counts: BTreeMap<(&str, &str), usize> = BTreeMap::new();
    for edge in &graph.edges {
        if let Some(to) = edge.to_path.as_deref()
            && edge.reference.kind == EdgeKind::Import
            && edge.from_path != to
        {
            *counts.entry((edge.from_path.as_str(), to)).or_default() += 1;
        }
    }
    let total_edges = counts.len();
    let mut links: Vec<((&str, &str), usize)> = counts.into_iter().collect();
    links.sort_by(|left, right| right.1.cmp(&left.1).then_with(|| left.0.cmp(&right.0)));
    links.truncate(limit);
    let names: BTreeSet<&str> = links
        .iter()
        .flat_map(|((from, to), _)| [*from, *to])
        .collect();
    let ids: BTreeMap<&str, usize> = names
        .iter()
        .enumerate()
        .map(|(id, name)| (*name, id))
        .collect();
    ImportGraph {
        nodes: names
            .iter()
            .map(|name| GraphNode {
                id: ids[name],
                name: (*name).to_owned(),
                rank: rank(graph, Some(name)),
            })
            .collect(),
        edges: links
            .into_iter()
            .map(|((from, to), count)| GraphLink {
                source: ids[from],
                target: ids[to],
                count,
            })
            .collect(),
        total_edges,
        truncated: total_edges > limit,
    }
}

impl ImportGraph {
    fn truncation_note(&self) -> Option<String> {
        self.truncated.then(|| {
            format!(
                "truncated: showing {} of {} import links",
                self.edges.len(),
                self.total_edges
            )
        })
    }

    pub(crate) fn mermaid(&self) -> String {
        let mut output = String::from("graph TD\n");
        if let Some(note) = self.truncation_note() {
            let _ = writeln!(output, "  %% {note}");
        }
        for node in &self.nodes {
            let _ = writeln!(
                output,
                "  f{}[\"{}\"]",
                node.id,
                node.name.replace('"', "#quot;")
            );
        }
        for link in &self.edges {
            let _ = writeln!(
                output,
                "  f{} -->|{}| f{}",
                link.source, link.count, link.target
            );
        }
        output
    }

    pub(crate) fn dot(&self) -> String {
        let quote = |name: &str| name.replace('\\', "\\\\").replace('"', "\\\"");
        let mut output = String::from("digraph imports {\n");
        if let Some(note) = self.truncation_note() {
            let _ = writeln!(output, "  // {note}");
        }
        for node in &self.nodes {
            let _ = writeln!(output, "  \"{}\";", quote(&node.name));
        }
        for link in &self.edges {
            let _ = writeln!(
                output,
                "  \"{}\" -> \"{}\" [label=\"{}\"];",
                quote(&self.nodes[link.source].name),
                quote(&self.nodes[link.target].name),
                link.count
            );
        }
        output.push_str("}\n");
        output
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::graph::Reference;

    fn edge(
        from: &str,
        symbol: Option<&str>,
        kind: EdgeKind,
        target: &str,
        to: Option<&str>,
        resolution: Resolution,
    ) -> Edge {
        Edge {
            from_path: from.into(),
            reference: Reference {
                kind,
                from_symbol: symbol.map(str::to_owned),
                line: 1,
                target: target.into(),
                qualifier: None,
                imported: None,
                exported: None,
            },
            to_path: to.map(str::to_owned),
            resolution,
            candidates: u32::from(to.is_some()),
        }
    }

    /// `app` imports `store`, `store` imports `db`; `run` in app calls `save` in store, which
    /// calls `write` in db. `cli` calls `save` only by name, and `Repo` in db implements `Store`.
    fn fixture() -> StoredGraph {
        use EdgeKind::{Call, Import, Inherits};
        use Resolution::{Imported, Local, Module, Name, Path, Unresolved};
        StoredGraph {
            files: [
                ("app.rs", 0.2),
                ("store.rs", 0.9),
                ("db.rs", 0.5),
                ("cli.rs", 0.0),
            ]
            .into_iter()
            .map(|(path, rank)| (path.to_owned(), rank))
            .collect(),
            edges: vec![
                edge(
                    "app.rs",
                    None,
                    Import,
                    "crate::store",
                    Some("store.rs"),
                    Module,
                ),
                edge(
                    "app.rs",
                    Some("run"),
                    Call,
                    "save",
                    Some("store.rs"),
                    Imported,
                ),
                edge("app.rs", Some("run"), Call, "helper", Some("app.rs"), Local),
                edge("store.rs", None, Import, "./db", Some("db.rs"), Path),
                edge(
                    "store.rs",
                    Some("save"),
                    Call,
                    "write",
                    Some("db.rs"),
                    Imported,
                ),
                edge("store.rs", Some("save"), Call, "println", None, Unresolved),
                edge("cli.rs", Some("main"), Call, "save", Some("store.rs"), Name),
                edge(
                    "db.rs",
                    Some("Repo"),
                    Inherits,
                    "Store",
                    Some("store.rs"),
                    Imported,
                ),
            ],
        }
    }

    fn paths(report: &EdgeReport) -> Vec<(&str, Resolution)> {
        report
            .edges
            .iter()
            .map(|edge| (edge.from_path.as_str(), edge.resolution))
            .collect()
    }

    #[test]
    fn lists_dependents_and_dependencies_strongest_first() {
        let graph = fixture();
        let all = KindFilter::default();
        let into_store = dependents(&graph, "./store.rs", &all, 10).unwrap();
        assert_eq!(into_store.subject, "store.rs");
        assert_eq!(
            paths(&into_store),
            [
                ("app.rs", Resolution::Module),
                ("db.rs", Resolution::Imported),
                ("app.rs", Resolution::Imported),
                ("cli.rs", Resolution::Name),
            ]
        );
        let imports = KindFilter::parse(&["import".into()]).unwrap();
        assert_eq!(
            dependents(&graph, "store.rs", &imports, 10).unwrap().total,
            1
        );
        let limited = dependents(&graph, "store.rs", &all, 2).unwrap();
        assert_eq!(
            (limited.edges.len(), limited.total, limited.truncated),
            (2, 4, true)
        );

        let from_app = dependencies(&graph, "app.rs", &all, 10).unwrap();
        assert_eq!(from_app.total, 2, "local calls are not dependencies");
        assert!(dependents(&graph, "missing.rs", &all, 10).is_err());
        assert!(dependents(&graph, "../escape.rs", &all, 10).is_err());
        assert!(KindFilter::parse(&["calls".into()]).is_err());
    }

    #[test]
    fn finds_callers_and_implementors_with_qualified_names() {
        let graph = fixture();
        let of_save = callers(&graph, "save", None, 10).unwrap();
        assert_eq!(
            paths(&of_save),
            [
                ("app.rs", Resolution::Imported),
                ("cli.rs", Resolution::Name)
            ]
        );
        assert_eq!(callers(&graph, "store::save", None, 10).unwrap().total, 2);
        assert_eq!(callers(&graph, "db::save", None, 10).unwrap().total, 0);
        assert_eq!(callers(&graph, "save", Some("db.rs"), 10).unwrap().total, 0);
        assert_eq!(
            callers(&graph, "println", None, 10).unwrap().edges[0].to_path,
            None
        );
        let of_store = implementors(&graph, "Store", None, 10).unwrap();
        assert_eq!(of_store.edges[0].from_symbol.as_deref(), Some("Repo"));
        assert!(callers(&graph, " ", None, 10).is_err());
    }

    #[test]
    fn walks_impact_by_depth_and_marks_name_only_paths() {
        let graph = fixture();
        let file = impact(&graph, "db.rs", 3, 10).unwrap();
        assert_eq!(file.subject_kind, SubjectKind::File);
        let reached: Vec<(&str, usize, Provenance)> = file
            .affected
            .iter()
            .map(|entry| (entry.path.as_str(), entry.depth, entry.provenance))
            .collect();
        assert_eq!(
            reached,
            [
                ("store.rs", 1, Provenance::Structural),
                ("app.rs", 2, Provenance::Structural),
                ("cli.rs", 2, Provenance::NameOnly),
            ]
        );
        assert_eq!(impact(&graph, "db.rs", 1, 10).unwrap().total, 1);

        let symbol = impact(&graph, "write", 3, 10).unwrap();
        assert_eq!(symbol.subject_kind, SubjectKind::Symbol);
        let reached: Vec<(&str, Option<&str>, usize, Provenance)> = symbol
            .affected
            .iter()
            .map(|entry| {
                (
                    entry.path.as_str(),
                    entry.symbol.as_deref(),
                    entry.depth,
                    entry.provenance,
                )
            })
            .collect();
        assert_eq!(
            reached,
            [
                ("store.rs", Some("save"), 1, Provenance::Structural),
                ("app.rs", Some("run"), 2, Provenance::Structural),
                ("cli.rs", Some("main"), 2, Provenance::NameOnly),
            ]
        );
        let external = impact(&graph, "println", 2, 10).unwrap();
        assert_eq!(external.affected[0].path, "store.rs");
        assert_eq!(external.affected[0].provenance, Provenance::NameOnly);
    }

    fn graph_of(paths: &[&str], edges: Vec<Edge>) -> StoredGraph {
        StoredGraph {
            files: paths.iter().map(|path| ((*path).to_owned(), 0.0)).collect(),
            edges,
        }
    }

    fn reached(report: &ImpactReport) -> Vec<(&str, Option<&str>, usize, Provenance)> {
        report
            .affected
            .iter()
            .map(|entry| {
                (
                    entry.path.as_str(),
                    entry.symbol.as_deref(),
                    entry.depth,
                    entry.provenance,
                )
            })
            .collect()
    }

    /// `x` reaches `db` at depth 2 through name-only `a` first and structural `b` second, so the
    /// structural path must be settled before `y`, which imports `x`, is reached.
    #[test]
    fn settles_the_strongest_path_at_each_depth_before_expanding() {
        use EdgeKind::Import;
        use Resolution::{Name, Path};
        let graph = graph_of(
            &["db.rs", "a.rs", "b.rs", "x.rs", "y.rs"],
            vec![
                edge("a.rs", None, Import, "db", Some("db.rs"), Name),
                edge("b.rs", None, Import, "./db", Some("db.rs"), Path),
                edge("x.rs", None, Import, "./a", Some("a.rs"), Path),
                edge("x.rs", None, Import, "./b", Some("b.rs"), Path),
                edge("y.rs", None, Import, "./x", Some("x.rs"), Path),
            ],
        );
        let report = impact(&graph, "db.rs", 3, 10).unwrap();
        assert_eq!(
            reached(&report),
            [
                ("b.rs", None, 1, Provenance::Structural),
                ("a.rs", None, 1, Provenance::NameOnly),
                ("x.rs", None, 2, Provenance::Structural),
                ("y.rs", None, 3, Provenance::Structural),
            ]
        );
    }

    /// `store::save` matches a name-only edge into `db.rs` through its receiver, so `db.rs`'s
    /// `save` is only a name-matched seed and its structural caller `job` stays name-only. The
    /// unresolved `save` call in `script.rs` is reported beside the resolved callers.
    #[test]
    fn seeds_symbols_by_the_edge_that_named_them_and_keeps_unresolved_callers() {
        use EdgeKind::Call;
        use Resolution::{Imported, Name, Unresolved};
        let receiver = |mut edge: Edge, qualifier: &str| {
            edge.reference.qualifier = Some(qualifier.to_owned());
            edge
        };
        let graph = graph_of(
            &[
                "store.rs",
                "db.rs",
                "app.rs",
                "cli.rs",
                "job.rs",
                "script.rs",
            ],
            vec![
                edge(
                    "app.rs",
                    Some("run"),
                    Call,
                    "save",
                    Some("store.rs"),
                    Imported,
                ),
                receiver(
                    edge("cli.rs", Some("main"), Call, "save", Some("db.rs"), Name),
                    "store",
                ),
                receiver(
                    edge(
                        "job.rs",
                        Some("tick"),
                        Call,
                        "save",
                        Some("db.rs"),
                        Imported,
                    ),
                    "db",
                ),
                edge("script.rs", None, Call, "save", None, Unresolved),
            ],
        );
        let qualified = impact(&graph, "store::save", 2, 10).unwrap();
        assert_eq!(
            reached(&qualified),
            [
                ("app.rs", Some("run"), 1, Provenance::Structural),
                ("cli.rs", Some("main"), 1, Provenance::NameOnly),
                ("job.rs", Some("tick"), 1, Provenance::NameOnly),
            ]
        );
        let ambiguous = impact(&graph, "save", 2, 10).unwrap();
        assert_eq!(
            reached(&ambiguous),
            [
                ("app.rs", Some("run"), 1, Provenance::Structural),
                ("job.rs", Some("tick"), 1, Provenance::Structural),
                ("cli.rs", Some("main"), 1, Provenance::NameOnly),
                ("script.rs", None, 1, Provenance::NameOnly),
            ]
        );
        assert_eq!(ambiguous.affected[3].resolution, Unresolved);
    }

    #[test]
    fn traces_import_chains_and_renders_the_import_graph() {
        let graph = fixture();
        let chain = trace(&graph, "app.rs", Direction::Dependencies, 10, 10).unwrap();
        let reached: Vec<(&str, usize)> = chain
            .chain
            .iter()
            .map(|entry| (entry.path.as_str(), entry.depth))
            .collect();
        assert_eq!(reached, [("app.rs", 0), ("store.rs", 1), ("db.rs", 2)]);
        let importers = trace(&graph, "db.rs", Direction::Importers, 1, 10).unwrap();
        assert_eq!(importers.chain.len(), 2);

        let imports = import_graph(&graph, 1);
        assert_eq!(
            (imports.edges.len(), imports.total_edges, imports.truncated),
            (1, 2, true)
        );
        assert!(
            imports
                .mermaid()
                .contains("%% truncated: showing 1 of 2 import links")
        );
        let full = import_graph(&graph, 10);
        assert!(
            full.mermaid().contains("f0[\"app.rs\"]"),
            "{}",
            full.mermaid()
        );
        assert!(
            full.dot()
                .contains("\"app.rs\" -> \"store.rs\" [label=\"1\"];")
        );
    }
}
