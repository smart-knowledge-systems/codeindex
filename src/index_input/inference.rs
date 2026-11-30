use std::{error::Error, io, path::Path};

use gemlet::{BatchOptions, FullEmbedder, FullOptions, Input};
use serde::Serialize;

use crate::{
    chunks, commits,
    storage::{self, IndexIdentity, IndexedEmbedding},
    walker,
};

const BATCH_SIZE: usize = 4;
const DIMENSIONS: usize = 768;

pub(crate) enum IndexTarget<'a> {
    Sqlite(&'a Path),
    Postgres(&'a str),
}

#[derive(Serialize)]
pub(crate) struct IndexReport {
    sources: walker::ScanReport,
    chunks_embedded: usize,
    commit_subjects_embedded: usize,
    skipped_commit_subjects: usize,
    backend: String,
    model_fingerprint: String,
    dimensions: usize,
}

pub(crate) fn persist(
    root: &Path,
    model_dir: Option<&Path>,
    max_tokens: usize,
    target: IndexTarget<'_>,
) -> Result<IndexReport, Box<dyn Error>> {
    let root = root.canonicalize()?;
    let key = root
        .to_str()
        .ok_or_else(|| io::Error::other("the repository root must be valid UTF-8"))?;
    let model = FullEmbedder::load(FullOptions {
        model_dir,
        ..FullOptions::default()
    })?;
    let metadata = model
        .identity()
        .ok_or_else(|| io::Error::other("gemlet model identity is missing"))?;
    let identity = IndexIdentity {
        backend: metadata.backend.clone(),
        fingerprint: metadata.fingerprint.clone(),
        dimensions: DIMENSIONS,
    };

    let mut rows = Vec::new();
    let sources = walker::visit(&root, |path, source| {
        let report = chunks::extract(source, max_tokens, |title, text| {
            model.token_count(Input::Document {
                text,
                title: Some(title),
            })
        })
        .map_err(|error| io::Error::other(format!("could not chunk {path}: {error}")))?;
        for (batch_index, windows) in report.chunks.chunks(BATCH_SIZE).enumerate() {
            let inputs: Vec<_> = windows
                .iter()
                .map(|window| Input::Document {
                    text: &source[window.start_byte..window.end_byte],
                    title: Some(&window.document_title),
                })
                .collect();
            let embeddings = embed(&model, &inputs)?;
            for (index, (window, embedding)) in windows.iter().zip(embeddings).enumerate() {
                rows.push(IndexedEmbedding {
                    kind: "chunk",
                    key: path.to_owned(),
                    ordinal: batch_index * BATCH_SIZE + index,
                    title: window.document_title.clone(),
                    start_line: Some(window.start_line),
                    end_line: Some(window.end_line),
                    embedding,
                });
            }
        }
        Ok(())
    })?;
    let chunks_embedded = rows.len();

    let commits = commits::recent(&root, super::RECENT_COMMITS)?;
    let retrieved = commits.len();
    let mut subjects = Vec::with_capacity(retrieved);
    for commit in commits {
        let (hash, subject) = commit.into_redacted();
        if !subject.is_empty()
            && model.token_count(Input::Document {
                text: &subject,
                title: None,
            })? <= FullEmbedder::MAX_TOKENS
        {
            subjects.push((hash, subject));
        }
    }
    for batch in subjects.chunks(BATCH_SIZE) {
        let inputs: Vec<_> = batch
            .iter()
            .map(|(_, subject)| Input::Document {
                text: subject,
                title: None,
            })
            .collect();
        for ((hash, subject), embedding) in batch.iter().zip(embed(&model, &inputs)?) {
            rows.push(IndexedEmbedding {
                kind: "commit",
                key: hash.clone(),
                ordinal: 0,
                title: subject.clone(),
                start_line: None,
                end_line: None,
                embedding,
            });
        }
    }

    match target {
        IndexTarget::Sqlite(path) => storage::write_sqlite(path, key, &identity, &rows)?,
        IndexTarget::Postgres(connection) => {
            storage::write_postgres(connection, key, &identity, &rows)?
        }
    }
    Ok(IndexReport {
        sources,
        chunks_embedded,
        commit_subjects_embedded: subjects.len(),
        skipped_commit_subjects: retrieved - subjects.len(),
        backend: identity.backend,
        model_fingerprint: identity.fingerprint,
        dimensions: identity.dimensions,
    })
}

fn embed(model: &FullEmbedder, inputs: &[Input<'_>]) -> Result<Vec<Vec<f32>>, Box<dyn Error>> {
    let result = model.embed(
        inputs,
        BatchOptions {
            batch_size: BATCH_SIZE,
            dimensions: DIMENSIONS,
        },
    )?;
    if result.embeddings.len() != inputs.len() {
        return Err(io::Error::other(
            "gemlet returned a different number of embeddings than inputs",
        )
        .into());
    }
    Ok(result.embeddings)
}
