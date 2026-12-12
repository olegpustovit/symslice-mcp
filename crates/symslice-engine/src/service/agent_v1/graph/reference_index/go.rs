use super::{Quality, Resolver, Verdict, container_last};
use rustc_hash::FxHashMap;
use std::path::{Component, Path};
use symslice_core::StoredReference;
use symslice_storage::storage::NamedSymbol;

type GoType = (String, String);

#[derive(Default)]
pub(super) struct GoFacts {
    records: FxHashMap<String, Vec<GoType>>,
    definitions: FxHashMap<String, Vec<NamedSymbol>>,
}

enum GoMember {
    Method(NamedSymbol),
    Field(GoType),
    Missing,
    Unknown,
}

impl Resolver<'_> {
    pub(super) fn go_package_member(
        &mut self,
        file: &str,
        specifier: &str,
    ) -> anyhow::Result<Option<Verdict>> {
        let Some(package) = self.go_import_file(file, specifier)? else {
            return Ok(None);
        };
        let mut found = None;
        for (index, definition) in self.definitions.iter().enumerate() {
            if container_last(definition).is_empty()
                && self.same_go_package(&package, &definition.file_path)?
                && found.replace(index).is_some()
            {
                return Ok(Some(Some((Quality::Ambiguous, None))));
            }
        }
        Ok(Some(
            found
                .and_then(|index| self.targets.iter().position(|&target| target == index))
                .map(|target| (Quality::Resolved, Some(target))),
        ))
    }
    pub(super) fn classify_go(
        &mut self,
        file: &str,
        row: &StoredReference,
    ) -> anyhow::Result<Verdict> {
        let partial = Some((Quality::Ambiguous, None));
        let Some(expression) = row.qualifier.as_deref() else {
            return Ok(partial);
        };
        let Some(owner) = self.go_expression_type(file, expression)? else {
            return Ok(partial);
        };
        let method = match self.go_select(owner, &row.name, 8)? {
            GoMember::Method(method) => method,
            GoMember::Unknown => return Ok(partial),
            // Go fields aren't indexed as symbols by the Go tags query.
            _ => return Ok(None),
        };
        Ok(self
            .target_where(&|def| def.id == method.id)
            .map(|target| (Quality::Resolved, Some(target))))
    }

    fn go_expression_type(
        &mut self,
        file: &str,
        expression: &str,
    ) -> anyhow::Result<Option<GoType>> {
        let mut steps = expression.split(';');
        let Some(base) = steps.next() else {
            return Ok(None);
        };
        let mut ty = (file.to_owned(), base.to_owned());
        if let Some(function) = base.strip_suffix("()") {
            let Some((package, name)) =
                self.go_type_origin((file.to_owned(), function.to_owned()))?
            else {
                return Ok(None);
            };
            let mut candidates = Vec::new();
            let definitions = self.go_definitions(&name)?;
            for function in &definitions {
                if function.kind == "function"
                    && self.same_go_package(&package, &function.file_path)?
                {
                    candidates.push(function);
                }
            }
            let function = match candidates.as_slice() {
                [function] => (*function).clone(),
                [] => return Ok(None),
                _ => {
                    let Some(default) = self.go_default_variant(&candidates)? else {
                        return Ok(None);
                    };
                    default
                }
            };
            let Some(result) = self.go_return(&function, &name)? else {
                return Ok(None);
            };
            ty = result;
        }
        for step in steps {
            let next = if step == "[]" {
                self.go_element(ty)?
            } else if let Some(method) = step.strip_suffix("()") {
                match self.go_select(ty, method, 8)? {
                    GoMember::Method(def) => {
                        self.go_return(&def, &format!("{}.{method}", container_last(&def)))?
                    }
                    _ => None,
                }
            } else {
                match self.go_select(ty, step, 8)? {
                    GoMember::Field(ty) if ty.1 != "?" => Some(ty),
                    _ => None,
                }
            };
            let Some(next) = next else { return Ok(None) };
            ty = next;
        }
        Ok(Some(ty))
    }

    fn go_element(&mut self, ty: GoType) -> anyhow::Result<Option<GoType>> {
        if let Some(element) = ty.1.strip_prefix("[]") {
            return Ok(Some((ty.0, element.to_owned())));
        }
        let Some((file, name)) = self.go_type_origin(ty)? else {
            return Ok(None);
        };
        let facts = self.go_type_facts(&file, &name)?;
        Ok(match facts.as_slice() {
            [(file, underlying)] => underlying
                .strip_prefix("[]")
                .map(|element| (file.clone(), element.to_owned())),
            _ => None,
        })
    }

    // Traverse embeddings by depth. Two paths to the same member still collide.
    fn go_select(&mut self, ty: GoType, name: &str, limit: u8) -> anyhow::Result<GoMember> {
        let definitions = self.go_definitions(name)?;
        let mut level = vec![ty];
        for _ in 0..limit {
            let mut found = None;
            let mut next = Vec::new();
            for ty in level {
                let Some((file, owner)) = self.go_type_origin(ty)? else {
                    return Ok(GoMember::Unknown);
                };
                match self.go_direct(&file, &owner, name, &definitions, &mut next)? {
                    GoMember::Missing => {}
                    GoMember::Unknown => return Ok(GoMember::Unknown),
                    member => {
                        if found.replace(member).is_some() {
                            return Ok(GoMember::Unknown);
                        }
                    }
                }
            }
            if let Some(found) = found {
                return Ok(found);
            }
            if next.is_empty() {
                return Ok(GoMember::Missing);
            }
            if next.len() > 64 {
                return Ok(GoMember::Unknown);
            }
            level = next;
        }
        Ok(GoMember::Unknown)
    }

    fn go_direct(
        &mut self,
        file: &str,
        owner: &str,
        name: &str,
        definitions: &[NamedSymbol],
        next: &mut Vec<GoType>,
    ) -> anyhow::Result<GoMember> {
        let mut methods = Vec::new();
        for method in definitions {
            if method.kind == "method"
                && container_last(method) == owner
                && self.same_go_package(file, &method.file_path)?
            {
                methods.push(method);
            }
        }
        match methods.as_slice() {
            [method] => return Ok(GoMember::Method((*method).clone())),
            [] => {}
            _ => {
                return Ok(self
                    .go_default_variant(&methods)?
                    .map_or(GoMember::Unknown, GoMember::Method));
            }
        }
        let facts = self.go_type_facts(file, owner)?;
        let declarations = facts
            .iter()
            .filter(|(_, field)| !field.contains(':'))
            .count();
        if declarations != 1 || facts.iter().any(|(_, field)| field == "?") {
            return Ok(GoMember::Unknown);
        }
        for (file, field) in facts {
            let Some((field, ty)) = field.split_once(':') else {
                continue;
            };
            if field == name || field.is_empty() && ty.rsplit('|').next() == Some(name) {
                return Ok(GoMember::Field((file, ty.to_owned())));
            }
            if field.is_empty() {
                next.push((file, ty.to_owned()));
            }
        }
        Ok(GoMember::Missing)
    }

    fn go_default_variant(&self, methods: &[&NamedSymbol]) -> anyhow::Result<Option<NamedSymbol>> {
        let root = self.store.root_path()?;
        let mut candidates = Vec::new();
        for method in methods {
            let Ok(source) = std::fs::read_to_string(root.join(&method.file_path)) else {
                return Ok(None);
            };
            let Some(expression) = source
                .lines()
                .take_while(|line| !line.starts_with("package "))
                .find_map(|line| line.strip_prefix("//go:build "))
            else {
                return Ok(None);
            };
            candidates.push((*method, expression.to_owned()));
        }
        for (method, expression) in &candidates {
            let excluded: Vec<_> = expression
                .split("&&")
                .filter_map(|term| term.trim().strip_prefix('!'))
                .collect();
            if excluded.len() == expression.split("&&").count()
                && candidates
                    .iter()
                    .filter(|(candidate, _)| candidate.id != method.id)
                    .all(|(candidate, tag)| {
                        excluded.contains(&tag.as_str()) && custom_go_tag(&candidate.file_path, tag)
                    })
            {
                return Ok(Some((*method).clone()));
            }
        }
        Ok(None)
    }

    fn go_type_facts(&mut self, file: &str, owner: &str) -> anyhow::Result<Vec<GoType>> {
        let mut facts = Vec::new();
        for (source, value) in self.go_records(&format!("@go-type:{owner}"))? {
            if self.same_go_package(file, &source)? {
                facts.push((source, value));
            }
        }
        Ok(facts)
    }

    fn go_return(&mut self, def: &NamedSymbol, key: &str) -> anyhow::Result<Option<GoType>> {
        let mut records = self
            .go_records(&format!("@go-result:{key}"))?
            .into_iter()
            .filter(|(file, _)| file == &def.file_path);
        let first = records.next();
        Ok(first.filter(|_| records.next().is_none()))
    }

    fn go_records(&mut self, key: &str) -> anyhow::Result<Vec<GoType>> {
        if let Some(records) = self.go.records.get(key) {
            return Ok(records.clone());
        }
        let records: Vec<GoType> = self
            .store
            .references_named(key)?
            .into_iter()
            .filter(|(_, row)| row.name == key)
            .filter_map(|(file, row)| Some((file, row.qualifier?)))
            .collect();
        self.go.records.insert(key.to_owned(), records.clone());
        Ok(records)
    }

    fn go_definitions(&mut self, name: &str) -> anyhow::Result<Vec<NamedSymbol>> {
        if name == self.name {
            return Ok(self.definitions.to_vec());
        }
        if let Some(definitions) = self.go.definitions.get(name) {
            return Ok(definitions.clone());
        }
        let definitions = self.store.symbols_named(name)?;
        self.go
            .definitions
            .insert(name.to_owned(), definitions.clone());
        Ok(definitions)
    }

    fn go_type_origin(&mut self, (file, ty): GoType) -> anyhow::Result<Option<GoType>> {
        if ty == "?" || ty.starts_with("[]") {
            return Ok(None);
        }
        if let Some((path, name)) = ty.split_once('|') {
            return Ok(self
                .go_import_file(&file, path)?
                .map(|source| (source, name.to_owned())));
        }
        Ok(Some((file, ty)))
    }

    fn go_import_file(&mut self, file: &str, path: &str) -> anyhow::Result<Option<String>> {
        let folder = Path::new(file).parent().unwrap_or_else(|| Path::new(""));
        let key = (
            folder.to_string_lossy().into_owned(),
            format!("@go-import:{path}"),
        );
        if let Some(found) = self.cache.get(&key) {
            return Ok(found.clone());
        }
        let found = self.go_module_file(folder, path)?;
        self.cache.insert(key, found.clone());
        Ok(found)
    }

    fn go_module_file(&mut self, folder: &Path, path: &str) -> anyhow::Result<Option<String>> {
        let Ok(root) = self.store.root_path()?.canonicalize() else {
            return Ok(None);
        };
        let Some(go) =
            symslice_language_support::builtin_registry().get(symslice_language_support::GO)
        else {
            return Ok(None);
        };
        let Some((module_dir, module)) = folder.ancestors().find_map(|dir| {
            go.package_name_for_dir(&root.join(dir))
                .map(|module| (dir, module))
        }) else {
            return Ok(None);
        };
        let suffix = if path == module {
            ""
        } else {
            let Some(suffix) = path
                .strip_prefix(&module)
                .and_then(|path| path.strip_prefix('/'))
            else {
                return Ok(None);
            };
            suffix
        };
        let suffix = Path::new(suffix);
        if !suffix
            .components()
            .all(|part| matches!(part, Component::Normal(_)))
        {
            return Ok(None);
        }
        let folder = module_dir.join(suffix);
        let absolute = root.join(&folder);
        if !absolute.canonicalize().is_ok_and(|dir| dir == absolute) {
            return Ok(None);
        }
        // A nested go.mod makes this a different module, even with a matching prefix.
        if folder
            .ancestors()
            .take_while(|dir| *dir != module_dir)
            .any(|dir| root.join(dir).join("go.mod").is_file())
        {
            return Ok(None);
        }
        let Ok(entries) = std::fs::read_dir(&absolute) else {
            return Ok(None);
        };
        let mut representative = None;
        let mut package = None;
        for entry in entries.flatten() {
            let name = entry.file_name();
            let Some(name) = name.to_str() else { continue };
            if Path::new(name).extension().is_none_or(|ext| ext != "go")
                || name.ends_with("_test.go")
            {
                continue;
            }
            let file = folder.join(name).to_string_lossy().into_owned();
            let Some(declared) = self.go_package(&file)? else {
                continue;
            };
            if package.as_ref().is_some_and(|known| *known != declared) {
                return Ok(None);
            }
            package = Some(declared);
            if representative.as_ref().is_none_or(|known| &file < known) {
                representative = Some(file);
            }
        }
        Ok(representative)
    }

    fn same_go_package(&mut self, a: &str, b: &str) -> anyhow::Result<bool> {
        if Path::new(a).parent() != Path::new(b).parent() {
            return Ok(false);
        }
        let package = self.go_package(a)?;
        Ok(package.is_some() && package == self.go_package(b)?)
    }
}

fn custom_go_tag(file: &str, tag: &str) -> bool {
    // Platform, toolchain and experiment tags are not disabled by default.
    file.strip_suffix(".go")
        .and_then(|path| path.rsplit_once('_'))
        .is_some_and(|(_, suffix)| suffix == tag)
        && tag.bytes().all(|byte| byte.is_ascii_lowercase())
        && !matches!(
            tag,
            "aix"
                | "android"
                | "darwin"
                | "dragonfly"
                | "freebsd"
                | "illumos"
                | "ios"
                | "js"
                | "linux"
                | "netbsd"
                | "openbsd"
                | "plan"
                | "solaris"
                | "wasip"
                | "windows"
                | "unix"
                | "arm"
                | "loong"
                | "mips"
                | "mipsle"
                | "ppc"
                | "riscv"
                | "s"
                | "wasm"
                | "cgo"
                | "gc"
                | "gccgo"
                | "race"
                | "msan"
                | "asan"
                | "boringcrypto"
                | "purego"
        )
}
