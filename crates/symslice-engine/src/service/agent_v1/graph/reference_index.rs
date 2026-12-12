//! Query-time resolution of stored reference records to candidate targets.
//! Each hit is resolved (bound to a target through a same-file definition,
//! an import chain, a module or class qualifier, or a self receiver),
//! ambiguous (a name match no binding confirms or rules out), or lexical
//! (text or error-recovery evidence). Records bound elsewhere are dropped.
use rustc_hash::{FxHashMap, FxHashSet};
use symslice_core::{StoredReference, ref_flags};
use symslice_storage::storage::{IndexStore, NamedSymbol};
mod go;
mod outgoing;
mod python;
mod rust;
pub(crate) use outgoing::callees;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Quality {
    Resolved,
    Ambiguous,
    Lexical,
}

impl Quality {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Resolved => "resolved",
            Self::Ambiguous => "ambiguous",
            Self::Lexical => "lexical",
        }
    }
}

pub(crate) struct Hit {
    pub file: String,
    pub row: StoredReference,
    pub quality: Quality,
    /// Index into [`Resolution::definitions`] for resolved hits.
    pub target: Option<usize>,
}

impl Hit {
    pub(crate) fn evidence(&self, resolution: &Resolution) -> String {
        let Some(target) = self.target.map(|index| &resolution.definitions[index]) else {
            return "name only".into();
        };
        let flags = self.row.flags;
        let qualifier = self.row.qualifier.as_deref().unwrap_or_default();
        let owner = container_last(target);
        let caller = self.row.enclosing.as_deref().map_or("", enclosing_class);
        if flags & ref_flags::PYTHON_SUPER != 0 {
            return format!("via super() in {qualifier}({owner})");
        }
        if flags & ref_flags::SELF_RECEIVER != 0 && !caller.is_empty() {
            return format!("self in {caller}");
        }
        if flags & ref_flags::GO_RECEIVER != 0 {
            let source = if qualifier.split(';').any(|step| step.ends_with("()")) {
                " (return)"
            } else if qualifier.contains(';') && !qualifier.ends_with(";[]") {
                " (field)"
            } else if flags & ref_flags::GO_PARAM != 0 {
                " (param)"
            } else if flags & ref_flags::GO_LOCAL != 0 {
                " (local)"
            } else {
                ""
            };
            return format!("receiver: {owner}{source}");
        }
        if flags & ref_flags::RUST_TRAIT_LINK != 0 {
            return format!("implements {owner}");
        }
        if !owner.is_empty()
            && flags
                & (ref_flags::PYTHON_RECEIVER | ref_flags::IMPORTED_TYPE | ref_flags::RUST_CALL)
                != 0
        {
            return format!("receiver: {owner}");
        }
        if let Some(specifier) = self.row.specifier.as_deref() {
            return if qualifier.is_empty() {
                format!("import {specifier}")
            } else {
                format!("import alias {qualifier}")
            };
        }
        if flags & ref_flags::MEMBER != 0 {
            return format!("qualified by {qualifier}");
        }
        if self.file == target.file_path {
            "same file"
        } else if flags & ref_flags::PACKAGE_CALL != 0 {
            "same package"
        } else {
            "qualified path"
        }
        .into()
    }
}

pub(crate) struct Resolution {
    /// Every indexed symbol with the name.
    pub definitions: Vec<NamedSymbol>,
    /// Indexes of the definitions the query is about.
    pub targets: Vec<usize>,
    pub hits: Vec<Hit>,
    pub overrides: Vec<usize>,
}

/// Resolve every record named `name`. With `target_id`, only that
/// definition is a target; otherwise every definition with the name is.
pub(crate) fn resolve(
    store: &IndexStore,
    name: &str,
    target_id: Option<&str>,
) -> anyhow::Result<Resolution> {
    let definitions = store.symbols_named(name)?;
    let targets: Vec<usize> = match target_id {
        Some(id) => definitions
            .iter()
            .position(|d| d.id == id)
            .into_iter()
            .collect(),
        None => (0..definitions.len()).collect(),
    };
    let rows = store.references_named(name)?;
    let rust_globs = if definitions.iter().any(|def| {
        std::path::Path::new(&def.file_path)
            .extension()
            .is_some_and(|ext| ext == "rs")
    }) {
        store.references_named("@rust-glob")?
    } else {
        Vec::new()
    };
    let mut resolver = Resolver {
        store,
        name,
        definitions: &definitions,
        targets: &targets,
        cache: FxHashMap::default(),
        python: python::PythonClasses::default(),
        go: go::GoFacts::default(),
        rust_globs: &rust_globs,
        reach: targets
            .iter()
            .map(|&t| std::iter::once(definitions[t].file_path.clone()).collect())
            .collect(),
    };
    resolver.follow_reexports(&rows)?;
    let mut hits = Vec::new();
    for (file, row) in rows {
        crate::rpc::check_cancelled()?;
        if let Some((quality, target)) = resolver.classify(&file, &row)? {
            hits.push(Hit {
                file,
                row,
                quality,
                target: target.map(|t| targets[t]),
            });
        }
    }
    resolver.rust_reexport_hits(&mut hits)?;
    let overrides = resolver.python_overrides()?;
    Ok(Resolution {
        definitions,
        targets,
        hits,
        overrides,
    })
}

struct Resolver<'a> {
    store: &'a IndexStore,
    name: &'a str,
    definitions: &'a [NamedSymbol],
    targets: &'a [usize],
    cache: FxHashMap<(String, String), Option<String>>,
    python: python::PythonClasses,
    go: go::GoFacts,
    rust_globs: &'a [(String, StoredReference)],
    /// Per target: files through which its name can be imported.
    reach: Vec<FxHashSet<String>>,
}

type Verdict = Option<(Quality, Option<usize>)>;

impl Resolver<'_> {
    fn import_target(&mut self, file: &str, specifier: &str) -> anyhow::Result<Option<String>> {
        let key = (file.to_owned(), specifier.to_owned());
        if let Some(found) = self.cache.get(&key) {
            return Ok(found.clone());
        }
        let found = self.store.import_target(file, specifier)?;
        self.cache.insert(key, found.clone());
        Ok(found)
    }

    /// Files that import the name from a target's file re-export it.
    fn follow_reexports(&mut self, rows: &[(String, StoredReference)]) -> anyhow::Result<()> {
        let imports: Vec<_> = rows
            .iter()
            .filter(|(_, row)| {
                row.name == self.name
                    && row.flags & ref_flags::IMPORT != 0
                    && row.flags & ref_flags::MEMBER == 0
            })
            .filter_map(|(file, row)| Some((file, row.specifier.as_deref()?)))
            .collect();
        let stars = self.store.references_named("*")?;
        let imports = imports.into_iter().chain(
            stars
                .iter()
                .filter_map(|(file, row)| Some((file, row.specifier.as_deref()?))),
        );
        let mut sources = Vec::new();
        for (file, specifier) in imports {
            crate::rpc::check_cancelled()?;
            if let Some(target) = self.import_target(file, specifier)? {
                sources.push((file.clone(), target));
            }
        }
        for _ in 0..8 {
            let mut changed = false;
            for reach in &mut self.reach {
                for (i, (file, target)) in sources.iter().enumerate() {
                    if i % 256 == 0 {
                        crate::rpc::check_cancelled()?;
                    }
                    if reach.contains(target) && !reach.contains(file) {
                        reach.insert(file.clone());
                        changed = true;
                    }
                }
            }
            if !changed {
                break;
            }
        }
        Ok(())
    }

    fn reached_from(&self, files: &[String]) -> Option<usize> {
        self.reach
            .iter()
            .position(|reach| files.iter().any(|file| reach.contains(file)))
    }

    fn target_where(&self, test: &dyn Fn(&NamedSymbol) -> bool) -> Option<usize> {
        self.targets
            .iter()
            .position(|&t| test(&self.definitions[t]))
    }

    fn classify(&mut self, file: &str, row: &StoredReference) -> anyhow::Result<Verdict> {
        if row.flags & ref_flags::LEXICAL != 0 || row.name != self.name {
            return Ok(Some((Quality::Lexical, None)));
        }
        if self.targets.is_empty() {
            return Ok(Some((Quality::Ambiguous, None)));
        }
        if row.flags & ref_flags::RUST_TRAIT_LINK != 0 {
            return self.classify_rust_trait_link(file, row);
        }
        if row.flags & ref_flags::MEMBER != 0 {
            if self.is_field_read(row) {
                return Ok(None);
            }
            return self.classify_member(file, row);
        }
        if let Some(specifier) = row.specifier.as_deref() {
            return Ok(match self.import_target(file, specifier)? {
                Some(target) => self
                    .reached_from(&[target])
                    .map(|t| (Quality::Resolved, Some(t))),
                None if looks_internal(specifier) => Some((Quality::Ambiguous, None)),
                None => None,
            });
        }
        // Same-file definitions: the one whose container encloses the
        // record wins; several equally close ones stay ambiguous.
        let scope = row.enclosing.as_deref().map(enclosing_path).unwrap_or("");
        let local: Vec<usize> = (0..self.definitions.len())
            .filter(|&d| {
                let def = &self.definitions[d];
                def.file_path == file
                    && !is_member(def)
                    && encloses(container(&def.qualified_name), scope)
            })
            .collect();
        if let Some(depth) = local
            .iter()
            .map(|&d| container(&self.definitions[d].qualified_name).len())
            .max()
        {
            let closest: Vec<usize> = local
                .into_iter()
                .filter(|&d| container(&self.definitions[d].qualified_name).len() == depth)
                .collect();
            return Ok(match closest.as_slice() {
                [only] => self
                    .targets
                    .iter()
                    .position(|t| t == only)
                    .map(|t| (Quality::Resolved, Some(t))),
                many if many.iter().any(|d| self.targets.contains(d)) => {
                    Some((Quality::Ambiguous, None))
                }
                _ => None,
            });
        }
        if row.flags & ref_flags::PACKAGE_CALL != 0
            && let Some(verdict) = self.go_package_call(file)?
        {
            return Ok(Some(verdict));
        }
        let reachable = self
            .targets
            .iter()
            .any(|&t| !is_member(&self.definitions[t]));
        Ok(reachable.then_some((Quality::Ambiguous, None)))
    }

    fn classify_member(&mut self, file: &str, row: &StoredReference) -> anyhow::Result<Verdict> {
        if row.flags & ref_flags::GO_PACKAGE_MEMBER != 0
            && let Some(specifier) = row.specifier.as_deref()
            && let Some(verdict) = self.go_package_member(file, specifier)?
        {
            return Ok(verdict);
        }
        if row.flags & ref_flags::GO_RECEIVER != 0 {
            return self.classify_go(file, row);
        }
        if row.flags & ref_flags::RUST_CALL != 0 {
            return self.classify_rust_call(file, row);
        }
        if row.flags & ref_flags::PYTHON_RECEIVER != 0 {
            return self.classify_python(file, row);
        }
        let qualifier = row.qualifier.as_deref().unwrap_or("");
        if row.flags & ref_flags::IMPORTED_TYPE != 0 {
            return self.classify_imported_type(
                file,
                qualifier,
                row.specifier.as_deref().unwrap_or(""),
            );
        }
        if let Some(specifier) = row.specifier.as_deref()
            && let Some(module) = self.import_target(file, specifier)?
        {
            let mut candidates = submodules(&module, qualifier);
            candidates.push(module);
            if let Some(t) = self.reached_from(&candidates) {
                return Ok(Some((Quality::Resolved, Some(t))));
            }
            let last = last_segment(qualifier);
            return Ok(self
                .target_where(&|d| container_last(d) == last)
                .map(|t| (Quality::Resolved, Some(t))));
        }
        if row.flags & ref_flags::SELF_RECEIVER != 0 {
            let caller = row.enclosing.as_deref().unwrap_or("");
            let class = enclosing_class(caller);
            let same: Vec<usize> = (0..self.definitions.len())
                .filter(|&d| {
                    let def = &self.definitions[d];
                    def.file_path == file && container(&def.qualified_name) == class
                })
                .collect();
            // Several impl blocks of one type (`impl Slim<V, 1>`, `impl Slim<V, 2>`):
            // the caller's block shares its `~n` id suffix.
            let pick: Vec<usize> = if same.len() > 1 {
                same.iter()
                    .copied()
                    .filter(|&d| block_suffix(&self.definitions[d].id) == block_suffix(caller))
                    .collect()
            } else {
                same.clone()
            };
            return Ok(match pick.as_slice() {
                [only] => self
                    .targets
                    .iter()
                    .position(|t| t == only)
                    .map(|t| (Quality::Resolved, Some(t))),
                _ if same.is_empty() => Some((Quality::Ambiguous, None)),
                _ => same
                    .iter()
                    .any(|d| self.targets.contains(d))
                    .then_some((Quality::Ambiguous, None)),
            });
        }
        // `x := NewT(..)` with the callee in another file: its declared result type.
        let called;
        let qualifier = match qualifier.strip_suffix("()") {
            Some(callee) => {
                let Some(ty) = self.result_type(callee)? else {
                    return Ok(Some((Quality::Ambiguous, None)));
                };
                called = ty;
                called.as_str()
            }
            None => qualifier,
        };
        let last = last_segment(qualifier);
        // `contiguous::NFA::new` names the module as well as the type.
        let module = qualifier.rsplit("::").nth(1).filter(|m| {
            m.starts_with(char::is_lowercase) && !matches!(*m, "self" | "crate" | "super")
        });
        let in_module = |d: &NamedSymbol| module.is_none_or(|m| module_stem(&d.file_path) == m);
        if let Some(t) = self.target_where(&|d| {
            (container_last(d) == last && in_module(d))
                || (container(&d.qualified_name).is_empty() && module_stem(&d.file_path) == last)
        }) {
            // A type of the same name defined in this file shadows the target's.
            if self.definitions[self.targets[t]].file_path != file
                && self.defines_type(file, last)?
            {
                return Ok(None);
            }
            return Ok(Some((Quality::Resolved, Some(t))));
        }
        let other = self.definitions.iter().any(|d| container_last(d) == last);
        Ok((!other).then_some((Quality::Ambiguous, None)))
    }
}

impl Resolver<'_> {
    fn classify_imported_type(
        &mut self,
        file: &str,
        qualifier: &str,
        specifier: &str,
    ) -> anyhow::Result<Verdict> {
        let Some(module) = self.import_target(file, specifier)? else {
            return Ok(Some((Quality::Ambiguous, None)));
        };
        let mut candidates = self.definitions.iter().enumerate().filter(|(_, def)| {
            module == def.file_path && container(&def.qualified_name) == qualifier
        });
        match (candidates.next(), candidates.next()) {
            (Some((index, _)), None) => Ok(self
                .targets
                .iter()
                .position(|&t| t == index)
                .map(|t| (Quality::Resolved, Some(t)))),
            _ => Ok(Some((Quality::Ambiguous, None))),
        }
    }

    fn go_package_call(&mut self, file: &str) -> anyhow::Result<Verdict> {
        let folder = std::path::Path::new(file).parent();
        let mut candidates = self.definitions.iter().enumerate().filter(|(_, def)| {
            def.kind == "function"
                && !is_member(def)
                && std::path::Path::new(&def.file_path).parent() == folder
        });
        let Some((index, definition)) = candidates.next() else {
            return Ok(None);
        };
        if candidates.next().is_some() {
            return Ok(None);
        }
        let package = self.go_package(file)?;
        if package.is_none() || package != self.go_package(&definition.file_path)? {
            return Ok(None);
        }
        Ok(self
            .targets
            .iter()
            .position(|&t| t == index)
            .map(|t| (Quality::Resolved, Some(t))))
    }

    fn go_package(&mut self, file: &str) -> anyhow::Result<Option<String>> {
        let key = (file.to_owned(), String::from("@go-package"));
        if let Some(package) = self.cache.get(&key) {
            return Ok(package.clone());
        }
        let package = self.store.go_package(file)?;
        self.cache.insert(key, package.clone());
        Ok(package)
    }

    /// A field read never refers to a function or method.
    fn is_field_read(&self, row: &StoredReference) -> bool {
        row.flags & ref_flags::FIELD != 0
            && self
                .targets
                .iter()
                .all(|&t| matches!(self.definitions[t].kind.as_str(), "function" | "method"))
    }

    /// The one result type the functions named `callee` declare.
    fn result_type(&mut self, callee: &str) -> anyhow::Result<Option<String>> {
        let key = (String::new(), format!("result:{callee}"));
        if let Some(found) = self.cache.get(&key) {
            return Ok(found.clone());
        }
        let functions = self.store.symbols_named(callee)?;
        let mut types = functions
            .iter()
            .filter_map(|d| symslice_language_support::references::result_type(&d.signature));
        let first = types.next();
        let found = first
            .filter(|ty| types.all(|other| other == *ty))
            .map(str::to_owned);
        self.cache.insert(key, found.clone());
        Ok(found)
    }

    fn defines_type(&mut self, file: &str, name: &str) -> anyhow::Result<bool> {
        let key = (file.to_owned(), format!("type:{name}"));
        if let Some(found) = self.cache.get(&key) {
            return Ok(found.is_some());
        }
        let found = self.store.symbols_named(name)?.into_iter().any(|d| {
            d.file_path == file
                && matches!(
                    d.kind.as_str(),
                    "class" | "type" | "struct" | "enum" | "interface" | "trait"
                )
        });
        self.cache.insert(key, found.then(String::new));
        Ok(found)
    }
}

/// The `~n` part of a disambiguated id (`Slim.find~2#method` -> `2`).
fn block_suffix(id: &str) -> &str {
    let path = id.rsplit_once('#').map_or(id, |(path, _)| path);
    let leaf = path.rsplit(['.', ':']).next().unwrap_or(path);
    leaf.split_once('~').map_or("", |(_, n)| n)
}

fn looks_internal(specifier: &str) -> bool {
    specifier.starts_with('.')
        || ["crate", "self", "super"]
            .iter()
            .any(|anchor| specifier.split("::").next() == Some(anchor))
}

/// Methods and type-level members: the container is a type (capitalised by
/// convention in the languages indexed) or the symbol is a method. Nested
/// functions and module items are not members.
fn is_member(symbol: &NamedSymbol) -> bool {
    symbol.kind == "method"
        || last_segment(container(&symbol.qualified_name))
            .chars()
            .next()
            .is_some_and(char::is_uppercase)
}

/// Whether a definition container (`a.b`) encloses a record's scope path.
fn encloses(container: &str, scope: &str) -> bool {
    container.is_empty()
        || scope == container
        || scope
            .strip_prefix(container)
            .is_some_and(|rest| rest.starts_with('.'))
}

/// The qualified path of an enclosing symbol id (`path::a.b#kind` -> `a.b`).
fn enclosing_path(id: &str) -> &str {
    let qualified = id.split_once("::").map_or(id, |(_, rest)| rest);
    qualified
        .split_once('#')
        .map_or(qualified, |(name, _)| name)
}

fn container(qualified: &str) -> &str {
    match qualified.rfind(['.', ':']) {
        Some(index) => qualified[..index].trim_end_matches(':'),
        None => "",
    }
}

fn container_last(symbol: &NamedSymbol) -> &str {
    last_segment(container(&symbol.qualified_name))
}

fn last_segment(path: &str) -> &str {
    path.rsplit(['.', ':', '/']).next().unwrap_or(path)
}

/// The class part of an enclosing symbol id (`path::A.get#method` -> `A`).
fn enclosing_class(id: &str) -> &str {
    let qualified = id.split_once("::").map_or(id, |(_, rest)| rest);
    let qualified = qualified
        .split_once('#')
        .map_or(qualified, |(name, _)| name);
    container(qualified)
}

/// The module name a file is imported as: its stem, or its folder for
/// package entry files.
fn module_stem(path: &str) -> &str {
    let mut parts = path.rsplit('/');
    let file = parts.next().unwrap_or(path);
    let stem = file.split_once('.').map_or(file, |(stem, _)| stem);
    if matches!(stem, "__init__" | "mod" | "lib" | "index") {
        parts.next().unwrap_or(stem)
    } else {
        stem
    }
}

/// Files a `module.name` qualifier may denote when `name` is a submodule of
/// the module `module` resolved to.
fn submodules(module: &str, name: &str) -> Vec<String> {
    if name.is_empty() {
        return Vec::new();
    }
    let folder = module.rsplit_once('/').map_or("", |(folder, _)| folder);
    let prefix = if folder.is_empty() {
        String::new()
    } else {
        format!("{folder}/")
    };
    ["py", "rs", "ts", "js", "go"]
        .iter()
        .map(|ext| format!("{prefix}{name}.{ext}"))
        .chain(
            ["__init__.py", "mod.rs", "index.ts", "index.js"]
                .iter()
                .map(|entry| format!("{prefix}{name}/{entry}")),
        )
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_and_modules() {
        assert_eq!(container("A.get"), "A");
        assert_eq!(container("Foo::new"), "Foo");
        assert_eq!(container("get"), "");
        assert_eq!(enclosing_class("m.py::A.get#method"), "A");
        assert_eq!(module_stem("django/db/models/__init__.py"), "models");
        assert_eq!(module_stem("src/a.rs"), "a");
        assert!(
            submodules("django/db/__init__.py", "models")
                .contains(&"django/db/models/__init__.py".to_owned())
        );
        assert!(looks_internal(".base") && looks_internal("crate::a") && !looks_internal("typing"));
    }
}
