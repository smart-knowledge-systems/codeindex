//! Provenance-weighted HITS authority over the file graph.

use std::collections::{BTreeMap, BTreeSet, HashMap};

use super::{Edge, Resolution};

const ITERATIONS: usize = 50;
const TOLERANCE: f64 = 1e-10;
/// Share of the other files that may reference a file before its authority is damped. Damping
/// falls linearly from here to zero for a file every other file references.
const UBIQUITY_SHARE: f64 = 0.2;

/// How much an edge counts toward its target's authority.
fn weight(edge: &Edge) -> f64 {
    match edge.resolution {
        Resolution::Path | Resolution::Module | Resolution::Imported => 1.0,
        // A shared name is weak evidence, split across every file it could mean.
        Resolution::Name => 0.5 / f64::from(edge.candidates.max(1)),
        Resolution::Local | Resolution::Unresolved => 0.0,
    }
}

fn normalize(values: &mut [f64]) -> f64 {
    let norm = values.iter().map(|value| value * value).sum::<f64>().sqrt();
    if norm > 0.0 {
        values.iter_mut().for_each(|value| *value /= norm);
    }
    norm
}

/// Scores each file in `[0, 1]` by HITS authority over cross-file edges, weighted by how each
/// edge was resolved. Repeated references between two files add logarithmically, and a file
/// referenced from more than [`UBIQUITY_SHARE`] of the repository is damped toward 0, so
/// ubiquitous utilities cannot outrank the code that uses them. Files without incoming edges
/// score 0.
pub(crate) fn rank_files(files: &BTreeSet<String>, edges: &[Edge]) -> BTreeMap<String, f64> {
    let index: HashMap<&str, usize> = files
        .iter()
        .enumerate()
        .map(|(position, path)| (path.as_str(), position))
        .collect();
    let mut pairs: BTreeMap<(usize, usize), f64> = BTreeMap::new();
    for edge in edges {
        let (Some(&from), Some(&to)) = (
            index.get(edge.from_path.as_str()),
            edge.to_path.as_deref().and_then(|path| index.get(path)),
        ) else {
            continue;
        };
        let weight = weight(edge);
        if from != to && weight > 0.0 {
            *pairs.entry((from, to)).or_default() += weight;
        }
    }
    let links: Vec<(usize, usize, f64)> = pairs
        .into_iter()
        .map(|((from, to), total)| (from, to, total.ln_1p()))
        .collect();
    let count = files.len();
    let mut hubs = vec![1.0; count];
    let mut authorities = vec![0.0; count];
    for _ in 0..ITERATIONS {
        let mut next = vec![0.0; count];
        for &(from, to, weight) in &links {
            next[to] += weight * hubs[from];
        }
        normalize(&mut next);
        let change: f64 = next
            .iter()
            .zip(&authorities)
            .map(|(new, old)| (new - old).abs())
            .sum();
        authorities = next;
        hubs = vec![0.0; count];
        for &(from, to, weight) in &links {
            hubs[from] += weight * authorities[to];
        }
        normalize(&mut hubs);
        if change < TOLERANCE {
            break;
        }
    }
    let mut referrers = vec![0_usize; count];
    for &(_, to, _) in &links {
        referrers[to] += 1;
    }
    let others = count.saturating_sub(1).max(1) as f64;
    let damped: Vec<f64> = authorities
        .iter()
        .zip(&referrers)
        .map(|(authority, referrers)| {
            let share = *referrers as f64 / others;
            authority * ((1.0 - share) / (1.0 - UBIQUITY_SHARE)).min(1.0)
        })
        .collect();
    let maximum = damped.iter().copied().fold(0.0, f64::max);
    files
        .iter()
        .zip(damped)
        .map(|(path, score)| {
            let scaled = if maximum > 0.0 { score / maximum } else { 0.0 };
            (path.clone(), scaled)
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::graph::{EdgeKind, Reference};

    fn edge(from: &str, to: &str, resolution: Resolution, candidates: u32) -> Edge {
        Edge {
            from_path: from.into(),
            reference: Reference {
                kind: EdgeKind::Import,
                from_symbol: None,
                line: 1,
                target: to.into(),
                qualifier: None,
                imported: None,
                exported: None,
            },
            to_path: Some(to.into()),
            resolution,
            candidates,
        }
    }

    fn files(count: usize) -> BTreeSet<String> {
        (0..count).map(|index| format!("f{index:02}")).collect()
    }

    #[test]
    fn ranks_referenced_files_above_unreferenced_ones() {
        let files = files(10);
        let edges = [
            edge("f00", "f02", Resolution::Path, 1),
            edge("f01", "f02", Resolution::Path, 1),
            edge("f01", "f03", Resolution::Path, 1),
        ];
        let ranks = rank_files(&files, &edges);
        assert_eq!(ranks["f02"], 1.0);
        assert!(ranks["f03"] > 0.0 && ranks["f03"] < ranks["f02"]);
        assert_eq!(ranks["f00"], 0.0);
        assert!(ranks.values().all(|rank| (0.0..=1.0).contains(rank)));
    }

    #[test]
    fn name_only_edges_count_less_than_structural_ones() {
        let files = files(4);
        let edges = [
            edge("f00", "f02", Resolution::Imported, 1),
            edge("f01", "f03", Resolution::Name, 3),
        ];
        let ranks = rank_files(&files, &edges);
        assert!(ranks["f02"] > ranks["f03"], "{ranks:?}");
        let ignored = [
            edge("f00", "f00", Resolution::Path, 1),
            edge("f00", "f01", Resolution::Unresolved, 0),
        ];
        assert!(
            rank_files(&files, &ignored)
                .values()
                .all(|rank| *rank == 0.0)
        );
    }

    #[test]
    fn damps_a_utility_that_every_file_references() {
        let files = files(12);
        let mut edges: Vec<Edge> = (1..12)
            .map(|index| edge(&format!("f{index:02}"), "f00", Resolution::Path, 1))
            .collect();
        edges.extend([
            edge("f01", "f02", Resolution::Path, 1),
            edge("f03", "f02", Resolution::Path, 1),
            edge("f04", "f02", Resolution::Path, 1),
        ]);
        let ranks = rank_files(&files, &edges);
        assert!(ranks["f02"] > ranks["f00"], "{ranks:?}");
    }
}
