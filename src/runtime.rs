//! The MLX runtime an `mlx` build loads at run time: which one, from where, and how cidx
//! packages and fetches its own copy.
//!
//! cidx runs only the runtime it was tested with. [`PINNED`] holds the SHA-256 of its three
//! files, and every candidate except an explicit `CIDX_MLX_DIR` is hashed against it before
//! anything opens it. [`resolve`] loads the first match; [`probe`] finds it without loading, for
//! commands that only report. Neither downloads: only `cidx runtime fetch` and `cidx setup` do,
//! because a runtime is about 200 MB.

#[cfg(feature = "mlx")]
use std::path::{Path, PathBuf};
#[cfg(feature = "mlx")]
use std::{env, io};

use serde::Serialize;

#[cfg(feature = "mlx")]
use crate::{
    model_settings::{ModelSettings, QqiDevice},
    models,
};

/// The package name under `<base>/` and `<data-dir>/runtimes/`.
pub(crate) const NAME: &str = "mlx";

/// What cidx knows about the one runtime it loads. Everything derived from it, the digests the
/// loader checks, the package version fetch installs and the provenance in `NOTICE.md`, reads
/// it from here. `packaging/mlx-runtime/README.md` describes how to change it.
#[cfg_attr(
    not(feature = "mlx"),
    allow(
        dead_code,
        reason = "a build without mlx only names the package version"
    )
)]
pub(crate) struct PinnedRuntime {
    /// The package version. It names the mlx-c release gemlet's bindings target and a package
    /// revision, so a rebuilt runtime for the same ABI gets a new version without changing the
    /// ABI it claims.
    pub(crate) version: &'static str,
    /// Each runtime file and its SHA-256, in the order of gemlet's `FILES`.
    pub(crate) files: [(&'static str, &'static str); 3],
    /// What the runtime's `mlx_version` reports.
    pub(crate) mlx_version: &'static str,
    pub(crate) mlx_commit: &'static str,
    pub(crate) mlx_c_commit: &'static str,
    pub(crate) mlx_c_release: &'static str,
    /// The Ollama release whose bundled runtime this is, and its directory under
    /// `Ollama.app/Contents/Resources`.
    pub(crate) ollama_version: &'static str,
    pub(crate) ollama_dir: &'static str,
}

/// The runtime this cidx was tested with: Ollama 0.40.19's `mlx_metal_v3`, packaged unmodified.
/// Changing a digest changes the native code every `mlx` build runs, so it needs a golden-test
/// run on the new runtime and a new package version.
pub(crate) const PINNED_RUNTIME: PinnedRuntime = PinnedRuntime {
    version: "mlx-c-0.8.0-1",
    files: [
        (
            "libmlxc.dylib",
            "3ec7fb674c999690b173fa8d31e4974414810fe018bf755d035c83c7582fbf4a",
        ),
        (
            "libmlx.dylib",
            "ffa2fb098241fb229d1870b6c7bed2b88c15bb41e94cdb66b1548487cadd2d5e",
        ),
        (
            "mlx.metallib",
            "9a5196fef4f35497f0faceabfc47fe7188e78b0f2bb79fcd0349fdc640288977",
        ),
    ],
    mlx_version: "0.32.4-82-gfc344c9",
    mlx_commit: "fc344c986c4169d99f76b5d95ae6b4a58a359a63",
    mlx_c_commit: "a26f2d584a14ec619ae8db9a09be03becd47598a",
    mlx_c_release: "v0.8.0",
    ollama_version: "0.40.19",
    ollama_dir: "mlx_metal_v3",
};

/// The package this cidx fetches and loads from its data directory.
pub(crate) const VERSION: &str = PINNED_RUNTIME.version;
/// Names the one runtime directory to use, replacing every other location.
#[cfg(feature = "mlx")]
pub(crate) const DIR_ENV: &str = "CIDX_MLX_DIR";
#[cfg(feature = "mlx")]
pub(crate) const DEFAULT_BASE_URL: &str = "https://cdn.fugl.dev/runtimes";
#[cfg(feature = "mlx")]
pub(crate) const FETCH_HINT: &str = "Run cidx runtime fetch to install one";

/// [`PINNED_RUNTIME`]'s digests in the form gemlet checks.
#[cfg(feature = "mlx")]
pub(crate) const PINNED: [gemlet::mlx_runtime::PinnedFile<'static>; 3] = {
    use gemlet::mlx_runtime::PinnedFile;
    let [(a, a_sha256), (b, b_sha256), (c, c_sha256)] = PINNED_RUNTIME.files;
    [
        PinnedFile {
            file: a,
            sha256: a_sha256,
        },
        PinnedFile {
            file: b,
            sha256: b_sha256,
        },
        PinnedFile {
            file: c,
            sha256: c_sha256,
        },
    ]
};

/// Where a runtime came from.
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

    /// Only a runtime the user names in `CIDX_MLX_DIR` runs without matching [`PINNED`].
    fn pinned(self) -> bool {
        self != Self::CidxDir
    }

    fn describe(self) -> &'static str {
        match self {
            Self::CidxDir => "the MLX runtime in CIDX_MLX_DIR",
            Self::GemletDir => "the MLX runtime in GEMLET_MLX_DIR",
            Self::Ollama => "Ollama's MLX runtime",
            Self::DataDir => "cidx's MLX runtime package",
        }
    }
}

/// The runtime base URL: the flag, then the `runtimes` sibling of `CIDX_MODEL_BASE_URL`, then
/// the CDN default.
#[cfg(feature = "mlx")]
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
#[cfg(feature = "mlx")]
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
/// `--model-dir` always loads as the full model.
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

/// The runtime `cidx config`, `cidx doctor` and `cidx runtime status` report. It comes from the
/// runtime this process loaded, or else from [`probe`], so reporting never loads a runtime.
#[derive(Debug, Serialize)]
pub(crate) struct RuntimeReport {
    value: Option<String>,
    source: String,
    /// `sha256` when the files match the runtime this cidx was tested with, `unpinned` for a
    /// `CIDX_MLX_DIR` runtime, which cidx trusts without checking.
    #[serde(skip_serializing_if = "Option::is_none")]
    verification: Option<&'static str>,
    /// Whether this process loaded it. A report from a fresh process checked it without loading.
    #[serde(skip_serializing_if = "Option::is_none")]
    loaded: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    mlx_version: Option<String>,
    /// The package `cidx runtime fetch` installs, as `name/version`.
    package: String,
    /// Runtimes passed over because they differ from the tested one.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    skipped: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    warning: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<String>,
}

impl RuntimeReport {
    pub(crate) fn current() -> Self {
        let package = format!("{NAME}/{VERSION}");
        #[cfg(feature = "mlx")]
        return resolution::report(package);
        #[cfg(not(feature = "mlx"))]
        Self {
            value: None,
            source: "unused: this build has no MLX".to_owned(),
            verification: None,
            loaded: None,
            mlx_version: None,
            package,
            skipped: Vec::new(),
            warning: None,
            error: None,
        }
    }

    /// A line for `cidx doctor`: where the runtime loads from, or why none does.
    #[cfg(feature = "mlx")]
    pub(crate) fn summary(&self) -> Result<String, String> {
        match (&self.value, &self.error, self.verification) {
            (Some(dir), _, Some("unpinned")) => Ok(format!(
                "unpinned runtime from {DIR_ENV} ({dir}), not verified until use; no other place was tried"
            )),
            (Some(dir), _, _) => Ok(format!(
                "MLX {} from {} ({dir}), matching the tested runtime's SHA-256 digests",
                self.mlx_version.as_deref().unwrap_or("unknown"),
                self.source
            )),
            (None, Some(error), _) => Err(error.clone()),
            (None, None, _) => Err(self.source.clone()),
        }
    }
}

#[cfg(feature = "mlx")]
pub(crate) use resolution::{probe, resolve};

/// Refuses a fetched runtime package whose files differ from [`PINNED`], so `fetch` never
/// installs a runtime this cidx would refuse to load.
#[cfg(feature = "mlx")]
pub(crate) fn check_package(dir: &Path, fetched: models::Fetched) -> io::Result<()> {
    gemlet::mlx_runtime::verify(dir, &PINNED).map_err(|error| {
        let next = match fetched {
            models::Fetched::Staged => format!(
                "so it installed nothing; fetch {NAME}/{VERSION} from a host that serves that runtime"
            ),
            models::Fetched::Installed => format!(
                "so remove the installed {NAME}/{VERSION} with cidx runtime remove {VERSION} and fetch it again from a host that serves that runtime"
            ),
        };
        io::Error::other(format!(
            "{error}. This cidx loads only the runtime it was tested with, {next}"
        ))
    })
}

/// A license file a runtime package carries: its name in the package, its name beside Ollama's
/// runtime when Ollama ships it, and what it covers.
#[cfg(feature = "mlx")]
struct Notice {
    packaged: &'static str,
    ollama: Option<&'static str>,
    covers: &'static str,
}

/// Every notice the pinned runtime needs. MLX compiles in metal-cpp, fmt, nlohmann/json and the
/// third-party code listed in `packaging/mlx-runtime/README.md`, whose notices Ollama does not
/// ship.
#[cfg(feature = "mlx")]
const NOTICES: [Notice; 19] = [
    Notice {
        packaged: "LICENSE-mlx",
        ollama: Some("MLX_LICENSE"),
        covers: "MLX, Copyright © 2023 Apple Inc., MIT License",
    },
    Notice {
        packaged: "LICENSE-mlx-c",
        ollama: Some("MLX_C_LICENSE"),
        covers: "mlx-c, Copyright (c) 2023 ml-explore, MIT License",
    },
    Notice {
        packaged: "LICENSE-metal-cpp.txt",
        ollama: Some("METAL_CPP_LICENSE.txt"),
        covers: "metal-cpp, Apache License 2.0",
    },
    Notice {
        packaged: "LICENSE-fmt",
        ollama: Some("FMT_LICENSE"),
        covers: "fmt, MIT License",
    },
    Notice {
        packaged: "LICENSE-json.txt",
        ollama: Some("JSON_LICENSE.MIT"),
        covers: "nlohmann/json, MIT License",
    },
    Notice {
        packaged: "LICENSE-json-third-party",
        ollama: None,
        covers: "Björn Hoehrmann's UTF-8 decoder and Florian Loitsch's Grisu2, which nlohmann/json contains, MIT License",
    },
    Notice {
        packaged: "LICENSE-pocketfft",
        ollama: None,
        covers: "pocketfft, MLX's CPU FFT, BSD-3-Clause",
    },
    Notice {
        packaged: "LICENSE-small_vector",
        ollama: None,
        covers: "V8's small vector, BSD-3-Clause",
    },
    Notice {
        packaged: "LICENSE-threadpool",
        ollama: None,
        covers: "progschj/ThreadPool, zlib License",
    },
    Notice {
        packaged: "LICENSE-expm1f",
        ollama: None,
        covers: "Norbert Juffa's expm1f in the Metal kernels, BSD-2-Clause",
    },
    Notice {
        packaged: "LICENSE-cexpf",
        ollama: None,
        covers: "NVIDIA Thrust's cexpf in the Metal kernels, Apache License 2.0",
    },
    Notice {
        packaged: "LICENSE-pytorch",
        ollama: None,
        covers: "PyTorch's Float8 conversion and hypot in the Metal kernels and its erf in MLX's CPU math, BSD-3-Clause",
    },
    Notice {
        packaged: "LICENSE-fastermath",
        ollama: None,
        covers: "fastermath's Cephes-derived exp polynomial in MLX's CPU math, BSD-3-Clause",
    },
    Notice {
        packaged: "LICENSE-simd_utils",
        ollama: None,
        covers: "simd_utils's Cephes-derived sin and cos in MLX's CPU math, BSD-2-Clause",
    },
    Notice {
        packaged: "LICENSE-neon_mathfun",
        ollama: None,
        covers: "Julien Pommier's neon_mathfun, which simd_utils's sin and cos come from, zlib License",
    },
    Notice {
        packaged: "LICENSE-fp16",
        ollama: None,
        covers: "the FP16 library's half-precision conversion in MLX's float16 type, MIT License",
    },
    Notice {
        packaged: "LICENSE-numpy",
        ollama: None,
        covers: "NumPy's einsum path search, which MLX's einsum follows, BSD-3-Clause",
    },
    Notice {
        packaged: "LICENSE-opt_einsum",
        ollama: None,
        covers: "opt_einsum, which NumPy's einsum path search comes from, MIT License",
    },
    Notice {
        packaged: "LICENSE-supervised-lda",
        ollama: None,
        covers: "supervised-lda's NumPy file reader, which MLX's .npy loader adapts, MIT License",
    },
];
#[cfg(feature = "mlx")]
const NOTICE: &str = "NOTICE.md";

/// Every file a package of the pinned runtime holds besides its manifest: the runtime, every
/// license in [`NOTICES`] and the provenance notice.
#[cfg(feature = "mlx")]
pub(crate) fn package_contents() -> Vec<&'static str> {
    gemlet::mlx_runtime::FILES
        .into_iter()
        .chain(NOTICES.iter().map(|notice| notice.packaged))
        .chain([NOTICE])
        .collect()
}

/// Packages the runtime in `from`, or Ollama's when absent, as `<out>/mlx/<version>/` with every
/// license in [`NOTICES`], a generated provenance notice and `files`. It refuses a runtime that
/// differs from [`PINNED`] without loading it, so a published package always holds the tested
/// runtime.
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
    let notice_dir = tempfile::tempdir()?;
    let notice = notice_dir.path().join(NOTICE);
    let all = package_files(&dir, files, &notice)?;
    mlx_runtime::verify(&dir, &PINNED)
        .map_err(|error| format!("{error}. cidx packages only the runtime it was tested with"))?;
    std::fs::write(&notice, notice_text(ollama_version(&dir).as_deref()))?;
    Ok(models::package(
        None,
        &all,
        out,
        NAME,
        version,
        models::ModelMetadata::default(),
    )?)
}

/// What a package of the runtime in `dir` holds: its three files, every license in [`NOTICES`]
/// from `files` or else from beside Ollama's runtime, the provenance notice at `notice` unless
/// `files` replaces it, and `files`. It names the first license nobody supplied.
#[cfg(feature = "mlx")]
fn package_files(
    dir: &Path,
    files: &[models::PackageFile],
    notice: &Path,
) -> Result<Vec<models::PackageFile>, String> {
    let search: Vec<PathBuf> = std::iter::once(dir.to_path_buf())
        .chain(dir.parent().map(Path::to_path_buf))
        .collect();
    let named = |path: &str| files.iter().any(|file| file.path() == path);
    let shipped: Vec<models::PackageFile> = NOTICES
        .iter()
        .filter(|notice| !named(notice.packaged))
        .filter_map(|notice| {
            let source = notice.ollama?;
            search
                .iter()
                .map(|dir| dir.join(source))
                .find(|path| path.is_file())
                .map(|path| models::PackageFile::new(notice.packaged, path))
        })
        .collect();
    let supplied = |notice: &&Notice| {
        named(notice.packaged) || shipped.iter().any(|file| file.path() == notice.packaged)
    };
    if let Some(missing) = NOTICES.iter().find(|notice| !supplied(notice)) {
        let source = match missing.ollama {
            Some(_) => "<path>".to_owned(),
            None => format!("packaging/mlx-runtime/{}", missing.packaged),
        };
        return Err(format!(
            "the runtime package needs {}, which {} lacks; add it with --file {}={source}",
            missing.packaged,
            dir.display(),
            missing.packaged
        ));
    }
    Ok(gemlet::mlx_runtime::FILES
        .into_iter()
        .map(|file| models::PackageFile::new(file, dir.join(file)))
        .chain(shipped)
        .chain((!named(NOTICE)).then(|| models::PackageFile::new(NOTICE, notice.to_path_buf())))
        .chain(files.iter().cloned())
        .collect())
}

/// Provenance for a package of the pinned runtime, naming the Ollama version it came from when
/// known.
#[cfg(feature = "mlx")]
fn notice_text(ollama: Option<&str>) -> String {
    let pinned = &PINNED_RUNTIME;
    let copied = match ollama {
        Some(version) => format!(
            "the runtime bundled with Ollama {version} (`Ollama.app/Contents/Resources/{}`)",
            pinned.ollama_dir
        ),
        None => "a local runtime directory whose files match those digests".to_owned(),
    };
    let licenses: String = NOTICES
        .iter()
        .map(|notice| format!("- `{}`: {}.\n", notice.packaged, notice.covers))
        .collect();
    let digests: String = pinned
        .files
        .iter()
        .map(|(file, sha256)| format!("- `{file}`: `{sha256}`\n"))
        .collect();
    format!(
        "# MLX runtime for cidx\n\n\
         This package holds the MLX runtime that an `mlx` build of cidx loads at run time: `libmlxc.dylib` (mlx-c, the C API), `libmlx.dylib` and `mlx.metallib` (MLX and its Metal kernels). cidx loads these files only when their SHA-256 digests match the ones compiled into it:\n\n{digests}\n\
         ## Build\n\n\
         - MLX `{mlx_commit}`, which `mlx_version` reports as `{mlx_version}`, and mlx-c `{mlx_c_commit}` ({mlx_c_release}), as Ollama {ollama_version} pins them in `MLX_VERSION` and `MLX_C_VERSION`.\n\
         - Copied unmodified from {copied}. The libraries are universal (x86_64 and arm64), as Ollama ships them.\n\
         - C API the loading bindings target: {bindings}.\n\n\
         ## Licenses\n\n{licenses}\n\
         MLX's Metal `erf` follows code Norbert Juffa posted at <https://stackoverflow.com/a/35148199>. The CPU `exp`, `sin` and `cos` polynomials come from the Cephes Math Library by Stephen L. Moshier, through fastermath and simd_utils.\n",
        mlx_commit = pinned.mlx_commit,
        mlx_version = pinned.mlx_version,
        mlx_c_commit = pinned.mlx_c_commit,
        mlx_c_release = pinned.mlx_c_release,
        ollama_version = pinned.ollama_version,
        bindings = gemlet::mlx_runtime::BINDINGS,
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
    use std::{
        fmt,
        path::{Path, PathBuf},
        sync::OnceLock,
    };

    use gemlet::mlx_runtime::{self, PinnedFile, RuntimeError, RuntimeInfo, RuntimeSource};

    use super::{
        DIR_ENV, FETCH_HINT, NAME, PINNED, PINNED_RUNTIME, RuntimeOrigin, RuntimeReport, VERSION,
    };
    use crate::models::Cache;

    /// The runtime this process loaded.
    #[derive(Clone, Debug)]
    pub(crate) struct Resolved {
        pub(crate) dir: PathBuf,
        pub(crate) origin: RuntimeOrigin,
        pub(crate) mlx_version: String,
    }

    /// No runtime loaded, with what cidx found instead and what to do about it.
    #[derive(Clone, Debug)]
    pub(crate) struct Unavailable {
        reason: String,
        hint: &'static str,
    }

    impl fmt::Display for Unavailable {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            write!(f, "no usable MLX runtime: {}. {}", self.reason, self.hint)
        }
    }

    impl std::error::Error for Unavailable {}

    /// A directory to try.
    #[derive(Clone, Debug, PartialEq, Eq)]
    pub(super) struct Candidate {
        pub(super) origin: RuntimeOrigin,
        pub(super) dir: PathBuf,
    }

    /// The first usable candidate with what using it returned, and notes on the candidates the
    /// search passed over.
    pub(super) struct Search<T> {
        pub(super) found: Result<(Candidate, T), Unavailable>,
        pub(super) skipped: Vec<String>,
    }

    /// Tries `candidates` in order with `attempt`. A pinned candidate that is absent or differs
    /// from its pins passes to the next; one that matches but fails to load ends the search,
    /// since every later pinned candidate holds the same bytes. A `CIDX_MLX_DIR` candidate is
    /// the only one, so any failure there ends it. `unlocated` notes candidates that could not
    /// be named at all.
    pub(super) fn search<T>(
        candidates: &[Candidate],
        unlocated: Vec<String>,
        mut attempt: impl FnMut(&Candidate) -> Result<T, RuntimeError>,
    ) -> Search<T> {
        let mut skipped = unlocated;
        let mut searched = Vec::new();
        for candidate in candidates {
            let error = match attempt(candidate) {
                Ok(value) => {
                    return Search {
                        found: Ok((candidate.clone(), value)),
                        skipped,
                    };
                }
                Err(error) => error,
            };
            if !candidate.origin.pinned() {
                return Search {
                    found: Err(Unavailable {
                        reason: format!(
                            "{DIR_ENV} is set, so cidx tried only {} and no other place: {error}",
                            candidate.dir.display()
                        ),
                        hint: "Unset CIDX_MLX_DIR to use Ollama's runtime or the package cidx runtime fetch installs",
                    }),
                    skipped,
                };
            }
            match error {
                error if error.is_unavailable() => {
                    searched.push(candidate.dir.display().to_string());
                }
                RuntimeError::Mismatch { .. }
                | RuntimeError::Incomplete { .. }
                | RuntimeError::Unreadable { .. } => skipped.push(skip_note(candidate, &error)),
                error => {
                    return Search {
                        found: Err(Unavailable {
                            reason: error.to_string(),
                            hint: "Its files match the tested runtime, so fetching it again will not help",
                        }),
                        skipped,
                    };
                }
            }
        }
        let reason = skipped
            .iter()
            .cloned()
            .chain((!searched.is_empty()).then(|| format!("none found in {}", searched.join(", "))))
            .collect::<Vec<_>>()
            .join("; ");
        Search {
            found: Err(Unavailable {
                reason,
                hint: FETCH_HINT,
            }),
            skipped,
        }
    }

    /// Why cidx passed over a pinned candidate. Only a digest mismatch means the runtime differs;
    /// a missing, unreadable or linked file leads with that reason.
    fn skip_note(candidate: &Candidate, error: &RuntimeError) -> String {
        let runtime = candidate.origin.describe();
        let note = match error {
            RuntimeError::Mismatch { .. } => format!(
                "{runtime} differs from the tested one, so cidx skipped it without loading it ({error})"
            ),
            _ => format!("{error}, so cidx skipped {runtime} without loading it"),
        };
        match candidate.origin {
            RuntimeOrigin::DataDir => {
                format!("{note}; remove it with cidx runtime remove {VERSION} and fetch it again")
            }
            _ => note,
        }
    }

    /// Hashes a pinned candidate before opening it. A `CIDX_MLX_DIR` runtime opens as it is.
    /// MLX opens `mlx.metallib` at its first GPU work, not here, so the time between the hash
    /// and the kernels' use lasts until then.
    pub(super) fn load(
        candidate: &Candidate,
        pins: &[PinnedFile<'_>],
    ) -> Result<&'static RuntimeInfo, RuntimeError> {
        if candidate.origin.pinned() {
            regular_files(&candidate.dir)?;
            mlx_runtime::load_verified(&candidate.dir, pins)
        } else {
            mlx_runtime::load(&candidate.dir)
        }
    }

    /// Checks a candidate as [`load`] would, without opening anything.
    pub(super) fn check(
        candidate: &Candidate,
        pins: &[PinnedFile<'_>],
    ) -> Result<(), RuntimeError> {
        if candidate.origin.pinned() {
            regular_files(&candidate.dir)?;
            mlx_runtime::verify(&candidate.dir, pins)
        } else {
            mlx_runtime::present(&candidate.dir)
        }
    }

    /// Refuses a runtime file that is a symbolic link. dyld resolves `libmlxc`'s
    /// `@loader_path` from the file a link points to, so a linked `libmlxc` would load the
    /// `libmlx` and kernels beside its target, which the digest check never read.
    fn regular_files(dir: &Path) -> Result<(), RuntimeError> {
        for file in mlx_runtime::FILES {
            match std::fs::symlink_metadata(dir.join(file)) {
                Ok(metadata) if metadata.file_type().is_symlink() => {
                    return Err(RuntimeError::Unreadable {
                        dir: dir.to_path_buf(),
                        file,
                        message:
                            "it is a symbolic link, and cidx loads only regular files it has hashed"
                                .to_owned(),
                    });
                }
                _ => {}
            }
        }
        Ok(())
    }

    /// The directories to try in order, as absolute paths, and why cidx's package could not be
    /// located when it cannot. A relative `CIDX_MLX_DIR` is refused rather than resolved against
    /// the working directory, since cidx would run whatever runtime it found there unchecked.
    fn located() -> Result<(Vec<Candidate>, Vec<String>), Unavailable> {
        let absolute = |dir: PathBuf| std::path::absolute(&dir).unwrap_or(dir);
        if let Some(dir) = std::env::var_os(DIR_ENV).filter(|dir| !dir.is_empty()) {
            let dir = PathBuf::from(dir);
            if !dir.is_absolute() {
                return Err(Unavailable {
                    reason: format!(
                        "{DIR_ENV} must name an absolute directory, not {}",
                        dir.display()
                    ),
                    hint: "Set CIDX_MLX_DIR to an absolute path, or unset it to use Ollama's runtime or the package cidx runtime fetch installs",
                });
            }
            let candidate = Candidate {
                origin: RuntimeOrigin::CidxDir,
                dir,
            };
            return Ok((vec![candidate], Vec::new()));
        }
        let mut candidates: Vec<_> = mlx_runtime::default_candidates()
            .into_iter()
            .map(|candidate| Candidate {
                origin: match candidate.source {
                    RuntimeSource::Environment => RuntimeOrigin::GemletDir,
                    RuntimeSource::Ollama | RuntimeSource::Explicit => RuntimeOrigin::Ollama,
                },
                dir: absolute(candidate.dir),
            })
            .collect();
        let unlocated = match Cache::runtimes_from_env() {
            Ok(cache) => {
                candidates.push(Candidate {
                    origin: RuntimeOrigin::DataDir,
                    dir: cache.version_path(NAME, VERSION),
                });
                Vec::new()
            }
            Err(error) => vec![format!(
                "cidx's MLX runtime package was not searched because its data directory is unusable: {error}"
            )],
        };
        Ok((candidates, unlocated))
    }

    static RESOLVED: OnceLock<Result<Resolved, Unavailable>> = OnceLock::new();
    static PROBED: OnceLock<Probe> = OnceLock::new();

    /// Loads the first usable runtime in cidx's order, or returns the result of the first call.
    /// A failure is remembered too, so a sustained command does not hash 200 MB for every model
    /// it loads; a runtime installed while a process runs takes effect when it restarts.
    pub(crate) fn resolve() -> Result<&'static Resolved, &'static Unavailable> {
        RESOLVED
            .get_or_init(|| {
                let (candidates, unlocated) = located()?;
                let found = search(&candidates, unlocated, |candidate| load(candidate, &PINNED));
                for note in &found.skipped {
                    eprintln!("cidx: {note}");
                }
                let (candidate, info) = found.found?;
                if !candidate.origin.pinned() {
                    eprintln!("cidx: warning: {}", unpinned_warning(&candidate.dir));
                }
                Ok(Resolved {
                    dir: info.dir.clone(),
                    origin: candidate.origin,
                    mlx_version: info.mlx_version.clone(),
                })
            })
            .as_ref()
    }

    /// What [`resolve`] would load, found by hashing instead of loading.
    pub(crate) struct Probe {
        found: Result<Candidate, Unavailable>,
        skipped: Vec<String>,
    }

    impl Probe {
        /// Whether no runtime would load for want of cidx's package: none matched and
        /// `CIDX_MLX_DIR` does not replace the search.
        pub(crate) fn wants_package(&self) -> bool {
            self.found.is_err() && std::env::var_os(DIR_ENV).is_none_or(|dir| dir.is_empty())
        }

        pub(crate) fn error(&self) -> Option<&Unavailable> {
            self.found.as_ref().err()
        }
    }

    pub(crate) fn probe() -> &'static Probe {
        PROBED.get_or_init(|| {
            let (candidates, unlocated) = match located() {
                Ok(located) => located,
                Err(error) => {
                    return Probe {
                        found: Err(error),
                        skipped: Vec::new(),
                    };
                }
            };
            let found = search(&candidates, unlocated, |candidate| {
                check(candidate, &PINNED)
            });
            Probe {
                found: found.found.map(|(candidate, ())| candidate),
                skipped: found.skipped,
            }
        })
    }

    fn unpinned_warning(dir: &Path) -> String {
        format!(
            "{DIR_ENV} names an unpinned MLX runtime in {}: cidx runs it without checking its digests and tries no other place",
            dir.display()
        )
    }

    pub(super) fn report(package: String) -> RuntimeReport {
        if let Some(Ok(resolved)) = RESOLVED.get() {
            let pinned = resolved.origin.pinned();
            return RuntimeReport {
                value: Some(resolved.dir.to_string_lossy().into_owned()),
                source: resolved.origin.name().to_owned(),
                verification: Some(if pinned { "sha256" } else { "unpinned" }),
                loaded: Some(true),
                mlx_version: Some(resolved.mlx_version.clone()),
                package,
                skipped: Vec::new(),
                warning: (!pinned).then(|| unpinned_warning(&resolved.dir)),
                error: None,
            };
        }
        let probe = probe();
        match &probe.found {
            Ok(candidate) => {
                let pinned = candidate.origin.pinned();
                let warning = (!pinned).then(|| unpinned_warning(&candidate.dir));
                if let Some(warning) = &warning {
                    eprintln!("cidx: warning: {warning}");
                }
                RuntimeReport {
                    value: Some(candidate.dir.to_string_lossy().into_owned()),
                    source: candidate.origin.name().to_owned(),
                    verification: Some(if pinned { "sha256" } else { "unpinned" }),
                    loaded: Some(false),
                    mlx_version: pinned.then(|| PINNED_RUNTIME.mlx_version.to_owned()),
                    package,
                    skipped: probe.skipped.clone(),
                    warning,
                    error: None,
                }
            }
            Err(error) => RuntimeReport {
                value: None,
                source: "none".to_owned(),
                verification: None,
                loaded: Some(false),
                mlx_version: None,
                package,
                skipped: probe.skipped.clone(),
                warning: None,
                error: Some(error.to_string()),
            },
        }
    }
}

#[cfg(all(test, feature = "mlx"))]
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

    /// Every runtime package version cidx has pinned, with its digests in gemlet's `FILES`
    /// order. A published version is immutable, so a row never changes: a different runtime
    /// adds a row under a new version. Two rows may hold the same digests, because a revision
    /// that changes only the notices keeps the runtime.
    const RELEASED_RUNTIMES: &[(&str, [&str; 3])] = &[(
        "mlx-c-0.8.0-1",
        [
            "3ec7fb674c999690b173fa8d31e4974414810fe018bf755d035c83c7582fbf4a",
            "ffa2fb098241fb229d1870b6c7bed2b88c15bb41e94cdb66b1548487cadd2d5e",
            "9a5196fef4f35497f0faceabfc47fe7188e78b0f2bb79fcd0349fdc640288977",
        ],
    )];

    #[test]
    fn a_refused_package_says_whether_it_was_installed() {
        let dir = tempfile::tempdir().unwrap();
        for file in gemlet::mlx_runtime::FILES {
            std::fs::write(dir.path().join(file), file).unwrap();
        }
        let refusal = |fetched| check_package(dir.path(), fetched).unwrap_err().to_string();
        let staged = refusal(models::Fetched::Staged);
        assert!(
            staged.contains("differs from the pinned runtime"),
            "{staged}"
        );
        assert!(
            staged.ends_with(
                "so it installed nothing; fetch mlx/mlx-c-0.8.0-1 from a host that serves that runtime"
            ),
            "{staged}"
        );
        let installed = refusal(models::Fetched::Installed);
        assert!(
            installed.contains(
                "so remove the installed mlx/mlx-c-0.8.0-1 with cidx runtime remove mlx-c-0.8.0-1 and fetch it again"
            ),
            "{installed}"
        );
    }

    #[test]
    fn the_pinned_digests_belong_to_the_pinned_version_alone() {
        let files = PINNED_RUNTIME.files.map(|(file, _)| file);
        assert_eq!(files, gemlet::mlx_runtime::FILES);
        let digests = PINNED_RUNTIME.files.map(|(_, sha256)| sha256);
        let Some((_, released)) = RELEASED_RUNTIMES
            .iter()
            .find(|(version, _)| *version == VERSION)
        else {
            panic!("add {VERSION} and its digests to RELEASED_RUNTIMES");
        };
        assert_eq!(
            *released, digests,
            "{VERSION} is published with other digests; pin a new runtime under a new version"
        );
        for (index, (version, _)) in RELEASED_RUNTIMES.iter().enumerate() {
            for (other, _) in &RELEASED_RUNTIMES[index + 1..] {
                assert_ne!(version, other, "{version} is listed twice");
            }
        }
        assert_eq!(
            PINNED.map(|pin| (pin.file, pin.sha256)),
            PINNED_RUNTIME.files
        );
    }

    /// gemlet fixes the Ollama directory it searches and the MLX minor release it accepts, so
    /// pinning a runtime outside them needs a gemlet change first.
    #[test]
    fn gemlet_searches_and_accepts_the_pinned_runtime() {
        let (major, minor) = gemlet::mlx_runtime::SUPPORTED_MLX;
        assert!(
            PINNED_RUNTIME
                .mlx_version
                .starts_with(&format!("{major}.{minor}.")),
            "gemlet accepts MLX {major}.{minor}.x only"
        );
        let resources = Path::new("Ollama.app/Contents/Resources").join(PINNED_RUNTIME.ollama_dir);
        for candidate in gemlet::mlx_runtime::default_candidates()
            .into_iter()
            .filter(|candidate| candidate.source == gemlet::mlx_runtime::RuntimeSource::Ollama)
        {
            assert!(
                candidate.dir.ends_with(&resources),
                "{}",
                candidate.dir.display()
            );
        }
    }

    #[test]
    fn the_notice_lists_every_license_and_the_pinned_build() {
        let pinned = &PINNED_RUNTIME;
        let notice = notice_text(Some(pinned.ollama_version));
        for license in &NOTICES {
            assert!(
                notice.contains(&format!("`{}`", license.packaged)),
                "{}",
                license.packaged
            );
        }
        for (file, sha256) in pinned.files {
            assert!(notice.contains(&format!("- `{file}`: `{sha256}`")));
        }
        for fact in [
            pinned.mlx_version,
            pinned.mlx_commit,
            pinned.mlx_c_commit,
            pinned.mlx_c_release,
        ] {
            assert!(notice.contains(fact), "{fact}");
        }
        assert!(notice.contains("Copyright (c) 2023 ml-explore"));
        assert!(notice.contains(&format!(
            "as Ollama {} pins them in `MLX_VERSION`",
            pinned.ollama_version
        )));
        assert!(notice.contains(&format!(
            "Ollama {} (`Ollama.app/Contents/Resources/{}`)",
            pinned.ollama_version, pinned.ollama_dir
        )));
        assert!(notice_text(None).contains("a local runtime directory"));
    }

    /// Every license file under `packaging/mlx-runtime` is one [`NOTICES`] requires, and a
    /// package built the way its README says lists each of them, and every other notice, in its
    /// manifest.
    #[test]
    fn every_packaging_notice_is_required_and_reaches_the_manifest() {
        let packaging = Path::new(env!("CARGO_MANIFEST_DIR")).join("packaging/mlx-runtime");
        let mut repository: Vec<String> = std::fs::read_dir(&packaging)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .filter(|name| name.starts_with("LICENSE-"))
            .collect();
        repository.sort();
        let mut unshipped: Vec<String> = NOTICES
            .iter()
            .filter(|notice| notice.ollama.is_none())
            .map(|notice| notice.packaged.to_owned())
            .collect();
        unshipped.sort();
        assert_eq!(repository, unshipped);

        let scratch = tempfile::tempdir().unwrap();
        let runtime = scratch.path().join("Resources/mlx_metal_v3");
        std::fs::create_dir_all(&runtime).unwrap();
        for file in gemlet::mlx_runtime::FILES {
            std::fs::write(runtime.join(file), file).unwrap();
        }
        for source in NOTICES.iter().filter_map(|notice| notice.ollama) {
            std::fs::write(scratch.path().join("Resources").join(source), source).unwrap();
        }
        let flags: Vec<models::PackageFile> = repository
            .iter()
            .map(|name| models::PackageFile::new(name, packaging.join(name)))
            .collect();
        let notice = scratch.path().join(NOTICE);
        std::fs::write(&notice, notice_text(None)).unwrap();
        let files = package_files(&runtime, &flags, &notice).unwrap();
        let out = scratch.path().join("out");
        models::package(
            None,
            &files,
            &out,
            NAME,
            VERSION,
            models::ModelMetadata::default(),
        )
        .unwrap();
        let manifest: serde_json::Value = serde_json::from_slice(
            &std::fs::read(out.join(NAME).join(VERSION).join("manifest.json")).unwrap(),
        )
        .unwrap();
        let listed: Vec<&str> = manifest["files"]
            .as_array()
            .unwrap()
            .iter()
            .map(|file| file["path"].as_str().unwrap())
            .collect();
        let mut expected = package_contents();
        expected.sort_unstable();
        let mut listed = listed;
        listed.sort_unstable();
        assert_eq!(listed, expected);
    }

    /// The search runs in a child process, because a process loads one runtime for life and
    /// another test may already have loaded the real one.
    mod search {
        use std::{
            fs,
            path::{Path, PathBuf},
            process::Command,
        };

        use gemlet::mlx_runtime::{self, PinnedFile, RuntimeError};

        use super::super::RuntimeOrigin;
        use super::super::resolution::{Candidate, check, load, search};

        const ROOT_ENV: &str = "CIDX_TEST_RUNTIME_SEARCH_ROOT";
        const CHILD: &str = "runtime::tests::search::child_searches_stub_runtimes";
        const LOAD_CHILD: &str =
            "runtime::tests::search::child_loads_the_pinned_runtime_from_a_data_dir";
        const UNPINNED_CHILD: &str =
            "runtime::tests::search::child_resolves_a_complete_stub_from_cidx_mlx_dir";

        /// Runs the ignored test `test` alone in a fresh test process, with `root` for its files.
        fn run_child(test: &str, root: &Path) {
            run_child_with(test, root, &[]);
        }

        fn run_child_with(test: &str, root: &Path, envs: &[(&str, &Path)]) {
            let child = Command::new(std::env::current_exe().unwrap())
                .args([
                    test,
                    "--exact",
                    "--ignored",
                    "--nocapture",
                    "--test-threads=1",
                ])
                .env(ROOT_ENV, root)
                .envs(envs.iter().copied())
                .output()
                .unwrap();
            assert!(
                child.status.success()
                    && String::from_utf8_lossy(&child.stdout).contains("1 passed"),
                "{}{}",
                String::from_utf8_lossy(&child.stdout),
                String::from_utf8_lossy(&child.stderr)
            );
        }

        /// A runtime directory whose `libmlxc` exports one mlx-c symbol, so gemlet refuses it
        /// once open, and whose constructor writes `opened` beside it, so a test sees whether it
        /// was opened at all.
        fn stub_runtime(dir: &Path, tag: &str) {
            fs::create_dir_all(dir).unwrap();
            let marker = dir.join("opened");
            let source = dir.join("stub.c");
            fs::write(
                &source,
                format!(
                    "#include <stdio.h>\n\
                     const char *stub_tag = \"{tag}\";\n\
                     __attribute__((constructor)) static void opened(void) {{\n\
                       FILE *f = fopen({marker:?}, \"w\"); if (f) fclose(f);\n\
                     }}\n\
                     int mlx_version(void *s) {{ (void)s; return 0; }}\n",
                    marker = marker.to_str().unwrap()
                ),
            )
            .unwrap();
            let status = Command::new("cc")
                .args(["-dynamiclib", "-o"])
                .arg(dir.join(mlx_runtime::LIBRARY))
                .arg(&source)
                .status()
                .expect("cc builds the stub runtime");
            assert!(status.success());
            fs::write(dir.join("libmlx.dylib"), format!("libmlx {tag}")).unwrap();
            fs::write(dir.join("mlx.metallib"), format!("metallib {tag}")).unwrap();
        }

        fn pins_of(dir: &Path) -> Vec<(&'static str, String)> {
            mlx_runtime::FILES
                .into_iter()
                .map(|file| (file, mlx_runtime::digest(&dir.join(file)).unwrap()))
                .collect()
        }

        fn as_pins<'a>(pins: &'a [(&'static str, String)]) -> Vec<PinnedFile<'a>> {
            pins.iter()
                .map(|(file, sha256)| PinnedFile { file, sha256 })
                .collect()
        }

        struct Dirs {
            tampered: PathBuf,
            differing: PathBuf,
            good: PathBuf,
        }

        fn dirs(root: &Path) -> Dirs {
            Dirs {
                tampered: root.join("tampered/runtimes/mlx/mlx-c-0.8.0-1"),
                differing: root.join("ollama"),
                good: root.join("data/runtimes/mlx/mlx-c-0.8.0-1"),
            }
        }

        #[test]
        fn refused_runtimes_are_never_opened_and_the_next_verified_one_is() {
            let root = tempfile::tempdir().unwrap();
            let dirs = dirs(root.path());
            stub_runtime(&dirs.tampered, "tampered");
            stub_runtime(&dirs.differing, "differing");
            stub_runtime(&dirs.good, "good");
            run_child(CHILD, root.path());
            assert!(
                !dirs.tampered.join("opened").exists(),
                "the tampered package was opened"
            );
            assert!(
                !dirs.differing.join("opened").exists(),
                "the differing runtime was opened"
            );
            assert!(
                dirs.good.join("opened").exists(),
                "the verified runtime was not opened"
            );
        }

        #[test]
        #[ignore = "refused_runtimes_are_never_opened_and_the_next_verified_one_is runs it in its own process"]
        fn child_searches_stub_runtimes() {
            let Some(root) = std::env::var_os(ROOT_ENV) else {
                return;
            };
            let dirs = dirs(Path::new(&root));

            let tampered_pins = pins_of(&dirs.tampered);
            let metallib = dirs.tampered.join("mlx.metallib");
            let modified = fs::metadata(&metallib).unwrap().modified().unwrap();
            let mut bytes = fs::read(&metallib).unwrap();
            bytes[0] ^= 1;
            fs::write(&metallib, &bytes).unwrap();
            fs::File::options()
                .write(true)
                .open(&metallib)
                .unwrap()
                .set_modified(modified)
                .unwrap();
            assert_eq!(
                fs::metadata(&metallib).unwrap().modified().unwrap(),
                modified
            );
            let package = Candidate {
                origin: RuntimeOrigin::DataDir,
                dir: dirs.tampered.clone(),
            };
            let refused = search(&[package], Vec::new(), |candidate| {
                load(candidate, &as_pins(&tampered_pins))
            });
            let Err(error) = refused.found else {
                panic!("a tampered package must be refused");
            };
            let error = error.to_string();
            assert!(
                error.contains("cidx's MLX runtime package differs from the tested one"),
                "{error}"
            );
            assert!(error.contains("mlx.metallib has SHA-256"), "{error}");
            assert!(
                error.contains("cidx runtime remove mlx-c-0.8.0-1"),
                "{error}"
            );

            let good_pins = pins_of(&dirs.good);
            let candidates = [
                Candidate {
                    origin: RuntimeOrigin::Ollama,
                    dir: dirs.differing.clone(),
                },
                Candidate {
                    origin: RuntimeOrigin::DataDir,
                    dir: dirs.good.clone(),
                },
            ];
            let found = search(&candidates, Vec::new(), |candidate| {
                load(candidate, &as_pins(&good_pins))
            });
            assert_eq!(found.skipped.len(), 1);
            assert!(
                found.skipped[0].starts_with(
                    "Ollama's MLX runtime differs from the tested one, so cidx skipped it without loading it"
                ),
                "{}",
                found.skipped[0]
            );
            let Err(error) = found.found else {
                panic!("a stub runtime cannot load");
            };
            let incompatible = RuntimeError::MissingSymbols {
                dir: dirs.good.clone(),
                symbols: Vec::new(),
            }
            .to_string();
            let prefix = &incompatible[..incompatible.find("it lacks").unwrap()];
            assert!(error.to_string().contains(prefix), "{error}");
            assert!(mlx_runtime::loaded().is_none());
        }

        /// A runtime directory whose `libmlxc` exports every symbol in `symbols` and reports MLX
        /// 0.32, so gemlet accepts it without anything ever calling into it, and whose
        /// constructor writes `opened` beside it.
        fn complete_stub_runtime(dir: &Path, symbols: &[&str]) {
            fs::create_dir_all(dir).unwrap();
            let marker = dir.join("opened");
            let reported = [
                "mlx_version",
                "mlx_string_new",
                "mlx_string_data",
                "mlx_string_free",
            ];
            let others: String = symbols
                .iter()
                .filter(|symbol| !reported.contains(symbol))
                .map(|symbol| format!("int {symbol}(void) {{ return 0; }}\n"))
                .collect();
            let source = dir.join("stub.c");
            fs::write(
                &source,
                format!(
                    "#include <stdio.h>\n\
                     typedef struct {{ const void *ctx; }} handle;\n\
                     __attribute__((constructor)) static void opened(void) {{\n\
                       FILE *f = fopen({marker:?}, \"w\"); if (f) fclose(f);\n\
                     }}\n\
                     handle mlx_string_new(void) {{ handle h = {{0}}; return h; }}\n\
                     int mlx_version(handle *s) {{ s->ctx = \"0.32.0-stub\"; return 0; }}\n\
                     const char *mlx_string_data(handle s) {{ return s.ctx; }}\n\
                     int mlx_string_free(handle s) {{ (void)s; return 0; }}\n\
                     {others}",
                    marker = marker.to_str().unwrap()
                ),
            )
            .unwrap();
            let status = Command::new("cc")
                .args(["-dynamiclib", "-o"])
                .arg(dir.join(mlx_runtime::LIBRARY))
                .arg(&source)
                .status()
                .expect("cc builds the stub runtime");
            assert!(status.success());
            fs::write(dir.join("libmlx.dylib"), "libmlx unpinned").unwrap();
            fs::write(dir.join("mlx.metallib"), "metallib unpinned").unwrap();
        }

        /// `CIDX_MLX_DIR` loads a runtime whose digests match nothing, and reports it as an
        /// unpinned runtime this process loaded.
        #[test]
        fn cidx_mlx_dir_loads_without_digests_and_reports_unpinned() {
            let root = tempfile::tempdir().unwrap();
            let probe = root.path().join("probe");
            stub_runtime(&probe, "probe");
            let unpinned = root.path().join("unpinned");
            run_child_with(UNPINNED_CHILD, root.path(), &[("CIDX_MLX_DIR", &unpinned)]);
            assert!(probe.join("opened").exists());
            assert!(unpinned.join("opened").exists());
            let digest = mlx_runtime::digest(&unpinned.join(mlx_runtime::LIBRARY)).unwrap();
            assert_ne!(digest, super::super::PINNED[0].sha256);
        }

        #[test]
        #[ignore = "cidx_mlx_dir_loads_without_digests_and_reports_unpinned runs it in its own process"]
        fn child_resolves_a_complete_stub_from_cidx_mlx_dir() {
            let Some(root) = std::env::var_os(ROOT_ENV) else {
                return;
            };
            let root = Path::new(&root);
            let probe = Candidate {
                origin: RuntimeOrigin::CidxDir,
                dir: root.join("probe"),
            };
            let Err(RuntimeError::MissingSymbols { symbols, .. }) = load(&probe, &[]) else {
                panic!("a one-symbol stub opens and lacks the rest of gemlet's table");
            };
            let unpinned = root.join("unpinned");
            complete_stub_runtime(&unpinned, &[&["mlx_version"][..], &symbols].concat());

            let resolved = super::super::resolve().expect("CIDX_MLX_DIR loads without digests");
            assert_eq!(resolved.origin, RuntimeOrigin::CidxDir);
            assert_eq!(resolved.dir, unpinned);
            assert_eq!(resolved.mlx_version, "0.32.0-stub");
            let report = super::super::RuntimeReport::current();
            assert_eq!(report.source, "CIDX_MLX_DIR");
            assert_eq!(report.verification, Some("unpinned"));
            assert_eq!(report.loaded, Some(true));
            assert!(
                report
                    .warning
                    .as_deref()
                    .is_some_and(|warning| warning.contains("names an unpinned MLX runtime")),
                "{report:?}"
            );
        }

        #[test]
        fn a_pinned_runtime_with_a_linked_file_is_skipped() {
            let root = tempfile::tempdir().unwrap();
            let real = root.path().join("real");
            let linked = root.path().join("linked");
            for dir in [&real, &linked] {
                fs::create_dir_all(dir).unwrap();
                for file in mlx_runtime::FILES {
                    fs::write(dir.join(file), file).unwrap();
                }
            }
            fs::remove_file(linked.join(mlx_runtime::LIBRARY)).unwrap();
            std::os::unix::fs::symlink(
                real.join(mlx_runtime::LIBRARY),
                linked.join(mlx_runtime::LIBRARY),
            )
            .unwrap();
            let pins = pins_of(&real);
            assert_eq!(pins_of(&linked), pins, "the link reads as the same bytes");
            let candidate = |dir: &Path, origin| Candidate {
                origin,
                dir: dir.to_path_buf(),
            };
            check(&candidate(&real, RuntimeOrigin::DataDir), &as_pins(&pins)).unwrap();
            let refused = search(
                &[candidate(&linked, RuntimeOrigin::DataDir)],
                Vec::new(),
                |candidate| check(candidate, &as_pins(&pins)),
            );
            assert!(refused.found.is_err());
            assert!(
                refused.skipped[0].starts_with(&format!(
                    "cannot read libmlxc.dylib in the MLX runtime in {}: it is a symbolic link",
                    linked.display()
                )),
                "{:?}",
                refused.skipped
            );
            assert!(
                !refused.skipped[0].contains("differs"),
                "{:?}",
                refused.skipped
            );
            check(&candidate(&linked, RuntimeOrigin::CidxDir), &[]).unwrap();
        }

        #[test]
        #[ignore = "needs Ollama 0.40.19's MLX runtime in /Applications or ~/Applications; run with --ignored"]
        fn a_verified_data_dir_package_loads() {
            let root = tempfile::tempdir().unwrap();
            run_child(LOAD_CHILD, root.path());
        }

        #[test]
        #[ignore = "a_verified_data_dir_package_loads runs it in its own process"]
        fn child_loads_the_pinned_runtime_from_a_data_dir() {
            let Some(root) = std::env::var_os(ROOT_ENV) else {
                return;
            };
            let home = std::env::var_os("HOME").map(PathBuf::from);
            let source = std::iter::once(PathBuf::from("/Applications"))
                .chain(home.map(|home| home.join("Applications")))
                .map(|apps| apps.join("Ollama.app/Contents/Resources/mlx_metal_v3"))
                .find(|dir| {
                    mlx_runtime::digest(&dir.join(mlx_runtime::LIBRARY))
                        .is_ok_and(|digest| digest == super::super::PINNED[0].sha256)
                });
            let source = source.expect("Ollama's pinned MLX runtime, which this test copies");
            let package = Path::new(&root).join("data/runtimes/mlx/mlx-c-0.8.0-1");
            fs::create_dir_all(&package).unwrap();
            for file in mlx_runtime::FILES {
                fs::copy(source.join(file), package.join(file)).unwrap();
            }
            let candidate = Candidate {
                origin: RuntimeOrigin::DataDir,
                dir: package.clone(),
            };
            let found = search(&[candidate], Vec::new(), |candidate| {
                load(candidate, &super::super::PINNED)
            });
            let (_, info) = found
                .found
                .expect("the pinned runtime loads from a data dir");
            assert_eq!(info.dir, package);
            assert_eq!(info.mlx_version, super::super::PINNED_RUNTIME.mlx_version);
            assert_eq!(mlx_runtime::loaded(), Some(info));
        }
    }
}
