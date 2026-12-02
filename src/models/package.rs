use std::{
    collections::BTreeMap,
    env, fs,
    io::{self, Read, Write},
    path::{Path, PathBuf},
    str::FromStr,
};

use cap_fs_ext::DirExt;
use cap_std::{ambient_authority, fs::Dir};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tempfile::Builder;

use super::{
    Check, DEFAULT_MAX_MODEL_BYTES, MANIFEST_FILE, MAX_MANIFEST_BYTES, Manifest, ModelBackend,
    ModelFile, ModelMetadata, check_paths, invalid, open_optional_dir, open_regular, sync_dir,
    sync_dir_handle, valid_id, valid_path_component, verify_entries,
};

const STAGING_PREFIX: &str = ".package-";
const OLLAMA_PREFIX: &str = "ollama:";
const OLLAMA_REGISTRY: [&str; 3] = ["manifests", "registry.ollama.ai", "library"];
const OLLAMA_LICENSE_MEDIA_TYPE: &str = "application/vnd.ollama.image.license";
const COPY_BUFFER_BYTES: usize = 1024 * 1024;
const NOTICE_STEMS: [&str; 4] = ["licence", "license", "notice", "copying"];
const NOTICE_VARIANT_PREFIXES: [&str; 2] = ["licence-", "license-"];
/// The files gemlet's `Qqi::load` reads from a package directory.
const QQI_LAYOUT: [&str; 2] = ["models/v64k-e8-l6.cemb", "vocab-65536/tokenizer.bin"];

/// Where `cidx model package` reads the model it publishes.
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum PackageSource {
    /// A library model in the Ollama store, packaged in the store's own layout.
    Ollama { model: String, tag: String },
    /// A directory packaged file for file, such as a Hugging Face snapshot.
    Directory(PathBuf),
}

impl FromStr for PackageSource {
    type Err = String;

    fn from_str(source: &str) -> Result<Self, Self::Err> {
        let Some(reference) = source.strip_prefix(OLLAMA_PREFIX) else {
            return Ok(Self::Directory(PathBuf::from(source)));
        };
        reference
            .split_once(':')
            .filter(|(model, tag)| valid_path_component(model) && valid_path_component(tag))
            .map(|(model, tag)| Self::Ollama {
                model: model.to_owned(),
                tag: tag.to_owned(),
            })
            .ok_or_else(|| {
                format!(
                    "expected {OLLAMA_PREFIX}NAME:TAG for an Ollama library model, got {source:?}"
                )
            })
    }
}

/// One file added at an explicit package path, such as a license the source lacks.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct PackageFile {
    path: String,
    source: PathBuf,
}

#[cfg(feature = "mlx")]
impl PackageFile {
    pub(crate) fn new(path: &str, source: PathBuf) -> Self {
        Self {
            path: path.to_owned(),
            source,
        }
    }

    pub(crate) fn path(&self) -> &str {
        &self.path
    }
}

impl FromStr for PackageFile {
    type Err = String;

    fn from_str(spec: &str) -> Result<Self, Self::Err> {
        spec.split_once('=')
            .filter(|(path, source)| !path.is_empty() && !source.is_empty())
            .map(|(path, source)| Self {
                path: path.to_owned(),
                source: PathBuf::from(source),
            })
            .ok_or_else(|| format!("expected PATH=FILE, got {spec:?}"))
    }
}

#[derive(Debug, Serialize)]
pub(crate) struct PackageReport {
    name: String,
    version: String,
    path: PathBuf,
    files: usize,
    bytes: u64,
    /// Packaged files that carry license or notice text. Never empty.
    notices: Vec<String>,
    /// Source entries left out: hidden names and an output tree inside the source.
    skipped: Vec<String>,
}

#[derive(Default)]
struct Plan {
    root: Option<Dir>,
    files: Vec<PlannedFile>,
    /// Content digests the source already records, checked while copying.
    expected: BTreeMap<String, Expected>,
    /// Files the source marks as license text even though their names do not say so.
    notices: Vec<String>,
    skipped: Vec<String>,
    /// The optional manifest fields the package declares.
    metadata: ModelMetadata,
}

struct PlannedFile {
    path: String,
    origin: Origin,
}

enum Origin {
    /// The same relative path below the plan's root.
    Root,
    File(PathBuf),
}

impl Plan {
    fn with_files(mut self, files: &[PackageFile]) -> Self {
        self.files.extend(files.iter().map(|file| PlannedFile {
            path: file.path.clone(),
            origin: Origin::File(file.source.clone()),
        }));
        self
    }

    fn notices(&self) -> Vec<String> {
        let mut notices: Vec<_> = self
            .files
            .iter()
            .map(|file| &file.path)
            .filter(|path| is_notice(path))
            .chain(&self.notices)
            .cloned()
            .collect();
        notices.sort_unstable();
        notices.dedup();
        notices
    }
}

fn root_files(paths: impl IntoIterator<Item = String>) -> Vec<PlannedFile> {
    paths
        .into_iter()
        .map(|path| PlannedFile {
            path,
            origin: Origin::Root,
        })
        .collect()
}

#[derive(Debug, PartialEq)]
struct Expected {
    size: u64,
    sha256: String,
}

#[derive(Deserialize)]
struct OllamaManifest {
    config: OllamaBlob,
    layers: Vec<OllamaBlob>,
}

#[derive(Deserialize)]
struct OllamaBlob {
    #[serde(rename = "mediaType")]
    media_type: String,
    digest: String,
    size: u64,
}

pub(crate) fn package(
    source: Option<&PackageSource>,
    files: &[PackageFile],
    out: &Path,
    name: &str,
    version: &str,
    metadata: ModelMetadata,
) -> io::Result<PackageReport> {
    if !valid_id(name) || !valid_id(version) {
        return Err(invalid("invalid model name or version"));
    }
    metadata.check()?;
    let plan = match source {
        Some(PackageSource::Ollama { model, tag }) => plan_ollama(&ollama_store()?, model, tag)?,
        Some(PackageSource::Directory(path)) => plan_directory(path, out)?,
        None => Plan::default(),
    };
    let plan = Plan {
        metadata,
        ..plan.with_files(files)
    };
    if plan.metadata.backend == Some(ModelBackend::Qqi)
        && let Some(missing) = QQI_LAYOUT
            .into_iter()
            .find(|path| !plan.files.iter().any(|file| file.path == *path))
    {
        return Err(invalid(format!(
            "a qqi package needs {missing}, which the QQI runtime loads; add it with --file {missing}=<path>"
        )));
    }
    write_package(&plan, out, name, version)
}

/// Mirrors gemlet's discovery so the packaged store is the one gemlet loads.
fn ollama_store() -> io::Result<PathBuf> {
    match env::var_os("OLLAMA_MODELS") {
        Some(path) => Ok(PathBuf::from(path)),
        None => env::home_dir()
            .map(|home| home.join(".ollama/models"))
            .ok_or_else(|| invalid("home directory is unavailable; set OLLAMA_MODELS")),
    }
}

fn plan_ollama(store: &Path, model: &str, tag: &str) -> io::Result<Plan> {
    let root = open_source_dir(store, "Ollama store (set OLLAMA_MODELS to choose another)")?;
    let not_found = |err: io::Error| {
        io::Error::new(
            err.kind(),
            format!(
                "Ollama model {model}:{tag} not found in {}: {err}",
                store.display()
            ),
        )
    };
    let manifest_dir = OLLAMA_REGISTRY
        .iter()
        .copied()
        .chain([model])
        .try_fold(root.try_clone()?, |dir, name| dir.open_dir_nofollow(name))
        .map_err(not_found)?;
    let mut bytes = Vec::new();
    open_regular(&manifest_dir, Path::new(tag))
        .map_err(not_found)?
        .take(MAX_MANIFEST_BYTES + 1)
        .read_to_end(&mut bytes)?;
    if bytes.len() as u64 > MAX_MANIFEST_BYTES {
        return Err(invalid(format!(
            "Ollama manifest exceeds {MAX_MANIFEST_BYTES} bytes"
        )));
    }
    let manifest: OllamaManifest = serde_json::from_slice(&bytes)?;
    let mut expected = BTreeMap::new();
    let mut notices = Vec::new();
    for blob in std::iter::once(&manifest.config).chain(&manifest.layers) {
        let (path, digest) = ollama_blob(blob)?;
        if blob.media_type == OLLAMA_LICENSE_MEDIA_TYPE {
            notices.push(path.clone());
        }
        if let Some(previous) = expected.insert(path.clone(), digest)
            && expected[&path] != previous
        {
            return Err(invalid(format!(
                "Ollama manifest lists {path} with different sizes"
            )));
        }
    }
    let manifest_path = OLLAMA_REGISTRY
        .iter()
        .copied()
        .chain([model, tag])
        .collect::<Vec<_>>()
        .join("/");
    let files = root_files(std::iter::once(manifest_path).chain(expected.keys().cloned()));
    Ok(Plan {
        root: Some(root),
        files,
        expected,
        notices,
        ..Plan::default()
    })
}

fn ollama_blob(blob: &OllamaBlob) -> io::Result<(String, Expected)> {
    let sha256 = blob
        .digest
        .strip_prefix("sha256:")
        .filter(|hex| hex.len() == 64 && hex.bytes().all(|b| b.is_ascii_hexdigit()))
        .ok_or_else(|| invalid(format!("invalid Ollama blob digest {:?}", blob.digest)))?
        .to_ascii_lowercase();
    Ok((
        format!("blobs/sha256-{sha256}"),
        Expected {
            size: blob.size,
            sha256,
        },
    ))
}

/// Lists every regular file below `path` and refuses symlinks and special files. Hidden
/// entries, such as `.git` or an interrupted run's `.package-*`, are skipped at any depth, and
/// so is `out` when it already exists inside the source.
fn plan_directory(path: &Path, out: &Path) -> io::Result<Plan> {
    let root = open_source_dir(path, "model source")?;
    let nested_out = nested_out(path, out)?;
    let mut files = Vec::new();
    let mut skipped = Vec::new();
    let mut pending = vec![(String::new(), root.try_clone()?)];
    while let Some((prefix, dir)) = pending.pop() {
        for entry in dir.entries()? {
            let entry = entry?;
            let name = entry
                .file_name()
                .into_string()
                .map_err(|name| invalid(format!("source path {prefix}{name:?} is not UTF-8")))?;
            let relative = format!("{prefix}{name}");
            let kind = entry.file_type()?;
            if name.starts_with('.') || nested_out.as_deref() == Some(relative.as_str()) {
                skipped.push(if kind.is_dir() {
                    format!("{relative}/")
                } else {
                    relative
                });
            } else if kind.is_dir() {
                pending.push((format!("{relative}/"), dir.open_dir_nofollow(&name)?));
            } else if kind.is_file() {
                files.push(relative);
            } else {
                return Err(invalid(format!(
                    "refusing to package {relative}: not a regular file or directory"
                )));
            }
        }
    }
    files.sort_unstable();
    skipped.sort_unstable();
    Ok(Plan {
        root: Some(root),
        files: root_files(files),
        skipped,
        ..Plan::default()
    })
}

fn open_source_dir(path: &Path, what: &str) -> io::Result<Dir> {
    Dir::open_ambient_dir(path, ambient_authority()).map_err(|err| {
        io::Error::new(
            err.kind(),
            format!("could not open {what} {}: {err}", path.display()),
        )
    })
}

/// The path of an existing `out` below `source`, joined with `/`.
fn nested_out(source: &Path, out: &Path) -> io::Result<Option<String>> {
    let Ok(out) = out.canonicalize() else {
        return Ok(None);
    };
    let Ok(relative) = out.strip_prefix(source.canonicalize()?) else {
        return Ok(None);
    };
    if relative.as_os_str().is_empty() {
        return Err(invalid(
            "--out is the --from directory; write the package outside the source",
        ));
    }
    Ok(relative
        .components()
        .map(|component| component.as_os_str().to_str())
        .collect::<Option<Vec<_>>>()
        .map(|components| components.join("/")))
}

/// `LICENSE`, `LICENCE`, `NOTICE` or `COPYING` in any letter case with an optional
/// extension, or a `LICENSE-*` or `LICENCE-*` variant.
fn is_notice(path: &str) -> bool {
    let name = path.rsplit('/').next().unwrap_or(path).to_ascii_lowercase();
    let stem = name.split_once('.').map_or(name.as_str(), |(stem, _)| stem);
    NOTICE_STEMS.contains(&stem)
        || NOTICE_VARIANT_PREFIXES
            .iter()
            .any(|prefix| stem.len() > prefix.len() && stem.starts_with(prefix))
}

/// Checks the plan and publishes it as `<out>/<name>/<version>`.
fn write_package(plan: &Plan, out: &Path, name: &str, version: &str) -> io::Result<PackageReport> {
    if plan.files.is_empty() {
        return Err(invalid("model source has no files"));
    }
    check_paths(plan.files.iter().map(|file| file.path.as_str()))?;
    let notices = plan.notices();
    if notices.is_empty() {
        return Err(invalid(
            "the package has no license or notice file; add one with --file LICENSE=<path>",
        ));
    }
    fetchable(&planned_manifest(plan)?)?;
    fs::create_dir_all(out)?;
    let out = std::path::absolute(out)?;
    let out_dir = Dir::open_ambient_dir(&out, ambient_authority())?;
    let created = match out_dir.create_dir(name) {
        Ok(()) => {
            sync_dir_handle(&out_dir)?;
            true
        }
        Err(err) if err.kind() == io::ErrorKind::AlreadyExists => false,
        Err(err) => return Err(err),
    };
    let model_path = out.join(name);
    let path = model_path.join(version);
    let published = out_dir
        .open_dir_nofollow(name)
        .and_then(|model| publish(plan, &model, &model_path, version, &path));
    if published.is_err() && created {
        // remove_dir leaves a directory that a concurrent run has started to fill.
        let _ = out_dir.remove_dir(name);
    }
    let (manifest, total) = published?;
    Ok(PackageReport {
        name: name.to_owned(),
        version: version.to_owned(),
        path,
        files: manifest.files.len(),
        bytes: total,
        notices,
        skipped: plan.skipped.clone(),
    })
}

/// Copies the plan into a staging directory and renames it to `version` below `model`.
fn publish(
    plan: &Plan,
    model: &Dir,
    model_path: &Path,
    version: &str,
    path: &Path,
) -> io::Result<(Manifest, u64)> {
    refuse_nonempty(model, version, path)?;
    let stage = Builder::new()
        .prefix(STAGING_PREFIX)
        .tempdir_in(model_path)?;
    let files = plan
        .files
        .iter()
        .map(|file| copy_file(plan, file, stage.path()))
        .collect::<io::Result<Vec<_>>>()?;
    let (bytes, total) = fetchable(&Manifest {
        metadata: plan.metadata.clone(),
        files,
    })?;
    let manifest = Manifest::parse(&bytes, MAX_MANIFEST_BYTES)?;
    let stage_name = stage
        .path()
        .file_name()
        .expect("staging directory has a name");
    // Fetch writes only the listed files, so the tree is checked before the manifest joins it.
    verify_entries(
        &model.open_dir_nofollow(stage_name)?,
        &manifest,
        Check::Full,
    )
    .map_err(|err| {
        invalid(format!(
            "the staged package fails fetch verification: {err}"
        ))
    })?;
    let mut manifest_file = fs::File::create_new(stage.path().join(MANIFEST_FILE))?;
    manifest_file.write_all(&bytes)?;
    manifest_file.sync_all()?;
    for directory in manifest.directories() {
        sync_dir(&stage.path().join(directory))?;
    }
    sync_dir(stage.path())?;

    // rename(2) replaces only an empty directory, so a concurrent package cannot be overwritten.
    model.rename(stage_name, model, version)?;
    sync_dir_handle(model)?;
    Ok((manifest, total))
}

/// The manifest the plan would produce, from each source's current size and a placeholder
/// digest of the same length.
fn planned_manifest(plan: &Plan) -> io::Result<Manifest> {
    let files = plan
        .files
        .iter()
        .map(|file| {
            Ok(ModelFile {
                path: file.path.clone(),
                size: open_source(plan, file)?.metadata()?.len(),
                sha256: "0".repeat(64),
                modified_ns: None,
            })
        })
        .collect::<io::Result<_>>()?;
    Ok(Manifest {
        metadata: plan.metadata.clone(),
        files,
    })
}

/// Serializes the manifest and returns it with its total size when fetch would accept both
/// under its default limits.
fn fetchable(manifest: &Manifest) -> io::Result<(Vec<u8>, u64)> {
    let bytes = serde_json::to_vec_pretty(manifest)?;
    if bytes.len() as u64 > MAX_MANIFEST_BYTES {
        return Err(invalid(format!(
            "the package manifest would be {} bytes, over the {MAX_MANIFEST_BYTES} bytes fetch accepts",
            bytes.len()
        )));
    }
    let total = manifest
        .total_bytes()
        .filter(|total| *total <= DEFAULT_MAX_MODEL_BYTES)
        .ok_or_else(|| {
            invalid(format!(
                "the package files exceed {DEFAULT_MAX_MODEL_BYTES} bytes, the most fetch accepts by default"
            ))
        })?;
    Ok((bytes, total))
}

fn refuse_nonempty(model: &Dir, version: &str, path: &Path) -> io::Result<()> {
    match open_optional_dir(model, version)? {
        Some(existing) if existing.entries()?.next().is_some() => Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            format!(
                "{} already exists and is not empty; choose another --version or --out",
                path.display()
            ),
        )),
        _ => Ok(()),
    }
}

fn open_source(plan: &Plan, file: &PlannedFile) -> io::Result<cap_std::fs::File> {
    let path = file.path.as_str();
    match &file.origin {
        Origin::Root => open_regular(
            plan.root.as_ref().expect("root files come with a root"),
            Path::new(path),
        )
        .map_err(|err| io::Error::new(err.kind(), format!("could not open {path}: {err}"))),
        Origin::File(source) => open_added(source).map_err(|err| {
            io::Error::new(
                err.kind(),
                format!("could not add --file {path}={}: {err}", source.display()),
            )
        }),
    }
}

fn open_added(source: &Path) -> io::Result<cap_std::fs::File> {
    let kind = fs::symlink_metadata(source)?.file_type();
    if kind.is_symlink() {
        return Err(invalid(
            "the source is a symlink; pass the file it points to",
        ));
    }
    if kind.is_dir() {
        return Err(invalid("the source is a directory; pass a single file"));
    }
    if !kind.is_file() {
        return Err(invalid("the source is not a regular file"));
    }
    let name = source
        .file_name()
        .ok_or_else(|| invalid("the source names no file"))?;
    let parent = source
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    open_regular(
        &Dir::open_ambient_dir(parent, ambient_authority())?,
        Path::new(name),
    )
}

fn copy_file(plan: &Plan, file: &PlannedFile, stage: &Path) -> io::Result<ModelFile> {
    let path = file.path.as_str();
    let source = open_source(plan, file)?;
    let destination = stage.join(path);
    fs::create_dir_all(destination.parent().expect("file path has a parent"))?;
    let mut output = HashingWriter {
        inner: fs::File::create_new(&destination)?,
        digest: Sha256::new(),
        size: 0,
    };
    io::copy(
        &mut io::BufReader::with_capacity(COPY_BUFFER_BYTES, source),
        &mut output,
    )?;
    output.inner.sync_all()?;
    let copied = Expected {
        size: output.size,
        sha256: format!("{:x}", output.digest.finalize()),
    };
    if let Some(expected) = plan.expected.get(path)
        && *expected != copied
    {
        return Err(invalid(format!(
            "{path} does not match its Ollama digest and size"
        )));
    }
    Ok(ModelFile {
        path: path.to_owned(),
        size: copied.size,
        sha256: copied.sha256,
        modified_ns: None,
    })
}

struct HashingWriter<W> {
    inner: W,
    digest: Sha256,
    size: u64,
}

impl<W: Write> Write for HashingWriter<W> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let count = self.inner.write(buf)?;
        self.digest.update(&buf[..count]);
        self.size += count as u64;
        Ok(count)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    const TOKENIZER: &[u8] = b"{\"synthetic\": \"tokenizer\"}";
    const WEIGHTS: &[u8] = b"synthetic weights";
    const LICENSE: &[u8] = b"Synthetic license text.";

    fn sha256(bytes: &[u8]) -> String {
        format!("{:x}", Sha256::digest(bytes))
    }

    fn write(root: &Path, path: &str, bytes: &[u8]) {
        let path = root.join(path);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, bytes).unwrap();
    }

    fn blob(media_type: &str, bytes: &[u8]) -> serde_json::Value {
        json!({"mediaType": media_type, "digest": format!("sha256:{}", sha256(bytes)), "size": bytes.len()})
    }

    /// A store laid out like Ollama's: one manifest and content-addressed blobs.
    fn ollama_store(root: &Path, blobs: &[(&str, &[u8])]) {
        let layers: Vec<_> = blobs
            .iter()
            .map(|(kind, bytes)| blob(kind, bytes))
            .collect();
        let manifest = json!({
            "schemaVersion": 2,
            "config": blob("application/vnd.docker.container.image.v1+json", b"{}"),
            "layers": layers,
        });
        write(
            root,
            "manifests/registry.ollama.ai/library/fixture/tag",
            &serde_json::to_vec(&manifest).unwrap(),
        );
        for (_, bytes) in blobs.iter().chain([&("", &b"{}"[..])]) {
            write(root, &format!("blobs/sha256-{}", sha256(bytes)), bytes);
        }
    }

    fn read_manifest(version: &Path) -> Manifest {
        Manifest::parse(
            &fs::read(version.join(MANIFEST_FILE)).unwrap(),
            MAX_MANIFEST_BYTES,
        )
        .unwrap()
    }

    fn entries(path: &Path) -> Vec<String> {
        let mut names: Vec<_> = fs::read_dir(path)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .collect();
        names.sort_unstable();
        names
    }

    #[test]
    fn source_parses_ollama_references_and_paths() {
        assert_eq!(
            "ollama:embeddinggemma-2:270m-bf16-text".parse(),
            Ok(PackageSource::Ollama {
                model: "embeddinggemma-2".into(),
                tag: "270m-bf16-text".into()
            })
        );
        assert_eq!(
            "./snapshot".parse(),
            Ok(PackageSource::Directory("./snapshot".into()))
        );
        for reference in [
            "ollama:",
            "ollama:model",
            "ollama:../x:tag",
            "ollama:a/b:tag",
            "ollama:m:",
        ] {
            assert!(reference.parse::<PackageSource>().is_err(), "{reference}");
        }
    }

    #[test]
    fn ollama_package_lists_every_blob_and_parses_as_a_fetch_manifest() {
        let scratch = tempfile::tempdir().unwrap();
        let store = scratch.path().join("store");
        ollama_store(
            &store,
            &[
                ("application/vnd.ollama.image.json", TOKENIZER),
                ("application/vnd.ollama.image.tensor", WEIGHTS),
                (OLLAMA_LICENSE_MEDIA_TYPE, LICENSE),
            ],
        );
        let out = scratch.path().join("out");
        let plan = plan_ollama(&store, "fixture", "tag").unwrap();
        let report = write_package(&plan, &out, "model", "1").unwrap();

        let version = out.join("model/1");
        assert_eq!(report.path, version);
        assert_eq!(
            report.notices,
            [format!("blobs/sha256-{}", sha256(LICENSE))]
        );
        let manifest = read_manifest(&version);
        assert_eq!(manifest.files.len(), 5);
        assert_eq!(report.files, 5);
        for file in &manifest.files {
            let copied = fs::read(version.join(&file.path)).unwrap();
            assert_eq!(fs::read(store.join(&file.path)).unwrap(), copied);
            assert_eq!(file.sha256, sha256(&copied));
            assert_eq!(file.size, copied.len() as u64);
            assert!(file.modified_ns.is_none());
        }
        assert_eq!(
            report.bytes,
            manifest.files.iter().map(|file| file.size).sum::<u64>()
        );
        assert_eq!(
            entries(&out.join("model")),
            ["1"],
            "no staging directory remains"
        );
    }

    #[test]
    fn ollama_blob_path_uses_the_lowercase_digest() {
        let digest = sha256(WEIGHTS);
        let (path, expected) = ollama_blob(&OllamaBlob {
            media_type: "application/vnd.ollama.image.tensor".into(),
            digest: format!("sha256:{}", digest.to_ascii_uppercase()),
            size: WEIGHTS.len() as u64,
        })
        .unwrap();
        assert_eq!(path, format!("blobs/sha256-{digest}"));
        assert_eq!(expected.sha256, digest);
    }

    #[test]
    fn ollama_blob_that_differs_from_its_digest_is_refused() {
        let scratch = tempfile::tempdir().unwrap();
        let store = scratch.path().join("store");
        ollama_store(
            &store,
            &[
                ("application/vnd.ollama.image.tensor", WEIGHTS),
                (OLLAMA_LICENSE_MEDIA_TYPE, LICENSE),
            ],
        );
        write(
            &store,
            &format!("blobs/sha256-{}", sha256(WEIGHTS)),
            b"synthetic weightz",
        );
        let out = scratch.path().join("out");
        let err = write_package(
            &plan_ollama(&store, "fixture", "tag").unwrap(),
            &out,
            "model",
            "1",
        )
        .unwrap_err();
        assert!(err.to_string().contains("Ollama digest"), "{err}");
        assert!(!out.join("model").exists());
    }

    #[test]
    fn ollama_store_failures_are_refused() {
        let scratch = tempfile::tempdir().unwrap();
        let store = scratch.path().join("store");
        ollama_store(&store, &[(OLLAMA_LICENSE_MEDIA_TYPE, LICENSE)]);
        let manifest = store.join("manifests/registry.ollama.ai/library/fixture/tag");
        let manifest_bytes = fs::read(&manifest).unwrap();

        let missing = scratch.path().join("no-store");
        let err = plan_ollama(&missing, "fixture", "tag").err().unwrap();
        assert!(
            err.to_string().contains("Ollama store") && err.to_string().contains("no-store"),
            "{err}"
        );
        let err = plan_directory(&missing, &scratch.path().join("out"))
            .err()
            .unwrap();
        assert!(
            err.to_string().contains("model source") && err.to_string().contains("no-store"),
            "{err}"
        );

        for (model, tag, diagnostic) in [
            ("absent", "tag", "not found"),
            ("fixture", "absent", "not found"),
        ] {
            let err = plan_ollama(&store, model, tag).err().unwrap();
            assert!(err.to_string().contains(diagnostic), "{model}:{tag}: {err}");
        }

        let mut conflicting: serde_json::Value = serde_json::from_slice(&manifest_bytes).unwrap();
        let mut resized = conflicting["layers"][0].clone();
        resized["size"] = json!(LICENSE.len() + 1);
        conflicting["layers"].as_array_mut().unwrap().push(resized);
        fs::write(&manifest, serde_json::to_vec(&conflicting).unwrap()).unwrap();
        let err = plan_ollama(&store, "fixture", "tag").err().unwrap();
        assert!(err.to_string().contains("different sizes"), "{err}");

        let mut padded = manifest_bytes.clone();
        padded.resize(MAX_MANIFEST_BYTES as usize + 1, b' ');
        fs::write(&manifest, padded).unwrap();
        let err = plan_ollama(&store, "fixture", "tag").err().unwrap();
        assert!(err.to_string().contains("exceeds"), "{err}");

        fs::write(&manifest, &manifest_bytes).unwrap();
        fs::remove_file(store.join(format!("blobs/sha256-{}", sha256(LICENSE)))).unwrap();
        let out = scratch.path().join("out");
        let err = write_package(
            &plan_ollama(&store, "fixture", "tag").unwrap(),
            &out,
            "model",
            "1",
        )
        .unwrap_err();
        assert!(
            err.to_string()
                .contains(&format!("could not open blobs/sha256-{}", sha256(LICENSE))),
            "{err}"
        );
        assert!(!out.exists());
    }

    #[test]
    fn added_paths_that_fetch_would_reject_are_refused_before_writing() {
        let scratch = tempfile::tempdir().unwrap();
        let source = scratch.path().join("snapshot");
        write(&source, "LICENSE", LICENSE);
        let out = scratch.path().join("out");
        for (path, diagnostic) in [
            ("../x", "invalid manifest path"),
            ("/x", "invalid manifest path"),
            ("a//b", "invalid manifest path"),
            ("license", "differ only in letter case"),
            ("LICENSE/x", "has a file as its parent"),
        ] {
            let added = [format!("{path}={}", source.join("LICENSE").display())
                .parse::<PackageFile>()
                .unwrap()];
            let plan = plan_directory(&source, &out).unwrap().with_files(&added);
            let err = write_package(&plan, &out, "model", "1").unwrap_err();
            assert!(err.to_string().contains(diagnostic), "{path}: {err}");
            assert!(!out.exists(), "{path}");
        }
    }

    #[test]
    fn directory_package_copies_nested_and_added_files_and_reports_notices() {
        let scratch = tempfile::tempdir().unwrap();
        let source = scratch.path().join("snapshot");
        write(&source, "tokenizer.json", TOKENIZER);
        write(&source, "weights/model.safetensors", WEIGHTS);
        write(scratch.path(), "Apache-2.0.txt", LICENSE);
        write(
            scratch.path(),
            "notice.md",
            b"Converted from a synthetic source.",
        );
        let added: Vec<PackageFile> = [
            format!(
                "LICENSE={}",
                scratch.path().join("Apache-2.0.txt").display()
            ),
            format!(
                "docs/NOTICE.md={}",
                scratch.path().join("notice.md").display()
            ),
        ]
        .iter()
        .map(|spec| spec.parse().unwrap())
        .collect();
        let out = scratch.path().join("out");
        let plan = plan_directory(&source, &out).unwrap().with_files(&added);
        let report = write_package(&plan, &out, "model", "2").unwrap();

        let paths: Vec<_> = read_manifest(&out.join("model/2"))
            .files
            .into_iter()
            .map(|file| file.path)
            .collect();
        assert_eq!(
            paths,
            [
                "tokenizer.json",
                "weights/model.safetensors",
                "LICENSE",
                "docs/NOTICE.md"
            ]
        );
        assert_eq!(report.notices, ["LICENSE", "docs/NOTICE.md"]);
        assert_eq!(fs::read(out.join("model/2/LICENSE")).unwrap(), LICENSE);
        assert_eq!(
            fs::read(out.join("model/2/weights/model.safetensors")).unwrap(),
            WEIGHTS
        );
    }

    #[test]
    fn directory_package_skips_hidden_entries_and_a_nested_output_tree() {
        let scratch = tempfile::tempdir().unwrap();
        let source = scratch.path().join("snapshot");
        write(&source, "tokenizer.json", TOKENIZER);
        write(&source, "COPYING", LICENSE);
        write(&source, ".git/HEAD", b"ref: refs/heads/main");
        write(&source, ".package-abc/partial", WEIGHTS);
        write(&source, ".verified.tmp-1-2", b"{}");
        write(&source, "weights/.DS_Store", b"finder");
        write(&source, "weights/model.safetensors", WEIGHTS);
        write(&source, "publish/model/1/tokenizer.json", TOKENIZER);
        write(scratch.path(), "attributes", b"* binary");
        let out = source.join("publish");
        let added = [format!(
            ".gitattributes={}",
            scratch.path().join("attributes").display()
        )
        .parse::<PackageFile>()
        .unwrap()];
        let plan = plan_directory(&source, &out).unwrap().with_files(&added);
        let report = write_package(&plan, &out, "model", "2").unwrap();

        assert_eq!(
            report.skipped,
            [
                ".git/",
                ".package-abc/",
                ".verified.tmp-1-2",
                "publish/",
                "weights/.DS_Store"
            ]
        );
        let paths: Vec<_> = read_manifest(&out.join("model/2"))
            .files
            .into_iter()
            .map(|file| file.path)
            .collect();
        assert_eq!(
            paths,
            [
                "COPYING",
                "tokenizer.json",
                "weights/model.safetensors",
                ".gitattributes"
            ]
        );

        let err = plan_directory(&source, &source).err().unwrap();
        assert!(err.to_string().contains("--out is the --from"), "{err}");
    }

    #[test]
    fn notices_are_exact_license_names_with_an_optional_extension() {
        for path in [
            "LICENSE",
            "licence",
            "docs/NOTICE.md",
            "COPYING.LESSER",
            "License.txt",
            "LICENSE-MIT",
            "licence-apache.txt",
        ] {
            assert!(is_notice(path), "{path}");
        }
        for path in [
            "licensed_weights.bin",
            "notices",
            "license-",
            "terms.md",
            "copyright",
            ".license",
            "LICENSE/model.bin",
        ] {
            assert!(!is_notice(path), "{path}");
        }
    }

    #[test]
    fn package_without_a_notice_is_refused_before_writing() {
        let scratch = tempfile::tempdir().unwrap();
        let source = scratch.path().join("snapshot");
        write(&source, "tokenizer.json", TOKENIZER);
        write(&source, "terms.md", LICENSE);
        let out = scratch.path().join("out");
        let err =
            write_package(&plan_directory(&source, &out).unwrap(), &out, "model", "1").unwrap_err();
        assert!(err.to_string().contains("--file LICENSE=<path>"), "{err}");
        assert!(!out.exists());
    }

    #[test]
    fn manifest_over_fetch_limits_is_refused() {
        let file = |path: String, size| ModelFile {
            path,
            size,
            sha256: "0".repeat(64),
            modified_ns: None,
        };
        let large = Manifest {
            metadata: ModelMetadata::default(),
            files: vec![
                file("weights-1".into(), DEFAULT_MAX_MODEL_BYTES),
                file("weights-2".into(), 1),
            ],
        };
        let err = fetchable(&large).unwrap_err();
        assert!(err.to_string().contains("exceed"), "{err}");

        let long = Manifest {
            metadata: ModelMetadata::default(),
            files: (0..10_000)
                .map(|index| file(format!("{index:0>100}"), 1))
                .collect(),
        };
        let err = fetchable(&long).unwrap_err();
        assert!(err.to_string().contains("manifest would be"), "{err}");
    }

    #[cfg(unix)]
    #[test]
    fn package_over_the_size_limit_is_refused_before_copying() {
        let scratch = tempfile::tempdir().unwrap();
        let source = scratch.path().join("snapshot");
        write(&source, "LICENSE", LICENSE);
        write(&source, "weights.bin", b"");
        // Sparse, so the oversized source takes no disk space.
        fs::File::options()
            .write(true)
            .open(source.join("weights.bin"))
            .unwrap()
            .set_len(DEFAULT_MAX_MODEL_BYTES + 1)
            .unwrap();
        let out = scratch.path().join("out");
        let err =
            write_package(&plan_directory(&source, &out).unwrap(), &out, "model", "1").unwrap_err();
        assert!(err.to_string().contains("exceed"), "{err}");
        assert!(!out.exists());
    }

    #[test]
    fn added_marker_temp_is_refused_by_fetch_verification() {
        let scratch = tempfile::tempdir().unwrap();
        write(scratch.path(), "LICENSE", LICENSE);
        let added: Vec<PackageFile> = [
            format!("LICENSE={}", scratch.path().join("LICENSE").display()),
            format!(
                ".verified.tmp-1-2={}",
                scratch.path().join("LICENSE").display()
            ),
        ]
        .iter()
        .map(|spec| spec.parse().unwrap())
        .collect();
        let out = scratch.path().join("out");
        let err =
            write_package(&Plan::default().with_files(&added), &out, "model", "1").unwrap_err();
        assert!(err.to_string().contains("fetch verification"), "{err}");
        assert!(!out.join("model").exists());
    }

    #[test]
    fn added_file_that_collides_with_a_source_file_is_refused() {
        let scratch = tempfile::tempdir().unwrap();
        let source = scratch.path().join("snapshot");
        write(&source, "LICENSE", LICENSE);
        let added = [format!("LICENSE={}", source.join("LICENSE").display())
            .parse::<PackageFile>()
            .unwrap()];
        let out = scratch.path().join("out");
        let plan = plan_directory(&source, &out).unwrap().with_files(&added);
        let err = write_package(&plan, &out, "model", "1").unwrap_err();
        assert!(err.to_string().contains("duplicate manifest path"), "{err}");
        assert!("LICENSE".parse::<PackageFile>().is_err());
        assert!("=file".parse::<PackageFile>().is_err());
    }

    #[test]
    fn directory_package_refuses_paths_fetch_would_reject_before_copying() {
        let scratch = tempfile::tempdir().unwrap();
        for (path, diagnostic) in [
            ("manifest.json", "invalid manifest path"),
            ("has space", "invalid manifest path"),
        ] {
            let source = scratch.path().join(format!("source-{}", path.len()));
            write(&source, path, WEIGHTS);
            write(&source, "LICENSE", LICENSE);
            let out = scratch.path().join(format!("out-{}", path.len()));
            let err = write_package(&plan_directory(&source, &out).unwrap(), &out, "model", "1")
                .unwrap_err();
            assert!(err.to_string().contains(diagnostic), "{path}: {err}");
            assert!(!out.join("model/1").exists());
        }
    }

    #[cfg(unix)]
    #[test]
    fn directory_package_refuses_symlinks() {
        let scratch = tempfile::tempdir().unwrap();
        let source = scratch.path().join("snapshot");
        write(&source, "tokenizer.json", TOKENIZER);
        write(scratch.path(), "outside", WEIGHTS);
        std::os::unix::fs::symlink(scratch.path().join("outside"), source.join("weights")).unwrap();
        let err = plan_directory(&source, &scratch.path().join("out"))
            .err()
            .unwrap();
        assert!(err.to_string().contains("not a regular file"), "{err}");
    }

    #[cfg(unix)]
    #[test]
    fn added_symlink_or_directory_is_refused_with_its_source_path() {
        let scratch = tempfile::tempdir().unwrap();
        write(scratch.path(), "license.txt", LICENSE);
        let link = scratch.path().join("LICENSE-link");
        std::os::unix::fs::symlink(scratch.path().join("license.txt"), &link).unwrap();
        let missing = scratch.path().join("absent");
        for (source, reason) in [
            (link, "is a symlink"),
            (scratch.path().to_path_buf(), "is a directory"),
            (missing, "No such file"),
        ] {
            let added = [format!("LICENSE={}", source.display())
                .parse::<PackageFile>()
                .unwrap()];
            let out = scratch.path().join("out");
            let err =
                write_package(&Plan::default().with_files(&added), &out, "model", "1").unwrap_err();
            let message = err.to_string();
            assert!(message.contains(&source.display().to_string()), "{message}");
            assert!(message.contains(reason), "{message}");
            assert!(!out.exists());
        }
    }

    #[test]
    fn package_refuses_a_nonempty_version_and_replaces_an_empty_one() {
        let scratch = tempfile::tempdir().unwrap();
        let source = scratch.path().join("snapshot");
        write(&source, "tokenizer.json", TOKENIZER);
        write(&source, "LICENSE", LICENSE);
        let out = scratch.path().join("out");
        fs::create_dir_all(out.join("model/1")).unwrap();
        write_package(&plan_directory(&source, &out).unwrap(), &out, "model", "1").unwrap();

        write(&source, "tokenizer.json", WEIGHTS);
        let err =
            write_package(&plan_directory(&source, &out).unwrap(), &out, "model", "1").unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::AlreadyExists, "{err}");
        assert_eq!(
            fs::read(out.join("model/1/tokenizer.json")).unwrap(),
            TOKENIZER
        );
        assert_eq!(entries(&out.join("model")), ["1"]);
    }
}
