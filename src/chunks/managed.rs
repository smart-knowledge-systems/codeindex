use tree_sitter::Node;

use crate::source::SourceKind;

use super::{Declaration, Kind};

pub(super) fn declaration<'tree, 'src>(
    language: SourceKind,
    node: Node<'tree>,
    source: &'src str,
) -> Option<Declaration<'tree, 'src>> {
    match language {
        SourceKind::Java => java(node, source),
        SourceKind::Csharp => csharp(node, source),
        SourceKind::Kotlin => kotlin(node, source),
        SourceKind::Scala => scala(node, source),
        SourceKind::Swift => swift(node, source),
        _ => None,
    }
}

fn first_named_child<'tree>(node: Node<'tree>, kinds: &[&str]) -> Option<Node<'tree>> {
    node.named_children(&mut node.walk())
        .find(|child| kinds.contains(&child.kind()))
}

fn named<'tree, 'src>(
    kind: Kind,
    node: Node<'tree>,
    name: Node<'tree>,
    source: &'src str,
    body_kinds: &[&str],
) -> Option<Declaration<'tree, 'src>> {
    let mut declaration = Declaration::named(kind, node, name, source)?;
    declaration.body = declaration
        .body
        .or_else(|| first_named_child(node, body_kinds));
    Some(declaration)
}

fn java<'tree, 'src>(node: Node<'tree>, source: &'src str) -> Option<Declaration<'tree, 'src>> {
    let kind = match node.kind() {
        "class_declaration" | "record_declaration" => Kind::Class,
        "interface_declaration" | "annotation_type_declaration" => Kind::Interface,
        "module_declaration" => Kind::Module,
        "enum_declaration" => Kind::Enum,
        "method_declaration"
        | "constructor_declaration"
        | "compact_constructor_declaration"
        | "annotation_type_element_declaration" => Kind::Method,
        "enum_constant" => Kind::Constant,
        "variable_declarator" => match node.parent()?.kind() {
            "field_declaration" => Kind::Property,
            "constant_declaration" => Kind::Constant,
            _ => return None,
        },
        _ => return None,
    };
    Declaration::named(kind, node, node.child_by_field_name("name")?, source)
}

fn csharp<'tree, 'src>(node: Node<'tree>, source: &'src str) -> Option<Declaration<'tree, 'src>> {
    let kind = match node.kind() {
        "class_declaration" => Kind::Class,
        "record_declaration" if has_keyword(node, "struct") => Kind::Struct,
        "record_declaration" => Kind::Class,
        "interface_declaration" => Kind::Interface,
        "struct_declaration" => Kind::Struct,
        "enum_declaration" => Kind::Enum,
        "namespace_declaration" | "file_scoped_namespace_declaration" => Kind::Namespace,
        "method_declaration" | "constructor_declaration" | "destructor_declaration" => Kind::Method,
        "delegate_declaration" => Kind::TypeAlias,
        "property_declaration" | "event_declaration" => Kind::Property,
        "enum_member_declaration" => Kind::Constant,
        "local_function_statement" => Kind::Function,
        "variable_declarator" => match node.parent()?.parent()?.kind() {
            "field_declaration" | "event_field_declaration" => Kind::Property,
            _ => return None,
        },
        _ => return None,
    };
    named(
        kind,
        node,
        node.child_by_field_name("name")?,
        source,
        &[
            "declaration_list",
            "accessor_list",
            "arrow_expression_clause",
        ],
    )
}

fn parent_is(node: Node<'_>, kinds: &[&str]) -> bool {
    node.parent()
        .is_some_and(|parent| kinds.contains(&parent.kind()))
}

fn has_keyword(node: Node<'_>, keyword: &str) -> bool {
    node.children(&mut node.walk())
        .any(|child| child.kind() == keyword)
}

fn kotlin<'tree, 'src>(node: Node<'tree>, source: &'src str) -> Option<Declaration<'tree, 'src>> {
    let kind = match node.kind() {
        "class_declaration" if has_keyword(node, "interface") => Kind::Interface,
        "class_declaration" if first_named_child(node, &["enum_class_body"]).is_some() => {
            Kind::Enum
        }
        "class_declaration" => Kind::Class,
        "object_declaration" => Kind::Object,
        "companion_object" => {
            if let Some(name) = kotlin_name(node) {
                return named(Kind::Object, node, name, source, &["class_body"]);
            }
            return Some(Declaration {
                kind: Kind::Object,
                node,
                name: "Companion",
                body: first_named_child(node, &["class_body"]),
            });
        }
        "function_declaration" => match node.parent().map(|parent| parent.kind()) {
            Some("class_body" | "enum_class_body") => Kind::Method,
            _ => Kind::Function,
        },
        "type_alias" => Kind::TypeAlias,
        "property_declaration"
            if parent_is(node, &["source_file", "class_body", "enum_class_body"]) =>
        {
            Kind::Property
        }
        "enum_entry" => Kind::Constant,
        _ => return None,
    };
    let owner = if node.kind() == "property_declaration" {
        first_named_child(node, &["variable_declaration"]).unwrap_or(node)
    } else {
        node
    };
    let name = if node.kind() == "type_alias" {
        node.child_by_field_name("type")?
    } else {
        kotlin_name(owner)?
    };
    named(
        kind,
        node,
        name,
        source,
        &["class_body", "enum_class_body", "function_body"],
    )
}

fn kotlin_name(node: Node<'_>) -> Option<Node<'_>> {
    node.child_by_field_name("name")
        .or_else(|| first_named_child(node, &["identifier"]))
}

fn scala<'tree, 'src>(node: Node<'tree>, source: &'src str) -> Option<Declaration<'tree, 'src>> {
    let kind = match node.kind() {
        "class_definition" => Kind::Class,
        "object_definition" => Kind::Object,
        "trait_definition" => Kind::Trait,
        "enum_definition" => Kind::Enum,
        "function_definition" | "function_declaration" => {
            match node.parent().map(|parent| parent.kind()) {
                Some("template_body" | "enum_body") => Kind::Method,
                _ => Kind::Function,
            }
        }
        "type_definition" => Kind::TypeAlias,
        "given_definition" => Kind::Implementation,
        "val_definition" | "var_definition" | "val_declaration" | "var_declaration"
            if parent_is(node, &["compilation_unit", "template_body", "enum_body"]) =>
        {
            Kind::Property
        }
        _ => return None,
    };
    let name = node
        .child_by_field_name("name")
        .or_else(|| node.child_by_field_name("pattern"))
        .or_else(|| first_named_child(node, &["identifier", "type_identifier"]))?;
    named(kind, node, name, source, &["template_body", "enum_body"])
}

fn swift<'tree, 'src>(node: Node<'tree>, source: &'src str) -> Option<Declaration<'tree, 'src>> {
    let kind = match node.kind() {
        "class_declaration" => match node.child_by_field_name("declaration_kind")?.kind() {
            "struct" => Kind::Struct,
            "enum" => Kind::Enum,
            "extension" => Kind::Implementation,
            _ => Kind::Class,
        },
        "protocol_declaration" => Kind::Interface,
        "function_declaration" => match node.parent().map(|parent| parent.kind()) {
            Some("class_body" | "enum_class_body" | "protocol_body") => Kind::Method,
            _ => Kind::Function,
        },
        "protocol_function_declaration" => Kind::Method,
        "init_declaration" | "deinit_declaration" => {
            let name = if node.kind() == "init_declaration" {
                "init"
            } else {
                "deinit"
            };
            return Some(Declaration {
                kind: Kind::Method,
                node,
                name,
                body: node
                    .child_by_field_name("body")
                    .or_else(|| first_named_child(node, &["function_body"])),
            });
        }
        "property_declaration"
            if parent_is(node, &["source_file", "class_body", "enum_class_body"]) =>
        {
            Kind::Property
        }
        "protocol_property_declaration" => Kind::Property,
        "enum_entry" => Kind::Constant,
        "typealias_declaration" | "associatedtype_declaration" => Kind::TypeAlias,
        _ => return None,
    };
    let name = node.child_by_field_name("name").or_else(|| {
        first_named_child(
            node,
            &[
                "simple_identifier",
                "type_identifier",
                "user_type",
                "pattern",
            ],
        )
    })?;
    named(
        kind,
        node,
        name,
        source,
        &[
            "class_body",
            "enum_class_body",
            "protocol_body",
            "function_body",
            "computed_property",
        ],
    )
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use super::Kind;
    use crate::chunks::extract_file;

    #[test]
    fn recognizes_members_and_language_specific_declarations() {
        let cases = [
            (
                "Example.java",
                "record Measure(int value) { Measure { assert value >= 0; } }",
                [("Measure", Kind::Class), ("Measure", Kind::Method)].as_slice(),
            ),
            (
                "Example.cs",
                "namespace Demo; record struct Measure(int Value) { int Scale => Value; }",
                &[
                    ("Demo", Kind::Namespace),
                    ("Measure", Kind::Struct),
                    ("Scale", Kind::Property),
                ],
            ),
            (
                "Example.kts",
                "interface Reader {\n    fun read(): Int\n}\nclass Measure {\n    companion object {\n        fun create() = Measure()\n    }\n}\ntypealias Measures = List<Measure>\n",
                &[
                    ("Reader", Kind::Interface),
                    ("read", Kind::Method),
                    ("Companion", Kind::Object),
                    ("create", Kind::Method),
                    ("Measures", Kind::TypeAlias),
                ],
            ),
            (
                "Example.sc",
                "trait Reader { def read(): Int }\nobject Measure { val scale = 2; type Unit = Int }",
                &[
                    ("Reader", Kind::Trait),
                    ("read", Kind::Method),
                    ("scale", Kind::Property),
                    ("Unit", Kind::TypeAlias),
                ],
            ),
            (
                "Example.swift",
                "struct Measure { var value: Int; init(_ value: Int) { self.value = value } }\nprotocol Reader { func read() -> Int }\nextension Measure { typealias Unit = Int }",
                &[
                    ("Measure", Kind::Struct),
                    ("value", Kind::Property),
                    ("init", Kind::Method),
                    ("read", Kind::Method),
                    ("Measure", Kind::Implementation),
                    ("Unit", Kind::TypeAlias),
                ],
            ),
        ];
        for (path, source, declarations) in cases {
            let report = extract_file(Path::new(path), source, 2048, |_, text| Ok(text.len()))
                .unwrap_or_else(|error| panic!("{path}: {error}"));
            assert!(!report.has_syntax_errors, "{path}");
            for (name, kind) in declarations {
                assert!(
                    report
                        .chunks
                        .iter()
                        .any(|chunk| chunk.name == *name && chunk.kind == *kind),
                    "{path}: expected {kind:?} {name}",
                );
            }
        }
    }
}
