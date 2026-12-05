use std::{
    collections::{BTreeMap, BTreeSet},
    env, fs,
    io::{self, Read, Write},
    net::IpAddr,
    path::{Path, PathBuf},
    time::{Duration, SystemTime},
};

use cap_fs_ext::{DirExt, FollowSymlinks, OpenOptionsFollowExt};
use cap_std::{
    ambient_authority,
    fs::{Dir, File, OpenOptions},
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tempfile::{Builder, NamedTempFile};
use ureq::{
    Agent,
    http::{StatusCode, Uri},
};

mod package;

use crate::model_settings::ModelRef;

#[cfg(feature = "mlx")]
pub(crate) use package::PackageReport;
pub(crate) use package::{PackageFile, PackageSource, package};

pub(crate) const DEFAULT_NAME: &str = "embeddinggemma-2";
pub(crate) const DEFAULT_VERSION: &str = "1";
pub(crate) const DEFAULT_BASE_URL: &str = "https://cdn.fugl.dev/models";
const MANIFEST_FILE: &str = "manifest.json";
const VERIFIED_MARKER: &str = ".verified";
const MARKER_TEMP_PREFIX: &str = ".verified.tmp-";
const MAX_MANIFEST_BYTES: u64 = 1024 * 1024;
/// The marker adds a modification time to each manifest entry.
const MAX_MARKER_BYTES: u64 = 2 * MAX_MANIFEST_BYTES;
const STAGING_PREFIX: &str = ".fetch-";
/// Well above the published model. A larger manifest needs --max-bytes or CIDX_MODEL_MAX_BYTES.
const DEFAULT_MAX_MODEL_BYTES: u64 = 32 * 1024 * 1024 * 1024;

#[derive(Debug, Deserialize, Serialize)]
struct Manifest {
    #[serde(flatten)]
    metadata: ModelMetadata,
    files: Vec<ModelFile>,
}

/// Optional facts a package declares about its model. Manifests written before these fields
/// existed describe the full model.
#[derive(Clone, Debug, Default, Deserialize, PartialEq, Serialize)]
pub(crate) struct ModelMetadata {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) backend: Option<ModelBackend>,
    /// The longest input the model embeds, prompt and special tokens included.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) max_tokens: Option<u32>,
    /// Index models whose stored vectors this model's query vectors can search.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) query_compatible_with: Vec<CompatibleModel>,
}

/// The gemlet runtime that loads a package.
#[derive(Clone, Copy, Debug, Default, Deserialize, PartialEq, Eq, Serialize, clap::ValueEnum)]
#[serde(rename_all = "lowercase")]
pub(crate) enum ModelBackend {
    /// The full EmbeddingGemma 2 model, on MLX or Candle.
    #[default]
    Full,
    /// A quantized light model that runs on the CPU engine or on MLX.
    Qqi,
}

/// An index model named for people, identified by the fingerprint an index records for it.
#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
pub(crate) struct CompatibleModel {
    pub(crate) model: String,
    pub(crate) fingerprint: String,
}

impl std::str::FromStr for CompatibleModel {
    type Err = String;

    fn from_str(spec: &str) -> Result<Self, Self::Err> {
        let compatible = spec
            .rsplit_once('=')
            .map(|(model, fingerprint)| Self {
                model: model.to_owned(),
                fingerprint: fingerprint.to_owned(),
            })
            .ok_or_else(|| format!("expected MODEL=FINGERPRINT, got {spec:?}"))?;
        compatible.check().map_err(|err| err.to_string())?;
        Ok(compatible)
    }
}

/// The first characters of a fingerprint, enough to tell models apart in a message.
#[cfg(any(feature = "inference", test))]
pub(crate) fn short_fingerprint(fingerprint: &str) -> &str {
    fingerprint.get(..12).unwrap_or(fingerprint)
}

impl CompatibleModel {
    const MAX_NAME_BYTES: usize = 256;

    /// Names each declared model for diagnostics.
    #[cfg(any(feature = "inference", test))]
    pub(crate) fn describe_all(models: &[Self]) -> String {
        if models.is_empty() {
            return "no index models".to_owned();
        }
        models
            .iter()
            .map(|model| {
                format!(
                    "{} ({})",
                    model.model,
                    short_fingerprint(&model.fingerprint)
                )
            })
            .collect::<Vec<_>>()
            .join(", ")
    }

    fn check(&self) -> io::Result<()> {
        if self.model.is_empty()
            || self.model.len() > Self::MAX_NAME_BYTES
            || self.model.chars().any(char::is_control)
        {
            return Err(invalid(format!(
                "compatible model names must be 1 to {} bytes without control characters",
                Self::MAX_NAME_BYTES
            )));
        }
        if self.fingerprint.len() != 64
            || !self
                .fingerprint
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        {
            return Err(invalid(format!(
                "the fingerprint of compatible model {} must be 64 lowercase hexadecimal digits",
                self.model
            )));
        }
        Ok(())
    }
}

impl ModelMetadata {
    fn check(&self) -> io::Result<()> {
        if self.max_tokens == Some(0) {
            return Err(invalid("model max_tokens must be positive"));
        }
        self.query_compatible_with
            .iter()
            .try_for_each(CompatibleModel::check)
    }
}

#[derive(Debug, Deserialize, Serialize)]
struct ModelFile {
    path: String,
    size: u64,
    sha256: String,
    /// Recorded locally when the file was verified. Fetch replaces any remote value.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    modified_ns: Option<u64>,
}

#[derive(Clone, Copy, PartialEq)]
enum Check {
    /// Hash every listed file.
    Full,
    /// Hash only files whose size or modification time differs from the marker.
    Recorded,
}

#[derive(Serialize)]
pub(crate) struct ModelStatus {
    name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    version: Option<String>,
    path: PathBuf,
    pub(crate) verified: bool,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub(crate) staging: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<String>,
}

/// Where a fetched version is when [`Cache::fetch_checked`] asks whether to accept it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Fetched {
    /// Downloaded into a staging directory that a refusal discards, so nothing is installed.
    Staged,
    /// Installed already, by an earlier or concurrent fetch.
    Installed,
}

/// Verified packages under one directory of the data directory: models, or runtimes.
pub(crate) struct Cache {
    data_dir: PathBuf,
    kind: &'static str,
}

impl Cache {
    /// The model cache, `<data-dir>/models`.
    pub(crate) fn from_env() -> io::Result<Self> {
        Self::kind_from_env("models")
    }

    /// The runtime cache, `<data-dir>/runtimes`, which holds packages in the model layout.
    pub(crate) fn runtimes_from_env() -> io::Result<Self> {
        Self::kind_from_env("runtimes")
    }

    fn kind_from_env(kind: &'static str) -> io::Result<Self> {
        Ok(Self {
            data_dir: data_directory()?,
            kind,
        })
    }

    /// Fetches `<base_url>/<name>/<version>/` into the cache and verifies it.
    pub(crate) fn fetch(
        &self,
        name: &str,
        version: &str,
        base_url: &str,
        max_bytes: Option<u64>,
    ) -> io::Result<ModelStatus> {
        self.fetch_checked(name, version, base_url, max_bytes, |_, _| Ok(()))
    }

    /// [`Self::fetch`], refusing a version `accept` rejects: before it is published from staging,
    /// and when it is already installed.
    pub(crate) fn fetch_checked(
        &self,
        name: &str,
        version: &str,
        base_url: &str,
        max_bytes: Option<u64>,
        accept: impl Fn(&Path, Fetched) -> io::Result<()>,
    ) -> io::Result<ModelStatus> {
        if !valid_id(name) || !valid_id(version) {
            return Err(invalid("invalid model name or version"));
        }
        let max_bytes = max_model_bytes(max_bytes)?;
        fs::create_dir_all(&self.data_dir)?;
        let data = Dir::open_ambient_dir(&self.data_dir, ambient_authority())?;
        let models = open_or_create_dir(&data, self.kind)?;
        let model = open_or_create_dir(&models, name)?;
        let model_path = self.data_dir.join(self.kind).join(name);
        let path = model_path.join(version);
        if let Some(existing) = open_optional_dir(&model, version)? {
            verify_dir(&existing, Check::Full)?;
            accept(&path, Fetched::Installed)?;
            return Ok(model_status(name, Some(version), path, Ok(())));
        }

        let remote = Remote::new(base_url, name, version)?;
        let mut manifest_bytes = Vec::new();
        remote
            .get(MANIFEST_FILE)?
            .take(MAX_MANIFEST_BYTES + 1)
            .read_to_end(&mut manifest_bytes)?;
        let mut manifest = Manifest::parse(&manifest_bytes, MAX_MANIFEST_BYTES)?;
        let total = manifest
            .total_bytes()
            .filter(|total| *total <= max_bytes)
            .ok_or_else(|| {
                invalid(format!(
                    "model manifest exceeds {max_bytes} bytes in total. Raise the limit with --max-bytes or CIDX_MODEL_MAX_BYTES"
                ))
            })?;
        let available = available_bytes(&model_path)?;
        if total > available {
            return Err(io::Error::new(
                io::ErrorKind::StorageFull,
                format!(
                    "model needs {total} bytes but {available} are available in {}",
                    model_path.display()
                ),
            ));
        }

        let stage = Builder::new()
            .prefix(STAGING_PREFIX)
            .tempdir_in(&model_path)?;
        for file in &mut manifest.files {
            let destination = stage.path().join(&file.path);
            let parent = destination.parent().expect("file path has a parent");
            fs::create_dir_all(parent)?;
            let mut temp = NamedTempFile::new_in(parent)?;
            file.check(remote.get(&file.path)?, temp.as_file_mut())?;
            temp.as_file().sync_all()?;
            file.modified_ns = modified_ns(temp.as_file().metadata()?.modified());
            temp.persist(destination).map_err(|err| err.error)?;
        }

        let mut marker = fs::File::create_new(stage.path().join(VERIFIED_MARKER))?;
        marker.write_all(&serde_json::to_vec(&manifest)?)?;
        marker.sync_all()?;
        for directory in manifest.directories() {
            sync_dir(&stage.path().join(directory))?;
        }
        sync_dir(stage.path())?;
        let stage_name = stage
            .path()
            .file_name()
            .expect("staging directory has a name");
        verify_dir(&model.open_dir_nofollow(stage_name)?, Check::Full)?;
        accept(stage.path(), Fetched::Staged)?;
        // Publish the complete tree in one rename. A concurrent winner is verified below.
        if let Err(err) = model.rename(stage_name, &model, version) {
            let Some(existing) = open_optional_dir(&model, version)? else {
                return Err(err);
            };
            verify_dir(&existing, Check::Full)?;
            accept(&path, Fetched::Installed)?;
        }
        sync_dir(&model_path)?;
        Ok(model_status(name, Some(version), path, Ok(())))
    }

    pub(crate) fn status(&self) -> io::Result<Vec<ModelStatus>> {
        let Some(models) = self.open_models()? else {
            return Ok(Vec::new());
        };
        let mut reports = Vec::new();
        for name in ids(&models)? {
            let model_path = self.data_dir.join(self.kind).join(&name);
            let versions = models
                .open_dir_nofollow(&name)
                .and_then(|model| Ok((ids(&model)?, model)));
            let (versions, model) = match versions {
                Ok(found) => found,
                Err(err) => {
                    reports.push(model_status(&name, None, model_path, Err(err)));
                    continue;
                }
            };
            for version in versions {
                let result = model
                    .open_dir_nofollow(&version)
                    .and_then(|dir| verify_dir(&dir, Check::Full).map(drop));
                let path = model_path.join(&version);
                reports.push(model_status(&name, Some(&version), path, result));
            }
            for stage in names(&model, |name| name.starts_with(STAGING_PREFIX))? {
                reports.push(ModelStatus {
                    staging: true,
                    ..model_status(
                        &name,
                        None,
                        model_path.join(stage),
                        Err(invalid(
                            "incomplete fetch; remove it once no fetch is running",
                        )),
                    )
                });
            }
        }
        Ok(reports)
    }

    fn open_version(&self, model: &ModelRef) -> io::Result<Option<(PathBuf, Dir)>> {
        let Some(models) = self.open_models()? else {
            return Ok(None);
        };
        let Some(versions) = open_optional_dir(&models, &model.name)? else {
            return Ok(None);
        };
        let path = self
            .data_dir
            .join(self.kind)
            .join(&model.name)
            .join(&model.version);
        Ok(open_optional_dir(&versions, &model.version)?.map(|version| (path, version)))
    }

    /// Where `name/version` sits in this cache, whether or not it is installed.
    #[cfg(feature = "mlx")]
    pub(crate) fn version_path(&self, name: &str, version: &str) -> PathBuf {
        self.data_dir.join(self.kind).join(name).join(version)
    }

    /// Deletes an installed version. A process that already loaded files from it keeps them.
    pub(crate) fn remove(&self, name: &str, version: &str) -> io::Result<PathBuf> {
        if !valid_id(name) || !valid_id(version) {
            return Err(invalid("invalid name or version"));
        }
        let path = self.data_dir.join(self.kind).join(name).join(version);
        let not_installed = || {
            io::Error::new(
                io::ErrorKind::NotFound,
                format!("{name}/{version} is not installed in {}", path.display()),
            )
        };
        let versions = match self.open_models()? {
            Some(models) => open_optional_dir(&models, name)?.ok_or_else(not_installed)?,
            None => return Err(not_installed()),
        };
        if open_optional_dir(&versions, version)?.is_none() {
            return Err(not_installed());
        }
        versions.remove_dir_all(version)?;
        sync_dir(&self.data_dir.join(self.kind).join(name))?;
        Ok(path)
    }

    /// Deletes the staging directories that interrupted fetches of `name` left. A fetch still
    /// running would lose its download, so call it only when none is.
    pub(crate) fn remove_staged(&self, name: &str) -> io::Result<Vec<PathBuf>> {
        if !valid_id(name) {
            return Err(invalid("invalid name"));
        }
        let Some(versions) = self
            .open_models()?
            .map(|models| open_optional_dir(&models, name))
            .transpose()?
            .flatten()
        else {
            return Ok(Vec::new());
        };
        let path = self.data_dir.join(self.kind).join(name);
        let stages = names(&versions, |entry| entry.starts_with(STAGING_PREFIX))?;
        for stage in &stages {
            versions.remove_dir_all(stage)?;
        }
        if !stages.is_empty() {
            sync_dir(&path)?;
        }
        Ok(stages.iter().map(|stage| path.join(stage)).collect())
    }

    fn open_models(&self) -> io::Result<Option<Dir>> {
        match Dir::open_ambient_dir(&self.data_dir, ambient_authority()) {
            Ok(data) => open_optional_dir(&data, self.kind),
            Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(err) => Err(err),
        }
    }
}

/// A model version in the cidx cache, located but not yet verified.
pub(crate) struct CachedModel {
    model: ModelRef,
    path: PathBuf,
    dir: Dir,
}

/// What `cidx config` reports about a configured model without hashing its files.
#[derive(Serialize)]
pub(crate) struct InstalledModel {
    installed: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    path: Option<PathBuf>,
    #[serde(flatten)]
    metadata: ModelMetadata,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<String>,
}

impl InstalledModel {
    /// Reports a `--model-dir` directory, which holds a full model outside the cache.
    pub(crate) fn directory(dir: &Path) -> Self {
        let path = std::path::absolute(dir).unwrap_or_else(|_| dir.to_owned());
        let installed = path.is_dir();
        Self {
            installed,
            error: (!installed).then(|| "the model directory is not a directory".to_owned()),
            path: Some(path),
            metadata: ModelMetadata::default(),
        }
    }
}

impl CachedModel {
    /// Finds the default model, and on an unusable data directory warns and finds none.
    pub(crate) fn find() -> Option<Self> {
        locate_default().map(|(path, dir)| Self {
            model: ModelRef::full(),
            path,
            dir,
        })
    }

    /// Finds a configured model. The default model warns and finds none on an unusable cache,
    /// so discovery can still supply it; any other model fails, since only the cache has it.
    #[cfg(feature = "inference")]
    pub(crate) fn locate(model: &ModelRef) -> io::Result<Option<Self>> {
        if model.is_default() {
            Ok(Self::find())
        } else {
            Self::open(model)
        }
    }

    /// Finds an installed version, failing when the cache cannot be read.
    pub(crate) fn open(model: &ModelRef) -> io::Result<Option<Self>> {
        Ok(Cache::from_env()?
            .open_version(model)?
            .map(|(path, dir)| Self {
                model: model.clone(),
                path,
                dir,
            }))
    }

    /// Reports a configured model from its verified marker.
    pub(crate) fn describe(model: &ModelRef) -> InstalledModel {
        let found = Self::open(model).and_then(|cached| match cached {
            Some(cached) => Ok(Some((read_marker(&cached.dir)?.metadata, cached.path))),
            None => Ok(None),
        });
        match found {
            Ok(Some((metadata, path))) => InstalledModel {
                installed: true,
                path: Some(path),
                metadata,
                error: None,
            },
            Ok(None) => InstalledModel {
                installed: false,
                path: None,
                metadata: ModelMetadata::default(),
                error: None,
            },
            Err(err) => InstalledModel {
                installed: false,
                path: None,
                metadata: ModelMetadata::default(),
                error: Some(err.to_string()),
            },
        }
    }

    /// The metadata its verified marker carries from the fetched manifest.
    pub(crate) fn metadata(&self) -> Result<ModelMetadata, CacheFailure> {
        read_marker(&self.dir)
            .map(|manifest| manifest.metadata)
            .map_err(|err| self.failure(err))
    }

    pub(crate) fn path(&self) -> &Path {
        &self.path
    }

    /// Checks the bytes gemlet loaded, identified by their SHA-256, against the marker.
    pub(crate) fn verify_tokenizer(&self, sha256: &str) -> Result<(), CacheFailure> {
        read_marker(&self.dir)
            .and_then(|manifest| {
                if manifest
                    .files
                    .iter()
                    .any(|file| file.sha256.eq_ignore_ascii_case(sha256))
                {
                    Ok(())
                } else {
                    Err(invalid("the loaded tokenizer is not a verified file"))
                }
            })
            .map_err(|err| self.failure(err))
    }

    /// Loads still proceed when the refreshed times cannot be recorded; later loads hash again.
    #[cfg(feature = "inference")]
    pub(crate) fn verify_files(&self) -> Result<(), CacheFailure> {
        let refreshed = verify_dir(&self.dir, Check::Recorded).map_err(|err| self.failure(err))?;
        if let Some(manifest) = refreshed
            && let Err(err) = replace_marker(&self.dir, &manifest)
        {
            eprintln!(
                "cidx: warning: could not record the cached model's verified modification times ({err}); later loads will hash those files again"
            );
        }
        Ok(())
    }

    fn failure(&self, cause: io::Error) -> CacheFailure {
        CacheFailure {
            model: self.model.clone(),
            path: self.path.clone(),
            cause,
        }
    }
}

/// The file whose presence makes a cached package load as the test fixture model.
#[cfg(all(test, feature = "inference"))]
pub(crate) const FIXTURE_TOKENIZER: &str = "word-level-tokenizer.json";

/// Installs a verified package that holds only the synthetic tokenizer, so tests load the
/// fixture model with real manifest metadata.
#[cfg(all(test, feature = "inference"))]
pub(crate) fn install_fixture(data_dir: &Path, model: &ModelRef, metadata: ModelMetadata) {
    let version = data_dir
        .join("models")
        .join(&model.name)
        .join(&model.version);
    fs::create_dir_all(&version).unwrap();
    let bytes: &[u8] = include_bytes!("../tests/fixtures/word-level-tokenizer.json");
    let path = version.join(FIXTURE_TOKENIZER);
    fs::write(&path, bytes).unwrap();
    let manifest = Manifest {
        metadata,
        files: vec![ModelFile {
            path: FIXTURE_TOKENIZER.to_owned(),
            size: bytes.len() as u64,
            sha256: format!("{:x}", Sha256::digest(bytes)),
            modified_ns: modified_ns(fs::metadata(&path).unwrap().modified()),
        }],
    };
    fs::write(
        version.join(VERIFIED_MARKER),
        serde_json::to_vec(&manifest).unwrap(),
    )
    .unwrap();
}

/// A configured model that the cache does not hold. The message names no local path.
#[derive(Debug)]
pub(crate) struct NotInstalled(pub(crate) ModelRef);

impl std::fmt::Display for NotInstalled {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "model {} is not installed. Run cidx model fetch --name {} --version {}",
            self.0, self.0.name, self.0.version
        )
    }
}

impl std::error::Error for NotInstalled {}

/// The default cached model failed verification, so loading stops instead of falling back.
#[derive(Debug)]
pub(crate) struct CacheFailure {
    model: ModelRef,
    path: PathBuf,
    cause: io::Error,
}

impl CacheFailure {
    /// The diagnostic without the cache's absolute path, for clients other than the local CLI.
    #[cfg(feature = "inference")]
    pub(crate) fn without_path(&self) -> String {
        format!(
            "cached model {} failed verification: {}. Run cidx model status to find the version directory, remove it, and run cidx model fetch",
            self.model, self.cause
        )
    }
}

impl std::fmt::Display for CacheFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "cached model {} failed verification: {}. Remove {} and run cidx model fetch",
            self.model,
            self.cause,
            self.path.display()
        )
    }
}

impl std::error::Error for CacheFailure {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(&self.cause)
    }
}

/// An unusable data directory means there is no cache to trust, so discovery proceeds.
fn locate_default() -> Option<(PathBuf, Dir)> {
    match Cache::from_env().and_then(|cache| cache.open_version(&ModelRef::full())) {
        Ok(found) => found,
        Err(err) => {
            eprintln!(
                "cidx: warning: skipping the cidx model cache ({err}); using Ollama or Hugging Face discovery"
            );
            None
        }
    }
}

fn max_model_bytes(flag: Option<u64>) -> io::Result<u64> {
    let parse_error = || invalid("CIDX_MODEL_MAX_BYTES must be a whole number of bytes");
    match (flag, env::var("CIDX_MODEL_MAX_BYTES")) {
        (Some(limit), _) => Ok(limit),
        (None, Ok(value)) => value.parse().map_err(|_| parse_error()),
        (None, Err(env::VarError::NotPresent)) => Ok(DEFAULT_MAX_MODEL_BYTES),
        (None, Err(env::VarError::NotUnicode(_))) => Err(parse_error()),
    }
}

#[cfg(unix)]
fn available_bytes(path: &Path) -> io::Result<u64> {
    use std::{ffi::CString, mem::MaybeUninit, os::unix::ffi::OsStrExt};

    let path = CString::new(path.as_os_str().as_bytes())
        .map_err(|_| invalid("model cache path contains a NUL byte"))?;
    let mut stat = MaybeUninit::<libc::statvfs>::uninit();
    // The path is NUL-terminated and statvfs initializes stat when it returns 0.
    let stat = unsafe {
        if libc::statvfs(path.as_ptr(), stat.as_mut_ptr()) != 0 {
            return Err(io::Error::last_os_error());
        }
        stat.assume_init()
    };
    #[allow(
        clippy::unnecessary_cast,
        reason = "statvfs field widths differ between Linux and macOS"
    )]
    let available = (stat.f_bavail as u64).saturating_mul(stat.f_frsize as u64);
    Ok(available)
}

#[cfg(not(unix))]
fn available_bytes(_: &Path) -> io::Result<u64> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "checking free space for a model fetch is unsupported on this platform",
    ))
}

/// Makes created or renamed entries durable. Only Unix can open a directory to sync it.
#[cfg(unix)]
fn sync_dir(path: &Path) -> io::Result<()> {
    fs::File::open(path)?.sync_all()
}

#[cfg(not(unix))]
fn sync_dir(_: &Path) -> io::Result<()> {
    Ok(())
}

pub(crate) fn data_directory() -> io::Result<PathBuf> {
    match env::var_os("CIDX_DATA_DIR") {
        Some(path) if path.is_empty() => Err(invalid("CIDX_DATA_DIR is empty")),
        Some(path) => std::path::absolute(path),
        None => Ok(platform_data_dir()?.join("cidx")),
    }
}

fn platform_data_dir() -> io::Result<PathBuf> {
    #[cfg(not(target_os = "macos"))]
    if let Some(path) = env::var_os("XDG_DATA_HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
    {
        return Ok(path);
    }
    let home = env::home_dir()
        .ok_or_else(|| invalid("home directory is unavailable; set CIDX_DATA_DIR"))?;
    if cfg!(target_os = "macos") {
        Ok(home.join("Library/Application Support"))
    } else {
        Ok(home.join(".local/share"))
    }
}

fn invalid(message: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message.into())
}

pub(crate) fn valid_id(id: &str) -> bool {
    id.as_bytes().first().is_some_and(u8::is_ascii_alphanumeric)
        && id
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b"._-".contains(&b))
}

fn valid_path_component(component: &str) -> bool {
    !matches!(component, "" | "." | "..")
        && component
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
}

fn ids(dir: &Dir) -> io::Result<Vec<String>> {
    names(dir, valid_id)
}

fn names(dir: &Dir, keep: impl Fn(&str) -> bool) -> io::Result<Vec<String>> {
    let mut names = Vec::new();
    for entry in dir.entries()? {
        if let Ok(name) = entry?.file_name().into_string()
            && keep(&name)
        {
            names.push(name);
        }
    }
    names.sort_unstable();
    Ok(names)
}

fn open_optional_dir(dir: &Dir, path: &str) -> io::Result<Option<Dir>> {
    match dir.open_dir_nofollow(path) {
        Ok(dir) => Ok(Some(dir)),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(err),
    }
}

/// Syncs the parent after creating the entry so a crash cannot drop it after the fetch publishes.
fn open_or_create_dir(dir: &Dir, name: &str) -> io::Result<Dir> {
    match dir.create_dir(name) {
        Ok(()) => sync_dir_handle(dir)?,
        Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {}
        Err(err) => return Err(err),
    }
    dir.open_dir_nofollow(name)
}

fn modified_ns(modified: io::Result<SystemTime>) -> Option<u64> {
    let elapsed = modified.ok()?.duration_since(SystemTime::UNIX_EPOCH).ok()?;
    elapsed.as_nanos().try_into().ok()
}

fn open_regular(dir: &Dir, path: &Path) -> io::Result<File> {
    let mut options = OpenOptions::new();
    options.read(true).follow(FollowSymlinks::No);
    #[cfg(unix)]
    {
        use cap_std::fs::OpenOptionsExt;
        // Check the file type without blocking on a named pipe.
        options.custom_flags(libc::O_NONBLOCK);
    }
    let file = dir.open_with(path, &options)?;
    if !file.metadata()?.is_file() {
        return Err(invalid("expected a regular cache file"));
    }
    Ok(file)
}

fn model_status(
    name: &str,
    version: Option<&str>,
    path: PathBuf,
    result: io::Result<()>,
) -> ModelStatus {
    ModelStatus {
        name: name.to_owned(),
        version: version.map(str::to_owned),
        path,
        verified: result.is_ok(),
        staging: false,
        error: result.err().map(|err| err.to_string()),
    }
}

impl Manifest {
    fn directories(&self) -> BTreeSet<&Path> {
        self.files
            .iter()
            .flat_map(|file| Path::new(&file.path).ancestors().skip(1))
            .filter(|path| !path.as_os_str().is_empty())
            .collect()
    }

    fn total_bytes(&self) -> Option<u64> {
        self.files
            .iter()
            .try_fold(0_u64, |total, file| total.checked_add(file.size))
    }

    fn parse(bytes: &[u8], limit: u64) -> io::Result<Self> {
        if bytes.len() as u64 > limit {
            return Err(invalid(format!("model manifest exceeds {limit} bytes")));
        }
        let manifest: Self = serde_json::from_slice(bytes)?;
        if manifest.files.is_empty() {
            return Err(invalid("model manifest has no files"));
        }
        check_paths(manifest.files.iter().map(|file| file.path.as_str()))?;
        manifest.metadata.check()?;
        if let Some(file) = manifest.files.iter().find(|file| {
            file.sha256.len() != 64 || !file.sha256.bytes().all(|b| b.is_ascii_hexdigit())
        }) {
            return Err(invalid(format!("invalid SHA-256 for {}", file.path)));
        }
        Ok(manifest)
    }
}

/// The path rules every manifest must satisfy, shared by fetch, the marker and packaging.
fn check_paths<'a>(files: impl IntoIterator<Item = &'a str>) -> io::Result<()> {
    let mut paths = BTreeSet::new();
    for path in files {
        let mut components = path.split('/');
        let first = components.next().unwrap_or_default();
        if path.len() > 1024
            || !valid_path_component(first)
            || [VERIFIED_MARKER, MANIFEST_FILE]
                .iter()
                .any(|name| first.eq_ignore_ascii_case(name))
            || !components.all(valid_path_component)
        {
            return Err(invalid(format!("invalid manifest path {path:?}")));
        }
        if !paths.insert(path) {
            return Err(invalid(format!("duplicate manifest path {path:?}")));
        }
    }
    for path in &paths {
        if Path::new(path)
            .ancestors()
            .skip(1)
            .any(|parent| parent.to_str().is_some_and(|parent| paths.contains(parent)))
        {
            return Err(invalid(format!(
                "manifest file has a file as its parent: {path}"
            )));
        }
    }
    // Case-insensitive file systems would merge these entries and fail every verification.
    let mut spellings = BTreeMap::new();
    for entry in paths.iter().flat_map(|path| Path::new(path).ancestors()) {
        let Some(entry) = entry.to_str().filter(|entry| !entry.is_empty()) else {
            continue;
        };
        if let Some(other) = spellings.insert(entry.to_ascii_lowercase(), entry)
            && other != entry
        {
            return Err(invalid(format!(
                "manifest paths {other:?} and {entry:?} differ only in letter case"
            )));
        }
    }
    Ok(())
}

impl ModelFile {
    fn matches_recorded(&self, metadata: &cap_std::fs::Metadata) -> bool {
        self.modified_ns.is_some()
            && metadata.len() == self.size
            && modified_ns(metadata.modified().map(|time| time.into_std())) == self.modified_ns
    }

    fn check(&self, mut reader: impl Read, mut output: impl Write) -> io::Result<()> {
        let mut digest = Sha256::new();
        let mut remaining = self.size;
        let mut buf = [0; 64 * 1024];
        loop {
            let limit = buf
                .len()
                .min(remaining.saturating_add(1).try_into().unwrap_or(usize::MAX));
            let count = match reader.read(&mut buf[..limit]) {
                Ok(count) => count,
                Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
                Err(err) => {
                    return Err(io::Error::new(
                        err.kind(),
                        format!("could not read {}: {err}", self.path),
                    ));
                }
            };
            if count == 0 {
                break;
            }
            remaining = remaining.checked_sub(count as u64).ok_or_else(|| {
                invalid(format!(
                    "size mismatch for {} (expected {} bytes)",
                    self.path, self.size
                ))
            })?;
            digest.update(&buf[..count]);
            output.write_all(&buf[..count])?;
        }
        if remaining != 0 {
            return Err(invalid(format!(
                "size mismatch for {} (expected {} bytes)",
                self.path, self.size
            )));
        }
        if !format!("{:x}", digest.finalize()).eq_ignore_ascii_case(&self.sha256) {
            return Err(invalid(format!("SHA-256 mismatch for {}", self.path)));
        }
        Ok(())
    }
}

fn read_marker(root: &Dir) -> io::Result<Manifest> {
    let mut bytes = Vec::new();
    open_regular(root, Path::new(VERIFIED_MARKER))
        .map_err(|err| {
            io::Error::new(err.kind(), format!("could not open verified marker: {err}"))
        })?
        .take(MAX_MARKER_BYTES + 1)
        .read_to_end(&mut bytes)?;
    Manifest::parse(&bytes, MAX_MARKER_BYTES)
}

/// Returns the marker with refreshed modification times when a recorded check hashed a
/// matching file whose time had changed.
fn verify_dir(root: &Dir, mode: Check) -> io::Result<Option<Manifest>> {
    let mut manifest = read_marker(root)?;
    let mut refreshed = verify_entries(root, &manifest, mode)?;
    if refreshed.is_empty() {
        return Ok(None);
    }
    for file in &mut manifest.files {
        if let Some(modified) = refreshed.remove(&file.path) {
            file.modified_ns = Some(modified);
        }
    }
    Ok(Some(manifest))
}

/// Checks that `root` holds exactly the files `manifest` lists, apart from the marker, and
/// returns the new modification times of files a recorded check hashed.
fn verify_entries(
    root: &Dir,
    manifest: &Manifest,
    mode: Check,
) -> io::Result<BTreeMap<String, u64>> {
    let mut refreshed = BTreeMap::new();
    let mut files: BTreeMap<_, _> = manifest
        .files
        .iter()
        .map(|file| (Path::new(&file.path), file))
        .collect();
    let mut directories = manifest.directories();
    let mut pending = vec![(PathBuf::new(), root.try_clone()?)];
    // Gemlet discovers files by name, so every entry it could reach must be verified.
    while let Some((prefix, dir)) = pending.pop() {
        for entry in dir.entries()? {
            let name = entry?.file_name();
            let path = prefix.join(&name);
            if path == Path::new(VERIFIED_MARKER) || is_marker_temp(&path) {
                continue;
            }
            if directories.remove(path.as_path()) {
                pending.push((path, dir.open_dir_nofollow(name)?));
            } else if let Some(file) = files.remove(path.as_path()) {
                let opened = open_regular(&dir, Path::new(&name))?;
                let metadata = opened.metadata()?;
                if mode == Check::Recorded && file.matches_recorded(&metadata) {
                    continue;
                }
                file.check(opened, io::sink())?;
                if mode == Check::Recorded
                    && let Some(modified) = modified_ns(metadata.modified().map(|t| t.into_std()))
                {
                    refreshed.insert(file.path.clone(), modified);
                }
            } else {
                return Err(invalid("cached model contains an unlisted entry"));
            }
        }
    }
    if let Some(path) = files.keys().next() {
        return Err(invalid(format!(
            "cached model is missing {}",
            path.display()
        )));
    }
    Ok(refreshed)
}

/// An interrupted marker rewrite can leave `.verified.tmp-<pid>-<nanos>`. The exact digit
/// pattern keeps the exception from matching any file name gemlet discovers.
fn is_marker_temp(path: &Path) -> bool {
    path.to_str()
        .and_then(|name| name.strip_prefix(MARKER_TEMP_PREFIX))
        .and_then(|suffix| suffix.split_once('-'))
        .is_some_and(|(pid, nanos)| {
            [pid, nanos]
                .iter()
                .all(|part| !part.is_empty() && part.bytes().all(|b| b.is_ascii_digit()))
        })
}

/// Writes a complete marker beside the old one and renames it into place.
#[cfg(any(feature = "inference", test))]
fn replace_marker(root: &Dir, manifest: &Manifest) -> io::Result<()> {
    let nanos = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_nanos());
    let temp = format!("{MARKER_TEMP_PREFIX}{}-{nanos}", std::process::id());
    let mut options = OpenOptions::new();
    options
        .write(true)
        .create_new(true)
        .follow(FollowSymlinks::No);
    let result = root.open_with(&temp, &options).and_then(|mut file| {
        file.write_all(&serde_json::to_vec(manifest)?)?;
        file.sync_all()?;
        root.rename(&temp, root, VERIFIED_MARKER)?;
        sync_dir_handle(root)
    });
    if result.is_err() {
        let _ = root.remove_file(&temp);
    }
    result
}

#[cfg(unix)]
fn sync_dir_handle(dir: &Dir) -> io::Result<()> {
    dir.try_clone()?.into_std_file().sync_all()
}

#[cfg(not(unix))]
fn sync_dir_handle(_: &Dir) -> io::Result<()> {
    Ok(())
}

/// The model base URL: the flag, then `CIDX_MODEL_BASE_URL`, then the CDN default.
pub(crate) fn model_base_url(flag: Option<String>) -> io::Result<String> {
    match (flag, env::var("CIDX_MODEL_BASE_URL")) {
        (Some(url), _) | (None, Ok(url)) => Ok(url),
        (None, Err(env::VarError::NotPresent)) => Ok(DEFAULT_BASE_URL.to_owned()),
        (None, Err(env::VarError::NotUnicode(_))) => {
            Err(invalid("CIDX_MODEL_BASE_URL must use UTF-8"))
        }
    }
}

struct Remote {
    version_url: String,
    agent: Agent,
}

impl Remote {
    fn new(base_url: &str, name: &str, version: &str) -> io::Result<Self> {
        let https = validate_base_url(base_url)?;
        let agent = Agent::config_builder()
            .max_redirects(0)
            .https_only(https)
            .timeout_connect(Some(Duration::from_secs(15)))
            .timeout_recv_response(Some(Duration::from_secs(30)))
            .timeout_per_read(Some(Duration::from_secs(30)));
        let agent = if https { agent } else { agent.proxy(None) };
        Ok(Self {
            agent: agent.build().into(),
            version_url: format!("{}/{name}/{version}", base_url.trim_end_matches('/')),
        })
    }

    fn get(&self, path: &str) -> io::Result<impl Read + use<>> {
        let response = self
            .agent
            .get(format!("{}/{path}", self.version_url))
            .call()
            .map_err(|err| match err {
                ureq::Error::StatusCode(status) => {
                    io::Error::other(format!("HTTP {status} fetching {path}"))
                }
                _ => io::Error::other(format!("HTTP request failed for {path}")),
            })?;
        if response.status() != StatusCode::OK {
            return Err(io::Error::other(format!(
                "HTTP {} fetching {path}",
                response.status().as_u16()
            )));
        }
        Ok(response.into_body().into_reader())
    }
}

pub(crate) fn validate_base_url(base_url: &str) -> io::Result<bool> {
    let uri: Uri = base_url
        .parse()
        .map_err(|_| invalid("invalid model base URL"))?;
    let host = uri
        .host()
        .filter(|host| !host.is_empty())
        .ok_or_else(|| invalid("model base URL needs a host"))?;
    if uri.query().is_some()
        || base_url.contains('#')
        || uri.authority().is_some_and(|a| a.as_str().contains('@'))
    {
        return Err(invalid(
            "model base URL must omit credentials, query, and fragment",
        ));
    }
    let https = uri.scheme_str() == Some("https");
    let loopback = host
        .trim_matches(['[', ']'])
        .parse::<IpAddr>()
        .is_ok_and(|ip| ip.is_loopback());
    if !(https || uri.scheme_str() == Some("http") && loopback) {
        return Err(invalid(
            "model base URL requires HTTPS or a loopback HTTP address",
        ));
    }
    Ok(https)
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;

    const WEIGHTS: &[u8] = b"synthetic weights";

    fn record(root: &Path, files: &[(&str, &[u8])]) -> Dir {
        let manifest = Manifest {
            metadata: ModelMetadata::default(),
            files: files
                .iter()
                .map(|(path, bytes)| {
                    fs::write(root.join(path), bytes).unwrap();
                    ModelFile {
                        path: (*path).to_owned(),
                        size: bytes.len() as u64,
                        sha256: format!("{:x}", Sha256::digest(bytes)),
                        modified_ns: modified_ns(fs::metadata(root.join(path)).unwrap().modified()),
                    }
                })
                .collect(),
        };
        fs::write(
            root.join(VERIFIED_MARKER),
            serde_json::to_vec(&manifest).unwrap(),
        )
        .unwrap();
        Dir::open_ambient_dir(root, ambient_authority()).unwrap()
    }

    #[test]
    fn base_url_requires_https_or_loopback_http_without_extras() {
        for url in [
            "http://example.com/models",
            "http://localhost/models",
            "https://user@example.com/models",
            "https://user:secret@example.com/models",
            "https://example.com/models?token=x",
            "https://example.com/models#fragment",
            "ftp://127.0.0.1/models",
            "example.com/models",
        ] {
            assert!(Remote::new(url, "a", "1").is_err(), "{url}");
        }
        for url in [
            "https://example.com/models",
            "http://127.0.0.1:8080/models",
            "http://[::1]/models",
        ] {
            assert!(Remote::new(url, "a", "1").is_ok(), "{url}");
        }
    }

    #[test]
    fn model_ids_reject_traversal_and_other_spellings() {
        for id in [
            "",
            ".",
            "..",
            "../escape",
            "a/b",
            ".hidden",
            "-flag",
            "Upper",
        ] {
            assert!(!valid_id(id), "{id:?}");
        }
        assert!(valid_id("embeddinggemma-2.1_b"));
    }

    #[test]
    fn manifest_rejects_paths_that_differ_only_in_letter_case() {
        let manifest = |paths: &[&str]| {
            let files: Vec<_> = paths
                .iter()
                .map(|path| serde_json::json!({"path": path, "size": 0, "sha256": "0".repeat(64)}))
                .collect();
            serde_json::to_vec(&serde_json::json!({ "files": files })).unwrap()
        };
        for paths in [["Weights", "weights"], ["A/x", "a/y"], ["a", "A/x"]] {
            let err = Manifest::parse(&manifest(&paths), MAX_MANIFEST_BYTES).unwrap_err();
            assert!(err.to_string().contains("letter case"), "{paths:?}: {err}");
        }
        Manifest::parse(&manifest(&["a/x", "a/y"]), MAX_MANIFEST_BYTES).unwrap();
    }

    #[test]
    fn manifest_metadata_is_optional_validated_and_kept_in_the_marker() {
        let file = r#"{"path":"a.bin","size":0,"sha256":"e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"}"#;
        let parse = |fields: &str| {
            Manifest::parse(
                format!(r#"{{{fields}"files":[{file}]}}"#).as_bytes(),
                MAX_MANIFEST_BYTES,
            )
        };
        assert_eq!(parse("").unwrap().metadata, ModelMetadata::default());
        let fingerprint = "0123456789abcdef".repeat(4);
        let light = parse(&format!(
            r#""backend":"qqi","max_tokens":512,"query_compatible_with":[{{"model":"google/embeddinggemma-2@914f7f8","fingerprint":"{fingerprint}"}}],"published_by":"a later cidx","#
        ))
        .unwrap();
        assert_eq!(
            light.metadata,
            ModelMetadata {
                backend: Some(ModelBackend::Qqi),
                max_tokens: Some(512),
                query_compatible_with: vec![CompatibleModel {
                    model: "google/embeddinggemma-2@914f7f8".into(),
                    fingerprint: fingerprint.clone(),
                }],
            }
        );
        let marker = Manifest::parse(&serde_json::to_vec(&light).unwrap(), MAX_MARKER_BYTES);
        assert_eq!(marker.unwrap().metadata, light.metadata);
        let compatible = |model: &str, fingerprint: &str| {
            format!(
                r#""query_compatible_with":[{{"model":"{model}","fingerprint":"{fingerprint}"}}],"#
            )
        };
        for invalid in [
            r#""backend":"tpu","#.to_owned(),
            r#""max_tokens":0,"#.to_owned(),
            compatible("full", &fingerprint.to_ascii_uppercase()),
            compatible("full", &fingerprint[1..]),
            compatible("", &fingerprint),
            compatible("full\n", &fingerprint),
        ] {
            assert!(parse(&invalid).is_err(), "{invalid}");
        }
        assert!("full".parse::<CompatibleModel>().is_err());
        assert_eq!(
            format!("google/embeddinggemma-2@914f7f8={fingerprint}")
                .parse::<CompatibleModel>()
                .unwrap()
                .model,
            "google/embeddinggemma-2@914f7f8"
        );
    }

    #[test]
    fn verification_rejects_unlisted_and_missing_entries() {
        let scratch = tempfile::tempdir().unwrap();
        let dir = record(scratch.path(), &[("weights", WEIGHTS)]);
        fs::write(scratch.path().join("extra"), []).unwrap();
        let unlisted = verify_dir(&dir, Check::Full).unwrap_err();
        assert!(
            unlisted.to_string().contains("unlisted entry"),
            "{unlisted}"
        );

        fs::remove_file(scratch.path().join("extra")).unwrap();
        fs::remove_file(scratch.path().join("weights")).unwrap();
        let missing = verify_dir(&dir, Check::Recorded).unwrap_err();
        assert!(missing.to_string().contains("missing weights"), "{missing}");
    }

    struct InterruptedOnce<'a> {
        interrupted: bool,
        bytes: &'a [u8],
    }

    impl Read for InterruptedOnce<'_> {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            if !std::mem::replace(&mut self.interrupted, true) {
                return Err(io::ErrorKind::Interrupted.into());
            }
            self.bytes.read(buf)
        }
    }

    #[test]
    fn check_retries_an_interrupted_read() {
        let file = ModelFile {
            path: "weights".into(),
            size: WEIGHTS.len() as u64,
            sha256: format!("{:x}", Sha256::digest(WEIGHTS)),
            modified_ns: None,
        };
        let reader = InterruptedOnce {
            interrupted: false,
            bytes: WEIGHTS,
        };
        let mut output = Vec::new();
        file.check(reader, &mut output).unwrap();
        assert_eq!(output, WEIGHTS);
    }

    #[test]
    fn recorded_check_rehashes_a_file_whose_time_changed() {
        let scratch = tempfile::tempdir().unwrap();
        let dir = record(scratch.path(), &[("weights", WEIGHTS)]);
        verify_dir(&dir, Check::Recorded).unwrap();

        let weights = scratch.path().join("weights");
        let recorded = fs::metadata(&weights).unwrap().modified().unwrap();
        fs::write(&weights, b"synthetic weightz").unwrap();
        fs::File::options()
            .write(true)
            .open(&weights)
            .unwrap()
            .set_modified(recorded + Duration::from_secs(1))
            .unwrap();
        let err = verify_dir(&dir, Check::Recorded).unwrap_err();
        assert!(err.to_string().contains("SHA-256 mismatch"), "{err}");
    }

    #[test]
    fn recorded_check_refreshes_the_time_of_a_matching_file() {
        let scratch = tempfile::tempdir().unwrap();
        let dir = record(scratch.path(), &[("weights", WEIGHTS)]);
        let weights = scratch.path().join("weights");
        let touched = fs::metadata(&weights).unwrap().modified().unwrap() + Duration::from_secs(1);
        fs::File::options()
            .write(true)
            .open(&weights)
            .unwrap()
            .set_modified(touched)
            .unwrap();

        let refreshed = verify_dir(&dir, Check::Recorded).unwrap().unwrap();
        replace_marker(&dir, &refreshed).unwrap();
        assert_eq!(
            read_marker(&dir).unwrap().files[0].modified_ns,
            modified_ns(Ok(touched))
        );
        assert!(verify_dir(&dir, Check::Recorded).unwrap().is_none());

        fs::write(scratch.path().join(".verified.tmp-12-345"), b"partial").unwrap();
        verify_dir(&dir, Check::Full).unwrap();
        fs::write(scratch.path().join(".verified.tmp-1-2.safetensors"), []).unwrap();
        assert!(verify_dir(&dir, Check::Full).is_err());
    }

    #[test]
    fn recorded_check_accepts_same_size_content_with_the_recorded_time() {
        let scratch = tempfile::tempdir().unwrap();
        let dir = record(scratch.path(), &[("weights", WEIGHTS)]);
        let weights = scratch.path().join("weights");
        let recorded = fs::metadata(&weights).unwrap().modified().unwrap();
        fs::write(&weights, b"synthetic weightz").unwrap();
        fs::File::options()
            .write(true)
            .open(&weights)
            .unwrap()
            .set_modified(recorded)
            .unwrap();

        verify_dir(&dir, Check::Recorded).unwrap();
        let err = verify_dir(&dir, Check::Full).unwrap_err();
        assert!(err.to_string().contains("SHA-256 mismatch"), "{err}");
    }
}
