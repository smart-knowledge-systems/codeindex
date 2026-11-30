use std::{error::Error, io, path::Path};

use gemlet::{BatchOptions, FullBackend, FullEmbedder, FullOptions, Input};

use crate::{models::CachedModel, storage::IndexIdentity};

pub(crate) const BATCH_SIZE: usize = 4;
const DIMENSIONS: usize = 768;

pub(crate) fn load(
    model_dir: Option<&Path>,
) -> Result<(FullEmbedder, IndexIdentity), Box<dyn Error>> {
    let cached = match model_dir {
        Some(_) => None,
        None => CachedModel::find(),
    };
    if let Some(cached) = &cached {
        cached.verify_files()?;
    }
    let options = FullOptions {
        model_dir: model_dir.or(cached.as_ref().map(CachedModel::path)),
        ..FullOptions::default()
    };
    let device = device_identity(options.backend)?;
    let model = FullEmbedder::load(options)?;
    let metadata = model
        .identity()
        .ok_or_else(|| io::Error::other("gemlet model identity is missing"))?;
    let origin = match (model_dir, &cached) {
        (Some(_), _) => "the explicit model directory",
        (None, Some(_)) => "the default cidx model cache",
        (None, None) => "Ollama or Hugging Face discovery",
    };
    let identity = IndexIdentity {
        backend: format!("{}/{device}", metadata.backend),
        fingerprint: metadata.fingerprint.clone(),
        dimensions: DIMENSIONS,
        source: format!("{} from {origin}", model.source_label()),
    };
    Ok((model, identity))
}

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

pub(crate) fn embed(
    model: &FullEmbedder,
    inputs: &[Input<'_>],
) -> Result<Vec<Vec<f32>>, Box<dyn Error>> {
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
