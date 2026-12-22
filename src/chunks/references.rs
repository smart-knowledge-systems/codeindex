//! Imports, call sites and inheritance read from the chunker's syntax tree.

use std::collections::BTreeMap;

use tree_sitter::Node;

use super::{Kind, declaration_for};
use crate::graph::{EdgeKind, MAX_REFERENCES_PER_FILE, Reference};
use crate::source::SourceKind;

/// Longest receiver or path kept as a call qualifier. Longer or multi-line receivers become
/// [`COMPLEX_RECEIVER`].
const MAX_QUALIFIER_BYTES: usize = 80;
/// Marks a call on an expression too complex to keep, so it is not mistaken for a bare name.
const COMPLEX_RECEIVER: &str = "…";

/// Calls that declare, import or control flow rather than reach another declaration.
fn is_keyword_call(language: SourceKind, name: &str) -> bool {
    match language {
        SourceKind::Typescript | SourceKind::Tsx | SourceKind::Javascript => {
            matches!(name, "require" | "import" | "super")
        }
        SourceKind::Ruby => matches!(
            name,
            "require"
                | "require_relative"
                | "load"
                | "include"
                | "extend"
                | "prepend"
                | "attr_reader"
                | "attr_writer"
                | "attr_accessor"
                | "private"
                | "protected"
                | "public"
                | "module_function"
        ),
        SourceKind::Lua => name == "require",
        SourceKind::Elixir => matches!(
            name,
            "def"
                | "defp"
                | "defmacro"
                | "defmacrop"
                | "defmodule"
                | "defprotocol"
                | "defimpl"
                | "defstruct"
                | "defdelegate"
                | "defguard"
                | "defexception"
                | "alias"
                | "import"
                | "use"
                | "require"
                | "behaviour"
                | "if"
                | "unless"
                | "case"
                | "cond"
                | "with"
                | "for"
                | "fn"
                | "quote"
                | "unquote"
                | "receive"
                | "try"
                | "raise"
                | "describe"
                | "test"
                | "moduledoc"
                | "doc"
                | "spec"
                | "type"
                | "typep"
                | "callback"
                | "impl"
        ),
        _ => false,
    }
}

fn text<'src>(node: Node<'_>, source: &'src str) -> &'src str {
    source.get(node.byte_range()).unwrap_or_default()
}

fn is_name(node: Node<'_>) -> bool {
    node.named_child_count() == 0
        && (node.kind().contains("identifier")
            || matches!(
                node.kind(),
                "constant" | "name" | "alias" | "self" | "this" | "super" | "crate" | "type"
            ))
}

/// The last name inside `node`, such as `Component` in `React.Component<T>`.
fn last_name<'src>(node: Node<'_>, source: &'src str) -> Option<&'src str> {
    if is_name(node) {
        return Some(text(node, source));
    }
    let mut cursor = node.walk();
    let children: Vec<Node<'_>> = node.named_children(&mut cursor).collect();
    children
        .into_iter()
        .rev()
        .filter(|child| !child.kind().contains("argument") && !child.kind().contains("arguments"))
        .find_map(|child| last_name(child, source))
}

fn compact(node: Node<'_>, source: &str) -> String {
    let receiver = text(node, source);
    if receiver.len() <= MAX_QUALIFIER_BYTES && !receiver.contains(char::is_whitespace) {
        receiver.to_owned()
    } else {
        COMPLEX_RECEIVER.to_owned()
    }
}

const NAME_FIELDS: &[&str] = &[
    "name",
    "field",
    "property",
    "attribute",
    "member",
    "method",
    "right",
    "suffix",
];
const RECEIVER_FIELDS: &[&str] = &[
    "object",
    "operand",
    "value",
    "argument",
    "path",
    "scope",
    "expression",
    "table",
    "receiver",
    "left",
    "target",
    "qualifier",
];

/// Callees whose value is computed at the call, such as `f(a)(b)` or `handlers[key](x)`, so no
/// declaration name identifies the target. The inner call of a curried call is recorded on its
/// own.
const COMPUTED_CALLEES: &[&str] = &[
    "call_expression",
    "call",
    "function_call",
    "invocation_expression",
    "method_invocation",
    "function_call_expression",
    "member_call_expression",
    "scoped_call_expression",
    "subscript_expression",
    "subscript",
    "index_expression",
    "element_access_expression",
    "element_reference",
    "bracket_index_expression",
    "indexing_expression",
    "array_access",
    "await_expression",
    "arrow_function",
    "function_expression",
    "lambda",
    "closure_expression",
    "parenthesized_expression",
];

/// Splits a callee or type expression into its name and the qualifier before it.
fn split_name(node: Node<'_>, source: &str) -> Option<(String, Option<String>)> {
    if is_name(node) {
        return Some((text(node, source).to_owned(), None));
    }
    match node.kind() {
        "generic_type"
        | "generic_name"
        | "generic_function"
        | "template_function"
        | "template_type"
        | "user_type"
        | "constructor_invocation"
        | "type_arguments" => {
            let mut cursor = node.walk();
            let first = node.named_children(&mut cursor).next()?;
            return split_name(first, source);
        }
        "parenthesized_expression" => return None,
        _ => {}
    }
    let field_receiver = RECEIVER_FIELDS
        .iter()
        .find_map(|field| node.child_by_field_name(field));
    let name = match NAME_FIELDS
        .iter()
        .find_map(|field| node.child_by_field_name(field))
    {
        Some(name) => name,
        None => {
            let last = node.named_child(node.named_child_count().checked_sub(1)?)?;
            // A lone receiver, as in Elixir's `fun.(x)`, or trailing arguments name no member.
            if field_receiver.is_some_and(|receiver| receiver.id() == last.id())
                || last.kind().contains("argument")
            {
                return None;
            }
            last
        }
    };
    if COMPUTED_CALLEES.contains(&name.kind()) {
        return None;
    }
    let receiver = field_receiver
        .or_else(|| node.named_child(0))
        .filter(|receiver| receiver.id() != name.id());
    Some((
        last_name(name, source)?.to_owned(),
        receiver.map(|receiver| compact(receiver, source)),
    ))
}

/// A name a TS or JS file takes from a module, to bind it, to export it or both. The fields
/// follow [`Reference`].
struct ModuleName {
    module: String,
    qualifier: Option<String>,
    imported: Option<String>,
    exported: Option<String>,
}

impl ModuleName {
    fn bound(module: &str, local: &str, imported: &str) -> Found {
        Found::ModuleName(Self {
            module: module.to_owned(),
            qualifier: Some(local.to_owned()),
            imported: (imported != local).then(|| imported.to_owned()),
            exported: None,
        })
    }

    fn reexported(module: &str, exported: &str, imported: &str) -> Found {
        Found::ModuleName(Self {
            module: module.to_owned(),
            qualifier: None,
            imported: (imported != exported).then(|| imported.to_owned()),
            exported: Some(exported.to_owned()),
        })
    }
}

/// What one syntax node contributes.
enum Found {
    /// An import target and the local name it binds, or `*` for a glob.
    Import(String, Option<String>),
    ModuleName(ModuleName),
    /// A TS or JS name the file exports, which may be one it imports.
    Export {
        local: String,
        exported: String,
    },
    Call(String, Option<String>),
    Inherits(String, Option<String>),
}

fn string_content(node: Node<'_>, source: &str) -> Option<String> {
    if matches!(
        node.kind(),
        "string_fragment"
            | "string_content"
            | "interpreted_string_literal_content"
            | "raw_string_literal_content"
    ) {
        return Some(text(node, source).to_owned());
    }
    let mut cursor = node.walk();
    let children: Vec<Node<'_>> = node.named_children(&mut cursor).collect();
    children
        .into_iter()
        .find_map(|child| string_content(child, source))
}

fn named_children<'tree>(node: Node<'tree>) -> Vec<Node<'tree>> {
    let mut cursor = node.walk();
    node.named_children(&mut cursor).collect()
}

fn child_of_kind<'tree>(node: Node<'tree>, kinds: &[&str]) -> Option<Node<'tree>> {
    named_children(node)
        .into_iter()
        .find(|child| kinds.contains(&child.kind()))
}

fn types_in(node: Node<'_>, source: &str) -> Vec<Found> {
    let inherits = |node: Node<'_>| {
        split_name(node, source).map(|(name, qualifier)| Found::Inherits(name, qualifier))
    };
    match node.kind() {
        "type_list"
        | "class_heritage"
        | "extends_clause"
        | "implements_clause"
        | "extends_type_clause"
        | "superclass"
        | "super_interfaces"
        | "extends_interfaces"
        | "base_list"
        | "base_class_clause"
        | "base_clause"
        | "class_interface_clause"
        | "delegation_specifiers"
        | "delegation_specifier"
        | "argument_list"
        | "trait_bounds"
        | "inheritance_specifier" => named_children(node)
            .into_iter()
            .filter(|child| {
                !matches!(
                    child.kind(),
                    "access_specifier" | "keyword_argument" | "type_arguments" | "comment"
                )
            })
            .flat_map(|child| types_in(child, source))
            .collect(),
        _ => inherits(node).into_iter().collect(),
    }
}

/// The local names bound by the declaration around a `require` or `@import`, each name of a
/// destructuring pattern included.
fn bindings_of_declarator(node: Node<'_>, source: &str) -> Vec<String> {
    let declarator = std::iter::successors(node.parent(), Node::parent)
        .take(3)
        .find(|parent| {
            matches!(
                parent.kind(),
                "variable_declarator" | "assignment_statement" | "variable_declaration"
            )
        });
    declarator
        .and_then(|declarator| {
            declarator
                .child_by_field_name("name")
                .or_else(|| child_of_kind(declarator, &["variable_list", "identifier"]))
        })
        .map(|name| bound_names(name, source))
        .unwrap_or_default()
}

fn bound_names(node: Node<'_>, source: &str) -> Vec<String> {
    match node.kind() {
        "object_pattern" | "array_pattern" => named_children(node)
            .into_iter()
            .flat_map(|part| match part.kind() {
                "pair_pattern" => part
                    .child_by_field_name("value")
                    .map(|value| bound_names(value, source))
                    .unwrap_or_default(),
                "object_assignment_pattern" | "assignment_pattern" => part
                    .child_by_field_name("left")
                    .map(|left| bound_names(left, source))
                    .unwrap_or_default(),
                "comment" => Vec::new(),
                _ => bound_names(part, source),
            })
            .collect(),
        _ => last_name(node, source)
            .map(str::to_owned)
            .into_iter()
            .collect(),
    }
}

/// One import of `target` per name it binds, or one without a binding.
fn imports_binding(target: String, bindings: Vec<String>) -> Vec<Found> {
    if bindings.is_empty() {
        return vec![Found::Import(target, None)];
    }
    bindings
        .into_iter()
        .map(|binding| Found::Import(target.clone(), Some(binding)))
        .collect()
}

fn module_of(node: Node<'_>, source: &str) -> Option<String> {
    string_content(node.child_by_field_name("source")?, source)
}

/// The names of an import or export specifier: the one before `as`, and the one after it.
fn specifier_names<'src>(specifier: Node<'_>, source: &'src str) -> Option<(&'src str, &'src str)> {
    let unquoted = |node| text(node, source).trim_matches(['"', '\'']);
    let name = unquoted(specifier.child_by_field_name("name")?);
    let alias = specifier.child_by_field_name("alias").map(unquoted);
    Some((name, alias.unwrap_or(name)))
}

fn import_statement(node: Node<'_>, source: &str) -> Vec<Found> {
    let Some(module) = module_of(node, source) else {
        return Vec::new();
    };
    let clause = child_of_kind(node, &["import_clause"]);
    let names: Vec<Found> = clause
        .map(named_children)
        .unwrap_or_default()
        .into_iter()
        .flat_map(|part| match part.kind() {
            "identifier" => vec![ModuleName::bound(&module, text(part, source), "default")],
            "namespace_import" => last_name(part, source)
                .map(|local| ModuleName::bound(&module, local, "*"))
                .into_iter()
                .collect(),
            "named_imports" => named_children(part)
                .into_iter()
                .filter_map(|specifier| specifier_names(specifier, source))
                .map(|(imported, local)| ModuleName::bound(&module, local, imported))
                .collect(),
            _ => Vec::new(),
        })
        .collect();
    if names.is_empty() {
        vec![Found::Import(module, None)]
    } else {
        names
    }
}

fn export_statement(node: Node<'_>, source: &str) -> Vec<Found> {
    let specifiers: Vec<(&str, &str)> = child_of_kind(node, &["export_clause"])
        .map(named_children)
        .unwrap_or_default()
        .into_iter()
        .filter_map(|specifier| specifier_names(specifier, source))
        .collect();
    let Some(module) = module_of(node, source) else {
        let default = node
            .child_by_field_name("value")
            .filter(|value| value.kind() == "identifier")
            .map(|value| (text(value, source), "default"));
        return specifiers
            .into_iter()
            .chain(default)
            .map(|(local, exported)| Found::Export {
                local: local.to_owned(),
                exported: exported.to_owned(),
            })
            .collect();
    };
    if let Some(namespace) = child_of_kind(node, &["namespace_export"]) {
        return last_name(namespace, source)
            .map(|exported| ModuleName::reexported(&module, exported, "*"))
            .into_iter()
            .collect();
    }
    if child_of_kind(node, &["export_clause"]).is_none() {
        return vec![ModuleName::reexported(&module, "*", "*")];
    }
    if specifiers.is_empty() {
        return vec![Found::Import(module, None)];
    }
    specifiers
        .into_iter()
        .map(|(imported, exported)| ModuleName::reexported(&module, exported, imported))
        .collect()
}

/// Marks the imports that `exports` passes on. An import exported under several names repeats.
fn with_exports(references: Vec<Reference>, exports: &[(String, String)]) -> Vec<Reference> {
    references
        .into_iter()
        .flat_map(|reference| {
            let local = reference
                .qualifier
                .as_ref()
                .filter(|_| reference.kind == EdgeKind::Import);
            let passed_on: Vec<Reference> = exports
                .iter()
                .filter(|(name, _)| Some(name) == local)
                .map(|(_, exported)| Reference {
                    exported: Some(exported.clone()),
                    ..reference.clone()
                })
                .collect();
            if passed_on.is_empty() {
                vec![reference]
            } else {
                passed_on
            }
        })
        .collect()
}

fn ecmascript(node: Node<'_>, source: &str) -> Vec<Found> {
    match node.kind() {
        "import_statement" => import_statement(node, source),
        "export_statement" => export_statement(node, source),
        "call_expression" => {
            let function = node.child_by_field_name("function");
            let dynamic = function
                .is_some_and(|function| matches!(text(function, source), "require" | "import"));
            if dynamic {
                return node
                    .child_by_field_name("arguments")
                    .and_then(|arguments| string_content(arguments, source))
                    .map(|specifier| {
                        imports_binding(specifier, bindings_of_declarator(node, source))
                    })
                    .unwrap_or_default();
            }
            call_at(function, source)
        }
        "new_expression" => call_at(node.child_by_field_name("constructor"), source),
        "jsx_opening_element" | "jsx_self_closing_element" => node
            .child_by_field_name("name")
            .and_then(|name| split_name(name, source))
            .filter(|(name, _)| name.starts_with(char::is_uppercase))
            .map(|(name, qualifier)| Found::Call(name, qualifier))
            .into_iter()
            .collect(),
        "class_heritage" | "extends_type_clause" => types_in(node, source),
        _ => Vec::new(),
    }
}

/// The call of `callee`, unless the callee is computed rather than named.
fn call_at(callee: Option<Node<'_>>, source: &str) -> Vec<Found> {
    call_named(
        callee.filter(|callee| !COMPUTED_CALLEES.contains(&callee.kind())),
        source,
    )
}

/// The call that `node` names through its own name and receiver fields, such as a Java
/// `method_invocation` or a Ruby `call`.
fn call_named(node: Option<Node<'_>>, source: &str) -> Vec<Found> {
    node.and_then(|node| split_name(node, source))
        .map(|(name, qualifier)| Found::Call(name, qualifier))
        .into_iter()
        .collect()
}

fn python(node: Node<'_>, source: &str) -> Vec<Found> {
    match node.kind() {
        "import_statement" => named_children(node)
            .into_iter()
            .filter_map(|name| match name.kind() {
                "dotted_name" => {
                    let target = text(name, source);
                    let binding = target.split('.').next().map(str::to_owned);
                    Some(Found::Import(target.to_owned(), binding))
                }
                "aliased_import" => Some(Found::Import(
                    text(name.child_by_field_name("name")?, source).to_owned(),
                    Some(text(name.child_by_field_name("alias")?, source).to_owned()),
                )),
                _ => None,
            })
            .collect(),
        "import_from_statement" => {
            let Some(module) = node.child_by_field_name("module_name") else {
                return Vec::new();
            };
            let module = text(module, source);
            let joined = |name: &str| {
                if module.ends_with('.') {
                    format!("{module}{name}")
                } else {
                    format!("{module}.{name}")
                }
            };
            if child_of_kind(node, &["wildcard_import"]).is_some() {
                return vec![Found::Import(module.to_owned(), Some("*".into()))];
            }
            let mut cursor = node.walk();
            node.children_by_field_name("name", &mut cursor)
                .filter_map(|name| match name.kind() {
                    "aliased_import" => Some(Found::Import(
                        joined(text(name.child_by_field_name("name")?, source)),
                        Some(text(name.child_by_field_name("alias")?, source).to_owned()),
                    )),
                    _ => {
                        let imported = text(name, source);
                        Some(Found::Import(joined(imported), Some(imported.to_owned())))
                    }
                })
                .collect()
        }
        "call" => call_at(node.child_by_field_name("function"), source),
        "class_definition" => node
            .child_by_field_name("superclasses")
            .map(|superclasses| types_in(superclasses, source))
            .unwrap_or_default(),
        _ => Vec::new(),
    }
}

/// Expands a `use` tree into full paths and the names they bind.
fn rust_use(node: Node<'_>, prefix: &str, source: &str, output: &mut Vec<Found>) {
    let join = |path: &str| {
        if prefix.is_empty() {
            path.to_owned()
        } else {
            format!("{prefix}::{path}")
        }
    };
    match node.kind() {
        "use_as_clause" => {
            if let (Some(path), Some(alias)) = (
                node.child_by_field_name("path"),
                node.child_by_field_name("alias"),
            ) {
                output.push(Found::Import(
                    join(text(path, source)),
                    Some(text(alias, source).to_owned()),
                ));
            }
        }
        "use_wildcard" => {
            if let Some(path) = named_children(node).into_iter().next() {
                output.push(Found::Import(join(text(path, source)), Some("*".into())));
            }
        }
        "scoped_use_list" => {
            let path = node
                .child_by_field_name("path")
                .map_or_else(|| prefix.to_owned(), |path| join(text(path, source)));
            if let Some(list) = node.child_by_field_name("list") {
                rust_use(list, &path, source, output);
            }
        }
        "use_list" => {
            for child in named_children(node) {
                rust_use(child, prefix, source, output);
            }
        }
        "self" => {
            let binding = prefix.rsplit("::").next().map(str::to_owned);
            output.push(Found::Import(prefix.to_owned(), binding));
        }
        _ => {
            let binding = last_name(node, source).map(str::to_owned);
            output.push(Found::Import(join(text(node, source)), binding));
        }
    }
}

fn rust(node: Node<'_>, source: &str) -> Vec<Found> {
    match node.kind() {
        "use_declaration" => {
            let mut output = Vec::new();
            if let Some(argument) = node.child_by_field_name("argument") {
                rust_use(argument, "", source, &mut output);
            }
            output
        }
        "mod_item" if node.child_by_field_name("body").is_none() => node
            .child_by_field_name("name")
            .map(|name| {
                let name = text(name, source);
                Found::Import(format!("self::{name}"), Some(name.to_owned()))
            })
            .into_iter()
            .collect(),
        "call_expression" => call_at(node.child_by_field_name("function"), source),
        "impl_item" => node
            .child_by_field_name("trait")
            .map(|trait_node| types_in(trait_node, source))
            .unwrap_or_default(),
        "trait_item" => node
            .child_by_field_name("bounds")
            .map(|bounds| types_in(bounds, source))
            .unwrap_or_default(),
        _ => Vec::new(),
    }
}

fn go(node: Node<'_>, source: &str) -> Vec<Found> {
    match node.kind() {
        "import_spec" => {
            let Some(path) = node
                .child_by_field_name("path")
                .and_then(|path| string_content(path, source))
            else {
                return Vec::new();
            };
            let binding = match node
                .child_by_field_name("name")
                .map(|name| text(name, source))
            {
                Some(".") => Some("*".to_owned()),
                Some("_") => None,
                Some(alias) => Some(alias.to_owned()),
                None => path.rsplit('/').next().map(str::to_owned),
            };
            vec![Found::Import(path, binding)]
        }
        "call_expression" => call_at(node.child_by_field_name("function"), source),
        // An embedded field promotes the embedded type's methods.
        "field_declaration" if node.child_by_field_name("name").is_none() => node
            .child_by_field_name("type")
            .map(|embedded| types_in(embedded, source))
            .unwrap_or_default(),
        _ => Vec::new(),
    }
}

fn dotted_import(target: &str, alias: Option<&str>, glob: bool) -> Found {
    let binding = if glob {
        Some("*".to_owned())
    } else {
        alias
            .or_else(|| target.rsplit('.').next())
            .map(str::to_owned)
    };
    Found::Import(target.to_owned(), binding)
}

fn java(node: Node<'_>, source: &str) -> Vec<Found> {
    match node.kind() {
        "import_declaration" => child_of_kind(node, &["scoped_identifier", "identifier"])
            .map(|path| {
                let glob = child_of_kind(node, &["asterisk"]).is_some();
                dotted_import(text(path, source), None, glob)
            })
            .into_iter()
            .collect(),
        "method_invocation" => call_named(Some(node), source),
        "object_creation_expression" => call_at(node.child_by_field_name("type"), source),
        "superclass" | "super_interfaces" | "extends_interfaces" => types_in(node, source),
        _ => Vec::new(),
    }
}

fn kotlin(node: Node<'_>, source: &str) -> Vec<Found> {
    match node.kind() {
        "import" | "import_header" => {
            let Some(path) = child_of_kind(node, &["qualified_identifier", "identifier"]) else {
                return Vec::new();
            };
            let alias = named_children(node)
                .into_iter()
                .filter(|child| child.id() != path.id())
                .find(|child| child.kind() == "identifier")
                .map(|alias| text(alias, source));
            let glob = text(node, source).trim_end().ends_with('*');
            vec![dotted_import(text(path, source), alias, glob)]
        }
        "call_expression" => call_at(node.named_child(0), source),
        "delegation_specifiers" => types_in(node, source),
        _ => Vec::new(),
    }
}

fn scala(node: Node<'_>, source: &str) -> Vec<Found> {
    match node.kind() {
        "import_declaration" => {
            let mut cursor = node.walk();
            let path = node
                .children_by_field_name("path", &mut cursor)
                .filter(Node::is_named)
                .map(|segment| text(segment, source))
                .collect::<Vec<_>>()
                .join(".");
            if child_of_kind(node, &["namespace_wildcard"]).is_some() {
                return vec![dotted_import(&path, None, true)];
            }
            let Some(selectors) = child_of_kind(node, &["namespace_selectors"]) else {
                return vec![dotted_import(&path, None, false)];
            };
            named_children(selectors)
                .into_iter()
                .filter_map(|selector| {
                    let (name, alias) = match selector.kind() {
                        "arrow_renamed_identifier" => (
                            text(selector.child_by_field_name("name")?, source),
                            selector
                                .child_by_field_name("alias")
                                .map(|alias| text(alias, source)),
                        ),
                        "namespace_wildcard" => return Some(dotted_import(&path, None, true)),
                        _ => (text(selector, source), None),
                    };
                    Some(dotted_import(&format!("{path}.{name}"), alias, false))
                })
                .collect()
        }
        "call_expression" => call_at(node.child_by_field_name("function"), source),
        "extends_clause" => {
            let mut cursor = node.walk();
            let types: Vec<Node<'_>> = node.children_by_field_name("type", &mut cursor).collect();
            types
                .into_iter()
                .flat_map(|ty| types_in(ty, source))
                .collect()
        }
        _ => Vec::new(),
    }
}

fn csharp(node: Node<'_>, source: &str) -> Vec<Found> {
    match node.kind() {
        "using_directive" => {
            let alias = node.child_by_field_name("name");
            let Some(path) = named_children(node)
                .into_iter()
                .filter(|child| Some(child.id()) != alias.map(|alias| alias.id()))
                .find(|child| matches!(child.kind(), "qualified_name" | "identifier"))
            else {
                return Vec::new();
            };
            // A namespace using brings every name into scope, an alias only its own.
            let binding =
                alias.map_or_else(|| "*".to_owned(), |alias| text(alias, source).to_owned());
            vec![Found::Import(text(path, source).to_owned(), Some(binding))]
        }
        "invocation_expression" => call_at(node.child_by_field_name("function"), source),
        "object_creation_expression" => call_at(node.child_by_field_name("type"), source),
        "base_list" => types_in(node, source),
        _ => Vec::new(),
    }
}

fn swift(node: Node<'_>, source: &str) -> Vec<Found> {
    match node.kind() {
        "import_declaration" => child_of_kind(node, &["identifier"])
            .map(|module| Found::Import(text(module, source).to_owned(), Some("*".into())))
            .into_iter()
            .collect(),
        "call_expression" => call_at(node.named_child(0), source),
        "inheritance_specifier" => node
            .child_by_field_name("inherits_from")
            .map(|base| types_in(base, source))
            .unwrap_or_default(),
        _ => Vec::new(),
    }
}

fn c_family(node: Node<'_>, source: &str) -> Vec<Found> {
    match node.kind() {
        "preproc_include" => node
            .child_by_field_name("path")
            .and_then(|path| match path.kind() {
                "system_lib_string" => Some(text(path, source).to_owned()),
                _ => string_content(path, source),
            })
            .map(|header| Found::Import(header, None))
            .into_iter()
            .collect(),
        "call_expression" => call_at(node.child_by_field_name("function"), source),
        "new_expression" => call_at(node.child_by_field_name("type"), source),
        "base_class_clause" => types_in(node, source),
        _ => Vec::new(),
    }
}

fn php_use_clause(clause: Node<'_>, prefix: Option<&str>, source: &str) -> Option<Found> {
    let alias = clause.child_by_field_name("alias");
    let path = named_children(clause)
        .into_iter()
        .find(|child| Some(child.id()) != alias.map(|alias| alias.id()))?;
    let path = text(path, source);
    let target = prefix.map_or_else(|| path.to_owned(), |prefix| format!("{prefix}\\{path}"));
    let binding = alias
        .map(|alias| text(alias, source))
        .or_else(|| target.rsplit('\\').next())
        .map(str::to_owned);
    Some(Found::Import(target, binding))
}

fn php(node: Node<'_>, source: &str) -> Vec<Found> {
    match node.kind() {
        "namespace_use_declaration" => {
            let prefix =
                child_of_kind(node, &["namespace_name"]).map(|prefix| text(prefix, source));
            let group = node.child_by_field_name("body");
            let clauses = group.map_or_else(|| named_children(node), named_children);
            clauses
                .into_iter()
                .filter(|clause| clause.kind() == "namespace_use_clause")
                .filter_map(|clause| {
                    php_use_clause(clause, prefix.filter(|_| group.is_some()), source)
                })
                .collect()
        }
        "require_expression"
        | "require_once_expression"
        | "include_expression"
        | "include_once_expression" => string_content(node, source)
            .map(|path| Found::Import(path, None))
            .into_iter()
            .collect(),
        "function_call_expression" => call_at(node.child_by_field_name("function"), source),
        "member_call_expression" | "nullsafe_member_call_expression" | "scoped_call_expression" => {
            call_named(Some(node), source)
        }
        "object_creation_expression" => {
            call_at(child_of_kind(node, &["name", "qualified_name"]), source)
        }
        "base_clause" | "class_interface_clause" => types_in(node, source),
        "use_declaration" => named_children(node)
            .into_iter()
            .flat_map(|used| types_in(used, source))
            .collect(),
        _ => Vec::new(),
    }
}

fn ruby(node: Node<'_>, source: &str) -> Vec<Found> {
    match node.kind() {
        "call" => {
            let Some(method) = node
                .child_by_field_name("method")
                .map(|method| text(method, source))
            else {
                return Vec::new();
            };
            let receiver = node.child_by_field_name("receiver");
            let arguments = node.child_by_field_name("arguments");
            match (method, receiver) {
                ("require" | "require_relative" | "load", None) => arguments
                    .and_then(|arguments| string_content(arguments, source))
                    .map(|path| {
                        let relative = method == "require_relative" && !path.starts_with('.');
                        let path = if relative { format!("./{path}") } else { path };
                        Found::Import(path, None)
                    })
                    .into_iter()
                    .collect(),
                ("include" | "extend" | "prepend", None) => arguments
                    .map(|arguments| {
                        named_children(arguments)
                            .into_iter()
                            .flat_map(|mixin| types_in(mixin, source))
                            .collect()
                    })
                    .unwrap_or_default(),
                _ => call_named(Some(node), source),
            }
        }
        "superclass" => named_children(node)
            .into_iter()
            .flat_map(|base| types_in(base, source))
            .collect(),
        _ => Vec::new(),
    }
}

fn lua(node: Node<'_>, source: &str) -> Vec<Found> {
    if node.kind() != "function_call" {
        return Vec::new();
    }
    let name = node.child_by_field_name("name");
    if name.is_some_and(|name| text(name, source) == "require") {
        return node
            .child_by_field_name("arguments")
            .and_then(|arguments| string_content(arguments, source))
            .map(|module| imports_binding(module, bindings_of_declarator(node, source)))
            .unwrap_or_default();
    }
    call_at(name, source)
}

fn zig(node: Node<'_>, source: &str) -> Vec<Found> {
    match node.kind() {
        "builtin_function" => {
            let is_import = child_of_kind(node, &["builtin_identifier"])
                .is_some_and(|builtin| text(builtin, source) == "@import");
            if !is_import {
                return Vec::new();
            }
            string_content(node, source)
                .map(|path| imports_binding(path, bindings_of_declarator(node, source)))
                .unwrap_or_default()
        }
        "call_expression" => call_at(node.child_by_field_name("function"), source),
        _ => Vec::new(),
    }
}

fn elixir(node: Node<'_>, source: &str) -> Vec<Found> {
    if node.kind() != "call" {
        return Vec::new();
    }
    let Some(target) = node.child_by_field_name("target") else {
        return Vec::new();
    };
    let keyword = (target.kind() == "identifier").then(|| text(target, source));
    let is_head = node
        .parent()
        .filter(|parent| parent.kind() == "arguments")
        .and_then(|arguments| arguments.parent())
        .and_then(|definition| definition.child_by_field_name("target"))
        .is_some_and(|definer| {
            matches!(
                text(definer, source),
                "def" | "defp" | "defmacro" | "defmacrop" | "defguard"
            )
        });
    if is_head {
        return Vec::new();
    }
    let modules = || {
        child_of_kind(node, &["arguments"])
            .and_then(|arguments| arguments.named_child(0))
            .map(|module| match module.kind() {
                "dot" => {
                    let prefix = module
                        .child_by_field_name("left")
                        .map_or("", |left| text(left, source));
                    module
                        .child_by_field_name("right")
                        .map(named_children)
                        .unwrap_or_default()
                        .into_iter()
                        .map(|member| format!("{prefix}.{}", text(member, source)))
                        .collect()
                }
                "alias" => vec![text(module, source).to_owned()],
                _ => Vec::new(),
            })
            .unwrap_or_default()
    };
    match keyword {
        Some("alias") => modules()
            .into_iter()
            .map(|module| {
                let binding = module.rsplit('.').next().map(str::to_owned);
                Found::Import(module, binding)
            })
            .collect(),
        Some("import" | "use") => modules()
            .into_iter()
            .map(|module| Found::Import(module, Some("*".into())))
            .collect(),
        Some("require") => modules()
            .into_iter()
            .map(|module| {
                let binding = module.split('.').next().map(str::to_owned);
                Found::Import(module, binding)
            })
            .collect(),
        Some("behaviour") => modules()
            .into_iter()
            .map(|module| match module.rsplit_once('.') {
                Some((qualifier, name)) => {
                    Found::Inherits(name.to_owned(), Some(qualifier.to_owned()))
                }
                None => Found::Inherits(module, None),
            })
            .collect(),
        Some(name) if is_keyword_call(SourceKind::Elixir, name) => Vec::new(),
        _ => call_at(Some(target), source),
    }
}

fn found_at(language: SourceKind, node: Node<'_>, source: &str) -> Vec<Found> {
    match language {
        SourceKind::Typescript | SourceKind::Tsx | SourceKind::Javascript => {
            ecmascript(node, source)
        }
        SourceKind::Python => python(node, source),
        SourceKind::Rust => rust(node, source),
        SourceKind::Go => go(node, source),
        SourceKind::Java => java(node, source),
        SourceKind::Kotlin => kotlin(node, source),
        SourceKind::Scala => scala(node, source),
        SourceKind::Csharp => csharp(node, source),
        SourceKind::Swift => swift(node, source),
        SourceKind::C | SourceKind::Cpp => c_family(node, source),
        SourceKind::Php => php(node, source),
        SourceKind::Ruby => ruby(node, source),
        SourceKind::Lua => lua(node, source),
        SourceKind::Zig => zig(node, source),
        SourceKind::Elixir => elixir(node, source),
        SourceKind::Markdown | SourceKind::Text => Vec::new(),
    }
}

/// The innermost declaration that contains `node`, starting at `node` itself.
fn enclosing(language: SourceKind, node: Node<'_>, source: &str) -> Option<String> {
    std::iter::successors(Some(node), Node::parent).find_map(|ancestor| {
        declaration_for(language, ancestor, source)
            .filter(|declaration| declaration.kind != Kind::Heading)
            .map(|declaration| declaration.name.to_owned())
    })
}

/// Distinct references in `root`, each at the line of its first occurrence.
pub(super) fn extract(language: SourceKind, root: Node<'_>, source: &str) -> Vec<Reference> {
    // Keyed by references without their line.
    let mut found: BTreeMap<Reference, u32> = BTreeMap::new();
    let mut exports = Vec::new();
    let mut cursor = root.walk();
    loop {
        let node = cursor.node();
        for item in found_at(language, node, source) {
            let (kind, target, qualifier, imported, exported) = match item {
                Found::Import(target, binding) => (EdgeKind::Import, target, binding, None, None),
                Found::ModuleName(name) => (
                    EdgeKind::Import,
                    name.module,
                    name.qualifier,
                    name.imported,
                    name.exported,
                ),
                Found::Export { local, exported } => {
                    exports.push((local, exported));
                    continue;
                }
                Found::Call(name, qualifier) => (EdgeKind::Call, name, qualifier, None, None),
                Found::Inherits(name, qualifier) => {
                    (EdgeKind::Inherits, name, qualifier, None, None)
                }
            };
            if target.is_empty()
                || (kind == EdgeKind::Call
                    && qualifier.is_none()
                    && is_keyword_call(language, &target))
            {
                continue;
            }
            // A call node such as Elixir's `def` can itself be a declaration, so a call starts at
            // its parent while a type's own heritage belongs to that type.
            let from_symbol = match kind {
                EdgeKind::Import => None,
                EdgeKind::Call => node
                    .parent()
                    .and_then(|parent| enclosing(language, parent, source)),
                EdgeKind::Inherits => enclosing(language, node, source),
            };
            let line = u32::try_from(node.start_position().row + 1).unwrap_or(u32::MAX);
            let key = Reference {
                kind,
                from_symbol,
                line: 0,
                target,
                qualifier,
                imported,
                exported,
            };
            if found.len() < MAX_REFERENCES_PER_FILE || found.contains_key(&key) {
                found
                    .entry(key)
                    .and_modify(|first| *first = (*first).min(line))
                    .or_insert(line);
            }
        }
        if cursor.goto_first_child() {
            continue;
        }
        while !cursor.goto_next_sibling() {
            if !cursor.goto_parent() {
                let found = found
                    .into_iter()
                    .map(|(reference, line)| Reference { line, ..reference })
                    .collect();
                let mut references = with_exports(found, &exports);
                references.sort_by(|left, right| {
                    (left.line, left.kind, &left.target).cmp(&(
                        right.line,
                        right.kind,
                        &right.target,
                    ))
                });
                return references;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn references(language: SourceKind, source: &str) -> Vec<(EdgeKind, String, String, String)> {
        let mut parser = tree_sitter::Parser::new();
        parser
            .set_language(&super::super::grammar(language).unwrap())
            .unwrap();
        let tree = parser.parse(source, None).unwrap();
        extract(language, tree.root_node(), source)
            .into_iter()
            .map(|reference| {
                (
                    reference.kind,
                    reference.from_symbol.unwrap_or_default(),
                    reference.target,
                    reference.qualifier.unwrap_or_default(),
                )
            })
            .collect()
    }

    fn of_kind(
        all: &[(EdgeKind, String, String, String)],
        kind: EdgeKind,
    ) -> Vec<(&str, &str, &str)> {
        let mut found: Vec<_> = all
            .iter()
            .filter(|reference| reference.0 == kind)
            .map(|(_, from, target, qualifier)| {
                (from.as_str(), target.as_str(), qualifier.as_str())
            })
            .collect();
        if kind != Import {
            found.sort_unstable();
        }
        found
    }

    use EdgeKind::{Call, Import, Inherits};

    #[test]
    fn reads_ecmascript_imports_calls_heritage_and_components() {
        let source = "import { a as b, c } from './x';\nimport * as ns from '../y';\nimport 'side';\nexport { e } from './e';\nconst r = require('./r');\nclass A extends Base implements C, D {}\ninterface I extends J {}\nfunction f() { ns.g(1); h(); new K(); this.m(); b(); }\n";
        let all = references(SourceKind::Typescript, source);
        assert_eq!(
            of_kind(&all, Import),
            [
                ("", "./x", "b"),
                ("", "./x", "c"),
                ("", "../y", "ns"),
                ("", "side", ""),
                ("", "./e", ""),
                ("", "./r", "r"),
            ]
        );
        assert_eq!(
            of_kind(&all, Inherits),
            [
                ("A", "Base", ""),
                ("A", "C", ""),
                ("A", "D", ""),
                ("I", "J", "")
            ]
        );
        assert_eq!(
            of_kind(&all, Call),
            [
                ("f", "K", ""),
                ("f", "b", ""),
                ("f", "g", "ns"),
                ("f", "h", ""),
                ("f", "m", "this")
            ]
        );
        let tsx = references(
            SourceKind::Tsx,
            "const C = () => <Widget.Item a={f()} />;\n",
        );
        assert_eq!(
            of_kind(&tsx, Call),
            [("C", "Item", "Widget"), ("C", "f", "")]
        );
    }

    #[test]
    fn reads_the_names_ecmascript_modules_import_and_export() {
        let source = "import d, { a as b, c } from './x';\nimport * as ns from './y';\nexport { e, f as g, default as h } from './z';\nexport * from './all';\nexport * as whole from './w';\nexport { b, c as renamed, local };\nexport default ns;\nexport {} from './side';\n";
        let mut parser = tree_sitter::Parser::new();
        parser
            .set_language(&super::super::grammar(SourceKind::Typescript).unwrap())
            .unwrap();
        let tree = parser.parse(source, None).unwrap();
        let found: Vec<_> = extract(SourceKind::Typescript, tree.root_node(), source)
            .into_iter()
            .map(|reference| {
                let [bound, imported, exported] =
                    [reference.qualifier, reference.imported, reference.exported]
                        .map(Option::unwrap_or_default);
                [reference.target, bound, imported, exported].join(" ")
            })
            .collect();
        assert_eq!(
            found,
            [
                "./x b a b",
                "./x c  renamed",
                "./x d default ",
                "./y ns * default",
                "./z   e",
                "./z  default h",
                "./z  f g",
                "./all   *",
                "./w  * whole",
                "./side   ",
            ]
        );
    }

    #[test]
    fn names_no_target_for_curried_or_indexed_callees() {
        let cases = [
            (
                SourceKind::Typescript,
                "function f() { make(a)(b); handlers[key](x); obj.get(c)(d); }\n",
            ),
            (
                SourceKind::Python,
                "def f():\n    make(a)(b)\n    handlers[key](x)\n    obj.get(c)(d)\n",
            ),
            (
                SourceKind::Rust,
                "fn f() { make(a)(b); handlers[key](x); obj.get(c)(d); }\n",
            ),
            (
                SourceKind::Go,
                "package p\nfunc f() { make(a)(b); handlers[key](x); obj.get(c)(d) }\n",
            ),
            (
                SourceKind::C,
                "void f() { make(a)(b); handlers[key](x); obj.get(c)(d); }\n",
            ),
            (
                SourceKind::Lua,
                "function f() make(a)(b); handlers[key](x); obj.get(c)(d) end\n",
            ),
        ];
        for (language, source) in cases {
            let all = references(language, source);
            let mut names: Vec<&str> = of_kind(&all, Call)
                .into_iter()
                .map(|(_, target, _)| target)
                .collect();
            names.dedup();
            assert_eq!(names, ["get", "make"], "{language:?}");
        }
    }

    #[test]
    fn binds_each_name_of_a_destructured_require() {
        let all = references(
            SourceKind::Javascript,
            "const { a, b: c, d = 1, ...rest } = require('./x');\nconst [e] = require('./y');\n",
        );
        assert_eq!(
            of_kind(&all, Import),
            [
                ("", "./x", "a"),
                ("", "./x", "c"),
                ("", "./x", "d"),
                ("", "./x", "rest"),
                ("", "./y", "e"),
            ]
        );
    }

    #[test]
    fn reads_python_imports_calls_and_bases() {
        let source = "import os.path\nimport a.b as c\nfrom . import x\nfrom .m import y as z\nfrom ..p.q import *\nclass A(B, mod.C, metaclass=M):\n    def f(self):\n        g(1)\n        self.h()\n        mod.k()\n";
        let all = references(SourceKind::Python, source);
        assert_eq!(
            of_kind(&all, Import),
            [
                ("", "os.path", "os"),
                ("", "a.b", "c"),
                ("", ".x", "x"),
                ("", ".m.y", "z"),
                ("", "..p.q", "*"),
            ]
        );
        assert_eq!(of_kind(&all, Inherits), [("A", "B", ""), ("A", "C", "mod")]);
        assert_eq!(
            of_kind(&all, Call),
            [("f", "g", ""), ("f", "h", "self"), ("f", "k", "mod")]
        );
    }

    #[test]
    fn reads_rust_use_trees_modules_calls_and_trait_impls() {
        let source = "mod a;\nmod inline {}\nuse crate::x::{self, Y, z::W as V};\nuse super::q::*;\nuse std::io;\nimpl fmt::Display for S {}\ntrait U: V + W {}\nfn f() { g(); a::b(); s.m(); X::new(); compute().then(); }\n";
        let all = references(SourceKind::Rust, source);
        assert_eq!(
            of_kind(&all, Import),
            [
                ("", "self::a", "a"),
                ("", "crate::x", "x"),
                ("", "crate::x::Y", "Y"),
                ("", "crate::x::z::W", "V"),
                ("", "super::q", "*"),
                ("", "std::io", "io"),
            ]
        );
        assert_eq!(
            of_kind(&all, Inherits),
            [("S", "Display", "fmt"), ("U", "V", ""), ("U", "W", "")]
        );
        assert_eq!(
            of_kind(&all, Call),
            [
                ("f", "b", "a"),
                ("f", "compute", ""),
                ("f", "g", ""),
                ("f", "m", "s"),
                ("f", "new", "X"),
                ("f", "then", "compute()"),
            ]
        );
    }

    #[test]
    fn reads_go_imports_selector_calls_and_embedding() {
        let source = "package p\nimport (\n  f \"fmt\"\n  \"example.com/m/pkg/q\"\n  _ \"embed\"\n)\ntype S struct {\n  Base\n  name string\n}\nfunc F() { f.Println(1); q.Run(); G() }\n";
        let all = references(SourceKind::Go, source);
        assert_eq!(
            of_kind(&all, Import),
            [
                ("", "fmt", "f"),
                ("", "example.com/m/pkg/q", "q"),
                ("", "embed", "")
            ]
        );
        assert_eq!(of_kind(&all, Inherits), [("S", "Base", "")]);
        assert_eq!(
            of_kind(&all, Call),
            [("F", "G", ""), ("F", "Println", "f"), ("F", "Run", "q")]
        );
    }

    #[test]
    fn reads_jvm_imports_invocations_and_supertypes() {
        let java = references(
            SourceKind::Java,
            "import a.c.D;\nimport static a.e.F.g;\nimport a.h.*;\nclass X extends Y implements Z, W { void m() { foo(); o.bar(); new Q(); } }\n",
        );
        assert_eq!(
            of_kind(&java, Import),
            [("", "a.c.D", "D"), ("", "a.e.F.g", "g"), ("", "a.h", "*")]
        );
        assert_eq!(
            of_kind(&java, Inherits),
            [("X", "W", ""), ("X", "Y", ""), ("X", "Z", "")]
        );
        assert_eq!(
            of_kind(&java, Call),
            [("m", "Q", ""), ("m", "bar", "o"), ("m", "foo", "")]
        );

        let kotlin = references(
            SourceKind::Kotlin,
            "import a.c.D\nimport a.e.*\nimport a.f.G as H\nclass X : Y(), Z { fun m() { foo(); o.bar() } }\n",
        );
        assert_eq!(
            of_kind(&kotlin, Import),
            [("", "a.c.D", "D"), ("", "a.e", "*"), ("", "a.f.G", "H")]
        );
        assert_eq!(of_kind(&kotlin, Inherits), [("X", "Y", ""), ("X", "Z", "")]);
        assert_eq!(
            of_kind(&kotlin, Call),
            [("m", "bar", "o"), ("m", "foo", "")]
        );

        let scala = references(
            SourceKind::Scala,
            "import a.b.C\nimport a.d.{E, F => G}\nimport a.h._\nclass X extends Y with Z { def m() = { foo(1); o.bar(2) } }\n",
        );
        assert_eq!(
            of_kind(&scala, Import),
            [
                ("", "a.b.C", "C"),
                ("", "a.d.E", "E"),
                ("", "a.d.F", "G"),
                ("", "a.h", "*")
            ]
        );
        assert_eq!(of_kind(&scala, Inherits), [("X", "Y", ""), ("X", "Z", "")]);
        assert_eq!(of_kind(&scala, Call), [("m", "bar", "o"), ("m", "foo", "")]);
    }

    #[test]
    fn reads_csharp_swift_and_c_family_references() {
        let csharp = references(
            SourceKind::Csharp,
            "using System;\nusing C = D.E;\nnamespace N { class X : Y, IZ { void M() { Foo(); o.Bar(); new Q(); } } }\n",
        );
        assert_eq!(
            of_kind(&csharp, Import),
            [("", "System", "*"), ("", "D.E", "C")]
        );
        assert_eq!(
            of_kind(&csharp, Inherits),
            [("X", "IZ", ""), ("X", "Y", "")]
        );
        assert_eq!(
            of_kind(&csharp, Call),
            [("M", "Bar", "o"), ("M", "Foo", ""), ("M", "Q", "")]
        );

        let swift = references(
            SourceKind::Swift,
            "import Foundation\nclass X: Y, P { func m() { foo(); o.bar(1) } }\n",
        );
        assert_eq!(of_kind(&swift, Import), [("", "Foundation", "*")]);
        assert_eq!(of_kind(&swift, Inherits), [("X", "P", ""), ("X", "Y", "")]);
        assert_eq!(of_kind(&swift, Call), [("m", "bar", "o"), ("m", "foo", "")]);

        let c = references(
            SourceKind::C,
            "#include <stdio.h>\n#include \"a/b.h\"\nint f() { g(1); s->h(); return 0; }\n",
        );
        assert_eq!(
            of_kind(&c, Import),
            [("", "<stdio.h>", ""), ("", "a/b.h", "")]
        );
        assert_eq!(of_kind(&c, Call), [("f", "g", ""), ("f", "h", "s")]);

        let cpp = references(
            SourceKind::Cpp,
            "class A : public B, private ns::C { void m() { N::k(); } };\n",
        );
        assert_eq!(of_kind(&cpp, Inherits), [("A", "B", ""), ("A", "C", "ns")]);
        assert_eq!(of_kind(&cpp, Call), [("m", "k", "N")]);
    }

    #[test]
    fn reads_php_ruby_lua_zig_and_elixir_references() {
        let php = references(
            SourceKind::Php,
            "<?php\nuse B\\C;\nuse D\\{E, F as G};\nrequire_once 'x.php';\nrequire __DIR__ . '/y.php';\nclass X extends Y implements Z { use T; function m() { foo(); $o->bar(); Q::baz(); new R(); } }\n",
        );
        assert_eq!(
            of_kind(&php, Import),
            [
                ("", "B\\C", "C"),
                ("", "D\\E", "E"),
                ("", "D\\F", "G"),
                ("", "x.php", ""),
                ("", "/y.php", ""),
            ]
        );
        assert_eq!(
            of_kind(&php, Inherits),
            [("X", "T", ""), ("X", "Y", ""), ("X", "Z", "")]
        );
        assert_eq!(
            of_kind(&php, Call),
            [
                ("m", "R", ""),
                ("m", "bar", "$o"),
                ("m", "baz", "Q"),
                ("m", "foo", "")
            ]
        );

        let ruby = references(
            SourceKind::Ruby,
            "require 'a/b'\nrequire_relative 'c'\nclass X < Y\n  include M\n  def m\n    foo(1)\n    Q.baz(2)\n  end\nend\n",
        );
        assert_eq!(of_kind(&ruby, Import), [("", "a/b", ""), ("", "./c", "")]);
        assert_eq!(of_kind(&ruby, Inherits), [("X", "M", ""), ("X", "Y", "")]);
        assert_eq!(of_kind(&ruby, Call), [("m", "baz", "Q"), ("m", "foo", "")]);

        let lua = references(
            SourceKind::Lua,
            "local a = require('a.b')\nfunction f() g(1); t.h(2); t:m(3) end\n",
        );
        assert_eq!(of_kind(&lua, Import), [("", "a.b", "a")]);
        assert_eq!(
            of_kind(&lua, Call),
            [("f", "g", ""), ("f", "h", "t"), ("f", "m", "t")]
        );

        let zig = references(
            SourceKind::Zig,
            "const std = @import(\"std\");\nconst a = @import(\"a.zig\");\nfn f() void { a.g(); h(1); }\n",
        );
        assert_eq!(
            of_kind(&zig, Import),
            [("", "std", "std"), ("", "a.zig", "a")]
        );
        assert_eq!(of_kind(&zig, Call), [("f", "g", "a"), ("f", "h", "")]);

        let elixir = references(
            SourceKind::Elixir,
            "defmodule A.B do\n  alias C.D\n  alias E.{F, G}\n  import H\n  @behaviour K\n  def f(x), do: D.g(x) |> h()\nend\n",
        );
        assert_eq!(
            of_kind(&elixir, Import),
            [
                ("", "C.D", "D"),
                ("", "E.F", "F"),
                ("", "E.G", "G"),
                ("", "H", "*")
            ]
        );
        assert_eq!(of_kind(&elixir, Inherits), [("A.B", "K", "")]);
        assert_eq!(of_kind(&elixir, Call), [("f", "g", "D"), ("f", "h", "")]);
    }
}
