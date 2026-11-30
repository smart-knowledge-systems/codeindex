//! Fuses semantic, keyword and exact-symbol candidates into ranked files and commits.

use std::{
    cmp::Ordering,
    collections::{HashMap, HashSet},
};

use serde::Serialize;

use crate::lexical::{self, SymbolTarget};

/// Added to a file whose declaration name the query states exactly, so it sorts at or above
/// every fused score, which is at most 1.
pub(crate) const EXACT_SYMBOL_BONUS: f64 = 1.0;
/// Commit subjects are short and lack citations, so they stay below comparable file matches.
pub(crate) const COMMIT_WEIGHT: f64 = 0.5;
/// Weight of a file's graph rank, which lies in [0, 1]. Kept small so structure only breaks
/// near ties between relevant files; the retrieval evaluation ablates it by setting it to 0.
pub(crate) const GRAPH_WEIGHT: f64 = 0.05;
const SNIPPET_LINES: usize = 40;

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum EntryKind {
    File,
    Commit,
}

/// One stored chunk or commit subject returned by at least one retrieval channel.
#[derive(Clone, Debug)]
pub(crate) struct Candidate {
    pub(crate) kind: EntryKind,
    pub(crate) key: String,
    pub(crate) ordinal: i64,
    pub(crate) title: String,
    pub(crate) lines: Option<(u64, u64)>,
    pub(crate) cosine: f64,
    /// Backend keyword score, higher is better, or 0 when the keyword channel missed it.
    pub(crate) keyword: f64,
    /// The declared name when the exact-symbol channel returned this chunk.
    pub(crate) symbol: Option<String>,
    /// The file's graph rank in [0, 1], or 0 for commits and files without one.
    pub(crate) graph: f64,
}

#[derive(Clone, Debug, Serialize)]
pub(crate) struct Components {
    pub(crate) semantic: f64,
    pub(crate) keyword: f64,
    pub(crate) keyword_weight: f64,
    pub(crate) exact_symbol: bool,
    /// The file's graph rank and the weight it entered the score with.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) graph: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) graph_weight: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) commit_weight: Option<f64>,
}

/// A file or commit with the citation and components of its strongest chunk.
#[derive(Debug)]
pub(crate) struct Ranked {
    pub(crate) kind: EntryKind,
    pub(crate) key: String,
    pub(crate) ordinal: i64,
    pub(crate) title: String,
    pub(crate) lines: Option<(u64, u64)>,
    pub(crate) score: f64,
    pub(crate) components: Components,
}

fn merge(candidates: Vec<Candidate>) -> Vec<Candidate> {
    let mut merged: Vec<Candidate> = Vec::with_capacity(candidates.len());
    let mut positions: HashMap<(EntryKind, String, i64), usize> = HashMap::new();
    for candidate in candidates {
        let identity = (candidate.kind, candidate.key.clone(), candidate.ordinal);
        match positions.get(&identity) {
            Some(&index) => {
                let existing = &mut merged[index];
                existing.keyword = existing.keyword.max(candidate.keyword);
                if existing.symbol.is_none() {
                    existing.symbol = candidate.symbol;
                }
            }
            None => {
                positions.insert(identity, merged.len());
                merged.push(candidate);
            }
        }
    }
    merged
}

/// Files that declare each name returned by the exact-symbol channel.
fn declarations(candidates: &[Candidate]) -> HashSet<(&str, &str)> {
    candidates
        .iter()
        .filter_map(|candidate| Some((candidate.key.as_str(), candidate.symbol.as_deref()?)))
        .collect()
}

/// Whether a chunk declares a targeted name. A qualified target such as `Session::open` also
/// needs the qualifier declared in the same file or named by a path segment, so only the most
/// specific of many same-name declarations earns the bonus.
fn is_exact_symbol(
    candidate: &Candidate,
    targets: &[SymbolTarget],
    declared: &HashSet<(&str, &str)>,
) -> bool {
    let Some(symbol) = candidate.symbol.as_deref() else {
        return false;
    };
    let path_terms = || lexical::terms(&candidate.key);
    targets.iter().any(|target| {
        target.name == symbol
            && (target.qualifiers.is_empty()
                || target.qualifiers.iter().any(|qualifier| {
                    declared.contains(&(candidate.key.as_str(), qualifier.as_str()))
                        || path_terms().contains(&qualifier.to_lowercase())
                }))
    })
}

fn score(
    candidate: &Candidate,
    keyword_max: f64,
    keyword_weight: f64,
    exact_symbol: bool,
    graph_weight: f64,
) -> Ranked {
    let keyword = if keyword_max > 0.0 {
        (candidate.keyword / keyword_max).clamp(0.0, 1.0)
    } else {
        0.0
    };
    let semantic = candidate.cosine.clamp(-1.0, 1.0);
    let fused = (1.0 - keyword_weight) * semantic.max(0.0) + keyword_weight * keyword;
    let graph = candidate.graph.clamp(0.0, 1.0);
    let (score, commit_weight, graph) = match candidate.kind {
        EntryKind::File => (
            fused + f64::from(u8::from(exact_symbol)) * EXACT_SYMBOL_BONUS + graph_weight * graph,
            None,
            Some(graph),
        ),
        EntryKind::Commit => (fused * COMMIT_WEIGHT, Some(COMMIT_WEIGHT), None),
    };
    Ranked {
        kind: candidate.kind,
        key: candidate.key.clone(),
        ordinal: candidate.ordinal,
        title: candidate.title.clone(),
        lines: candidate.lines,
        score,
        components: Components {
            semantic,
            keyword,
            keyword_weight,
            exact_symbol,
            graph_weight: graph.map(|_| graph_weight),
            graph,
            commit_weight,
        },
    }
}

fn stronger(left: &Ranked, right: &Ranked) -> Ordering {
    right
        .score
        .total_cmp(&left.score)
        .then_with(|| left.kind.cmp(&right.kind))
        .then_with(|| left.key.cmp(&right.key))
        .then_with(|| left.ordinal.cmp(&right.ordinal))
}

/// Scores each chunk as `(1 - w) * max(cosine, 0) + w * keyword / max_keyword`, with `w` set to 0
/// for files or commits that no keyword matched, adds `graph_weight` times a file's graph rank,
/// then keeps the strongest chunk per file or commit so extra chunks add no advantage.
pub(crate) fn rank(
    candidates: Vec<Candidate>,
    keyword_weight: f64,
    targets: &[SymbolTarget],
    graph_weight: f64,
) -> Vec<Ranked> {
    let candidates = merge(candidates);
    let declared = declarations(&candidates);
    let keyword_max = |kind| {
        candidates
            .iter()
            .filter(|candidate| candidate.kind == kind)
            .map(|candidate| candidate.keyword)
            .fold(0.0, f64::max)
    };
    let maxima = [
        (EntryKind::File, keyword_max(EntryKind::File)),
        (EntryKind::Commit, keyword_max(EntryKind::Commit)),
    ];
    let mut chunks: Vec<Ranked> = candidates
        .iter()
        .map(|candidate| {
            let maximum = maxima
                .iter()
                .find_map(|(kind, maximum)| (*kind == candidate.kind).then_some(*maximum))
                .unwrap_or_default();
            let exact_symbol =
                candidate.kind == EntryKind::File && is_exact_symbol(candidate, targets, &declared);
            // Without any keyword match the cosine keeps its full scale.
            let weight = if maximum > 0.0 { keyword_weight } else { 0.0 };
            score(candidate, maximum, weight, exact_symbol, graph_weight)
        })
        .collect();
    chunks.sort_by(stronger);
    let mut seen = std::collections::HashSet::new();
    chunks.retain(|chunk| seen.insert((chunk.kind, chunk.key.clone())));
    chunks
}

const LANGUAGE_EXTENSIONS: &[(&str, &[&str])] = &[
    ("ts", &["ts", "tsx"]),
    ("typescript", &["ts", "tsx"]),
    ("js", &["js", "jsx"]),
    ("javascript", &["js", "jsx"]),
    ("python", &["py"]),
    ("py", &["py"]),
    ("rust", &["rs"]),
    ("rs", &["rs"]),
    ("go", &["go"]),
    ("java", &["java"]),
    ("c", &["c", "h"]),
    ("cpp", &["cpp", "hpp", "cc", "cxx", "hh"]),
    ("c++", &["cpp", "hpp", "cc", "cxx", "hh"]),
    ("csharp", &["cs"]),
    ("c#", &["cs"]),
    ("cs", &["cs"]),
    ("kotlin", &["kt", "kts"]),
    ("kt", &["kt", "kts"]),
    ("swift", &["swift"]),
    ("ruby", &["rb"]),
    ("rb", &["rb"]),
    ("php", &["php"]),
    ("lua", &["lua"]),
    ("scala", &["scala", "sc"]),
    ("zig", &["zig"]),
    ("elixir", &["ex", "exs"]),
    ("ex", &["ex", "exs"]),
    ("markdown", &["md", "mdx"]),
    ("md", &["md", "mdx"]),
];
const MAX_FILTERS: usize = 32;

/// Accepts list items that themselves hold comma-separated values, dropping empty entries.
fn split_lists(items: &[String]) -> Vec<&str> {
    items
        .iter()
        .flat_map(|item| item.split(','))
        .map(str::trim)
        .filter(|item| !item.is_empty())
        .collect()
}

/// Restricts file results to languages, directory prefixes and optionally a set of paths. Empty
/// lists allow every file.
#[derive(Clone, Debug, Default)]
pub(crate) struct PathFilter {
    extensions: Vec<String>,
    directories: Vec<String>,
    paths: Option<std::collections::BTreeSet<String>>,
}

impl PathFilter {
    pub(crate) fn new(languages: &[String], directories: &[String]) -> Result<Self, &'static str> {
        let languages = split_lists(languages);
        let directories = split_lists(directories);
        if languages.len() > MAX_FILTERS || directories.len() > MAX_FILTERS {
            return Err("use at most 32 languages and 32 directories");
        }
        let mut extensions = Vec::new();
        for language in languages {
            let language = language.to_lowercase();
            let language = language.strip_prefix('.').unwrap_or(&language);
            if language.is_empty()
                || !language
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || c == '+' || c == '#')
            {
                return Err("languages must be names such as rust or extensions such as .rs");
            }
            match LANGUAGE_EXTENSIONS
                .iter()
                .find(|(name, _)| *name == language)
            {
                Some((_, mapped)) => extensions.extend(mapped.iter().map(|ext| (*ext).to_owned())),
                None => extensions.push(language.to_owned()),
            }
        }
        extensions.sort();
        extensions.dedup();
        let mut normalized = Vec::new();
        for directory in directories {
            let parts: Vec<&str> = directory
                .split('/')
                .filter(|part| !part.is_empty() && *part != ".")
                .collect();
            if directory.starts_with('/') || parts.contains(&"..") {
                return Err("directories must be relative to the repository root");
            }
            normalized.push(parts.join("/"));
        }
        // The repository root includes every path, so it removes the directory filter.
        if normalized.iter().any(String::is_empty) {
            normalized.clear();
        }
        Ok(Self {
            extensions,
            directories: normalized,
            paths: None,
        })
    }

    /// Also requires each file to be one of `paths`.
    pub(crate) fn restricted_to(&self, paths: std::collections::BTreeSet<String>) -> Self {
        Self {
            paths: Some(paths),
            ..self.clone()
        }
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.extensions.is_empty() && self.directories.is_empty() && self.paths.is_none()
    }

    pub(crate) fn includes(&self, path: &str) -> bool {
        let language = self.extensions.is_empty()
            || path.rsplit_once('.').is_some_and(|(stem, extension)| {
                !stem.is_empty()
                    && !stem.ends_with('/')
                    && self
                        .extensions
                        .iter()
                        .any(|wanted| wanted.eq_ignore_ascii_case(extension))
            });
        let directory = self.directories.is_empty()
            || self.directories.iter().any(|directory| {
                path.strip_prefix(directory.as_str())
                    .is_some_and(|rest| rest.starts_with('/'))
            });
        language && directory && self.paths.as_ref().is_none_or(|paths| paths.contains(path))
    }
}

/// Numbers chunk lines from `start_line`, keeping at most 40 lines.
pub(crate) fn snippet(content: &str, start_line: u64) -> (String, bool) {
    let lines: Vec<&str> = content.lines().collect();
    let last = start_line + lines.len().min(SNIPPET_LINES) as u64;
    let width = last.saturating_sub(1).max(1).to_string().len();
    let text = lines
        .iter()
        .take(SNIPPET_LINES)
        .zip(start_line..)
        .map(|(line, number)| format!("{number:>width$} | {line}"))
        .collect::<Vec<_>>()
        .join("\n");
    (text, lines.len() > SNIPPET_LINES)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn candidate(key: &str, ordinal: i64, cosine: f64, keyword: f64) -> Candidate {
        Candidate {
            kind: EntryKind::File,
            key: key.into(),
            ordinal,
            title: format!("{key}#{ordinal}"),
            lines: Some((1, 1)),
            cosine,
            keyword,
            symbol: None,
            graph: 0.0,
        }
    }

    fn target(name: &str, qualifiers: &[&str]) -> SymbolTarget {
        SymbolTarget {
            name: name.into(),
            qualifiers: qualifiers
                .iter()
                .map(|&qualifier| qualifier.into())
                .collect(),
        }
    }

    fn declaring(key: &str, ordinal: i64, cosine: f64, symbol: &str) -> Candidate {
        Candidate {
            symbol: Some(symbol.into()),
            ..candidate(key, ordinal, cosine, 0.0)
        }
    }

    fn order(ranked: &[Ranked]) -> Vec<&str> {
        ranked.iter().map(|entry| entry.key.as_str()).collect()
    }

    #[test]
    fn keyword_weight_moves_a_lexical_match_above_a_semantic_one() {
        let candidates = vec![
            candidate("semantic.rs", 0, 0.8, 0.0),
            candidate("keyword.rs", 0, 0.4, 12.0),
            candidate("keyword.rs", 0, 0.4, 0.0),
        ];
        let prose = rank(candidates.clone(), 0.2, &[], GRAPH_WEIGHT);
        assert_eq!(order(&prose), ["semantic.rs", "keyword.rs"]);
        let code = rank(candidates, 0.7, &[], GRAPH_WEIGHT);
        assert_eq!(order(&code), ["keyword.rs", "semantic.rs"]);
        assert!((code[0].score - (0.3 * 0.4 + 0.7)).abs() < 1e-12);
        assert!((code[0].components.keyword - 1.0).abs() < 1e-12);
        assert!((code[1].components.keyword).abs() < 1e-12);

        let semantic_only = rank(
            vec![candidate("semantic.rs", 0, 0.8, 0.0)],
            0.7,
            &[],
            GRAPH_WEIGHT,
        );
        assert!((semantic_only[0].score - 0.8).abs() < 1e-12);
        assert!(semantic_only[0].components.keyword_weight.abs() < 1e-12);
    }

    #[test]
    fn graph_rank_breaks_near_ties_without_overturning_relevance() {
        let central = |cosine| Candidate {
            graph: 1.0,
            ..candidate("central.rs", 0, cosine, 0.0)
        };
        let tied = vec![candidate("leaf.rs", 0, 0.62, 0.0), central(0.60)];
        let ranked = rank(tied.clone(), 0.2, &[], GRAPH_WEIGHT);
        assert_eq!(order(&ranked), ["central.rs", "leaf.rs"]);
        assert_eq!(ranked[0].components.graph, Some(1.0));
        assert_eq!(ranked[0].components.graph_weight, Some(GRAPH_WEIGHT));
        assert!((ranked[0].score - (0.6 + GRAPH_WEIGHT)).abs() < 1e-12);
        let ablated = rank(tied, 0.2, &[], 0.0);
        assert_eq!(order(&ablated), ["leaf.rs", "central.rs"]);

        let apart = vec![candidate("relevant.rs", 0, 0.8, 0.0), central(0.6)];
        assert_eq!(
            order(&rank(apart, 0.2, &[], GRAPH_WEIGHT))[0],
            "relevant.rs"
        );
    }

    #[test]
    fn folds_to_the_strongest_chunk_without_rewarding_chunk_count() {
        let mut many = (0..5)
            .map(|ordinal| candidate("large.rs", ordinal, 0.5, 0.0))
            .collect::<Vec<_>>();
        many.push(candidate("large.rs", 7, 0.6, 0.0));
        many.push(candidate("small.rs", 0, 0.61, 0.0));
        let ranked = rank(many, 0.2, &[], GRAPH_WEIGHT);
        assert_eq!(order(&ranked), ["small.rs", "large.rs"]);
        assert_eq!(ranked[1].ordinal, 7);
        assert_eq!(ranked[1].title, "large.rs#7");
    }

    #[test]
    fn exact_symbols_rank_first_and_commits_stay_bounded() {
        let defining = declaring("defines.rs", 3, 0.1, "open_index");
        let commit = Candidate {
            kind: EntryKind::Commit,
            lines: None,
            ..candidate("abc123", 0, 1.0, 5.0)
        };
        let ranked = rank(
            vec![candidate("other.rs", 0, 0.9, 5.0), commit, defining],
            0.5,
            &[target("open_index", &[])],
            GRAPH_WEIGHT,
        );
        assert_eq!(order(&ranked), ["defines.rs", "other.rs", "abc123"]);
        assert!(ranked[0].score > 1.0);
        assert!((ranked[2].score - COMMIT_WEIGHT).abs() < 1e-12);
        assert_eq!(ranked[2].components.commit_weight, Some(COMMIT_WEIGHT));
        assert!(rank(Vec::new(), 0.5, &[], GRAPH_WEIGHT).is_empty());
    }

    #[test]
    fn a_qualified_symbol_rewards_only_the_matching_declaration() {
        let mut candidates: Vec<Candidate> = (0..5)
            .map(|index| declaring(&format!("decoy{index}.rs"), 0, 0.9, "open"))
            .collect();
        candidates.push(declaring("src/session.rs", 0, 0.2, "SearchSession"));
        candidates.push(declaring("src/session.rs", 1, 0.3, "open"));
        candidates.push(declaring("src/lexical.rs", 0, 0.1, "plan"));
        candidates.push(declaring("src/other.rs", 0, 0.8, "plan"));
        let ranked = rank(
            candidates,
            0.5,
            &[
                target("open", &["SearchSession"]),
                target("plan", &["lexical"]),
            ],
            GRAPH_WEIGHT,
        );
        let exact: Vec<(&str, i64)> = ranked
            .iter()
            .filter(|entry| entry.components.exact_symbol)
            .map(|entry| (entry.key.as_str(), entry.ordinal))
            .collect();
        assert_eq!(exact, [("src/session.rs", 1), ("src/lexical.rs", 0)]);
        assert_eq!(order(&ranked)[..2], ["src/session.rs", "src/lexical.rs"]);
    }

    #[test]
    fn filters_paths_by_language_and_directory_prefix() {
        let filter = PathFilter::new(
            &["rust,.MD".into(), " proto ".into(), String::new()],
            &["./src/api/".into(), "lib".into()],
        )
        .unwrap();
        for (path, included) in [
            ("src/api/routes.rs", true),
            ("src/api/v1/README.md", true),
            ("lib/schema.PROTO", true),
            ("src/apix/routes.rs", false),
            ("src/api/routes.ts", false),
            ("lib/.rs", false),
            ("docs/guide.md", false),
        ] {
            assert_eq!(filter.includes(path), included, "{path}");
        }
        assert!(PathFilter::new(&[], &[".".into()]).unwrap().is_empty());
        assert!(
            PathFilter::new(&[], &["src".into(), "./".into()])
                .unwrap()
                .is_empty()
        );
        assert!(PathFilter::new(&[], &[".".into(), "../x".into()]).is_err());
        assert!(
            PathFilter::new(&["ts".into()], &[])
                .unwrap()
                .includes("a.tsx")
        );
        assert!(PathFilter::new(&[], &["../x".into()]).is_err());
        assert!(PathFilter::new(&[], &["/abs".into()]).is_err());
        assert!(PathFilter::new(&["r s".into()], &[]).is_err());
    }

    #[test]
    fn numbers_snippet_lines_and_reports_truncation() {
        assert_eq!(
            snippet("fn a() {\n    b()\n}\n", 9),
            (" 9 | fn a() {\n10 |     b()\n11 | }".into(), false)
        );
        let long = "x\n".repeat(SNIPPET_LINES + 1);
        let (text, truncated) = snippet(&long, 1);
        assert!(truncated);
        assert_eq!(text.lines().count(), SNIPPET_LINES);
        assert!(text.ends_with("40 | x"));
    }
}
