//! Which installed model packages write the index and embed queries.

use std::{env, fmt, io, num::NonZeroUsize, path::Path, str::FromStr};

use clap::Args;
use serde::{Serialize, Serializer};

use crate::models;

const LEVEL_FLAG: &str = "--model-level";
const INDEX_FLAG: &str = "--index-model";
const QUERY_FLAG: &str = "--query-model";
const LEVEL_ENV: &str = "CIDX_MODEL_LEVEL";
const INDEX_ENV: &str = "CIDX_INDEX_MODEL";
const QUERY_ENV: &str = "CIDX_QUERY_MODEL";
pub(crate) const THREADS_ENV: &str = "CIDX_EMBED_THREADS";
pub(crate) const QQI_DEVICE_ENV: &str = "CIDX_QQI_DEVICE";
const MODEL_DIR_FLAG: &str = "--model-dir";

/// The light model the hybrid and light presets select.
const LIGHT_NAME: &str = "embeddinggemma-2-qqi";
const LIGHT_VERSION: &str = "v64k-e8-l6-1";

/// An installed model package, written `name/version` like its cache path.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ModelRef {
    pub(crate) name: String,
    pub(crate) version: String,
}

impl ModelRef {
    fn new(name: &str, version: &str) -> Self {
        Self {
            name: name.to_owned(),
            version: version.to_owned(),
        }
    }

    pub(crate) fn full() -> Self {
        Self::new(models::DEFAULT_NAME, models::DEFAULT_VERSION)
    }

    fn light() -> Self {
        Self::new(LIGHT_NAME, LIGHT_VERSION)
    }

    /// Only the default full model may fall back to Ollama or Hugging Face discovery.
    pub(crate) fn is_default(&self) -> bool {
        *self == Self::full()
    }

    /// The light preset's model, a light model whatever its cache holds.
    #[cfg_attr(
        not(feature = "mlx"),
        allow(dead_code, reason = "only setup's MLX runtime plan asks")
    )]
    pub(crate) fn is_light_preset(&self) -> bool {
        *self == Self::light()
    }
}

impl FromStr for ModelRef {
    type Err = String;

    fn from_str(spec: &str) -> Result<Self, Self::Err> {
        spec.split_once('/')
            .filter(|(name, version)| models::valid_id(name) && models::valid_id(version))
            .map(|(name, version)| Self::new(name, version))
            .ok_or_else(|| format!("expected an installed model as NAME/VERSION, got {spec:?}"))
    }
}

impl fmt::Display for ModelRef {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}/{}", self.name, self.version)
    }
}

impl Serialize for ModelRef {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_str(self)
    }
}

/// A preset pair of index and query models.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, clap::ValueEnum)]
#[serde(rename_all = "lowercase")]
pub(crate) enum ModelLevel {
    /// The full model indexes and embeds queries.
    Full,
    /// The full model indexes and the light model embeds queries.
    Hybrid,
    /// The light model indexes and embeds queries.
    Light,
}

impl ModelLevel {
    const ALL: [Self; 3] = [Self::Full, Self::Hybrid, Self::Light];

    fn index(self) -> ModelRef {
        match self {
            Self::Full | Self::Hybrid => ModelRef::full(),
            Self::Light => ModelRef::light(),
        }
    }

    fn query(self) -> ModelRef {
        match self {
            Self::Full => ModelRef::full(),
            Self::Hybrid | Self::Light => ModelRef::light(),
        }
    }

    fn name(self) -> &'static str {
        match self {
            Self::Full => "full",
            Self::Hybrid => "hybrid",
            Self::Light => "light",
        }
    }
}

impl FromStr for ModelLevel {
    type Err = String;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        Self::ALL
            .into_iter()
            .find(|level| level.name() == value)
            .ok_or_else(|| format!("expected full, hybrid or light, got {value:?}"))
    }
}

/// Where a setting's value came from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Origin {
    Flag(&'static str),
    Env(&'static str),
    /// The query model copies the index model that this flag or variable chose.
    FollowsIndex(&'static str),
    /// `--model-dir` supplies the full model from a directory.
    ModelDir,
    /// The level is the preset that models from different sources happen to match.
    Models,
    Default,
}

impl Origin {
    /// Whether a flag or variable chose the value itself.
    pub(crate) fn is_explicit(self) -> bool {
        matches!(self, Self::Flag(_) | Self::Env(_))
    }
}

impl fmt::Display for Origin {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Flag(name) | Self::Env(name) => f.write_str(name),
            Self::FollowsIndex(name) => write!(f, "follows {name}"),
            Self::ModelDir => f.write_str(MODEL_DIR_FLAG),
            Self::Models => f.write_str("index and query models"),
            Self::Default => f.write_str("default"),
        }
    }
}

impl Serialize for Origin {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_str(self)
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub(crate) struct Setting<T> {
    pub(crate) value: T,
    pub(crate) source: Origin,
}

/// The argument ids of [`ModelFlags`], for options that use no model.
pub(crate) const MODEL_FLAGS: [&str; 3] = ["model_level", "index_model", "query_model"];

/// Model selection flags shared by every command that loads a model, including `cidx mcp`.
#[derive(Args, Clone, Debug, Default)]
pub(crate) struct ModelFlags {
    /// Preset index and query models: full, hybrid or light. Overrides CIDX_MODEL_LEVEL.
    #[arg(long, value_name = "LEVEL", conflicts_with = "model_dir")]
    pub(crate) model_level: Option<ModelLevel>,
    /// Installed model NAME/VERSION that writes the index. Overrides CIDX_INDEX_MODEL and the
    /// level.
    #[arg(long, value_name = "NAME/VERSION", conflicts_with = "model_dir")]
    pub(crate) index_model: Option<ModelRef>,
    /// Installed model NAME/VERSION that embeds queries. Overrides CIDX_QUERY_MODEL and the
    /// level.
    #[arg(long, value_name = "NAME/VERSION", conflicts_with = "model_dir")]
    pub(crate) query_model: Option<ModelRef>,
}

impl ModelFlags {
    /// The first model flag given, for an operation that loads no model and refuses them.
    #[cfg(feature = "inference")]
    pub(crate) fn first_given(&self) -> Option<&'static str> {
        [
            (self.model_level.is_some(), LEVEL_FLAG),
            (self.index_model.is_some(), INDEX_FLAG),
            (self.query_model.is_some(), QUERY_FLAG),
        ]
        .into_iter()
        .find_map(|(given, flag)| given.then_some(flag))
    }
}

/// The resolved index and query models.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub(crate) struct ModelSettings {
    /// The preset the two models match, or `custom`.
    pub(crate) level: Setting<&'static str>,
    pub(crate) index_model: Setting<ModelRef>,
    pub(crate) query_model: Setting<ModelRef>,
    #[serde(skip)]
    pub(crate) workload: Workload,
}

impl ModelSettings {
    /// Resolves flags over environment variables, and within each, an explicit model over the
    /// level's preset. A query model that nothing chose follows an explicitly chosen index model,
    /// so switching the index model alone keeps search working. A flag-chosen index model also
    /// outranks the query variables, which would otherwise pair it with a lower-tier choice. Every command that takes these
    /// flags also takes `--model-dir`, which replaces both models with the full model in that
    /// directory; clap refuses the flags beside it, and this refuses a variable that selects a
    /// different model.
    pub(crate) fn resolve(flags: &ModelFlags, model_dir: Option<&Path>) -> io::Result<Self> {
        Self::resolve_with(flags, |name| match env::var(name) {
            Ok(value) => Ok(Some(value)),
            Err(env::VarError::NotPresent) => Ok(None),
            Err(env::VarError::NotUnicode(_)) => Err(invalid(format!("{name} must use UTF-8"))),
        })?
        .with_model_dir(model_dir.is_some())
    }

    /// The settings for a command that keeps its models for `workload`.
    pub(crate) fn for_workload(self, workload: Workload) -> Self {
        Self { workload, ..self }
    }

    /// The defaults, for an operation that loads no model and so reads no model variable.
    #[cfg(feature = "inference")]
    pub(crate) fn unused() -> Self {
        Self::resolve_with(&ModelFlags::default(), |_| Ok(None))
            .expect("the default settings resolve without variables")
    }

    fn with_model_dir(self, model_dir: bool) -> io::Result<Self> {
        if !model_dir {
            return Ok(self);
        }
        if let Some(setting) = [&self.index_model, &self.query_model]
            .into_iter()
            .find(|setting| !setting.value.is_default())
        {
            let source = match setting.source {
                Origin::Flag(name) | Origin::Env(name) | Origin::FollowsIndex(name) => name,
                Origin::ModelDir | Origin::Models | Origin::Default => "the default",
            };
            return Err(invalid(format!(
                "{MODEL_DIR_FLAG} loads the full model from a directory, so it cannot be combined with {source}, which selects {}. Unset {source} or drop {MODEL_DIR_FLAG}",
                setting.value
            )));
        }
        let from_dir = Setting {
            value: ModelRef::full(),
            source: Origin::ModelDir,
        };
        Ok(Self {
            level: Setting {
                value: ModelLevel::Full.name(),
                source: Origin::ModelDir,
            },
            index_model: from_dir.clone(),
            query_model: from_dir,
            workload: self.workload,
        })
    }

    fn resolve_with(
        flags: &ModelFlags,
        var: impl Fn(&'static str) -> io::Result<Option<String>>,
    ) -> io::Result<Self> {
        fn env<T: FromStr<Err = String>>(
            var: &impl Fn(&'static str) -> io::Result<Option<String>>,
            name: &'static str,
        ) -> io::Result<Option<Setting<T>>> {
            var(name)?
                .filter(|value| !value.is_empty())
                .map(|value| {
                    value
                        .parse()
                        .map(|value| Setting {
                            value,
                            source: Origin::Env(name),
                        })
                        .map_err(|err| invalid(format!("{name}: {err}")))
                })
                .transpose()
        }
        let flag = |value: Option<&ModelRef>, name| {
            value.map(|value| Setting {
                value: value.clone(),
                source: Origin::Flag(name),
            })
        };
        let level_flag = flags.model_level.map(|value| Setting {
            value,
            source: Origin::Flag(LEVEL_FLAG),
        });
        let level_env = env::<ModelLevel>(&var, LEVEL_ENV)?;
        let index_env = env::<ModelRef>(&var, INDEX_ENV)?;
        let query_env = env::<ModelRef>(&var, QUERY_ENV)?;
        let preset = |level: &Option<Setting<ModelLevel>>, pick: fn(ModelLevel) -> ModelRef| {
            level.as_ref().map(|level| Setting {
                value: pick(level.value),
                source: level.source,
            })
        };
        let default = |pick: fn(ModelLevel) -> ModelRef| Setting {
            value: pick(ModelLevel::Full),
            source: Origin::Default,
        };
        let index_model = flag(flags.index_model.as_ref(), INDEX_FLAG)
            .or_else(|| preset(&level_flag, ModelLevel::index))
            .or(index_env)
            .or_else(|| preset(&level_env, ModelLevel::index))
            .unwrap_or_else(|| default(ModelLevel::index));
        let query_flag = flag(flags.query_model.as_ref(), QUERY_FLAG)
            .or_else(|| preset(&level_flag, ModelLevel::query));
        let query_from_env = || query_env.or_else(|| preset(&level_env, ModelLevel::query));
        let follow_index = |name| Setting {
            value: index_model.value.clone(),
            source: Origin::FollowsIndex(name),
        };
        let query_model = match index_model.source {
            Origin::Flag(name) => query_flag.unwrap_or_else(|| follow_index(name)),
            Origin::Env(name) => query_flag
                .or_else(query_from_env)
                .unwrap_or_else(|| follow_index(name)),
            Origin::FollowsIndex(_) | Origin::ModelDir | Origin::Models | Origin::Default => {
                query_flag
                    .or_else(query_from_env)
                    .unwrap_or_else(|| default(ModelLevel::query))
            }
        };
        let level = Setting {
            value: ModelLevel::ALL
                .into_iter()
                .find(|level| {
                    level.index() == index_model.value && level.query() == query_model.value
                })
                .map_or("custom", ModelLevel::name),
            source: if index_model.source == query_model.source {
                index_model.source
            } else {
                Origin::Models
            },
        };
        Ok(Self {
            level,
            index_model,
            query_model,
            workload: Workload::default(),
        })
    }

    /// Fails when a variable selects an index model other than the full model, whose tokenizer
    /// `operation` measures with.
    pub(crate) fn require_full_index(&self, operation: &str) -> io::Result<()> {
        let index = &self.index_model;
        if index.value.is_default() {
            return Ok(());
        }
        Err(invalid(format!(
            "{operation} measures chunks with the full model's tokenizer, so it cannot preview index model {} from {source}. Run it with {source} unset",
            index.value,
            source = index.source
        )))
    }

    /// Whether queries use a different model from the one that writes the index.
    pub(crate) fn is_split(&self) -> bool {
        self.index_model.value != self.query_model.value
    }

    /// Launch arguments that pin each model a flag or variable chose, including a query model that
    /// follows the index model, so the client's environment cannot pair it with another.
    #[cfg(any(feature = "inference", test))]
    pub(crate) fn launch_args(&self) -> Vec<String> {
        let mut args = self.index_args();
        if self.query_model.source.is_explicit()
            || matches!(self.query_model.source, Origin::FollowsIndex(_))
        {
            args.extend([QUERY_FLAG.to_owned(), self.query_model.value.to_string()]);
        }
        args
    }

    /// Hook arguments that pin the index model when a flag or variable chose it.
    pub(crate) fn index_args(&self) -> Vec<String> {
        if !self.index_model.source.is_explicit() {
            return Vec::new();
        }
        vec![INDEX_FLAG.to_owned(), self.index_model.value.to_string()]
    }
}

/// A configured model as `cidx config` reports it: the setting and what the cache holds.
#[derive(Serialize)]
pub(crate) struct ConfiguredModel {
    #[serde(flatten)]
    setting: Setting<ModelRef>,
    #[serde(flatten)]
    installed: models::InstalledModel,
}

impl ConfiguredModel {
    /// Describes the cached package, or with `--model-dir`, the directory that replaces it.
    pub(crate) fn new(setting: Setting<ModelRef>, model_dir: Option<&Path>) -> Self {
        let installed = match model_dir {
            Some(dir) => models::InstalledModel::directory(dir),
            None => models::CachedModel::describe(&setting.value),
        };
        Self { setting, installed }
    }
}

/// The kind of index write, which sets how many threads it embeds on by default.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum WriteLoad {
    /// A write someone waits for, which uses every core.
    #[default]
    Foreground,
    /// The post-commit hook's background update, which leaves half the cores to other work.
    PostCommit,
}

/// The threads a light model embeds an index write on: `CIDX_EMBED_THREADS` when set, or else
/// every core the system reports, or half of them for a post-commit update.
pub(crate) fn embed_threads(load: WriteLoad) -> io::Result<Setting<NonZeroUsize>> {
    let value = env_value(THREADS_ENV)?;
    let cores = std::thread::available_parallelism().unwrap_or(NonZeroUsize::MIN);
    resolve_threads(value.as_deref(), cores, load)
}

fn env_value(name: &str) -> io::Result<Option<String>> {
    match env::var(name) {
        Ok(value) => Ok(Some(value)),
        Err(env::VarError::NotPresent) => Ok(None),
        Err(env::VarError::NotUnicode(_)) => Err(invalid(format!("{name} must use UTF-8"))),
    }
}

/// How long a command keeps its light model and how much it embeds, which decides the device
/// `auto` loads it on.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum Workload {
    /// A one-shot query or the post-commit hook, where load time and memory outweigh speed.
    #[default]
    OneShot,
    /// Bulk indexing or a long-lived server, where embedding speed outweighs load time and memory.
    Sustained,
}

/// The device a light model asks for.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum QqiDevice {
    /// MLX for [`Workload::Sustained`] when this build has it and a Metal GPU is present, or
    /// else the CPU.
    Auto,
    Cpu,
    Mlx,
}

/// The light model's device from `CIDX_QQI_DEVICE`, or `auto` when it is unset.
pub(crate) fn qqi_device() -> io::Result<Setting<QqiDevice>> {
    resolve_qqi_device(env_value(QQI_DEVICE_ENV)?.as_deref())
}

fn resolve_qqi_device(value: Option<&str>) -> io::Result<Setting<QqiDevice>> {
    let Some(value) = value.filter(|value| !value.is_empty()) else {
        return Ok(Setting {
            value: QqiDevice::Auto,
            source: Origin::Default,
        });
    };
    let device = match value {
        "auto" => QqiDevice::Auto,
        "cpu" => QqiDevice::Cpu,
        "mlx" => QqiDevice::Mlx,
        _ => {
            return Err(invalid(format!(
                "{QQI_DEVICE_ENV}: expected auto, cpu or mlx, got {value:?}"
            )));
        }
    };
    Ok(Setting {
        value: device,
        source: Origin::Env(QQI_DEVICE_ENV),
    })
}

fn resolve_threads(
    value: Option<&str>,
    cores: NonZeroUsize,
    load: WriteLoad,
) -> io::Result<Setting<NonZeroUsize>> {
    match value.filter(|value| !value.is_empty()) {
        Some(value) => value
            .parse()
            .map(|threads| Setting {
                value: threads,
                source: Origin::Env(THREADS_ENV),
            })
            .map_err(|_| {
                invalid(format!(
                    "{THREADS_ENV}: expected a whole number of threads from 1, got {value:?}"
                ))
            }),
        None => Ok(Setting {
            value: match load {
                WriteLoad::Foreground => cores,
                WriteLoad::PostCommit => {
                    NonZeroUsize::new(cores.get() / 2).unwrap_or(NonZeroUsize::MIN)
                }
            },
            source: Origin::Default,
        }),
    }
}

fn invalid(message: String) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, message)
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use super::*;

    fn resolve(flags: &ModelFlags, env: &[(&'static str, &str)]) -> io::Result<ModelSettings> {
        let env: BTreeMap<_, _> = env.iter().copied().collect();
        ModelSettings::resolve_with(flags, |name| Ok(env.get(name).map(|v| (*v).to_owned())))
    }

    fn pair(settings: &ModelSettings) -> (String, Origin, String, Origin, &'static str) {
        (
            settings.index_model.value.to_string(),
            settings.index_model.source,
            settings.query_model.value.to_string(),
            settings.query_model.source,
            settings.level.value,
        )
    }

    const FULL: &str = "embeddinggemma-2/1";
    const LIGHT: &str = "embeddinggemma-2-qqi/v64k-e8-l6-1";

    #[test]
    fn resolves_flags_over_environment_and_explicit_models_over_levels() {
        let none = ModelFlags::default();
        let hybrid = ModelFlags {
            model_level: Some(ModelLevel::Hybrid),
            ..ModelFlags::default()
        };
        let custom_index = ModelFlags {
            index_model: Some("other/2".parse().unwrap()),
            ..ModelFlags::default()
        };
        let light_index = ModelFlags {
            index_model: Some(LIGHT.parse().unwrap()),
            ..ModelFlags::default()
        };
        let light_index_full_query = ModelFlags {
            query_model: Some(FULL.parse().unwrap()),
            ..light_index.clone()
        };
        let cases: [(&ModelFlags, &[(&'static str, &str)], _); 13] = [
            (
                &none,
                &[],
                (FULL, Origin::Default, FULL, Origin::Default, "full"),
            ),
            (
                &hybrid,
                &[],
                (
                    FULL,
                    Origin::Flag(LEVEL_FLAG),
                    LIGHT,
                    Origin::Flag(LEVEL_FLAG),
                    "hybrid",
                ),
            ),
            (
                &none,
                &[(LEVEL_ENV, "light")],
                (
                    LIGHT,
                    Origin::Env(LEVEL_ENV),
                    LIGHT,
                    Origin::Env(LEVEL_ENV),
                    "light",
                ),
            ),
            (
                &hybrid,
                &[(LEVEL_ENV, "light"), (QUERY_ENV, "other/1")],
                (
                    FULL,
                    Origin::Flag(LEVEL_FLAG),
                    LIGHT,
                    Origin::Flag(LEVEL_FLAG),
                    "hybrid",
                ),
            ),
            (
                &none,
                &[(LEVEL_ENV, "light"), (QUERY_ENV, FULL)],
                (
                    LIGHT,
                    Origin::Env(LEVEL_ENV),
                    FULL,
                    Origin::Env(QUERY_ENV),
                    "custom",
                ),
            ),
            (
                &custom_index,
                &[(LEVEL_ENV, "hybrid"), (INDEX_ENV, LIGHT)],
                (
                    "other/2",
                    Origin::Flag(INDEX_FLAG),
                    "other/2",
                    Origin::FollowsIndex(INDEX_FLAG),
                    "custom",
                ),
            ),
            (
                &none,
                &[(LEVEL_ENV, ""), (INDEX_ENV, "")],
                (FULL, Origin::Default, FULL, Origin::Default, "full"),
            ),
            (
                &light_index,
                &[],
                (
                    LIGHT,
                    Origin::Flag(INDEX_FLAG),
                    LIGHT,
                    Origin::FollowsIndex(INDEX_FLAG),
                    "light",
                ),
            ),
            (
                &none,
                &[(INDEX_ENV, LIGHT)],
                (
                    LIGHT,
                    Origin::Env(INDEX_ENV),
                    LIGHT,
                    Origin::FollowsIndex(INDEX_ENV),
                    "light",
                ),
            ),
            (
                &light_index,
                &[(QUERY_ENV, FULL)],
                (
                    LIGHT,
                    Origin::Flag(INDEX_FLAG),
                    LIGHT,
                    Origin::FollowsIndex(INDEX_FLAG),
                    "light",
                ),
            ),
            (
                &light_index,
                &[(LEVEL_ENV, "full")],
                (
                    LIGHT,
                    Origin::Flag(INDEX_FLAG),
                    LIGHT,
                    Origin::FollowsIndex(INDEX_FLAG),
                    "light",
                ),
            ),
            (
                &light_index_full_query,
                &[(LEVEL_ENV, "light")],
                (
                    LIGHT,
                    Origin::Flag(INDEX_FLAG),
                    FULL,
                    Origin::Flag(QUERY_FLAG),
                    "custom",
                ),
            ),
            (
                &none,
                &[(INDEX_ENV, LIGHT), (QUERY_ENV, FULL)],
                (
                    LIGHT,
                    Origin::Env(INDEX_ENV),
                    FULL,
                    Origin::Env(QUERY_ENV),
                    "custom",
                ),
            ),
        ];
        for (flags, env, expected) in cases {
            let settings = resolve(flags, env).unwrap();
            let (index, index_source, query, query_source, level) = pair(&settings);
            assert_eq!(
                (
                    index.as_str(),
                    index_source,
                    query.as_str(),
                    query_source,
                    level
                ),
                expected,
                "{flags:?} {env:?}"
            );
        }
    }

    #[test]
    fn model_dir_replaces_both_models_and_refuses_a_variable_that_selects_another() {
        for env in [&[][..], &[(LEVEL_ENV, "full")], &[(INDEX_ENV, FULL)]] {
            let settings = resolve(&ModelFlags::default(), env)
                .unwrap()
                .with_model_dir(true)
                .unwrap();
            assert_eq!(
                pair(&settings),
                (
                    FULL.to_owned(),
                    Origin::ModelDir,
                    FULL.to_owned(),
                    Origin::ModelDir,
                    "full"
                ),
                "{env:?}"
            );
            assert!(settings.launch_args().is_empty());
        }
        for (name, value) in [
            (LEVEL_ENV, "hybrid"),
            (LEVEL_ENV, "light"),
            (INDEX_ENV, "other/1"),
            (QUERY_ENV, LIGHT),
        ] {
            let err = resolve(&ModelFlags::default(), &[(name, value)])
                .unwrap()
                .with_model_dir(true)
                .unwrap_err();
            assert!(err.to_string().contains(name), "{err}");
            assert!(err.to_string().contains(MODEL_DIR_FLAG), "{err}");
        }
    }

    #[test]
    fn rejects_invalid_environment_values_by_name() {
        for (name, value) in [
            (LEVEL_ENV, "tiny"),
            (INDEX_ENV, "embeddinggemma-2"),
            (QUERY_ENV, "../escape/1"),
        ] {
            let err = resolve(&ModelFlags::default(), &[(name, value)]).unwrap_err();
            assert!(err.to_string().starts_with(name), "{err}");
        }
        assert!("Name/1".parse::<ModelRef>().is_err());
        assert!("a/b/c".parse::<ModelRef>().is_err());
    }

    #[test]
    fn launch_arguments_pin_only_the_models_a_flag_or_variable_chose() {
        let settings = resolve(&ModelFlags::default(), &[(LEVEL_ENV, "hybrid")]).unwrap();
        assert_eq!(
            settings.launch_args(),
            [INDEX_FLAG, FULL, QUERY_FLAG, LIGHT]
        );
        assert_eq!(settings.index_args(), [INDEX_FLAG, FULL]);
        assert!(settings.is_split());
        let query_only = resolve(&ModelFlags::default(), &[(QUERY_ENV, LIGHT)]).unwrap();
        assert_eq!(query_only.launch_args(), [QUERY_FLAG, LIGHT]);
        assert!(query_only.index_args().is_empty());
        let index_only = resolve(&ModelFlags::default(), &[(INDEX_ENV, LIGHT)]).unwrap();
        assert_eq!(
            index_only.launch_args(),
            [INDEX_FLAG, LIGHT, QUERY_FLAG, LIGHT]
        );
        assert_eq!(index_only.index_args(), [INDEX_FLAG, LIGHT]);
        assert!(!index_only.is_split());
        let default = resolve(&ModelFlags::default(), &[]).unwrap();
        assert!(default.launch_args().is_empty());
        assert!(!default.is_split());
    }

    #[test]
    fn embed_threads_default_to_every_core_or_half_for_a_post_commit_update() {
        let threads = |value, cores, load| {
            let cores = NonZeroUsize::new(cores).unwrap();
            resolve_threads(value, cores, load).map(|setting| (setting.value.get(), setting.source))
        };
        let default = Origin::Default;
        for (cores, post_commit) in [(1, 1), (2, 1), (3, 1), (8, 4), (10, 5)] {
            assert_eq!(
                threads(None, cores, WriteLoad::Foreground).unwrap(),
                (cores, default)
            );
            assert_eq!(
                threads(Some(""), cores, WriteLoad::Foreground).unwrap(),
                (cores, default)
            );
            assert_eq!(
                threads(None, cores, WriteLoad::PostCommit).unwrap(),
                (post_commit, default)
            );
        }
        let chosen = Origin::Env(THREADS_ENV);
        for load in [WriteLoad::Foreground, WriteLoad::PostCommit] {
            assert_eq!(threads(Some("3"), 8, load).unwrap(), (3, chosen));
            assert_eq!(threads(Some("12"), 8, load).unwrap(), (12, chosen));
            for refused in ["0", "-1", "two", " 2", "2.5"] {
                let error = threads(Some(refused), 8, load).unwrap_err();
                assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
                assert_eq!(
                    error.to_string(),
                    format!(
                        "CIDX_EMBED_THREADS: expected a whole number of threads from 1, got {refused:?}"
                    )
                );
            }
        }
    }

    #[test]
    fn qqi_device_defaults_to_auto_and_refuses_other_names() {
        let device =
            |value| resolve_qqi_device(value).map(|setting| (setting.value, setting.source));
        for unset in [None, Some("")] {
            assert_eq!(device(unset).unwrap(), (QqiDevice::Auto, Origin::Default));
        }
        let chosen = Origin::Env(QQI_DEVICE_ENV);
        for (value, expected) in [
            ("auto", QqiDevice::Auto),
            ("cpu", QqiDevice::Cpu),
            ("mlx", QqiDevice::Mlx),
        ] {
            assert_eq!(device(Some(value)).unwrap(), (expected, chosen));
        }
        for refused in ["gpu", "MLX", " cpu", "metal"] {
            let error = device(Some(refused)).unwrap_err();
            assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
            assert_eq!(
                error.to_string(),
                format!("CIDX_QQI_DEVICE: expected auto, cpu or mlx, got {refused:?}")
            );
        }
    }
}
