//! Rust receivers and impl ownership evidence from the syntax tree.
use super::{StoredReference, Walk, is_callee, ref_flags};
use tree_sitter::Node;

pub(super) fn call(walk: &Walk<'_>, node: Node<'_>, up: &[Node<'_>], row: &mut StoredReference) {
    let Some(parent) = up.last().copied() else {
        return;
    };
    if !matches!(parent.kind(), "field_expression" | "scoped_identifier") || !is_callee(node, up) {
        return;
    }
    let instance = parent.kind() == "field_expression";
    let field = if instance { "value" } else { "path" };
    let Some(receiver) = parent.child_by_field_name(field) else {
        return;
    };
    let owner = if instance && receiver.kind() == "identifier" {
        local_type(walk, receiver, up)
    } else if instance {
        value_type(walk, receiver, up)
    } else {
        type_path(walk, receiver, up).map(|path| (path, false))
    };
    // The existing self rule can identify the enclosing generic impl block.
    if owner.is_none() && row.flags & ref_flags::SELF_RECEIVER != 0 {
        return;
    }
    row.flags = (row.flags & ref_flags::LEXICAL)
        | ref_flags::MEMBER
        | ref_flags::CALL
        | ref_flags::RUST_CALL;
    if !instance {
        row.flags |= ref_flags::RUST_SCOPED_CALL;
    }
    row.qualifier = None;
    row.specifier = None;
    if let Some((owner, constructor)) = owner {
        row.qualifier = Some(owner);
        if constructor {
            row.flags |= ref_flags::RUST_CONSTRUCTED;
        }
    }
}

pub(super) fn implementation(
    walk: &Walk<'_>,
    node: Node<'_>,
    up: &[Node<'_>],
    enclosing: Option<&symslice_core::StoredSymbol>,
) -> Option<StoredReference> {
    let [.., implementation, list, function] = up else {
        return None;
    };
    if function.kind() != "function_item"
        || list.kind() != "declaration_list"
        || implementation.kind() != "impl_item"
        || function.child_by_field_name("name")? != node
    {
        return None;
    }
    let symbol = enclosing.filter(|symbol| symbol.name == walk.text(node))?;
    let owner = type_path(
        walk,
        implementation.child_by_field_name("type")?,
        &up[..up.len() - 3],
    )?;
    let mut flags = 0;
    if walk.text(node) == "new"
        && function
            .child_by_field_name("return_type")
            .is_some_and(|ty| {
                walk.text(ty) == "Self"
                    || type_path(walk, ty, up).as_deref() == Some(owner.as_str())
            })
    {
        flags |= ref_flags::RUST_CONSTRUCTED;
    }
    let point = node.start_position();
    Some(StoredReference {
        name: format!("{}{}", ref_flags::RUST_IMPL_PREFIX, symbol.name),
        line: point.row as u32 + 1,
        column: point.column as u32 + 1,
        enclosing: Some(symbol.id.clone()),
        qualifier: Some(owner),
        specifier: None,
        flags,
    })
}

fn local_type(walk: &Walk<'_>, receiver: Node<'_>, up: &[Node<'_>]) -> Option<(String, bool)> {
    let name = walk.text(receiver);
    let mut child = receiver;
    for (index, scope) in up.iter().copied().enumerate().rev() {
        let binding = match scope.kind() {
            "block" => {
                let mut statement = child.prev_named_sibling();
                let mut binding = None;
                while let Some(previous) = statement {
                    if previous.kind() == "let_declaration" && binds(walk, previous, name) {
                        binding = Some(previous);
                        break;
                    }
                    statement = previous.prev_named_sibling();
                }
                binding
            }
            "function_item" | "closure_expression" => {
                scope.child_by_field_name("parameters").and_then(|params| {
                    params
                        .named_children(&mut params.walk())
                        .find(|param| binds(walk, *param, name) || walk.text(*param) == name)
                })
            }
            "for_expression" | "match_arm" if binds(walk, scope, name) => return None,
            "if_expression" | "while_expression"
                if scope.child_by_field_name("condition").is_some_and(|cond| {
                    cond.kind() != "identifier" && contains_name(walk, cond, name)
                }) =>
            {
                return None;
            }
            _ => None,
        };
        if let Some(binding) = binding {
            let pattern = binding.child_by_field_name("pattern")?;
            if walk.text(pattern) != name {
                return None;
            }
            let visible = &up[..=index];
            if let Some(ty) = binding.child_by_field_name("type") {
                return type_path(walk, ty, visible).map(|path| (path, false));
            }
            return value_type(walk, binding.child_by_field_name("value")?, visible);
        }
        if scope.kind() == "function_item" {
            return None;
        }
        child = scope;
    }
    None
}

fn binds(walk: &Walk<'_>, node: Node<'_>, name: &str) -> bool {
    node.child_by_field_name("pattern")
        .is_some_and(|pattern| contains_name(walk, pattern, name))
}

fn contains_name(walk: &Walk<'_>, node: Node<'_>, name: &str) -> bool {
    if node.named_child_count() == 0 {
        return walk.text(node) == name;
    }
    node.named_children(&mut node.walk())
        .any(|child| contains_name(walk, child, name))
}

fn value_type(walk: &Walk<'_>, mut value: Node<'_>, up: &[Node<'_>]) -> Option<(String, bool)> {
    while matches!(
        value.kind(),
        "reference_expression" | "parenthesized_expression"
    ) {
        value = value
            .child_by_field_name("value")
            .or_else(|| value.named_child(0))?;
    }
    let (path, constructor) = match value.kind() {
        "struct_expression" => (value.child_by_field_name("name")?, false),
        "self" => (value, false),
        "call_expression" => {
            let function = value.child_by_field_name("function")?;
            if function.kind() != "scoped_identifier"
                || walk.text(function.child_by_field_name("name")?) != "new"
            {
                return None;
            }
            (function.child_by_field_name("path")?, true)
        }
        _ => return None,
    };
    type_path(walk, path, up).map(|path| (path, constructor))
}

fn type_path(walk: &Walk<'_>, mut node: Node<'_>, up: &[Node<'_>]) -> Option<String> {
    while node.kind() == "reference_type" {
        node = node.child_by_field_name("type")?;
    }
    let path = walk.text(node);
    if matches!(path, "self" | "Self") {
        let index = up.iter().rposition(|scope| scope.kind() == "impl_item")?;
        return type_path(walk, up[index].child_by_field_name("type")?, &up[..index]);
    }
    if !matches!(
        node.kind(),
        "type_identifier"
            | "identifier"
            | "scoped_type_identifier"
            | "scoped_identifier"
            | "crate"
            | "super"
    ) {
        return None;
    }
    let parts: Vec<_> = path.split("::").map(str::trim).collect();
    if !parts.iter().all(|part| {
        !part.is_empty() && part.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
    }) {
        return None;
    }
    let first = *parts.first()?;
    if up.iter().rev().any(|scope| {
        scope
            .child_by_field_name("type_parameters")
            .is_some_and(|params| contains_name(walk, params, first))
    }) {
        return None;
    }
    qualify(walk, &parts, up)
}

fn qualify(walk: &Walk<'_>, parts: &[&str], up: &[Node<'_>]) -> Option<String> {
    let first = *parts.first()?;
    if first == "crate" {
        return Some(parts.join("::"));
    }
    if !matches!(first, "self" | "super") {
        for (index, scope) in up.iter().copied().enumerate().rev() {
            if let Some(import) = scoped_import(walk, scope, first)? {
                let mut path = local_prefix(walk, &up[..index], &import);
                for part in &parts[1..] {
                    path.push_str("::");
                    path.push_str(part);
                }
                return Some(path);
            }
            if scope.kind() == "mod_item" {
                break;
            }
        }
    }
    Some(local_prefix(walk, up, &parts.join("::")))
}

fn local_prefix(walk: &Walk<'_>, up: &[Node<'_>], path: &str) -> String {
    let mut parts = path.split("::").peekable();
    if parts.peek() == Some(&"crate") {
        return path.to_owned();
    }
    let mut module = vec!["self"];
    module.extend(
        up.iter()
            .filter(|scope| scope.kind() == "mod_item")
            .filter_map(|scope| scope.child_by_field_name("name"))
            .map(|name| walk.text(name)),
    );
    if parts.peek() == Some(&"self") {
        parts.next();
    }
    while parts.peek() == Some(&"super") && module.len() > 1 {
        parts.next();
        module.pop();
    }
    if parts.peek() == Some(&"super") {
        module.clear();
    }
    module.extend(parts);
    module.join("::")
}

// A lookup distinguishes an ambiguous binding from an absent binding.
fn scoped_import(walk: &Walk<'_>, scope: Node<'_>, name: &str) -> Option<Option<String>> {
    if !matches!(scope.kind(), "source_file" | "declaration_list" | "block") {
        return Some(None);
    }
    let mut matches = Vec::new();
    for node in scope.named_children(&mut scope.walk()) {
        if node.kind() == "use_declaration"
            && let Some(argument) = node.child_by_field_name("argument")
        {
            collect_import(walk, argument, "", Some(name), &mut matches);
        }
    }
    matches.sort_unstable();
    matches.dedup();
    match matches.len() {
        0 => Some(None),
        1 => Some(matches.pop().map(|(_, path)| path)),
        _ => None,
    }
}

pub(super) fn reexports(walk: &Walk<'_>, node: Node<'_>, up: &[Node<'_>]) -> Vec<StoredReference> {
    let mut exported = Vec::new();
    let Some(argument) = node.child_by_field_name("argument") else {
        return exported;
    };
    if up
        .last()
        .is_none_or(|parent| !matches!(parent.kind(), "source_file" | "declaration_list"))
        || !node
            .named_children(&mut node.walk())
            .any(|child| child.kind() == "visibility_modifier")
        || node
            .prev_named_sibling()
            .is_some_and(|sibling| sibling.kind() == "attribute_item")
    {
        return exported;
    }
    let mut bindings = Vec::new();
    collect_import(walk, argument, "", None, &mut bindings);
    let point = argument.start_position();
    for (name, path) in bindings {
        exported.push(StoredReference {
            name: format!("{}{name}", ref_flags::RUST_REEXPORT_PREFIX),
            line: point.row as u32 + 1,
            column: point.column as u32 + 1,
            enclosing: None,
            qualifier: Some(local_prefix(walk, up, &path)),
            specifier: Some(local_prefix(walk, up, &name)),
            flags: 0,
        });
    }
    exported
}

fn collect_import(
    walk: &Walk<'_>,
    node: Node<'_>,
    prefix: &str,
    name: Option<&str>,
    matches: &mut Vec<(String, String)>,
) {
    let (binding, target) = match node.kind() {
        "scoped_use_list" => {
            let path = node
                .child_by_field_name("path")
                .map_or("", |path| walk.text(path));
            let prefix = format!("{prefix}{path}::");
            if let Some(list) = node.child_by_field_name("list") {
                collect_import(walk, list, &prefix, name, matches);
            }
            return;
        }
        "use_list" => {
            for child in node.named_children(&mut node.walk()) {
                collect_import(walk, child, prefix, name, matches);
            }
            return;
        }
        "use_wildcard" => return,
        "use_as_clause" => {
            let (Some(alias), Some(path)) = (
                node.child_by_field_name("alias"),
                node.child_by_field_name("path"),
            ) else {
                return;
            };
            (walk.text(alias), format!("{prefix}{}", walk.text(path)))
        }
        "self" => {
            let path = prefix.trim_end_matches("::");
            (path.rsplit("::").next().unwrap_or(""), path.to_owned())
        }
        _ => {
            let path = walk.text(node);
            (
                path.rsplit("::").next().unwrap_or("").trim(),
                format!("{prefix}{path}"),
            )
        }
    };
    if !binding.is_empty() && name.is_none_or(|name| name == binding) {
        matches.push((
            binding.to_owned(),
            target
                .split("::")
                .map(str::trim)
                .collect::<Vec<_>>()
                .join("::"),
        ));
    }
}
