use std::{collections::BTreeSet, error::Error, io, path::Path};

use gemlet::{FullEmbedder, Input};
use serde::Serialize;

use crate::{
    chunks, commits,
    freshness::{self, Candidates, LiveTree},
    graph::Reference,
    location::Location,
    model::{self, BATCH_SIZE, embed},
    retrieval::SearchFailure,
    source::sha256_hex,
    storage::{self, Coverage, FileState, IndexIdentity, IndexedEmbedding, ModelPolicy, WriteSet},
    walker,
};

use super::UpdateRequest;

#[derive(Serialize)]
pub(crate) struct IndexReport {
    sources: walker::ScanReport,
    chunks_embedded: usize,
    commit_subjects_embedded: usize,
    skipped_commit_subjects: usize,
    revision: Option<String>,
    backend: String,
    model_fingerprint: String,
    dimensions: usize,
}

/// Chunks and embeds one checked source and returns its rows and graph references.
fn embed_source(
    model: &FullEmbedder,
    path: &str,
    source: &str,
    max_tokens: usize,
) -> Result<(Vec<IndexedEmbedding>, Vec<Reference>), Box<dyn Error>> {
    let report = chunks::extract_file(Path::new(path), source, max_tokens, |title, text| {
        model.token_count(Input::Document {
            text,
            title: Some(title),
        })
    })
    .map_err(|error| io::Error::other(format!("could not chunk {path}: {error}")))?;
    let mut rows = Vec::with_capacity(report.chunks.len());
    for (batch_index, windows) in report.chunks.chunks(BATCH_SIZE).enumerate() {
        let inputs: Vec<_> = windows
            .iter()
            .map(|window| Input::Document {
                text: &source[window.start_byte..window.end_byte],
                title: Some(&window.document_title),
            })
            .collect();
        let embeddings = embed(model, &inputs)?;
        for (index, (window, embedding)) in windows.iter().zip(embeddings).enumerate() {
            rows.push(IndexedEmbedding {
                kind: "chunk",
                key: path.to_owned(),
                ordinal: batch_index * BATCH_SIZE + index,
                title: window.document_title.clone(),
                start_line: Some(window.start_line),
                end_line: Some(window.end_line),
                symbol: window.symbol().map(str::to_owned),
                content: source[window.start_byte..window.end_byte].to_owned(),
                committed_at: None,
                embedding,
            });
        }
    }
    Ok((rows, report.references))
}

/// Embeds the redacted subjects that fit the model and returns their rows and the skipped count.
fn embed_commits(
    model: &FullEmbedder,
    commits: Vec<commits::CommitSubject>,
) -> Result<(Vec<IndexedEmbedding>, usize), Box<dyn Error>> {
    let retrieved = commits.len();
    let mut subjects = Vec::with_capacity(retrieved);
    for commit in commits {
        let (hash, subject, committed_at) = commit.into_redacted();
        if !subject.is_empty()
            && model.token_count(Input::Document {
                text: &subject,
                title: None,
            })? <= FullEmbedder::MAX_TOKENS
        {
            subjects.push((hash, subject, committed_at));
        }
    }
    let mut rows = Vec::with_capacity(subjects.len());
    for batch in subjects.chunks(BATCH_SIZE) {
        let inputs: Vec<_> = batch
            .iter()
            .map(|(_, subject, _)| Input::Document {
                text: subject,
                title: None,
            })
            .collect();
        for ((hash, subject, committed_at), embedding) in batch.iter().zip(embed(model, &inputs)?) {
            rows.push(IndexedEmbedding {
                kind: "commit",
                key: hash.clone(),
                ordinal: 0,
                title: subject.clone(),
                start_line: None,
                end_line: None,
                symbol: None,
                content: String::new(),
                committed_at: Some(*committed_at),
                embedding,
            });
        }
    }
    Ok((rows, retrieved - subjects.len()))
}

fn coverage(revision: Option<String>, sources: &walker::ScanReport) -> Coverage {
    Coverage {
        revision,
        rules: sources.rules().to_json(),
        rules_sha256: sources.rules().sha256(),
        eligible_files: sources.eligible_files(),
    }
}

fn write(
    location: &Location,
    identity: &IndexIdentity,
    policy: ModelPolicy,
    write: &WriteSet,
) -> Result<(), Box<dyn Error>> {
    let root = &location.root;
    root.ensure_current()?;
    let validate_root = || root.ensure_current();
    match location.target() {
        storage::Target::Sqlite(path) => {
            storage::write_sqlite(path, &location.key, identity, policy, write, validate_root)
        }
        storage::Target::Postgres(connection) => storage::write_postgres(
            connection,
            &location.key,
            identity,
            policy,
            write,
            validate_root,
        ),
    }
}

/// Replaces the root's whole snapshot.
pub(crate) fn persist(
    location: &Location,
    model_dir: Option<&Path>,
    max_tokens: usize,
    policy: ModelPolicy,
    written_at: i64,
) -> Result<IndexReport, Box<dyn Error>> {
    let (model, identity) = model::load(model_dir)?;
    let key = location.key.as_str();
    match location.target() {
        storage::Target::Sqlite(path) => storage::check_sqlite_model(path, key, &identity, policy)?,
        storage::Target::Postgres(connection) => {
            storage::check_postgres_model(connection, key, &identity, policy)?
        }
    }
    let root = &location.root;
    let revision = commits::head_pinned(root)?;
    let mut rows = Vec::new();
    let mut files = Vec::new();
    let mut references = Vec::new();
    let sources = root.visit(|path, source| {
        let (chunks, found) = embed_source(&model, path, source, max_tokens)?;
        files.push(FileState {
            path: path.to_owned(),
            sha256: sha256_hex(source.as_bytes()),
            chunks: chunks.len(),
        });
        rows.extend(chunks);
        references.push((path.to_owned(), found));
        Ok(())
    })?;
    let chunks_embedded = rows.len();
    let (commit_rows, skipped_commit_subjects) =
        embed_commits(&model, commits::recent_pinned(root, super::RECENT_COMMITS)?)?;
    let commit_subjects_embedded = commit_rows.len();
    rows.extend(commit_rows);
    let write_set = WriteSet {
        full: true,
        files,
        removed_files: Vec::new(),
        removed_commits: Vec::new(),
        rows,
        references,
        references_complete: true,
        coverage: coverage(revision.clone(), &sources),
        written_at,
    };
    write(location, &identity, policy, &write_set)?;
    Ok(IndexReport {
        sources,
        chunks_embedded,
        commit_subjects_embedded,
        skipped_commit_subjects,
        revision,
        backend: identity.backend,
        model_fingerprint: identity.fingerprint,
        dimensions: identity.dimensions,
    })
}

#[derive(Serialize)]
pub(crate) struct UpdateReport {
    files_embedded: Vec<String>,
    files_removed: Vec<String>,
    files_unchanged: usize,
    /// The snapshot predated the graph, so the update read every file's references.
    graph_backfilled: bool,
    /// Named paths that are not eligible and hold no stored rows.
    ignored: Vec<String>,
    /// The walker rules differ from the snapshot's, so the update considered every file.
    rules_changed: bool,
    chunks_embedded: usize,
    commit_subjects_embedded: usize,
    commit_subjects_removed: usize,
    skipped_commit_subjects: usize,
    eligible_files: usize,
    revision: Option<String>,
}

fn candidates(location: &Location, request: &UpdateRequest) -> Result<Candidates, Box<dyn Error>> {
    if request.files.is_empty() && request.commit.is_none() {
        return Ok(Candidates::All);
    }
    let mut paths: BTreeSet<String> = request
        .files
        .iter()
        .map(|path| freshness::normalize_path(path).map_err(io::Error::other))
        .collect::<Result<_, _>>()?;
    if let Some(commit) = &request.commit {
        paths.extend(commits::changed_paths_pinned(&location.root, commit)?);
    }
    Ok(Candidates::Paths(paths))
}

/// Fails before any model work when the request or the stored snapshot rules out an update.
pub(crate) fn check_update(
    location: &Location,
    request: &UpdateRequest,
) -> Result<(), Box<dyn Error>> {
    request
        .files
        .iter()
        .try_for_each(|path| freshness::normalize_path(path).map(drop))
        .map_err(io::Error::other)?;
    let state = storage::read_state(location.target(), &location.key)?
        .and_then(|state| state.snapshot)
        .ok_or(SearchFailure::MissingSnapshot)?;
    if !state.lexical {
        return Err(SearchFailure::ReindexRequired.into());
    }
    if state.coverage.is_none() {
        return Err(SearchFailure::CoverageRequired.into());
    }
    Ok(())
}

/// Replaces the chunks of changed candidate files, removes those no longer eligible, and
/// refreshes the recent commit subjects, all in one transaction.
pub(crate) fn update(
    location: &Location,
    model: &FullEmbedder,
    identity: &IndexIdentity,
    max_tokens: usize,
    request: &UpdateRequest,
    written_at: i64,
) -> Result<UpdateReport, Box<dyn Error>> {
    let state = storage::read_state(location.target(), &location.key)?
        .and_then(|state| state.snapshot)
        .ok_or(SearchFailure::MissingSnapshot)?;
    identity.require_stored(&state.identity)?;
    if !state.lexical {
        return Err(SearchFailure::ReindexRequired.into());
    }
    let stored_coverage = state.coverage.ok_or(SearchFailure::CoverageRequired)?;
    let mut candidates = candidates(location, request)?;
    let root = &location.root;
    let revision = commits::head_pinned(root)?;
    let live = LiveTree::walk(root)?;
    let rules_changed = live.report.rules().sha256() != stored_coverage.rules_sha256;
    if rules_changed {
        candidates = Candidates::All;
    }
    let plan = freshness::plan_update(&state.files, &live.files, &candidates);

    let wanted: BTreeSet<&str> = plan.embed.iter().map(String::as_str).collect();
    // A snapshot written before the graph needs every file's references, not only changed ones.
    let backfill = !state.graph;
    let mut rows = Vec::new();
    let mut files = Vec::new();
    let mut references = Vec::new();
    if !wanted.is_empty() || backfill {
        root.visit(|path, source| {
            if wanted.contains(path) {
                let (chunks, found) = embed_source(model, path, source, max_tokens)?;
                files.push(FileState {
                    path: path.to_owned(),
                    sha256: sha256_hex(source.as_bytes()),
                    chunks: chunks.len(),
                });
                rows.extend(chunks);
                references.push((path.to_owned(), found));
            } else if backfill {
                references.push((
                    path.to_owned(),
                    chunks::references_for(Path::new(path), source),
                ));
            }
            Ok(())
        })?;
    }
    let embedded: BTreeSet<&str> = files.iter().map(|file| file.path.as_str()).collect();
    // A file can leave the tree between the hashing walk and the embedding walk.
    let vanished = wanted
        .iter()
        .filter(|path| !embedded.contains(*path) && state.files.contains_key(**path))
        .map(|path| (*path).to_owned());
    let removed_files: Vec<String> = plan.remove.iter().cloned().chain(vanished).collect();
    let chunks_embedded = rows.len();

    let recent = commits::recent_pinned(root, super::RECENT_COMMITS)?;
    let stored_commits: BTreeSet<&str> = state.commits.iter().map(String::as_str).collect();
    let recent_hashes: BTreeSet<String> = recent
        .iter()
        .map(|commit| commit.hash().to_owned())
        .collect();
    let removed_commits: Vec<String> = state
        .commits
        .iter()
        .filter(|hash| !recent_hashes.contains(*hash))
        .cloned()
        .collect();
    let new_commits = recent
        .into_iter()
        .filter(|commit| !stored_commits.contains(commit.hash()))
        .collect();
    let (commit_rows, skipped_commit_subjects) = embed_commits(model, new_commits)?;
    let commit_subjects_embedded = commit_rows.len();
    rows.extend(commit_rows);

    let report = UpdateReport {
        files_embedded: files.iter().map(|file| file.path.clone()).collect(),
        files_removed: removed_files.clone(),
        files_unchanged: plan.unchanged,
        graph_backfilled: backfill,
        ignored: plan.ignored,
        rules_changed,
        chunks_embedded,
        commit_subjects_embedded,
        commit_subjects_removed: removed_commits.len(),
        skipped_commit_subjects,
        eligible_files: live.report.eligible_files(),
        revision: revision.clone(),
    };
    let write_set = WriteSet {
        full: false,
        files,
        removed_files,
        removed_commits,
        rows,
        references,
        references_complete: backfill,
        coverage: coverage(revision, &live.report),
        written_at,
    };
    write(location, identity, ModelPolicy::RequireMatch, &write_set)?;
    Ok(report)
}
