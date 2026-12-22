#[cfg(feature = "inference")]
mod inference;
#[cfg(all(feature = "inference", test))]
pub(crate) use inference::FixtureModel;
#[cfg(feature = "inference")]
pub(crate) use inference::{
    DocumentModel, check_update, index_budget, persist, persist_with, update,
};

#[cfg(feature = "inference")]
/// The files an update considers. With neither field set, it considers every file.
#[derive(Default)]
pub(crate) struct UpdateRequest {
    pub(crate) files: Vec<String>,
    /// A revision whose changed files, against its first parent, join `files`.
    pub(crate) commit: Option<String>,
    /// The chunk token budget, which must equal the one the snapshot recorded. `None` uses it.
    pub(crate) max_tokens: Option<usize>,
}

#[cfg(feature = "inference")]
impl UpdateRequest {
    /// The post-commit hook is the caller that names a commit, so such an update embeds as a
    /// background write.
    pub(crate) fn load(&self) -> crate::model_settings::WriteLoad {
        match self.commit {
            Some(_) => crate::model_settings::WriteLoad::PostCommit,
            None => crate::model_settings::WriteLoad::Foreground,
        }
    }

    /// The post-commit hook's update is brief background work, and any other update can embed
    /// a whole tree.
    pub(crate) fn workload(&self) -> crate::model_settings::Workload {
        match self.commit {
            Some(_) => crate::model_settings::Workload::OneShot,
            None => crate::model_settings::Workload::Sustained,
        }
    }
}

use std::{error::Error, io, path::Path};

use gemlet::FullTokenizer;
use serde::Serialize;

use crate::{chunks, commits, graph, walker};

const RECENT_COMMITS: usize = 20;

#[derive(Serialize)]
pub(super) struct IndexPreview<'a> {
    tokenizer_sha256: &'a str,
    sources: walker::ScanReport,
    files_with_chunks: usize,
    files_with_syntax_errors: usize,
    chunks: usize,
    document_tokens: usize,
    commit_subjects: usize,
    /// Edges the index would store, resolved against the scanned files.
    edges: crate::storage::EdgeCounts,
}

#[cfg(feature = "inference")]
pub(crate) fn require_token_budget(stored: usize, requested: Option<usize>) -> io::Result<usize> {
    match requested {
        Some(requested) if requested != stored => Err(io::Error::other(format!(
            "--max-tokens {requested} differs from the {stored} the index was built with. Omit it, or run cidx index --max-tokens {requested} to rebuild"
        ))),
        _ => Ok(stored),
    }
}

/// Refuses a recorded budget that exceeds what the index model embeds. Only a rebuild can
/// change a snapshot's budget.
#[cfg(feature = "inference")]
pub(crate) fn require_within_limit(budget: usize, limit: usize) -> io::Result<usize> {
    if budget <= limit {
        return Ok(budget);
    }
    Err(io::Error::other(format!(
        "the index was chunked with {budget} tokens per chunk, more than the index model's limit of {limit} tokens. Run cidx index to rebuild it within the limit"
    )))
}

pub(super) fn preview<'a>(
    root: &Path,
    tokenizer: &'a FullTokenizer,
    max_tokens: usize,
) -> Result<IndexPreview<'a>, Box<dyn Error>> {
    let root = walker::ScanRoot::open(root)?;
    let mut files_with_chunks = 0;
    let mut files_with_syntax_errors = 0;
    let mut chunks = 0;
    let mut document_tokens = 0;
    let mut files = std::collections::BTreeSet::new();
    let mut declarations = Vec::new();
    let mut references = Vec::new();
    let sources = root.visit(|path, source| {
        let report = chunks::with_tokenizer(Path::new(path), source, max_tokens, tokenizer)
            .map_err(|error| io::Error::other(format!("could not chunk {path}: {error}")))?;
        let (count, tokens) = report.totals();
        files.insert(path.to_owned());
        declarations.extend(
            report
                .chunks
                .iter()
                .filter_map(|chunk| Some((path.to_owned(), chunk.symbol()?.to_owned()))),
        );
        references.push((path.to_owned(), report.references));
        files_with_chunks += usize::from(count > 0);
        files_with_syntax_errors += usize::from(report.has_syntax_errors);
        chunks += count;
        document_tokens += tokens;
        Ok(())
    })?;
    let commit_subjects = commits::recent_pinned(&root, RECENT_COMMITS)?.len();
    let edges = graph::resolve(
        &files,
        &sources.packages(),
        &graph::Declarations::new(declarations),
        &references,
    );
    Ok(IndexPreview {
        tokenizer_sha256: tokenizer.fingerprint(),
        sources,
        files_with_chunks,
        files_with_syntax_errors,
        chunks,
        document_tokens,
        commit_subjects,
        edges: crate::storage::EdgeCounts::from_edges(&edges),
    })
}
