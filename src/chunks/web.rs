use tree_sitter::Node;

use crate::source::SourceKind;

use super::{Declaration, Kind};

pub(super) fn declaration<'tree, 'src>(
    language: SourceKind,
    node: Node<'tree>,
    source: &'src str,
) -> Option<Declaration<'tree, 'src>> {
    match language {
        SourceKind::Typescript | SourceKind::Tsx | SourceKind::Javascript => {
            ecmascript(node, source)
        }
        SourceKind::Python => python(node, source),
        SourceKind::Ruby => ruby(node, source),
        SourceKind::Php => php(node, source),
        SourceKind::Lua => lua(node, source),
        SourceKind::Elixir => elixir(node, source),
        _ => None,
    }
}

fn named_child<'tree>(node: Node<'tree>, kind: &str) -> Option<Node<'tree>> {
    node.named_children(&mut node.walk())
        .find(|child| child.kind() == kind)
}

fn first_non_extra(node: Node<'_>) -> Option<Node<'_>> {
    node.named_children(&mut node.walk())
        .find(|child| !child.is_extra())
}

fn node_text<'src>(node: Node<'_>, source: &'src str) -> Option<&'src str> {
    source
        .get(node.byte_range())
        .filter(|text| !text.is_empty())
}

fn ecmascript<'tree, 'src>(
    node: Node<'tree>,
    source: &'src str,
) -> Option<Declaration<'tree, 'src>> {
    let kind = match node.kind() {
        "function_declaration" | "generator_function_declaration" | "function_signature" => {
            Kind::Function
        }
        "function_expression" | "generator_function" | "class" => {
            if expression_has_binding(node) {
                return None;
            }
            if node.kind() == "class" {
                Kind::Class
            } else {
                Kind::Function
            }
        }
        "class_declaration" | "abstract_class_declaration" => Kind::Class,
        "interface_declaration" => Kind::Interface,
        "type_alias_declaration" => Kind::TypeAlias,
        "enum_declaration" => Kind::Enum,
        "internal_module" | "module" => Kind::Namespace,
        "method_definition" | "method_signature" | "abstract_method_signature" => Kind::Method,
        "property_signature" => Kind::Property,
        "public_field_definition" | "field_definition" => {
            let name = node
                .child_by_field_name("name")
                .or_else(|| node.child_by_field_name("property"))?;
            return match node.child_by_field_name("value").and_then(binding_value) {
                Some(value) => {
                    function_binding(node, name, value, bound_kind(value, Kind::Method), source)
                }
                _ => Declaration::named(Kind::Property, node, name, source),
            };
        }
        "variable_declarator" => {
            let name = node
                .child_by_field_name("name")
                .filter(|name| name.kind() == "identifier")?;
            let value = binding_value(node.child_by_field_name("value")?)?;
            return function_binding(node, name, value, bound_kind(value, Kind::Function), source);
        }
        "pair" => {
            let name = node.child_by_field_name("key")?;
            let value = binding_value(node.child_by_field_name("value")?)?;
            return function_binding(node, name, value, bound_kind(value, Kind::Method), source);
        }
        _ => return None,
    };
    Declaration::named(kind, node, node.child_by_field_name("name")?, source)
}

fn bound_kind(value: Node<'_>, function_kind: Kind) -> Kind {
    if value.kind() == "class" {
        Kind::Class
    } else {
        function_kind
    }
}

fn expression_wrapper(node: Node<'_>) -> bool {
    matches!(
        node.kind(),
        "parenthesized_expression" | "as_expression" | "satisfies_expression"
    )
}

fn expression_has_binding(mut node: Node<'_>) -> bool {
    while let Some(parent) = node.parent() {
        match parent.kind() {
            "variable_declarator" => {
                return parent.child_by_field_name("value") == Some(node)
                    && parent
                        .child_by_field_name("name")
                        .is_some_and(|name| name.kind() == "identifier");
            }
            "field_definition" | "public_field_definition" | "pair" => {
                return parent.child_by_field_name("value") == Some(node);
            }
            _ if expression_wrapper(parent) && first_non_extra(parent) == Some(node) => {
                node = parent
            }
            _ => return false,
        }
    }
    false
}

fn binding_value(mut value: Node<'_>) -> Option<Node<'_>> {
    while expression_wrapper(value) {
        value = first_non_extra(value)?;
    }
    matches!(
        value.kind(),
        "arrow_function" | "function_expression" | "generator_function" | "class"
    )
    .then_some(value)
}

fn function_binding<'tree, 'src>(
    node: Node<'tree>,
    name: Node<'tree>,
    value: Node<'tree>,
    kind: Kind,
    source: &'src str,
) -> Option<Declaration<'tree, 'src>> {
    let mut declaration = Declaration::named(kind, node, name, source)?;
    declaration.body = value.child_by_field_name("body");
    Some(declaration)
}

fn python<'tree, 'src>(node: Node<'tree>, source: &'src str) -> Option<Declaration<'tree, 'src>> {
    let definition = match node.kind() {
        "decorated_definition" => node.child_by_field_name("definition")?,
        "class_definition" | "function_definition" => {
            if node
                .parent()
                .is_some_and(|parent| parent.kind() == "decorated_definition")
            {
                return None;
            }
            node
        }
        _ => return None,
    };
    let kind = match definition.kind() {
        "class_definition" => Kind::Class,
        "function_definition"
            if node.parent().is_some_and(|parent| {
                parent.kind() == "block"
                    && parent
                        .parent()
                        .is_some_and(|container| container.kind() == "class_definition")
            }) =>
        {
            Kind::Method
        }
        "function_definition" => Kind::Function,
        _ => return None,
    };
    let mut declaration =
        Declaration::named(kind, node, definition.child_by_field_name("name")?, source)?;
    declaration.body = definition.child_by_field_name("body");
    Some(declaration)
}

fn ruby<'tree, 'src>(node: Node<'tree>, source: &'src str) -> Option<Declaration<'tree, 'src>> {
    let kind = match node.kind() {
        "module" => Kind::Module,
        "class" => Kind::Class,
        "method" | "singleton_method" => Kind::Method,
        "simple_symbol" | "delimited_symbol" | "symbol" => {
            let arguments = node
                .parent()
                .filter(|parent| parent.kind() == "argument_list")?;
            let call = arguments
                .parent()
                .filter(|parent| parent.kind() == "call")?;
            let method = node_text(call.child_by_field_name("method")?, source)?;
            if !matches!(method, "attr_accessor" | "attr_reader" | "attr_writer") {
                return None;
            }
            let name = node_text(node, source)?
                .strip_prefix(':')?
                .trim_matches(['\'', '"']);
            return (!name.is_empty()).then_some(Declaration {
                kind: Kind::Property,
                node: call,
                name,
                body: None,
            });
        }
        _ => return None,
    };
    Declaration::named(kind, node, node.child_by_field_name("name")?, source)
}

fn php<'tree, 'src>(node: Node<'tree>, source: &'src str) -> Option<Declaration<'tree, 'src>> {
    let kind = match node.kind() {
        "namespace_definition" => Kind::Namespace,
        "class_declaration" => Kind::Class,
        "interface_declaration" => Kind::Interface,
        "trait_declaration" => Kind::Trait,
        "enum_declaration" => Kind::Enum,
        "enum_case" => Kind::Constant,
        "function_definition" => Kind::Function,
        "method_declaration" => Kind::Method,
        "property_element" => {
            let name = node
                .child_by_field_name("name")
                .or_else(|| named_child(node, "variable_name"))?;
            let statement = node
                .parent()
                .filter(|parent| parent.kind() == "property_declaration")
                .unwrap_or(node);
            return Declaration::named(Kind::Property, statement, name, source);
        }
        "const_element" => {
            let name = node
                .child_by_field_name("name")
                .or_else(|| named_child(node, "name"))?;
            return Declaration::named(Kind::Constant, node, name, source);
        }
        _ => return None,
    };
    Declaration::named(kind, node, node.child_by_field_name("name")?, source)
}

fn lua<'tree, 'src>(node: Node<'tree>, source: &'src str) -> Option<Declaration<'tree, 'src>> {
    match node.kind() {
        "function_declaration" => {
            let name = node.child_by_field_name("name")?;
            let kind = if name.kind() == "method_index_expression" {
                Kind::Method
            } else {
                Kind::Function
            };
            Declaration::named(kind, node, name, source)
        }
        "assignment_statement" => {
            let names = named_child(node, "variable_list")?;
            let values = named_child(node, "expression_list")?;
            let mut cursor = names.walk();
            let mut variables = names.children_by_field_name("name", &mut cursor);
            let name = variables.next()?;
            if variables.next().is_some() {
                return None;
            }
            let mut cursor = values.walk();
            let mut expressions = values
                .named_children(&mut cursor)
                .filter(|value| !value.is_extra());
            let function = expressions.next()?;
            if function.kind() != "function_definition" || expressions.next().is_some() {
                return None;
            }
            let statement = node
                .parent()
                .filter(|parent| parent.kind() == "variable_declaration")
                .unwrap_or(node);
            function_binding(statement, name, function, Kind::Function, source)
        }
        _ => None,
    }
}

fn elixir<'tree, 'src>(node: Node<'tree>, source: &'src str) -> Option<Declaration<'tree, 'src>> {
    let target = elixir_target(node, source)?;
    let arguments = named_child(node, "arguments")?;
    let head = first_non_extra(arguments)?;
    let (kind, name) = match target {
        "defmodule" | "defprotocol" | "defimpl" => {
            let kind = match target {
                "defmodule" => Kind::Module,
                "defprotocol" => Kind::Interface,
                _ => Kind::Implementation,
            };
            (kind, node_text(head, source)?)
        }
        "def" | "defp" | "defmacro" | "defmacrop" => (
            Kind::Function,
            node_text(elixir_function_name(head)?, source)?,
        ),
        "defstruct" => (
            Kind::Struct,
            elixir_module_name(node, source).unwrap_or("defstruct"),
        ),
        _ => return None,
    };
    let body = named_child(node, "do_block").or_else(|| {
        let keywords = named_child(arguments, "keywords")?;
        let mut cursor = keywords.walk();
        keywords.named_children(&mut cursor).find_map(|pair| {
            let key = pair.child_by_field_name("key")?;
            if node_text(key, source)?.trim() != "do:" {
                return None;
            }
            pair.child_by_field_name("value")
        })
    });
    Some(Declaration {
        kind,
        node,
        name,
        body,
    })
}

fn elixir_target<'src>(node: Node<'_>, source: &'src str) -> Option<&'src str> {
    if node.kind() != "call" {
        return None;
    }
    let target = node
        .child_by_field_name("target")
        .filter(|target| target.kind() == "identifier")?;
    node_text(target, source)
}

fn elixir_function_name(mut head: Node<'_>) -> Option<Node<'_>> {
    while head.kind() == "binary_operator" {
        head = head.child_by_field_name("left")?;
    }
    match head.kind() {
        "call" => head
            .child_by_field_name("target")
            .filter(|target| target.kind() == "identifier"),
        "identifier" => Some(head),
        _ => None,
    }
}

fn elixir_module_name<'src>(mut node: Node<'_>, source: &'src str) -> Option<&'src str> {
    while let Some(parent) = node.parent() {
        if elixir_target(parent, source) == Some("defmodule") {
            return node_text(first_non_extra(named_child(parent, "arguments")?)?, source);
        }
        node = parent;
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use tree_sitter::{Language, Parser};

    fn declarations(source: &str, kind: SourceKind, language: Language) -> Vec<(&str, Kind, &str)> {
        let mut parser = Parser::new();
        parser.set_language(&language).unwrap();
        let tree = parser.parse(source, None).unwrap();
        assert!(
            !tree.root_node().has_error(),
            "{}",
            tree.root_node().to_sexp()
        );

        let mut entries = Vec::new();
        let mut nodes = vec![tree.root_node()];
        while let Some(node) = nodes.pop() {
            if let Some(entry) = declaration(kind, node, source) {
                entries.push((entry.name, entry.kind, &source[entry.node.byte_range()]));
            }
            let mut children: Vec<_> = node.named_children(&mut node.walk()).collect();
            children.reverse();
            nodes.extend(children);
        }
        entries
    }

    #[test]
    fn decorated_python_methods_retain_decorators_without_duplicate_chunks() {
        let method =
            "@staticmethod\n    def convert(value: str) -> int:\n        return int(value)";
        let source = format!("class Parser:\n    {method}\n");
        let declarations = declarations(
            &source,
            SourceKind::Python,
            tree_sitter_python::LANGUAGE.into(),
        );
        assert_eq!(declarations.len(), 2);
        assert_eq!(declarations[0].0, "Parser");
        assert_eq!(declarations[1].0, "convert");
        assert!(matches!(declarations[1].1, Kind::Method));
        assert_eq!(declarations[1].2, method);
    }

    #[test]
    fn wrapped_ecmascript_bindings_use_the_public_names() {
        let source = "export const parse = ((value: string) => Number(value)) satisfies (value: string) => number;\n\
                      export const convert = (function local() { return 1; }) as () => number;\n\
                      interface Parser { limit: number; parse(value: string): number }";
        let entries = declarations(
            source,
            SourceKind::Typescript,
            tree_sitter_typescript::LANGUAGE_TYPESCRIPT.into(),
        );
        let names: Vec<_> = entries.iter().map(|entry| entry.0).collect();
        assert_eq!(names, ["parse", "convert", "Parser", "limit", "parse"]);
        assert!(matches!(entries[0].1, Kind::Function));
        assert!(matches!(entries[3].1, Kind::Property));
        assert!(matches!(entries[4].1, Kind::Method));
    }

    #[test]
    fn preserves_ruby_attribute_and_php_member_names() {
        let ruby = declarations(
            "module Parser\n  attr_reader :first, :second\n  def self.convert(value) = value.to_i\nend",
            SourceKind::Ruby,
            tree_sitter_ruby::LANGUAGE.into(),
        );
        let names: Vec<_> = ruby.iter().map(|entry| entry.0).collect();
        assert_eq!(names, ["Parser", "first", "second", "convert"]);
        assert!(matches!(ruby[1].1, Kind::Property));

        let php = declarations(
            "<?php namespace Parser; trait Convert { public int $limit = 5; public function run(): int { return 1; } }",
            SourceKind::Php,
            tree_sitter_php::LANGUAGE_PHP.into(),
        );
        let names: Vec<_> = php.iter().map(|entry| entry.0).collect();
        assert_eq!(names, ["Parser", "Convert", "$limit", "run"]);
        assert!(matches!(php[1].1, Kind::Trait));
        assert!(php[2].2.starts_with("public int"));
    }

    #[test]
    fn recognizes_lua_bindings_and_elixir_guarded_function_heads() {
        let lua = declarations(
            "local parse = function(value) return tonumber(value) end\nfunction Parser:convert(value) return parse(value) end",
            SourceKind::Lua,
            tree_sitter_lua::LANGUAGE.into(),
        );
        let names: Vec<_> = lua.iter().map(|entry| entry.0).collect();
        assert_eq!(names, ["parse", "Parser:convert"]);
        assert!(matches!(lua[1].1, Kind::Method));

        let elixir = declarations(
            "defmodule Parser do\n  defstruct [:value]\n  def parse(value) when is_binary(value), do: String.to_integer(value)\n  defp limit, do: 5\nend",
            SourceKind::Elixir,
            tree_sitter_elixir::LANGUAGE.into(),
        );
        let names: Vec<_> = elixir.iter().map(|entry| entry.0).collect();
        assert_eq!(names, ["Parser", "Parser", "parse", "limit"]);
        assert!(matches!(elixir[1].1, Kind::Struct));
    }
}
