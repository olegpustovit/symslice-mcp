//! Rust receivers and impl ownership evidence from the syntax tree.
use super::{StoredReference, Walk, is_callee, ref_flags};
use tree_sitter::Node;

pub(super) fn call(walk: &Walk<'_>, node: Node<'_>, up: &[Node<'_>], row: &mut StoredReference) {
    let Some(parent) = up.last().copied() else {
        return;
    };
    let direct = is_callee(node, up);
    let generic = matches!(up, [.., call, wrapper, member]
        if wrapper.kind() == "generic_function"
            && wrapper.child_by_field_name("function") == Some(*member)
            && call.kind() == "call_expression"
            && call.child_by_field_name("function") == Some(*wrapper)
            && parent.child_by_field_name(if parent.kind() == "field_expression" { "field" } else { "name" }) == Some(node));
    if !matches!(parent.kind(), "field_expression" | "scoped_identifier") || !(direct || generic) {
        return;
    }
    let instance = parent.kind() == "field_expression";
    let field = if instance { "value" } else { "path" };
    let Some(receiver) = parent.child_by_field_name(field) else {
        return;
    };
    let owner = if instance {
        receiver_value(walk, receiver, up)
    } else {
        scoped_owner(walk, receiver, up).map(|path| (path, false))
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

pub(super) fn trait_link(
    walk: &Walk<'_>,
    node: Node<'_>,
    up: &[Node<'_>],
    enclosing: Option<&symslice_core::StoredSymbol>,
) -> Option<StoredReference> {
    let [outer @ .., implementation, list, function] = up else {
        return None;
    };
    if function.kind() != "function_item"
        || list.kind() != "declaration_list"
        || implementation.kind() != "impl_item"
        || function.child_by_field_name("name")? != node
    {
        return None;
    }
    let trait_node = implementation.child_by_field_name("trait")?;
    let trait_node = if trait_node.kind() == "generic_type" {
        trait_node.child_by_field_name("type")?
    } else {
        trait_node
    };
    let name = enclosing.filter(|symbol| symbol.name == walk.text(node))?;
    let qualifier = trait_paths(walk, trait_node, outer)?;
    let point = node.start_position();
    Some(StoredReference {
        name: name.name.clone(),
        line: point.row as u32 + 1,
        column: point.column as u32 + 1,
        enclosing: None,
        qualifier: Some(qualifier),
        specifier: None,
        flags: ref_flags::RUST_TRAIT_LINK,
    })
}

fn trait_paths(walk: &Walk<'_>, node: Node<'_>, up: &[Node<'_>]) -> Option<String> {
    let name = walk.text(node);
    let mut paths = type_path(walk, node, up)?;
    if node.kind() != "type_identifier" || paths != local_prefix(walk, up, name) {
        return Some(paths);
    }
    for (index, scope) in up.iter().copied().enumerate().rev() {
        if matches!(scope.kind(), "source_file" | "declaration_list" | "block") {
            for declaration in scope.named_children(&mut scope.walk()) {
                if declaration.kind() != "use_declaration" {
                    continue;
                }
                let mut globs = Vec::new();
                collect_globs(
                    walk,
                    declaration.child_by_field_name("argument")?,
                    "",
                    &mut globs,
                );
                for glob in globs {
                    if !matches!(glob.split("::").next(), Some("crate" | "self" | "super")) {
                        return None;
                    }
                    let candidate = local_prefix(walk, &up[..index], &format!("{glob}::{name}"));
                    paths.push('|');
                    paths.push_str(&candidate);
                }
            }
        }
        if scope.kind() == "mod_item" {
            break;
        }
    }
    Some(paths)
}

fn collect_globs(walk: &Walk<'_>, node: Node<'_>, prefix: &str, paths: &mut Vec<String>) {
    match node.kind() {
        "scoped_use_list" => {
            let path = node
                .child_by_field_name("path")
                .map_or("", |path| walk.text(path));
            if let Some(list) = node.child_by_field_name("list") {
                collect_globs(walk, list, &format!("{prefix}{path}::"), paths);
            }
        }
        "use_list" => {
            for child in node.named_children(&mut node.walk()) {
                collect_globs(walk, child, prefix, paths);
            }
        }
        "use_wildcard" => {
            let path = node.named_child(0).map_or("", |path| walk.text(path));
            paths.push(format!("{prefix}{path}").trim_end_matches("::").to_owned());
        }
        _ => {}
    }
}

pub(super) fn implementation(
    walk: &Walk<'_>,
    node: Node<'_>,
    up: &[Node<'_>],
    enclosing: Option<&symslice_core::StoredSymbol>,
) -> Option<StoredReference> {
    let [.., owner_node, list, function] = up else {
        return None;
    };
    if function.kind() == "field_declaration" {
        return field_record(walk, node, up);
    }
    if function.kind() != "function_item"
        || list.kind() != "declaration_list"
        || !matches!(owner_node.kind(), "impl_item" | "trait_item")
        || function.child_by_field_name("name")? != node
    {
        return None;
    }
    let symbol = enclosing.filter(|symbol| symbol.name == walk.text(node))?;
    let outer = &up[..up.len() - 3];
    let (owner, trait_path) = if owner_node.kind() == "trait_item" {
        let name = walk.text(owner_node.child_by_field_name("name")?);
        (format!("@{}", local_prefix(walk, outer, name)), None)
    } else {
        let ty = owner_node.child_by_field_name("type")?;
        let owner = type_path(walk, ty, outer).or_else(|| {
            owner_node
                .child_by_field_name("trait")
                .is_none()
                .then(|| nominal_impl_owner(walk, ty, &up[..up.len() - 2]))
                .flatten()
        })?;
        let trait_path = owner_node
            .child_by_field_name("trait")
            .and_then(|ty| type_path(walk, ty, outer));
        (owner, trait_path)
    };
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
        specifier: trait_path,
        flags,
    })
}

fn local_type(walk: &Walk<'_>, receiver: Node<'_>, up: &[Node<'_>]) -> Option<(String, bool)> {
    let name = walk.text(receiver);
    let mut child = receiver;
    for (index, scope) in up.iter().copied().enumerate().rev() {
        let binding = match scope.kind() {
            "block" => {
                let mut nested = child;
                while nested.parent()? != scope {
                    nested = nested.parent()?;
                }
                let mut statement = nested.prev_named_sibling();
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
                    matches!(cond.kind(), "let_condition" | "let_chain")
                        && contains_name(walk, cond, name)
                }) =>
            {
                return None;
            }
            _ => None,
        };
        if let Some(binding) = binding {
            let pattern = binding.child_by_field_name("pattern")?;
            let visible = &up[..=index];
            if pattern.kind() == "tuple_pattern" {
                let element = pattern
                    .named_children(&mut pattern.walk())
                    .position(|part| {
                        walk.text(part)
                            .strip_prefix("mut ")
                            .unwrap_or_else(|| walk.text(part))
                            == name
                    })?;
                if let Some(ty) = binding.child_by_field_name("type") {
                    let ty = ty.named_child(u32::try_from(element).ok()?)?;
                    return receiver_type(walk, ty, visible).map(|path| (path, false));
                }
                let (owner, constructor) =
                    value_type(walk, binding.child_by_field_name("value")?, visible)?;
                return (owner.rsplit('|').next()?.starts_with('!') && !constructor)
                    .then(|| (format!("{owner}#{element}"), false));
            }
            if walk.text(pattern) != name {
                return None;
            }
            if let Some(ty) = binding.child_by_field_name("type") {
                return receiver_type(walk, ty, visible).map(|path| (path, false));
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

pub(super) fn declared_result(
    walk: &Walk<'_>,
    node: Node<'_>,
    up: &[Node<'_>],
    enclosing: Option<&symslice_core::StoredSymbol>,
) -> Option<StoredReference> {
    let [outer @ .., function] = up else {
        return None;
    };
    let symbol = enclosing?;
    if function.kind() != "function_item"
        || function.child_by_field_name("name")? != node
        || symbol.name != walk.text(node)
    {
        return None;
    }
    let ty = function.child_by_field_name("return_type")?;
    let result = if ty.kind() == "tuple_type" {
        let types: Vec<_> = ty
            .named_children(&mut ty.walk())
            .filter(|node| !node.is_extra())
            .map(|child| receiver_type(walk, child, up).unwrap_or_else(|| "?".to_owned()))
            .collect();
        format!(";{}", types.join(";"))
    } else {
        receiver_type(walk, ty, up)?
    };
    let owner = match outer {
        [modules @ .., implementation, list]
            if implementation.kind() == "impl_item" && list.kind() == "declaration_list" =>
        {
            if implementation.child_by_field_name("trait").is_some() {
                return None;
            }
            let ty = implementation.child_by_field_name("type")?;
            type_path(walk, ty, modules)
                .or_else(|| nominal_impl_owner(walk, ty, &outer[..outer.len() - 1]))?
        }
        _ if outer
            .iter()
            .all(|node| matches!(node.kind(), "source_file" | "mod_item" | "declaration_list")) =>
        {
            local_prefix(walk, outer, "self")
        }
        _ => return None,
    };
    let point = node.start_position();
    Some(StoredReference {
        name: format!("@rust-result:{}", symbol.name),
        line: point.row as u32 + 1,
        column: (point.column as u32 + 1) | (1 << 30),
        enclosing: Some(symbol.id.clone()),
        qualifier: Some(owner),
        specifier: Some(result),
        flags: 0,
    })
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

fn field_record(walk: &Walk<'_>, node: Node<'_>, up: &[Node<'_>]) -> Option<StoredReference> {
    let [modules @ .., structure, fields, field] = up else {
        return None;
    };
    if structure.kind() != "struct_item"
        || fields.kind() != "field_declaration_list"
        || modules.iter().any(|scope| scope.kind() == "block")
        || field.child_by_field_name("name")? != node
    {
        return None;
    }
    let owner = local_prefix(
        walk,
        modules,
        walk.text(structure.child_by_field_name("name")?),
    );
    let point = node.start_position();
    Some(StoredReference {
        name: format!("@rust-field:{}", walk.text(node)),
        line: point.row as u32 + 1,
        column: point.column as u32 + 1,
        enclosing: None,
        qualifier: Some(owner),
        specifier: receiver_type(walk, field.child_by_field_name("type")?, up),
        flags: 0,
    })
}

fn receiver_value(walk: &Walk<'_>, mut value: Node<'_>, up: &[Node<'_>]) -> Option<(String, bool)> {
    let mut fields = Vec::new();
    loop {
        match value.kind() {
            "field_expression" => {
                let field = value.child_by_field_name("field")?;
                if field.kind() != "field_identifier" {
                    return None;
                }
                fields.push(walk.text(field));
                value = value.child_by_field_name("value")?;
            }
            "reference_expression" | "parenthesized_expression" => {
                value = value
                    .child_by_field_name("value")
                    .or_else(|| value.named_child(0))?;
            }
            _ => break,
        }
    }
    let (mut owner, constructor) = if value.kind() == "identifier" {
        local_type(walk, value, up)?
    } else if value.kind() == "self" && !fields.is_empty() {
        // A field belongs to the inherent struct even inside a trait impl.
        let index = up.iter().rposition(|scope| scope.kind() == "impl_item")?;
        let ty = up[index].child_by_field_name("type")?;
        let owner = type_path(walk, ty, &up[..index])
            .or_else(|| nominal_impl_owner(walk, ty, &up[..=index]))?;
        (owner, false)
    } else {
        value_type(walk, value, up)?
    };
    for field in fields.into_iter().rev() {
        owner.push('|');
        owner.push_str(field);
    }
    Some((owner, constructor))
}

fn scoped_owner(walk: &Walk<'_>, path: Node<'_>, up: &[Node<'_>]) -> Option<String> {
    if path.kind() == "bracketed_type" {
        let ty = path.named_child(0)?;
        if ty.kind() == "qualified_type" {
            let receiver = type_path(walk, ty.child_by_field_name("type")?, up)?;
            let trait_path = type_path(walk, ty.child_by_field_name("alias")?, up)?;
            return Some(format!("{receiver}|@{trait_path}"));
        }
        return type_path(walk, ty, up);
    }
    if path.kind() == "self" {
        return Some(local_prefix(walk, up, "self"));
    }
    receiver_type(walk, path, up)
}

fn receiver_type(walk: &Walk<'_>, mut ty: Node<'_>, up: &[Node<'_>]) -> Option<String> {
    while ty.kind() == "reference_type" {
        ty = ty.child_by_field_name("type")?;
    }
    if ty.kind() == "dynamic_type" {
        return type_path(walk, ty.child_by_field_name("trait")?, up)
            .map(|path| format!("@{path}"));
    }
    if ty.kind() == "generic_type" {
        let base = ty.child_by_field_name("type")?;
        if std_arc(walk, base, up) {
            let inner = ty.child_by_field_name("type_arguments")?.named_child(0)?;
            return receiver_type(walk, inner, up).map(|path| format!("{path}|^arc"));
        }
        ty = base;
    }
    if matches!(ty.kind(), "type_identifier" | "identifier") {
        let name = walk.text(ty);
        let mut bounds = Vec::new();
        for (index, scope) in up.iter().copied().enumerate().rev() {
            match scope.kind() {
                "function_item" | "impl_item" | "trait_item" | "struct_item" => {}
                "mod_item" => break,
                _ => continue,
            }
            if let Some(clause) = scope
                .named_children(&mut scope.walk())
                .find(|n| n.kind() == "where_clause")
            {
                for predicate in clause.named_children(&mut clause.walk()) {
                    if predicate
                        .child_by_field_name("left")
                        .is_some_and(|left| walk.text(left) == name)
                    {
                        bounds.push(predicate.child_by_field_name("bounds")?);
                    }
                }
            }
            if let Some(param) = scope
                .child_by_field_name("type_parameters")
                .and_then(|params| {
                    params.named_children(&mut params.walk()).find(|param| {
                        param.kind() == "type_parameter"
                            && param
                                .child_by_field_name("name")
                                .is_some_and(|n| walk.text(n) == name)
                    })
                })
            {
                bounds.extend(param.child_by_field_name("bounds"));
                // A method's where clause may constrain a parameter declared by its impl.
                let [bound] = bounds.as_slice() else {
                    return None;
                };
                let mut cursor = bound.walk();
                let mut traits = bound
                    .named_children(&mut cursor)
                    .filter(|n| n.kind() != "lifetime");
                let trait_node = traits.next()?;
                if traits.next().is_some() {
                    return None;
                }
                return type_path(walk, trait_node, &up[..=index]).map(|path| format!("@{path}"));
            }
        }
    }
    type_path(walk, ty, up)
}

fn value_type(walk: &Walk<'_>, mut value: Node<'_>, up: &[Node<'_>]) -> Option<(String, bool)> {
    while matches!(
        value.kind(),
        "reference_expression" | "parenthesized_expression" | "unsafe_block" | "block"
    ) {
        if value.kind() == "block" && value.named_child_count() != 1 {
            return None;
        }
        value = value
            .child_by_field_name("value")
            .or_else(|| value.named_child(0))?;
    }
    let (path, constructor) = match value.kind() {
        "struct_expression" => (value.child_by_field_name("name")?, false),
        "self" => (value, false),
        "scoped_identifier" => {
            let path = value.child_by_field_name("path")?;
            let constant = walk.text(value.child_by_field_name("name")?);
            let primitive = walk.text(path);
            if !matches!(constant, "MIN" | "MAX") || !integer_primitive(primitive) {
                return None;
            }
            return primitive_path(walk, primitive, up).map(|path| (path, false));
        }
        "call_expression" => {
            let mut function = value.child_by_field_name("function")?;
            if function.kind() == "generic_function" {
                function = function.child_by_field_name("function")?;
            }
            if function.kind() == "scoped_identifier" {
                let name = walk.text(function.child_by_field_name("name")?);
                let path = function.child_by_field_name("path")?;
                if name == "new" {
                    if std_arc(walk, path, up) {
                        let args = value.child_by_field_name("arguments")?;
                        let argument = args.named_child(0)?;
                        if args.named_child_count() != 1 || argument.kind() == "identifier" {
                            return None;
                        }
                        let (owner, constructor) = value_type(walk, argument, up)?;
                        return Some((format!("{owner}|^arc"), constructor));
                    }
                    return receiver_type(walk, path, up).map(|path| (path, true));
                }
                return scoped_owner(walk, path, up)
                    .map(|owner| (format!("{owner}|!{name}"), false));
            }
            if function.kind() == "field_expression" {
                let name = walk.text(function.child_by_field_name("field")?);
                let (owner, constructor) =
                    receiver_value(walk, function.child_by_field_name("value")?, up)?;
                if name == "clone"
                    && owner.ends_with("|^arc")
                    && value.child_by_field_name("arguments")?.named_child_count() == 0
                {
                    return Some((owner, constructor));
                }
                return Some((format!("{owner}|!{name}"), constructor));
            }
            return None;
        }
        _ => return None,
    };
    type_path(walk, path, up).map(|path| (path, constructor))
}

fn std_arc(walk: &Walk<'_>, path: Node<'_>, up: &[Node<'_>]) -> bool {
    if type_path(walk, path, up).as_deref() != Some("self::std::sync::Arc") {
        return false;
    }
    !up.iter().copied().any(|scope| {
        matches!(scope.kind(), "source_file" | "declaration_list" | "block")
            && (scoped_import(walk, scope, "std") != Some(None)
                || scope.named_children(&mut scope.walk()).any(|child| {
                    child
                        .child_by_field_name("name")
                        .is_some_and(|name| walk.text(name) == "std")
                }))
    })
}

fn type_path(walk: &Walk<'_>, mut node: Node<'_>, up: &[Node<'_>]) -> Option<String> {
    while node.kind() == "reference_type" {
        node = node.child_by_field_name("type")?;
    }
    let path = walk.text(node);
    if node.kind() == "primitive_type" && integer_primitive(path) {
        return primitive_path(walk, path, up);
    }
    if matches!(path, "self" | "Self") {
        let index = up.iter().rposition(|scope| scope.kind() == "impl_item")?;
        let ty = up[index].child_by_field_name("type")?;
        return type_path(walk, ty, &up[..index]).or_else(|| {
            up[index]
                .child_by_field_name("trait")
                .is_none()
                .then(|| nominal_impl_owner(walk, ty, &up[..=index]))
                .flatten()
        });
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
            .is_some_and(|params| {
                params.named_children(&mut params.walk()).any(|param| {
                    param
                        .child_by_field_name("name")
                        .is_some_and(|name| walk.text(name) == first)
                })
            })
    }) {
        return None;
    }
    qualify(walk, &parts, up)
}

fn integer_primitive(name: &str) -> bool {
    matches!(
        name,
        "usize"
            | "isize"
            | "u8"
            | "u16"
            | "u32"
            | "u64"
            | "u128"
            | "i8"
            | "i16"
            | "i32"
            | "i64"
            | "i128"
    )
}

fn primitive_path(walk: &Walk<'_>, name: &str, up: &[Node<'_>]) -> Option<String> {
    for scope in up.iter().rev().copied() {
        if scoped_import(walk, scope, name)?.is_some() {
            return None;
        }
        if matches!(scope.kind(), "source_file" | "declaration_list" | "block")
            && scope.named_children(&mut scope.walk()).any(|child| {
                child
                    .child_by_field_name("name")
                    .is_some_and(|node| walk.text(node) == name)
            })
        {
            return None;
        }
        if scope.kind() == "mod_item" {
            break;
        }
    }
    Some(format!("crate::@primitive::{name}"))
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
    matches.sort_unstable_by(|a, b| a.1.cmp(&b.1));
    matches.dedup_by(|a, b| a.1 == b.1);
    match matches.len() {
        0 => Some(None),
        1 => Some(matches.pop().map(|(_, path, _)| path)),
        _ => None,
    }
}

pub(super) fn reexports(walk: &Walk<'_>, node: Node<'_>, up: &[Node<'_>]) -> Vec<StoredReference> {
    let mut exported = Vec::new();
    let Some(argument) = node.child_by_field_name("argument") else {
        return exported;
    };
    let module_scope = match up {
        [.., owner, list] if owner.kind() == "mod_item" && list.kind() == "declaration_list" => {
            true
        }
        [root] if root.kind() == "source_file" => true,
        _ => false,
    };
    if !module_scope
        || node
            .prev_named_sibling()
            .is_some_and(|sibling| sibling.kind() == "attribute_item")
    {
        return exported;
    }
    let mut bindings = Vec::new();
    collect_import(walk, argument, "", None, &mut bindings);
    let private = !node
        .named_children(&mut node.walk())
        .any(|child| child.kind() == "visibility_modifier");
    if !private {
        let mut globs = Vec::new();
        collect_globs(walk, argument, "", &mut globs);
        let point = argument.start_position();
        for (index, path) in globs.into_iter().enumerate() {
            if !matches!(path.split("::").next(), Some("crate" | "self" | "super")) {
                continue;
            }
            exported.push(StoredReference {
                name: "@rust-glob".to_owned(),
                line: point.row as u32 + 1,
                column: (point.column as u32 + 1 + index as u32) | (1 << 31),
                enclosing: None,
                qualifier: Some(local_prefix(walk, up, &path)),
                specifier: Some(local_prefix(walk, up, "self")),
                flags: 0,
            });
        }
    }
    for (name, path, point) in bindings {
        if private && !path.starts_with("self::") {
            continue;
        }
        exported.push(StoredReference {
            name: format!("{}{name}", ref_flags::RUST_REEXPORT_PREFIX),
            line: point.row as u32 + 1,
            // Evidence rows share a position-keyed table with source references.
            column: (point.column as u32 + 1) | (1 << 31),
            enclosing: None,
            qualifier: Some(local_prefix(walk, up, &path)),
            specifier: Some(local_prefix(walk, up, &name)),
            flags: if private {
                ref_flags::RUST_PRIVATE_ALIAS
            } else {
                0
            },
        });
    }
    exported
}

fn collect_import(
    walk: &Walk<'_>,
    node: Node<'_>,
    prefix: &str,
    name: Option<&str>,
    matches: &mut Vec<(String, String, tree_sitter::Point)>,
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
            node.child_by_field_name("name")
                .unwrap_or(node)
                .start_position(),
        ));
    }
}

fn nominal_impl_owner(walk: &Walk<'_>, ty: Node<'_>, up: &[Node<'_>]) -> Option<String> {
    let owner = *up.last()?;
    if ty.kind() != "generic_type" {
        return None;
    }
    let params = owner.child_by_field_name("type_parameters")?;
    let args = ty.child_by_field_name("type_arguments")?;
    let mut args_cursor = args.walk();
    let mut params_cursor = params.walk();
    // Require a direct, in-order mapping so specialized and projected owners stay unresolved.
    let args = args
        .named_children(&mut args_cursor)
        .filter(|n| !n.is_extra());
    let params = params
        .named_children(&mut params_cursor)
        .filter(|n| !n.is_extra());
    let pairs = args.map(|arg| Some((arg.kind(), walk.text(arg))));
    let bindings = params.map(|param| {
        let kind = match param.kind() {
            "type_parameter" => "type_identifier",
            "lifetime_parameter" => "lifetime",
            _ => return None,
        };
        Some((kind, walk.text(param.child_by_field_name("name")?)))
    });
    if !pairs.eq(bindings) {
        return None;
    }
    type_path(walk, ty.child_by_field_name("type")?, up)
}
