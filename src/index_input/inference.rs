use std::{
    collections::{BTreeMap, BTreeSet},
    error::Error,
    io,
    ops::Range,
    path::Path,
};

#[cfg(test)]
use gemlet::FullTokenizer;
use gemlet::Input;
use serde::Serialize;

use crate::{
    chunks, commits,
    freshness::{self, Candidates, LiveTree},
    graph::Reference,
    location::Location,
    model::{self, BATCH_SIZE, Embedder},
    model_settings::ModelSettings,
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

/// The document model an index write uses: a loaded embedder, or a deterministic stand-in in
/// tests.
pub(crate) trait DocumentModel {
    fn token_count(&self, input: Input<'_>) -> gemlet::Result<usize>;
    /// The longest input the model embeds, prompt and special tokens included.
    fn max_tokens(&self) -> usize;
    fn embed(&self, inputs: &[Input<'_>]) -> Result<Vec<Vec<f32>>, Box<dyn Error>>;
    fn batches_across_files(&self) -> bool {
        false
    }
    /// Embeds each batch as one call and returns every input's vector in input order.
    fn embed_batches(&self, batches: &[Vec<Input<'_>>]) -> Result<Vec<Vec<f32>>, Box<dyn Error>> {
        let mut vectors = Vec::new();
        for inputs in batches {
            vectors.extend(self.embed(inputs)?);
        }
        Ok(vectors)
    }
}

impl DocumentModel for Embedder {
    fn token_count(&self, input: Input<'_>) -> gemlet::Result<usize> {
        Embedder::token_count(self, input)
    }

    fn max_tokens(&self) -> usize {
        Embedder::max_tokens(self)
    }

    fn embed(&self, inputs: &[Input<'_>]) -> Result<Vec<Vec<f32>>, Box<dyn Error>> {
        Embedder::embed(self, inputs)
    }

    fn batches_across_files(&self) -> bool {
        Embedder::batches_across_files(self)
    }

    fn embed_batches(&self, batches: &[Vec<Input<'_>>]) -> Result<Vec<Vec<f32>>, Box<dyn Error>> {
        Embedder::embed_batches(self, batches)
    }
}

/// Rows that wait for their vectors, gathered so that one pass embeds a whole write.
#[derive(Default)]
struct Unembedded {
    /// Rows whose `embedding` stays empty until [`Unembedded::embed`].
    rows: Vec<IndexedEmbedding>,
    files: Vec<Range<usize>>,
}

impl Unembedded {
    fn push(&mut self, rows: Vec<IndexedEmbedding>) {
        let start = self.rows.len();
        self.rows.extend(rows);
        self.files.push(start..self.rows.len());
    }

    fn embed(
        self,
        model: &impl DocumentModel,
        commits: Vec<IndexedEmbedding>,
    ) -> Result<Vec<IndexedEmbedding>, Box<dyn Error>> {
        let Self { mut rows, files } = self;
        let chunk_count = rows.len();
        rows.extend(commits);
        let inputs: Vec<Vec<Input<'_>>> = batch_ranges(
            &files,
            chunk_count,
            rows.len(),
            model.batches_across_files(),
        )
        .map(|batch| rows[batch].iter().map(document_input).collect())
        .collect();
        let vectors = model.embed_batches(&inputs)?;
        if vectors.len() != rows.len() {
            return Err(io::Error::other(
                "the model returned a different number of vectors than rows",
            )
            .into());
        }
        for (row, embedding) in rows.iter_mut().zip(vectors) {
            row.embedding = embedding;
        }
        Ok(rows)
    }
}

fn batch_ranges(
    files: &[Range<usize>],
    chunk_count: usize,
    row_count: usize,
    across_files: bool,
) -> impl Iterator<Item = Range<usize>> {
    // Preserve per-file groups for the full model because they can affect its vectors.
    let (files, all_chunks) = if across_files {
        (&[][..], Some(0..chunk_count))
    } else {
        (files, None)
    };
    let commits = chunk_count..row_count;
    files
        .iter()
        .cloned()
        .chain(all_chunks)
        .chain(std::iter::once(commits))
        .flat_map(|range| {
            (range.start..range.end)
                .step_by(BATCH_SIZE)
                .map(move |start| start..(start + BATCH_SIZE).min(range.end))
        })
}

/// The model input a row was made from: a chunk's text under its title, or a commit subject.
fn document_input(row: &IndexedEmbedding) -> Input<'_> {
    match row.kind {
        "commit" => Input::Document {
            text: &row.title,
            title: None,
        },
        _ => Input::Document {
            text: &row.content,
            title: Some(&row.title),
        },
    }
}

/// The chunk budget for a full index: the requested one, or else the model's limit.
pub(crate) fn index_budget(requested: Option<usize>, limit: usize) -> io::Result<usize> {
    match requested {
        None => Ok(limit),
        Some(budget) if budget <= limit => Ok(budget),
        Some(budget) => Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!(
                "a chunk budget of {budget} tokens exceeds the index model's limit of {limit} tokens"
            ),
        )),
    }
}

/// Chunks one checked source and returns its rows, still without vectors, and graph references.
fn chunk_source(
    model: &impl DocumentModel,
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
    let rows = report
        .chunks
        .iter()
        .enumerate()
        .map(|(ordinal, window)| IndexedEmbedding {
            kind: "chunk",
            key: path.to_owned(),
            ordinal,
            title: window.document_title.clone(),
            start_line: Some(window.start_line),
            end_line: Some(window.end_line),
            symbol: window.symbol().map(str::to_owned),
            content: source[window.start_byte..window.end_byte].to_owned(),
            committed_at: None,
            embedding: Vec::new(),
        })
        .collect();
    Ok((rows, report.references))
}

/// The rows, still without vectors, of the redacted subjects that fit the model, and the skipped
/// count.
fn subject_rows(
    model: &impl DocumentModel,
    commits: Vec<commits::CommitSubject>,
) -> Result<(Vec<IndexedEmbedding>, usize), Box<dyn Error>> {
    let retrieved = commits.len();
    let mut rows = Vec::with_capacity(retrieved);
    for commit in commits {
        let (hash, subject, committed_at) = commit.into_redacted();
        if !subject.is_empty()
            && model.token_count(Input::Document {
                text: &subject,
                title: None,
            })? <= model.max_tokens()
        {
            rows.push(IndexedEmbedding {
                kind: "commit",
                key: hash,
                ordinal: 0,
                title: subject,
                start_line: None,
                end_line: None,
                symbol: None,
                content: String::new(),
                committed_at: Some(committed_at),
                embedding: Vec::new(),
            });
        }
    }
    let skipped = retrieved - rows.len();
    Ok((rows, skipped))
}

fn coverage(revision: Option<String>, sources: &walker::ScanReport, max_tokens: usize) -> Coverage {
    Coverage {
        revision,
        rules: sources.rules().to_json(),
        rules_sha256: sources.rules().sha256(),
        eligible_files: sources.eligible_files(),
        max_tokens,
    }
}

/// The token budget an update chunks with: the snapshot's, which a request may only repeat. A
/// snapshot from another chunker version needs a full index, since its chunks would not match.
fn update_budget(
    coverage: &storage::StoredCoverage,
    requested: Option<usize>,
) -> Result<usize, Box<dyn Error>> {
    let stored = coverage
        .max_tokens
        .filter(|_| coverage.chunker_version == Some(chunks::CHUNKER_VERSION))
        .ok_or_else(|| {
            io::Error::other(
                "the index was chunked by a different cidx version. Run cidx index to rebuild it",
            )
        })?;
    Ok(super::require_token_budget(
        usize::try_from(stored)?,
        requested,
    )?)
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
    models: &ModelSettings,
    model_dir: Option<&Path>,
    max_tokens: Option<usize>,
    policy: ModelPolicy,
    expected_generation: Option<i64>,
    written_at: i64,
) -> Result<IndexReport, Box<dyn Error>> {
    let (model, identity) = model::load_index(models, model_dir)?;
    let max_tokens = index_budget(max_tokens, model.max_tokens())?;
    persist_with(
        location,
        &model,
        &identity,
        max_tokens,
        policy,
        expected_generation,
        written_at,
    )
}

pub(crate) fn persist_with(
    location: &Location,
    model: &impl DocumentModel,
    identity: &IndexIdentity,
    max_tokens: usize,
    policy: ModelPolicy,
    expected_generation: Option<i64>,
    written_at: i64,
) -> Result<IndexReport, Box<dyn Error>> {
    let key = location.key.as_str();
    match location.target() {
        storage::Target::Sqlite(path) => storage::check_sqlite_model(path, key, identity, policy)?,
        storage::Target::Postgres(connection) => {
            storage::check_postgres_model(connection, key, identity, policy)?
        }
    }
    let base_generation = storage::read_state(location.target(), key)?
        .and_then(|state| state.snapshot)
        .map_or(0, |snapshot| snapshot.generation);
    if expected_generation.is_some_and(|expected| expected != base_generation) {
        return Err(io::Error::other(
            "the index snapshot changed while the rebuild was being planned. Run the command again",
        )
        .into());
    }
    let root = &location.root;
    let revision = commits::head_pinned(root)?;
    let mut unembedded = Unembedded::default();
    let mut files = Vec::new();
    let mut references = Vec::new();
    let sources = root.visit(|path, source| {
        let (chunks, found) = chunk_source(model, path, source, max_tokens)?;
        files.push(FileState {
            path: path.to_owned(),
            sha256: sha256_hex(source.as_bytes()),
            chunks: chunks.len(),
        });
        unembedded.push(chunks);
        references.push((path.to_owned(), found));
        Ok(())
    })?;
    let chunks_embedded = unembedded.rows.len();
    let (commit_rows, skipped_commit_subjects) =
        subject_rows(model, commits::recent_pinned(root, super::RECENT_COMMITS)?)?;
    let commit_subjects_embedded = commit_rows.len();
    let rows = unembedded.embed(model, commit_rows)?;
    let write_set = WriteSet {
        full: true,
        files,
        removed_files: Vec::new(),
        removed_commits: Vec::new(),
        rows,
        references,
        references_complete: true,
        packages: sources.packages(),
        coverage: coverage(revision.clone(), &sources, max_tokens),
        revision: revision.clone(),
        written_at,
        base_generation: Some(base_generation),
    };
    write(location, identity, policy, &write_set)?;
    Ok(IndexReport {
        sources,
        chunks_embedded,
        commit_subjects_embedded,
        skipped_commit_subjects,
        revision,
        backend: identity.backend.clone(),
        model_fingerprint: identity.fingerprint.clone(),
        dimensions: identity.dimensions,
    })
}

#[derive(Serialize)]
pub(crate) struct UpdateReport {
    files_embedded: Vec<String>,
    files_removed: Vec<String>,
    files_unchanged: usize,
    /// The snapshot had no complete graph, so the update read the references of every stored
    /// file whose content still matches its stored hash.
    graph_backfilled: bool,
    /// Every stored file's references are recorded, so the graph commands can read the snapshot.
    graph_complete: bool,
    /// Stored files the backfill skipped because their content changed and the update did not
    /// re-embed them. `status` lists them among the changed files, and an update that re-embeds
    /// them completes the graph.
    graph_pending_files: usize,
    /// The snapshot had no directory summaries, as after the schema 6 upgrade. Every write
    /// rebuilds them from all stored files, so this update recorded them for every directory.
    summaries_backfilled: bool,
    /// Named paths that are neither eligible nor stored, such as a typo or an excluded file.
    unknown: Vec<String>,
    /// The walker rules differ from the snapshot's, so the update considered every file.
    rules_changed: bool,
    /// The `--commit` diff exceeded the Git output limit, so the update considered every file.
    commit_too_large: bool,
    /// Paths the commit changed that are not valid UTF-8, shown lossily. The update skipped them.
    non_utf8_paths: Vec<String>,
    chunks_embedded: usize,
    commit_subjects_embedded: usize,
    commit_subjects_removed: usize,
    skipped_commit_subjects: usize,
    eligible_files: usize,
    /// Eligible files that still differ from the snapshot after the update, such as edits
    /// outside the named files.
    unprocessed_files: usize,
    revision: Option<String>,
}

impl UpdateReport {
    /// One line for people, where `cidx update` prints the JSON report.
    pub(crate) fn summary(&self) -> String {
        let mut line = format!(
            "Updated the index: {} files embedded, {} removed, {} unchanged, {} commit subjects embedded",
            self.files_embedded.len(),
            self.files_removed.len(),
            self.files_unchanged,
            self.commit_subjects_embedded
        );
        if self.unprocessed_files > 0 {
            line += &format!(
                ". {} eligible files still differ from the index",
                self.unprocessed_files
            );
        }
        line + ".\n"
    }
}

/// The coverage an update leaves, from the file digests its write stores and removes and the
/// walked files that did not vanish before they could be embedded.
fn account_write(
    before: &BTreeMap<String, storage::StoredFile>,
    stored_coverage: &storage::StoredCoverage,
    written: &[FileState],
    removed: &[String],
    live: &LiveTree,
    vanished: &BTreeSet<&str>,
) -> Result<freshness::Accounting, Box<dyn Error>> {
    let mut after: BTreeMap<String, String> = before
        .iter()
        .map(|(path, file)| (path.clone(), file.sha256.clone()))
        .collect();
    for path in removed {
        after.remove(path);
    }
    after.extend(
        written
            .iter()
            .map(|file| (file.path.clone(), file.sha256.clone())),
    );
    let present: BTreeMap<String, String> = live
        .files
        .iter()
        .filter(|(path, _)| !vanished.contains(path.as_str()))
        .map(|(path, sha256)| (path.clone(), sha256.clone()))
        .collect();
    Ok(freshness::account(
        before,
        usize::try_from(stored_coverage.eligible_files)?,
        &after,
        &present,
    ))
}

/// The files a request names, and what the commit diff could not name.
struct Requested {
    candidates: Candidates,
    commit_too_large: bool,
    non_utf8_paths: Vec<String>,
}

fn candidates(location: &Location, request: &UpdateRequest) -> Result<Requested, Box<dyn Error>> {
    let mut requested = Requested {
        candidates: Candidates::All,
        commit_too_large: false,
        non_utf8_paths: Vec::new(),
    };
    if request.files.is_empty() && request.commit.is_none() {
        return Ok(requested);
    }
    let mut paths: BTreeSet<String> = request
        .files
        .iter()
        .map(|path| freshness::normalize_path(path).map_err(io::Error::other))
        .collect::<Result<_, _>>()?;
    if let Some(commit) = &request.commit {
        match commits::changed_paths_pinned(&location.root, commit)? {
            commits::CommitChanges::Paths {
                paths: changed,
                non_utf8,
            } => {
                paths.extend(changed);
                requested.non_utf8_paths = non_utf8;
            }
            commits::CommitChanges::TooLarge => {
                requested.commit_too_large = true;
                return Ok(requested);
            }
        }
    }
    requested.candidates = Candidates::Paths(paths);
    Ok(requested)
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
    if !state.vectors {
        return Err(SearchFailure::VectorsRedacted.into());
    }
    if !state.lexical {
        return Err(SearchFailure::ReindexRequired.into());
    }
    let coverage = state.coverage.ok_or(SearchFailure::CoverageRequired)?;
    update_budget(&coverage, request.max_tokens)?;
    Ok(())
}

/// Holds an exclusive lock on the worktree's `cidx-update.lock` until dropped, so updates of one
/// checkout, such as background hook runs after quick commits, run one at a time. Outside a Git
/// repository there is nothing to lock and updates rely on the write's generation check alone.
fn lock_updates(location: &Location) -> Result<Option<std::fs::File>, Box<dyn Error>> {
    let Ok(path) = crate::hooks::git_path(&location.root, "cidx-update.lock") else {
        return Ok(None);
    };
    let file = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(&path)?;
    file.lock()?;
    Ok(Some(file))
}

/// Replaces the chunks of changed candidate files, removes those no longer eligible, and
/// refreshes the recent commit subjects, all in one transaction.
pub(crate) fn update(
    location: &Location,
    model: &impl DocumentModel,
    identity: &IndexIdentity,
    request: &UpdateRequest,
    written_at: i64,
) -> Result<UpdateReport, Box<dyn Error>> {
    let _lock = lock_updates(location)?;
    let state = storage::read_state(location.target(), &location.key)?
        .and_then(|state| state.snapshot)
        .ok_or(SearchFailure::MissingSnapshot)?;
    identity.require_stored(&state.identity)?;
    if !state.vectors {
        return Err(SearchFailure::VectorsRedacted.into());
    }
    if !state.lexical {
        return Err(SearchFailure::ReindexRequired.into());
    }
    let stored_coverage = state.coverage.ok_or(SearchFailure::CoverageRequired)?;
    let max_tokens = super::require_within_limit(
        update_budget(&stored_coverage, request.max_tokens)?,
        model.max_tokens(),
    )?;
    let Requested {
        mut candidates,
        commit_too_large,
        non_utf8_paths,
    } = candidates(location, request)?;
    let root = &location.root;
    let revision = commits::head_pinned(root)?;
    let live = LiveTree::walk(root)?;
    let rules_changed = live.report.rules().sha256() != stored_coverage.rules_sha256;
    if rules_changed {
        candidates = Candidates::All;
    }
    let plan = freshness::plan_update(&state.files, &live.files, &candidates);

    let wanted: BTreeSet<&str> = plan.embed.iter().map(String::as_str).collect();
    // A snapshot without a complete graph needs every file's references, not only changed ones.
    // An unselected file's references must come from the content its stored hash and
    // declarations describe, so a file that changed since is left for a later update.
    let backfill = !state.graph;
    let mut unembedded = Unembedded::default();
    let mut files = Vec::new();
    let mut references = Vec::new();
    if !wanted.is_empty() || backfill {
        root.visit(|path, source| {
            if wanted.contains(path) {
                let (chunks, found) = chunk_source(model, path, source, max_tokens)?;
                files.push(FileState {
                    path: path.to_owned(),
                    sha256: sha256_hex(source.as_bytes()),
                    chunks: chunks.len(),
                });
                unembedded.push(chunks);
                references.push((path.to_owned(), found));
            } else if backfill
                && state
                    .files
                    .get(path)
                    .is_some_and(|stored| stored.sha256 == sha256_hex(source.as_bytes()))
            {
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
    let vanished: BTreeSet<&str> = wanted
        .iter()
        .filter(|path| !embedded.contains(*path))
        .copied()
        .collect();
    let removed_files: Vec<String> = plan
        .remove
        .iter()
        .map(String::as_str)
        .chain(
            vanished
                .iter()
                .copied()
                .filter(|path| state.files.contains_key(*path)),
        )
        .map(str::to_owned)
        .collect();
    let accounting = account_write(
        &state.files,
        &stored_coverage,
        &files,
        &removed_files,
        &live,
        &vanished,
    )?;
    let covered_revision = match accounting.reach {
        freshness::Reach::Complete => revision.clone(),
        freshness::Reach::Held(_) | freshness::Reach::Gapped(_) => stored_coverage.revision.clone(),
    };
    let graph_pending = if backfill {
        let read: BTreeSet<&str> = references.iter().map(|(path, _)| path.as_str()).collect();
        let removed: BTreeSet<&str> = removed_files.iter().map(String::as_str).collect();
        state
            .files
            .keys()
            .filter(|path| !read.contains(path.as_str()) && !removed.contains(path.as_str()))
            .count()
    } else {
        0
    };
    let references_complete = backfill && graph_pending == 0;
    let chunks_embedded = unembedded.rows.len();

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
    let (commit_rows, skipped_commit_subjects) = subject_rows(model, new_commits)?;
    let commit_subjects_embedded = commit_rows.len();
    let rows = unembedded.embed(model, commit_rows)?;

    let report = UpdateReport {
        files_embedded: files.iter().map(|file| file.path.clone()).collect(),
        files_removed: removed_files.clone(),
        files_unchanged: plan.unchanged,
        graph_backfilled: backfill,
        graph_complete: !backfill || references_complete,
        graph_pending_files: graph_pending,
        summaries_backfilled: !state.summaries,
        unknown: plan.unknown,
        rules_changed,
        commit_too_large,
        non_utf8_paths,
        chunks_embedded,
        commit_subjects_embedded,
        commit_subjects_removed: removed_commits.len(),
        skipped_commit_subjects,
        eligible_files: live.report.eligible_files(),
        unprocessed_files: accounting.reach.unprocessed(),
        revision: revision.clone(),
    };
    let write_set = WriteSet {
        full: false,
        files,
        removed_files,
        removed_commits,
        rows,
        references,
        references_complete,
        packages: live.report.packages(),
        coverage: Coverage {
            eligible_files: accounting.eligible_files,
            ..coverage(covered_revision, &live.report, max_tokens)
        },
        revision,
        written_at,
        base_generation: Some(state.generation),
    };
    write(location, identity, ModelPolicy::RequireMatch, &write_set)?;
    Ok(report)
}

/// Counts tokens with the synthetic tokenizer and gives every input the same vector.
#[cfg(test)]
pub(crate) struct FixtureModel(FullTokenizer);

#[cfg(test)]
impl FixtureModel {
    pub(crate) fn word_level() -> Self {
        Self(
            FullTokenizer::from_file(Path::new(concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/tests/fixtures/word-level-tokenizer.json"
            )))
            .unwrap(),
        )
    }
}

#[cfg(test)]
impl DocumentModel for FixtureModel {
    fn token_count(&self, input: Input<'_>) -> gemlet::Result<usize> {
        self.0.token_count(input)
    }

    fn max_tokens(&self) -> usize {
        FullTokenizer::MAX_TOKENS
    }

    fn embed(&self, inputs: &[Input<'_>]) -> Result<Vec<Vec<f32>>, Box<dyn Error>> {
        Ok(inputs.iter().map(|_| vec![1.0, 0.0]).collect())
    }
}

#[cfg(test)]
mod tests {
    use std::process::Command;

    use super::*;
    use crate::{health, storage::shared_checks};

    /// Embeds each input as a vector of its prompt's parts, so a vector on the wrong row shows.
    struct TextModel;

    impl DocumentModel for TextModel {
        fn token_count(&self, _: Input<'_>) -> gemlet::Result<usize> {
            Ok(1)
        }

        fn max_tokens(&self) -> usize {
            FullTokenizer::MAX_TOKENS
        }

        fn embed(&self, inputs: &[Input<'_>]) -> Result<Vec<Vec<f32>>, Box<dyn Error>> {
            Ok(inputs.iter().map(|input| text_vector(*input)).collect())
        }
    }

    fn text_vector(input: Input<'_>) -> Vec<f32> {
        let Input::Document { text, title } = input else {
            panic!("index writes embed documents");
        };
        let text = format!("{}|{text}", title.unwrap_or("<none>"));
        sha256_hex(text.as_bytes())
            .bytes()
            .take(4)
            .map(f32::from)
            .collect()
    }

    fn unembedded_row(kind: &'static str, key: &str, ordinal: usize) -> IndexedEmbedding {
        IndexedEmbedding {
            kind,
            key: key.to_owned(),
            ordinal,
            title: format!("{key} title {ordinal}"),
            start_line: None,
            end_line: None,
            symbol: None,
            content: format!("{key} content {ordinal}"),
            committed_at: (kind == "commit").then_some(0),
            embedding: Vec::new(),
        }
    }

    #[test]
    fn pooled_rows_keep_commit_batches_separate_and_receive_their_own_vectors() {
        let mut unembedded = Unembedded::default();
        unembedded.push(
            (0..6)
                .map(|ordinal| unembedded_row("chunk", "a.rs", ordinal))
                .collect(),
        );
        unembedded.push(vec![unembedded_row("chunk", "b.rs", 0)]);
        unembedded.push(Vec::new());
        let commits: Vec<_> = (0..5)
            .map(|hash| unembedded_row("commit", &format!("commit-{hash}"), 0))
            .collect();
        assert_eq!(
            batch_ranges(&unembedded.files, 7, 12, false).collect::<Vec<_>>(),
            [0..4, 4..6, 6..7, 7..11, 11..12]
        );
        assert_eq!(
            batch_ranges(&unembedded.files, 7, 12, true).collect::<Vec<_>>(),
            [0..4, 4..7, 7..11, 11..12]
        );

        let rows = unembedded.embed(&TextModel, commits).unwrap();
        assert_eq!(rows.len(), 12);
        for row in &rows {
            let expected = match row.kind {
                "commit" => text_vector(Input::Document {
                    text: &format!("{} title 0", row.key),
                    title: None,
                }),
                _ => text_vector(Input::Document {
                    text: &format!("{} content {}", row.key, row.ordinal),
                    title: Some(&format!("{} title {}", row.key, row.ordinal)),
                }),
            };
            assert_eq!(row.embedding, expected, "{} {}", row.key, row.ordinal);
        }
    }

    /// Counts tokens like [`TextModel`] and fails its one embedding pass.
    enum Broken {
        Fails,
        DropsAVector,
    }

    impl DocumentModel for Broken {
        fn token_count(&self, input: Input<'_>) -> gemlet::Result<usize> {
            TextModel.token_count(input)
        }

        fn max_tokens(&self) -> usize {
            TextModel.max_tokens()
        }

        fn embed(&self, _: &[Input<'_>]) -> Result<Vec<Vec<f32>>, Box<dyn Error>> {
            unreachable!("index writes embed through embed_batches")
        }

        fn embed_batches(
            &self,
            batches: &[Vec<Input<'_>>],
        ) -> Result<Vec<Vec<f32>>, Box<dyn Error>> {
            match self {
                Self::Fails => Err("fixture embedding failure".into()),
                Self::DropsAVector => {
                    let mut vectors = TextModel.embed_batches(batches)?;
                    vectors.pop();
                    Ok(vectors)
                }
            }
        }
    }

    const COUNT_MISMATCH: &str = "the model returned a different number of vectors than rows";

    #[test]
    fn pooled_rows_refuse_a_vector_count_that_differs_from_the_rows() {
        let mut unembedded = Unembedded::default();
        unembedded.push(
            (0..5)
                .map(|ordinal| unembedded_row("chunk", "a.rs", ordinal))
                .collect(),
        );
        let Err(error) = unembedded.embed(&Broken::DropsAVector, Vec::new()) else {
            panic!("a missing vector must fail the pass");
        };
        assert_eq!(error.to_string(), COUNT_MISMATCH);
    }

    fn embedding_rows(db: &Path) -> i64 {
        rusqlite::Connection::open(db)
            .unwrap()
            .query_row("SELECT count(*) FROM embeddings", [], |row| row.get(0))
            .unwrap()
    }

    #[test]
    fn a_failed_embedding_pass_writes_no_snapshot_or_rows() {
        let scratch = tempfile::tempdir().unwrap();
        let repository = scratch.path().join("repo");
        std::fs::create_dir(&repository).unwrap();
        git(&repository, &["init", "-q"]);
        std::fs::write(repository.join("a.rs"), "fn a() {}\n").unwrap();
        git(&repository, &["add", "."]);
        git(&repository, &["commit", "-qm", "initial"]);
        let db = scratch.path().join("index.db");
        let location = Location::open(&repository, Some(&db), false).unwrap();
        let identity = shared_checks::identity("one");
        let Err(error) = persist_with(
            &location,
            &Broken::Fails,
            &identity,
            64,
            ModelPolicy::RequireMatch,
            None,
            1_000,
        ) else {
            panic!("a failed embedding pass must not index");
        };
        assert_eq!(error.to_string(), "fixture embedding failure");
        let state = storage::read_state(location.target(), &location.key).unwrap();
        assert!(state.and_then(|state| state.snapshot).is_none());
        assert!(
            !db.exists(),
            "a failed first index must not create the database"
        );

        let Indexed {
            scratch,
            repository,
            location,
            identity,
            ..
        } = indexed();
        let db = scratch.path().join("index.db");
        let before = storage::read_state(location.target(), &location.key)
            .unwrap()
            .unwrap()
            .snapshot
            .unwrap();
        let rows = embedding_rows(&db);
        std::fs::write(repository.join("a.rs"), "fn changed() {}\n").unwrap();
        git(&repository, &["commit", "-qam", "change"]);
        let request = UpdateRequest {
            commit: Some("HEAD".into()),
            ..UpdateRequest::default()
        };
        for (model, message) in [
            (Broken::Fails, "fixture embedding failure"),
            (Broken::DropsAVector, COUNT_MISMATCH),
        ] {
            let Err(error) = update(&location, &model, &identity, &request, 2_000) else {
                panic!("a failed embedding pass must not update");
            };
            assert_eq!(error.to_string(), message);
            let after = storage::read_state(location.target(), &location.key)
                .unwrap()
                .unwrap()
                .snapshot
                .unwrap();
            assert_eq!(after.generation, before.generation);
            assert_eq!(after.files["a.rs"].sha256, before.files["a.rs"].sha256);
            assert_eq!(after.commits, before.commits);
            assert_eq!(embedding_rows(&db), rows);
        }
    }

    #[test]
    fn only_an_update_naming_a_commit_embeds_as_the_post_commit_hook() {
        use crate::model_settings::{Workload, WriteLoad};
        let foreground = named(&["a.rs"]);
        assert_eq!(foreground.load(), WriteLoad::Foreground);
        assert_eq!(foreground.workload(), Workload::Sustained);
        let hook = UpdateRequest {
            commit: Some("HEAD".into()),
            ..UpdateRequest::default()
        };
        assert_eq!(hook.load(), WriteLoad::PostCommit);
        assert_eq!(hook.workload(), Workload::OneShot);
    }

    #[test]
    fn full_index_budget_defaults_to_the_model_limit_and_refuses_more() {
        assert_eq!(index_budget(None, 512).unwrap(), 512);
        assert_eq!(index_budget(Some(256), 512).unwrap(), 256);
        assert_eq!(index_budget(Some(512), 512).unwrap(), 512);
        let err = index_budget(Some(2048), 512).unwrap_err();
        assert!(err.to_string().contains("limit of 512 tokens"), "{err}");
    }

    /// Counts tokens at any length, as the chunker needs to size whole files, and refuses to
    /// embed what the light model refuses: more than its token limit or a prompt over 32 KiB.
    struct LightModel(FixtureModel);

    impl DocumentModel for LightModel {
        fn token_count(&self, input: Input<'_>) -> gemlet::Result<usize> {
            self.0.token_count(input)
        }

        fn max_tokens(&self) -> usize {
            gemlet::Qqi::MAX_TOKENS
        }

        fn embed(&self, inputs: &[Input<'_>]) -> Result<Vec<Vec<f32>>, Box<dyn Error>> {
            for &input in inputs {
                let Input::Document { text, title } = input else {
                    panic!("index writes embed documents");
                };
                let prompt = format!("title: {} | text: {text}", title.unwrap_or("none"));
                let tokens = self.token_count(input)?;
                if prompt.len() > gemlet::Qqi::MAX_INPUT_BYTES || tokens > self.max_tokens() {
                    return Err(format!(
                        "the light model refuses {} bytes in {tokens} tokens",
                        prompt.len()
                    )
                    .into());
                }
            }
            self.0.embed(inputs)
        }
    }

    #[test]
    fn a_light_model_write_splits_files_past_its_input_limit_and_skips_long_subjects() {
        let over_limit = 2 * gemlet::Qqi::MAX_INPUT_BYTES;
        let paragraph = "Indexing splits this section into chunks before embedding it.\n";
        let section = paragraph.repeat(over_limit / paragraph.len());
        let markdown = format!("# Guide\n\n{section}\n## Details\n\n{section}");
        let scratch = tempfile::tempdir().unwrap();
        let repository = scratch.path().join("repo");
        std::fs::create_dir(&repository).unwrap();
        git(&repository, &["init", "-q"]);
        std::fs::write(repository.join("README.md"), &markdown).unwrap();
        std::fs::write(repository.join("NOTES"), &section).unwrap();
        git(&repository, &["add", "."]);
        git(&repository, &["commit", "-qm", "initial"]);
        // Redaction replaces subjects over 4 KiB, so this one stays under that and over 512 words.
        let subject = "long ".repeat(800);
        git(
            &repository,
            &["commit", "-q", "--allow-empty", "-m", &subject],
        );
        let db = scratch.path().join("index.db");
        let location = Location::open(&repository, Some(&db), false).unwrap();

        let report = persist_with(
            &location,
            &LightModel(FixtureModel::word_level()),
            &shared_checks::identity("light"),
            gemlet::Qqi::MAX_TOKENS,
            ModelPolicy::RequireMatch,
            None,
            1_000,
        )
        .unwrap();

        assert_eq!(
            (
                report.commit_subjects_embedded,
                report.skipped_commit_subjects
            ),
            (1, 1)
        );
        let connection = rusqlite::Connection::open(&db).unwrap();
        for path in ["README.md", "NOTES"] {
            let chunks: i64 = connection
                .query_row(
                    "SELECT count(*) FROM embeddings WHERE kind = 'chunk' AND key = ?1",
                    [path],
                    |row| row.get(0),
                )
                .unwrap();
            assert!(chunks > 2, "{path}: {chunks} chunks");
        }
    }

    fn git(repository: &Path, args: &[&str]) -> String {
        let output = Command::new("git")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env_remove("GIT_DIR")
            .env_remove("GIT_WORK_TREE")
            .env_remove("GIT_INDEX_FILE")
            .arg("-C")
            .arg(repository)
            .args([
                "-c",
                "user.name=fixture",
                "-c",
                "user.email=fixture@example.invalid",
            ])
            .args(args)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8(output.stdout).unwrap().trim().to_owned()
    }

    fn stored_files(location: &Location) -> Vec<String> {
        storage::read_state(location.target(), &location.key)
            .unwrap()
            .unwrap()
            .snapshot
            .unwrap()
            .files
            .into_keys()
            .collect()
    }

    /// A scratch repository with `a.rs` and `b.md` committed and fully indexed into a scratch
    /// SQLite database.
    struct Indexed {
        scratch: tempfile::TempDir,
        repository: std::path::PathBuf,
        location: Location,
        model: FixtureModel,
        identity: IndexIdentity,
    }

    fn indexed() -> Indexed {
        let scratch = tempfile::tempdir().unwrap();
        let repository = scratch.path().join("repo");
        std::fs::create_dir(&repository).unwrap();
        git(&repository, &["init", "-q"]);
        std::fs::write(repository.join("a.rs"), "fn a() {}\n").unwrap();
        std::fs::write(repository.join("b.md"), "# B\n").unwrap();
        git(&repository, &["add", "."]);
        git(&repository, &["commit", "-qm", "initial"]);
        let db = scratch.path().join("index.db");
        let location = Location::open(&repository, Some(&db), false).unwrap();
        let model = FixtureModel::word_level();
        let identity = shared_checks::identity("one");
        persist_with(
            &location,
            &model,
            &identity,
            64,
            ModelPolicy::RequireMatch,
            None,
            1_000,
        )
        .unwrap();
        Indexed {
            scratch,
            repository,
            location,
            model,
            identity,
        }
    }

    fn named(paths: &[&str]) -> UpdateRequest {
        UpdateRequest {
            files: paths.iter().map(|path| (*path).to_owned()).collect(),
            ..UpdateRequest::default()
        }
    }

    fn generation(location: &Location) -> i64 {
        storage::read_state(location.target(), &location.key)
            .unwrap()
            .unwrap()
            .snapshot
            .unwrap()
            .generation
    }

    #[test]
    fn a_rebuild_refuses_a_snapshot_that_moved_after_planning() {
        let Indexed {
            scratch: _scratch,
            location,
            model,
            identity,
            ..
        } = indexed();
        let planned = generation(&location);
        for stale in [0, planned + 1] {
            let Err(error) = persist_with(
                &location,
                &model,
                &identity,
                64,
                ModelPolicy::Replace,
                Some(stale),
                2_000,
            ) else {
                panic!("a rebuild planned at generation {stale} must not write");
            };
            assert!(
                error
                    .to_string()
                    .contains("snapshot changed while the rebuild was being planned"),
                "{error}"
            );
            assert_eq!(generation(&location), planned);
        }
        persist_with(
            &location,
            &model,
            &identity,
            64,
            ModelPolicy::Replace,
            Some(planned),
            2_000,
        )
        .unwrap();
        assert_eq!(generation(&location), planned + 1);
    }

    #[test]
    fn updates_named_files_and_commits_against_a_scratch_repository() {
        let Indexed {
            scratch: _scratch,
            repository,
            location,
            model,
            identity,
        } = indexed();
        assert_eq!(stored_files(&location), ["a.rs", "b.md"]);

        std::fs::write(repository.join("a.rs"), "fn changed() {}\n").unwrap();
        std::fs::write(repository.join("c.rs"), "fn c() {}\n").unwrap();
        std::fs::remove_file(repository.join("b.md")).unwrap();
        let request = named(&["a.rs", "missing.rs"]);
        let report =
            serde_json::to_value(update(&location, &model, &identity, &request, 2_000).unwrap())
                .unwrap();
        assert_eq!(report["files_embedded"], serde_json::json!(["a.rs"]));
        assert_eq!(report["unknown"], serde_json::json!(["missing.rs"]));
        let state = storage::read_state(location.target(), &location.key)
            .unwrap()
            .unwrap()
            .snapshot
            .unwrap();
        assert_eq!(state.files["a.rs"].sha256, sha256_hex(b"fn changed() {}\n"));
        assert_eq!(state.files["a.rs"].indexed_at, 2_000);
        assert!(state.files.contains_key("b.md") && !state.files.contains_key("c.rs"));
        assert!(repository.join(".git/cidx-update.lock").exists());

        git(&repository, &["add", "-A"]);
        git(&repository, &["commit", "-qm", "add c and remove b"]);
        let head = git(&repository, &["rev-parse", "HEAD"]);
        let committed = UpdateRequest {
            commit: Some("HEAD".into()),
            ..UpdateRequest::default()
        };
        let report = update(&location, &model, &identity, &committed, 3_000).unwrap();
        assert_eq!(
            report.summary(),
            "Updated the index: 1 files embedded, 1 removed, 1 unchanged, 1 commit subjects embedded.\n"
        );
        let report = serde_json::to_value(report).unwrap();
        assert_eq!(report["files_embedded"], serde_json::json!(["c.rs"]));
        assert_eq!(report["files_removed"], serde_json::json!(["b.md"]));
        assert_eq!(report["commit_subjects_embedded"], 1);
        let state = storage::read_state(location.target(), &location.key)
            .unwrap()
            .unwrap()
            .snapshot
            .unwrap();
        assert_eq!(stored_files(&location), ["a.rs", "c.rs"]);
        assert_eq!(state.chunks, state.file_chunks);
        assert_eq!(state.commits.len(), 2);
        let coverage = state.coverage.unwrap();
        assert_eq!(coverage.revision.as_deref(), Some(head.as_str()));
        assert_eq!(coverage.max_tokens, Some(64));
    }

    fn downgrade_to_schema_9(db: &Path) {
        rusqlite::Connection::open(db)
            .unwrap()
            .execute_batch(
                "ALTER TABLE edges DROP COLUMN imported;
                 ALTER TABLE edges DROP COLUMN exported;
                 PRAGMA user_version = 9;",
            )
            .unwrap();
    }

    fn downgrade_to_schema_5(db: &Path) {
        downgrade_to_schema_9(db);
        rusqlite::Connection::open(db)
            .unwrap()
            .execute_batch(
                "DROP TABLE snapshot_generation;
                 DROP TABLE repository_registry;
                 ALTER TABLE repositories DROP COLUMN vectors;
                 DROP TABLE directories;
                 ALTER TABLE repositories DROP COLUMN summaries;
                 PRAGMA user_version = 5;",
            )
            .unwrap();
    }

    fn downgrade_to_schema_4(db: &Path) {
        downgrade_to_schema_5(db);
        rusqlite::Connection::open(db)
            .unwrap()
            .execute_batch(
                "DROP TABLE edges;
                 ALTER TABLE files DROP COLUMN graph_rank;
                 ALTER TABLE repositories DROP COLUMN graph;
                 PRAGMA user_version = 4;",
            )
            .unwrap();
    }

    fn calls(location: &Location) -> Vec<(String, String)> {
        storage::read_graph(location.target(), &location.key)
            .unwrap()
            .edges
            .into_iter()
            .filter(|edge| edge.reference.kind == crate::graph::EdgeKind::Call)
            .map(|edge| (edge.from_path, edge.reference.target))
            .collect()
    }

    /// A manifest is not an indexed file, so an update that embeds nothing must still apply it. An
    /// index from before re-exports must read them on its first update.
    #[test]
    fn an_update_follows_changed_manifests_and_barrels() {
        let scratch = tempfile::tempdir().unwrap();
        let repository = scratch.path().join("repo");
        std::fs::create_dir_all(repository.join("kit")).unwrap();
        git(&repository, &["init", "-q"]);
        let save = |path: &str, text: &str| std::fs::write(repository.join(path), text).unwrap();
        save(
            "app.ts",
            "import { draw } from \"@fixture/kit\";\nfunction run() {\n  draw();\n}\n",
        );
        save("kit/index.ts", "export { draw } from \"./old\";\n");
        save("kit/old.ts", "export function draw() {}\n");
        save("kit/new.ts", "export function draw() {}\n");
        save("kit/package.json", "{");
        git(&repository, &["add", "."]);
        git(&repository, &["commit", "-qm", "initial"]);
        let db = scratch.path().join("index.db");
        let location = Location::open(&repository, Some(&db), false).unwrap();
        let model = FixtureModel::word_level();
        let identity = shared_checks::identity("one");
        let policy = ModelPolicy::RequireMatch;
        persist_with(&location, &model, &identity, 64, policy, None, 1_000).unwrap();
        let drawn = || {
            let graph = storage::read_graph(location.target(), &location.key).unwrap();
            let mut edges = graph.edges.into_iter();
            let edge = edges
                .find(|edge| edge.reference.kind == crate::graph::EdgeKind::Call)
                .unwrap();
            (edge.to_path, edge.resolution.as_str())
        };
        let updated = |written_at| {
            let request = UpdateRequest::default();
            let report = update(&location, &model, &identity, &request, written_at).unwrap();
            serde_json::to_value(report).unwrap()
        };
        assert_eq!(drawn().1, "name", "a malformed manifest names no package");

        save("kit/package.json", "{\"name\": \"@fixture/kit\"}");
        assert_eq!(updated(2_000)["files_embedded"], serde_json::json!([]));
        assert_eq!(drawn(), (Some("kit/old.ts".into()), "imported"));

        save("kit/index.ts", "export { draw } from \"./new\";\n");
        let report = updated(3_000);
        assert_eq!(
            report["files_embedded"],
            serde_json::json!(["kit/index.ts"])
        );
        assert_eq!(drawn(), (Some("kit/new.ts".into()), "imported"));

        downgrade_to_schema_9(&db);
        assert!(matches!(
            storage::read_graph(location.target(), &location.key)
                .err()
                .unwrap()
                .downcast_ref(),
            Some(storage::GraphFailure::GraphRequired)
        ));
        let report = updated(4_000);
        assert_eq!(report["files_embedded"], serde_json::json!([]));
        assert_eq!(report["graph_complete"], true);
        assert_eq!(drawn(), (Some("kit/new.ts".into()), "imported"));
    }

    /// After the schema 5 upgrade, an update limited to `b.py` must not read `c.py`'s new call
    /// from disk, because `c.py`'s stored hash and declarations describe its older content. The
    /// graph stays incomplete, unranked and unreadable while search keeps working, until an
    /// update re-embeds `c.py`.
    #[test]
    fn backfills_the_graph_only_from_content_matching_the_stored_hashes() {
        let scratch = tempfile::tempdir().unwrap();
        let repository = scratch.path().join("repo");
        std::fs::create_dir(&repository).unwrap();
        git(&repository, &["init", "-q"]);
        std::fs::write(repository.join("a.py"), "def a():\n    pass\n").unwrap();
        std::fs::write(repository.join("b.py"), "def b():\n    a()\n").unwrap();
        std::fs::write(repository.join("c.py"), "def c():\n    pass\n").unwrap();
        git(&repository, &["add", "."]);
        git(&repository, &["commit", "-qm", "initial"]);
        let db = scratch.path().join("index.db");
        let location = Location::open(&repository, Some(&db), false).unwrap();
        let model = FixtureModel::word_level();
        let identity = shared_checks::identity("one");
        persist_with(
            &location,
            &model,
            &identity,
            64,
            ModelPolicy::RequireMatch,
            None,
            1_000,
        )
        .unwrap();
        downgrade_to_schema_4(&db);
        let state = |location: &Location| {
            storage::read_state(location.target(), &location.key)
                .unwrap()
                .unwrap()
                .snapshot
                .unwrap()
        };
        assert!(!state(&location).graph);

        std::fs::write(repository.join("b.py"), "def b():\n    a()\n    c()\n").unwrap();
        std::fs::write(repository.join("c.py"), "def c():\n    b()\n").unwrap();
        let limited = UpdateRequest {
            files: vec!["b.py".into()],
            ..UpdateRequest::default()
        };
        let report =
            serde_json::to_value(update(&location, &model, &identity, &limited, 2_000).unwrap())
                .unwrap();
        assert_eq!(report["files_embedded"], serde_json::json!(["b.py"]));
        assert_eq!(
            (
                &report["graph_backfilled"],
                &report["graph_complete"],
                &report["graph_pending_files"]
            ),
            (
                &serde_json::json!(true),
                &serde_json::json!(false),
                &serde_json::json!(1)
            )
        );
        let partial = state(&location);
        assert!(!partial.graph);
        assert_eq!(partial.edges.calls, 2, "only b.py's calls are stored");
        assert!(matches!(
            storage::read_graph(location.target(), &location.key)
                .err()
                .unwrap()
                .downcast_ref(),
            Some(storage::GraphFailure::GraphRequired)
        ));
        let storage::Target::Sqlite(path) = location.target() else {
            unreachable!("the fixture uses SQLite")
        };
        let options = crate::retrieval::SearchOptions::default();
        let filter = options.validate().unwrap();
        let search = storage::read_sqlite(path, &location.key, &identity, |reader| {
            crate::retrieval::run_query(reader, "def", &[1.0, 0.0], &options, &filter)
        })
        .unwrap();
        let search = serde_json::to_value(search).unwrap();
        let files: Vec<&str> = search["hits"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|hit| hit["type"] == "file")
            .map(|hit| hit["path"].as_str().unwrap())
            .collect();
        assert_eq!(files.len(), 3, "search ignores the incomplete graph");

        let all = UpdateRequest::default();
        let report =
            serde_json::to_value(update(&location, &model, &identity, &all, 3_000).unwrap())
                .unwrap();
        assert_eq!(report["files_embedded"], serde_json::json!(["c.py"]));
        assert_eq!(report["graph_complete"], true);
        assert!(state(&location).graph);
        let mut found = calls(&location);
        found.sort();
        assert_eq!(
            found,
            [
                ("b.py".to_owned(), "a".to_owned()),
                ("b.py".to_owned(), "c".to_owned()),
                ("c.py".to_owned(), "b".to_owned()),
            ]
        );
    }

    /// Summaries follow the snapshot through a full index, a limited update that edits and
    /// deletes files, an update that drops newly excluded files, and the schema 6 upgrade, and a
    /// generated AGENTS.md reads as fresh until the code it describes changes.
    #[test]
    fn rebuilds_directory_summaries_with_each_snapshot_write() {
        let scratch = tempfile::tempdir().unwrap();
        let repository = scratch.path().join("repo");
        std::fs::create_dir_all(repository.join("src")).unwrap();
        std::fs::create_dir_all(repository.join("docs")).unwrap();
        git(&repository, &["init", "-q"]);
        std::fs::write(
            repository.join("src/lib.rs"),
            "fn alpha() {}
fn beta() {}
",
        )
        .unwrap();
        std::fs::write(
            repository.join("src/old.rs"),
            "fn old() {}
",
        )
        .unwrap();
        std::fs::write(
            repository.join("docs/guide.md"),
            "# Guide

How to use it.
",
        )
        .unwrap();
        git(&repository, &["add", "."]);
        git(&repository, &["commit", "-qm", "initial"]);
        let db = scratch.path().join("index.db");
        let location = Location::open(&repository, Some(&db), false).unwrap();
        let model = FixtureModel::word_level();
        let identity = shared_checks::identity("one");
        persist_with(
            &location,
            &model,
            &identity,
            64,
            ModelPolicy::RequireMatch,
            None,
            1_000,
        )
        .unwrap();
        let summaries =
            || storage::read_summaries(location.target(), &location.key).map(|s| s.directories);
        let indexed = summaries().unwrap();
        assert_eq!(indexed.keys().collect::<Vec<_>>(), [".", "docs", "src"]);
        assert_eq!(
            indexed["src"],
            "2 files (rs 2). Declares: alpha, old, beta."
        );
        assert_eq!(indexed["docs"], "1 file (md 1). Sections: Guide.");
        let stored = storage::read_summaries(location.target(), &location.key).unwrap();
        let agents_md = crate::intent::intent(&stored, crate::intent::DEFAULT_LIMIT).markdown;
        let fresh = crate::intent::drift(&stored.directories, &agents_md, "AGENTS.md".into(), 0.3);
        assert_eq!((fresh.fresh, fresh.stale), (3, 0));

        std::fs::write(
            repository.join("src/lib.rs"),
            "fn alpha() {}
fn beta() {}
fn gamma() {}
",
        )
        .unwrap();
        std::fs::remove_file(repository.join("src/old.rs")).unwrap();
        let limited = named(&["src/lib.rs", "src/old.rs"]);
        update(&location, &model, &identity, &limited, 2_000).unwrap();
        let updated = summaries().unwrap();
        assert_eq!(
            updated["src"],
            "1 file (rs 1). Declares: alpha, beta, gamma."
        );
        let stored = storage::read_summaries(location.target(), &location.key).unwrap();
        let drifted =
            crate::intent::drift(&stored.directories, &agents_md, "AGENTS.md".into(), 0.3);
        let statuses: Vec<(&str, crate::intent::DriftStatus)> = drifted
            .sections
            .iter()
            .map(|section| (section.path.as_str(), section.status))
            .collect();
        assert_eq!(
            statuses,
            [
                (".", crate::intent::DriftStatus::Fresh),
                ("docs", crate::intent::DriftStatus::Fresh),
                ("src", crate::intent::DriftStatus::Stale),
            ]
        );

        std::fs::write(repository.join(".indexignore"), "docs/\n").unwrap();
        update(
            &location,
            &model,
            &identity,
            &UpdateRequest::default(),
            3_000,
        )
        .unwrap();
        let excluded = summaries().unwrap();
        assert_eq!(excluded.keys().collect::<Vec<_>>(), [".", "src"]);
        assert_eq!(excluded["."], "1 subdirectory (src).");

        downgrade_to_schema_5(&db);
        assert!(matches!(
            summaries().unwrap_err().downcast_ref(),
            Some(storage::SummaryFailure::SummariesRequired)
        ));
        let status = health::status(&location).unwrap();
        assert!(!status.summaries);
        let report = serde_json::to_value(
            update(
                &location,
                &model,
                &identity,
                &UpdateRequest::default(),
                4_000,
            )
            .unwrap(),
        )
        .unwrap();
        assert_eq!(report["summaries_backfilled"], true);
        assert_eq!(report["files_embedded"], serde_json::json!([]));
        assert_eq!(summaries().unwrap(), excluded);
        let report = serde_json::to_value(
            update(
                &location,
                &model,
                &identity,
                &UpdateRequest::default(),
                5_000,
            )
            .unwrap(),
        )
        .unwrap();
        assert_eq!(report["summaries_backfilled"], false);
    }

    /// Runs the shared check policies on a fresh status, with the model check skipped.
    fn check(location: &Location, max_stale_files: Option<usize>) -> health::CheckReport {
        let status = health::status(location).unwrap();
        health::evaluate(
            &status,
            &health::ModelCheck::Skipped("the fixture model has no stored counterpart"),
            &health::CheckOptions { max_stale_files },
            0,
        )
    }

    fn outcome(report: &health::CheckReport, policy: &str) -> health::Outcome {
        report
            .results
            .iter()
            .find(|result| result.policy == policy)
            .unwrap()
            .outcome
    }

    #[test]
    fn subset_updates_leave_unrelated_drift_stale_and_keep_a_coverage_gap() {
        let Indexed {
            scratch,
            repository,
            location,
            model,
            identity,
        } = indexed();
        std::fs::write(repository.join("a.rs"), "fn changed() {}\n").unwrap();
        std::fs::write(repository.join("c.rs"), "fn c() {}\n").unwrap();
        std::fs::write(repository.join("e.md"), "# E\n").unwrap();
        std::fs::remove_file(repository.join("b.md")).unwrap();
        update(&location, &model, &identity, &named(&["a.rs"]), 2_000).unwrap();

        let status = health::status(&location).unwrap();
        assert_eq!(status.state, health::Condition::Stale, "{}", status.reason);
        let default = check(&location, None);
        assert!(default.passed, "{}", default.text());
        assert_eq!(outcome(&default, "coverage"), health::Outcome::Pass);
        assert_eq!(outcome(&default, "freshness"), health::Outcome::Fail);
        assert!(check(&location, Some(3)).passed);
        let strict = check(&location, Some(2));
        assert!(!strict.passed);
        assert_eq!(outcome(&strict, "coverage"), health::Outcome::Pass);
        assert_eq!(outcome(&strict, "freshness"), health::Outcome::Fail);

        // A write that stored one file fewer than the eligible files it recorded.
        rusqlite::Connection::open(scratch.path().join("index.db"))
            .unwrap()
            .execute(
                "UPDATE repositories SET eligible_files = eligible_files + 1 WHERE root = ?1",
                [&location.key],
            )
            .unwrap();
        let gap = |location: &Location| {
            let status = health::status(location).unwrap();
            assert_eq!(
                status.state,
                health::Condition::Partial,
                "{}",
                status.reason
            );
            let report = check(location, None);
            assert!(!report.passed, "{}", report.text());
            assert_eq!(outcome(&report, "coverage"), health::Outcome::Fail);
        };
        gap(&location);
        std::fs::write(repository.join("d.rs"), "fn d() {}\n").unwrap();
        update(&location, &model, &identity, &named(&["c.rs"]), 3_000).unwrap();
        gap(&location);

        update(
            &location,
            &model,
            &identity,
            &UpdateRequest::default(),
            4_000,
        )
        .unwrap();
        let status = health::status(&location).unwrap();
        assert_eq!(
            status.state,
            health::Condition::Current,
            "{}",
            status.reason
        );
        assert!(check(&location, Some(0)).passed);
    }

    #[test]
    fn advances_the_revision_only_when_an_update_leaves_nothing_unprocessed() {
        let Indexed {
            scratch,
            repository,
            location,
            model,
            identity,
        } = indexed();
        let initial = git(&repository, &["rev-parse", "HEAD"]);
        std::fs::write(repository.join("a.rs"), "fn changed() {}\n").unwrap();
        std::fs::write(repository.join("c.rs"), "fn c() {}\n").unwrap();
        git(&repository, &["add", "."]);
        git(&repository, &["commit", "-qm", "change a and add c"]);
        let head = git(&repository, &["rev-parse", "HEAD"]);

        let report = serde_json::to_value(
            update(&location, &model, &identity, &named(&["a.rs"]), 2_000).unwrap(),
        )
        .unwrap();
        assert_eq!(report["unprocessed_files"], 1);
        assert_eq!(report["revision"], head.as_str());
        let status = health::status(&location).unwrap();
        assert_eq!(
            status.coverage.as_ref().unwrap().revision.as_deref(),
            Some(initial.as_str())
        );
        assert_eq!(status.revision_matches_head, Some(false));
        let report = check(&location, None);
        assert_eq!(outcome(&report, "revision"), health::Outcome::Fail);
        let file_revision = |path: &str| -> Option<String> {
            rusqlite::Connection::open(scratch.path().join("index.db"))
                .unwrap()
                .query_row(
                    "SELECT revision FROM files WHERE root = ?1 AND path = ?2",
                    [location.key.as_str(), path],
                    |row| row.get(0),
                )
                .unwrap()
        };
        assert_eq!(file_revision("a.rs").as_deref(), Some(head.as_str()));
        assert_eq!(file_revision("b.md").as_deref(), Some(initial.as_str()));

        let committed = UpdateRequest {
            commit: Some("HEAD".into()),
            ..UpdateRequest::default()
        };
        let report =
            serde_json::to_value(update(&location, &model, &identity, &committed, 3_000).unwrap())
                .unwrap();
        assert_eq!(report["unprocessed_files"], 0);
        let status = health::status(&location).unwrap();
        assert_eq!(
            status.state,
            health::Condition::Current,
            "{}",
            status.reason
        );
        assert_eq!(status.revision_matches_head, Some(true));
        assert!(check(&location, Some(0)).passed);
    }

    /// The fixture model with a smaller token limit.
    struct Limited<'a>(&'a FixtureModel, usize);

    impl DocumentModel for Limited<'_> {
        fn token_count(&self, input: Input<'_>) -> gemlet::Result<usize> {
            self.0.token_count(input)
        }

        fn max_tokens(&self) -> usize {
            self.1
        }

        fn embed(&self, inputs: &[Input<'_>]) -> Result<Vec<Vec<f32>>, Box<dyn Error>> {
            self.0.embed(inputs)
        }
    }

    #[test]
    fn update_refuses_a_recorded_budget_above_the_model_limit() {
        let indexed = indexed();
        let generation = || {
            storage::read_state(indexed.location.target(), &indexed.location.key)
                .unwrap()
                .and_then(|state| state.snapshot)
                .unwrap()
                .generation
        };
        let before = generation();
        std::fs::write(indexed.repository.join("a.rs"), "fn changed() {}\n").unwrap();
        let Err(refused) = update(
            &indexed.location,
            &Limited(&indexed.model, 32),
            &indexed.identity,
            &UpdateRequest::default(),
            2_000,
        ) else {
            panic!("an update above the model limit must fail");
        };
        assert!(
            refused
                .to_string()
                .contains("more than the index model's limit of 32 tokens"),
            "{refused}"
        );
        assert_eq!(generation(), before);
        update(
            &indexed.location,
            &Limited(&indexed.model, 64),
            &indexed.identity,
            &UpdateRequest::default(),
            2_000,
        )
        .unwrap();
    }

    #[test]
    fn updates_with_the_recorded_budget_and_refuses_another() {
        let coverage = |max_tokens, chunker_version| storage::StoredCoverage {
            revision: None,
            rules_sha256: String::new(),
            eligible_files: 0,
            indexed_files: 0,
            indexed_at: None,
            updated_at: None,
            max_tokens,
            chunker_version,
        };
        let current = coverage(Some(512), Some(chunks::CHUNKER_VERSION));
        assert_eq!(update_budget(&current, None).unwrap(), 512);
        assert_eq!(update_budget(&current, Some(512)).unwrap(), 512);
        let refused = update_budget(&current, Some(2048)).unwrap_err();
        assert!(refused.to_string().contains("512"), "{refused}");
        let older = coverage(Some(512), Some(chunks::CHUNKER_VERSION - 1));
        assert!(update_budget(&older, None).is_err());
        assert!(update_budget(&coverage(None, None), None).is_err());
    }
}
