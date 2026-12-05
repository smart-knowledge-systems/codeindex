use std::{
    any::Any,
    error::Error,
    io,
    panic::{self, AssertUnwindSafe},
    path::Path,
    sync::atomic::{AtomicBool, AtomicUsize, Ordering},
    thread,
};

use gemlet::{BatchOptions, Embeddings, FullBackend, FullEmbedder, FullOptions, Input};

use crate::{
    model_settings::{
        ModelRef, ModelSettings, QQI_DEVICE_ENV, QqiDevice, Workload, WriteLoad, embed_threads,
        qqi_device,
    },
    models::{CachedModel, ModelBackend, ModelMetadata, NotInstalled},
    storage::{IndexIdentity, QueryPairing},
};

pub(crate) const BATCH_SIZE: usize = 4;
const DIMENSIONS: usize = 768;
const OPTIONS: BatchOptions = BatchOptions {
    batch_size: BATCH_SIZE,
    dimensions: DIMENSIONS,
};

/// A loaded embedding model of either backend.
pub(crate) struct Embedder {
    engine: Engine,
    max_tokens: usize,
    load: WriteLoad,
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

    pub(crate) fn batches_across_files(&self) -> bool {
        matches!(&self.engine, Engine::Qqi(model) if model.device() == gemlet::QqiDevice::Mlx)
    }

    pub(crate) fn embed(&self, inputs: &[Input<'_>]) -> Result<Vec<Vec<f32>>, Box<dyn Error>> {
        let result = match &self.engine {
            Engine::Full(model) => model.embed(inputs, OPTIONS)?,
            Engine::Qqi(model) => model.embed(inputs, OPTIONS)?,
            #[cfg(test)]
            Engine::Fixture(_) => return Ok(fixture_vectors(inputs)),
        };
        Ok(vectors(inputs.len(), result)?)
    }

    /// The model for a write of this kind, which sets its default embedding threads.
    pub(crate) fn with_load(self, load: WriteLoad) -> Self {
        Self { load, ..self }
    }

    /// Embeds each batch as one model call and returns every input's vector in input order. An
    /// engine that embeds each input on its own on the CPU runs its batches on [`embed_threads`]
    /// threads without changing a vector. The full model and QQI on MLX run them one after
    /// another, each batch a single call to the device.
    pub(crate) fn embed_batches(
        &self,
        batches: &[Vec<Input<'_>>],
    ) -> Result<Vec<Vec<f32>>, Box<dyn Error>> {
        let threads = embed_threads(self.load)?.value.get();
        let embedded = match self.independent() {
            Some(engine) => in_parallel(batches, threads, |inputs| engine.embed(inputs))
                .map_err(|error| -> Box<dyn Error> { error })?,
            None => batches
                .iter()
                .map(|inputs| self.embed(inputs))
                .collect::<Result<_, _>>()?,
        };
        Ok(embedded.into_iter().flatten().collect())
    }

    fn independent(&self) -> Option<Independent<'_>> {
        match &self.engine {
            Engine::Full(_) => None,
            Engine::Qqi(model) => model.cpu().map(Independent::Qqi),
            #[cfg(test)]
            Engine::Fixture(_) => Some(Independent::Fixture),
        }
    }
}

/// A CPU engine whose vector for an input cannot depend on what shares its batch or thread.
#[derive(Clone, Copy)]
enum Independent<'a> {
    Qqi(gemlet::CpuQqi<'a>),
    #[cfg(test)]
    Fixture,
}

impl Independent<'_> {
    fn embed(self, inputs: &[Input<'_>]) -> Result<Vec<Vec<f32>>, Box<dyn Error + Send + Sync>> {
        match self {
            Self::Qqi(model) => Ok(vectors(inputs.len(), model.embed(inputs, OPTIONS)?)?),
            #[cfg(test)]
            Self::Fixture => Ok(fixture_vectors(inputs)),
        }
    }
}

#[cfg(test)]
fn fixture_vectors(inputs: &[Input<'_>]) -> Vec<Vec<f32>> {
    inputs.iter().map(|_| vec![1.0, 0.0]).collect()
}

fn vectors(inputs: usize, result: Embeddings) -> io::Result<Vec<Vec<f32>>> {
    if result.embeddings.len() != inputs {
        return Err(io::Error::other(
            "gemlet returned a different number of embeddings than inputs",
        ));
    }
    Ok(result.embeddings)
}

/// Runs `run` on every item across up to `workers` threads, each taking the next unclaimed item,
/// and returns the results in item order. One item or one worker runs on the calling thread. A
/// panic in `run` counts as that item's failure. After a failure no new item starts, and the
/// first failure in item order is returned.
fn in_parallel<T: Sync, R: Send, E: Send + From<String>>(
    items: &[T],
    workers: usize,
    run: impl Fn(&T) -> Result<R, E> + Sync,
) -> Result<Vec<R>, E> {
    let next = AtomicUsize::new(0);
    let failed = AtomicBool::new(false);
    let work = || {
        let mut done = Vec::new();
        while !failed.load(Ordering::Relaxed) {
            let index = next.fetch_add(1, Ordering::Relaxed);
            let Some(item) = items.get(index) else { break };
            // A panic fails the whole call, so no state it leaves behind reaches a result.
            let result = panic::catch_unwind(AssertUnwindSafe(|| run(item)))
                .unwrap_or_else(|payload| Err(worker_panic(payload.as_ref())));
            failed.fetch_or(result.is_err(), Ordering::Relaxed);
            done.push((index, result));
        }
        done
    };
    let mut done: Vec<(usize, Result<R, E>)> = match workers.min(items.len()) {
        0 | 1 => work(),
        workers => thread::scope(|scope| {
            let handles: Vec<_> = (0..workers).map(|_| scope.spawn(work)).collect();
            handles
                .into_iter()
                .flat_map(|handle| {
                    handle.join().unwrap_or_else(|payload| {
                        vec![(items.len(), Err(worker_panic(payload.as_ref())))]
                    })
                })
                .collect()
        }),
    };
    // Items are claimed in order and every claimed item finishes, so the results before the
    // first failure form an unbroken prefix.
    done.sort_unstable_by_key(|(index, _)| *index);
    done.into_iter().map(|(_, result)| result).collect()
}

fn worker_panic<E: From<String>>(payload: &(dyn Any + Send)) -> E {
    let message = payload
        .downcast_ref::<&str>()
        .copied()
        .or_else(|| payload.downcast_ref::<String>().map(String::as_str))
        .unwrap_or("no message");
    E::from(format!("an embedding worker panicked: {message}"))
}

/// Loads the model that writes the index. `model_dir` replaces its package with a full model
/// directory.
pub(crate) fn load_index(
    settings: &ModelSettings,
    model_dir: Option<&Path>,
) -> Result<(Embedder, IndexIdentity), Box<dyn Error>> {
    let (embedder, identity, _) = load(&settings.index_model.value, model_dir, settings.workload)?;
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
    let (embedder, mut identity, metadata) = load(query, None, settings.workload)?;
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
    workload: Workload,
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
        ModelBackend::Qqi => load_qqi(model, cached.path(), workload)?,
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
        load: WriteLoad::Foreground,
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
    #[cfg(feature = "mlx")]
    if matches!(options.backend, FullBackend::Mlx) {
        // The Candle path records another device identity, so falling back to it would write
        // or search an index that MLX vectors do not match.
        crate::runtime::resolve().map_err(|error| {
            io::Error::other(format!(
                "the full model runs on MLX in this build, but {error}"
            ))
        })?;
    }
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

/// Whether this build and machine can run the light model on MLX.
#[derive(Clone, Debug, PartialEq, Eq)]
#[cfg_attr(
    not(feature = "mlx"),
    allow(dead_code, reason = "a build without mlx only reports NotBuilt")
)]
enum MlxSupport {
    #[cfg_attr(
        feature = "mlx",
        allow(dead_code, reason = "only a build without mlx reports it")
    )]
    NotBuilt,
    /// No MLX runtime loads, for the reason given.
    NoRuntime(String),
    NoGpu,
    Ready,
}

#[cfg(feature = "mlx")]
fn mlx_support() -> MlxSupport {
    // gemlet's probe would search for a runtime itself, so it runs only once cidx's own
    // resolution has loaded one.
    match crate::runtime::resolve() {
        Err(error) => MlxSupport::NoRuntime(error.to_string()),
        Ok(_) if gemlet::QqiDevice::preferred() == gemlet::QqiDevice::Mlx => MlxSupport::Ready,
        Ok(_) => MlxSupport::NoGpu,
    }
}

#[cfg(not(feature = "mlx"))]
fn mlx_support() -> MlxSupport {
    MlxSupport::NotBuilt
}

/// What [`mlx_support`] would answer, from a check that loads nothing: MLX counts as ready when
/// a runtime would load, and its GPU is confirmed only when a model loads.
#[cfg(feature = "mlx")]
fn planned_mlx_support() -> MlxSupport {
    match crate::runtime::probe().error() {
        Some(error) => MlxSupport::NoRuntime(error.to_string()),
        None => MlxSupport::Ready,
    }
}

#[cfg(not(feature = "mlx"))]
fn planned_mlx_support() -> MlxSupport {
    MlxSupport::NotBuilt
}

/// The device a light model loads on for `requested` and `workload`, or why it cannot load there.
pub(crate) fn light_device(
    requested: QqiDevice,
    workload: Workload,
) -> Result<gemlet::QqiDevice, String> {
    place_light(requested, workload, mlx_support)
}

/// The device [`light_device`] would choose, for commands that report it without loading MLX.
pub(crate) fn planned_light_device(
    requested: QqiDevice,
    workload: Workload,
) -> Result<gemlet::QqiDevice, String> {
    place_light(requested, workload, planned_mlx_support)
}

/// `auto` keeps one-shot work on the CPU engine, which loads faster and needs far less memory,
/// and gives sustained work to MLX, which embeds faster once loaded. Probing MLX starts its
/// runtime, so `mlx` runs only when the answer matters.
fn place_light(
    requested: QqiDevice,
    workload: Workload,
    mlx: impl FnOnce() -> MlxSupport,
) -> Result<gemlet::QqiDevice, String> {
    match (requested, workload) {
        (QqiDevice::Cpu, _) | (QqiDevice::Auto, Workload::OneShot) => Ok(gemlet::QqiDevice::Cpu),
        (QqiDevice::Auto, Workload::Sustained) => Ok(match mlx() {
            MlxSupport::Ready => gemlet::QqiDevice::Mlx,
            MlxSupport::NotBuilt | MlxSupport::NoRuntime(_) | MlxSupport::NoGpu => {
                gemlet::QqiDevice::Cpu
            }
        }),
        (QqiDevice::Mlx, _) => match mlx() {
            MlxSupport::Ready => Ok(gemlet::QqiDevice::Mlx),
            MlxSupport::NotBuilt => Err(format!(
                "{QQI_DEVICE_ENV}=mlx needs a cidx built with --features mlx"
            )),
            MlxSupport::NoRuntime(reason) => Err(format!("{QQI_DEVICE_ENV}=mlx, but {reason}")),
            MlxSupport::NoGpu => Err(format!(
                "{QQI_DEVICE_ENV}=mlx, but MLX cannot reach a Metal GPU on this machine"
            )),
        },
    }
}

/// The device a light model retries on when it fails to load on `chosen`. Only `auto` chose MLX
/// on its own, and both devices share the `qqi/f32` identity, so only it falls back to the CPU;
/// an explicit `mlx` fails instead.
pub(crate) fn mlx_fallback(
    requested: QqiDevice,
    chosen: gemlet::QqiDevice,
) -> Option<gemlet::QqiDevice> {
    (requested == QqiDevice::Auto && chosen == gemlet::QqiDevice::Mlx)
        .then_some(gemlet::QqiDevice::Cpu)
}

/// Loads on `device`, or on `fallback` when that fails, with the first failure.
fn load_with_fallback<T, E>(
    device: gemlet::QqiDevice,
    fallback: Option<gemlet::QqiDevice>,
    load: impl Fn(gemlet::QqiDevice) -> Result<T, E>,
) -> Result<(T, gemlet::QqiDevice, Option<E>), E> {
    match (load(device), fallback) {
        (Ok(loaded), _) => Ok((loaded, device, None)),
        (Err(error), Some(fallback)) => Ok((load(fallback)?, fallback, Some(error))),
        (Err(error), None) => Err(error),
    }
}

/// The name `config` and diagnostics give a light model's device.
pub(crate) fn device_name(device: gemlet::QqiDevice) -> &'static str {
    match device {
        gemlet::QqiDevice::Cpu => "cpu",
        gemlet::QqiDevice::Mlx => "mlx",
    }
}

/// The backend every light index records. Indexes are keyed on it, so a gemlet that reports
/// another one is refused rather than allowed to re-key them.
const QQI_BACKEND: &str = "qqi/f32";

fn qqi_backend(reported: &str) -> io::Result<&'static str> {
    if reported == QQI_BACKEND {
        return Ok(QQI_BACKEND);
    }
    Err(io::Error::other(format!(
        "gemlet reports the light model's backend as {reported:?}, but this cidx stores light indexes as {QQI_BACKEND:?} and refuses to load a model that would change it"
    )))
}

fn load_qqi(
    model: &ModelRef,
    path: &Path,
    workload: Workload,
) -> Result<(Engine, IndexIdentity), Box<dyn Error>> {
    let requested = qqi_device()?.value;
    let chosen = light_device(requested, workload).map_err(io::Error::other)?;
    #[cfg(feature = "mlx")]
    if (requested, workload, chosen)
        == (QqiDevice::Auto, Workload::Sustained, gemlet::QqiDevice::Cpu)
        && let Err(error) = crate::runtime::resolve()
    {
        eprintln!("cidx: the light model runs on the CPU engine because there is {error}");
    }
    let (qqi, device, mlx_error) =
        load_with_fallback(chosen, mlx_fallback(requested, chosen), |device| {
            gemlet::Qqi::load(Some(path), device, true)
        })?;
    let fell_back = mlx_error.map(|error| {
        eprintln!(
            "cidx: the light model could not load on MLX, so it runs on the CPU engine: {error}"
        );
        " after MLX failed to load it"
    });
    let metadata = qqi
        .identity()
        .ok_or_else(|| io::Error::other("gemlet model identity is missing"))?;
    let identity = IndexIdentity {
        // Every QQI device computes in f32 within the tolerance gemlet's golden vectors check,
        // so the identity names the precision and never the device.
        backend: qqi_backend(&metadata.backend)?.to_owned(),
        fingerprint: metadata.fingerprint.clone(),
        dimensions: DIMENSIONS,
        source: format!(
            "QQI model {model} from the cidx model cache on {}{}",
            device_name(device),
            fell_back.unwrap_or_default()
        ),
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn auto_places_one_shot_work_on_the_cpu_and_sustained_work_on_mlx() {
        use gemlet::QqiDevice::{Cpu, Mlx};
        use {MlxSupport::*, QqiDevice::*, Workload::*};
        let unasked = || -> MlxSupport { panic!("asked whether MLX is ready") };
        for workload in [OneShot, Sustained] {
            assert_eq!(place_light(QqiDevice::Cpu, workload, unasked), Ok(Cpu));
        }
        assert_eq!(place_light(Auto, OneShot, unasked), Ok(Cpu));
        let absent = || {
            NoRuntime(
                "no usable MLX runtime: none found. Run cidx runtime fetch to install one".into(),
            )
        };
        for (support, sustained) in [(Ready, Mlx), (NoGpu, Cpu), (NotBuilt, Cpu), (absent(), Cpu)] {
            assert_eq!(place_light(Auto, Sustained, || support), Ok(sustained));
        }
        for workload in [OneShot, Sustained] {
            let forced = |support| place_light(QqiDevice::Mlx, workload, move || support);
            assert_eq!(
                forced(absent()).unwrap_err(),
                "CIDX_QQI_DEVICE=mlx, but no usable MLX runtime: none found. Run cidx runtime fetch to install one"
            );
            assert_eq!(forced(Ready), Ok(Mlx));
            assert_eq!(
                forced(NotBuilt).unwrap_err(),
                "CIDX_QQI_DEVICE=mlx needs a cidx built with --features mlx"
            );
            assert_eq!(
                forced(NoGpu).unwrap_err(),
                "CIDX_QQI_DEVICE=mlx, but MLX cannot reach a Metal GPU on this machine"
            );
        }
    }

    #[test]
    fn light_device_follows_this_build() {
        // The expectation comes from cidx's own resolution, so it holds whichever runtime this
        // machine and environment offer, including none.
        let support = mlx_support();
        assert_eq!(cfg!(feature = "mlx"), support != MlxSupport::NotBuilt);
        let sustained = match support {
            MlxSupport::Ready => gemlet::QqiDevice::Mlx,
            _ => gemlet::QqiDevice::Cpu,
        };
        for workload in [Workload::OneShot, Workload::Sustained] {
            assert_eq!(
                light_device(QqiDevice::Cpu, workload),
                Ok(gemlet::QqiDevice::Cpu)
            );
            let forced = light_device(QqiDevice::Mlx, workload);
            match &support {
                MlxSupport::Ready => assert_eq!(forced, Ok(gemlet::QqiDevice::Mlx)),
                MlxSupport::NotBuilt => assert_eq!(
                    forced.unwrap_err(),
                    "CIDX_QQI_DEVICE=mlx needs a cidx built with --features mlx"
                ),
                MlxSupport::NoRuntime(_) | MlxSupport::NoGpu => assert!(forced.is_err()),
            }
        }
        assert_eq!(
            light_device(QqiDevice::Auto, Workload::OneShot),
            Ok(gemlet::QqiDevice::Cpu)
        );
        assert_eq!(
            light_device(QqiDevice::Auto, Workload::Sustained),
            Ok(sustained)
        );
    }

    #[test]
    fn only_auto_falls_back_to_the_cpu_when_mlx_fails_to_load() {
        use gemlet::QqiDevice::{Cpu, Mlx};
        assert_eq!(mlx_fallback(QqiDevice::Auto, Mlx), Some(Cpu));
        assert_eq!(mlx_fallback(QqiDevice::Auto, Cpu), None);
        assert_eq!(mlx_fallback(QqiDevice::Mlx, Mlx), None);
        assert_eq!(mlx_fallback(QqiDevice::Cpu, Cpu), None);

        let attempts = std::cell::RefCell::new(Vec::new());
        let mlx_fails = |device| {
            attempts.borrow_mut().push(device);
            match device {
                Mlx => Err("no usable Metal device"),
                Cpu => Ok("cpu engine"),
            }
        };
        assert_eq!(
            load_with_fallback(Mlx, Some(Cpu), mlx_fails),
            Ok(("cpu engine", Cpu, Some("no usable Metal device")))
        );
        assert_eq!(attempts.take(), [Mlx, Cpu]);
        assert_eq!(
            load_with_fallback(Mlx, None, mlx_fails),
            Err("no usable Metal device")
        );
        assert_eq!(attempts.take(), [Mlx]);
        assert_eq!(
            load_with_fallback(Cpu, None, mlx_fails),
            Ok(("cpu engine", Cpu, None))
        );
        assert_eq!(attempts.take(), [Cpu]);
        let both_fail = |device| -> Result<(), _> { Err(device) };
        assert_eq!(load_with_fallback(Mlx, Some(Cpu), both_fail), Err(Cpu));
    }

    #[test]
    fn light_indexes_stay_keyed_on_qqi_f32() {
        assert_eq!(gemlet::Qqi::BACKEND, QQI_BACKEND);
        assert_eq!(qqi_backend("qqi/f32").unwrap(), "qqi/f32");
        for reported in ["qqi/cpu/aarch64", "qqi/bf16", ""] {
            let error = qqi_backend(reported).unwrap_err().to_string();
            assert!(error.contains(&format!("{reported:?}")), "{error}");
        }
    }

    /// A vector that differs for every text, so a vector in the wrong place shows.
    fn embed_texts(texts: &[String]) -> Result<Vec<Vec<f32>>, String> {
        Ok(texts
            .iter()
            .map(|text| {
                let digest = crate::source::sha256_hex(text.as_bytes());
                digest.bytes().take(4).map(f32::from).collect()
            })
            .collect())
    }

    fn batches(sizes: &[usize]) -> Vec<Vec<String>> {
        let mut next = 0;
        sizes
            .iter()
            .map(|&size| {
                (0..size)
                    .map(|_| {
                        next += 1;
                        format!("input {next}")
                    })
                    .collect()
            })
            .collect()
    }

    #[test]
    fn independent_inputs_get_the_same_vectors_in_input_order_at_any_worker_count() {
        let cores = thread::available_parallelism().map_or(1, std::num::NonZeroUsize::get);
        for sizes in [&[1][..], &[4, 1, 3, 4, 2, 4, 4, 1, 3][..], &[2; 17][..]] {
            let batches = batches(sizes);
            let one_at_a_time: Vec<_> = batches
                .iter()
                .flatten()
                .flat_map(|text| embed_texts(std::slice::from_ref(text)).unwrap())
                .collect();
            for workers in [1, 2, 3, 8, 64, cores] {
                let parallel = in_parallel(&batches, workers, |texts| embed_texts(texts));
                assert_eq!(
                    parallel.map(|vectors| vectors.concat()),
                    Ok(one_at_a_time.clone()),
                    "sizes {sizes:?}, {workers} workers"
                );
            }
        }
        let none: &[Vec<String>] = &[];
        assert_eq!(
            in_parallel(none, 8, |texts| embed_texts(texts)),
            Ok(Vec::new())
        );
    }

    #[test]
    fn one_batch_or_one_worker_runs_on_the_calling_thread() {
        let caller = thread::current().id();
        let on_caller = |texts: &Vec<String>| {
            assert_eq!(thread::current().id(), caller);
            embed_texts(texts)
        };
        assert!(in_parallel(&batches(&[4]), 8, on_caller).is_ok());
        assert!(in_parallel(&batches(&[4, 4, 4]), 1, on_caller).is_ok());
    }

    #[test]
    fn a_panicking_batch_fails_the_call_with_its_message_and_starts_no_new_batch() {
        let batches = batches(&[1; 12]);
        for workers in [1, 4, 12] {
            let started = AtomicUsize::new(0);
            let panicking = |texts: &Vec<String>| {
                started.fetch_add(1, Ordering::Relaxed);
                match texts[0].as_str() {
                    "input 3" => panic!("fixture panic on {}", texts[0]),
                    "input 9" => Err(texts[0].clone()),
                    _ => embed_texts(texts),
                }
            };
            assert_eq!(
                in_parallel(&batches, workers, panicking),
                Err("an embedding worker panicked: fixture panic on input 3".to_owned()),
                "{workers} workers"
            );
            // Concurrent workers may finish later batches while the panic unwinds, so only a
            // single worker's count is exact.
            if workers == 1 {
                assert_eq!(started.into_inner(), 3);
            }
        }
    }

    #[test]
    fn parallel_batches_return_the_first_failure_in_batch_order() {
        let batches = batches(&[1; 12]);
        let failing = |texts: &Vec<String>| match texts[0].as_str() {
            "input 3" | "input 9" => Err(texts[0].clone()),
            _ => embed_texts(texts),
        };
        for workers in [1, 4, 12] {
            assert_eq!(
                in_parallel(&batches, workers, failing),
                Err("input 3".to_owned())
            );
        }
    }

    #[test]
    fn no_batch_starts_after_a_failure() {
        let batches = batches(&[1; 12]);
        let started = AtomicUsize::new(0);
        let failing = |texts: &Vec<String>| {
            started.fetch_add(1, Ordering::Relaxed);
            match texts[0].as_str() {
                "input 3" => Err(texts[0].clone()),
                _ => embed_texts(texts),
            }
        };
        // Concurrent workers may finish batches they claimed before the failure, so only one
        // worker gives an exact count.
        assert_eq!(in_parallel(&batches, 1, failing), Err("input 3".to_owned()));
        assert_eq!(started.into_inner(), 3);
    }
}
