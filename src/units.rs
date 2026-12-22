//! Source code as units that together cover each file once: its outermost declarations, its test
//! cases, and the code between them as one unit. A caller that audits code can track each unit by its content.

use std::collections::{BTreeSet, HashMap};
use std::error::Error;
use std::ops::Range;
use std::path::Path;

use crate::chunks;
use crate::graph;
pub use crate::graph::Packages;
use crate::source::{SourceKind, sha256_hex};
use crate::walker::ScanRoot;

/// The kind of the unit that holds a file's code outside its declarations.
pub const FILE_KIND: &str = "file";

/// The kind of a JavaScript or TypeScript test case, named by its title after those of the groups
/// around it. Tests in other languages are declarations with their own kinds.
pub const TEST_KIND: &str = "test";

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Unit {
    /// Empty for the [`FILE_KIND`] unit.
    pub name: String,
    pub kind: String,
    /// Position among the file's units of the same name and kind, such as overloads.
    pub ordinal: usize,
    /// One-based inclusive line ranges. Only the [`FILE_KIND`] unit can have several.
    pub lines: Vec<(usize, usize)>,
    /// SHA-256 of the unit's text. It does not change when the unit moves within its file.
    pub sha256: String,
}

/// One file's units, with what [`relations`] needs to link them to other files' units.
#[derive(Clone, Debug)]
pub struct FileUnits {
    pub units: Vec<Unit>,
    /// Every declared name, including nested ones such as methods, and the unit holding it.
    declared: Vec<(String, usize)>,
    references: Vec<graph::Reference>,
}

impl FileUnits {
    /// The modules the file imports, as its source names them. A module can come up repeatedly.
    pub fn imports(&self) -> impl Iterator<Item = &str> {
        self.references
            .iter()
            .filter(|reference| reference.kind == graph::EdgeKind::Import)
            .map(|reference| reference.target.as_str())
    }
}

/// Splits one file into units. Returns `None` for documentation and files without a grammar.
pub fn in_source(path: &Path, source: &str) -> Result<Option<FileUnits>, Box<dyn Error>> {
    if !supports(path) {
        return Ok(None);
    }
    // A budget nothing exceeds keeps every declaration whole.
    let report = chunks::extract_file(path, source, usize::MAX, |_, _| Ok(0))?;
    let cases = chunks::test_cases::extract(path, source)?;
    let mut parts: Vec<_> = report
        .chunks
        .iter()
        .filter_map(|chunk| {
            Some(Part {
                name: chunk.symbol()?.to_owned(),
                kind: chunk.kind_label(),
                bytes: chunk.start_byte..chunk.end_byte,
                lines: (chunk.start_line, chunk.end_line),
                is_declaration: true,
            })
        })
        .chain(cases.iter().map(|case| Part {
            name: case.name.clone(),
            kind: TEST_KIND.into(),
            bytes: case.bytes.clone(),
            lines: case.lines,
            is_declaration: false,
        }))
        .collect();
    parts.sort_by_key(|part| (part.bytes.start, std::cmp::Reverse(part.bytes.end)));

    let mut units = Vec::new();
    let mut declared = Vec::new();
    let mut ordinals: HashMap<(String, String), usize> = HashMap::new();
    let mut gaps: Vec<Range<usize>> = Vec::new();
    let mut covered = 0;
    for part in parts {
        let is_nested = part.bytes.start < covered;
        if part.is_declaration {
            declared.push((part.name.clone(), units.len() - usize::from(is_nested)));
        }
        if is_nested {
            continue;
        }
        gaps.push(covered..part.bytes.start);
        covered = part.bytes.end;
        let next = ordinals
            .entry((part.name.clone(), part.kind.clone()))
            .or_default();
        units.push(Unit {
            name: part.name,
            kind: part.kind,
            ordinal: *next,
            lines: vec![part.lines],
            sha256: sha256_hex(&source.as_bytes()[part.bytes]),
        });
        *next += 1;
    }
    gaps.push(covered..source.len());
    units.extend(between(source, gaps));
    Ok(Some(FileUnits {
        units,
        declared,
        references: report
            .references
            .into_iter()
            .chain(cases.into_iter().flat_map(|case| case.references))
            .collect(),
    }))
}

/// A declaration or test case, before it is known to be outermost.
struct Part {
    name: String,
    kind: String,
    bytes: Range<usize>,
    lines: (usize, usize),
    is_declaration: bool,
}

/// A unit's position among the files given to [`relations`].
#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub struct UnitIndex {
    pub file: usize,
    pub unit: usize,
}

/// `from` calls, inherits from or imports something that `to` declares.
#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub struct Relation {
    pub from: UnitIndex,
    pub to: UnitIndex,
}

/// Links units of `files`, given with their repository-relative paths, that refer to each other.
///
/// It resolves names as the index's graph does and leaves out links that rest only on a shared
/// name. Resolution has no type information, so a missing relation does not prove independence.
/// `packages` lets TypeScript and JavaScript imports by package name resolve. An empty one leaves
/// them out.
pub fn relations(files: &[(&str, &FileUnits)], packages: &Packages) -> Vec<Relation> {
    let paths = files.iter().map(|(path, _)| (*path).to_owned()).collect();
    let declarations = graph::Declarations::new(files.iter().flat_map(|(path, file)| {
        let names = file.declared.iter();
        names.map(|(name, _)| ((*path).to_owned(), name.clone()))
    }));
    let references: Vec<_> = files
        .iter()
        .map(|(path, file)| ((*path).to_owned(), file.references.clone()))
        .collect();
    let by_path: HashMap<&str, usize> = files
        .iter()
        .enumerate()
        .map(|(index, (path, _))| (*path, index))
        .collect();
    let declaring: Vec<HashMap<&str, Vec<usize>>> = files
        .iter()
        .map(|(_, file)| {
            let mut units: HashMap<&str, Vec<usize>> = HashMap::new();
            for (name, unit) in &file.declared {
                units.entry(name).or_default().push(*unit);
            }
            units
        })
        .collect();

    let mut relations = BTreeSet::new();
    for traced in graph::trace(&paths, packages, &declarations, &references) {
        let from_file = by_path[traced.from];
        let line = traced.reference.line as usize;
        let (true, Some(unit)) = (
            traced.resolution.is_structural(),
            unit_at(&files[from_file].1.units, line),
        ) else {
            continue;
        };
        let from = UnitIndex {
            file: from_file,
            unit,
        };
        relations.extend(
            traced
                .declared
                .iter()
                .filter_map(|declared| {
                    let file = *by_path.get(declared.path.as_str())?;
                    Some((file, declaring[file].get(declared.name.as_str())?))
                })
                .flat_map(|(file, units)| units.iter().map(move |&unit| UnitIndex { file, unit }))
                .filter(|to| *to != from)
                .map(|to| Relation { from, to }),
        );
    }
    relations.into_iter().collect()
}

fn unit_at(units: &[Unit], line: usize) -> Option<usize> {
    units.iter().position(|unit| {
        let mut ranges = unit.lines.iter();
        ranges.any(|&(start, end)| (start..=end).contains(&line))
    })
}

fn between(source: &str, gaps: Vec<Range<usize>>) -> Option<Unit> {
    let newlines: Vec<_> = source.match_indices('\n').map(|(byte, _)| byte).collect();
    let line_of = |byte: usize| newlines.partition_point(|&newline| newline < byte) + 1;
    let (lines, texts): (Vec<_>, Vec<_>) = gaps
        .into_iter()
        .filter_map(|gap| {
            let text = &source[gap.clone()];
            let trimmed = text.trim();
            // A lone separator, such as the semicolon after a declaration, is not code to track.
            trimmed.chars().any(char::is_alphanumeric).then(|| {
                let start = gap.start + (text.len() - text.trim_start().len());
                let end = start + trimmed.len();
                ((line_of(start), line_of(end)), trimmed)
            })
        })
        .unzip();
    (!lines.is_empty()).then(|| Unit {
        name: String::new(),
        kind: FILE_KIND.into(),
        ordinal: 0,
        lines,
        sha256: sha256_hex(texts.join("\n").as_bytes()),
    })
}

/// Reads the packages of the repository at `root` from its eligible `package.json` files.
///
/// It applies the index's own eligibility rules and size limit, and leaves out a manifest it
/// cannot read or parse.
pub fn packages(root: &Path) -> Result<Packages, Box<dyn Error>> {
    let root = ScanRoot::open(root)?;
    let report = root.visit_matching(|_| false, |_, _| Ok(()))?;
    root.ensure_current()?;
    Ok(report.packages())
}

/// A file cidx left out because of its name or content, such as one holding a credential.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Skipped {
    pub path: String,
}

/// Whether [`in_source`] can split the file at `path`.
pub fn supports(path: &Path) -> bool {
    SourceKind::for_path(path)
        .is_some_and(|kind| !matches!(kind, SourceKind::Markdown | SourceKind::Text))
}

/// Visits each eligible source file under `root` that `wants` accepts, with its text.
///
/// It applies the index's own eligibility rules, so ignored files and files holding credentials
/// never reach `accept`. It reads the working tree, not an index. `wants` takes the path relative
/// to `root` and runs before a file is read, so a narrow one is much faster.
pub fn visit(
    root: &Path,
    wants: impl Fn(&Path) -> bool,
    accept: impl FnMut(&str, &str) -> Result<(), Box<dyn Error>>,
) -> Result<Vec<Skipped>, Box<dyn Error>> {
    let root = ScanRoot::open(root)?;
    let report = root.visit_matching(|path| supports(path) && wants(path), accept)?;
    root.ensure_current()?;
    Ok(report
        .skipped
        .into_iter()
        .map(|file| Skipped { path: file.path })
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    const SOURCE: &str = "import { a } from \"a\";\n\nexport class Store {\n  save() {\n    return a;\n  }\n}\n\nregister(Store);\n\nfunction load() {\n  return 1;\n}\n";

    fn units(source: &str) -> Vec<Unit> {
        in_source(Path::new("store.ts"), source)
            .unwrap()
            .unwrap()
            .units
    }

    fn named<'a>(units: &'a [Unit], name: &str) -> &'a Unit {
        units.iter().find(|unit| unit.name == name).unwrap()
    }

    #[test]
    fn units_are_outermost_declarations_and_the_code_between_them() {
        let units = units(SOURCE);
        let names: Vec<_> = units.iter().map(|unit| unit.name.as_str()).collect();
        assert_eq!(names, ["Store", "load", ""]);
        assert_eq!(named(&units, "Store").lines, [(3, 7)]);
        assert_eq!(named(&units, "").kind, FILE_KIND);
    }

    #[test]
    fn a_change_touches_only_the_unit_that_holds_it() {
        let before = units(SOURCE);
        let after = units(
            &SOURCE
                .replace("import", "// moved\nimport")
                .replace("return 1", "return 2"),
        );
        assert_eq!(
            named(&before, "Store").sha256,
            named(&after, "Store").sha256
        );
        assert_ne!(named(&before, "Store").lines, named(&after, "Store").lines);
        assert_ne!(named(&before, "load").sha256, named(&after, "load").sha256);
        assert_ne!(named(&before, "").sha256, named(&after, "").sha256);
    }

    #[test]
    fn each_test_case_is_a_unit_and_its_setup_stays_with_the_file() {
        let units = units(
            r#"import { test } from "vitest";
const pattern = /a/;
pattern.test("a", 1);
describe("store", () => {
  beforeEach(() => { reset(); });
  function build() {}
  it.each([1, 2])("adds %s", (n) => { const local = () => n; });
  describe.skip('nested', () => {
    test("same", { timeout: 5 }, async () => { await test.step("part", () => {}); });
    test("same", wrapped(run));
  });
});
it.layer(Live)("live", (it) => { it.effect(`reads
  it`, () => work()); });
test.beforeEach("clean", () => {});
for (const name of names) test(name, () => {});
"#,
        );
        let tests: Vec<_> = units
            .iter()
            .filter(|unit| unit.kind == TEST_KIND)
            .map(|unit| (unit.name.as_str(), unit.ordinal))
            .collect();
        assert_eq!(
            tests,
            [
                ("store > adds %s", 0),
                ("store > nested > same", 0),
                ("store > nested > same", 1),
                ("live > reads it", 0),
                ("name", 0),
            ]
        );
        assert!(units.iter().any(|unit| unit.name == "build"));
        assert!(!units.iter().any(|unit| unit.name == "local"));
        assert_eq!(units.last().unwrap().kind, FILE_KIND);
    }

    #[test]
    fn every_test_case_links_to_the_code_it_shares_with_others() {
        let code = in_source(Path::new("a.ts"), "export function save() {}\n")
            .unwrap()
            .unwrap();
        let tests = in_source(
            Path::new("a.test.ts"),
            "import { save } from \"./a\";\ntest(\"one\", () => {\n  save();\n});\ntest(\"two\", () => {\n  save();\n});\n",
        )
        .unwrap()
        .unwrap();
        let links = relations(
            &[("a.ts", &code), ("a.test.ts", &tests)],
            &Packages::default(),
        );
        let from: Vec<_> = links
            .iter()
            .map(|link| tests.units[link.from.unit].name.as_str())
            .collect();
        assert_eq!(from, ["one", "two", ""]);
    }

    #[test]
    fn repeated_names_get_distinct_ordinals() {
        let units = in_source(
            Path::new("a.rs"),
            "impl A { fn a() {} }\nimpl A { fn b() {} }\n",
        )
        .unwrap()
        .unwrap()
        .units;
        let ordinals: Vec<_> = units.iter().map(|unit| unit.ordinal).collect();
        assert_eq!(ordinals, [0, 1]);
    }

    #[test]
    fn relations_link_a_reference_to_the_unit_that_declares_it() {
        let sources = [
            ("src/store.ts", SOURCE),
            (
                "src/app.ts",
                "import { Store, load } from \"./store\";\n\nfunction run() {\n  load();\n  helper();\n  other();\n}\n\nfunction helper() {}\n\nclass Cache extends Store {}\n",
            ),
            ("lib/other.ts", "export function other() {}\n"),
        ];
        let files = sources
            .map(|(path, source)| (path, in_source(Path::new(path), source).unwrap().unwrap()));
        let label = |index: UnitIndex| {
            let (path, file) = &files[index.file];
            format!("{path} {}", file.units[index.unit].name)
        };
        let given: Vec<_> = files.iter().map(|(path, file)| (*path, file)).collect();
        let links: Vec<_> = relations(&given, &Packages::default())
            .into_iter()
            .map(|relation| format!("{} -> {}", label(relation.from), label(relation.to)))
            .collect();
        // `run` calls `other` without importing it, so only the name links them.
        assert_eq!(
            links,
            [
                "src/app.ts run -> src/store.ts load",
                "src/app.ts run -> src/app.ts helper",
                "src/app.ts Cache -> src/store.ts Store",
                "src/app.ts  -> src/store.ts Store",
                "src/app.ts  -> src/store.ts load",
            ]
        );
    }

    #[test]
    fn relations_follow_packages_and_barrels_of_the_visited_tree() {
        let scratch = tempfile::tempdir().unwrap();
        for (path, text) in [
            (
                "app/main.ts",
                "import { paint as draw } from \"@fixture/kit\";\nfunction run() {\n  draw();\n}\n",
            ),
            ("kit/package.json", "{\"name\": \"@fixture/kit\"}"),
            ("kit/src/index.ts", "export * from \"./paint\";\n"),
            ("kit/src/paint.ts", "export function paint() {}\n"),
            ("broken/package.json", "{"),
        ] {
            let path = scratch.path().join(path);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, text).unwrap();
        }
        let mut files = Vec::new();
        let accept = |path: &str, source: &str| {
            files.extend(in_source(Path::new(path), source)?.map(|file| (path.to_owned(), file)));
            Ok(())
        };
        visit(scratch.path(), |_| true, accept).unwrap();
        let given: Vec<_> = files
            .iter()
            .map(|(path, file)| (path.as_str(), file))
            .collect();
        let links: BTreeSet<_> = relations(&given, &packages(scratch.path()).unwrap())
            .into_iter()
            .map(|relation| {
                let [from, to] = [relation.from, relation.to].map(|index| {
                    let (path, file) = given[index.file];
                    format!("{path} {}", file.units[index.unit].name)
                });
                format!("{from} -> {to}")
            })
            .collect();
        assert_eq!(
            links,
            BTreeSet::from([
                "app/main.ts  -> kit/src/paint.ts paint".to_owned(),
                "app/main.ts run -> kit/src/paint.ts paint".to_owned(),
            ])
        );
    }

    #[test]
    fn a_method_belongs_to_the_unit_of_its_class() {
        let file = in_source(Path::new("store.ts"), SOURCE).unwrap().unwrap();
        assert!(file.declared.contains(&("save".to_owned(), 0)));
    }

    #[test]
    fn imports_name_modules_as_the_source_does() {
        let source = "import type { A } from \"kit/server\";\nimport \"./side\";\nexport { b } from \"../b\";\nkit();\n";
        let file = in_source(Path::new("a.ts"), source).unwrap().unwrap();
        let imports: BTreeSet<_> = file.imports().collect();
        assert_eq!(imports, BTreeSet::from(["../b", "./side", "kit/server"]));
    }

    #[test]
    fn documentation_has_no_units() {
        assert!(in_source(Path::new("a.md"), "# A\n").unwrap().is_none());
    }

    #[test]
    fn visits_only_the_wanted_source_and_withholds_credentials() {
        let scratch = tempfile::tempdir().unwrap();
        for (path, text) in [
            ("a.ts", "f();"),
            ("b.ts", "g();"),
            ("notes.md", "# Notes"),
            (".env.ts", "h();"),
        ] {
            std::fs::write(scratch.path().join(path), text).unwrap();
        }
        let mut visited = Vec::new();
        let skipped = visit(
            scratch.path(),
            |path| path != Path::new("b.ts"),
            |path, _| {
                visited.push(path.to_owned());
                Ok(())
            },
        )
        .unwrap();
        assert_eq!(visited, ["a.ts"]);
        assert_eq!(
            skipped,
            [Skipped {
                path: ".env.ts".into()
            }]
        );
    }
}
