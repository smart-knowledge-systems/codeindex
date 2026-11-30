use std::error::Error;
use std::io;
use std::ops::Range;
use std::path::Path;

use gemlet::{FullTokenizer, Input};
use serde::Serialize;
use tree_sitter::{Node, Parser};

use crate::source::SourceKind;

#[derive(Serialize)]
pub(super) struct ChunkReport {
    pub(super) has_syntax_errors: bool,
    pub(super) chunks: Vec<Chunk>,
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
    pub(super) document_title: String,
    declaration_has_syntax_errors: bool,
    declaration_start_byte: usize,
    pub(super) start_byte: usize,
    pub(super) end_byte: usize,
    pub(super) start_line: usize,
    pub(super) end_line: usize,
    tokens: usize,
}

#[derive(Clone, Copy, Serialize)]
#[serde(rename_all = "snake_case")]
enum Kind {
    Function,
    Struct,
    Enum,
    Trait,
    Union,
    TypeAlias,
    Text,
}

impl Kind {
    fn of(node: Node<'_>) -> Option<Self> {
        Some(match node.kind() {
            "function_item" | "function_signature_item" => Self::Function,
            "struct_item" => Self::Struct,
            "enum_item" => Self::Enum,
            "trait_item" => Self::Trait,
            "union_item" => Self::Union,
            "type_item" => Self::TypeAlias,
            _ => return None,
        })
    }
}

struct Boundary {
    byte: usize,
    depth: usize,
}

fn ast_boundaries(declaration: Node<'_>) -> Vec<Boundary> {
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
                .filter(|child| !child.is_missing())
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
    declaration_start_byte: usize,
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

    fn declaration(&mut self, declaration: Node<'_>) -> Result<(), Box<dyn Error>> {
        let (Some(kind), Some(name)) = (
            Kind::of(declaration),
            declaration.child_by_field_name("name"),
        ) else {
            return Ok(());
        };
        if name.is_missing() {
            return Ok(());
        }
        let name = &self.source[name.byte_range()];
        let mut pending = vec![declaration.byte_range()];
        let mut boundaries = None;
        let mut continuation_title = None;
        let context = ChunkContext {
            kind,
            name,
            declaration_start_byte: declaration.start_byte(),
            declaration_has_syntax_errors: declaration.has_error(),
        };
        while let Some(range) = pending.pop() {
            let text = &self.source[range.clone()];
            let mut title = if range.start == declaration.start_byte() {
                name
            } else {
                continuation_title.as_deref().unwrap_or(name)
            };
            let mut tokens = (self.count_tokens)(title, text)?;
            if tokens > self.max_tokens && title != name && text.chars().nth(1).is_none() {
                title = name;
                tokens = (self.count_tokens)(title, text)?;
            }
            if tokens <= self.max_tokens {
                self.push_chunk(range, &context, title, tokens);
                continue;
            }
            if boundaries.is_none() {
                continuation_title = self.continuation_title(declaration)?;
            }
            let boundaries = boundaries.get_or_insert_with(|| ast_boundaries(declaration));
            let cut = split_point(self.source, &range, boundaries).ok_or_else(|| {
                io::Error::other(format!(
                    "cannot fit declaration at byte {} in {} tokens with its document prompt",
                    declaration.start_byte(),
                    self.max_tokens,
                ))
            })?;
            pending.extend([cut..range.end, range.start..cut]);
        }
        Ok(())
    }

    fn continuation_title(&self, declaration: Node<'_>) -> gemlet::Result<Option<String>> {
        let Some(body) = declaration
            .child_by_field_name("body")
            .filter(|body| !body.is_missing())
        else {
            return Ok(None);
        };
        let mut comments = Vec::new();
        let mut pending = vec![declaration];
        while let Some(node) = pending.pop() {
            if matches!(node.kind(), "line_comment" | "block_comment") {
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
        if signature.is_empty() || (self.count_tokens)(&signature, "x")? > self.max_tokens / 2 {
            return Ok(None);
        }
        Ok(Some(signature))
    }
}

pub(super) fn extract_file(
    path: &Path,
    source: &str,
    max_tokens: usize,
    count_tokens: impl Fn(&str, &str) -> gemlet::Result<usize>,
) -> Result<ChunkReport, Box<dyn Error>> {
    match SourceKind::for_path(path) {
        Some(SourceKind::Rust) => extract(source, max_tokens, count_tokens),
        Some(SourceKind::Text) => {
            let title = path.file_name().unwrap_or_default().to_string_lossy();
            extract_text(source, &title, max_tokens, count_tokens)
        }
        None => {
            Err(io::Error::other("chunks requires a supported source or documentation file").into())
        }
    }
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
    if !source.trim().is_empty() {
        let context = ChunkContext {
            kind: Kind::Text,
            name: title,
            declaration_start_byte: 0,
            declaration_has_syntax_errors: false,
        };
        let boundaries: Vec<_> = chunker
            .line_starts
            .iter()
            .skip(1)
            .map(|&byte| Boundary { byte, depth: 0 })
            .collect();
        let mut pending: Vec<_> = std::iter::once(0..source.len()).collect();
        while let Some(range) = pending.pop() {
            let tokens = (chunker.count_tokens)(title, &source[range.clone()])?;
            if tokens <= max_tokens {
                chunker.push_chunk(range, &context, title, tokens);
                continue;
            }
            let cut = split_point(source, &range, &boundaries).ok_or_else(|| {
                io::Error::other("cannot fit source text with its document prompt")
            })?;
            pending.extend([cut..range.end, range.start..cut]);
        }
    }
    Ok(ChunkReport {
        has_syntax_errors: false,
        chunks: chunker.chunks,
    })
}

fn extract(
    source: &str,
    max_tokens: usize,
    count_tokens: impl Fn(&str, &str) -> gemlet::Result<usize>,
) -> Result<ChunkReport, Box<dyn Error>> {
    let mut parser = Parser::new();
    parser.set_language(&tree_sitter_rust::LANGUAGE.into())?;
    let tree = parser
        .parse(source, None)
        .ok_or_else(|| io::Error::other("could not parse Rust source"))?;
    let mut chunker = Chunker {
        source,
        line_starts: line_starts(source),
        max_tokens,
        count_tokens,
        chunks: Vec::new(),
    };

    let mut cursor = tree.walk();
    loop {
        chunker.declaration(cursor.node())?;
        if cursor.goto_first_child() {
            continue;
        }
        while !cursor.goto_next_sibling() {
            if !cursor.goto_parent() {
                return Ok(ChunkReport {
                    has_syntax_errors: tree.root_node().has_error(),
                    chunks: chunker.chunks,
                });
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn count_characters(title: &str, text: &str) -> gemlet::Result<usize> {
        Ok(title.chars().count() + text.chars().count())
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
            assert_eq!(chunk.declaration_start_byte, 0);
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
        let err = extract("fn example() {}", 7, count_characters)
            .err()
            .unwrap();
        assert!(err.to_string().contains("cannot fit declaration"));
    }
}
