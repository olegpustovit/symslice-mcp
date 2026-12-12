use super::{Binding, MAX_QUALIFIER, ReceiverType, Walk};
use symslice_core::{StoredReference, ref_flags};
use tree_sitter::Node;

// A nominal type (optionally with its import path), followed by field, call,
// or element operations separated by semicolons. Package paths cannot contain
// the delimiters used here.
impl Walk<'_> {
    fn go_type(&self, node: Node<'_>, up: &[Node<'_>]) -> Option<String> {
        match node.kind() {
            "type_identifier" if self.go_local(node, up).is_none() => {
                Some(self.text(node).to_owned())
            }
            "pointer_type" => self.go_type(node.named_child(0)?, up),
            "slice_type" | "array_type" => Some(format!(
                "[]{}",
                self.go_type(node.child_by_field_name("element")?, up)?
            )),
            "qualified_type" => {
                let binding = self.go_import(node.child_by_field_name("package")?, up)?;
                Some(format!(
                    "{}|{}",
                    binding,
                    self.text(node.child_by_field_name("name")?)
                ))
            }
            _ => None,
        }
    }

    fn go_local(&self, node: Node<'_>, up: &[Node<'_>]) -> Option<&str> {
        self.go_local_binding(node, up).map(|ty| ty.name.as_str())
    }

    fn go_local_binding(&self, node: Node<'_>, up: &[Node<'_>]) -> Option<&ReceiverType> {
        let name = self.text(node).to_owned();
        up.iter().rev().find_map(|ancestor| {
            self.types
                .get(&(ancestor.id(), name.clone()))
                .filter(|ty| ty.branch.is_none_or(|start| start <= node.start_byte()))
        })
    }

    fn go_import(&self, node: Node<'_>, up: &[Node<'_>]) -> Option<&str> {
        if self.go_local(node, up).is_some() {
            return None;
        }
        let path = &self.bindings.get(self.text(node))?.specifier;
        (!path.contains(['|', ';'])).then_some(path.as_str())
    }

    fn go_expression(&self, node: Node<'_>, up: &[Node<'_>], depth: u8) -> Option<String> {
        let next = depth.checked_sub(1)?;
        match node.kind() {
            "identifier" => self
                .go_local(node, up)
                .filter(|ty| !ty.is_empty())
                .map(str::to_owned),
            "parenthesized_expression" => self.go_expression(node.named_child(0)?, up, next),
            "unary_expression"
                if node
                    .child(0)
                    .is_some_and(|op| matches!(op.kind(), "&" | "*")) =>
            {
                self.go_expression(node.child_by_field_name("operand")?, up, next)
            }
            "composite_literal" => self.go_type(node.child_by_field_name("type")?, up),
            "type_assertion_expression" => self.go_type(node.child_by_field_name("type")?, up),
            "index_expression" => {
                let base = self.go_expression(node.child_by_field_name("operand")?, up, next)?;
                Some(format!("{base};[]"))
            }
            "selector_expression" => self.go_selector(node, up, next, ""),
            "call_expression" => {
                let function = node.child_by_field_name("function")?;
                match function.kind() {
                    "selector_expression" => self.go_selector(function, up, next, "()"),
                    "identifier" if self.go_local(function, up).is_none() => {
                        Some(format!("{}()", self.text(function)))
                    }
                    _ => None,
                }
            }
            _ => None,
        }
    }

    fn go_selector(
        &self,
        node: Node<'_>,
        up: &[Node<'_>],
        depth: u8,
        suffix: &str,
    ) -> Option<String> {
        let operand = node.child_by_field_name("operand")?;
        let field = self.text(node.child_by_field_name("field")?);
        if operand.kind() == "identifier"
            && let Some(path) = self.go_import(operand, up)
        {
            return (suffix == "()").then(|| format!("{path}|{field}{suffix}"));
        }
        let base = self.go_expression(operand, up, depth)?;
        Some(format!("{base};{field}{suffix}"))
    }

    pub(super) fn go_binding(&mut self, node: Node<'_>, up: &[Node<'_>]) {
        let Some(&parent) = up.last() else { return };
        let parameter = matches!(
            parent.kind(),
            "parameter_declaration" | "variadic_parameter_declaration"
        );
        let scope = if parameter {
            up.iter().rev().nth(2).filter(|ancestor| {
                matches!(
                    ancestor.kind(),
                    "func_literal" | "method_declaration" | "function_declaration"
                )
            })
        } else {
            up.iter().rev().find(|ancestor| {
                matches!(
                    ancestor.kind(),
                    "block"
                        | "if_statement"
                        | "for_statement"
                        | "expression_switch_statement"
                        | "type_switch_statement"
                        | "expression_case"
                        | "type_case"
                        | "communication_case"
                        | "default_case"
                )
            })
        };
        let Some(scope) = scope else { return };
        let declaration = if parent.kind() == "expression_list" {
            let Some(declaration) = up.get(up.len().saturating_sub(2)) else {
                return;
            };
            *declaration
        } else {
            parent
        };
        if declaration.kind() == "range_clause"
            && !declaration
                .children(&mut declaration.walk())
                .any(|child| child.kind() == ":=")
        {
            return;
        }
        let key = (scope.id(), self.text(node).to_owned());
        if declaration.kind() == "short_var_declaration" && self.types.contains_key(&key) {
            return;
        }
        let name = self.go_binding_type(node, parent, up).unwrap_or_default();
        self.types.insert(
            key,
            ReceiverType {
                name,
                annotation: parameter,
                branch: Some(declaration.end_byte()),
            },
        );
    }

    fn go_binding_type(&self, node: Node<'_>, parent: Node<'_>, up: &[Node<'_>]) -> Option<String> {
        if let Some(ty) = parent.child_by_field_name("type") {
            let ty = self.go_type(ty, up)?;
            return Some(if parent.kind() == "variadic_parameter_declaration" {
                format!("[]{ty}")
            } else {
                ty
            });
        }
        let (declaration, field) = match parent.kind() {
            "var_spec" => (parent, "value"),
            "expression_list" => (*up.get(up.len().checked_sub(2)?)?, "right"),
            _ => return None,
        };
        let position = parent
            .named_children(&mut parent.walk())
            .filter(|child| child.kind() == "identifier")
            .position(|child| child.id() == node.id())?;
        let right = declaration.child_by_field_name(field)?;
        match declaration.kind() {
            "range_clause" if position == 1 => {
                Some(format!("{};[]", self.go_expression(right, up, 8)?))
            }
            "short_var_declaration" | "var_spec" => {
                self.go_expression(right.named_child(u32::try_from(position).ok()?)?, up, 8)
            }
            _ => None,
        }
    }

    pub(super) fn go_member(&self, node: Node<'_>, up: &[Node<'_>], row: &mut StoredReference) {
        let Some(selector) = up.last().filter(|parent| {
            parent.kind() == "selector_expression"
                && parent.child_by_field_name("field") == Some(node)
        }) else {
            return;
        };
        let Some(operand) = selector.child_by_field_name("operand") else {
            return;
        };
        if operand.kind() == "identifier"
            && let Some(path) = self.go_import(operand, up)
        {
            row.flags |= ref_flags::GO_PACKAGE_MEMBER;
            row.specifier = Some(path.to_owned());
            row.qualifier = Some(self.text(operand).to_owned());
            return;
        }
        row.flags |= ref_flags::GO_RECEIVER;
        if operand.kind() == "identifier"
            && let Some(binding) = self.go_local_binding(operand, up)
        {
            row.flags |= if binding.annotation {
                ref_flags::GO_PARAM
            } else {
                ref_flags::GO_LOCAL
            };
        }
        row.specifier = None;
        row.qualifier = self
            .go_expression(operand, up, 8)
            .filter(|ty| ty.len() <= MAX_QUALIFIER);
    }

    pub(super) fn go_facts(&mut self, node: Node<'_>, up: &[Node<'_>]) {
        match node.kind() {
            "import_spec" => self.go_import_fact(node),
            "type_spec" | "type_alias"
                if node
                    .parent()
                    .and_then(|decl| decl.parent())
                    .is_some_and(|parent| parent.kind() == "source_file") =>
            {
                self.go_type_facts(node)
            }
            "type_spec" | "type_alias" => {
                if let Some(name) = node.child_by_field_name("name")
                    && let Some(scope) = up.iter().rev().find(|ancestor| ancestor.kind() == "block")
                {
                    self.types.insert(
                        (scope.id(), self.text(name).to_owned()),
                        ReceiverType {
                            name: String::new(),
                            annotation: false,
                            branch: Some(name.end_byte()),
                        },
                    );
                }
            }
            "function_declaration" | "method_declaration" => self.go_result_fact(node),
            _ => {}
        }
    }

    fn go_import_fact(&mut self, node: Node<'_>) {
        let Some(path) = node.child_by_field_name("path") else {
            return;
        };
        let path = self.text(path).trim_matches(['"', '`']);
        let name = match node.child_by_field_name("name") {
            Some(name) if name.kind() == "package_identifier" => self.text(name),
            Some(_) => return,
            None => path.rsplit('/').next().unwrap_or(""),
        };
        self.bindings.insert(
            name.to_owned(),
            Binding {
                specifier: path.to_owned(),
                original: String::new(),
            },
        );
    }

    fn go_type_facts(&mut self, node: Node<'_>) {
        let (Some(name), Some(ty)) = (
            node.child_by_field_name("name"),
            node.child_by_field_name("type"),
        ) else {
            return;
        };
        let key = format!("@go-type:{}", self.text(name));
        if ty.kind() != "struct_type" {
            let underlying = matches!(ty.kind(), "slice_type" | "array_type")
                .then(|| self.go_type(ty, &[]))
                .flatten();
            self.go_fact(key, name, underlying.unwrap_or_else(|| "?".to_owned()));
            return;
        }
        self.go_fact(key.clone(), name, String::new());
        let Some(fields) = ty.named_child(0) else {
            return;
        };
        for field in fields
            .named_children(&mut fields.walk())
            .filter(|field| field.kind() == "field_declaration")
        {
            let Some(ty) = field.child_by_field_name("type") else {
                continue;
            };
            let value = self.go_type(ty, &[]).unwrap_or_else(|| "?".to_owned());
            if field.child_by_field_name("name").is_none() {
                self.go_fact(key.clone(), ty, format!(":{value}"));
            }
            for name in field.children_by_field_name("name", &mut field.walk()) {
                self.go_fact(key.clone(), name, format!("{}:{value}", self.text(name)));
            }
        }
    }

    fn go_result_fact(&mut self, node: Node<'_>) {
        let (Some(name), Some(result)) = (
            node.child_by_field_name("name"),
            node.child_by_field_name("result"),
        ) else {
            return;
        };
        let result = if result.kind() == "parameter_list" {
            let Some(declaration) = result.named_child(0) else {
                return;
            };
            let Some(ty) = declaration.child_by_field_name("type") else {
                return;
            };
            ty
        } else {
            result
        };
        let Some(ty) = self.go_type(result, &[]) else {
            return;
        };
        let key = if node.kind() == "method_declaration" {
            let Some(owner) = node
                .child_by_field_name("receiver")
                .and_then(|receiver| receiver.named_child(0))
                .and_then(|receiver| receiver.child_by_field_name("type"))
                .and_then(|receiver| self.go_type(receiver, &[]))
            else {
                return;
            };
            format!("@go-result:{owner}.{}", self.text(name))
        } else {
            format!("@go-result:{}", self.text(name))
        };
        self.go_fact(key, node, ty);
    }

    fn go_fact(&mut self, name: String, node: Node<'_>, value: String) {
        let point = node.start_position();
        self.rows.push((
            StoredReference {
                name,
                line: point.row as u32 + 1,
                column: point.column as u32 + 1,
                enclosing: None,
                qualifier: Some(value),
                specifier: None,
                flags: 0,
            },
            None,
        ));
    }
}
