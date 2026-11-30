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
    fn symbols(&self) -> [Option<&str>; 2] {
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

fn edges<'a>(
    symbols: &'a BTreeMap<&str, Vec<&Declaration>>,
    references: &'a [Reference],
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
    let (declarations, references) = storage::cross_repo::inventory(target, None)?;
    let mut shown = Vec::new();
    let mut total = 0;
    let mut kinds = BTreeMap::new();
    let index = declaration_index(&declarations);
    for edge in edges(&index, &references) {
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
    let (declarations, references) = storage::cross_repo::inventory(target, Some(symbol))?;
    let definitions: BTreeSet<(&str, &str)> = declarations
        .iter()
        .map(|declaration| (declaration.repo.as_str(), declaration.path.as_str()))
        .collect();
    let local: BTreeSet<(&str, &str)> = references
        .iter()
        .filter(|reference| reference.kind == EdgeKind::Import || reference.target == symbol)
        .filter(|reference| {
            reference
                .local_path
                .as_deref()
                .is_some_and(|path| definitions.contains(&(reference.repo.as_str(), path)))
        })
        .map(|reference| (reference.repo.as_str(), reference.path.as_str()))
        .collect();
    let index = declaration_index(&declarations);
    let consumers: BTreeSet<(&str, &str)> = edges(&index, &references)
        .map(|edge| (edge.source_repo, edge.source_file))
        .filter(|consumer| !local.contains(consumer))
        .collect();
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
        let edges = edges(&index, &references).collect::<Vec<_>>();
        assert_eq!(edges.len(), 3);
        assert!(
            edges
                .iter()
                .all(|edge| edge.target_repo == "b" && edge.provenance == "cross_repo")
        );
    }
}
