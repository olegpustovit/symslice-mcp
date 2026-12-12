use super::{Node, StoredReference, StoredSymbol, Walk, ref_flags};

pub(super) fn plain_path(path: &str) -> bool {
    path.split('.').all(|segment| {
        let mut chars = segment.chars();
        chars.next().is_some_and(|c| c == '_' || c.is_alphabetic())
            && chars.all(|c| c == '_' || c.is_alphanumeric())
    })
}

/// A conditional write only proves the type inside its own suite.
pub(super) fn assignment_branch(up: &[Node<'_>]) -> Option<usize> {
    for pair in up.windows(2).rev() {
        let [parent, node] = pair else { continue };
        if matches!(
            parent.kind(),
            "function_definition" | "class_definition" | "module"
        ) {
            break;
        }
        if node.kind() == "block" {
            return Some(node.id());
        }
    }
    None
}

impl<'a> Walk<'a> {
    pub(super) fn python_constructor(&self, node: Node<'_>) -> Option<&'a str> {
        let path = self.python_call_path(node)?;
        let name = path.rsplit('.').next()?;
        (name.trim_start_matches('_').starts_with(char::is_uppercase)
            || self.bindings.get(path).is_some_and(|binding| {
                binding
                    .original
                    .trim_start_matches('_')
                    .starts_with(char::is_uppercase)
            })
            || self.symbols.iter().any(|(_, _, symbol)| {
                symbol.kind.as_str() == "class" && symbol.qualified_name == path
            }))
        .then_some(path)
    }

    fn python_call_path(&self, node: Node<'_>) -> Option<&'a str> {
        let function = (node.kind() == "call").then(|| node.child_by_field_name("function"))??;
        let path = self.text(function);
        plain_path(path).then_some(path)
    }

    fn python_class_path(&self, path: &str) -> (String, Option<String>) {
        let (first, rest) = path
            .split_once('.')
            .map_or((path, None), |(head, tail)| (head, Some(tail)));
        let Some(binding) = self.bindings.get(first) else {
            return (path.to_owned(), None);
        };
        let qualifier = match (binding.original.as_str(), rest) {
            ("", Some(rest)) => rest.to_owned(),
            (name, Some(rest)) => format!("{name}::{rest}"),
            ("", None) => path.to_owned(),
            (name, None) => name.to_owned(),
        };
        (qualifier, Some(binding.specifier.clone()))
    }

    pub(super) fn python_receiver(
        &self,
        receiver: Node<'_>,
        enclosing: Option<&StoredSymbol>,
        local_type: Option<&str>,
    ) -> Option<(String, Option<String>, bool)> {
        let text = self.text(receiver);
        let is_super = self.python_call_path(receiver) == Some("super")
            && receiver
                .child_by_field_name("arguments")
                .is_some_and(|args| args.named_child_count() == 0)
            && !self.bindings.contains_key("super");
        if is_super || matches!(text, "self" | "cls") {
            let method = enclosing.filter(|symbol| symbol.kind.as_str() == "method")?;
            return Some((
                method.qualified_name.rsplit_once('.')?.0.to_owned(),
                None,
                is_super,
            ));
        }
        let ty = local_type.or_else(|| self.python_constructor(receiver))?;
        let (name, module) = self.python_class_path(ty);
        Some((name, module, false))
    }

    pub(super) fn python_loop_classes(
        &self,
        receiver: Node<'_>,
        up: &[Node<'_>],
    ) -> Option<String> {
        if receiver.kind() != "identifier" {
            return None;
        }
        let name = self.text(receiver);
        for &node in up.iter().rev() {
            if matches!(
                node.kind(),
                "function_definition" | "class_definition" | "lambda"
            ) {
                return None;
            }
            if node.kind() != "for_statement" {
                continue;
            }
            let pattern = node.child_by_field_name("left")?;
            let index = pattern
                .named_children(&mut pattern.walk())
                .position(|part| part.kind() == "identifier" && self.text(part) == name)?;
            let body = node.child_by_field_name("body")?;
            if !body.byte_range().contains(&receiver.start_byte()) {
                return None;
            }
            let mut pending = vec![body];
            while let Some(part) = pending.pop() {
                if matches!(
                    part.kind(),
                    "for_statement"
                        | "named_expression"
                        | "as_pattern"
                        | "import_statement"
                        | "import_from_statement"
                        | "delete_statement"
                        | "function_definition"
                        | "class_definition"
                ) {
                    return None;
                }
                if matches!(part.kind(), "assignment" | "augmented_assignment")
                    && part.child_by_field_name("left").is_some_and(|left| {
                        self.text(left)
                            .split(|c: char| !c.is_alphanumeric() && c != '_')
                            .any(|part| part == name)
                    })
                {
                    return None;
                }
                pending.extend(part.named_children(&mut part.walk()));
            }
            let values = node.child_by_field_name("right")?;
            if !matches!(values.kind(), "tuple" | "list") {
                return None;
            }
            let mut classes = Vec::new();
            for value in values.named_children(&mut values.walk()) {
                if !matches!(value.kind(), "tuple" | "list") {
                    return None;
                }
                let constructor =
                    self.python_constructor(value.named_child(u32::try_from(index).ok()?)?)?;
                let (class, module) = self.python_class_path(constructor);
                let entry = format!("{class}|{}", module.as_deref().unwrap_or(""));
                if !classes.contains(&entry) {
                    classes.push(entry);
                }
            }
            let encoded = classes.join(";");
            return (classes.len() > 1 && encoded.len() <= 4 * super::MAX_QUALIFIER)
                .then_some(encoded);
        }
        None
    }

    pub(super) fn python_bases(&mut self, node: Node<'_>) {
        let Some(name) = node.child_by_field_name("name") else {
            return;
        };
        let Some(class) = self
            .enclosing(name.start_byte())
            .0
            .filter(|s| s.kind.as_str() == "class")
        else {
            return;
        };
        let mut bases = Vec::new();
        if let Some(args) = node.child_by_field_name("superclasses") {
            for base in args.named_children(&mut args.walk()) {
                if matches!(base.kind(), "keyword_argument" | "comment") {
                    continue;
                }
                let path = self.text(base);
                if path == "object" && !self.bindings.contains_key(path) {
                    continue;
                }
                let (class, specifier) = if plain_path(path) {
                    self.python_class_path(path)
                } else {
                    (String::from("?"), None)
                };
                bases.push((base, Some(class), specifier));
            }
        }
        if bases.is_empty() {
            bases.push((name, None, None));
        }
        for (base, qualifier, specifier) in bases {
            let position = base.start_position();
            self.rows.push((
                StoredReference {
                    name: format!("{}{}", ref_flags::PYTHON_BASES, class.name),
                    line: position.row as u32 + 1,
                    column: position.column as u32 + 1,
                    enclosing: Some(class.id.clone()),
                    qualifier,
                    specifier,
                    flags: 0,
                },
                None,
            ));
        }
    }
}
