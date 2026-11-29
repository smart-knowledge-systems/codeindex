use std::error::Error;
use std::io;

use serde::Serialize;
use tree_sitter::{Node, Parser};

#[derive(Serialize)]
pub(super) struct ChunkReport {
    has_syntax_errors: bool,
    chunks: Vec<Chunk>,
}

#[derive(Serialize)]
struct Chunk {
    name: String,
    kind: Kind,
    start_byte: usize,
    end_byte: usize,
    start_line: usize,
    end_line: usize,
}

#[derive(Serialize)]
#[serde(rename_all = "snake_case")]
enum Kind {
    Function,
    Struct,
    Enum,
    Trait,
    Union,
    TypeAlias,
}

impl Chunk {
    fn from_node(node: Node<'_>, source: &str) -> Option<Self> {
        let kind = match node.kind() {
            "function_item" | "function_signature_item" => Kind::Function,
            "struct_item" => Kind::Struct,
            "enum_item" => Kind::Enum,
            "trait_item" => Kind::Trait,
            "union_item" => Kind::Union,
            "type_item" => Kind::TypeAlias,
            _ => return None,
        };
        let name = node.child_by_field_name("name")?;
        if name.is_missing() {
            return None;
        }
        let start = node.start_position();
        let end = node.end_position();
        Some(Self {
            name: source[name.byte_range()].to_owned(),
            kind,
            start_byte: node.start_byte(),
            end_byte: node.end_byte(),
            start_line: start.row + 1,
            end_line: end.row + usize::from(end.column > 0),
        })
    }
}

pub(super) fn extract(source: &str) -> Result<ChunkReport, Box<dyn Error>> {
    let mut parser = Parser::new();
    parser.set_language(&tree_sitter_rust::LANGUAGE.into())?;
    let tree = parser
        .parse(source, None)
        .ok_or_else(|| io::Error::other("could not parse Rust source"))?;
    let mut report = ChunkReport {
        has_syntax_errors: tree.root_node().has_error(),
        chunks: Vec::new(),
    };

    let mut cursor = tree.walk();
    loop {
        if let Some(chunk) = Chunk::from_node(cursor.node(), source) {
            report.chunks.push(chunk);
        }
        if cursor.goto_first_child() {
            continue;
        }
        while !cursor.goto_next_sibling() {
            if !cursor.goto_parent() {
                return Ok(report);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reports_nested_declarations_and_utf8_ranges() {
        let source = "// é\ntrait Greeter {\n    fn greet();\n}\nfn café() {}\n";
        let report = extract(source).unwrap();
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
        let report = extract("fn complete() {}\nfn broken(").unwrap();
        assert!(report.has_syntax_errors);
        assert_eq!(report.chunks[0].name, "complete");
    }
}
