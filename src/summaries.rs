//! Deterministic directory summaries built from a snapshot's stored files and declarations.
//!
//! A summary is one line that counts the directory's files by extension, names its
//! subdirectories, and lists declared names and Markdown section titles. It is built only from
//! what the snapshot stores, so it never leaves the machine and needs no model.

use std::collections::{BTreeMap, BTreeSet};

use crate::intent::{ROOT, parent};
/// Keeps each summary, and so each generated AGENTS.md section, within a fixed size. The file and
/// subdirectory counts stay under this with the label bounds below, so names fill the rest.
pub(crate) const MAX_SUMMARY_BYTES: usize = 1024;
const MAX_NAME_BYTES: usize = 80;
const MAX_LABEL_BYTES: usize = 32;
const MAX_LISTED_SUBDIRECTORIES: usize = 12;
const MAX_LISTED_KINDS: usize = 6;
/// Room kept for an "and N more" suffix after a bounded list.
const SUFFIX_RESERVE: usize = 24;

/// The naming of one stored chunk.
pub(crate) struct NamedChunk {
    pub(crate) path: String,
    pub(crate) ordinal: i64,
    /// The declared name, absent for text windows and Markdown sections.
    pub(crate) symbol: Option<String>,
    pub(crate) title: String,
}

fn file_name(path: &str) -> &str {
    path.rsplit_once('/').map_or(path, |(_, name)| name)
}

/// The lowercase extension, or the whole name for a file without one.
fn extension(name: &str) -> String {
    match name.rsplit_once('.') {
        Some((stem, extension)) if !stem.is_empty() && !extension.is_empty() => {
            extension.to_ascii_lowercase()
        }
        _ => name.to_owned(),
    }
}

fn is_markdown(name: &str) -> bool {
    matches!(extension(name).as_str(), "md" | "mdx")
}

/// Flattens a name onto one line and bounds its length to `max` bytes and an ellipsis.
fn clean(name: &str, max: usize) -> String {
    let flat: String = name
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    let flat = flat.trim();
    if flat.len() <= max {
        return flat.to_owned();
    }
    let end = (0..=max)
        .rev()
        .find(|index| flat.is_char_boundary(*index))
        .unwrap_or_default();
    format!("{}…", &flat[..end])
}

#[derive(Default)]
struct Directory<'a> {
    files: Vec<&'a str>,
    subdirectories: BTreeSet<&'a str>,
    /// Declared names, then section titles, of each file in path order.
    names: Vec<(Vec<String>, Vec<String>)>,
}

/// The names of each file in source order without repeats: declarations, then Markdown sections
/// whose title is not just the file name.
fn names_by_file(chunks: &[NamedChunk]) -> BTreeMap<&str, (Vec<String>, Vec<String>)> {
    let mut ordered: Vec<&NamedChunk> = chunks.iter().collect();
    ordered.sort_by(|a, b| (&a.path, a.ordinal).cmp(&(&b.path, b.ordinal)));
    let mut files: BTreeMap<&str, (Vec<String>, Vec<String>)> = BTreeMap::new();
    let mut seen = BTreeSet::new();
    for chunk in ordered {
        let path = chunk.path.as_str();
        let name = file_name(path);
        let (section, raw) = match &chunk.symbol {
            Some(symbol) => (false, symbol.as_str()),
            None if is_markdown(name) && !chunk.title.is_empty() && chunk.title != name => {
                (true, chunk.title.as_str())
            }
            None => continue,
        };
        let cleaned = clean(raw, MAX_NAME_BYTES);
        if !cleaned.is_empty() && seen.insert((path, section, cleaned.clone())) {
            let (declarations, sections) = files.entry(path).or_default();
            let list = if section { sections } else { declarations };
            list.push(cleaned);
        }
    }
    files
}

/// Takes each file's first name, then each file's second, and so on, so one large file cannot
/// crowd out its neighbours.
fn interleave(lists: &[&Vec<String>]) -> Vec<String> {
    let longest = lists
        .iter()
        .map(|list| list.len())
        .max()
        .unwrap_or_default();
    let mut seen = BTreeSet::new();
    (0..longest)
        .flat_map(|index| lists.iter().filter_map(move |list| list.get(index)))
        .filter(|name| seen.insert(name.as_str()))
        .cloned()
        .collect()
}

/// `label` followed by as many `items` as fit in `budget` bytes, and how many were left out.
fn bounded_list(label: &str, items: &[String], separator: &str, budget: usize) -> String {
    let mut text = format!(" {label}: ");
    let mut listed = 0;
    for item in items {
        let addition = if listed == 0 {
            item.len()
        } else {
            separator.len() + item.len()
        };
        if text.len() + addition + SUFFIX_RESERVE > budget {
            break;
        }
        if listed > 0 {
            text.push_str(separator);
        }
        text.push_str(item);
        listed += 1;
    }
    match (listed, items.len() - listed) {
        (0, total) => {
            let count = format!(" {label}: {total} names.");
            if count.len() <= budget {
                count
            } else {
                String::new()
            }
        }
        (_, 0) => text + ".",
        (_, omitted) => format!("{text} and {omitted} more."),
    }
}

fn more(omitted: usize) -> String {
    if omitted == 0 {
        String::new()
    } else {
        format!(" and {omitted} more")
    }
}

fn plural(count: usize, one: &str, many: &str) -> String {
    format!("{count} {}", if count == 1 { one } else { many })
}

fn head(directory: &Directory<'_>) -> String {
    let mut parts = Vec::new();
    if !directory.files.is_empty() {
        let mut kinds: BTreeMap<String, usize> = BTreeMap::new();
        for file in &directory.files {
            *kinds.entry(extension(file)).or_default() += 1;
        }
        let mut kinds: Vec<(String, usize)> = kinds.into_iter().collect();
        kinds.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
        let listed: Vec<String> = kinds
            .iter()
            .take(MAX_LISTED_KINDS)
            .map(|(kind, count)| format!("{} {count}", clean(kind, MAX_LABEL_BYTES)))
            .collect();
        parts.push(format!(
            "{} ({}{})",
            plural(directory.files.len(), "file", "files"),
            listed.join(", "),
            more(kinds.len() - listed.len())
        ));
    }
    if !directory.subdirectories.is_empty() {
        let listed: Vec<String> = directory
            .subdirectories
            .iter()
            .take(MAX_LISTED_SUBDIRECTORIES)
            .map(|name| clean(name, MAX_LABEL_BYTES))
            .collect();
        parts.push(format!(
            "{} ({}{})",
            plural(
                directory.subdirectories.len(),
                "subdirectory",
                "subdirectories"
            ),
            listed.join(", "),
            more(directory.subdirectories.len() - listed.len())
        ));
    }
    parts.join("; ") + "."
}

fn render(directory: &Directory<'_>) -> String {
    let mut summary = head(directory);
    let declarations = interleave(&directory.names.iter().map(|(d, _)| d).collect::<Vec<_>>());
    let sections = interleave(&directory.names.iter().map(|(_, s)| s).collect::<Vec<_>>());
    let remaining = MAX_SUMMARY_BYTES.saturating_sub(summary.len());
    // Sections keep a third of the room when both lists are present.
    let reserved = if sections.is_empty() {
        0
    } else {
        remaining / 3
    };
    if !declarations.is_empty() {
        summary += &bounded_list("Declares", &declarations, ", ", remaining - reserved);
    }
    if !sections.is_empty() {
        let left = MAX_SUMMARY_BYTES.saturating_sub(summary.len());
        summary += &bounded_list("Sections", &sections, "; ", left);
    }
    summary
}

/// AGENTS.md is what `cidx intent` writes and `cidx drift` reads. Leaving it out of the
/// summaries keeps an indexed AGENTS.md from changing the summaries it is compared with.
fn summarized(path: &str) -> bool {
    !file_name(path).eq_ignore_ascii_case(crate::intent::AGENTS_MD)
}

/// Summaries of every directory that holds a stored file or a directory that does, keyed by
/// repository-relative path with `.` for the root. Only chunks of stored files contribute, and
/// AGENTS.md files count as neither.
pub(crate) fn build(files: &BTreeSet<String>, chunks: &[NamedChunk]) -> BTreeMap<String, String> {
    let names = names_by_file(chunks);
    let mut directories: BTreeMap<&str, Directory<'_>> = BTreeMap::new();
    for path in files.iter().filter(|path| summarized(path)) {
        let mut child = path.as_str();
        let mut directory = parent(child);
        let entry = directories.entry(directory).or_default();
        entry.files.push(file_name(child));
        if let Some(file_names) = names.get(child) {
            entry
                .names
                .push((file_names.0.clone(), file_names.1.clone()));
        }
        while directory != ROOT {
            child = directory;
            directory = parent(child);
            directories
                .entry(directory)
                .or_default()
                .subdirectories
                .insert(file_name(child));
        }
    }
    directories
        .iter()
        .map(|(path, directory)| ((*path).to_owned(), render(directory)))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn chunk(path: &str, ordinal: i64, symbol: Option<&str>, title: &str) -> NamedChunk {
        NamedChunk {
            path: path.into(),
            ordinal,
            symbol: symbol.map(str::to_owned),
            title: title.into(),
        }
    }

    fn files(paths: &[&str]) -> BTreeSet<String> {
        paths.iter().map(|path| (*path).to_owned()).collect()
    }

    #[test]
    fn summarizes_files_subdirectories_declarations_and_sections() {
        let stored = files(&[
            "README.md",
            "src/a.rs",
            "src/b.rs",
            "src/deep/c.py",
            "Makefile",
            "AGENTS.md",
            "only/agents.md",
        ]);
        let chunks = [
            chunk("src/b.rs", 1, Some("second_b"), "second_b"),
            chunk("src/b.rs", 0, Some("first_b"), "first_b"),
            chunk("src/a.rs", 0, Some("first_a"), "first_a"),
            chunk("src/a.rs", 1, Some("second_a"), "second_a"),
            chunk("src/a.rs", 2, Some("first_b"), "first_b"),
            chunk("src/a.rs", 3, None, "a.rs"),
            chunk("README.md", 0, None, "Project\nintro"),
            chunk("README.md", 1, None, "README.md"),
            chunk("gone.rs", 0, Some("unstored"), "unstored"),
            chunk("AGENTS.md", 0, None, "AGENTS.md > src/"),
        ];
        let summaries = build(&stored, &chunks);
        assert_eq!(
            summaries.keys().collect::<Vec<_>>(),
            [".", "src", "src/deep"]
        );
        assert_eq!(
            summaries["."],
            "2 files (Makefile 1, md 1); 1 subdirectory (src). Sections: Project intro."
        );
        assert_eq!(
            summaries["src"],
            "2 files (rs 2); 1 subdirectory (deep). Declares: first_a, first_b, second_a, second_b."
        );
        assert_eq!(summaries["src/deep"], "1 file (py 1).");
        assert_eq!(build(&stored, &chunks), summaries, "summaries are stable");
    }

    #[test]
    fn bounded_list_omits_count_when_it_cannot_fit() {
        let names = ["long_name".to_owned()];
        assert_eq!(bounded_list("Declares", &names, ", ", 0), "");
        assert_eq!(
            bounded_list("Declares", &names, ", ", 19),
            " Declares: 1 names."
        );
    }

    #[test]
    fn bounds_each_summary_and_counts_what_it_leaves_out() {
        let long = "x".repeat(200);
        let mut stored: BTreeSet<String> =
            (0..40).map(|index| format!("{long}{index}/f.rs")).collect();
        stored.extend((0..20).map(|index| format!("f.{long}{index}")));
        stored.extend(["big.rs".to_owned(), "doc.md".to_owned()]);
        let mut chunks: Vec<NamedChunk> = (0..400)
            .map(|index| {
                let name = format!("declaration_number_{index}");
                chunk("big.rs", index, Some(&name), &name)
            })
            .collect();
        chunks.push(chunk("big.rs", 400, Some(&long), &long));
        chunks.extend((0..50).map(|index| {
            chunk(
                "doc.md",
                index,
                None,
                &format!("{} {index}", "T".repeat(30)),
            )
        }));
        let root = &build(&stored, &chunks)["."];
        assert!(root.len() <= MAX_SUMMARY_BYTES, "{}: {root}", root.len());
        assert!(root.starts_with("22 files ("), "{root}");
        assert!(root.contains("40 subdirectories ("), "{root}");
        assert!(root.contains(" and 28 more)"), "{root}");
        assert!(root.contains(" and 16 more)"), "{root}");
        assert!(root.contains("Declares: declaration_number_0, "), "{root}");
        assert!(root.contains("Sections: "), "{root}");
        assert!(root.ends_with(" more."), "{root}");
        assert!(!root.contains('\n'));
    }
}
