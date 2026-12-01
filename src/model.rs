use std::{error::Error, io, path::Path};

use gemlet::{BatchOptions, FullBackend, FullEmbedder, FullOptions, Input};

use crate::{
    model_settings::{ModelRef, ModelSettings},
    models::{CachedModel, ModelBackend, ModelMetadata, NotInstalled},
    storage::{IndexIdentity, QueryPairing},
};

pub(crate) const BATCH_SIZE: usize = 4;
const DIMENSIONS: usize = 768;

/// A loaded embedding model of either backend.
pub(crate) struct Embedder {
    engine: Engine,
    max_tokens: usize,
}

enum Engine {
    Full(Box<FullEmbedder>),
    Qqi(Box<gemlet::Qqi>),
    /// Counts tokens with the synthetic tokenizer and gives every input the same vector.
    #[cfg(test)]
    Fixture(Box<gemlet::FullTokenizer>),
}

/// The longest input a package's model embeds: its declared limit, capped by its runtime's.
pub(crate) fn token_limit(metadata: &ModelMetadata) -> usize {
    let runtime = match metadata.backend.unwrap_or_default() {
        ModelBackend::Full => FullEmbedder::MAX_TOKENS,
        ModelBackend::Qqi => gemlet::Qqi::MAX_TOKENS,
    };
    metadata
        .max_tokens
        .and_then(|declared| usize::try_from(declared).ok())
        .map_or(runtime, |declared| declared.min(runtime))
}

impl Embedder {
    pub(crate) fn token_count(&self, input: Input<'_>) -> gemlet::Result<usize> {
        match &self.engine {
            Engine::Full(model) => model.token_count(input),
            Engine::Qqi(model) => model.token_count(input),
            #[cfg(test)]
            Engine::Fixture(tokenizer) => tokenizer.token_count(input),
        }
    }

    /// The longest input the model embeds, prompt and special tokens included.
    pub(crate) fn max_tokens(&self) -> usize {
        self.max_tokens
    }

    pub(crate) fn embed(&self, inputs: &[Input<'_>]) -> Result<Vec<Vec<f32>>, Box<dyn Error>> {
        let options = BatchOptions {
            batch_size: BATCH_SIZE,
            dimensions: DIMENSIONS,
        };
        let result = match &self.engine {
            Engine::Full(model) => model.embed(inputs, options)?,
            Engine::Qqi(model) => model.embed(inputs, options)?,
            #[cfg(test)]
            Engine::Fixture(_) => {
                return Ok(inputs.iter().map(|_| vec![1.0, 0.0]).collect());
            }
        };
        if result.embeddings.len() != inputs.len() {
            return Err(io::Error::other(
                "gemlet returned a different number of embeddings than inputs",
            )
            .into());
        }
        Ok(result.embeddings)
    }
}

/// Loads the model that writes the index. `model_dir` replaces its package with a full model
/// directory.
pub(crate) fn load_index(
    settings: &ModelSettings,
    model_dir: Option<&Path>,
) -> Result<(Embedder, IndexIdentity), Box<dyn Error>> {
    let (embedder, identity, _) = load(&settings.index_model.value, model_dir)?;
    Ok((embedder, identity))
}

/// Loads the model that embeds queries. A query model other than the index model carries the
/// index models it declares it can search.
pub(crate) fn load_query(
    settings: &ModelSettings,
    model_dir: Option<&Path>,
) -> Result<(Embedder, IndexIdentity), Box<dyn Error>> {
    if !settings.is_split() {
        return load_index(settings, model_dir);
    }
    let query = &settings.query_model.value;
    let (embedder, mut identity, metadata) = load(query, None)?;
    identity.pairing = Some(QueryPairing {
        model: query.to_string(),
        index_model: settings.index_model.value.to_string(),
        compatible: metadata.query_compatible_with,
    });
    Ok((embedder, identity))
}

fn load(
    model: &ModelRef,
    model_dir: Option<&Path>,
) -> Result<(Embedder, IndexIdentity, ModelMetadata), Box<dyn Error>> {
    if let Some(model_dir) = model_dir {
        let (engine, identity) = load_full(Some(model_dir), "the explicit model directory")?;
        return Ok(loaded(engine, identity, ModelMetadata::default()));
    }
    let cached = match CachedModel::locate(model)? {
        None if !model.is_default() => return Err(NotInstalled(model.clone()).into()),
        cached => cached,
    };
    let Some(cached) = cached else {
        let (engine, identity) = load_full(None, "Ollama or Hugging Face discovery")?;
        return Ok(loaded(engine, identity, ModelMetadata::default()));
    };
    cached.verify_files()?;
    let metadata = cached.metadata()?;
    #[cfg(test)]
    if let Some((engine, identity)) = load_fixture(model, cached.path())? {
        return Ok(loaded(engine, identity, metadata));
    }
    let (engine, identity) = match metadata.backend.unwrap_or_default() {
        ModelBackend::Full if model.is_default() => {
            load_full(Some(cached.path()), "the default cidx model cache")?
        }
        ModelBackend::Full => load_full(
            Some(cached.path()),
            &format!("model {model} in the cidx model cache"),
        )?,
        ModelBackend::Qqi => load_qqi(model, cached.path())?,
    };
    Ok(loaded(engine, identity, metadata))
}

fn loaded(
    engine: Engine,
    identity: IndexIdentity,
    metadata: ModelMetadata,
) -> (Embedder, IndexIdentity, ModelMetadata) {
    let embedder = Embedder {
        engine,
        max_tokens: token_limit(&metadata),
    };
    (embedder, identity, metadata)
}

fn load_full(
    model_dir: Option<&Path>,
    origin: &str,
) -> Result<(Engine, IndexIdentity), Box<dyn Error>> {
    let options = FullOptions {
        model_dir,
        ..FullOptions::default()
    };
    let device = device_identity(options.backend)?;
    let model = FullEmbedder::load(options)?;
    let metadata = model
        .identity()
        .ok_or_else(|| io::Error::other("gemlet model identity is missing"))?;
    let identity = IndexIdentity {
        backend: format!("{}/{device}", metadata.backend),
        fingerprint: metadata.fingerprint.clone(),
        dimensions: DIMENSIONS,
        source: format!("{} from {origin}", model.source_label()),
        pairing: None,
    };
    Ok((Engine::Full(Box::new(model)), identity))
}

fn load_qqi(model: &ModelRef, path: &Path) -> Result<(Engine, IndexIdentity), Box<dyn Error>> {
    let qqi = gemlet::Qqi::load(Some(path), true)?;
    let fingerprint = qqi
        .identity()
        .ok_or_else(|| io::Error::other("gemlet model identity is missing"))?
        .fingerprint
        .clone();
    let identity = IndexIdentity {
        // QQI computes on the CPU, so its vectors depend on the architecture alone.
        backend: format!("qqi/cpu/{}", std::env::consts::ARCH),
        fingerprint,
        dimensions: DIMENSIONS,
        source: format!("QQI model {model} from the cidx model cache"),
        pairing: None,
    };
    Ok((Engine::Qqi(Box::new(qqi)), identity))
}

/// Loads a package that [`crate::models::install_fixture`] wrote as the fixture model, which
/// each package name and version identifies by its own fingerprint.
#[cfg(test)]
fn load_fixture(
    model: &ModelRef,
    path: &Path,
) -> Result<Option<(Engine, IndexIdentity)>, Box<dyn Error>> {
    let tokenizer = path.join(crate::models::FIXTURE_TOKENIZER);
    if !tokenizer.is_file() {
        return Ok(None);
    }
    let identity = IndexIdentity {
        backend: "fixture".into(),
        fingerprint: fixture_fingerprint(model),
        dimensions: 2,
        source: format!("fixture model {model}"),
        pairing: None,
    };
    let tokenizer = gemlet::FullTokenizer::from_file(&tokenizer)?;
    Ok(Some((Engine::Fixture(Box::new(tokenizer)), identity)))
}

#[cfg(test)]
pub(crate) fn fixture_fingerprint(model: &ModelRef) -> String {
    crate::source::sha256_hex(model.to_string().as_bytes())
}

#[cfg(test)]
mod end_to_end_tests;

fn device_identity(backend: FullBackend) -> io::Result<String> {
    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    {
        // Match the pinned gemlet device selection so CPU and Metal never share an index.
        let device = match backend {
            FullBackend::Mlx => "gpu",
            FullBackend::Candle if std::env::var("GEMMA_DEVICE").as_deref() == Ok("cpu") => "cpu",
            FullBackend::Candle => "metal",
        };
        let output = std::process::Command::new("/usr/sbin/sysctl")
            .args(["-n", "machdep.cpu.brand_string"])
            .output()?;
        let chip = std::str::from_utf8(&output.stdout).map_err(io::Error::other)?;
        if !output.status.success() || chip.trim().is_empty() {
            return Err(io::Error::other(
                "could not identify the Apple Silicon chip",
            ));
        }
        Ok(format!("{device}/{}", chip.trim()))
    }
    #[cfg(not(all(target_os = "macos", target_arch = "aarch64")))]
    match backend {
        FullBackend::Candle => Ok(format!("cpu/{}", std::env::consts::ARCH)),
        FullBackend::Mlx => Err(io::Error::other("MLX requires Apple Silicon")),
    }
}
