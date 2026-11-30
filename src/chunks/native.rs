use tree_sitter::Node;

use super::{Declaration, Kind};
use crate::source::SourceKind;

pub(super) fn declaration<'tree, 'src>(
    language: SourceKind,
    node: Node<'tree>,
    source: &'src str,
) -> Option<Declaration<'tree, 'src>> {
    match language {
        SourceKind::C | SourceKind::Cpp => c_declaration(node, source),
        SourceKind::Go => go_declaration(node, source),
        SourceKind::Zig => zig_declaration(node, source),
        _ => None,
    }
}

fn child_of_kind<'tree>(node: Node<'tree>, kind: &str) -> Option<Node<'tree>> {
    node.children(&mut node.walk())
        .find(|child| child.kind() == kind)
}

fn module<'tree, 'src>(
    node: Node<'tree>,
    path: Node<'tree>,
    source: &'src str,
) -> Option<Declaration<'tree, 'src>> {
    let name = source
        .get(path.byte_range())?
        .trim_matches(['"', '<', '>', '`']);
    (!name.is_empty()).then_some(Declaration {
        kind: Kind::Module,
        node,
        name,
        body: None,
    })
}

fn go_declaration<'tree, 'src>(
    node: Node<'tree>,
    source: &'src str,
) -> Option<Declaration<'tree, 'src>> {
    let kind = match node.kind() {
        "import_spec" => return module(node, node.child_by_field_name("path")?, source),
        "package_clause" => {
            return Declaration::named(
                Kind::Module,
                node,
                child_of_kind(node, "package_identifier")?,
                source,
            );
        }
        "function_declaration" => Kind::Function,
        "method_declaration" | "method_elem" => Kind::Method,
        "const_spec" if go_package_scope(node) => Kind::Constant,
        "var_spec" if go_package_scope(node) => Kind::Property,
        "type_alias" => Kind::TypeAlias,
        "type_spec" => {
            let ty = node.child_by_field_name("type")?;
            let kind = match ty.kind() {
                "struct_type" => Kind::Struct,
                "interface_type" => Kind::Interface,
                _ => Kind::TypeAlias,
            };
            let mut declaration =
                Declaration::named(kind, node, node.child_by_field_name("name")?, source)?;
            declaration.body =
                child_of_kind(ty, "field_declaration_list").or_else(|| child_of_kind(ty, "{"));
            return Some(declaration);
        }
        _ => return None,
    };
    Declaration::named(kind, node, node.child_by_field_name("name")?, source)
}

fn go_package_scope(spec: Node<'_>) -> bool {
    std::iter::successors(spec.parent(), Node::parent)
        .find(|node| {
            !matches!(
                node.kind(),
                "const_declaration" | "var_declaration" | "var_spec_list"
            )
        })
        .is_some_and(|node| node.kind() == "source_file")
}

fn c_declaration<'tree, 'src>(
    node: Node<'tree>,
    source: &'src str,
) -> Option<Declaration<'tree, 'src>> {
    let declaration_node = node
        .parent()
        .filter(|parent| parent.kind() == "template_declaration")
        .unwrap_or(node);
    let (kind, name) = match node.kind() {
        "function_definition" | "declaration" | "field_declaration" => {
            let declarator = node.child_by_field_name("declarator")?;
            let (callable, name) = c_declarator_name(declarator)?;
            if !callable {
                return None;
            }
            let kind = if node.kind() == "field_declaration"
                || declaration_node
                    .parent()
                    .is_some_and(|parent| parent.kind() == "field_declaration_list")
            {
                Kind::Method
            } else {
                Kind::Function
            };
            (kind, name)
        }
        "type_definition" => {
            let (_, name) = c_declarator_name(node.child_by_field_name("declarator")?)?;
            (Kind::TypeAlias, name)
        }
        "alias_declaration" => (Kind::TypeAlias, node.child_by_field_name("name")?),
        "preproc_include" => return module(node, node.child_by_field_name("path")?, source),
        "preproc_def" | "preproc_function_def" => {
            (Kind::Constant, node.child_by_field_name("name")?)
        }
        "namespace_definition" => {
            let Some(name) = node.child_by_field_name("name") else {
                return Some(Declaration {
                    kind: Kind::Namespace,
                    node,
                    name: "anonymous namespace",
                    body: node.child_by_field_name("body"),
                });
            };
            (Kind::Namespace, name)
        }
        "struct_specifier" | "class_specifier" | "enum_specifier" | "union_specifier" => {
            if node.child_by_field_name("body").is_none()
                && !node.parent().is_some_and(|parent| {
                    matches!(
                        parent.kind(),
                        "translation_unit" | "declaration_list" | "template_declaration"
                    )
                })
            {
                return None;
            }
            let kind = match node.kind() {
                "struct_specifier" => Kind::Struct,
                "class_specifier" => Kind::Class,
                "enum_specifier" => Kind::Enum,
                _ => Kind::Union,
            };
            (kind, node.child_by_field_name("name")?)
        }
        _ => return None,
    };
    let mut declaration = Declaration::named(kind, node, name, source)?;
    declaration.node = declaration_node;
    Some(declaration)
}

fn c_declarator_name(mut declarator: Node<'_>) -> Option<(bool, Node<'_>)> {
    let mut callable = false;
    loop {
        match declarator.kind() {
            "function_declarator" => callable = true,
            // The innermost operator binds first. A pointer to a function is a variable.
            "pointer_declarator" | "reference_declarator" | "array_declarator" => callable = false,
            "identifier" | "field_identifier" | "type_identifier" | "destructor_name"
            | "operator_name" | "template_function" | "template_method" => {
                return Some((callable, declarator));
            }
            "qualified_identifier" => {
                let mut name = declarator;
                while name.kind() == "qualified_identifier" {
                    name = name.child_by_field_name("name")?;
                }
                return Some((callable || name.kind() == "operator_cast", declarator));
            }
            "operator_cast" => return Some((true, declarator)),
            "attributed_declarator" | "parenthesized_declarator" => {}
            _ => return None,
        }
        declarator = declarator.child_by_field_name("declarator").or_else(|| {
            declarator
                .named_children(&mut declarator.walk())
                .find(|child| {
                    matches!(
                        child.kind(),
                        "identifier"
                            | "field_identifier"
                            | "type_identifier"
                            | "qualified_identifier"
                            | "destructor_name"
                            | "operator_name"
                            | "function_declarator"
                            | "pointer_declarator"
                            | "reference_declarator"
                            | "array_declarator"
                            | "attributed_declarator"
                            | "parenthesized_declarator"
                    )
                })
        })?;
    }
}

fn zig_declaration<'tree, 'src>(
    node: Node<'tree>,
    source: &'src str,
) -> Option<Declaration<'tree, 'src>> {
    match node.kind() {
        "function_declaration" => Declaration::named(
            Kind::Function,
            node,
            node.child_by_field_name("name")?,
            source,
        ),
        "variable_declaration" => {
            if let Some(call) = child_of_kind(node, "builtin_function") {
                let identifier = child_of_kind(call, "builtin_identifier")?;
                if source.get(identifier.byte_range())? == "@import" {
                    let args = child_of_kind(call, "arguments")?;
                    return module(node, child_of_kind(args, "string")?, source);
                }
            }
            let (kind, container) = node.named_children(&mut node.walk()).find_map(|child| {
                let kind = match child.kind() {
                    "struct_declaration" => Kind::Struct,
                    "enum_declaration" | "error_set_declaration" => Kind::Enum,
                    "union_declaration" => Kind::Union,
                    "opaque_declaration" => Kind::TypeAlias,
                    _ => return None,
                };
                Some((kind, child))
            })?;
            let name = child_of_kind(node, "identifier")?;
            let mut declaration = Declaration::named(kind, node, name, source)?;
            declaration.body = child_of_kind(container, "{");
            Some(declaration)
        }
        "container_field" => Declaration::named(
            Kind::Property,
            node,
            node.child_by_field_name("name")?,
            source,
        ),
        "test_declaration" => {
            let body = child_of_kind(node, "block");
            let name = child_of_kind(node, "string")
                .or_else(|| child_of_kind(node, "identifier"))
                .and_then(|name| source.get(name.byte_range()))
                .map(|name| {
                    name.strip_prefix('"')
                        .and_then(|name| name.strip_suffix('"'))
                        .unwrap_or(name)
                })
                .filter(|name| !name.is_empty())
                .unwrap_or("test");
            Some(Declaration {
                kind: Kind::Test,
                node,
                name,
                body,
            })
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use tree_sitter::Parser;

    use super::*;

    fn parse(language: SourceKind, source: &str) -> tree_sitter::Tree {
        let mut parser = Parser::new();
        parser
            .set_language(&super::super::grammar(language).unwrap())
            .unwrap();
        let tree = parser.parse(source, None).unwrap();
        assert!(
            !tree.root_node().has_error(),
            "{}",
            tree.root_node().to_sexp(),
        );
        tree
    }

    #[test]
    fn c_declarators_distinguish_function_pointers_from_named_functions() {
        let source =
            "int *allocate(int size);\nint (*callback)(int size);\nint (*factory(void))(int n);";
        let tree = parse(SourceKind::C, source);
        let root = tree.root_node();
        let names: Vec<_> = root
            .named_children(&mut root.walk())
            .filter_map(|node| declaration(SourceKind::C, node, source))
            .map(|declaration| declaration.name)
            .collect();
        assert_eq!(names, ["allocate", "factory"]);
    }

    #[test]
    fn cpp_member_templates_are_methods() {
        let source = "struct Runner { template <typename T> T run() { return T(); } };";
        let tree = parse(SourceKind::Cpp, source);
        let class = tree.root_node().named_child(0).unwrap();
        let body = class.child_by_field_name("body").unwrap();
        let template = child_of_kind(body, "template_declaration").unwrap();
        let function = child_of_kind(template, "function_definition").unwrap();
        let declaration = declaration(SourceKind::Cpp, function, source).unwrap();
        assert_eq!(declaration.kind, Kind::Method);
        assert_eq!(declaration.node, template);
    }

    #[test]
    fn cpp_templates_keep_the_wrapper_and_the_inner_body() {
        let source = "template <typename T> T value() { return T(); }";
        let tree = parse(SourceKind::Cpp, source);
        let template = tree.root_node().named_child(0).unwrap();
        let function = child_of_kind(template, "function_definition").unwrap();
        let declaration = declaration(SourceKind::Cpp, function, source).unwrap();
        assert_eq!(declaration.name, "value");
        assert_eq!(declaration.node.byte_range(), 0..source.len());
        assert_eq!(declaration.body.unwrap().kind(), "compound_statement");
    }
}
