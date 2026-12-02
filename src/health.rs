//! Index status, health policies and environment checks. None of these load a model; callers
//! that can load one pass the model check in.

use std::{error::Error, fmt::Write};

use serde::Serialize;

use crate::{
    commits,
    freshness::{self, Change, LiveTree},
    location::Location,
    storage::{self, IndexState, SCHEMA_VERSION, StoredCoverage, StoredIdentity},
    timestamp,
};

/// Paths listed in a status report before it reports the rest only as counts.
const MAX_LISTED_PATHS: usize = 50;

#[derive(Clone, Copy, Debug, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Condition {
    NotIndexed,
    ReindexRequired,
    Partial,
    Stale,
    Current,
}

#[derive(Serialize)]
pub(crate) struct Counts {
    /// Files with recorded state, including files that produced no chunks.
    pub(crate) files: u64,
    pub(crate) chunks: u64,
    pub(crate) commits: u64,
    pub(crate) edges: storage::EdgeCounts,
    /// Directories with a stored summary.
    pub(crate) directories: u64,
}

#[derive(Serialize)]
pub(crate) struct CoverageView {
    pub(crate) revision: Option<String>,
    pub(crate) rules_sha256: String,
    pub(crate) eligible_files: u64,
    pub(crate) indexed_files: u64,
    pub(crate) indexed_at: Option<String>,
    pub(crate) updated_at: Option<String>,
    pub(crate) max_tokens: Option<u64>,
    pub(crate) chunker_version: Option<i64>,
}

impl CoverageView {
    fn of(coverage: &StoredCoverage) -> Self {
        Self {
            revision: coverage.revision.clone(),
            rules_sha256: coverage.rules_sha256.clone(),
            eligible_files: coverage.eligible_files,
            indexed_files: coverage.indexed_files,
            indexed_at: coverage.indexed_at.map(timestamp::format_iso),
            updated_at: coverage.updated_at.map(timestamp::format_iso),
            max_tokens: coverage.max_tokens,
            chunker_version: coverage.chunker_version,
        }
    }
}

#[derive(Serialize)]
pub(crate) struct PathChange {
    pub(crate) path: String,
    pub(crate) change: Change,
}

#[derive(Serialize)]
pub(crate) struct WorkingTree {
    pub(crate) eligible_files: usize,
    pub(crate) rules_sha256: String,
    pub(crate) rules_changed: bool,
    pub(crate) changed: usize,
    pub(crate) added: usize,
    pub(crate) removed: usize,
    pub(crate) paths: Vec<PathChange>,
    pub(crate) paths_truncated: bool,
}

impl WorkingTree {
    pub(crate) fn differing(&self) -> usize {
        self.changed + self.added + self.removed
    }
}

#[derive(Serialize)]
pub(crate) struct StatusReport {
    pub(crate) root: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) repo: Option<String>,
    pub(crate) backend: &'static str,
    /// The stored schema version, absent when no index exists.
    pub(crate) schema_version: Option<i32>,
    pub(crate) current_schema_version: i32,
    pub(crate) state: Condition,
    pub(crate) reason: String,
    pub(crate) model: Option<StoredIdentity>,
    pub(crate) keyword_search: bool,
    /// Every file's import, call and inheritance edges are stored.
    pub(crate) graph: bool,
    /// The last write stored directory summaries for `cidx intent` and `cidx drift`.
    pub(crate) summaries: bool,
    pub(crate) counts: Option<Counts>,
    pub(crate) coverage: Option<CoverageView>,
    pub(crate) head: Option<String>,
    pub(crate) revision_matches_head: Option<bool>,
    pub(crate) working_tree: Option<WorkingTree>,
}

pub(crate) fn manifest(location: &Location) -> Result<serde_json::Value, Box<dyn Error>> {
    use crate::walker::SkipReason;

    let snapshot = storage::read_state(location.target(), &location.key)?
        .and_then(|state| state.snapshot)
        .ok_or_else(|| {
            std::io::Error::other("no snapshot for the selected directory. Run cidx index first")
        })?;
    let live = LiveTree::walk(&location.root)?;
    location.root.ensure_current()?;
    let indexed = snapshot.files.keys().collect::<Vec<_>>();
    let mut skipped = Vec::new();
    let mut secret_flags = Vec::new();
    for file in live.report.skipped {
        match &file.reason {
            SkipReason::CredentialFilename => {
                secret_flags.push(
                    serde_json::json!({ "path": file.path, "reason": "credential_filename" }),
                );
            }
            SkipReason::CredentialContent { rules } => {
                secret_flags.push(serde_json::json!({ "path": file.path, "patterns": rules }));
            }
            _ => {}
        }
        skipped.push((file.path.clone(), serde_json::to_value(file)?));
    }
    skipped.extend(
        live.files
            .keys()
            .filter(|path| !snapshot.files.contains_key(*path))
            .map(|path| {
                (
                    path.clone(),
                    serde_json::json!({ "path": path, "reason": "not_indexed" }),
                )
            }),
    );
    skipped.sort_unstable_by(|left, right| left.0.cmp(&right.0));
    Ok(serde_json::json!({
        "root": location.key,
        "store": location.target().backend(),
        "indexed": {
            "files": { "count": indexed.len(), "paths": indexed },
            "directories": snapshot.directories,
            "commits": snapshot.commits.len(),
        },
        "skipped": skipped.into_iter().map(|(_, file)| file).collect::<Vec<_>>(),
        "secret_flags": secret_flags,
    }))
}

/// Reads the snapshot, HEAD and the working tree, then compares them.
pub(crate) fn status(location: &Location) -> Result<StatusReport, Box<dyn Error>> {
    let state = storage::read_state(location.target(), &location.key)?;
    let head = commits::head_pinned(&location.root)?;
    let live = LiveTree::walk(&location.root)?;
    let mut report = assess(
        &location.key,
        location.target().backend(),
        state.as_ref(),
        head,
        &live,
    );
    report.repo = storage::registry::project_repositories(location.target())?
        .into_iter()
        .find(|entry| entry.repository.root == location.key)
        .map(|entry| entry.repository.name);
    Ok(report)
}

fn working_tree(
    snapshot: &storage::SnapshotState,
    coverage: &StoredCoverage,
    live: &LiveTree,
) -> WorkingTree {
    let drift = freshness::drift(&snapshot.files, &live.files);
    let rules_sha256 = live.report.rules().sha256();
    WorkingTree {
        eligible_files: live.report.eligible_files(),
        rules_changed: rules_sha256 != coverage.rules_sha256,
        rules_sha256,
        changed: drift.count(Change::Changed),
        added: drift.count(Change::Added),
        removed: drift.count(Change::Removed),
        paths_truncated: drift.changes.len() > MAX_LISTED_PATHS,
        paths: drift
            .changes
            .into_iter()
            .take(MAX_LISTED_PATHS)
            .map(|(path, change)| PathChange { path, change })
            .collect(),
    }
}

/// Classifies one snapshot against the working tree.
pub(crate) fn assess(
    root: &str,
    backend: &'static str,
    state: Option<&IndexState>,
    head: Option<String>,
    live: &LiveTree,
) -> StatusReport {
    let snapshot = state.and_then(|state| state.snapshot.as_ref());
    let coverage = snapshot.and_then(|snapshot| snapshot.coverage.as_ref());
    let working_tree = snapshot
        .zip(coverage)
        .map(|(snapshot, coverage)| working_tree(snapshot, coverage, live));
    let (condition, reason) = match (snapshot, coverage, &working_tree) {
        (None, _, _) => (
            Condition::NotIndexed,
            "no snapshot for this directory. Run cidx index".to_owned(),
        ),
        (Some(snapshot), _, _) if !snapshot.vectors => (
            Condition::ReindexRequired,
            "embeddings were redacted from the snapshot. Run cidx index".to_owned(),
        ),
        (Some(snapshot), _, _) if !snapshot.lexical => (
            Condition::ReindexRequired,
            "the snapshot predates keyword search. Run cidx index".to_owned(),
        ),
        (Some(_), None, _) | (Some(_), _, None) => (
            Condition::ReindexRequired,
            "the snapshot predates file tracking. Run cidx index".to_owned(),
        ),
        (Some(_), Some(coverage), _)
            if coverage.max_tokens.is_none()
                || coverage.chunker_version != Some(crate::chunks::CHUNKER_VERSION) =>
        {
            (
                Condition::ReindexRequired,
                "the snapshot was chunked by a different cidx version. Run cidx index".to_owned(),
            )
        }
        (Some(snapshot), Some(coverage), Some(tree)) => {
            let stored = snapshot.files.len() as u64;
            if snapshot.chunks != snapshot.file_chunks {
                (
                    Condition::Partial,
                    format!(
                        "the index holds {} chunk rows but its file state records {}. Run cidx index",
                        snapshot.chunks, snapshot.file_chunks
                    ),
                )
            } else if stored != coverage.indexed_files
                || stored != coverage.eligible_files
                || snapshot.chunk_files > stored
            {
                (
                    Condition::Partial,
                    format!(
                        "the index holds {stored} of {} eligible files. Run cidx index",
                        coverage.eligible_files
                    ),
                )
            } else if tree.rules_changed || tree.differing() > 0 {
                let rules = if tree.rules_changed {
                    "the ignore rules changed and "
                } else {
                    ""
                };
                (
                    Condition::Stale,
                    format!(
                        "{rules}{} files differ from the working tree ({} changed, {} added, {} removed). Run cidx update",
                        tree.differing(),
                        tree.changed,
                        tree.added,
                        tree.removed
                    ),
                )
            } else {
                (
                    Condition::Current,
                    format!("the index matches all {stored} eligible files"),
                )
            }
        }
    };
    StatusReport {
        root: root.to_owned(),
        repo: None,
        backend,
        schema_version: state.map(|state| state.schema_version),
        current_schema_version: SCHEMA_VERSION,
        state: condition,
        reason,
        model: snapshot.map(|snapshot| snapshot.identity.clone()),
        keyword_search: snapshot.is_some_and(|snapshot| snapshot.lexical),
        graph: snapshot.is_some_and(|snapshot| snapshot.graph),
        summaries: snapshot.is_some_and(|snapshot| snapshot.summaries),
        counts: snapshot.map(|snapshot| Counts {
            files: snapshot.files.len() as u64,
            chunks: snapshot.chunks,
            commits: snapshot.commits.len() as u64,
            edges: snapshot.edges.clone(),
            directories: snapshot.directories,
        }),
        coverage: coverage.map(CoverageView::of),
        revision_matches_head: coverage.map(|coverage| coverage.revision == head),
        head,
        working_tree,
    }
}

impl StatusReport {
    pub(crate) fn text(&self) -> String {
        let mut output = String::new();
        let _ = writeln!(output, "Repository: {}", self.root);
        if let Some(repo) = &self.repo {
            let _ = writeln!(output, "Registered name: {repo}");
        }
        let schema = self.schema_version.map_or_else(
            || "no index".to_owned(),
            |version| format!("schema {version}"),
        );
        let _ = writeln!(output, "Index: {} ({schema})", self.backend);
        let _ = writeln!(output, "State: {:?}: {}", self.state, self.reason);
        if let Some(model) = &self.model {
            let _ = writeln!(
                output,
                "Model: {} {} ({} dimensions)",
                model.backend, model.fingerprint, model.dimensions
            );
        }
        if let Some(counts) = &self.counts {
            let _ = writeln!(
                output,
                "Stored: {} files, {} chunks, {} commits",
                counts.files, counts.chunks, counts.commits
            );
            let edges = &counts.edges;
            if self.graph {
                let _ = writeln!(
                    output,
                    "Graph: {} edges ({} import, {} call, {} inherits; {} structural, {} name-only, {} unresolved)",
                    edges.total(),
                    edges.imports,
                    edges.calls,
                    edges.inherits,
                    edges.structural,
                    edges.name_only,
                    edges.unresolved
                );
            } else {
                let _ = writeln!(
                    output,
                    "Graph: incomplete, {} edges stored. Search runs without graph ranks; run cidx update or cidx index to record every file's references",
                    edges.total()
                );
            }
            if self.summaries {
                let _ = writeln!(output, "Summaries: {} directories", counts.directories);
            } else {
                let _ = writeln!(
                    output,
                    "Summaries: none. Run cidx update or cidx index to build directory summaries from the stored files"
                );
            }
        }
        if let Some(coverage) = &self.coverage {
            let _ = writeln!(
                output,
                "Coverage: {} of {} eligible files at {}",
                coverage.indexed_files,
                coverage.eligible_files,
                coverage.revision.as_deref().unwrap_or("no commit")
            );
            let _ = writeln!(
                output,
                "Indexed: {}  Updated: {}",
                coverage.indexed_at.as_deref().unwrap_or("unknown"),
                coverage.updated_at.as_deref().unwrap_or("unknown")
            );
        }
        if let Some(matches) = self.revision_matches_head {
            let _ = writeln!(
                output,
                "HEAD: {}{}",
                self.head.as_deref().unwrap_or("none"),
                if matches {
                    ""
                } else {
                    " (differs from the revision the index last fully matched)"
                }
            );
        }
        if let Some(tree) = &self.working_tree {
            let _ = writeln!(
                output,
                "Working tree: {} eligible, {} changed, {} added, {} removed{}",
                tree.eligible_files,
                tree.changed,
                tree.added,
                tree.removed,
                if tree.rules_changed {
                    ", ignore rules changed"
                } else {
                    ""
                }
            );
            for change in &tree.paths {
                let _ = writeln!(output, "  {:?} {}", change.change, change.path);
            }
            if tree.paths_truncated {
                let _ = writeln!(output, "  ...");
            }
        }
        output
    }
}

#[derive(Clone, Copy, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Severity {
    Error,
    Warning,
}

#[derive(Clone, Copy, Debug, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Outcome {
    Pass,
    Fail,
    /// An earlier policy failed or the check could not run here.
    Skip,
}

#[derive(Serialize)]
pub(crate) struct PolicyResult {
    pub(crate) policy: &'static str,
    pub(crate) severity: Severity,
    pub(crate) outcome: Outcome,
    pub(crate) message: String,
}

#[derive(Serialize)]
pub(crate) struct CheckReport {
    pub(crate) root: String,
    pub(crate) passed: bool,
    pub(crate) results: Vec<PolicyResult>,
    pub(crate) checked_at: String,
}

/// Whether the model that would read the index matches the stored one.
#[cfg_attr(
    not(any(feature = "inference", test)),
    expect(
        dead_code,
        reason = "builds without inference cannot load a model to compare"
    )
)]
pub(crate) enum ModelCheck {
    Matched,
    Mismatched(String),
    /// The model could not be loaded.
    Unavailable(String),
    /// The index model could not be loaded, but a separate query model can search the index.
    QueryOnly(String),
    Skipped(&'static str),
}

#[cfg(feature = "inference")]
impl ModelCheck {
    /// Requires the index model to match the stored identity, and a separate query model to be
    /// one that can search it. When only a separate query model loads, reports whether it can
    /// search the index, so a host that only searches still learns that.
    pub(crate) fn compare(
        stored: &StoredIdentity,
        index: Result<&storage::IndexIdentity, String>,
        query: Option<Result<&storage::IndexIdentity, String>>,
        describe: impl Fn(&(dyn Error + 'static)) -> String,
    ) -> Self {
        let mismatched = |error: Box<dyn Error>| Self::Mismatched(describe(error.as_ref()));
        match (index, query) {
            (Ok(index), query) => {
                let query = match query.transpose() {
                    Ok(query) => query,
                    Err(error) => return Self::Unavailable(error),
                };
                index
                    .require_stored(stored)
                    .and_then(|()| query.map_or(Ok(()), |query| query.require_query_stored(stored)))
                    .map_or_else(mismatched, |()| Self::Matched)
            }
            (Err(unavailable), Some(Ok(query))) => query.require_query_stored(stored).map_or_else(
                mismatched,
                |()| {
                    Self::QueryOnly(format!(
                        "the query model can search the index, but this host cannot update it: {unavailable}"
                    ))
                },
            ),
            (Err(error), _) => Self::Unavailable(error),
        }
    }
}

pub(crate) struct CheckOptions {
    /// Differing working-tree files tolerated before the freshness policy fails. Without a
    /// limit, freshness only warns, since uncommitted edits are normal between updates.
    pub(crate) max_stale_files: Option<usize>,
}

/// Applies the health policies to a status report.
pub(crate) fn evaluate(
    status: &StatusReport,
    model: &ModelCheck,
    options: &CheckOptions,
    checked_at: i64,
) -> CheckReport {
    let result = |policy, severity, outcome, message: String| PolicyResult {
        policy,
        severity,
        outcome,
        message,
    };
    let fails = |failed: bool| if failed { Outcome::Fail } else { Outcome::Pass };
    let indexed = status.state != Condition::NotIndexed;
    let usable = indexed && status.state != Condition::ReindexRequired;
    let skipped = |policy| {
        result(
            policy,
            Severity::Error,
            Outcome::Skip,
            "not checked because the index needs cidx index first".to_owned(),
        )
    };
    let mut results = vec![
        result(
            "indexed",
            Severity::Error,
            fails(!indexed),
            if indexed {
                "a snapshot exists for this directory".to_owned()
            } else {
                status.reason.clone()
            },
        ),
        result(
            "reindex",
            Severity::Error,
            if indexed {
                fails(!usable)
            } else {
                Outcome::Skip
            },
            if usable || !indexed {
                "the snapshot has keyword search and file tracking".to_owned()
            } else {
                status.reason.clone()
            },
        ),
    ];
    match (&status.coverage, &status.working_tree, &status.counts) {
        (Some(coverage), Some(tree), Some(counts)) if usable => {
            let partial = status.state == Condition::Partial;
            results.push(result(
                "coverage",
                Severity::Error,
                fails(partial),
                format!(
                    "the index holds {} of {} eligible files",
                    counts.files, coverage.eligible_files
                ),
            ));
            let (severity, allowed) = match options.max_stale_files {
                Some(limit) => (Severity::Error, limit),
                None => (Severity::Warning, 0),
            };
            let stale = tree.rules_changed || tree.differing() > allowed;
            results.push(result(
                "freshness",
                severity,
                fails(stale),
                format!(
                    "{} of {} eligible files differ from the index ({} changed, {} added, {} removed; {}){}",
                    tree.differing(),
                    tree.eligible_files,
                    tree.changed,
                    tree.added,
                    tree.removed,
                    options.max_stale_files.map_or_else(
                        || "pass --max-stale-files to fail on drift".to_owned(),
                        |limit| format!("at most {limit} allowed")
                    ),
                    if tree.rules_changed { " and the ignore rules changed" } else { "" }
                ),
            ));
            let current = status.revision_matches_head == Some(true);
            results.push(result(
                "summaries",
                Severity::Warning,
                fails(!status.summaries),
                if status.summaries {
                    format!("{} directories have a summary", counts.directories)
                } else {
                    "the snapshot has no directory summaries. Run cidx update to build them from the stored files".to_owned()
                },
            ));
            results.push(result(
                "revision",
                Severity::Warning,
                fails(!current),
                if current {
                    "the index last matched every eligible file at HEAD".to_owned()
                } else {
                    format!(
                        "the index last matched every eligible file at {} and HEAD is {}",
                        coverage.revision.as_deref().unwrap_or("no commit"),
                        status.head.as_deref().unwrap_or("no commit")
                    )
                },
            ));
        }
        _ => results.extend(["coverage", "freshness"].map(skipped)),
    }
    results.push(match model {
        ModelCheck::Matched => result(
            "model",
            Severity::Error,
            Outcome::Pass,
            "the loaded model matches the index".to_owned(),
        ),
        ModelCheck::Mismatched(message) | ModelCheck::Unavailable(message) => {
            result("model", Severity::Error, Outcome::Fail, message.clone())
        }
        ModelCheck::QueryOnly(message) => {
            result("model", Severity::Warning, Outcome::Fail, message.clone())
        }
        ModelCheck::Skipped(reason) => result(
            "model",
            Severity::Warning,
            Outcome::Skip,
            (*reason).to_owned(),
        ),
    });
    let passed = !results.iter().any(|result| {
        matches!(result.severity, Severity::Error) && result.outcome == Outcome::Fail
    });
    CheckReport {
        root: status.root.clone(),
        passed,
        results,
        checked_at: timestamp::format_iso(checked_at),
    }
}

impl CheckReport {
    pub(crate) fn text(&self) -> String {
        let mut output = String::new();
        for result in &self.results {
            let mark = match (result.outcome, result.severity) {
                (Outcome::Pass, _) => "[ok]",
                (Outcome::Skip, _) => "[--]",
                (Outcome::Fail, Severity::Error) => "[!!]",
                (Outcome::Fail, Severity::Warning) => "[warn]",
            };
            let _ = writeln!(output, "{mark} {}: {}", result.policy, result.message);
        }
        let _ = writeln!(
            output,
            "{}",
            if self.passed {
                "All required policies passed."
            } else {
                "Some required policies failed."
            }
        );
        output
    }
}

/// A cheap summary that reads only stored state.
#[derive(Serialize)]
pub(crate) struct HealthReport {
    pub(crate) backend: &'static str,
    pub(crate) connection_ok: bool,
    pub(crate) schema_version: Option<i32>,
    pub(crate) current_schema_version: i32,
    pub(crate) indexed: bool,
    pub(crate) files: u64,
    pub(crate) chunks: u64,
    pub(crate) commits: u64,
    /// Stored graph edges, 0 when the snapshot has no graph.
    pub(crate) edges: u64,
    /// Directories with a stored summary.
    pub(crate) directories: u64,
    pub(crate) last_indexed_at: Option<String>,
    pub(crate) last_updated_at: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) error: Option<String>,
}

pub(crate) fn health(location: &Location) -> HealthReport {
    let backend = location.target().backend();
    let empty = |connection_ok, error| HealthReport {
        backend,
        connection_ok,
        schema_version: None,
        current_schema_version: SCHEMA_VERSION,
        indexed: false,
        files: 0,
        chunks: 0,
        commits: 0,
        edges: 0,
        directories: 0,
        last_indexed_at: None,
        last_updated_at: None,
        error,
    };
    let state = match storage::read_state(location.target(), &location.key) {
        Ok(Some(state)) => state,
        Ok(None) => return empty(true, None),
        Err(error) => return empty(false, Some(error.to_string())),
    };
    let snapshot = state.snapshot.as_ref();
    let coverage = snapshot.and_then(|snapshot| snapshot.coverage.as_ref());
    HealthReport {
        schema_version: Some(state.schema_version),
        indexed: snapshot.is_some(),
        files: snapshot.map_or(0, |snapshot| {
            snapshot.chunk_files.max(snapshot.files.len() as u64)
        }),
        chunks: snapshot.map_or(0, |snapshot| snapshot.chunks),
        commits: snapshot.map_or(0, |snapshot| snapshot.commits.len() as u64),
        edges: snapshot.map_or(0, |snapshot| snapshot.edges.total()),
        directories: snapshot.map_or(0, |snapshot| snapshot.directories),
        last_indexed_at: coverage
            .and_then(|coverage| coverage.indexed_at)
            .map(timestamp::format_iso),
        last_updated_at: coverage
            .and_then(|coverage| coverage.updated_at)
            .map(timestamp::format_iso),
        ..empty(true, None)
    }
}

#[cfg(any(feature = "inference", test))]
#[derive(Serialize)]
pub(crate) struct ChangedFile {
    pub(crate) path: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) repo: Option<String>,
    pub(crate) in_project: bool,
    #[cfg(feature = "inference")]
    #[serde(skip)]
    pub(crate) at: i64,
    pub(crate) indexed_at: String,
}

#[cfg(any(feature = "inference", test))]
#[derive(Serialize)]
pub(crate) struct ChangedReport {
    #[cfg(feature = "inference")]
    #[serde(skip)]
    pub(crate) identity: Option<StoredIdentity>,
    pub(crate) since: String,
    pub(crate) files: Vec<ChangedFile>,
    pub(crate) truncated: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) scope_note: Option<&'static str>,
    /// The summary of each directory that holds a listed file, when requested.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) summaries: Option<std::collections::BTreeMap<String, String>>,
}

#[cfg(any(feature = "inference", test))]
impl ChangedReport {
    pub(crate) fn text(&self) -> String {
        let mut output = String::new();
        for file in &self.files {
            let repo = file
                .repo
                .as_ref()
                .filter(|_| !file.in_project)
                .map(|repo| format!("{repo}:"))
                .unwrap_or_default();
            let _ = writeln!(output, "{repo}{}  {}", file.path, file.indexed_at);
        }
        for (directory, summary) in self.summaries.iter().flatten() {
            let _ = writeln!(output, "[summary] {directory}: {summary}");
        }
        if self.truncated {
            let _ = writeln!(output, "(more files omitted; raise --top-n)");
        }
        output
    }
}

#[cfg(any(feature = "inference", test))]
/// Files whose current content was first indexed at or after `since`, newest first, read
/// without a model.
pub(crate) fn changed(
    target: storage::Target<'_>,
    root: &str,
    since: i64,
    limit: usize,
    include_summary: bool,
) -> Result<ChangedReport, Box<dyn Error>> {
    use crate::retrieval::SearchFailure;

    let snapshot = storage::read_state(target, root)?
        .and_then(|state| state.snapshot)
        .ok_or(SearchFailure::MissingSnapshot)?;
    if snapshot.coverage.is_none() {
        return Err(SearchFailure::CoverageRequired.into());
    }
    let mut files: Vec<(String, i64)> = snapshot
        .files
        .into_iter()
        .filter(|(_, file)| file.indexed_at >= since)
        .map(|(path, file)| (path, file.indexed_at))
        .collect();
    files.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    let truncated = files.len() > limit;
    files.truncate(limit);
    let summaries = if include_summary {
        let stored = storage::read_summaries(target, root)?;
        // The two reads must describe the same snapshot write.
        if stored.generation != snapshot.generation {
            return Err(SearchFailure::SnapshotChanged.into());
        }
        let directories: std::collections::BTreeSet<&str> = files
            .iter()
            .map(|(path, _)| crate::intent::parent(path))
            .collect();
        Some(
            stored
                .directories
                .into_iter()
                .filter(|(path, _)| directories.contains(path.as_str()))
                .collect(),
        )
    } else {
        None
    };
    Ok(ChangedReport {
        #[cfg(feature = "inference")]
        identity: Some(snapshot.identity),
        since: timestamp::format_iso(since),
        files: files
            .into_iter()
            .map(|(path, at)| ChangedFile {
                path,
                repo: None,
                in_project: true,
                #[cfg(feature = "inference")]
                at,
                indexed_at: timestamp::format_iso(at),
            })
            .collect(),
        truncated,
        scope_note: None,
        summaries,
    })
}

#[derive(Serialize)]
pub(crate) struct DoctorCheck {
    pub(crate) check: &'static str,
    pub(crate) passed: bool,
    /// A failed optional check does not fail the command.
    pub(crate) required: bool,
    pub(crate) message: String,
}

#[derive(Serialize)]
pub(crate) struct DoctorReport {
    pub(crate) passed: bool,
    pub(crate) checks: Vec<DoctorCheck>,
}

/// Checks the environment that indexing, updates and search need. `model` describes the model
/// the caller found or why it found none.
/// `runtime` is the MLX runtime check and whether the configured models require it, or `None`
/// when they never use MLX.
pub(crate) fn doctor(
    location: &Location,
    model: Result<String, String>,
    runtime: Option<(bool, Result<String, String>)>,
) -> DoctorReport {
    let check = |check, required, outcome: Result<String, String>| {
        let passed = outcome.is_ok();
        DoctorCheck {
            check,
            passed,
            required,
            message: outcome.unwrap_or_else(|error| error),
        }
    };
    let git = crate::hooks::git_dir(&location.root)
        .map(|_| "the directory is inside a Git repository".to_owned())
        .map_err(|error| error.to_string());
    let embedding = if cfg!(feature = "inference") {
        Ok("this build can embed sources and queries".to_owned())
    } else {
        Err("this build cannot embed. Rebuild with --features mlx or inference".to_owned())
    };
    let state = storage::read_state(location.target(), &location.key);
    let database = match &state {
        Ok(Some(_)) => Ok(format!(
            "the {} index is reachable",
            location.target().backend()
        )),
        Ok(None) => Err(format!(
            "no {} index exists yet. Run cidx init or cidx index",
            location.target().backend()
        )),
        Err(error) => Err(format!("could not read the index: {error}")),
    };
    let schema = match &state {
        Ok(Some(state)) if state.schema_version == SCHEMA_VERSION => {
            Ok(format!("schema version {SCHEMA_VERSION}"))
        }
        Ok(Some(state)) => Err(format!(
            "schema version {} needs an upgrade to {SCHEMA_VERSION}. Run cidx init",
            state.schema_version
        )),
        _ => Err("not checked without a readable index".to_owned()),
    };
    let snapshot = match &state {
        Ok(Some(state)) => match &state.snapshot {
            None => Err("no snapshot for this directory. Run cidx index".to_owned()),
            Some(snapshot) if !snapshot.lexical || snapshot.coverage.is_none() => {
                Err("the snapshot predates the current schema. Run cidx index".to_owned())
            }
            Some(snapshot) => Ok(format!("a snapshot holds {} files", snapshot.files.len())),
        },
        _ => Err("not checked without a readable index".to_owned()),
    };
    let hook = crate::hooks::diagnose(&location.root);
    let checks = [
        Some(check("git", true, git)),
        Some(check("embedding", true, embedding)),
        Some(check("model", true, model)),
        runtime.map(|(required, outcome)| check("mlx_runtime", required, outcome)),
        Some(check("database", true, database)),
        Some(check("schema", true, schema)),
        Some(check("snapshot", true, snapshot)),
        Some(check("hook", false, hook)),
    ]
    .into_iter()
    .flatten()
    .collect::<Vec<_>>();
    DoctorReport {
        passed: checks.iter().all(|check| check.passed || !check.required),
        checks,
    }
}

impl DoctorReport {
    pub(crate) fn text(&self) -> String {
        let mut output = String::new();
        for check in &self.checks {
            let mark = match (check.passed, check.required) {
                (true, _) => "[ok]",
                (false, true) => "[!!]",
                (false, false) => "[warn]",
            };
            let _ = writeln!(output, "{mark} {}: {}", check.check, check.message);
        }
        let _ = writeln!(
            output,
            "{}",
            if self.passed {
                "All required checks passed."
            } else {
                "Some required checks failed."
            }
        );
        output
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use super::*;
    use crate::{
        source::sha256_hex,
        storage::{SnapshotState, StoredFile},
        walker::ScanRoot,
    };

    const HEAD: &str = "1111111111111111111111111111111111111111";

    fn live(files: &[(&str, &str)]) -> (tempfile::TempDir, LiveTree) {
        let scratch = tempfile::tempdir().unwrap();
        for (path, content) in files {
            std::fs::write(scratch.path().join(path), content).unwrap();
        }
        let tree = LiveTree::walk(&ScanRoot::open(scratch.path()).unwrap()).unwrap();
        (scratch, tree)
    }

    fn snapshot(files: &[(&str, &str)], rules_sha256: &str, eligible: u64) -> IndexState {
        let files: BTreeMap<String, StoredFile> = files
            .iter()
            .map(|(path, content)| {
                (
                    (*path).to_owned(),
                    StoredFile {
                        sha256: sha256_hex(content.as_bytes()),
                        indexed_at: 0,
                    },
                )
            })
            .collect();
        IndexState {
            schema_version: SCHEMA_VERSION,
            snapshot: Some(SnapshotState {
                identity: StoredIdentity {
                    backend: "fixture".into(),
                    fingerprint: "one".into(),
                    dimensions: 2,
                },
                lexical: true,
                vectors: true,
                graph: true,
                edges: Default::default(),
                summaries: true,
                directories: 1,
                coverage: Some(StoredCoverage {
                    revision: Some(HEAD.into()),
                    rules_sha256: rules_sha256.into(),
                    eligible_files: eligible,
                    indexed_files: files.len() as u64,
                    indexed_at: Some(0),
                    updated_at: Some(0),
                    max_tokens: Some(2048),
                    chunker_version: Some(crate::chunks::CHUNKER_VERSION),
                }),
                chunks: files.len() as u64,
                chunk_files: files.len() as u64,
                file_chunks: files.len() as u64,
                generation: 1,
                commits: Vec::new(),
                files,
            }),
        }
    }

    fn outcomes(report: &CheckReport) -> Vec<(&'static str, Outcome)> {
        report
            .results
            .iter()
            .map(|result| (result.policy, result.outcome))
            .collect()
    }

    #[test]
    fn classifies_snapshots_against_the_working_tree() {
        let (_scratch, tree) = live(&[("a.rs", "fn a() {}"), ("b.rs", "fn b() {}")]);
        let rules = tree.report.rules().sha256();
        let head = || Some(HEAD.to_owned());
        let state = |state: &IndexState| assess("/r", "sqlite", Some(state), head(), &tree).state;

        assert_eq!(
            assess("/r", "sqlite", None, head(), &tree).state,
            Condition::NotIndexed
        );
        let current = snapshot(&[("a.rs", "fn a() {}"), ("b.rs", "fn b() {}")], &rules, 2);
        assert_eq!(state(&current), Condition::Current);
        let report = assess("/r", "sqlite", Some(&current), head(), &tree);
        assert_eq!(report.revision_matches_head, Some(true));

        let partial = snapshot(&[("a.rs", "fn a() {}")], &rules, 2);
        let report = assess("/r", "sqlite", Some(&partial), head(), &tree);
        assert_eq!(report.state, Condition::Partial);
        assert!(report.reason.contains("1 of 2"), "{}", report.reason);

        let stale = snapshot(&[("a.rs", "fn old() {}"), ("c.rs", "")], &rules, 2);
        let report = assess("/r", "sqlite", Some(&stale), None, &tree);
        assert_eq!(report.state, Condition::Stale);
        let tree_report = report.working_tree.as_ref().unwrap();
        assert_eq!(
            (tree_report.changed, tree_report.added, tree_report.removed),
            (1, 1, 1)
        );
        assert_eq!(report.revision_matches_head, Some(false));

        let rules_changed = snapshot(&[("a.rs", "fn a() {}"), ("b.rs", "fn b() {}")], "old", 2);
        assert_eq!(state(&rules_changed), Condition::Stale);

        let mut unexplained = snapshot(&[("a.rs", "fn a() {}"), ("b.rs", "fn b() {}")], &rules, 2);
        unexplained.snapshot.as_mut().unwrap().chunks = 3;
        let report = assess("/r", "sqlite", Some(&unexplained), head(), &tree);
        assert_eq!(report.state, Condition::Partial);
        assert!(report.reason.contains("3 chunk rows"), "{}", report.reason);

        let mut rechunked = snapshot(&[("a.rs", "fn a() {}"), ("b.rs", "fn b() {}")], &rules, 2);
        rechunked
            .snapshot
            .as_mut()
            .and_then(|snapshot| snapshot.coverage.as_mut())
            .unwrap()
            .chunker_version = Some(crate::chunks::CHUNKER_VERSION - 1);
        assert_eq!(state(&rechunked), Condition::ReindexRequired);

        let mut uncovered = snapshot(&[], &rules, 0);
        uncovered.snapshot.as_mut().unwrap().coverage = None;
        assert_eq!(state(&uncovered), Condition::ReindexRequired);
        uncovered.snapshot.as_mut().unwrap().lexical = false;
        assert!(
            assess("/r", "sqlite", Some(&uncovered), None, &tree)
                .reason
                .contains("keyword")
        );
    }

    #[test]
    fn fails_required_policies_and_tolerates_configured_staleness() {
        let (_scratch, tree) = live(&[("a.rs", "fn a() {}"), ("b.rs", "fn b() {}")]);
        let rules = tree.report.rules().sha256();
        let strict = CheckOptions {
            max_stale_files: Some(0),
        };
        let stale = snapshot(&[("a.rs", "fn old() {}"), ("b.rs", "fn b() {}")], &rules, 2);
        let status = assess("/r", "sqlite", Some(&stale), Some("2".repeat(40)), &tree);

        let report = evaluate(&status, &ModelCheck::Matched, &strict, 0);
        assert!(!report.passed);
        assert_eq!(
            outcomes(&report),
            [
                ("indexed", Outcome::Pass),
                ("reindex", Outcome::Pass),
                ("coverage", Outcome::Pass),
                ("freshness", Outcome::Fail),
                ("summaries", Outcome::Pass),
                ("revision", Outcome::Fail),
                ("model", Outcome::Pass),
            ]
        );
        assert!(report.text().contains("[warn] revision"));
        let mut unsummarized =
            snapshot(&[("a.rs", "fn old() {}"), ("b.rs", "fn b() {}")], &rules, 2);
        unsummarized.snapshot.as_mut().unwrap().summaries = false;
        let without = assess("/r", "sqlite", Some(&unsummarized), None, &tree);
        let tolerant_of_one = CheckOptions {
            max_stale_files: Some(1),
        };
        let warned = evaluate(&without, &ModelCheck::Matched, &tolerant_of_one, 0);
        assert!(warned.passed, "missing summaries only warn");
        assert!(
            warned.text().contains("[warn] summaries"),
            "{}",
            warned.text()
        );

        let tolerant = CheckOptions {
            max_stale_files: Some(1),
        };
        let unlimited = CheckOptions {
            max_stale_files: None,
        };
        let warned = evaluate(&status, &ModelCheck::Matched, &unlimited, 0);
        assert!(warned.passed);
        assert!(
            warned.text().contains("[warn] freshness"),
            "{}",
            warned.text()
        );
        assert!(evaluate(&status, &ModelCheck::Matched, &tolerant, 0).passed);
        let skipped = ModelCheck::Skipped("--skip-model was passed");
        assert!(evaluate(&status, &skipped, &tolerant, 0).passed);
        let mismatch = ModelCheck::Mismatched("different model".into());
        assert!(!evaluate(&status, &mismatch, &tolerant, 0).passed);
        let unavailable = ModelCheck::Unavailable("no weights".into());
        assert!(!evaluate(&status, &unavailable, &tolerant, 0).passed);
        let query_only = evaluate(
            &status,
            &ModelCheck::QueryOnly("no index model".into()),
            &tolerant,
            0,
        );
        assert!(query_only.passed);
        assert!(
            query_only.text().contains("[warn] model: no index model"),
            "{}",
            query_only.text()
        );

        let partial = snapshot(&[("a.rs", "fn a() {}")], &rules, 2);
        let status = assess("/r", "sqlite", Some(&partial), None, &tree);
        let report = evaluate(&status, &skipped, &tolerant, 0);
        assert!(!report.passed);
        assert_eq!(outcomes(&report)[2], ("coverage", Outcome::Fail));

        let status = assess("/r", "sqlite", None, None, &tree);
        let report = evaluate(&status, &skipped, &strict, 0);
        assert!(!report.passed);
        assert_eq!(
            outcomes(&report)[..4],
            [
                ("indexed", Outcome::Fail),
                ("reindex", Outcome::Skip),
                ("coverage", Outcome::Skip),
                ("freshness", Outcome::Skip),
            ]
        );
    }

    #[test]
    fn lists_files_indexed_since_a_time_without_a_model() {
        use crate::storage::{ModelPolicy, shared_checks};

        let scratch = tempfile::tempdir().unwrap();
        let location = Location::open(scratch.path(), None, false).unwrap();
        let rows = vec![
            shared_checks::chunk("old.rs", 0, "fn old() {}"),
            shared_checks::chunk("src/new.rs", 0, "fn new() {}"),
        ];
        let mut write = crate::storage::full_write(rows);
        write.written_at = 1_000;
        shared_checks::write(
            location.target(),
            &location.key,
            &shared_checks::identity("one"),
            ModelPolicy::RequireMatch,
            &write,
        )
        .unwrap();
        let all = changed(location.target(), &location.key, 1_000, 10, false).unwrap();
        assert_eq!(all.files.len(), 2);
        assert!(all.summaries.is_none());
        assert_eq!(all.since, "1970-01-01T00:00:01.000Z");
        let limited = changed(location.target(), &location.key, 0, 1, true).unwrap();
        assert!(limited.truncated);
        assert_eq!(limited.files[0].path, "old.rs");
        let summaries = limited.summaries.as_ref().unwrap();
        assert_eq!(
            summaries.keys().collect::<Vec<_>>(),
            ["."],
            "only the listed files' directories"
        );
        assert!(
            changed(location.target(), &location.key, 1_001, 10, false)
                .unwrap()
                .files
                .is_empty()
        );
        assert!(limited.text().contains("raise --top-n"));
        assert!(
            limited
                .text()
                .contains("[summary] .: 1 file (rs 1); 1 subdirectory (src).")
        );
    }
}
