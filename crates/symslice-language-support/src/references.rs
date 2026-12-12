//! Reference records: identifier occurrences with their syntactic binding,
//! extracted once per file at index time. Comments, string contents, local
//! bindings and their uses are not recorded; candidate targets are resolved
//! when a reference query runs (see the engine's find_references).
use rustc_hash::{FxHashMap, FxHashSet};
use symslice_core::{StoredReference, StoredSymbol, ref_flags};
use tree_sitter::Node;

use crate::ImportEdge;
use crate::traits::Language;
mod python;
mod rust;

/// Per-file record cap; a generated file beyond it keeps its first records.
const MAX_REFERENCES: usize = 50_000;
const MAX_QUALIFIER: usize = 120;
const SELF_NAMES: &[&str] = &["self", "this", "cls", "Self"];
const SKIPPED: &[&str] = &["self", "this", "cls", "Self", "super", "crate"];
const MEMBER_OPERATORS: &[&str] = &[".", "::", "->", "?."];
/// Parent kinds whose `name` field declares rather than references.
const DECLARATION_SUFFIXES: &[&str] = &[
    "_item",
    "_definition",
    "_declaration",
    "_spec",
    "variant",
    "_signature",
];
/// (parent kind, field) pairs whose identifiers bind a local name; "" means
/// every direct child.
const BINDINGS: &[(&str, &str)] = &[
    ("parameters", ""),
    ("lambda_parameters", ""),
    ("default_parameter", "name"),
    ("typed_parameter", ""),
    ("typed_default_parameter", "name"),
    ("list_splat_pattern", ""),
    ("dictionary_splat_pattern", ""),
    ("assignment", "left"),
    ("augmented_assignment", "left"),
    ("for_statement", "left"),
    ("for_in_clause", "left"),
    ("named_expression", "name"),
    ("as_pattern_target", ""),
    ("keyword_argument", "name"),
    ("global_statement", ""),
    ("nonlocal_statement", ""),
    ("parameter", "pattern"),
    ("let_declaration", "pattern"),
    ("let_condition", "pattern"),
    ("closure_parameters", ""),
    ("for_expression", "pattern"),
    ("match_pattern", ""),
    ("variable_declarator", "name"),
    ("formal_parameters", ""),
    ("required_parameter", "pattern"),
    ("optional_parameter", "pattern"),
    ("arrow_function", "parameter"),
    ("catch_clause", "parameter"),
    ("short_var_declaration", "left"),
    ("parameter_declaration", "name"),
    ("variadic_parameter_declaration", "name"),
    ("var_spec", "name"),
    ("range_clause", "left"),
];
/// Wrappers between a binding site and the identifiers it binds.
const PATTERN_WRAPPERS: &[&str] = &[
    "pattern_list",
    "tuple_pattern",
    "list_pattern",
    "tuple",
    "list",
    "expression_list",
    "parenthesized_expression",
    "mut_pattern",
    "ref_pattern",
    "reference_pattern",
    "or_pattern",
    "slice_pattern",
    "captured_pattern",
    "tuple_struct_pattern",
    "struct_pattern",
    "field_pattern",
    "identifier_pattern",
    "array_pattern",
    "object_pattern",
    "shorthand_property_identifier_pattern",
    "pair_pattern",
    "rest_pattern",
    "assignment_pattern",
];

#[derive(Clone)]
struct Binding {
    specifier: String,
    /// Imported name; empty for a module binding.
    original: String,
}

struct ReceiverType {
    name: String,
    annotation: bool,
    branch: Option<usize>,
}

struct Walk<'a> {
    source: &'a str,
    python: bool,
    rust: bool,
    go: bool,
    symbols: Vec<(usize, usize, &'a StoredSymbol)>,
    /// Sweep state: next symbol to open, and the open (enclosing) ones.
    next_symbol: usize,
    open: Vec<usize>,
    bindings: FxHashMap<String, Binding>,
    locals: FxHashSet<(usize, String)>,
    /// Constructor type of a local (`t = Template(...)`), per scope.
    types: FxHashMap<(usize, String), ReceiverType>,
    rows: Vec<(StoredReference, Option<usize>)>,
    /// Whether the tree has parse errors; most files have none.
    has_errors: bool,
}

/// Extract reference records for one file. Files without a grammar, and
/// subtrees under parse errors, yield lexical records only.
/// `imports` are the file's import edges (`dep_graph::file_imports`).
pub fn extract(
    language: &dyn Language,
    source: &str,
    symbols: &[StoredSymbol],
    imports: &[ImportEdge],
) -> Vec<StoredReference> {
    if language.id().as_str() == "sql" {
        let mut rows = dbt_refs(source);
        rows.extend(records(language, source, symbols, imports));
        return rows;
    }
    records(language, source, symbols, imports)
}

/// dbt models name each other in strings: `{{ ref('model') }}`,
/// `{{ source('schema', 'table') }}`. Name-only, so lexical.
fn dbt_refs(source: &str) -> Vec<StoredReference> {
    let mut rows = Vec::new();
    for (index, line) in source.lines().enumerate() {
        for call in ["ref(", "source("] {
            for (at, _) in line.match_indices(call) {
                let args = &line[at + call.len()..];
                let args = &args[..args.find(')').unwrap_or(args.len())];
                let Some(name) = args.rsplit(',').next() else {
                    continue;
                };
                let name = name.trim().trim_matches(['\'', '"']);
                if name.is_empty() || !name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
                {
                    continue;
                }
                let column = line[at..].find(name).map_or(at, |offset| at + offset);
                rows.push(StoredReference {
                    name: name.to_owned(),
                    line: index as u32 + 1,
                    column: column as u32 + 1,
                    enclosing: None,
                    qualifier: None,
                    specifier: None,
                    flags: ref_flags::LEXICAL,
                });
            }
        }
    }
    rows
}

fn records(
    language: &dyn Language,
    source: &str,
    symbols: &[StoredSymbol],
    imports: &[ImportEdge],
) -> Vec<StoredReference> {
    if !language.is_reference_target() {
        return lexical(source);
    }
    let Some(tree) = language
        .grammar()
        .and_then(|grammar| crate::extract_tree_sitter::parse_tree(grammar, source).ok())
    else {
        return lexical(source);
    };
    let mut ordered: Vec<_> = symbols
        .iter()
        .map(|symbol| (symbol.start_byte, symbol.end_byte, symbol))
        .collect();
    ordered.sort_by_key(|(start, end, _)| (*start, std::cmp::Reverse(*end)));
    let mut walk = Walk {
        source,
        python: language.id() == crate::PYTHON,
        symbols: ordered,
        next_symbol: 0,
        open: Vec::new(),
        bindings: import_bindings(language, imports),
        rust: language.id() == crate::RUST,
        go: language.id() == crate::GO,
        locals: FxHashSet::default(),
        types: FxHashMap::default(),
        has_errors: tree.root_node().has_error(),
        rows: Vec::new(),
    };
    // The walk keeps ancestors and the two previous siblings itself:
    // tree-sitter's `parent()` and `prev_sibling()` search from the root.
    let mut cursor = tree.walk();
    let mut up: Vec<Node<'_>> = Vec::new();
    let mut before: Vec<[Option<Node<'_>>; 2]> = vec![[None, None]];
    'tree: loop {
        let node = cursor.node();
        if walk.rows.len() >= MAX_REFERENCES {
            break;
        }
        walk.alias(node);
        walk.wildcard(node);
        if walk.rust && node.kind() == "use_declaration" {
            for row in rust::reexports(&walk, node, &up) {
                walk.rows.push((row, None));
            }
        }
        if walk.python && node.kind() == "class_definition" {
            walk.python_bases(node);
        }
        if node.kind() == "package_clause"
            && walk.go
            && let Some(package) = node.named_child(0)
            && package.kind() == "package_identifier"
        {
            walk.rows.push((
                StoredReference {
                    name: ref_flags::GO_PACKAGE_RECORD.to_owned(),
                    line: package.start_position().row as u32 + 1,
                    column: package.start_position().column as u32 + 1,
                    enclosing: None,
                    qualifier: Some(walk.text(package).to_owned()),
                    specifier: None,
                    flags: 0,
                },
                None,
            ));
        }
        // Leaves only: `scoped_identifier` (`Candidate::Match`) is a path whose
        // segments are recorded on their own.
        if node.child_count() == 0 && language.is_identifier_node(node.kind()) {
            let siblings = before.last().copied().unwrap_or([None, None]);
            walk.token(node, &up, siblings);
        }
        if cursor.goto_first_child() {
            up.push(node);
            before.push([None, None]);
            continue;
        }
        let mut leaving = node;
        loop {
            if cursor.goto_next_sibling() {
                if let Some(level) = before.last_mut() {
                    *level = [Some(leaving), level[0]];
                }
                break;
            }
            if !cursor.goto_parent() {
                break 'tree;
            }
            before.pop();
            let Some(parent) = up.pop() else {
                break 'tree;
            };
            leaving = parent;
        }
    }
    let Walk { rows, locals, .. } = walk;
    rows.into_iter()
        .filter(|(row, scope)| {
            row.flags & (ref_flags::MEMBER | ref_flags::IMPORT) != 0
                || scope.is_none_or(|scope| !locals.contains(&(scope, row.name.clone())))
        })
        .map(|(row, _)| row)
        .collect()
}

impl<'a> Walk<'a> {
    fn text(&self, node: Node<'_>) -> &'a str {
        self.source.get(node.byte_range()).unwrap_or("")
    }

    /// Innermost enclosing symbol, and the innermost function-like one.
    /// Tokens arrive in source order, so open symbols form a stack.
    fn enclosing(&mut self, byte: usize) -> (Option<&'a StoredSymbol>, Option<usize>) {
        while let Some(&(start, _, _)) = self.symbols.get(self.next_symbol)
            && start <= byte
        {
            self.open.retain(|&index| self.symbols[index].1 > start);
            self.open.push(self.next_symbol);
            self.next_symbol += 1;
        }
        let symbols = &self.symbols;
        self.open.retain(|&index| symbols[index].1 > byte);
        let inner = self.open.last().map(|&index| self.symbols[index].2);
        let scope =
            self.open.iter().rev().copied().find(|&index| {
                matches!(self.symbols[index].2.kind.as_str(), "function" | "method")
            });
        (inner, scope)
    }

    /// Record an alias (`from m import a as b`, `use p::a as b`, `import {a as b}`)
    /// so uses of the alias carry the original name.
    fn alias(&mut self, node: Node<'_>) {
        let (name, alias) = match node.kind() {
            "aliased_import" => (
                node.child_by_field_name("name"),
                node.child_by_field_name("alias"),
            ),
            "use_as_clause" => (
                node.child_by_field_name("path"),
                node.child_by_field_name("alias"),
            ),
            "import_specifier" => (
                node.child_by_field_name("name"),
                node.child_by_field_name("alias"),
            ),
            _ => return,
        };
        let (Some(name), Some(alias)) = (name, alias) else {
            return;
        };
        let path = self.text(name);
        let original = last_segment(path);
        let in_from = node
            .parent()
            .is_some_and(|parent| parent.kind() == "import_from_statement");
        let binding = if node.kind() == "aliased_import" && !in_from {
            Binding {
                specifier: path.to_owned(),
                original: String::new(),
            }
        } else if let Some(binding) = self.bindings.get(original) {
            binding.clone()
        } else {
            return;
        };
        self.bindings.insert(self.text(alias).to_owned(), binding);
    }

    /// `up`: ancestors, innermost last; `siblings`: the previous sibling and
    /// the one before it.
    fn token(&mut self, node: Node<'_>, up: &[Node<'_>], siblings: [Option<Node<'_>>; 2]) {
        let text = self.text(node);
        let parent = up.last().copied();
        if SKIPPED.contains(&text) || is_alias_name(node, parent) {
            return;
        }
        let (enclosing, scope) = self.enclosing(node.start_byte());
        if self.rust
            && let Some(row) = rust::implementation(self, node, up, enclosing)
        {
            self.rows.push((row, None));
            return;
        }
        // Single letters are recorded only when imported, but still carry
        // their constructed type (`t = Template(..)`).
        let short = text.len() < 2 && !self.bindings.contains_key(text);
        let binding = is_binding(node, up);
        if binding {
            // Before the definition check: Go parameters are declarations too.
            let key = (scope.unwrap_or(usize::MAX), text.to_owned());
            match self.assigned_type(node, up) {
                Some(name) => self.types.insert(
                    key,
                    ReceiverType {
                        name,
                        annotation: parent.is_some_and(|parent| {
                            matches!(parent.kind(), "typed_parameter" | "typed_default_parameter")
                        }),
                        branch: if self.python {
                            python::assignment_branch(up)
                        } else {
                            None
                        },
                    },
                ),
                None => self.types.remove(&key),
            };
            if (self.go || short || !self.is_definition(node, parent, text))
                && let Some(scope) = scope
            {
                self.locals.insert((scope, text.to_owned()));
            }
            return;
        }
        if short || self.is_definition(node, parent, text) {
            return;
        }
        let mut flags = 0;
        let mut qualifier = None;
        let mut specifier = None;
        let mut name = text.to_owned();
        let [previous, before_previous] = siblings;
        let imported = self.bindings.get(text).filter(|b| !b.original.is_empty());
        if in_import(up) {
            // Module paths inside imports are not symbol references.
            let binding = imported.cloned();
            let Some(binding) = binding else {
                return;
            };
            flags |= ref_flags::IMPORT;
            specifier = Some(binding.specifier);
            name = binding.original;
        } else if previous.is_some_and(|p| {
            MEMBER_OPERATORS.contains(&p.kind())
                // `->` is C's pointer member only inside a field expression,
                // not a return type (`fn f() -> Candidate`).
                && (p.kind() != "->" || parent.is_some_and(|n| n.kind().contains("field")))
        }) && let Some(receiver) = before_previous
        {
            flags |= ref_flags::MEMBER;
            let receiver_node = receiver;
            let receiver = self.text(receiver_node);
            if SELF_NAMES.contains(&receiver) {
                flags |= ref_flags::SELF_RECEIVER;
            }
            let local_type = self
                .types
                .get(&(scope.unwrap_or(usize::MAX), receiver.to_owned()))
                .filter(|ty| {
                    ty.branch
                        .is_none_or(|branch| up.iter().any(|node| node.id() == branch))
                });
            let inferred = local_type
                .map(|ty| ty.name.as_str())
                .or_else(|| constructor_type(receiver));
            if self.python
                && let Some((class, module, is_super)) = self.python_receiver(
                    receiver_node,
                    enclosing,
                    local_type.map(|ty| ty.name.as_str()),
                )
            {
                flags |= ref_flags::PYTHON_RECEIVER;
                if is_super {
                    flags |= ref_flags::PYTHON_SUPER;
                }
                qualifier = Some(class);
                specifier = module;
            } else if let Some(ty) = local_type.filter(|ty| ty.annotation) {
                if let Some(binding) = self
                    .bindings
                    .get(&ty.name)
                    .filter(|binding| !binding.original.is_empty())
                {
                    flags |= ref_flags::IMPORTED_TYPE;
                    specifier = Some(binding.specifier.clone());
                    qualifier = Some(binding.original.clone());
                }
            } else if let Some(binding) = self.receiver_binding(receiver).or_else(|| {
                inferred
                    .and_then(|ty| self.bindings.get(ty))
                    .filter(|binding| !binding.original.is_empty())
            }) {
                specifier = Some(binding.specifier.clone());
                qualifier = Some(if binding.original.is_empty() {
                    receiver.to_owned()
                } else {
                    binding.original.clone()
                });
            } else if let Some(ty) = inferred {
                qualifier = Some(ty.to_owned());
            } else if receiver.len() <= MAX_QUALIFIER {
                qualifier = Some(receiver.to_owned());
            }
        } else if let Some(binding) = self.bindings.get(text)
            && !binding.original.is_empty()
        {
            specifier = Some(binding.specifier.clone());
            name = binding.original.clone();
        }
        if self.has_errors && up.iter().any(|ancestor| ancestor.kind() == "ERROR") {
            flags |= ref_flags::LEXICAL;
        }
        if is_callee(node, up) {
            flags |= ref_flags::CALL;
            if self.go
                && flags & (ref_flags::MEMBER | ref_flags::IMPORT) == 0
                && specifier.is_none()
            {
                flags |= ref_flags::PACKAGE_CALL;
            }
        } else if self.rust && node.kind() == "field_identifier" {
            // Rust cannot name a method through `.` without calling it.
            flags |= ref_flags::FIELD;
        }
        let point = node.start_position();
        let mut row = StoredReference {
            name,
            line: point.row as u32 + 1,
            column: point.column as u32 + 1,
            enclosing: enclosing.map(|symbol| symbol.id.clone()),
            qualifier,
            specifier,
            flags,
        };
        if self.rust {
            rust::call(self, node, up, &mut row);
        }
        self.rows.push((row, scope));
    }

    /// The type a binding gets: `t = Template(...)`, `let t = Template::new(..)`,
    /// `const t = new Template()`; Go `func (f *FlagSet)`, `g(f *FlagSet)`,
    /// `var x T`, `x := &T{}`, `x := NewT(..)`.
    fn assigned_type(&self, node: Node<'_>, up: &[Node<'_>]) -> Option<String> {
        let parent = *up.last()?;
        let (target, value) = match parent.kind() {
            "assignment" => ("left", "right"),
            "let_declaration" => ("pattern", "value"),
            "variable_declarator" => ("name", "value"),
            "typed_parameter" | "typed_default_parameter" => {
                let ty = self.text(parent.child_by_field_name("type")?);
                return python::plain_path(ty).then(|| ty.to_owned());
            }
            "parameter_declaration" | "var_spec" => {
                if let Some(ty) = parent.child_by_field_name("type") {
                    return type_name(self.text(ty)).map(str::to_owned);
                }
                return self.listed_type(node, parent, parent, "value");
            }
            "expression_list" => {
                let declaration = *up.get(up.len().checked_sub(2)?)?;
                if declaration.kind() != "short_var_declaration" {
                    return None;
                }
                return self.listed_type(node, parent, declaration, "right");
            }
            _ => return None,
        };
        if parent.child_by_field_name(target)?.id() != node.id() {
            return None;
        }
        let value = parent.child_by_field_name(value)?;
        if self.python {
            return self.python_constructor(value).map(str::to_owned);
        }
        constructor_type(self.text(value)).map(str::to_owned)
    }

    /// Go `x, y := a, b` and `var x, y = a, b`: the type of the value at the
    /// name's position.
    fn listed_type(
        &self,
        node: Node<'_>,
        names: Node<'_>,
        declaration: Node<'_>,
        field: &str,
    ) -> Option<String> {
        let position = names
            .named_children(&mut names.walk())
            .filter(|name| name.kind() == node.kind())
            .position(|name| name.id() == node.id())?;
        let mut value = declaration
            .child_by_field_name(field)?
            .named_child(u32::try_from(position).ok()?)?;
        if value.kind() == "unary_expression" {
            value = value.child_by_field_name("operand")?;
        }
        match value.kind() {
            "composite_literal" => {
                type_name(self.text(value.child_by_field_name("type")?)).map(str::to_owned)
            }
            "call_expression" => {
                let callee = last_segment(self.text(value.child_by_field_name("function")?));
                // A callee in this file gives its result type now; one elsewhere
                // is looked up at query time (`NewT()`).
                match self.symbols.iter().find(|(_, _, s)| s.name == callee) {
                    Some((_, _, symbol)) => result_type(&symbol.signature).map(str::to_owned),
                    None => Some(format!("{callee}()")),
                }
            }
            _ => None,
        }
    }

    /// `from m import *` (Python) and `export * from "m"` (JS/TS) re-export
    /// every name of `m`: recorded as an import of `*`.
    fn wildcard(&mut self, node: Node<'_>) {
        let module = match node.kind() {
            "wildcard_import" => node
                .parent()
                .and_then(|parent| parent.child_by_field_name("module_name")),
            "export_statement" if node.child(1).is_some_and(|star| star.kind() == "*") => {
                node.child_by_field_name("source")
            }
            _ => return,
        };
        let Some(module) = module else {
            return;
        };
        let point = node.start_position();
        self.rows.push((
            StoredReference {
                name: "*".to_owned(),
                line: point.row as u32 + 1,
                column: point.column as u32 + 1,
                enclosing: None,
                qualifier: None,
                specifier: Some(self.text(module).to_owned()),
                flags: ref_flags::IMPORT,
            },
            None,
        ));
    }

    /// The name token of a declaration, indexed or not (trait signatures,
    /// fields and variants declare names too).
    fn is_definition(&self, node: Node<'_>, parent: Option<Node<'_>>, text: &str) -> bool {
        let Some(parent) = parent else {
            return false;
        };
        let is_field = |field: &str| {
            parent
                .child_by_field_name(field)
                .is_some_and(|child| child.id() == node.id())
        };
        let kind = parent.kind();
        // OCaml `let f x = ...` names its symbol through the `pattern` field.
        let named = is_field("name")
            && DECLARATION_SUFFIXES
                .iter()
                .any(|suffix| kind.ends_with(suffix));
        named
            || kind == "function_declarator" && is_field("declarator")
            || (is_field("name") || is_field("pattern"))
                && self.open.iter().any(|&index| {
                    let (start, end, symbol) = self.symbols[index];
                    symbol.name == text && start <= node.start_byte() && node.end_byte() <= end
                })
    }

    /// A receiver bound by an import: the whole receiver (`import a.b` then `a.b.x`)
    /// or its first segment (`import a` / `from p import m` then `m.x`).
    fn receiver_binding(&self, receiver: &str) -> Option<&Binding> {
        if let Some(binding) = self
            .bindings
            .values()
            .find(|binding| binding.original.is_empty() && binding.specifier == receiver)
        {
            return Some(binding);
        }
        let first = receiver
            .split(['.', ':'])
            .next()
            .filter(|first| first.len() == receiver.len())?;
        self.bindings.get(first)
    }
}

/// Names bound by import statements, before aliases are applied.
fn import_bindings(language: &dyn Language, imports: &[ImportEdge]) -> FxHashMap<String, Binding> {
    let python = language.id() == crate::PYTHON;
    let mut bindings = FxHashMap::default();
    for edge in imports {
        if edge.names.is_empty() {
            let trimmed = edge.specifier.trim_start_matches('.');
            let local = if python {
                trimmed.split('.').next().unwrap_or("")
            } else {
                last_segment(trimmed.trim_matches('"'))
            };
            if !local.is_empty() {
                let specifier = if python && local.len() != trimmed.len() {
                    local.to_owned()
                } else {
                    edge.specifier.clone()
                };
                bindings.entry(local.to_owned()).or_insert(Binding {
                    specifier,
                    original: String::new(),
                });
            }
            continue;
        }
        for name in &edge.names {
            let original = last_segment(name);
            bindings.insert(
                original.to_owned(),
                Binding {
                    specifier: edge.specifier.clone(),
                    original: original.to_owned(),
                },
            );
        }
    }
    bindings
}

/// The class a constructor call builds: `Template(..)`, `a.Template(..)`,
/// `new Template(..)`, `Template::new(..)`. Capitalised names only.
fn constructor_type(expression: &str) -> Option<&str> {
    let expression = expression.trim();
    let expression = expression.strip_prefix("new ").unwrap_or(expression);
    let callee = expression[..expression.find('(')?].trim();
    let mut segments = callee.rsplit(['.', ':']).filter(|s| !s.is_empty());
    let last = segments.next()?;
    let ty = if last.starts_with(char::is_lowercase) && callee.contains("::") {
        segments.next()?
    } else {
        last
    };
    (ty.starts_with(char::is_uppercase)
        && ty.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_'))
    .then_some(ty)
}

/// The named type a type expression denotes: `*FlagSet`, `pkg.T` -> `T`.
/// Slices, maps, generics and function types have none.
fn type_name(text: &str) -> Option<&str> {
    let name = last_segment(text.trim().trim_start_matches(['*', '&']));
    (!name.is_empty() && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_'))
        .then_some(name)
}

/// The single named type a function signature declares as its result:
/// `func NewFlagSet(..) *FlagSet {` -> `FlagSet`, `def f() -> T:` -> `T`.
#[must_use]
pub fn result_type(signature: &str) -> Option<&str> {
    // One-line functions carry their body: `func f() *T { return nil }`.
    let head = signature.split('{').next().unwrap_or(signature);
    let tail = head[head.rfind(')')? + 1..]
        .trim()
        .trim_end_matches(':')
        .trim();
    let tail = tail
        .strip_prefix("->")
        .or_else(|| tail.strip_prefix(':'))
        .unwrap_or(tail);
    type_name(tail)
}

fn last_segment(path: &str) -> &str {
    path.rsplit(['.', ':', '/']).next().unwrap_or(path)
}

/// Inside an import or `use` declaration. Import paths are shallow, so the
/// walk stops after a few levels or at a block.
fn in_import(up: &[Node<'_>]) -> bool {
    for ancestor in up.iter().rev().take(12) {
        let kind = ancestor.kind();
        if kind.contains("import") || kind == "use_declaration" {
            return true;
        }
        if kind.ends_with("block") || kind.ends_with("body") || kind.ends_with("_definition") {
            return false;
        }
    }
    false
}

fn is_alias_name(node: Node<'_>, parent: Option<Node<'_>>) -> bool {
    parent.is_some_and(|parent| {
        matches!(
            parent.kind(),
            "aliased_import" | "use_as_clause" | "import_specifier"
        ) && parent
            .child_by_field_name("alias")
            .is_some_and(|alias| alias.id() == node.id())
    })
}

/// Whether the identifier is bound here as a parameter, assignment target,
/// pattern or loop variable rather than referenced.
fn is_binding(node: Node<'_>, up: &[Node<'_>]) -> bool {
    let mut child = node;
    for &parent in up.iter().rev() {
        let kind = parent.kind();
        if kind == "tuple_struct_pattern" || kind == "struct_pattern" {
            let is_type = parent
                .child_by_field_name("type")
                .is_some_and(|ty| ty.id() == child.id());
            if is_type {
                return false;
            }
        }
        if let Some((_, field)) = BINDINGS.iter().find(|(binding, _)| *binding == kind) {
            return field.is_empty()
                || parent
                    .child_by_field_name(field)
                    .is_some_and(|bound| bound.id() == child.id())
                || matches!(kind, "parameter_declaration" | "var_spec")
                    && parent
                        .children_by_field_name(field, &mut parent.walk())
                        .any(|bound| bound.id() == child.id());
        }
        if !PATTERN_WRAPPERS.contains(&kind) {
            return false;
        }
        child = parent;
    }
    false
}

/// Whether the identifier (or the member expression it ends) is the callee.
fn is_callee(node: Node<'_>, up: &[Node<'_>]) -> bool {
    let mut callee = node;
    let mut outer = up.iter().rev().copied();
    let parent = outer.next();
    let mut call = parent;
    if let Some(parent) = parent
        && parent
            .child(parent.child_count().saturating_sub(1) as u32)
            .map(|c| c.id())
            == Some(node.id())
        && parent.kind() != "call"
        && !parent.kind().contains("call")
        && !parent.kind().contains("invocation")
    {
        callee = parent;
        call = outer.next();
    }
    call.is_some_and(|call| {
        let kind = call.kind();
        (kind.contains("call") || kind.contains("invocation"))
            && ["function", "macro", "method", "name"].iter().any(|field| {
                call.child_by_field_name(field)
                    .is_some_and(|f| f.id() == callee.id())
            })
    })
}

/// Word tokens of a file without a usable grammar, one per line and word.
fn lexical(source: &str) -> Vec<StoredReference> {
    let mut rows = Vec::new();
    for (index, line) in source.lines().enumerate() {
        let mut seen = FxHashSet::default();
        let mut offset = 0;
        for word in line.split(|c: char| !(c.is_ascii_alphanumeric() || c == '_')) {
            let column = offset;
            offset += word.len() + 1;
            let starts_alpha = word
                .bytes()
                .next()
                .is_some_and(|b| b.is_ascii_alphabetic() || b == b'_');
            if word.len() < 3 || !starts_alpha || !seen.insert(word) {
                continue;
            }
            rows.push(StoredReference {
                name: word.to_owned(),
                line: index as u32 + 1,
                column: column as u32 + 1,
                enclosing: None,
                qualifier: None,
                specifier: None,
                flags: ref_flags::LEXICAL,
            });
            if rows.len() >= MAX_REFERENCES {
                return rows;
            }
        }
    }
    rows
}

#[cfg(test)]
#[path = "references_tests.rs"]
mod tests;
