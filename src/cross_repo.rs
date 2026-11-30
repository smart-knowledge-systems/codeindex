use std::{
    collections::{BTreeMap, BTreeSet},
    error::Error,
    fmt::Write,
};

use serde::Serialize;

use crate::{
    graph::{
        EdgeKind,
        query::{self, QueryError},
    },
    storage::{self, Target},
};

#[derive(Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct Declaration {
    pub(crate) symbol: String,
    pub(crate) repo: String,
    pub(crate) path: String,
}

#[derive(Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct Reference {
    pub(crate) repo: String,
    pub(crate) path: String,
    pub(crate) line: u32,
    pub(crate) kind: EdgeKind,
    pub(crate) target: String,
    pub(crate) qualifier: Option<String>,
    pub(crate) local_path: Option<String>,
    pub(crate) name_only: bool,
}

impl Reference {
    pub(crate) fn symbols(&self) -> [Option<&str>; 2] {
        if self.kind != EdgeKind::Import {
            return [Some(&self.target), None];
        }
        if self.target.starts_with('.') || self.target.starts_with('/') {
            return [None, None];
        }
        let terminal = self
            .target
            .rsplit(['/', ':', '.', '\\'])
            .find(|segment| !segment.is_empty())
            .filter(|segment| *segment != "*");
        let local_binding = self
            .qualifier
            .as_deref()
            .filter(|name| *name != "*" && Some(*name) != terminal);
        [terminal, local_binding]
    }
}

#[derive(Debug, Serialize)]
pub(crate) struct CrossEdge<'a> {
    source_repo: &'a str,
    source_file: &'a str,
    line: u32,
    kind: EdgeKind,
    reference: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    qualifier: Option<&'a str>,
    target_repo: &'a str,
    target_file: &'a str,
    symbol: &'a str,
    provenance: &'static str,
}

fn declaration_index(declarations: &[Declaration]) -> BTreeMap<&str, Vec<&Declaration>> {
    let mut symbols: BTreeMap<&str, Vec<&Declaration>> = BTreeMap::new();
    for declaration in declarations {
        symbols
            .entry(&declaration.symbol)
            .or_default()
            .push(declaration);
    }
    symbols
}

type LocalMatches<'a> = BTreeSet<(&'a str, &'a str, &'a str)>;

fn local_matches<'a>(
    declarations: &'a [Declaration],
    references: &'a [Reference],
) -> LocalMatches<'a> {
    let mut by_path = BTreeMap::<_, Vec<_>>::new();
    for declaration in declarations {
        by_path
            .entry((declaration.repo.as_str(), declaration.path.as_str()))
            .or_default()
            .push(declaration.symbol.as_str());
    }
    references
        .iter()
        .filter_map(|reference| {
            let path = reference.local_path.as_deref()?;
            let symbols = by_path.get(&(reference.repo.as_str(), path))?;
            Some((reference, symbols))
        })
        .flat_map(|(reference, symbols)| {
            symbols
                .iter()
                .copied()
                .filter(|symbol| reference.kind == EdgeKind::Import || *symbol == reference.target)
                .map(|symbol| (reference.repo.as_str(), reference.path.as_str(), symbol))
        })
        .collect()
}

fn edges<'a>(
    symbols: &'a BTreeMap<&str, Vec<&Declaration>>,
    references: &'a [Reference],
    local: &'a LocalMatches<'a>,
) -> impl Iterator<Item = CrossEdge<'a>> {
    references
        .iter()
        .filter(|reference| reference.name_only)
        .flat_map(|reference| {
            reference
                .symbols()
                .into_iter()
                .flatten()
                .map(move |symbol| (reference, symbol))
        })
        .filter(move |(reference, symbol)| {
            !local.contains(&(reference.repo.as_str(), reference.path.as_str(), *symbol))
        })
        .filter_map(move |(reference, symbol)| Some((reference, symbol, symbols.get(symbol)?)))
        .flat_map(|(reference, symbol, matches)| {
            matches
                .iter()
                .filter(move |declaration| declaration.repo != reference.repo)
                .map(move |declaration| CrossEdge {
                    source_repo: &reference.repo,
                    source_file: &reference.path,
                    line: reference.line,
                    kind: reference.kind,
                    reference: &reference.target,
                    qualifier: reference.qualifier.as_deref(),
                    target_repo: &declaration.repo,
                    target_file: &declaration.path,
                    symbol,
                    provenance: "cross_repo",
                })
        })
}

pub(crate) fn report(
    target: Target<'_>,
    limit: usize,
) -> Result<serde_json::Value, Box<dyn Error>> {
    let limit = query::limit(limit)?;
    let storage::cross_repo::Inventory {
        declarations,
        references,
        incomplete_graph_repos,
    } = storage::cross_repo::inventory(target, None)?;
    let mut shown = Vec::new();
    let mut total = 0;
    let mut kinds = BTreeMap::new();
    let index = declaration_index(&declarations);
    let local = local_matches(&declarations, &references);
    for edge in edges(&index, &references, &local) {
        total += 1;
        *kinds.entry(edge.kind).or_insert(0) += 1;
        if shown.len() < limit {
            shown.push(edge);
        }
    }
    Ok(serde_json::json!({
        "edges": shown,
        "counts_by_kind": kinds,
        "total": total,
        "truncated": total > limit,
        "incomplete_graph_repos": incomplete_graph_repos,
    }))
}

#[derive(Serialize)]
struct Match<'a> {
    repo: &'a str,
    path: &'a str,
    match_type: &'static str,
    provenance: &'static str,
}

pub(crate) fn xref(
    target: Target<'_>,
    symbol: &str,
    limit: usize,
    json: bool,
) -> Result<String, Box<dyn Error>> {
    let symbol = symbol.trim();
    if symbol.is_empty() || symbol.len() > 1024 {
        return Err(QueryError("symbol must contain text and be at most 1 KiB".into()).into());
    }
    let limit = query::limit(limit)?;
    let storage::cross_repo::Inventory {
        declarations,
        references,
        incomplete_graph_repos,
    } = storage::cross_repo::inventory(target, Some(symbol))?;
    let definitions: BTreeSet<(&str, &str)> = declarations
        .iter()
        .map(|declaration| (declaration.repo.as_str(), declaration.path.as_str()))
        .collect();
    let local = local_matches(&declarations, &references);
    let index = declaration_index(&declarations);
    let consumers: BTreeSet<(&str, &str)> = edges(&index, &references, &local)
        .map(|edge| (edge.source_repo, edge.source_file))
        .collect();
    let local: BTreeSet<_> = local.iter().map(|&(repo, path, _)| (repo, path)).collect();
    let total = definitions.len() + local.len() + consumers.len();
    let matches: Vec<_> = [
        ("definition", "declaration", definitions),
        ("consumer", "local", local),
        ("consumer", "cross_repo", consumers),
    ]
    .into_iter()
    .flat_map(|(match_type, provenance, items)| {
        items.into_iter().map(move |(repo, path)| Match {
            repo,
            path,
            match_type,
            provenance,
        })
    })
    .take(limit)
    .collect();
    if json {
        return Ok(format!(
            "{}\n",
            serde_json::to_string_pretty(&serde_json::json!({
                    "symbol": symbol,
                    "matches": matches,
                    "total": total,
                    "truncated": total > limit,
            "incomplete_graph_repos": incomplete_graph_repos,
                }))?
        ));
    }
    let mut output = format!("Cross-references for {symbol}\n");
    for hit in matches {
        writeln!(
            output,
            "{}\t{}\t{}\t{}",
            hit.repo, hit.path, hit.match_type, hit.provenance
        )?;
    }
    if total > limit {
        writeln!(output, "Showing {limit} of {total} matches")?;
    }
    if !incomplete_graph_repos.is_empty() {
        writeln!(
            output,
            "Skipped outgoing references for incomplete graphs: {}",
            incomplete_graph_repos.join(", ")
        )?;
    }
    Ok(output)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolves_name_only_edges_across_registered_roots() {
        let declarations = [
            Declaration {
                symbol: "Process".into(),
                repo: "a".into(),
                path: "local.rs".into(),
            },
            Declaration {
                symbol: "Process".into(),
                repo: "b".into(),
                path: "remote.rs".into(),
            },
        ];
        let reference = |kind, target: &str, name_only| Reference {
            repo: "a".into(),
            path: "main.rs".into(),
            line: 1,
            kind,
            target: target.into(),
            qualifier: None,
            local_path: None,
            name_only,
        };
        let references = [
            reference(EdgeKind::Call, "Process", true),
            reference(EdgeKind::Inherits, "Process", true),
            reference(EdgeKind::Import, "pkg::Process", true),
            reference(EdgeKind::Import, "./Process", true),
            reference(EdgeKind::Call, "Process", false),
        ];
        let index = declaration_index(&declarations);
        let local = local_matches(&declarations, &references);
        let edges = edges(&index, &references, &local).collect::<Vec<_>>();
        assert_eq!(edges.len(), 3);
        assert!(
            edges
                .iter()
                .all(|edge| edge.target_repo == "b" && edge.provenance == "cross_repo")
        );
    }
    #[test]
    fn cross_repository_matches_exclude_symbols_resolved_in_the_source_file() {
        let declarations = ["a", "b"].map(|repo| Declaration {
            symbol: "Process".into(),
            repo: repo.into(),
            path: "lib.rs".into(),
        });
        let reference = |path: &str, local_path: Option<&str>| Reference {
            repo: "a".into(),
            path: path.into(),
            line: 1,
            kind: EdgeKind::Call,
            target: "Process".into(),
            qualifier: None,
            local_path: local_path.map(str::to_owned),
            name_only: true,
        };
        let references = [
            reference("closed.rs", Some("lib.rs")),
            reference("closed.rs", None),
            reference("open.rs", None),
        ];
        let index = declaration_index(&declarations);
        let local = local_matches(&declarations, &references);
        let cross = edges(&index, &references, &local).collect::<Vec<_>>();
        assert_eq!(local, BTreeSet::from([("a", "closed.rs", "Process")]));
        assert_eq!(cross.len(), 1);
        assert_eq!(cross[0].source_file, "open.rs");
        assert_eq!(cross[0].target_repo, "b");
    }
}
