//! The MLX runtime an `mlx` build loads at run time: which one, from where, and how cidx
//! packages and fetches its own copy.
//!
//! [`resolve`] is the one place that picks a runtime. It tries `CIDX_MLX_DIR` alone when set,
//! and otherwise gemlet's search (`GEMLET_MLX_DIR` or Ollama) followed by the verified package
//! in `<data-dir>/runtimes/mlx/<VERSION>`. It never downloads: only `cidx runtime fetch` and
//! `cidx setup` do, because a runtime is about 200 MB.

#[cfg(feature = "mlx")]
use std::path::{Path, PathBuf};
use std::{env, io};

use serde::Serialize;

#[cfg(feature = "mlx")]
use crate::{
    model_settings::{ModelSettings, QqiDevice},
    models,
};

/// The package name under `<base>/` and `<data-dir>/runtimes/`.
pub(crate) const NAME: &str = "mlx";
/// The package this cidx fetches and loads from its data directory. It names the mlx-c release
/// gemlet's bindings target, `SUPPORTED_MLX` in gemlet, and a package revision, so a rebuilt
/// runtime for the same ABI gets a new version without changing the ABI it claims.
pub(crate) const VERSION: &str = "mlx-c-0.8.0-1";
/// Names the one runtime directory to use, replacing every other location.
#[cfg(feature = "mlx")]
pub(crate) const DIR_ENV: &str = "CIDX_MLX_DIR";
pub(crate) const DEFAULT_BASE_URL: &str = "https://cdn.fugl.dev/runtimes";
#[cfg(feature = "mlx")]
pub(crate) const FETCH_HINT: &str = "Run cidx runtime fetch to install one";

/// Where the loaded runtime came from.
#[cfg(feature = "mlx")]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum RuntimeOrigin {
    CidxDir,
    GemletDir,
    Ollama,
    DataDir,
}

#[cfg(feature = "mlx")]
impl RuntimeOrigin {
    pub(crate) fn name(self) -> &'static str {
        match self {
            Self::CidxDir => DIR_ENV,
            Self::GemletDir => "GEMLET_MLX_DIR",
            Self::Ollama => "Ollama",
            Self::DataDir => "cidx data dir",
        }
    }
}

/// The runtime base URL: the flag, then the `runtimes` sibling of `CIDX_MODEL_BASE_URL`, then
/// the CDN default.
pub(crate) fn base_url(flag: Option<String>) -> io::Result<String> {
    if let Some(url) = flag {
        return Ok(url);
    }
    match env::var("CIDX_MODEL_BASE_URL") {
        Ok(url) => Ok(sibling(&url)),
        Err(env::VarError::NotPresent) => Ok(DEFAULT_BASE_URL.to_owned()),
        Err(env::VarError::NotUnicode(_)) => {
            Err(io::Error::other("CIDX_MODEL_BASE_URL must use UTF-8"))
        }
    }
}

/// `https://host/models` becomes `https://host/runtimes`, and a URL without a path gains one.
fn sibling(model_base: &str) -> String {
    let trimmed = model_base.trim_end_matches('/');
    let path_start = trimmed
        .find("://")
        .map(|scheme| scheme + 3)
        .and_then(|authority| trimmed[authority..].find('/').map(|path| authority + path));
    match (path_start, trimmed.rfind('/')) {
        (Some(_), Some(last)) => format!("{}/runtimes", &trimmed[..last]),
        _ => format!("{trimmed}/runtimes"),
    }
}

/// How much the configured models depend on MLX in an `mlx` build.
#[cfg(feature = "mlx")]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum MlxUse {
    /// A full model, which runs only on MLX in this build, or `CIDX_QQI_DEVICE=mlx`.
    Required,
    /// Light models on `auto`, which use MLX for sustained work and otherwise the CPU.
    Preferred,
    /// Light models on `CIDX_QQI_DEVICE=cpu`.
    Unused,
}

/// Whether `models` need MLX. A model that is not installed and is not the default counts as
/// light, since only the cache can supply it and its manifest is unknown until it is fetched.
#[cfg(feature = "mlx")]
pub(crate) fn mlx_use(
    models: &ModelSettings,
    model_dir: Option<&Path>,
    device: QqiDevice,
) -> MlxUse {
    let full = |model: &crate::model_settings::ModelRef| {
        model.is_default()
            || matches!(
                models::CachedModel::open(model).map(|cached| cached.map(|cached| cached.metadata())),
                Ok(Some(Ok(metadata))) if metadata.backend.unwrap_or_default() == models::ModelBackend::Full
            )
    };
    let any_full =
        model_dir.is_some() || full(&models.index_model.value) || full(&models.query_model.value);
    match device {
        _ if any_full => MlxUse::Required,
        QqiDevice::Mlx => MlxUse::Required,
        QqiDevice::Auto => MlxUse::Preferred,
        QqiDevice::Cpu => MlxUse::Unused,
    }
}

/// The runtime `cidx config` and `cidx doctor` report, from [`resolve`].
#[derive(Debug, Serialize)]
pub(crate) struct RuntimeReport {
    value: Option<String>,
    source: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    mlx_version: Option<String>,
    /// The package `cidx runtime fetch` installs, as `name/version`.
    package: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<String>,
}

impl RuntimeReport {
    pub(crate) fn current() -> Self {
        let package = format!("{NAME}/{VERSION}");
        #[cfg(feature = "mlx")]
        return match resolve() {
            Ok(runtime) => Self {
                value: Some(runtime.dir.to_string_lossy().into_owned()),
                source: runtime.origin.name().to_owned(),
                mlx_version: Some(runtime.mlx_version.clone()),
                package,
                error: None,
            },
            Err(error) => Self {
                value: None,
                source: "none".to_owned(),
                mlx_version: None,
                package,
                error: Some(error.to_string()),
            },
        };
        #[cfg(not(feature = "mlx"))]
        Self {
            value: None,
            source: "unused: this build has no MLX".to_owned(),
            mlx_version: None,
            package,
            error: None,
        }
    }

    /// A line for `cidx doctor`: where the runtime loads from, or why none does.
    #[cfg(feature = "mlx")]
    pub(crate) fn summary(&self) -> Result<String, String> {
        match (&self.value, &self.error) {
            (Some(dir), _) => Ok(format!(
                "MLX {} from {} ({dir})",
                self.mlx_version.as_deref().unwrap_or("unknown"),
                self.source
            )),
            (None, Some(error)) => Err(error.clone()),
            (None, None) => Err(self.source.clone()),
        }
    }
}

#[cfg(feature = "mlx")]
pub(crate) use resolution::resolve;

/// License files Ollama ships beside its runtime, and their names in a runtime package. MLX
/// compiles in metal-cpp, fmt and nlohmann/json.
#[cfg(feature = "mlx")]
const OLLAMA_NOTICES: [(&str, &str); 5] = [
    ("MLX_LICENSE", "LICENSE-mlx"),
    ("MLX_C_LICENSE", "LICENSE-mlx-c"),
    ("METAL_CPP_LICENSE.txt", "LICENSE-metal-cpp.txt"),
    ("FMT_LICENSE", "LICENSE-fmt"),
    ("JSON_LICENSE.MIT", "LICENSE-json.txt"),
];
/// MIT requires its text with every copy, so a package always carries these two.
#[cfg(feature = "mlx")]
const REQUIRED_NOTICES: [&str; 2] = ["LICENSE-mlx", "LICENSE-mlx-c"];
#[cfg(feature = "mlx")]
const NOTICE: &str = "NOTICE.md";

/// Packages the runtime in `from`, or Ollama's when absent, as `<out>/mlx/<version>/` with
/// Ollama's license files, a generated provenance notice and `files`. It refuses a runtime this
/// build cannot load, so a published package always matches the bindings that will load it.
#[cfg(feature = "mlx")]
pub(crate) fn package(
    from: Option<&Path>,
    files: &[models::PackageFile],
    out: &Path,
    version: &str,
) -> Result<models::PackageReport, Box<dyn std::error::Error>> {
    use gemlet::mlx_runtime::{self, RuntimeSource};

    let dir = match from {
        Some(dir) => dir.to_path_buf(),
        None => mlx_runtime::default_candidates()
            .into_iter()
            .filter(|candidate| candidate.source == RuntimeSource::Ollama)
            .map(|candidate| candidate.dir)
            .find(|dir| mlx_runtime::present(dir).is_ok())
            .ok_or("no Ollama MLX runtime found; pass --from DIR")?,
    };
    let info = mlx_runtime::load(&dir)?;
    let search: Vec<PathBuf> = std::iter::once(dir.clone())
        .chain(dir.parent().map(Path::to_path_buf))
        .collect();
    let notices: Vec<(&str, PathBuf)> = OLLAMA_NOTICES
        .into_iter()
        .filter_map(|(source, packaged)| {
            search
                .iter()
                .map(|dir| dir.join(source))
                .find(|path| path.is_file())
                .map(|path| (packaged, path))
        })
        .collect();
    let notice_dir = tempfile::tempdir()?;
    let notice = notice_dir.path().join(NOTICE);
    std::fs::write(&notice, notice_text(&dir, &info.mlx_version, &notices))?;
    let named = |path: &str| files.iter().any(|file| file.path() == path);
    let all: Vec<models::PackageFile> = gemlet::mlx_runtime::FILES
        .into_iter()
        .map(|file| models::PackageFile::new(file, dir.join(file)))
        .chain(
            notices
                .iter()
                .filter(|(packaged, _)| !named(packaged))
                .map(|(packaged, path)| models::PackageFile::new(packaged, path.clone())),
        )
        .chain((!named(NOTICE)).then(|| models::PackageFile::new(NOTICE, notice.clone())))
        .chain(files.iter().cloned())
        .collect();
    if let Some(missing) = REQUIRED_NOTICES
        .into_iter()
        .find(|required| !all.iter().any(|file| file.path() == *required))
    {
        return Err(format!(
            "the runtime package needs {missing}, which {} lacks; add it with --file {missing}=<path>",
            dir.display()
        )
        .into());
    }
    Ok(models::package(
        None,
        &all,
        out,
        NAME,
        version,
        models::ModelMetadata::default(),
    )?)
}

/// Provenance for a package: what it holds, which MLX it reports, and who built it.
#[cfg(feature = "mlx")]
fn notice_text(dir: &Path, mlx_version: &str, notices: &[(&str, PathBuf)]) -> String {
    let build = match ollama_version(dir) {
        Some(version) => format!(
            "Copied unmodified from the runtime bundled with Ollama {version} (`Ollama.app/Contents/Resources/{}`), which Ollama builds from MLX and mlx-c sources.",
            dir.file_name()
                .map(|name| name.to_string_lossy())
                .unwrap_or_default()
        ),
        None => "Copied unmodified from a local MLX runtime directory.".to_owned(),
    };
    let licenses = notices
        .iter()
        .map(|(packaged, _)| format!("`{packaged}`"))
        .collect::<Vec<_>>()
        .join(", ");
    format!(
        "# MLX runtime for cidx\n\nThis package holds the MLX runtime that an `mlx` build of cidx loads at run time: `libmlxc.dylib` (mlx-c, the C API), `libmlx.dylib` and `mlx.metallib` (MLX and its Metal kernels). MLX and mlx-c are Copyright © Apple Inc. and licensed under the MIT License.\n\n- MLX version, as `mlx_version` reports it: `{mlx_version}`.\n- C API the loading bindings target: {}.\n- Build: {build}\n- License files: {licenses}.\n",
        gemlet::mlx_runtime::BINDINGS
    )
}

/// The version in the `Info.plist` of the Ollama app that holds `dir`, if it is one.
#[cfg(feature = "mlx")]
fn ollama_version(dir: &Path) -> Option<String> {
    let contents = dir.parent()?.parent()?;
    if !contents
        .parent()?
        .file_name()?
        .to_str()?
        .eq_ignore_ascii_case("Ollama.app")
    {
        return None;
    }
    let plist = std::fs::read_to_string(contents.join("Info.plist")).ok()?;
    let pattern = regex::Regex::new(
        r"<key>CFBundleShortVersionString</key>\s*<string>([0-9A-Za-z.\-]+)</string>",
    )
    .ok()?;
    Some(pattern.captures(&plist)?[1].to_owned())
}

#[cfg(feature = "mlx")]
mod resolution {
    use std::{fmt, path::PathBuf, sync::OnceLock};

    use gemlet::mlx_runtime::{self, RuntimeSource};

    use super::{DIR_ENV, FETCH_HINT, NAME, RuntimeOrigin, VERSION};
    use crate::models::Cache;

    /// The runtime this process loaded.
    #[derive(Clone, Debug)]
    pub(crate) struct Resolved {
        pub(crate) dir: PathBuf,
        pub(crate) origin: RuntimeOrigin,
        pub(crate) mlx_version: String,
    }

    /// No runtime loaded, with what cidx found instead.
    #[derive(Debug)]
    pub(crate) struct Unavailable(String);

    impl fmt::Display for Unavailable {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            write!(f, "no usable MLX runtime: {}. {FETCH_HINT}", self.0)
        }
    }

    impl std::error::Error for Unavailable {}

    static RESOLVED: OnceLock<Resolved> = OnceLock::new();

    /// Loads the first usable runtime in cidx's order, or returns the one already loaded. A
    /// failure is not remembered, so a later call finds a runtime installed in between.
    pub(crate) fn resolve() -> Result<&'static Resolved, Unavailable> {
        if let Some(resolved) = RESOLVED.get() {
            return Ok(resolved);
        }
        let (candidates, mut unusable) = candidates();
        let mut searched = Vec::new();
        for (origin, dir) in candidates {
            match mlx_runtime::load(&dir) {
                Ok(info) => {
                    let resolved = Resolved {
                        dir: info.dir.clone(),
                        origin,
                        mlx_version: info.mlx_version.clone(),
                    };
                    return Ok(RESOLVED.get_or_init(|| resolved));
                }
                Err(error) if error.is_unavailable() => searched.push(dir.display().to_string()),
                Err(error) => {
                    unusable.get_or_insert_with(|| error.to_string());
                }
            }
        }
        Err(Unavailable(unusable.unwrap_or_else(|| {
            format!("none found in {}", searched.join(", "))
        })))
    }

    /// The directories to try in order, and a reason the cidx package is unusable, if it is.
    fn candidates() -> (Vec<(RuntimeOrigin, PathBuf)>, Option<String>) {
        if let Some(dir) = std::env::var_os(DIR_ENV).filter(|dir| !dir.is_empty()) {
            return (vec![(RuntimeOrigin::CidxDir, dir.into())], None);
        }
        let mut candidates: Vec<_> = mlx_runtime::default_candidates()
            .into_iter()
            .map(|candidate| {
                let origin = match candidate.source {
                    RuntimeSource::Environment => RuntimeOrigin::GemletDir,
                    RuntimeSource::Ollama | RuntimeSource::Explicit => RuntimeOrigin::Ollama,
                };
                (origin, candidate.dir)
            })
            .collect();
        let installed =
            Cache::runtimes_from_env().and_then(|cache| cache.verified_version(NAME, VERSION));
        let unusable = match installed {
            Ok(Some(dir)) => {
                candidates.push((RuntimeOrigin::DataDir, dir));
                None
            }
            Ok(None) => None,
            Err(error) => Some(format!(
                "the installed runtime {NAME}/{VERSION} failed verification ({error}); remove it and fetch it again"
            )),
        };
        (candidates, unusable)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn runtimes_sit_beside_the_model_base() {
        for (model, runtime) in [
            (
                "https://cdn.fugl.dev/models",
                "https://cdn.fugl.dev/runtimes",
            ),
            (
                "https://cdn.fugl.dev/models/",
                "https://cdn.fugl.dev/runtimes",
            ),
            ("https://host/a/models", "https://host/a/runtimes"),
            ("http://127.0.0.1:8000", "http://127.0.0.1:8000/runtimes"),
            ("http://127.0.0.1:8000/", "http://127.0.0.1:8000/runtimes"),
        ] {
            assert_eq!(sibling(model), runtime, "{model}");
        }
    }
}
