//! Test cases of JavaScript and TypeScript runners, which are calls rather than declarations.

use std::error::Error;
use std::ops::Range;
use std::path::Path;

use tree_sitter::{Node, Parser};

use super::{grammar, references};
use crate::graph::Reference;
use crate::source::SourceKind;

/// One `test("title", ...)` call in any of its forms.
pub(crate) struct TestCase {
    /// Its title after those of the groups around it.
    pub(crate) name: String,
    pub(crate) bytes: Range<usize>,
    /// One-based and inclusive.
    pub(crate) lines: (usize, usize),
    /// A file's own references keep only the first use of a name, which would credit whatever
    /// several tests use to the first of them.
    pub(crate) references: Vec<Reference>,
}

/// The file's test cases in order. Empty for other languages.
pub(crate) fn extract(path: &Path, source: &str) -> Result<Vec<TestCase>, Box<dyn Error>> {
    let Some(language) = SourceKind::for_path(path).filter(|kind| {
        matches!(
            kind,
            SourceKind::Javascript | SourceKind::Typescript | SourceKind::Tsx
        )
    }) else {
        return Ok(Vec::new());
    };
    // Most files hold no tests, and this is cheaper than parsing them again.
    if !["test(", "it(", "test.", "it."]
        .iter()
        .any(|call| source.contains(call))
    {
        return Ok(Vec::new());
    }
    let mut parser = Parser::new();
    parser.set_language(&grammar(language).ok_or("source has no syntax grammar")?)?;
    let tree = parser.parse(source, None).ok_or("could not parse source")?;

    let mut cases = Vec::new();
    // Titles of the groups around the cursor, with the byte where each group ends.
    let mut groups: Vec<(usize, String)> = Vec::new();
    let mut cursor = tree.walk();
    loop {
        let node = cursor.node();
        groups.retain(|(end, _)| node.start_byte() < *end);
        let found = call(node, source);
        let is_case = matches!(found, Some(Call::Case(_)));
        match found {
            Some(Call::Case(title)) => {
                let titles = groups.iter().map(|(_, title)| title.as_str());
                cases.push(TestCase {
                    name: titles
                        .chain([title.as_str()])
                        .collect::<Vec<_>>()
                        .join(" > "),
                    bytes: node.byte_range(),
                    lines: (node.start_position().row + 1, node.end_position().row + 1),
                    references: references::extract(language, node, source),
                });
            }
            Some(Call::Group(Some(title))) => groups.push((node.end_byte(), title)),
            Some(Call::Group(None)) | None => {}
        }
        if !is_case && cursor.goto_first_child() {
            continue;
        }
        while !cursor.goto_next_sibling() {
            if !cursor.goto_parent() {
                return Ok(cases);
            }
        }
    }
}

enum Call {
    Case(String),
    Group(Option<String>),
}

fn call(node: Node<'_>, source: &str) -> Option<Call> {
    if node.kind() != "call_expression" {
        return None;
    }
    let text = |node: Node<'_>| &source[node.byte_range()];
    // From `it.skip.each(table)` down to `it`, through each modifier.
    let mut modifiers = Vec::new();
    let mut callee = node.child_by_field_name("function")?;
    let base = loop {
        callee = match callee.kind() {
            "identifier" => break text(callee),
            "call_expression" => callee.child_by_field_name("function")?,
            "member_expression" => {
                modifiers.push(text(callee.child_by_field_name("property")?));
                callee.child_by_field_name("object")?
            }
            _ => return None,
        };
    };
    let arguments = node.child_by_field_name("arguments")?;
    let arguments: Vec<_> = arguments
        .named_children(&mut arguments.walk())
        .filter(|argument| argument.kind() != "comment")
        .collect();
    let first = *arguments.first()?;
    let is_function =
        |node: &Node<'_>| matches!(node.kind(), "arrow_function" | "function_expression");
    let is_literal = matches!(first.kind(), "string" | "template_string");
    let title = (!is_function(&first)).then(|| {
        let title = text(first);
        let title = if is_literal {
            title.trim_matches(['"', '\'', '`'])
        } else {
            title
        };
        title.split_whitespace().collect::<Vec<_>>().join(" ")
    });
    let has_body = arguments.iter().any(is_function);
    let is_hook = modifiers.iter().any(|name| {
        matches!(
            *name,
            "beforeEach" | "beforeAll" | "afterEach" | "afterAll" | "step"
        )
    });
    match base {
        "describe" | "suite" if has_body => Some(Call::Group(title)),
        "test" | "it"
            if modifiers
                .iter()
                .any(|name| ["describe", "layer"].contains(name)) =>
        {
            has_body.then_some(Call::Group(title))
        }
        // The body can be wrapped, as in `test("title", withDatabase(...))`.
        "test" | "it" if !is_hook && arguments.len() > 1 && (is_literal || has_body) => {
            title.map(Call::Case)
        }
        _ => None,
    }
}
