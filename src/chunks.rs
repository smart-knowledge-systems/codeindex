use std::error::Error;
use std::io;
use std::ops::Range;
use std::path::Path;

use gemlet::{FullTokenizer, Input};
use serde::Serialize;
use tree_sitter::{Node, Parser};

use crate::source::SourceKind;

mod managed;
mod native;
mod references;
pub(crate) mod test_cases;
mod web;

/// Identifies the chunk boundaries and titles this build produces for a source and token budget.
/// Raise it when they change, so status reports stored snapshots as needing `cidx index`.
pub(crate) const CHUNKER_VERSION: i64 = 1;

#[derive(Serialize)]
pub(super) struct ChunkReport {
    pub(super) has_syntax_errors: bool,
    pub(super) chunks: Vec<Chunk>,
    /// Imports, calls and inheritance read from the same parse.
    #[serde(skip)]
    pub(super) references: Vec<crate::graph::Reference>,
}

impl ChunkReport {
    pub(super) fn totals(&self) -> (usize, usize) {
        (
            self.chunks.len(),
            self.chunks.iter().map(|chunk| chunk.tokens).sum(),
        )
    }
}

pub(super) fn with_tokenizer(
    path: &Path,
    source: &str,
    max_tokens: usize,
    tokenizer: &FullTokenizer,
) -> Result<ChunkReport, Box<dyn Error>> {
    extract_file(path, source, max_tokens, |title, text| {
        tokenizer.token_count(Input::Document {
            text,
            title: Some(title),
        })
    })
}

#[derive(Serialize)]
pub(super) struct Chunk {
    name: String,
    kind: Kind,
    #[serde(skip_serializing_if = "Option::is_none")]
    heading_level: Option<u8>,
    pub(super) document_title: String,
    declaration_has_syntax_errors: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    declaration_start_byte: Option<usize>,
    pub(super) start_byte: usize,
    pub(super) end_byte: usize,
    pub(super) start_line: usize,
    pub(super) end_line: usize,
    tokens: usize,
}

impl Chunk {
    /// The declared name, absent for text windows and Markdown sections.
    pub(super) fn symbol(&self) -> Option<&str> {
        (!matches!(self.kind, Kind::Text | Kind::Heading)).then_some(self.name.as_str())
    }

    pub(super) fn kind_label(&self) -> String {
        match serde_json::to_value(self.kind) {
            Ok(serde_json::Value::String(label)) => label,
            _ => unreachable!("a unit variant serializes to a string"),
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
enum Kind {
    Function,
    Method,
    Class,
    Interface,
    Struct,
    Enum,
    Trait,
    Union,
    TypeAlias,
    Namespace,
    Module,
    Property,
    Constant,
    Implementation,
    Object,
    Test,
    Heading,
    Text,
}

struct Declaration<'tree, 'src> {
    kind: Kind,
    node: Node<'tree>,
    name: &'src str,
    body: Option<Node<'tree>>,
}

impl<'tree, 'src> Declaration<'tree, 'src> {
    fn named(kind: Kind, node: Node<'tree>, name: Node<'tree>, source: &'src str) -> Option<Self> {
        let name = source
            .get(name.byte_range())
            .filter(|name| !name.is_empty())?;
        Some(Self {
            kind,
            node,
            name,
            body: node.child_by_field_name("body"),
        })
    }
}

fn rust_declaration<'tree, 'src>(
    node: Node<'tree>,
    source: &'src str,
) -> Option<Declaration<'tree, 'src>> {
    let (kind, field) = match node.kind() {
        "function_item" | "function_signature_item" => (Kind::Function, "name"),
        "struct_item" => (Kind::Struct, "name"),
        "enum_item" => (Kind::Enum, "name"),
        "trait_item" => (Kind::Trait, "name"),
        "union_item" => (Kind::Union, "name"),
        "type_item" => (Kind::TypeAlias, "name"),
        "mod_item" => (Kind::Module, "name"),
        "impl_item" => (Kind::Implementation, "type"),
        "const_item" | "static_item" => (Kind::Constant, "name"),
        _ => return None,
    };
    Declaration::named(kind, node, node.child_by_field_name(field)?, source)
}

struct Boundary {
    byte: usize,
    depth: usize,
}

fn ast_boundaries(declaration: Node<'_>, end: usize) -> Vec<Boundary> {
    let mut boundaries = Vec::new();
    let mut pending = vec![(declaration, 0)];
    while let Some((node, depth)) = pending.pop() {
        if depth > 0 {
            boundaries.extend([
                Boundary {
                    byte: node.start_byte(),
                    depth,
                },
                Boundary {
                    byte: node.end_byte(),
                    depth,
                },
            ]);
        }
        pending.extend(
            node.named_children(&mut node.walk())
                .filter(|child| !child.is_missing() && child.end_byte() <= end)
                .map(|child| (child, depth + 1)),
        );
    }
    boundaries.sort_unstable_by_key(|boundary| boundary.byte);
    boundaries
}

fn split_point(source: &str, range: &Range<usize>, boundaries: &[Boundary]) -> Option<usize> {
    let middle = range.start + range.len() / 2;
    // Balanced cuts bound the amount of source re-tokenized, including for deep ASTs.
    let margin = (range.len() / 4).max(1);
    let first = boundaries.partition_point(|cut| cut.byte < range.start + margin);
    let end = boundaries.partition_point(|cut| cut.byte <= range.end - margin);
    if first < end {
        let best = boundaries[first..end]
            .iter()
            .filter(|cut| source.is_char_boundary(cut.byte))
            .min_by_key(|cut| (cut.depth, cut.byte.abs_diff(middle), cut.byte));
        if let Some(cut) = best {
            return Some(cut.byte);
        }
    }
    let before = source.floor_char_boundary(middle);
    let after = source.ceil_char_boundary(middle);
    [before, after]
        .into_iter()
        .filter(|&cut| range.start < cut && cut < range.end)
        .min_by_key(|&cut| cut.abs_diff(middle))
}

struct Chunker<'a, F> {
    source: &'a str,
    line_starts: Vec<usize>,
    max_tokens: usize,
    count_tokens: F,
    chunks: Vec<Chunk>,
}

struct ChunkContext<'a> {
    kind: Kind,
    name: &'a str,
    heading_level: Option<u8>,
    declaration_start_byte: Option<usize>,
    declaration_has_syntax_errors: bool,
}

impl<F: Fn(&str, &str) -> gemlet::Result<usize>> Chunker<'_, F> {
    fn push_chunk(
        &mut self,
        range: Range<usize>,
        context: &ChunkContext<'_>,
        title: &str,
        tokens: usize,
    ) {
        self.chunks.push(Chunk {
            name: context.name.to_owned(),
            kind: context.kind,
            heading_level: context.heading_level,
            document_title: title.to_owned(),
            declaration_has_syntax_errors: context.declaration_has_syntax_errors,
            declaration_start_byte: context.declaration_start_byte,
            start_byte: range.start,
            end_byte: range.end,
            start_line: self
                .line_starts
                .partition_point(|&start| start <= range.start),
            end_line: self.line_starts.partition_point(|&start| start < range.end),
            tokens,
        });
    }

    fn declaration(
        &mut self,
        description: Declaration<'_, '_>,
        filename: Option<&str>,
    ) -> Result<(), Box<dyn Error>> {
        let Declaration {
            kind,
            node: declaration,
            name,
            body,
        } = description;
        let section = (kind == Kind::Heading).then_some(declaration);
        let end = section
            .and_then(|node| {
                node.named_children(&mut node.walk())
                    .find(|child| child.kind() == "section")
            })
            .map_or(declaration.end_byte(), |child| child.start_byte());
        let mut pending: Vec<_> = std::iter::once(declaration.start_byte()..end).collect();
        let mut boundaries = None;
        let mut continuation_title = None;
        let filename = filename.unwrap_or_default();
        let filename = if self.title_fits(filename)? {
            filename
        } else {
            ""
        };
        let name_title = if self.title_fits(name)? {
            name
        } else {
            filename
        };
        let section_title = section.and_then(|node| markdown_heading_path(node, self.source, name));
        let first_title = match section_title.as_deref() {
            Some(title) if self.title_fits(title)? => title,
            _ => name_title,
        };
        let context = ChunkContext {
            kind,
            name,
            heading_level: section
                .and_then(markdown_heading)
                .and_then(markdown_heading_level),
            declaration_start_byte: Some(declaration.start_byte()),
            declaration_has_syntax_errors: declaration.has_error(),
        };
        'ranges: while let Some(range) = pending.pop() {
            let text = &self.source[range.clone()];
            let title = if range.start == declaration.start_byte() {
                first_title
            } else {
                continuation_title.as_deref().unwrap_or(first_title)
            };
            let tokens = (self.count_tokens)(title, text)?;
            if tokens <= self.max_tokens {
                self.push_chunk(range, &context, title, tokens);
                continue;
            }
            let first_split = boundaries.is_none();
            let boundaries = boundaries.get_or_insert_with(|| ast_boundaries(declaration, end));
            if let Some(cut) = split_point(self.source, &range, boundaries) {
                if first_split {
                    continuation_title = self.continuation_title(declaration, body)?;
                }
                pending.extend([cut..range.end, range.start..cut]);
                continue;
            }
            for fallback in [name_title, filename, ""]
                .into_iter()
                .filter(|&fallback| fallback != title)
            {
                let tokens = (self.count_tokens)(fallback, text)?;
                if tokens <= self.max_tokens {
                    self.push_chunk(range, &context, fallback, tokens);
                    continue 'ranges;
                }
            }
            return Err(io::Error::other(format!(
                "cannot fit declaration at byte {} in {} tokens with its document prompt",
                declaration.start_byte(),
                self.max_tokens,
            ))
            .into());
        }
        Ok(())
    }

    fn title_fits(&self, title: &str) -> gemlet::Result<bool> {
        Ok(!title.is_empty() && (self.count_tokens)(title, "x")? <= self.max_tokens / 2)
    }

    fn continuation_title(
        &self,
        declaration: Node<'_>,
        body: Option<Node<'_>>,
    ) -> gemlet::Result<Option<String>> {
        let Some(body) = body.filter(|body| {
            declaration.start_byte() < body.start_byte()
                && body.start_byte() <= declaration.end_byte()
        }) else {
            return Ok(None);
        };
        let mut comments = Vec::new();
        let mut pending = vec![declaration];
        while let Some(node) = pending.pop() {
            if matches!(node.kind(), "comment" | "line_comment" | "block_comment") {
                comments.push(node.byte_range());
                continue;
            }
            pending.extend(
                node.named_children(&mut node.walk())
                    .filter(|child| child.start_byte() < body.start_byte()),
            );
        }

        comments.sort_unstable_by_key(|range| range.start);
        let mut parts = Vec::new();
        let mut start = declaration.start_byte();
        for comment in comments {
            parts.extend(self.source[start..comment.start].split_whitespace());
            start = comment.end;
        }
        parts.extend(self.source[start..body.start_byte()].split_whitespace());
        let signature = parts.join(" ");
        Ok(self.title_fits(&signature)?.then_some(signature))
    }

    fn text(&mut self, range: Range<usize>, filename: &str) -> Result<(), Box<dyn Error>> {
        if self.source[range.clone()].trim().is_empty() {
            return Ok(());
        }
        let title = if (self.count_tokens)(filename, "x")? <= self.max_tokens {
            filename
        } else {
            ""
        };
        let context = ChunkContext {
            kind: Kind::Text,
            name: filename,
            heading_level: None,
            declaration_start_byte: None,
            declaration_has_syntax_errors: false,
        };
        let start = self
            .line_starts
            .partition_point(|&byte| byte <= range.start);
        let end = self.line_starts.partition_point(|&byte| byte < range.end);
        let boundaries: Vec<_> = self.line_starts[start..end]
            .iter()
            .map(|&byte| Boundary { byte, depth: 0 })
            .collect();
        let mut pending: Vec<_> = std::iter::once(range).collect();
        while let Some(range) = pending.pop() {
            let tokens = (self.count_tokens)(title, &self.source[range.clone()])?;
            if tokens <= self.max_tokens {
                self.push_chunk(range, &context, title, tokens);
                continue;
            }
            if let Some(cut) = split_point(self.source, &range, &boundaries) {
                pending.extend([cut..range.end, range.start..cut]);
                continue;
            }
            let tokens = (self.count_tokens)("", &self.source[range.clone()])?;
            if title.is_empty() || tokens > self.max_tokens {
                return Err(
                    io::Error::other("cannot fit source text with its document prompt").into(),
                );
            }
            self.push_chunk(range, &context, "", tokens);
        }
        Ok(())
    }

    fn fill_gaps(&mut self, title: &str) -> Result<(), Box<dyn Error>> {
        let mut covered = self
            .chunks
            .iter()
            .map(|chunk| chunk.start_byte..chunk.end_byte)
            .collect::<Vec<_>>();
        covered.sort_unstable_by_key(|range| range.start);
        let mut end = 0;
        for range in covered {
            if end < range.start {
                self.text(end..range.start, title)?;
            }
            end = end.max(range.end);
        }
        self.text(end..self.source.len(), title)?;
        self.chunks.sort_by_key(|chunk| chunk.start_byte);
        Ok(())
    }
}

pub(super) fn extract_file(
    path: &Path,
    source: &str,
    max_tokens: usize,
    count_tokens: impl Fn(&str, &str) -> gemlet::Result<usize>,
) -> Result<ChunkReport, Box<dyn Error>> {
    let language = SourceKind::for_path(path).ok_or_else(|| {
        io::Error::other("chunks requires a supported source or documentation file")
    })?;
    let title = path.file_name().unwrap_or_default().to_string_lossy();
    match language {
        SourceKind::Text => extract_text(source, &title, max_tokens, count_tokens),
        language => extract_syntax(language, source, Some(&title), max_tokens, count_tokens),
    }
}

/// The references in one file without chunking it, for files whose chunks are already stored.
#[cfg(feature = "inference")]
pub(super) fn references_for(path: &Path, source: &str) -> Vec<crate::graph::Reference> {
    let Some(language) = SourceKind::for_path(path).filter(|kind| *kind != SourceKind::Text) else {
        return Vec::new();
    };
    let mut parser = Parser::new();
    let Some(tree) = grammar(language)
        .and_then(|grammar| parser.set_language(&grammar).ok())
        .and_then(|()| parser.parse(source, None))
    else {
        return Vec::new();
    };
    references::extract(language, tree.root_node(), source)
}

fn grammar(language: SourceKind) -> Option<tree_sitter::Language> {
    Some(
        match language {
            SourceKind::C => tree_sitter_c::LANGUAGE,
            SourceKind::Cpp => tree_sitter_cpp::LANGUAGE,
            SourceKind::Csharp => tree_sitter_c_sharp::LANGUAGE,
            SourceKind::Elixir => tree_sitter_elixir::LANGUAGE,
            SourceKind::Go => tree_sitter_go::LANGUAGE,
            SourceKind::Java => tree_sitter_java::LANGUAGE,
            SourceKind::Javascript => tree_sitter_javascript::LANGUAGE,
            SourceKind::Kotlin => tree_sitter_kotlin_ng::LANGUAGE,
            SourceKind::Lua => tree_sitter_lua::LANGUAGE,
            SourceKind::Markdown => tree_sitter_md::LANGUAGE,
            SourceKind::Php => tree_sitter_php::LANGUAGE_PHP,
            SourceKind::Python => tree_sitter_python::LANGUAGE,
            SourceKind::Ruby => tree_sitter_ruby::LANGUAGE,
            SourceKind::Rust => tree_sitter_rust::LANGUAGE,
            SourceKind::Scala => tree_sitter_scala::LANGUAGE,
            SourceKind::Swift => tree_sitter_swift::LANGUAGE,
            SourceKind::Tsx => tree_sitter_typescript::LANGUAGE_TSX,
            SourceKind::Typescript => tree_sitter_typescript::LANGUAGE_TYPESCRIPT,
            SourceKind::Zig => tree_sitter_zig::LANGUAGE,
            SourceKind::Text => return None,
        }
        .into(),
    )
}

fn declaration_for<'tree, 'src>(
    language: SourceKind,
    node: Node<'tree>,
    source: &'src str,
) -> Option<Declaration<'tree, 'src>> {
    match language {
        SourceKind::Rust => rust_declaration(node, source),
        SourceKind::Markdown => markdown_declaration(node, source),
        SourceKind::C | SourceKind::Cpp | SourceKind::Go | SourceKind::Zig => {
            native::declaration(language, node, source)
        }
        SourceKind::Csharp
        | SourceKind::Java
        | SourceKind::Kotlin
        | SourceKind::Scala
        | SourceKind::Swift => managed::declaration(language, node, source),
        SourceKind::Elixir
        | SourceKind::Javascript
        | SourceKind::Lua
        | SourceKind::Php
        | SourceKind::Python
        | SourceKind::Ruby
        | SourceKind::Tsx
        | SourceKind::Typescript => web::declaration(language, node, source),
        SourceKind::Text => None,
    }
}

fn markdown_declaration<'tree, 'src>(
    node: Node<'tree>,
    source: &'src str,
) -> Option<Declaration<'tree, 'src>> {
    let name = markdown_heading(node)?.child_by_field_name("heading_content")?;
    let mut declaration = Declaration::named(Kind::Heading, node, name, source)?;
    declaration.name = declaration.name.trim();
    Some(declaration)
}

fn markdown_heading(section: Node<'_>) -> Option<Node<'_>> {
    if section.kind() != "section" {
        return None;
    }
    section
        .named_child(0)
        .filter(|heading| matches!(heading.kind(), "atx_heading" | "setext_heading"))
}

fn markdown_heading_level(heading: Node<'_>) -> Option<u8> {
    heading
        .named_children(&mut heading.walk())
        .find_map(|child| {
            Some(match child.kind() {
                "atx_h1_marker" | "setext_h1_underline" => 1,
                "atx_h2_marker" | "setext_h2_underline" => 2,
                "atx_h3_marker" => 3,
                "atx_h4_marker" => 4,
                "atx_h5_marker" => 5,
                "atx_h6_marker" => 6,
                _ => return None,
            })
        })
}

fn markdown_heading_path(section: Node<'_>, source: &str, name: &str) -> Option<String> {
    let mut headings = vec![name];
    for parent in std::iter::successors(section.parent(), Node::parent) {
        let Some(heading) = markdown_heading(parent) else {
            break;
        };
        if let Some(content) = heading.child_by_field_name("heading_content") {
            headings.push(source[content.byte_range()].trim());
        }
    }
    (headings.len() > 1).then(|| {
        headings.reverse();
        headings.join(" > ")
    })
}

fn line_starts(source: &str) -> Vec<usize> {
    std::iter::once(0)
        .chain(source.match_indices('\n').map(|(index, _)| index + 1))
        .collect()
}

fn extract_text(
    source: &str,
    title: &str,
    max_tokens: usize,
    count_tokens: impl Fn(&str, &str) -> gemlet::Result<usize>,
) -> Result<ChunkReport, Box<dyn Error>> {
    let mut chunker = Chunker {
        source,
        line_starts: line_starts(source),
        max_tokens,
        count_tokens,
        chunks: Vec::new(),
    };
    chunker.text(0..source.len(), title)?;
    Ok(ChunkReport {
        has_syntax_errors: false,
        chunks: chunker.chunks,
        references: Vec::new(),
    })
}

fn extract_syntax(
    language: SourceKind,
    source: &str,
    gap_title: Option<&str>,
    max_tokens: usize,
    count_tokens: impl Fn(&str, &str) -> gemlet::Result<usize>,
) -> Result<ChunkReport, Box<dyn Error>> {
    let mut parser = Parser::new();
    let grammar =
        grammar(language).ok_or_else(|| io::Error::other("source has no syntax grammar"))?;
    parser.set_language(&grammar)?;
    let tree = parser
        .parse(source, None)
        .ok_or_else(|| io::Error::other("could not parse source"))?;
    let mut chunker = Chunker {
        source,
        line_starts: line_starts(source),
        max_tokens,
        count_tokens,
        chunks: Vec::new(),
    };

    let mut cursor = tree.walk();
    loop {
        if let Some(declaration) = declaration_for(language, cursor.node(), source) {
            chunker.declaration(declaration, gap_title)?;
        }
        if cursor.goto_first_child() {
            continue;
        }
        while !cursor.goto_next_sibling() {
            if !cursor.goto_parent() {
                if let Some(title) = gap_title {
                    chunker.fill_gaps(title)?;
                }
                return Ok(ChunkReport {
                    has_syntax_errors: tree.root_node().has_error(),
                    chunks: chunker.chunks,
                    references: references::extract(language, tree.root_node(), source),
                });
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn extract(
        source: &str,
        max_tokens: usize,
        count_tokens: impl Fn(&str, &str) -> gemlet::Result<usize>,
    ) -> Result<ChunkReport, Box<dyn Error>> {
        extract_syntax(SourceKind::Rust, source, None, max_tokens, count_tokens)
    }

    fn count_characters(title: &str, text: &str) -> gemlet::Result<usize> {
        Ok(title.chars().count() + text.chars().count())
    }

    #[test]
    fn chunks_each_supported_grammar_within_budget_without_losing_bytes() {
        const BUDGET: usize = 24;
        let fixtures: [(_, _, &[(&str, Kind)]); 19] = [
            (
                "test.c",
                "#define SIZE 5\ntypedef unsigned Count;\nstruct Runner { Count count; };\nint run(void) { return SIZE; }",
                &[
                    ("SIZE", Kind::Constant),
                    ("Count", Kind::TypeAlias),
                    ("Runner", Kind::Struct),
                    ("run", Kind::Function),
                ],
            ),
            (
                "test.cpp",
                "namespace api { int run() { return 0; } }",
                &[("api", Kind::Namespace)],
            ),
            (
                "test.cs",
                "class Runner { int Run() => 0; }",
                &[("Runner", Kind::Class)],
            ),
            (
                "test.ex",
                "defmodule Runner do\n  def run(), do: 0\nend\n",
                &[("run", Kind::Function)],
            ),
            (
                "test.go",
                "package main\n\ntype Runner struct { count int }\nfunc (r Runner) run() int { return r.count }\n",
                &[("Runner", Kind::Struct), ("run", Kind::Method)],
            ),
            (
                "Test.java",
                "class Test { int run() { return 0; } }",
                &[("run", Kind::Method)],
            ),
            (
                "test.jsx",
                "function Screen() { return <main />; }",
                &[("Screen", Kind::Function)],
            ),
            (
                "test.kt",
                "fun run(): Int { return 0 }\n",
                &[("run", Kind::Function)],
            ),
            (
                "test.lua",
                "local function run() return 0 end",
                &[("run", Kind::Function)],
            ),
            (
                "guide.mdx",
                "Préface.\n\n# Guide\n\n```text\n# Fixture\n```\n",
                &[("Guide", Kind::Heading)],
            ),
            (
                "test.php",
                "<?php function run(): int { return 0; }",
                &[("run", Kind::Function)],
            ),
            (
                "test.PY",
                "def run():\n    return 0\n",
                &[("run", Kind::Function)],
            ),
            (
                "test.rb",
                "class Runner\n  def run\n    0\n  end\nend\n",
                &[("run", Kind::Method)],
            ),
            (
                "test.rs",
                "fn run() -> u64 { 0 }",
                &[("run", Kind::Function)],
            ),
            (
                "test.scala",
                "object Runner { def run(): Int = 0 }",
                &[("Runner", Kind::Object)],
            ),
            (
                "test.swift",
                "func run() -> Int { return 0 }\n",
                &[("run", Kind::Function)],
            ),
            (
                "test.tsx",
                "function Screen(): React.JSX.Element { return <main />; }",
                &[("Screen", Kind::Function)],
            ),
            (
                "test.ts",
                "interface Runner { run(): number; }",
                &[("Runner", Kind::Interface)],
            ),
            (
                "test.zig",
                "pub fn run() i32 { return 0; }\n",
                &[("run", Kind::Function)],
            ),
        ];
        for (path, source, expected) in fixtures {
            let report = extract_file(Path::new(path), source, BUDGET, count_characters)
                .unwrap_or_else(|error| panic!("{path}: {error}"));
            assert!(!report.has_syntax_errors, "{path}");
            let mut covered = vec![false; source.len()];
            for chunk in &report.chunks {
                let range = chunk.start_byte..chunk.end_byte;
                assert_eq!(
                    chunk.tokens,
                    count_characters(&chunk.document_title, &source[range.clone()]).unwrap(),
                    "{path}: {range:?}",
                );
                assert!(chunk.tokens <= BUDGET, "{path}: {range:?}");
                covered[range].fill(true);
            }
            for (start, character) in source.char_indices().filter(|(_, c)| !c.is_whitespace()) {
                let end = start + character.len_utf8();
                assert!(
                    covered[start..end].iter().all(|&byte| byte),
                    "{path}: {start} ({character:?})"
                );
            }
            for &(name, kind) in expected {
                assert!(
                    report
                        .chunks
                        .iter()
                        .any(|chunk| chunk.name == name && chunk.kind == kind),
                    "{path} should contain {kind:?} {name}",
                );
            }
        }
    }

    #[test]
    fn function_locals_are_not_declarations() {
        for (path, source, member) in [
            (
                "test.go",
                "package main\n\nconst Limit = 1\n\nfunc run() int {\n\tconst local = 2\n\tvar other = local\n\treturn other\n}\n",
                "Limit",
            ),
            (
                "test.kt",
                "val limit = 1\nclass Runner {\n    val count = 0\n    fun run(): Int {\n        val local = 2\n        var other = local\n        return other\n    }\n}\n",
                "count",
            ),
            (
                "test.scala",
                "object Runner {\n  val count = 0\n  def run(): Int = {\n    val local = 2\n    var other = local\n    other\n  }\n}\n",
                "count",
            ),
            (
                "test.swift",
                "struct Runner {\n    var count = 0\n    func run() -> Int {\n        let local = 2\n        var other = local\n        return other\n    }\n}\n",
                "count",
            ),
        ] {
            let report = extract_file(Path::new(path), source, 2048, count_characters).unwrap();
            assert!(!report.has_syntax_errors, "{path}");
            let names: Vec<_> = report
                .chunks
                .iter()
                .map(|chunk| chunk.name.as_str())
                .collect();
            assert!(names.contains(&member), "{path}: {names:?}");
            assert!(
                !names.iter().any(|name| ["local", "other"].contains(name)),
                "{path}: {names:?}"
            );
        }
    }

    #[test]
    fn consecutive_imports_share_one_text_window() {
        for (path, source, imports) in [
            (
                "test.c",
                "#include <stdio.h>\n#include \"run.h\"\n\nint run(void) { return 0; }\n",
                "#include <stdio.h>\n#include \"run.h\"\n\n",
            ),
            (
                "test.go",
                "package main\n\nimport (\n\t\"fmt\"\n\t\"os\"\n)\n\nfunc run() {}\n",
                "\n\nimport (\n\t\"fmt\"\n\t\"os\"\n)\n\n",
            ),
            (
                "test.zig",
                "const std = @import(\"std\");\nconst run = @import(\"run.zig\");\n\npub fn main() void {}\n",
                "const std = @import(\"std\");\nconst run = @import(\"run.zig\");\n\n",
            ),
        ] {
            let report = extract_file(Path::new(path), source, 2048, count_characters).unwrap();
            assert!(!report.has_syntax_errors, "{path}");
            let text: Vec<_> = report
                .chunks
                .iter()
                .filter(|chunk| chunk.kind != Kind::Function && chunk.kind != Kind::Module)
                .map(|chunk| (chunk.kind, &source[chunk.start_byte..chunk.end_byte]))
                .collect();
            assert_eq!(text, [(Kind::Text, imports)], "{path}");
        }
    }

    #[test]
    fn indexes_uncovered_text_and_recovers_files_without_declarations() {
        let source = "import café\n\ndef run():\n    return café.load()\n\nrun()\n";
        let report = extract_file(Path::new("test.py"), source, 2048, count_characters).unwrap();
        let ranges: Vec<_> = report
            .chunks
            .iter()
            .map(|chunk| (chunk.kind, &source[chunk.start_byte..chunk.end_byte]))
            .collect();
        assert_eq!(
            ranges,
            [
                (Kind::Text, "import café\n\n"),
                (Kind::Function, "def run():\n    return café.load()"),
                (Kind::Text, "\n\nrun()\n"),
            ]
        );
        let invalid =
            extract_file(Path::new("broken.py"), "def (\n", 2048, count_characters).unwrap();
        assert!(invalid.has_syntax_errors);
        assert_eq!(invalid.chunks.len(), 1);
        assert_eq!(invalid.chunks[0].kind, Kind::Text);
    }

    #[test]
    fn chunks_declarations_with_oversized_titles() {
        const BUDGET: usize = 24;
        let heading = "éclair ".repeat(30);
        let key = "波".repeat(30);
        for (path, source, kind) in [
            (
                "guide.md",
                format!("# {heading}\n\nA paragraph.\n"),
                Kind::Heading,
            ),
            (
                "test.js",
                format!("const api = {{ \"{key}\": () => 0 }};"),
                Kind::Method,
            ),
        ] {
            let report = extract_file(Path::new(path), &source, BUDGET, count_characters)
                .unwrap_or_else(|error| panic!("{path}: {error}"));
            assert!(!report.has_syntax_errors, "{path}");
            assert!(report.chunks.iter().all(|chunk| chunk.tokens <= BUDGET));
            let structured: Vec<_> = report
                .chunks
                .iter()
                .filter(|chunk| chunk.kind == kind)
                .collect();
            assert!(structured.len() > 1, "{path}");
            assert!(structured.iter().all(|chunk| chunk.document_title == path));
        }
    }

    #[test]
    fn chunks_text_under_an_oversized_filename() {
        const BUDGET: usize = 24;
        let filename = format!("{}.py", "long_module_name_".repeat(3));
        let source = "import os\nimport sys\n";
        let report = extract_file(Path::new(&filename), source, BUDGET, count_characters).unwrap();
        assert!(!report.chunks.is_empty());
        assert!(report.chunks.iter().all(|chunk| chunk.tokens <= BUDGET
            && chunk.kind == Kind::Text
            && chunk.name == filename
            && chunk.document_title.is_empty()));
    }

    #[test]
    fn markdown_sections_cover_their_own_content_with_parent_context() {
        let source = "# Parent\n\n## Child\n\nChild prose.\n\n### Leaf\n\nLeaf prose.\n";
        let report = extract_file(Path::new("guide.md"), source, 2048, count_characters).unwrap();
        let sections: Vec<_> = report
            .chunks
            .iter()
            .map(|chunk| {
                (
                    chunk.document_title.as_str(),
                    &source[chunk.start_byte..chunk.end_byte],
                )
            })
            .collect();
        assert_eq!(
            sections,
            [
                ("Parent", "# Parent\n\n"),
                ("Parent > Child", "## Child\n\nChild prose.\n\n"),
                ("Parent > Child > Leaf", "### Leaf\n\nLeaf prose.\n"),
            ]
        );

        let small = extract_file(Path::new("guide.md"), source, 24, count_characters).unwrap();
        assert!(
            small
                .chunks
                .iter()
                .any(|chunk| chunk.document_title == "Child")
        );
        assert!(
            small
                .chunks
                .iter()
                .any(|chunk| chunk.document_title == "Leaf")
        );
    }

    #[test]
    fn serializes_atx_and_setext_heading_levels() {
        for (source, level) in [
            ("Introduction\n============\n", 1),
            ("Overview\n--------\n", 2),
            ("###### Detail\n", 6),
        ] {
            let report =
                extract_file(Path::new("guide.md"), source, 2048, count_characters).unwrap();
            let json = serde_json::to_value(report).unwrap();
            assert_eq!(json["chunks"][0]["kind"], "heading");
            assert_eq!(json["chunks"][0]["heading_level"], level);
        }
    }

    #[test]
    fn preserves_prose_sections_and_ignores_fenced_headings() {
        let source = "Overview\n========\n\nRead the guide.\n\n```text\n# Example only\n```\n\n## Next step\n\nMore details.\n";
        let report = extract_file(Path::new("guide.md"), source, 2048, count_characters).unwrap();
        let headings: Vec<_> = report
            .chunks
            .iter()
            .filter(|chunk| chunk.kind == Kind::Heading)
            .map(|chunk| (chunk.name.as_str(), chunk.start_line))
            .collect();
        assert_eq!(headings, [("Overview", 1), ("Next step", 10)]);
    }

    #[test]
    fn reports_nested_declarations_and_utf8_ranges() {
        let source = "// é\ntrait Greeter {\n    fn greet();\n}\nfn café() {}\n";
        let report = extract(source, 2048, count_characters).unwrap();
        assert!(!report.has_syntax_errors);
        let chunks = report.chunks;
        assert_eq!(chunks.len(), 3);
        assert_eq!(chunks[0].name, "Greeter");
        assert_eq!((chunks[0].start_line, chunks[0].end_line), (2, 4));
        assert_eq!(chunks[1].name, "greet");
        assert_eq!(chunks[2].name, "café");
        assert_eq!(
            &source[chunks[2].start_byte..chunks[2].end_byte],
            "fn café() {}"
        );
    }

    #[test]
    fn flags_recovered_syntax_errors() {
        let report = extract("fn complete() {}\nfn broken(", 2048, count_characters).unwrap();
        assert!(report.has_syntax_errors);
        assert_eq!(report.chunks[0].name, "complete");
        assert!(!report.chunks[0].declaration_has_syntax_errors);
        let recovered = extract("fn half() { let x = ;\n}", 2048, count_characters).unwrap();
        assert!(recovered.chunks[0].declaration_has_syntax_errors);
    }

    #[test]
    fn favors_ast_boundaries_near_the_middle() {
        let source = "fn f() {\n    let x = 0;\n    let y = 1;\n}";
        let report = extract(source, 26, count_characters).unwrap();
        let chunks = report.chunks;
        assert_eq!(chunks.len(), 2);
        assert_eq!(chunks[0].end_byte, source.find("0;").unwrap() + 2);
        assert_eq!(chunks[0].end_line, 2);
        assert_eq!(chunks[1].start_line, 2);
        assert_eq!(chunks[1].document_title, "fn f()");
    }

    #[test]
    fn splits_a_long_leaf_at_utf8_boundaries_without_losing_bytes() {
        let source = format!("fn f() {{ let _ = \"{}\"; }}", "🌊".repeat(100));
        let chunks = extract(&source, 20, count_characters).unwrap().chunks;
        assert!(chunks.len() > 1);
        let mut next = 0;
        for chunk in chunks {
            assert_eq!(chunk.declaration_start_byte, Some(0));
            assert_eq!(chunk.start_byte, next);
            let text = &source[chunk.start_byte..chunk.end_byte];
            assert_eq!(
                chunk.tokens,
                count_characters(&chunk.document_title, text).unwrap()
            );
            assert!(chunk.tokens <= 20);
            next = chunk.end_byte;
        }
        assert_eq!(next, source.len());
    }

    #[test]
    fn falls_back_to_the_name_for_a_single_expensive_character() {
        let source = format!("fn f() {{ let _ = \"{}🌊\"; }}", "a".repeat(40));
        let report = extract(&source, 20, |title, text| {
            let ordinary = count_characters(title, text)?;
            let extra = if title != "f" && text.contains('🌊') {
                20
            } else {
                0
            };
            Ok(ordinary + extra)
        })
        .unwrap();

        let wave = report
            .chunks
            .iter()
            .find(|chunk| &source[chunk.start_byte..chunk.end_byte] == "🌊")
            .unwrap();
        assert_eq!(wave.document_title, "f");
        assert_eq!(wave.tokens, 2);
        assert!(
            report
                .chunks
                .iter()
                .any(|chunk| chunk.document_title == "fn f()")
        );
    }

    #[test]
    fn rejects_a_budget_that_cannot_fit_the_prompt_and_one_character() {
        let err = extract("fn example() {}", 7, |title, text| {
            Ok(count_characters(title, text)? + 7)
        })
        .err()
        .unwrap();
        assert!(err.to_string().contains("cannot fit declaration"));
    }
}
