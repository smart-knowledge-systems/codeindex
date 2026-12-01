use std::{
    collections::{BTreeMap, BTreeSet},
    error::Error,
    fs::File,
    io::{self, BufReader},
    path::{Path, PathBuf},
};

use clap::Args;
use serde::{Deserialize, Serialize, de::DeserializeOwned};

const RECIPROCAL_RANK_LIMIT: u32 = 10;
const LIVE_RESULT_LIMIT: u32 = 50;
#[cfg(feature = "inference")]
const _: () = assert!(LIVE_RESULT_LIMIT == crate::retrieval::MAX_LIMIT);

#[derive(Args)]
pub(crate) struct EvalArgs {
    /// Corpus metadata and labeled queries.
    #[arg(long)]
    dataset: PathBuf,
    /// Comma-separated, positive rank cutoffs.
    #[arg(long, value_delimiter = ',', default_value = "1,5,10", value_parser = clap::value_parser!(u32).range(1..))]
    k: Vec<u32>,
    /// Score rankings from a JSON file without loading a model or opening a database.
    #[arg(long, conflicts_with_all = ["path", "db", "postgres", "model_dir", "model_level", "index_model", "query_model"])]
    results: Option<PathBuf>,
    /// Root used when indexing (default: current directory).
    #[arg(long)]
    path: Option<PathBuf>,
    /// SQLite database path (default: .cidx-rust.db under the selected directory).
    #[arg(long, conflicts_with = "postgres")]
    db: Option<PathBuf>,
    /// Use the local PostgreSQL socket configured in CIDX_DATABASE_URL.
    #[arg(long)]
    postgres: bool,
    /// Locate the matching model in an Ollama store or Hugging Face snapshot.
    #[arg(long)]
    model_dir: Option<PathBuf>,
    #[command(flatten)]
    models: crate::model_settings::ModelFlags,
    /// Exit successfully even when coverage is partial or unknown.
    #[arg(long)]
    allow_partial: bool,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
struct Corpus {
    repo: String,
    revision: String,
}

#[derive(Clone, Copy, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
enum Kind {
    Nl,
    Ident,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Query {
    id: String,
    query: String,
    kind: Kind,
    expected_files: BTreeSet<String>,
    rationale: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Dataset {
    corpus: Corpus,
    queries: Vec<Query>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct QueryRun {
    id: String,
    ranked_paths: Vec<String>,
    latency_ms: Option<f64>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Run {
    corpus: Corpus,
    indexed_files: Option<BTreeSet<String>>,
    queries: Vec<QueryRun>,
}

#[derive(Serialize)]
struct AtK {
    hit: f64,
    recall: f64,
}

#[derive(Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
enum Coverage {
    Unknown {
        labeled_files: usize,
    },
    Complete {
        labeled_files: usize,
    },
    Partial {
        labeled_files: usize,
        indexed_labeled_files: usize,
        missing_files: Vec<String>,
    },
}

/// How much of the checkout the index holds. Labeled coverage alone misses an index
/// built from only the labeled files.
#[derive(Serialize)]
struct Inventory {
    indexed_files: Option<usize>,
    eligible_files: Option<usize>,
    unindexed_eligible_files: Vec<String>,
}

#[derive(Serialize)]
struct Latency {
    cold_ms: Option<f64>,
    warm_samples: usize,
    warm_median_ms: Option<f64>,
    warm_p95_ms: Option<f64>,
}

#[derive(Serialize)]
struct Metrics {
    queries: usize,
    at_k: BTreeMap<u32, AtK>,
    mrr_at_10: Option<f64>,
    coverage: Coverage,
    latency: Latency,
}

#[derive(Serialize)]
struct Report<'a> {
    corpus: &'a Corpus,
    checkout_revision: Option<String>,
    index: Inventory,
    overall: Metrics,
    nl: Metrics,
    ident: Metrics,
}

fn read_json<T: DeserializeOwned>(path: &Path) -> Result<T, Box<dyn Error>> {
    let read = || -> Result<T, Box<dyn Error>> {
        Ok(serde_json::from_reader(BufReader::new(File::open(path)?))?)
    };
    read().map_err(|error| io::Error::other(format!("{}: {error}", path.display())).into())
}

fn is_relative_path(path: &str) -> bool {
    path.split('/').all(|part| !matches!(part, "" | "." | ".."))
        && !path.contains(['\\', '\0'])
        && !Path::new(path).is_absolute()
}

fn live_limit(k: &BTreeSet<u32>) -> io::Result<u32> {
    let deepest = k.last().copied().unwrap_or_default();
    if deepest > LIVE_RESULT_LIMIT {
        return Err(io::Error::other(format!(
            "live eval ranks at most {LIVE_RESULT_LIMIT} files per query, so --k cutoffs must be {LIVE_RESULT_LIMIT} or less"
        )));
    }
    Ok(deepest.max(RECIPROCAL_RANK_LIMIT))
}

/// Fails unless the checkout containing `path` is clean and at the dataset's full commit ID.
fn checkout_revision(path: &Path, revision: &str) -> io::Result<String> {
    let head = crate::commits::resolve_commit(path, "HEAD")?.ok_or_else(|| {
        io::Error::other(format!(
            "{} is not in a Git checkout with a commit",
            path.display()
        ))
    })?;
    if head != revision {
        return Err(io::Error::other(format!(
            "{} is checked out at {head}, but the dataset labels {revision}",
            path.display()
        )));
    }
    if !crate::commits::is_clean(path)? {
        return Err(io::Error::other(format!(
            "{} has uncommitted or untracked changes, so it may differ from {revision}",
            path.display()
        )));
    }
    Ok(head)
}

impl Dataset {
    fn validate(&self) -> io::Result<()> {
        if self.corpus.repo.trim().is_empty()
            || !crate::commits::is_object_id(self.corpus.revision.as_bytes())
            || self.queries.is_empty()
        {
            return Err(io::Error::other(
                "dataset requires a corpus and labeled queries",
            ));
        }
        let mut ids = BTreeSet::new();
        for query in &self.queries {
            if query.id.trim().is_empty()
                || !ids.insert(&query.id)
                || query.query.trim().is_empty()
                || query.rationale.trim().is_empty()
                || query.expected_files.is_empty()
                || !query
                    .expected_files
                    .iter()
                    .all(|path| is_relative_path(path))
            {
                return Err(io::Error::other(format!(
                    "invalid dataset query {:?}",
                    query.id
                )));
            }
        }
        Ok(())
    }
}

impl Run {
    fn paired_queries<'a>(
        &'a self,
        dataset: &'a Dataset,
    ) -> io::Result<Vec<(&'a Query, &'a QueryRun)>> {
        if self.corpus != dataset.corpus {
            return Err(io::Error::other(
                "results and dataset identify different corpora",
            ));
        }
        if self
            .indexed_files
            .as_ref()
            .is_some_and(|paths| paths.iter().any(|path| !is_relative_path(path)))
        {
            return Err(io::Error::other(
                "indexed files must be repository-relative paths",
            ));
        }

        let labels: BTreeMap<_, _> = dataset.queries.iter().map(|q| (q.id.as_str(), q)).collect();
        let mut seen = BTreeSet::new();
        let mut pairs = Vec::with_capacity(self.queries.len());
        for result in &self.queries {
            let Some(query) = labels.get(result.id.as_str()) else {
                return Err(io::Error::other(format!(
                    "unexpected result id {:?}",
                    result.id
                )));
            };
            if !seen.insert(result.id.as_str())
                || result
                    .latency_ms
                    .is_some_and(|ms| !ms.is_finite() || ms < 0.0)
                || result.ranked_paths.iter().any(|path| {
                    !is_relative_path(path)
                        || self
                            .indexed_files
                            .as_ref()
                            .is_some_and(|paths| !paths.contains(path))
                })
            {
                return Err(io::Error::other(format!(
                    "invalid result for query {:?}",
                    result.id
                )));
            }
            pairs.push((*query, result));
        }
        if let Some(missing) = labels.keys().find(|id| !seen.contains(*id)) {
            return Err(io::Error::other(format!(
                "missing result for query {missing:?}"
            )));
        }
        Ok(pairs)
    }
}

fn relevant_ranks(query: &Query, result: &QueryRun) -> Vec<usize> {
    let mut seen = BTreeSet::new();
    result
        .ranked_paths
        .iter()
        .filter(|path| seen.insert(*path))
        .enumerate()
        .filter_map(|(index, path)| query.expected_files.contains(path).then_some(index + 1))
        .collect()
}

fn coverage<'a>(
    labeled: impl Iterator<Item = &'a String>,
    indexed_files: Option<&BTreeSet<String>>,
) -> Coverage {
    let labeled: BTreeSet<_> = labeled.collect();
    let labeled_files = labeled.len();
    let Some(indexed) = indexed_files.filter(|_| labeled_files > 0) else {
        return Coverage::Unknown { labeled_files };
    };
    let missing_files: Vec<_> = labeled
        .into_iter()
        .filter(|path| !indexed.contains(*path))
        .cloned()
        .collect();
    if missing_files.is_empty() {
        Coverage::Complete { labeled_files }
    } else {
        Coverage::Partial {
            labeled_files,
            indexed_labeled_files: labeled_files - missing_files.len(),
            missing_files,
        }
    }
}

fn inventory(indexed: Option<&BTreeSet<String>>, eligible: Option<&BTreeSet<String>>) -> Inventory {
    Inventory {
        indexed_files: indexed.map(BTreeSet::len),
        eligible_files: eligible.map(BTreeSet::len),
        unindexed_eligible_files: eligible
            .into_iter()
            .flatten()
            .filter(|path| indexed.is_none_or(|indexed| !indexed.contains(*path)))
            .cloned()
            .collect(),
    }
}

/// Files the indexer would store chunks for, found with the indexer's own walker.
fn eligible_files(root: &Path) -> Result<BTreeSet<String>, Box<dyn Error>> {
    let root = crate::walker::ScanRoot::open(root)?;
    let mut files = BTreeSet::new();
    root.visit(|path, source| {
        // Chunking skips whitespace, so such a file has no rows in a complete index.
        if !source.trim().is_empty() {
            files.insert(path.to_owned());
        }
        Ok(())
    })?;
    root.ensure_current()?;
    Ok(files)
}

fn latency(cold_ms: Option<f64>, warm: impl Iterator<Item = f64>) -> Latency {
    let mut warm: Vec<_> = warm.collect();
    warm.sort_by(f64::total_cmp);
    let n = warm.len();
    let median = (n > 0).then(|| warm[(n - 1) / 2].midpoint(warm[n / 2]));
    let p95 = (n > 0).then(|| warm[(n * 95).div_ceil(100) - 1]);
    Latency {
        cold_ms,
        warm_samples: n,
        warm_median_ms: median,
        warm_p95_ms: p95,
    }
}

fn metrics(
    pairs: &[(&Query, &QueryRun)],
    indexed: Option<&BTreeSet<String>>,
    k: &BTreeSet<u32>,
    kind: Option<Kind>,
) -> Metrics {
    let pairs: Vec<_> = pairs
        .iter()
        .enumerate()
        .filter(|(_, (query, _))| kind.is_none_or(|kind| kind == query.kind))
        .collect();
    let queries = pairs.len();
    let mut at_k: BTreeMap<_, _> = k
        .iter()
        .filter(|_| queries > 0)
        .map(|&k| {
            (
                k,
                AtK {
                    hit: 0.0,
                    recall: 0.0,
                },
            )
        })
        .collect();
    let mut reciprocal_rank = 0.0;
    for (_, (query, result)) in &pairs {
        let ranks = relevant_ranks(query, result);
        for (&k, score) in &mut at_k {
            let relevant = ranks.partition_point(|&rank| rank <= k as usize);
            score.hit += f64::from(relevant > 0) / queries as f64;
            score.recall += (relevant as f64 / query.expected_files.len() as f64) / queries as f64;
        }
        if let Some(&rank) = ranks
            .first()
            .filter(|&&rank| rank <= RECIPROCAL_RANK_LIMIT as usize)
        {
            reciprocal_rank += 1.0 / rank as f64;
        }
    }
    Metrics {
        queries,
        at_k,
        mrr_at_10: (queries > 0).then(|| reciprocal_rank / queries as f64),
        coverage: coverage(
            pairs
                .iter()
                .flat_map(|(_, (query, _))| &query.expected_files),
            indexed,
        ),
        latency: latency(
            pairs
                .first()
                .filter(|(index, _)| *index == 0)
                .and_then(|(_, (_, result))| result.latency_ms),
            pairs
                .iter()
                .filter(|(index, _)| *index > 0)
                .filter_map(|(_, (_, result))| result.latency_ms),
        ),
    }
}

#[cfg(not(feature = "inference"))]
fn search(_: &Dataset, _: EvalArgs, _: u32) -> Result<Run, Box<dyn Error>> {
    Err(io::Error::other("live eval requires a build with --features mlx or inference").into())
}

#[cfg(feature = "inference")]
fn search(dataset: &Dataset, args: EvalArgs, limit: u32) -> Result<Run, Box<dyn Error>> {
    use crate::{
        ranking::EntryKind,
        retrieval::{SearchOptions, SearchScope, SearchSession, validate_query},
    };
    use std::time::Instant;

    let options = SearchOptions {
        limit,
        ..SearchOptions::default()
    };
    options.validate()?;
    for query in &dataset.queries {
        validate_query(&query.query)?;
    }
    let cold_start = Instant::now();
    let models =
        crate::model_settings::ModelSettings::resolve(&args.models, args.model_dir.as_deref())?
            .for_workload(crate::model_settings::Workload::Sustained);
    let scope = SearchScope {
        path: args.path.unwrap_or_else(|| PathBuf::from(".")),
        db: args.db,
        postgres: args.postgres,
        model_dir: args.model_dir,
        models,
    }
    .resolve()?;
    let session = SearchSession::open(&scope)?;
    let mut queries = Vec::with_capacity(dataset.queries.len());
    for query in &dataset.queries {
        let start = if queries.is_empty() {
            cold_start
        } else {
            Instant::now()
        };
        let report = session.search(&scope, &query.query, &options)?;
        let latency_ms = Some(start.elapsed().as_secs_f64() * 1000.0);
        queries.push(QueryRun {
            id: query.id.clone(),
            ranked_paths: report
                .hits
                .into_iter()
                .filter(|hit| hit.kind == EntryKind::File)
                .map(|hit| hit.path)
                .collect(),
            latency_ms,
        });
    }
    Ok(Run {
        corpus: dataset.corpus.clone(),
        indexed_files: Some(session.indexed_files(&scope)?.into_iter().collect()),
        queries,
    })
}

pub(crate) fn run(args: EvalArgs) -> Result<(), Box<dyn Error>> {
    let dataset: Dataset = read_json(&args.dataset)?;
    dataset.validate()?;
    let k: BTreeSet<_> = args.k.iter().copied().collect();
    let allow_partial = args.allow_partial;
    let (run, observed_revision, eligible): (Run, _, _) = match args.results.clone() {
        Some(path) => (read_json(&path)?, None, None),
        None => {
            let limit = live_limit(&k)?;
            let checkout = args.path.clone().unwrap_or_else(|| PathBuf::from("."));
            let revision = checkout_revision(&checkout, &dataset.corpus.revision)?;
            let eligible = eligible_files(&checkout)?;
            (
                search(&dataset, args, limit)?,
                Some(revision),
                Some(eligible),
            )
        }
    };

    let pairs = run.paired_queries(&dataset)?;
    let indexed = run.indexed_files.as_ref();
    let index = inventory(indexed, eligible.as_ref());
    let overall = metrics(&pairs, indexed, &k, None);
    match &overall.coverage {
        Coverage::Unknown { .. } => {
            eprintln!("cidx eval: coverage unknown. Results lack an indexed file inventory.")
        }
        Coverage::Partial {
            labeled_files,
            indexed_labeled_files,
            ..
        } => {
            eprintln!(
                "cidx eval: PARTIAL INDEX. Only {indexed_labeled_files} of {labeled_files} labeled files are indexed."
            );
        }
        Coverage::Complete { .. } => {}
    }
    if let (Some(eligible), [_, ..]) = (index.eligible_files, &*index.unindexed_eligible_files) {
        eprintln!(
            "cidx eval: PARTIAL INDEX. {} of {eligible} eligible checkout files are not indexed.",
            index.unindexed_eligible_files.len()
        );
    }
    let complete = matches!(overall.coverage, Coverage::Complete { .. })
        && index.unindexed_eligible_files.is_empty();
    crate::write_report(&Report {
        corpus: &dataset.corpus,
        checkout_revision: observed_revision,
        index,
        overall,
        nl: metrics(&pairs, indexed, &k, Some(Kind::Nl)),
        ident: metrics(&pairs, indexed, &k, Some(Kind::Ident)),
    })?;
    if complete || allow_partial {
        Ok(())
    } else {
        Err(io::Error::other(
            "scores cover an incomplete index; pass --allow-partial to accept them",
        )
        .into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn query(id: &str, kind: Kind, labeled: &[&str]) -> Query {
        Query {
            id: id.into(),
            query: id.into(),
            kind,
            expected_files: labeled.iter().map(|path| (*path).into()).collect(),
            rationale: "fixture".into(),
        }
    }

    fn result(id: &str, paths: &[&str], latency_ms: f64) -> QueryRun {
        QueryRun {
            id: id.into(),
            ranked_paths: paths.iter().map(|path| (*path).into()).collect(),
            latency_ms: Some(latency_ms),
        }
    }

    const FIXTURE_REVISION: &str = "1234567890abcdef1234567890abcdef12345678";

    fn fixture() -> (serde_json::Value, serde_json::Value) {
        let corpus = serde_json::json!({"repo": "fixture", "revision": FIXTURE_REVISION});
        (
            serde_json::json!({
                "corpus": corpus,
                "queries": [
                    {"id": "a", "query": "edit a file", "kind": "nl", "expected_files": ["a.rs"], "rationale": "fixture"},
                    {"id": "b", "query": "EditFile", "kind": "ident", "expected_files": ["b.rs"], "rationale": "fixture"}
                ]
            }),
            serde_json::json!({
                "corpus": corpus,
                "indexed_files": ["a.rs", "b.rs"],
                "queries": [
                    {"id": "a", "ranked_paths": ["a.rs"], "latency_ms": 1.5},
                    {"id": "b", "ranked_paths": ["b.rs"]}
                ]
            }),
        )
    }

    #[test]
    fn rejects_fields_outside_the_documented_formats() {
        let (dataset, run) = fixture();
        let cases: [(&str, &str, bool); 5] = [
            ("/extra", "dataset", true),
            ("/corpus/extra", "dataset corpus", true),
            ("/queries/0/extra", "dataset query", true),
            ("/extra", "results", false),
            ("/queries/0/extra", "results query", false),
        ];
        for (pointer, case, in_dataset) in cases {
            let (mut dataset, mut run) = (dataset.clone(), run.clone());
            let target = if in_dataset { &mut dataset } else { &mut run };
            let (parent, field) = pointer.rsplit_once('/').unwrap();
            target.pointer_mut(parent).unwrap()[field] = true.into();
            let error = if in_dataset {
                serde_json::from_value::<Dataset>(dataset).err()
            } else {
                serde_json::from_value::<Run>(run).err()
            };
            assert!(
                error.is_some_and(|e| e.to_string().contains("unknown field `extra`")),
                "{case}"
            );
        }
    }

    #[test]
    fn rejects_invalid_datasets_and_results() {
        type Case = (&'static str, fn(&mut Dataset, &mut Run), &'static str);
        let cases: &[Case] = &[
            ("valid", |_, _| {}, ""),
            (
                "empty repo",
                |d, _| d.corpus.repo.clear(),
                "requires a corpus",
            ),
            (
                "ref name revision",
                |d, _| d.corpus.revision = "main".into(),
                "requires a corpus",
            ),
            (
                "abbreviated revision",
                |d, _| d.corpus.revision.truncate(12),
                "requires a corpus",
            ),
            (
                "uppercase revision",
                |d, _| d.corpus.revision.make_ascii_uppercase(),
                "requires a corpus",
            ),
            ("no queries", |d, _| d.queries.clear(), "requires a corpus"),
            (
                "duplicate id",
                |d, _| d.queries[1].id = "a".into(),
                "invalid dataset query",
            ),
            (
                "no labels",
                |d, _| d.queries[0].expected_files.clear(),
                "invalid dataset query",
            ),
            (
                "parent label",
                |d, _| {
                    d.queries[0].expected_files.insert("../a.rs".into());
                },
                "invalid dataset query",
            ),
            (
                "absolute label",
                |d, _| {
                    d.queries[0].expected_files.insert("/a.rs".into());
                },
                "invalid dataset query",
            ),
            (
                "corpus mismatch",
                |_, r| r.corpus.revision = "7".repeat(40),
                "different corpora",
            ),
            (
                "absolute inventory",
                |_, r| r.indexed_files = Some(BTreeSet::from(["/a.rs".into()])),
                "repository-relative",
            ),
            (
                "unknown id",
                |_, r| r.queries[1].id = "c".into(),
                "unexpected result id",
            ),
            (
                "duplicate result",
                |_, r| r.queries[1].id = "a".into(),
                "invalid result for query \"a\"",
            ),
            (
                "missing result",
                |_, r| {
                    r.queries.pop();
                },
                "missing result for query \"b\"",
            ),
            (
                "unindexed path",
                |_, r| r.queries[0].ranked_paths.push("c.rs".into()),
                "invalid result",
            ),
            (
                "dot path",
                |_, r| r.queries[0].ranked_paths.push("./a.rs".into()),
                "invalid result",
            ),
            (
                "nan latency",
                |_, r| r.queries[0].latency_ms = Some(f64::NAN),
                "invalid result",
            ),
            (
                "infinite latency",
                |_, r| r.queries[0].latency_ms = Some(f64::INFINITY),
                "invalid result",
            ),
            (
                "negative latency",
                |_, r| r.queries[0].latency_ms = Some(-1.0),
                "invalid result",
            ),
        ];
        for (case, mutate, expected) in cases {
            let (dataset, run) = fixture();
            let mut dataset: Dataset = serde_json::from_value(dataset).unwrap();
            let mut run: Run = serde_json::from_value(run).unwrap();
            mutate(&mut dataset, &mut run);
            let outcome = dataset
                .validate()
                .and_then(|()| run.paired_queries(&dataset).map(drop));
            match outcome {
                Ok(()) => assert!(expected.is_empty(), "{case} passed"),
                Err(error) => assert!(
                    !expected.is_empty() && error.to_string().contains(expected),
                    "{case}: {error}"
                ),
            }
        }
    }

    #[test]
    fn scores_first_occurrences_against_all_labels() {
        let nl = query("nl", Kind::Nl, &["a.rs", "b.rs"]);
        let ident = query("ident", Kind::Ident, &["b.rs"]);
        let first = result("nl", &["other.rs", "other.rs", "a.rs"], 40.0);
        let second = result("ident", &["b.rs"], 10.0);
        let pairs = [(&nl, &first), (&ident, &second)];
        let k = BTreeSet::from([1, 2, 10]);
        let indexed = BTreeSet::from(["a.rs".into(), "other.rs".into()]);
        let summary = metrics(&pairs, Some(&indexed), &k, None);
        assert_eq!(summary.at_k[&1].hit, 0.5);
        assert_eq!(summary.at_k[&1].recall, 0.5);
        assert_eq!(summary.at_k[&2].hit, 1.0);
        assert_eq!(summary.at_k[&2].recall, 0.75);
        assert_eq!(summary.mrr_at_10, Some(0.75));
        assert_eq!(summary.latency.cold_ms, Some(40.0));
        assert!(matches!(
            summary.coverage,
            Coverage::Partial {
                labeled_files: 2,
                indexed_labeled_files: 1,
                ..
            }
        ));
        let ident_summary = metrics(&pairs, Some(&indexed), &k, Some(Kind::Ident));
        assert_eq!(ident_summary.at_k[&1].hit, 1.0);
        assert_eq!(ident_summary.latency.cold_ms, None);
        assert_eq!(ident_summary.latency.warm_median_ms, Some(10.0));
        let empty = metrics(&pairs[..1], Some(&indexed), &k, Some(Kind::Ident));
        assert!(matches!(
            empty.coverage,
            Coverage::Unknown { labeled_files: 0 }
        ));
    }

    #[test]
    fn inventory_lists_eligible_files_missing_from_the_index() {
        let indexed = BTreeSet::from(["a.rs".into(), "stale.rs".into()]);
        let eligible = BTreeSet::from(["a.rs".into(), "b.rs".into()]);
        let live = inventory(Some(&indexed), Some(&eligible));
        assert_eq!(
            (live.indexed_files, live.eligible_files),
            (Some(2), Some(2))
        );
        assert_eq!(live.unindexed_eligible_files, ["b.rs"]);
        let offline = inventory(Some(&indexed), None);
        assert!(offline.eligible_files.is_none() && offline.unindexed_eligible_files.is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn eligible_files_follow_the_index_walker() {
        let root = tempfile::tempdir().unwrap();
        std::fs::write(root.path().join("a.rs"), "fn a() {}").unwrap();
        std::fs::write(root.path().join("blank.rs"), " \n").unwrap();
        std::fs::write(root.path().join("ignored.rs"), "fn ignored() {}").unwrap();
        std::fs::write(root.path().join(".gitignore"), "ignored.rs\n").unwrap();
        let files = eligible_files(root.path()).unwrap();
        assert_eq!(files, BTreeSet::from(["a.rs".into()]));
    }

    #[test]
    fn mrr_stops_at_ten_even_when_a_later_cutoff_hits() {
        let query = query("nl", Kind::Nl, &["a.rs"]);
        let result = QueryRun {
            id: query.id.clone(),
            ranked_paths: (0..10)
                .map(|i| format!("{i}.rs"))
                .chain(["a.rs".into()])
                .collect(),
            latency_ms: None,
        };
        let summary = metrics(&[(&query, &result)], None, &BTreeSet::from([10, 11]), None);
        assert_eq!(summary.at_k[&10].recall, 0.0);
        assert_eq!(summary.at_k[&11].recall, 1.0);
        assert_eq!(summary.mrr_at_10, Some(0.0));
    }

    #[test]
    fn live_search_depth_covers_mrr_and_stops_at_the_search_limit() {
        assert_eq!(live_limit(&BTreeSet::from([1, 5])).unwrap(), 10);
        assert_eq!(live_limit(&BTreeSet::from([1, 50])).unwrap(), 50);
        let error = live_limit(&BTreeSet::from([1, 51])).unwrap_err();
        assert!(error.to_string().contains("--k cutoffs must be 50 or less"));
    }

    #[test]
    fn warm_latency_uses_even_median_and_nearest_rank_p95() {
        let summary = latency(None, (1..=20).map(f64::from));
        assert_eq!(summary.warm_median_ms, Some(10.5));
        assert_eq!(summary.warm_p95_ms, Some(19.0));
    }

    fn shipped_dataset() -> Dataset {
        serde_json::from_str(include_str!("../eval/codeindex-0732641.json")).unwrap()
    }

    #[test]
    fn shipped_dataset_is_valid() {
        let dataset = shipped_dataset();
        dataset.validate().unwrap();
        let count = |kind| dataset.queries.iter().filter(|q| q.kind == kind).count();
        assert!(count(Kind::Nl) >= 16);
        assert!(count(Kind::Ident) >= 8);
        assert_eq!(
            dataset.corpus.revision,
            "0732641983aad6ee98d2b364e823ac2a86e4a6df"
        );
    }

    #[test]
    #[ignore = "needs CIDX_EVAL_CORPUS set to a clone of the labeled corpus"]
    fn shipped_labels_exist_in_the_corpus_clone() {
        use std::process::Command;

        let corpus = PathBuf::from(
            std::env::var_os("CIDX_EVAL_CORPUS")
                .expect("CIDX_EVAL_CORPUS should name a clone of the labeled corpus"),
        );
        let dataset = shipped_dataset();
        let commit = crate::commits::resolve_commit(&corpus, &dataset.corpus.revision)
            .unwrap()
            .expect("the corpus clone should contain the labeled revision");
        let output = Command::new("git")
            .arg("-C")
            .arg(&corpus)
            .args(["ls-tree", "-r", "-z", "--name-only", &commit])
            .env_remove("GIT_DIR")
            .env_remove("GIT_WORK_TREE")
            .env_remove("GIT_INDEX_FILE")
            .env_remove("GIT_OBJECT_DIRECTORY")
            .env_remove("GIT_ALTERNATE_OBJECT_DIRECTORIES")
            .env_remove("GIT_COMMON_DIR")
            .output()
            .unwrap();
        assert!(output.status.success());
        let tree: BTreeSet<_> = output
            .stdout
            .split(|&byte| byte == 0)
            .map(String::from_utf8_lossy)
            .collect();
        let missing: Vec<_> = dataset
            .queries
            .iter()
            .flat_map(|q| &q.expected_files)
            .filter(|path| !tree.contains(path.as_str()))
            .collect();
        assert!(missing.is_empty(), "missing corpus paths {missing:?}");
    }
}
