//! Maps references to repository files and labels how each one was matched.

use std::{
    collections::{BTreeSet, HashMap},
    path::Path,
};

use super::{
    Edge, EdgeKind, Packages, Reference, Resolution, ancestors,
    packages::{PackageTarget, is_build_output, source_stems},
    parent,
};
use crate::source::SourceKind;

/// Most files one reference links to. A reference past the cap keeps its full count in
/// `candidates`, so callers can see how ambiguous it was.
const MAX_TARGETS: usize = 8;
const SCRIPT_EXTENSIONS: &[&str] = &[".ts", ".tsx", ".d.ts", ".js", ".jsx", ".mjs", ".cjs"];
/// Most re-exports followed from an import to a declaration.
const MAX_REEXPORTS: usize = 16;
const JVM_EXTENSIONS: &[&str] = &["java", "kt", "kts", "scala", "sc"];
/// Receivers that name the enclosing type rather than a module binding.
const SELF_RECEIVERS: &[&str] = &["self", "this", "Self", "@", "$this", "static", "parent"];

/// Declared names and the files that declare them.
#[derive(Default)]
pub(crate) struct Declarations {
    by_name: HashMap<String, BTreeSet<String>>,
}

impl Declarations {
    pub(crate) fn new(pairs: impl IntoIterator<Item = (String, String)>) -> Self {
        let mut by_name: HashMap<String, BTreeSet<String>> = HashMap::new();
        for (path, name) in pairs {
            by_name.entry(name).or_default().insert(path);
        }
        Self { by_name }
    }

    fn files(&self, name: &str) -> impl Iterator<Item = &str> {
        self.by_name
            .get(name)
            .into_iter()
            .flatten()
            .map(String::as_str)
    }

    fn declares(&self, path: &str, name: &str) -> bool {
        self.by_name
            .get(name)
            .is_some_and(|files| files.contains(path))
    }
}

/// Indexes of the repository's paths for convention-based lookups.
struct Layout<'a> {
    files: &'a BTreeSet<String>,
    packages: &'a Packages,
    /// Every trailing run of path segments, such as `b/c.rs` and `c.rs` for `a/b/c.rs`.
    path_suffixes: HashMap<&'a str, Vec<&'a str>>,
    dir_suffixes: HashMap<&'a str, BTreeSet<&'a str>>,
    dir_files: HashMap<&'a str, Vec<&'a str>>,
}

impl<'a> Layout<'a> {
    fn new(files: &'a BTreeSet<String>, packages: &'a Packages) -> Self {
        let mut path_suffixes: HashMap<&str, Vec<&str>> = HashMap::new();
        let mut dir_suffixes: HashMap<&str, BTreeSet<&str>> = HashMap::new();
        let mut dir_files: HashMap<&str, Vec<&str>> = HashMap::new();
        for path in files {
            for (index, _) in path.match_indices('/') {
                path_suffixes
                    .entry(&path[index + 1..])
                    .or_default()
                    .push(path);
            }
            path_suffixes.entry(path).or_default().push(path);
            let dir = parent(path);
            dir_files.entry(dir).or_default().push(path);
            if !dir.is_empty() {
                for (index, _) in dir.match_indices('/') {
                    dir_suffixes
                        .entry(&dir[index + 1..])
                        .or_default()
                        .insert(dir);
                }
                dir_suffixes.entry(dir).or_default().insert(dir);
            }
        }
        Self {
            files,
            packages,
            path_suffixes,
            dir_suffixes,
            dir_files,
        }
    }

    fn exists(&self, path: &str) -> bool {
        self.files.contains(path)
    }

    /// The first of `candidates` that is a repository file.
    fn first(&self, candidates: impl IntoIterator<Item = String>) -> Option<String> {
        candidates.into_iter().find(|path| self.exists(path))
    }

    /// Files whose path ends with `suffix` at a segment boundary.
    fn ending_with(&self, suffix: &str) -> Vec<&'a str> {
        self.path_suffixes.get(suffix).cloned().unwrap_or_default()
    }

    /// Directories whose path ends with `suffix` at a segment boundary.
    fn dirs_ending_with(&self, suffix: &str) -> Vec<&'a str> {
        self.dir_suffixes
            .get(suffix)
            .map(|dirs| dirs.iter().copied().collect())
            .unwrap_or_default()
    }

    fn files_in(&self, dir: &str, extensions: &[&str]) -> Vec<&'a str> {
        self.dir_files
            .get(dir)
            .into_iter()
            .flatten()
            .copied()
            .filter(|path| {
                extensions
                    .iter()
                    .any(|extension| has_extension(path, extension))
            })
            .collect()
    }
}

fn has_extension(path: &str, extension: &str) -> bool {
    path.rsplit_once('.')
        .is_some_and(|(_, found)| found.eq_ignore_ascii_case(extension))
}

/// Joins a relative path onto a repository directory. Returns `None` when it leaves the root.
fn join(dir: &str, relative: &str) -> Option<String> {
    let mut segments: Vec<&str> = dir
        .split('/')
        .filter(|segment| !segment.is_empty())
        .collect();
    for segment in relative.split('/') {
        match segment {
            "" | "." => {}
            ".." => {
                segments.pop()?;
            }
            segment => segments.push(segment),
        }
    }
    Some(segments.join("/"))
}

/// Where an import leads: the files, how they were found, and any name it imports from them.
struct Resolved {
    files: Vec<String>,
    resolution: Resolution,
    imported_name: Option<String>,
    /// Set for TS and JS imports that take a name from their module.
    origins: Option<Origins>,
}

impl Resolved {
    fn one(file: String, resolution: Resolution) -> Self {
        Self {
            files: vec![file],
            resolution,
            imported_name: None,
            origins: None,
        }
    }

    fn many(files: Vec<&str>, resolution: Resolution) -> Option<Self> {
        (!files.is_empty()).then(|| Self {
            files: files.into_iter().map(str::to_owned).collect(),
            resolution,
            imported_name: None,
            origins: None,
        })
    }

    fn naming(mut self, name: Option<&str>) -> Self {
        self.imported_name = name.map(str::to_owned);
        self
    }
}

fn resolve_import(
    layout: &Layout<'_>,
    declarations: &Declarations,
    language: SourceKind,
    from: &str,
    reference: &Reference,
) -> Option<Resolved> {
    let target = reference.target.as_str();
    let glob = reference.qualifier.as_deref() == Some("*");
    match language {
        SourceKind::Typescript | SourceKind::Tsx | SourceKind::Javascript => {
            ecmascript(layout, from, target)
        }
        SourceKind::Python => python(layout, from, target),
        SourceKind::Rust => rust(layout, from, target),
        SourceKind::Go => go(layout, target),
        SourceKind::Java | SourceKind::Kotlin | SourceKind::Scala => {
            jvm(layout, declarations, target, glob)
        }
        SourceKind::Csharp => namespace_dir(layout, &target.replace('.', "/"), &["cs"]),
        SourceKind::Swift => Resolved::many(
            layout.files_in(&format!("Sources/{target}"), &["swift"]),
            Resolution::Module,
        ),
        SourceKind::C | SourceKind::Cpp => include(layout, from, target),
        SourceKind::Php => php(layout, from, target),
        SourceKind::Ruby => ruby(layout, from, target),
        SourceKind::Lua => lua(layout, target),
        SourceKind::Zig => (target.ends_with(".zig"))
            .then(|| join(parent(from), target))
            .flatten()
            .filter(|path| layout.exists(path))
            .map(|path| Resolved::one(path, Resolution::Path)),
        SourceKind::Elixir => elixir(layout, declarations, target),
        SourceKind::Markdown | SourceKind::Text => None,
    }
}

fn script_candidates(base: &str) -> Vec<String> {
    let stem = [".js", ".jsx", ".mjs", ".cjs"]
        .iter()
        .find_map(|extension| base.strip_suffix(extension))
        .unwrap_or(base);
    let mut candidates = vec![base.to_owned()];
    candidates.extend(
        SCRIPT_EXTENSIONS
            .iter()
            .map(|extension| format!("{stem}{extension}")),
    );
    candidates.extend(
        SCRIPT_EXTENSIONS
            .iter()
            .map(|extension| format!("{base}/index{extension}")),
    );
    candidates
}

fn ecmascript(layout: &Layout<'_>, from: &str, specifier: &str) -> Option<Resolved> {
    if specifier.starts_with('.') {
        let base = join(parent(from), specifier)?;
        return layout
            .first(script_candidates(&base))
            .map(|path| Resolved::one(path, Resolution::Path));
    }
    // `@/` and `~/` are the common bundler aliases for the source root.
    let Some(rest) = specifier
        .strip_prefix("@/")
        .or_else(|| specifier.strip_prefix("~/"))
    else {
        let path = package_file(layout, &layout.packages.target(specifier)?)?;
        return Some(Resolved::one(path, Resolution::Module));
    };
    [layout.packages.nearest_dir(from), Some("")]
        .into_iter()
        .flatten()
        .flat_map(|root| [join(root, "src"), Some(root.to_owned())])
        .flatten()
        .find_map(|root| layout.first(script_candidates(&join(&root, rest)?)))
        .map(|path| Resolved::one(path, Resolution::Module))
}

/// The repository file behind a package's entry: a target that is source, then the source of a
/// build output, then any other target that exists.
fn package_file(layout: &Layout<'_>, target: &PackageTarget<'_>) -> Option<String> {
    let find = |path: &str| layout.first(script_candidates(&join(target.dir, path)?));
    let is_source = |path: &str, file: &str| {
        !file.ends_with(".d.ts")
            && (!is_build_output(path) || has_extension(file, "ts") || has_extension(file, "tsx"))
    };
    let existing: Vec<(&String, String)> = target
        .paths
        .iter()
        .filter_map(|path| Some((path, find(path)?)))
        .collect();
    existing
        .iter()
        .find(|(path, file)| is_source(path, file))
        .map(|(_, file)| file.clone())
        .or_else(|| {
            let mut stems = target.paths.iter().flat_map(|path| source_stems(path));
            stems.find_map(|stem| find(&stem))
        })
        .or_else(|| existing.into_iter().next().map(|(_, file)| file))
}

fn python(layout: &Layout<'_>, from: &str, target: &str) -> Option<Resolved> {
    let dots = target
        .chars()
        .take_while(|character| *character == '.')
        .count();
    let segments: Vec<&str> = target[dots..]
        .split('.')
        .filter(|segment| !segment.is_empty())
        .collect();
    let (bases, resolution, shortest) = if dots > 0 {
        let mut base = parent(from).to_owned();
        for _ in 1..dots {
            if base.is_empty() {
                return None;
            }
            base = parent(&base).to_owned();
        }
        (vec![base], Resolution::Path, 0)
    } else {
        (vec![String::new(), "src".to_owned()], Resolution::Module, 1)
    };
    for length in (shortest..=segments.len()).rev() {
        for base in &bases {
            let module = [base.as_str()]
                .into_iter()
                .chain(segments[..length].iter().copied())
                .filter(|segment| !segment.is_empty())
                .collect::<Vec<_>>()
                .join("/");
            let candidates = if length == 0 {
                vec![join(base, "__init__.py").unwrap_or_default()]
            } else {
                vec![format!("{module}.py"), format!("{module}/__init__.py")]
            };
            if let Some(path) = layout.first(candidates) {
                return Some(
                    Resolved::one(path, resolution).naming(segments[length..].last().copied()),
                );
            }
        }
    }
    None
}

/// The directory of the crate that holds `from`: the nearest ancestor with `lib.rs` or
/// `main.rs`.
fn crate_root<'a>(layout: &Layout<'_>, from: &'a str) -> Option<&'a str> {
    ancestors(from).find(|dir| {
        ["lib.rs", "main.rs"]
            .iter()
            .any(|name| layout.exists(&join(dir, name).unwrap_or_default()))
    })
}

/// Module segments of a file below its crate root, such as `[a, b]` for `a/b.rs` or `a/b/mod.rs`.
fn rust_module_path<'a>(root: &str, from: &'a str) -> Vec<&'a str> {
    let relative = if root.is_empty() {
        from
    } else {
        from.strip_prefix(root)
            .and_then(|rest| rest.strip_prefix('/'))
            .unwrap_or(from)
    };
    let mut segments: Vec<&str> = relative
        .strip_suffix(".rs")
        .unwrap_or(relative)
        .split('/')
        .collect();
    if segments.last() == Some(&"mod")
        || (segments.len() == 1 && matches!(segments[0], "lib" | "main"))
    {
        segments.pop();
    }
    segments
}

/// The file for the longest prefix of `segments` below `root`, and the name after it.
fn rust_module_file(
    layout: &Layout<'_>,
    root: &str,
    segments: &[&str],
    shortest: usize,
) -> Option<Resolved> {
    (shortest..=segments.len()).rev().find_map(|length| {
        let module = segments[..length].join("/");
        let candidates = if module.is_empty() {
            vec![join(root, "lib.rs")?, join(root, "main.rs")?]
        } else {
            vec![
                join(root, &format!("{module}.rs"))?,
                join(root, &format!("{module}/mod.rs"))?,
            ]
        };
        layout.first(candidates).map(|path| {
            Resolved::one(path, Resolution::Module).naming(segments[length..].last().copied())
        })
    })
}

fn rust(layout: &Layout<'_>, from: &str, target: &str) -> Option<Resolved> {
    let root = crate_root(layout, from)?;
    let current = rust_module_path(root, from);
    let mut segments: Vec<&str> = target.split("::").collect();
    let absolute: Vec<&str> = match segments.first().copied()? {
        "crate" => segments.split_off(1),
        "self" => current
            .iter()
            .copied()
            .chain(segments.split_off(1))
            .collect(),
        "super" => {
            let supers = segments
                .iter()
                .take_while(|segment| **segment == "super")
                .count();
            let kept = current.len().checked_sub(supers)?;
            current[..kept]
                .iter()
                .copied()
                .chain(segments.split_off(supers))
                .collect()
        }
        _ => {
            let child: Vec<&str> = current
                .iter()
                .copied()
                .chain(segments.iter().copied())
                .collect();
            return rust_module_file(layout, root, &child, current.len() + 1)
                .or_else(|| rust_module_file(layout, root, &segments, 1));
        }
    };
    rust_module_file(layout, root, &absolute, 0)
}

/// Files of the package directory that ends an import path. Without `go.mod` the module prefix
/// is unknown, so only a directory at that path from the root counts as the package; one that
/// merely ends with it is a name-only guess.
fn go(layout: &Layout<'_>, target: &str) -> Option<Resolved> {
    let segments: Vec<&str> = target.split('/').collect();
    if segments.len() < 2 {
        return None;
    }
    let package_files = |dirs: Vec<&str>| -> Vec<&str> {
        dirs.into_iter()
            .flat_map(|dir| layout.files_in(dir, &["go"]))
            .filter(|path| !path.ends_with("_test.go"))
            .collect()
    };
    (0..segments.len()).find_map(|start| {
        let suffix = segments[start..].join("/");
        let (rooted, nested): (Vec<&str>, Vec<&str>) = layout
            .dirs_ending_with(&suffix)
            .into_iter()
            .partition(|dir| *dir == suffix);
        // A single trailing segment such as `q` matches only a top-level directory.
        let nested = if segments.len() - start > 1 {
            nested
        } else {
            Vec::new()
        };
        Resolved::many(package_files(rooted), Resolution::Module)
            .or_else(|| Resolved::many(package_files(nested), Resolution::Name))
    })
}

/// Files of the directories that end with a namespace path of at least two segments.
fn namespace_dir(layout: &Layout<'_>, path: &str, extensions: &[&str]) -> Option<Resolved> {
    if !path.contains('/') {
        return None;
    }
    let files = layout
        .dirs_ending_with(path)
        .into_iter()
        .flat_map(|dir| layout.files_in(dir, extensions))
        .collect();
    Resolved::many(files, Resolution::Module)
}

fn jvm(
    layout: &Layout<'_>,
    declarations: &Declarations,
    target: &str,
    glob: bool,
) -> Option<Resolved> {
    let segments: Vec<&str> = target.split('.').collect();
    if glob {
        return namespace_dir(layout, &segments.join("/"), JVM_EXTENSIONS);
    }
    for length in (2..=segments.len()).rev() {
        let stem = segments[..length].join("/");
        let files: Vec<&str> = JVM_EXTENSIONS
            .iter()
            .flat_map(|extension| layout.ending_with(&format!("{stem}.{extension}")))
            .collect();
        if let Some(resolved) = Resolved::many(files, Resolution::Module) {
            return Some(resolved.naming(segments[length..].last().copied()));
        }
    }
    // Kotlin and Scala keep top-level declarations in files of any name within the package.
    let (name, package) = segments.split_last()?;
    let files = layout
        .dirs_ending_with(&package.join("/"))
        .into_iter()
        .flat_map(|dir| layout.files_in(dir, JVM_EXTENSIONS))
        .filter(|path| declarations.declares(path, name))
        .collect();
    Resolved::many(files, Resolution::Module).map(|resolved| resolved.naming(Some(name)))
}

/// A header beside the including file, then one at its path from the root or `include/`, and
/// otherwise any file whose path ends with it, as a name-only guess.
fn include(layout: &Layout<'_>, from: &str, target: &str) -> Option<Resolved> {
    let (system, header) = match target.strip_prefix('<') {
        Some(rest) => (true, rest.strip_suffix('>').unwrap_or(rest)),
        None => (false, target),
    };
    if !system && let Some(path) = join(parent(from), header).filter(|path| layout.exists(path)) {
        return Some(Resolved::one(path, Resolution::Path));
    }
    let header = header.trim_start_matches("./");
    layout
        .first([header.to_owned(), format!("include/{header}")])
        .map(|path| Resolved::one(path, Resolution::Module))
        .or_else(|| Resolved::many(layout.ending_with(header), Resolution::Name))
}

/// A path from `from`'s directory, then from the root, then any file ending with it as a
/// name-only guess. PSR-4 maps a namespace prefix to a directory such as `app/` or `src/`, and a
/// namespace found only as a path suffix elsewhere is a name-only guess too.
fn php(layout: &Layout<'_>, from: &str, target: &str) -> Option<Resolved> {
    if target.ends_with(".php") || target.contains('/') {
        // `require __DIR__ . '/x.php'` leaves `/x.php`, relative to the including file.
        let relative = target.trim_start_matches('/');
        if let Some(path) = join(parent(from), relative).filter(|path| layout.exists(path)) {
            return Some(Resolved::one(path, Resolution::Path));
        }
        return layout
            .first([relative.to_owned()])
            .map(|path| Resolved::one(path, Resolution::Module))
            .or_else(|| Resolved::many(layout.ending_with(relative), Resolution::Name));
    }
    let segments: Vec<&str> = target
        .split('\\')
        .filter(|segment| !segment.is_empty())
        .collect();
    let (first, rest) = segments.split_first()?;
    if rest.is_empty() {
        return None;
    }
    let rest = rest.join("/");
    let mut characters = first.chars();
    let lowered: String = characters
        .next()
        .map(|initial| initial.to_ascii_lowercase())
        .into_iter()
        .chain(characters)
        .collect();
    let rooted = [
        format!("{first}/{rest}.php"),
        format!("{lowered}/{rest}.php"),
        format!("src/{rest}.php"),
    ];
    if let Some(path) = layout.first(rooted) {
        return Some(Resolved::one(path, Resolution::Module));
    }
    // Drop leading segments until a file matches, keeping a directory and the file name.
    (0..segments.len().saturating_sub(1)).find_map(|start| {
        Resolved::many(
            layout.ending_with(&format!("{}.php", segments[start..].join("/"))),
            Resolution::Name,
        )
    })
}

fn ruby(layout: &Layout<'_>, from: &str, target: &str) -> Option<Resolved> {
    let with_extension = |path: &str| {
        if path.ends_with(".rb") {
            path.to_owned()
        } else {
            format!("{path}.rb")
        }
    };
    if target.starts_with('.') {
        return join(parent(from), &with_extension(target))
            .filter(|path| layout.exists(path))
            .map(|path| Resolved::one(path, Resolution::Path));
    }
    let file = with_extension(target);
    if let Some(path) = layout.first([format!("lib/{file}"), file.clone()]) {
        return Some(Resolved::one(path, Resolution::Module));
    }
    Resolved::many(layout.ending_with(&file), Resolution::Name)
}

/// A module at its path from the root or Neovim's `lua/` directory, and otherwise any file
/// ending with it as a name-only guess.
fn lua(layout: &Layout<'_>, target: &str) -> Option<Resolved> {
    let module = target.replace('.', "/");
    let files = [format!("{module}.lua"), format!("{module}/init.lua")];
    layout
        .first(
            files
                .iter()
                .flat_map(|file| [file.clone(), format!("lua/{file}")]),
        )
        .map(|path| Resolved::one(path, Resolution::Module))
        .or_else(|| {
            files
                .iter()
                .find_map(|file| Resolved::many(layout.ending_with(file), Resolution::Name))
        })
}

/// `MyApp.HTTPClient` becomes `my_app/http_client`.
fn elixir_path(module: &str) -> String {
    module
        .split('.')
        .map(|segment| {
            let mut snake = String::new();
            let characters: Vec<char> = segment.chars().collect();
            for (index, character) in characters.iter().enumerate() {
                let boundary = index > 0
                    && character.is_uppercase()
                    && (characters[index - 1].is_lowercase()
                        || characters
                            .get(index + 1)
                            .is_some_and(|next| next.is_lowercase()));
                if boundary {
                    snake.push('_');
                }
                snake.extend(character.to_lowercase());
            }
            snake
        })
        .collect::<Vec<_>>()
        .join("/")
}

fn elixir(layout: &Layout<'_>, declarations: &Declarations, target: &str) -> Option<Resolved> {
    let path = elixir_path(target);
    ["ex", "exs"]
        .iter()
        .find_map(|extension| {
            Resolved::many(
                layout.ending_with(&format!("{path}.{extension}")),
                Resolution::Module,
            )
        })
        .or_else(|| Resolved::many(declarations.files(target).collect(), Resolution::Module))
}

fn is_script(language: SourceKind) -> bool {
    matches!(
        language,
        SourceKind::Typescript | SourceKind::Tsx | SourceKind::Javascript
    )
}

/// A name a file declares.
#[derive(Clone, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub(crate) struct Declared {
    pub(crate) path: String,
    pub(crate) name: String,
}

/// Where the name an import takes from a TS or JS module comes from, past any re-exports.
#[derive(Default)]
struct Origins {
    declared: BTreeSet<Declared>,
    /// Modules that a namespace import or export stands for as a whole.
    modules: BTreeSet<String>,
}

/// A module, when it is a repository file, and the name an export takes from it.
type ExportSource<'a> = (Option<String>, &'a str);

/// What TS and JS files export from other modules.
#[derive(Default)]
struct Reexports<'a> {
    /// By file, then exported name.
    named: HashMap<&'a str, HashMap<&'a str, Vec<ExportSource<'a>>>>,
    /// By file, the modules it exports whole with `export *`.
    stars: HashMap<&'a str, Vec<String>>,
}

/// The name an import or re-export takes from its module, and the name it gives it.
fn imported_names(reference: &Reference) -> Option<(&str, &str)> {
    let given = reference
        .qualifier
        .as_deref()
        .or(reference.exported.as_deref())?;
    Some((reference.imported.as_deref().unwrap_or(given), given))
}

impl<'a> Reexports<'a> {
    fn new(layout: &Layout<'_>, references: &'a [(String, Vec<Reference>)]) -> Self {
        let mut reexports = Self::default();
        for (from, reference) in references.iter().flat_map(|(from, found)| {
            found
                .iter()
                .map(move |reference| (from.as_str(), reference))
        }) {
            let Some(exported) = reference.exported.as_deref() else {
                continue;
            };
            let module = ecmascript(layout, from, &reference.target)
                .and_then(|found| found.files.into_iter().next());
            if exported == "*" {
                reexports.stars.entry(from).or_default().extend(module);
            } else if let Some((imported, _)) = imported_names(reference) {
                reexports
                    .named
                    .entry(from)
                    .or_default()
                    .entry(exported)
                    .or_default()
                    .push((module, imported));
            }
        }
        reexports
    }

    /// Follows `imported` from `module` to its declarations. `given` is the importer's own name
    /// for it, which a default export usually shares with its declaration.
    fn origins(
        &self,
        declarations: &Declarations,
        module: &str,
        imported: &str,
        given: &str,
    ) -> Origins {
        let mut origins = Origins::default();
        let mut seen = BTreeSet::new();
        let mut frontier = vec![(module.to_owned(), imported, given)];
        for _ in 0..=MAX_REEXPORTS {
            let mut next = Vec::new();
            for (file, name, given) in frontier {
                if !seen.insert((file.clone(), name)) {
                    continue;
                }
                let named = self
                    .named
                    .get(file.as_str())
                    .and_then(|exports| exports.get(name));
                let own = if name == "default" { given } else { name };
                if name == "*" {
                    origins.modules.insert(file);
                } else if let Some(sources) = named {
                    let given = if name == "default" { given } else { name };
                    next.extend(sources.iter().filter_map(|(module, imported)| {
                        Some((module.clone()?, *imported, given))
                    }));
                } else if declarations.declares(&file, own) {
                    origins.declared.insert(Declared {
                        path: file,
                        name: own.to_owned(),
                    });
                } else if name != "default" {
                    let stars = self.stars.get(file.as_str()).into_iter().flatten();
                    next.extend(stars.map(|module| (module.clone(), name, given)));
                }
            }
            if next.is_empty() {
                break;
            }
            frontier = next;
        }
        origins
    }
}

/// One import that binds a local name, with the module path as written.
struct Binding {
    target: String,
    resolved: Resolved,
}

/// Names an import binds in its file and the files they lead to.
#[derive(Default)]
struct Bindings {
    /// Every import of each name in order, so dotted Python imports that share a root, such as
    /// `import a.b` and `import a.c`, stay distinct.
    named: HashMap<String, Vec<Binding>>,
    globs: Vec<Resolved>,
    /// Names TS and JS files import from modules outside the repository.
    external: BTreeSet<String>,
}

impl Bindings {
    fn add(&mut self, reference: &Reference, resolved: Resolved) {
        match reference.qualifier.as_deref() {
            Some("*") => self.globs.push(resolved),
            Some(name) => self
                .named
                .entry(name.to_owned())
                .or_default()
                .push(Binding {
                    target: reference.target.clone(),
                    resolved,
                }),
            None => {}
        }
    }

    /// The last import of `name`.
    fn of_name(&self, name: &str) -> Option<&Resolved> {
        Some(&self.named.get(name)?.last()?.resolved)
    }

    /// The import of the receiver's first segment whose module path is the longest prefix of
    /// the receiver, so `a.b.f()` follows `import a.b` rather than `import a.c`. Otherwise the
    /// last import of that segment.
    fn of_receiver(&self, head: &str, receiver: &str) -> Option<&Resolved> {
        let bindings = self.named.get(head)?;
        bindings
            .iter()
            .filter(|binding| is_path_prefix(&binding.target, receiver))
            .max_by_key(|binding| binding.target.len())
            .or_else(|| bindings.last())
            .map(|binding| &binding.resolved)
    }
}

fn is_path_prefix(prefix: &str, path: &str) -> bool {
    path.strip_prefix(prefix)
        .is_some_and(|rest| rest.is_empty() || rest.starts_with(['.', ':', '\\']))
}

/// How a call through an import is labelled: an import found only by a path suffix gives no
/// more than a name match.
fn through(resolved: &Resolved) -> Resolution {
    if resolved.resolution.is_structural() {
        Resolution::Imported
    } else {
        Resolution::Name
    }
}

/// The part of a qualifier that an import could bind: its first path segment.
fn qualifier_head(qualifier: &str) -> &str {
    qualifier
        .split(['.', ':', '\\'])
        .next()
        .and_then(|head| head.split("->").next())
        .unwrap_or(qualifier)
}

fn declaring<'a>(files: &'a [String], name: &str, declarations: &Declarations) -> Vec<&'a str> {
    files
        .iter()
        .map(String::as_str)
        .filter(|path| declarations.declares(path, name))
        .collect()
}

/// The files declaring `name`, or every file when none does, since a bound name can be
/// re-exported or default-exported under another name.
fn narrow<'a>(files: &'a [String], name: &str, declarations: &Declarations) -> Vec<&'a str> {
    let declaring = declaring(files, name, declarations);
    if declaring.is_empty() {
        files.iter().map(String::as_str).collect()
    } else {
        declaring
    }
}

/// The files a reference reaches.
struct Targets {
    files: Vec<String>,
    resolution: Resolution,
    count: usize,
    /// The declarations behind an import's name, when the reference follows one. Otherwise the
    /// files declare the reference's own name.
    declared: Option<Vec<Declared>>,
}

impl Targets {
    fn new(files: Vec<&str>, resolution: Resolution) -> Self {
        Self {
            count: files.len(),
            files: files.into_iter().map(str::to_owned).collect(),
            resolution,
            declared: None,
        }
    }

    fn unresolved() -> Self {
        Self::new(Vec::new(), Resolution::Unresolved)
    }

    fn at(declared: BTreeSet<Declared>, resolution: Resolution) -> Self {
        let files: BTreeSet<&str> = declared.iter().map(|found| found.path.as_str()).collect();
        Self {
            declared: Some(declared.iter().cloned().collect()),
            ..Self::new(files.into_iter().collect(), resolution)
        }
    }
}

/// Every other file declaring `name`, narrowed to those that also declare `head` when any do,
/// so `Type::name` prefers files declaring both.
fn by_name(declarations: &Declarations, from: &str, name: &str, head: Option<&str>) -> Targets {
    let mut candidates: Vec<&str> = declarations
        .files(name)
        .filter(|path| *path != from)
        .collect();
    if let Some(head) = head {
        let both: Vec<&str> = candidates
            .iter()
            .copied()
            .filter(|path| declarations.declares(path, head))
            .collect();
        if !both.is_empty() {
            candidates = both;
        }
    }
    if candidates.is_empty() {
        Targets::unresolved()
    } else {
        Targets::new(candidates, Resolution::Name)
    }
}

/// What the references of one write resolve against.
struct Repository<'a> {
    layout: Layout<'a>,
    declarations: &'a Declarations,
    reexports: Reexports<'a>,
}

impl Repository<'_> {
    fn origins(&self, module: &str, imported: &str, given: &str) -> Origins {
        self.reexports
            .origins(self.declarations, module, imported, given)
    }

    fn import(&self, language: SourceKind, from: &str, reference: &Reference) -> Option<Resolved> {
        let mut resolved =
            resolve_import(&self.layout, self.declarations, language, from, reference)?;
        if is_script(language)
            && let (Some(module), Some((imported, given))) =
                (resolved.files.first(), imported_names(reference))
        {
            resolved.origins = Some(self.origins(module, imported, given));
        }
        Some(resolved)
    }

    /// The files behind an imported receiver that declare its member `name`.
    fn members(&self, binding: &Resolved, name: &str) -> BTreeSet<Declared> {
        let in_files = |files: &mut dyn Iterator<Item = &String>| {
            files
                .filter(|path| self.declarations.declares(path, name))
                .map(|path| Declared {
                    path: path.clone(),
                    name: name.to_owned(),
                })
                .collect()
        };
        match &binding.origins {
            Some(origins) if !origins.modules.is_empty() => origins
                .modules
                .iter()
                .flat_map(|module| self.origins(module, name, name).declared)
                .collect(),
            Some(origins) if !origins.declared.is_empty() => {
                in_files(&mut origins.declared.iter().map(|found| &found.path))
            }
            _ => in_files(&mut binding.files.iter()),
        }
    }

    fn name(
        &self,
        language: SourceKind,
        from: &str,
        reference: &Reference,
        bindings: &Bindings,
    ) -> Targets {
        let declarations = self.declarations;
        let name = reference.target.as_str();
        let qualifier = reference
            .qualifier
            .as_deref()
            .filter(|qualifier| !SELF_RECEIVERS.contains(qualifier));
        let Some(qualifier) = qualifier else {
            return self.unqualified(language, from, reference, bindings);
        };
        let head = qualifier_head(qualifier);
        // An imported or module-path receiver ties the call to a file only when that file declares
        // the member. Otherwise the import edge stands alone and the call is matched by name.
        if let Some(binding) = bindings.of_receiver(head, qualifier) {
            let members = self.members(binding, name);
            if members.is_empty() {
                return by_name(declarations, from, name, Some(head));
            }
            return Targets::at(members, through(binding));
        }
        if language == SourceKind::Rust
            && matches!(head, "crate" | "self" | "super")
            && let Some(module) = rust(&self.layout, from, qualifier)
        {
            let members = declaring(&module.files, name, declarations);
            if members.is_empty() {
                return by_name(declarations, from, name, None);
            }
            return Targets::new(members, Resolution::Module);
        }
        if declarations.declares(from, name) && !bindings.external.contains(head) {
            return Targets::new(vec![from], Resolution::Local);
        }
        by_name(declarations, from, name, Some(head))
    }

    /// Resolves a bare name, or a member of the enclosing type.
    fn unqualified(
        &self,
        language: SourceKind,
        from: &str,
        reference: &Reference,
        bindings: &Bindings,
    ) -> Targets {
        let declarations = self.declarations;
        let name = reference.target.as_str();
        // A TS or JS module cannot declare a name it also imports, so a declaration of that name
        // is a member or a nested one that a bare name does not mean.
        let imported = is_script(language)
            && reference.qualifier.is_none()
            && (bindings.named.contains_key(name) || bindings.external.contains(name));
        if !imported && declarations.declares(from, name) {
            return Targets::new(vec![from], Resolution::Local);
        }
        if let Some(binding) = bindings.of_name(name) {
            if let Some(origins) = &binding.origins {
                if !origins.declared.is_empty() {
                    return Targets::at(origins.declared.clone(), through(binding));
                }
                return Targets {
                    declared: Some(Vec::new()),
                    ..Targets::new(
                        binding.files.iter().map(String::as_str).collect(),
                        through(binding),
                    )
                };
            }
            let imported = binding.imported_name.as_deref().unwrap_or(name);
            return Targets::new(
                narrow(&binding.files, imported, declarations),
                through(binding),
            );
        }
        let mut globbed: Vec<(&str, Resolution)> = bindings
            .globs
            .iter()
            .flat_map(|glob| {
                declaring(&glob.files, name, declarations)
                    .into_iter()
                    .map(|path| (path, through(glob)))
            })
            .collect();
        globbed.sort_unstable();
        globbed.dedup_by_key(|(path, _)| *path);
        if let Some(resolution) = globbed.iter().map(|(_, resolution)| *resolution).min() {
            return Targets::new(
                globbed.into_iter().map(|(path, _)| path).collect(),
                resolution,
            );
        }
        by_name(declarations, from, name, None)
    }
}

/// One reference with everything it reaches.
pub(crate) struct Traced<'a> {
    pub(crate) from: &'a str,
    pub(crate) reference: &'a Reference,
    /// At most [`MAX_TARGETS`] files.
    files: Vec<String>,
    pub(crate) resolution: Resolution,
    candidates: usize,
    /// The declarations it names. An import through a barrel names the original declaration,
    /// while its file is the barrel. A path here need not declare the name.
    pub(crate) declared: Vec<Declared>,
}

impl<'a> Traced<'a> {
    fn new(from: &'a str, reference: &'a Reference, targets: Targets) -> Self {
        let Targets {
            mut files,
            resolution,
            count,
            declared,
        } = targets;
        files.truncate(MAX_TARGETS);
        let name = match reference.kind {
            EdgeKind::Import => reference.qualifier.as_deref(),
            EdgeKind::Call | EdgeKind::Inherits => Some(reference.target.as_str()),
        };
        let declared = declared.unwrap_or_else(|| {
            let named = |name: &str| {
                let files = files.iter();
                files
                    .map(|path| Declared {
                        path: path.clone(),
                        name: name.to_owned(),
                    })
                    .collect()
            };
            name.map(named).unwrap_or_default()
        });
        Self {
            from,
            reference,
            resolution: if files.is_empty() {
                Resolution::Unresolved
            } else {
                resolution
            },
            files,
            candidates: count,
            declared,
        }
    }

    fn into_edges(self) -> impl Iterator<Item = Edge> {
        let candidates = u32::try_from(self.candidates).unwrap_or(u32::MAX);
        let targets: Vec<Option<String>> = if self.files.is_empty() {
            vec![None]
        } else {
            self.files.into_iter().map(Some).collect()
        };
        targets.into_iter().map(move |to_path| Edge {
            from_path: self.from.to_owned(),
            reference: self.reference.clone(),
            to_path,
            resolution: self.resolution,
            candidates,
        })
    }
}

/// Resolves each file's references against the repository's files, packages and declarations.
/// Imports resolve first so calls and inheritance can follow the names they bind.
pub(crate) fn trace<'a>(
    files: &BTreeSet<String>,
    packages: &Packages,
    declarations: &Declarations,
    references: &'a [(String, Vec<Reference>)],
) -> Vec<Traced<'a>> {
    let layout = Layout::new(files, packages);
    let repository = Repository {
        reexports: Reexports::new(&layout, references),
        layout,
        declarations,
    };
    let mut traced = Vec::new();
    for (from, file_references) in references {
        let Some(language) = SourceKind::for_path(Path::new(from)) else {
            continue;
        };
        let (imports, names): (Vec<_>, Vec<_>) = file_references
            .iter()
            .partition(|reference| reference.kind == EdgeKind::Import);
        let mut bindings = Bindings::default();
        for reference in imports {
            let targets = match repository.import(language, from, reference) {
                Some(resolved) => {
                    let files = resolved.files.iter().map(String::as_str).collect();
                    let targets = Targets {
                        declared: resolved
                            .origins
                            .as_ref()
                            .map(|origins| origins.declared.iter().cloned().collect()),
                        ..Targets::new(files, resolved.resolution)
                    };
                    bindings.add(reference, resolved);
                    targets
                }
                None => {
                    if is_script(language) {
                        bindings.external.extend(reference.qualifier.clone());
                    }
                    Targets::unresolved()
                }
            };
            traced.push(Traced::new(from, reference, targets));
        }
        traced.extend(names.into_iter().map(|reference| {
            let targets = repository.name(language, from, reference, &bindings);
            Traced::new(from, reference, targets)
        }));
    }
    traced
}

/// The edges to store for `references`, one per file each reaches.
pub(crate) fn resolve(
    files: &BTreeSet<String>,
    packages: &Packages,
    declarations: &Declarations,
    references: &[(String, Vec<Reference>)],
) -> Vec<Edge> {
    trace(files, packages, declarations, references)
        .into_iter()
        .flat_map(Traced::into_edges)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn import(target: &str, binding: Option<&str>) -> Reference {
        Reference {
            kind: EdgeKind::Import,
            from_symbol: None,
            line: 1,
            target: target.into(),
            qualifier: binding.map(str::to_owned),
            imported: None,
            exported: None,
        }
    }

    fn call(target: &str, qualifier: Option<&str>) -> Reference {
        Reference {
            kind: EdgeKind::Call,
            from_symbol: Some("caller".into()),
            line: 2,
            target: target.into(),
            qualifier: qualifier.map(str::to_owned),
            imported: None,
            exported: None,
        }
    }

    fn files(paths: &[&str]) -> BTreeSet<String> {
        paths.iter().map(|path| (*path).to_owned()).collect()
    }

    /// Resolves one file's references and returns `(target, to_path, resolution)` triples.
    fn resolved(
        paths: &[&str],
        declared: &[(&str, &str)],
        from: &str,
        references: Vec<Reference>,
    ) -> Vec<(String, Option<String>, Resolution)> {
        let declarations = Declarations::new(
            declared
                .iter()
                .map(|(path, name)| ((*path).to_owned(), (*name).to_owned())),
        );
        resolve(
            &files(paths),
            &Packages::default(),
            &declarations,
            &[(from.to_owned(), references)],
        )
        .into_iter()
        .map(|edge| (edge.reference.target, edge.to_path, edge.resolution))
        .collect()
    }

    fn one(
        paths: &[&str],
        from: &str,
        target: &str,
        binding: Option<&str>,
    ) -> (Option<String>, Resolution) {
        let edges = resolved(paths, &[], from, vec![import(target, binding)]);
        assert_eq!(edges.len(), 1, "{edges:?}");
        let (_, path, resolution) = edges.into_iter().next().unwrap();
        (path, resolution)
    }

    fn found(path: &str, resolution: Resolution) -> (Option<String>, Resolution) {
        (Some(path.to_owned()), resolution)
    }

    /// Resolves an import of each specifier from `from` against the given manifests.
    fn through_packages(
        paths: &[&str],
        manifests: &[(&str, &str)],
        from: &str,
        specifiers: &[&str],
    ) -> Vec<Option<String>> {
        let references = specifiers
            .iter()
            .map(|specifier| import(specifier, Some("name")))
            .collect();
        resolve(
            &files(paths),
            &Packages::new(manifests.iter().copied()),
            &Declarations::default(),
            &[(from.to_owned(), references)],
        )
        .into_iter()
        .map(|edge| {
            assert_eq!(edge.resolution.is_structural(), edge.to_path.is_some());
            edge.to_path
        })
        .collect()
    }

    fn paths(found: &[Option<&str>]) -> Vec<Option<String>> {
        found.iter().map(|path| path.map(str::to_owned)).collect()
    }

    const MISSING: (Option<String>, Resolution) = (None, Resolution::Unresolved);

    #[test]
    fn resolves_script_paths_extensions_and_index_files() {
        let paths = ["src/a.ts", "src/lib/index.tsx", "src/c.ts", "web/d.js"];
        assert_eq!(
            one(&paths, "src/b.ts", "./a", None),
            found("src/a.ts", Resolution::Path)
        );
        assert_eq!(
            one(&paths, "src/b.ts", "./c.js", None),
            found("src/c.ts", Resolution::Path)
        );
        assert_eq!(
            one(&paths, "src/b.ts", "./lib", None),
            found("src/lib/index.tsx", Resolution::Path)
        );
        assert_eq!(
            one(&paths, "src/x/b.ts", "../../web/d.js", None),
            found("web/d.js", Resolution::Path)
        );
        assert_eq!(
            one(&paths, "src/b.ts", "@/a", None),
            found("src/a.ts", Resolution::Module)
        );
        assert_eq!(one(&paths, "src/b.ts", "react", None), MISSING);
        assert_eq!(one(&paths, "a.ts", "../../escape", None), MISSING);
    }

    #[test]
    fn resolves_workspace_packages_through_their_manifests() {
        let files = [
            "app/src/main.ts",
            "kit/src/index.ts",
            "kit/src/icons/star.tsx",
            "kit/src/icons/deep/moon.ts",
            "kit/src/private.ts",
            "kit/src/theme.ts",
            "bare/index.js",
            "bare/util.js",
            "nested/src/index.ts",
            "legacy/lib/main.js",
            "legacy/src/main.ts",
            "typed/index.d.ts",
            "typed/src/index.ts",
            "bundled/src/other.ts",
            "twin-a/index.ts",
            "twin-b/index.ts",
        ];
        let manifests = [
            (
                "kit/package.json",
                r#"{"name": "@fixture/kit", "main": "./src/private.ts", "exports": {
                    ".": {"types": "./dist/index.d.ts", "import": {"default": "./dist/index.mjs"}},
                    "./theme": {"types": "./src/theme.ts", "default": "./dist/theme.js"},
                    "./icons/*": "./dist/esm/icons/*.js",
                    "./icons/deep/*": ["./missing/*.js", "./src/icons/deep/*.ts"],
                    "./private": null
                }}"#,
            ),
            ("bare/package.json", r#"{"name": "bare"}"#),
            ("nested/package.json", r#"{"name": "@fixture/nested"}"#),
            (
                "legacy/package.json",
                r#"{"name": "legacy", "main": "lib/main.js"}"#,
            ),
            (
                "typed/package.json",
                r#"{"name": "typed", "main": "dist/index.js", "types": "index.d.ts"}"#,
            ),
            (
                "bundled/package.json",
                r#"{"name": "bundled", "main": "dist/bundle.js"}"#,
            ),
            ("twin-a/package.json", r#"{"name": "twin"}"#),
            ("twin-b/package.json", r#"{"name": "twin"}"#),
            ("broken/package.json", "{\"name\": "),
        ];
        for (specifier, expected) in [
            ("@fixture/kit", Some("kit/src/index.ts")),
            ("@fixture/kit/theme", Some("kit/src/theme.ts")),
            ("@fixture/kit/icons/star", Some("kit/src/icons/star.tsx")),
            (
                "@fixture/kit/icons/deep/moon",
                Some("kit/src/icons/deep/moon.ts"),
            ),
            ("@fixture/kit/private", None),
            ("@fixture/kit/src/private", None),
            ("bare", Some("bare/index.js")),
            ("bare/util", Some("bare/util.js")),
            ("@fixture/nested", Some("nested/src/index.ts")),
            ("legacy", Some("legacy/src/main.ts")),
            ("typed", Some("typed/src/index.ts")),
            ("bundled", None),
            ("twin", None),
            ("third-party", None),
            ("@fixture", None),
        ] {
            assert_eq!(
                through_packages(&files, &manifests, "app/src/main.ts", &[specifier]),
                paths(&[expected]),
                "{specifier}"
            );
        }
    }

    #[test]
    fn resolves_source_aliases_from_the_nearest_package() {
        let files = ["app/src/a.ts", "app/b.ts", "src/a.ts", "src/root.ts"];
        let manifests = [("app/package.json", "{}"), ("package.json", "{}")];
        assert_eq!(
            through_packages(
                &files,
                &manifests,
                "app/src/deep/main.ts",
                &["@/a", "~/b", "@/root"]
            ),
            paths(&[Some("app/src/a.ts"), Some("app/b.ts"), Some("src/root.ts")])
        );
    }

    fn reexport(target: &str, imported: Option<&str>, exported: &str) -> Reference {
        Reference {
            imported: imported.map(str::to_owned),
            exported: Some(exported.into()),
            ..import(target, None)
        }
    }

    fn import_as(target: &str, imported: &str, binding: &str) -> Reference {
        Reference {
            imported: Some(imported.into()),
            ..import(target, Some(binding))
        }
    }

    /// The declarations the calls in `main.ts` reach, as `path name`.
    fn reached(declared: &[(&str, &str)], references: &[(&str, Vec<Reference>)]) -> Vec<String> {
        let declarations = Declarations::new(
            declared
                .iter()
                .map(|(path, name)| ((*path).to_owned(), (*name).to_owned())),
        );
        let references: Vec<_> = references
            .iter()
            .map(|(path, found)| ((*path).to_owned(), found.clone()))
            .collect();
        let files = references
            .iter()
            .map(|(path, _)| path.clone())
            .chain(declared.iter().map(|(path, _)| (*path).to_owned()))
            .collect();
        trace(&files, &Packages::default(), &declarations, &references)
            .into_iter()
            .filter(|found| found.from == "main.ts" && found.reference.kind == EdgeKind::Call)
            .map(|found| {
                assert_eq!(found.resolution, Resolution::Imported);
                let declared: Vec<_> = found
                    .declared
                    .iter()
                    .map(|found| format!("{} {}", found.path, found.name))
                    .collect();
                declared.join(", ")
            })
            .collect()
    }

    #[test]
    fn follows_reexports_to_the_declaring_file() {
        let passed_on = Reference {
            exported: Some("handed".into()),
            ..import("./deep", Some("deep"))
        };
        let references = [
            (
                "main.ts",
                vec![
                    import("./barrel", Some("deep")),
                    import("./barrel", Some("renamed")),
                    import("./barrel", Some("handed")),
                    import("./barrel", Some("Panel")),
                    import("./barrel", Some("whole")),
                    import("./barrel", Some("absent")),
                    import_as("./barrel", "*", "all"),
                    import_as("./deep", "deep", "alias"),
                    call("deep", None),
                    call("renamed", None),
                    call("handed", None),
                    call("Panel", None),
                    call("deep", Some("whole")),
                    call("absent", None),
                    call("renamed", Some("all")),
                    call("alias", None),
                ],
            ),
            (
                "barrel.ts",
                vec![
                    reexport("./middle", Some("*"), "*"),
                    reexport("./deep", Some("deep"), "renamed"),
                    reexport("./panel", Some("default"), "Panel"),
                    reexport("./deep", Some("*"), "whole"),
                    passed_on,
                ],
            ),
            (
                "middle.ts",
                vec![
                    reexport("./deep", Some("*"), "*"),
                    reexport("./barrel", Some("*"), "*"),
                ],
            ),
        ];
        let declared = [
            ("deep.ts", "deep"),
            ("panel.ts", "Panel"),
            ("unrelated.ts", "absent"),
        ];
        assert_eq!(
            reached(&declared, &references),
            [
                "deep.ts deep",
                "deep.ts deep",
                "deep.ts deep",
                "panel.ts Panel",
                "deep.ts deep",
                "",
                "deep.ts deep",
                "deep.ts deep",
            ]
        );
    }

    #[test]
    fn an_import_wins_over_a_member_of_the_same_name() {
        let edges = resolved(
            &["main.ts", "store.ts"],
            &[
                ("main.ts", "save"),
                ("main.ts", "format"),
                ("store.ts", "save"),
            ],
            "main.ts",
            vec![
                import("./store", Some("save")),
                import("third-party", Some("format")),
                call("save", None),
                call("save", Some("this")),
                call("format", None),
            ],
        );
        assert_eq!(
            edges[2..],
            [
                ("save".into(), Some("store.ts".into()), Resolution::Imported),
                ("save".into(), Some("main.ts".into()), Resolution::Local),
                ("format".into(), None, Resolution::Unresolved),
            ]
        );
    }

    #[test]
    fn resolves_python_packages_and_relative_imports() {
        let paths = [
            "pkg/__init__.py",
            "pkg/util.py",
            "pkg/sub/mod.py",
            "src/app/core.py",
        ];
        assert_eq!(
            one(&paths, "main.py", "pkg.util", Some("pkg")),
            found("pkg/util.py", Resolution::Module)
        );
        assert_eq!(
            one(&paths, "main.py", "pkg.util.helper", Some("helper")),
            found("pkg/util.py", Resolution::Module)
        );
        assert_eq!(
            one(&paths, "main.py", "pkg", Some("pkg")),
            found("pkg/__init__.py", Resolution::Module)
        );
        assert_eq!(
            one(&paths, "main.py", "app.core", Some("core")),
            found("src/app/core.py", Resolution::Module)
        );
        assert_eq!(
            one(&paths, "pkg/sub/mod.py", "..util.x", Some("x")),
            found("pkg/util.py", Resolution::Path)
        );
        assert_eq!(
            one(&paths, "pkg/sub/mod.py", "..", Some("pkg")),
            found("pkg/__init__.py", Resolution::Path)
        );
        assert_eq!(one(&paths, "main.py", "os.path", Some("os")), MISSING);
    }

    #[test]
    fn resolves_rust_modules_from_the_crate_root() {
        let paths = [
            "Cargo.toml",
            "src/main.rs",
            "src/graph.rs",
            "src/graph/resolve.rs",
            "src/storage/mod.rs",
            "src/storage/state.rs",
        ];
        assert_eq!(
            one(&paths, "src/main.rs", "self::graph", Some("graph")),
            found("src/graph.rs", Resolution::Module)
        );
        assert_eq!(
            one(&paths, "src/graph.rs", "self::resolve", Some("resolve")),
            found("src/graph/resolve.rs", Resolution::Module)
        );
        assert_eq!(
            one(
                &paths,
                "src/graph/resolve.rs",
                "crate::storage::state::Thing",
                Some("Thing")
            ),
            found("src/storage/state.rs", Resolution::Module)
        );
        assert_eq!(
            one(
                &paths,
                "src/storage/state.rs",
                "super::Target",
                Some("Target")
            ),
            found("src/storage/mod.rs", Resolution::Module)
        );
        assert_eq!(
            one(
                &paths,
                "src/graph/resolve.rs",
                "super::super::storage",
                Some("storage")
            ),
            found("src/storage/mod.rs", Resolution::Module)
        );
        assert_eq!(
            one(&paths, "src/graph.rs", "resolve::resolve", Some("resolve")),
            found("src/graph/resolve.rs", Resolution::Module)
        );
        assert_eq!(one(&paths, "src/graph.rs", "std::io", Some("io")), MISSING);
    }

    #[test]
    fn resolves_go_packages_to_every_file_in_the_package() {
        let paths = [
            "cmd/main.go",
            "pkg/q/a.go",
            "pkg/q/b.go",
            "pkg/q/a_test.go",
            "q/top.go",
        ];
        let edges = resolved(
            &paths,
            &[],
            "cmd/main.go",
            vec![import("example.com/m/pkg/q", Some("q"))],
        );
        let targets: Vec<_> = edges
            .iter()
            .map(|(_, path, _)| path.as_deref().unwrap())
            .collect();
        assert_eq!(targets, ["pkg/q/a.go", "pkg/q/b.go"]);
        assert_eq!(one(&paths, "cmd/main.go", "fmt", Some("fmt")), MISSING);
        assert_eq!(
            one(&paths, "cmd/main.go", "myapp/q", Some("q")),
            found("q/top.go", Resolution::Module)
        );
    }

    #[test]
    fn resolves_jvm_c_php_ruby_lua_zig_and_elixir_conventions() {
        let paths = [
            "src/main/java/a/c/D.java",
            "src/main/kotlin/a/k/Util.kt",
            "include/net/socket.h",
            "src/socket.c",
            "app/Models/User.php",
            "lib/helpers.php",
            "lib/a/b.rb",
            "app/c.rb",
            "lua/a/b.lua",
            "src/a.zig",
            "lib/my_app/http_client.ex",
        ];
        assert_eq!(
            one(&paths, "X.java", "a.c.D", Some("D")),
            found("src/main/java/a/c/D.java", Resolution::Module)
        );
        let edges = resolved(
            &paths,
            &[("src/main/kotlin/a/k/Util.kt", "helper")],
            "Main.kt",
            vec![import("a.k.helper", Some("helper"))],
        );
        assert_eq!(edges[0].1.as_deref(), Some("src/main/kotlin/a/k/Util.kt"));
        assert_eq!(
            one(&paths, "src/socket.c", "net/socket.h", None),
            found("include/net/socket.h", Resolution::Module)
        );
        assert_eq!(one(&paths, "src/main.c", "<stdio.h>", None), MISSING);
        assert_eq!(
            one(&paths, "index.php", "App\\Models\\User", Some("User")),
            found("app/Models/User.php", Resolution::Module)
        );
        assert_eq!(
            one(&paths, "lib/index.php", "/helpers.php", None),
            found("lib/helpers.php", Resolution::Path)
        );
        assert_eq!(
            one(&paths, "bin/run.rb", "a/b", None),
            found("lib/a/b.rb", Resolution::Module)
        );
        assert_eq!(
            one(&paths, "app/d.rb", "./c", None),
            found("app/c.rb", Resolution::Path)
        );
        assert_eq!(
            one(&paths, "init.lua", "a.b", Some("b")),
            found("lua/a/b.lua", Resolution::Module)
        );
        assert_eq!(
            one(&paths, "src/main.zig", "a.zig", Some("a")),
            found("src/a.zig", Resolution::Path)
        );
        assert_eq!(one(&paths, "src/main.zig", "std", Some("std")), MISSING);
        assert_eq!(
            one(&paths, "lib/x.ex", "MyApp.HTTPClient", Some("HTTPClient")),
            found("lib/my_app/http_client.ex", Resolution::Module)
        );
    }

    #[test]
    fn labels_calls_by_how_their_target_was_found() {
        let paths = ["src/a.ts", "src/b.ts", "src/c.ts", "src/d.ts"];
        let declared = [
            ("src/a.ts", "local"),
            ("src/b.ts", "helper"),
            ("src/c.ts", "shared"),
            ("src/d.ts", "shared"),
            ("src/b.ts", "Widget"),
            ("src/c.ts", "render"),
            ("src/b.ts", "render"),
        ];
        let edges = resolved(
            &paths,
            &declared,
            "src/a.ts",
            vec![
                import("./b", Some("helper")),
                import("./b", Some("ns")),
                call("local", None),
                call("helper", None),
                call("anything", Some("ns")),
                call("helper", Some("ns")),
                call("shared", None),
                call("render", Some("Widget")),
                call("missing", None),
                call("local", Some("this")),
            ],
        );
        let calls: Vec<_> = edges
            .iter()
            .skip(2)
            .map(|(target, path, resolution)| (target.as_str(), path.as_deref(), *resolution))
            .collect();
        assert_eq!(
            calls,
            [
                ("local", Some("src/a.ts"), Resolution::Local),
                ("helper", Some("src/b.ts"), Resolution::Imported),
                ("anything", None, Resolution::Unresolved),
                ("helper", Some("src/b.ts"), Resolution::Imported),
                ("shared", Some("src/c.ts"), Resolution::Name),
                ("shared", Some("src/d.ts"), Resolution::Name),
                ("render", Some("src/b.ts"), Resolution::Name),
                ("missing", None, Resolution::Unresolved),
                ("local", Some("src/a.ts"), Resolution::Local),
            ]
        );
    }

    #[test]
    fn follows_go_package_and_rust_path_qualifiers_to_the_declaring_file() {
        let paths = ["cmd/main.go", "pkg/q/a.go", "pkg/q/b.go"];
        let edges = resolved(
            &paths,
            &[("pkg/q/b.go", "Run")],
            "cmd/main.go",
            vec![
                import("example.com/m/pkg/q", Some("q")),
                call("Run", Some("q")),
            ],
        );
        assert_eq!(
            edges[2],
            (
                "Run".into(),
                Some("pkg/q/b.go".into()),
                Resolution::Imported
            )
        );

        let paths = ["src/lib.rs", "src/store.rs"];
        let edges = resolved(
            &paths,
            &[("src/store.rs", "write")],
            "src/lib.rs",
            vec![call("write", Some("crate::store"))],
        );
        assert_eq!(
            edges[0],
            (
                "write".into(),
                Some("src/store.rs".into()),
                Resolution::Module
            )
        );
    }

    #[test]
    fn follows_the_python_import_that_spells_the_receiver() {
        let paths = ["a/__init__.py", "a/b.py", "a/c.py", "main.py", "x.py"];
        let declared = [("a/b.py", "f"), ("a/c.py", "f"), ("a/c.py", "g")];
        let edges = resolved(
            &paths,
            &declared,
            "main.py",
            vec![
                import("a.b", Some("a")),
                import("a.c", Some("a")),
                call("f", Some("a.b")),
                call("f", Some("a.c")),
                call("g", Some("a.b")),
            ],
        );
        assert_eq!(
            edges[2..],
            [
                ("f".into(), Some("a/b.py".into()), Resolution::Imported),
                ("f".into(), Some("a/c.py".into()), Resolution::Imported),
                ("g".into(), Some("a/c.py".into()), Resolution::Name),
            ]
        );
        assert_eq!(one(&paths, "main.py", "..x", Some("x")), MISSING);
        assert_eq!(
            one(&paths, "a/b.py", "..x", Some("x")),
            found("x.py", Resolution::Path)
        );
    }

    #[test]
    fn labels_imports_found_only_by_a_path_suffix_as_name_matches() {
        let paths = [
            "include/net/socket.h",
            "src/main.c",
            "lib/a/b.rb",
            "lua/a/b.lua",
            "third/x/q/z.go",
            "app/Models/User.php",
            "lib/helpers.php",
        ];
        assert_eq!(
            one(&paths, "src/main.c", "net/socket.h", None),
            found("include/net/socket.h", Resolution::Module)
        );
        assert_eq!(
            one(&paths, "src/main.c", "socket.h", None),
            found("include/net/socket.h", Resolution::Name)
        );
        assert_eq!(
            one(&paths, "bin/run.rb", "b", None),
            found("lib/a/b.rb", Resolution::Name)
        );
        assert_eq!(
            one(&paths, "init.lua", "b", Some("b")),
            found("lua/a/b.lua", Resolution::Name)
        );
        assert_eq!(
            one(&paths, "index.php", "Models\\User", Some("User")),
            found("app/Models/User.php", Resolution::Name)
        );
        assert_eq!(
            one(&paths, "bin/run.php", "helpers.php", None),
            found("lib/helpers.php", Resolution::Name)
        );
        let edges = resolved(
            &paths,
            &[("third/x/q/z.go", "Run")],
            "cmd/main.go",
            vec![
                import("example.com/m/x/q", Some("q")),
                call("Run", Some("q")),
            ],
        );
        assert_eq!(
            edges,
            [
                (
                    "example.com/m/x/q".into(),
                    Some("third/x/q/z.go".into()),
                    Resolution::Name
                ),
                (
                    "Run".into(),
                    Some("third/x/q/z.go".into()),
                    Resolution::Name
                ),
            ]
        );
    }

    #[test]
    fn caps_ambiguous_names_but_keeps_their_count() {
        let paths: Vec<String> = (0..20).map(|index| format!("f{index}.py")).collect();
        let declared: Vec<(String, String)> = paths
            .iter()
            .map(|path| (path.clone(), "get".to_owned()))
            .collect();
        let declarations = Declarations::new(declared);
        let edges = resolve(
            &paths.iter().cloned().collect(),
            &Packages::default(),
            &declarations,
            &[("main.py".to_owned(), vec![call("get", None)])],
        );
        assert_eq!(edges.len(), MAX_TARGETS);
        assert!(
            edges
                .iter()
                .all(|edge| edge.candidates == 20 && edge.resolution == Resolution::Name)
        );
    }
}
