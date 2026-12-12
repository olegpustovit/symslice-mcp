//! Bind Rust calls by their indexed impl owner, independently of query target selection.
use super::{Hit, Quality, Resolver, Verdict, container};
use symslice_core::{StoredReference, ref_flags};

impl Resolver<'_> {
    pub(super) fn rust_reexport_hits(&self, hits: &mut Vec<Hit>) -> anyhow::Result<()> {
        if !self.targets.iter().any(|&i| {
            self.definitions[i].kind == "function"
                && symslice_language_support::language_id_for_path(&self.definitions[i].file_path)
                    .as_str()
                    == "rust"
        }) {
            return Ok(());
        }
        let rows = self.store.references_named(&format!(
            "{}{name}",
            ref_flags::RUST_REEXPORT_PREFIX,
            name = self.name
        ))?;
        for (file, mut row) in rows {
            crate::rpc::check_cancelled()?;
            let Some((owner, name)) = row
                .qualifier
                .as_deref()
                .and_then(|path| path.rsplit_once("::"))
            else {
                continue;
            };
            if row.flags & ref_flags::RUST_PRIVATE_ALIAS != 0 || name != self.name {
                continue;
            }
            let Some(owner) = owner_key(&file, owner) else {
                continue;
            };
            let Some(path) = self.rust_reexport_owner(&file, &member_key(&owner, self.name))?
            else {
                continue;
            };
            let mut matching = self
                .definitions
                .iter()
                .enumerate()
                .filter(|(_, definition)| {
                    definition.kind == "function"
                        && owner_key(
                            &definition.file_path,
                            &format!("self::{}", definition.qualified_name.replace('.', "::")),
                        )
                        .as_deref()
                            == Some(path.as_str())
                });
            let (Some((target, _)), None) = (matching.next(), matching.next()) else {
                continue;
            };
            if !self.targets.contains(&target) {
                continue;
            }
            row.column &= !(1 << 31);
            if hits.iter().any(|hit| {
                hit.file == file && hit.row.line == row.line && hit.quality == Quality::Resolved
            }) {
                continue;
            }
            hits.retain(|hit| {
                hit.file != file || hit.row.line != row.line || hit.row.column != row.column
            });
            row.name = self.name.to_owned();
            row.flags = ref_flags::IMPORT;
            hits.push(Hit {
                file,
                row,
                quality: Quality::Resolved,
                target: Some(target),
            });
        }
        Ok(())
    }
    pub(super) fn classify_rust_trait_link(
        &mut self,
        file: &str,
        row: &StoredReference,
    ) -> anyhow::Result<Verdict> {
        let Some(paths) = row.qualifier.as_deref() else {
            return Ok(None);
        };
        let key = (file.to_owned(), format!("@rust-trait-link:{paths}"));
        if !self.cache.contains_key(&key) {
            let target = self.rust_trait_link_target(file, paths)?;
            self.cache.insert(key.clone(), target);
        }
        let Some(id) = self.cache.get(&key).and_then(Option::as_deref) else {
            return Ok(None);
        };
        Ok(self
            .target_where(&|definition| definition.id == id)
            .map(|target| (Quality::Resolved, Some(target))))
    }

    fn rust_trait_link_target(&self, file: &str, paths: &str) -> anyhow::Result<Option<String>> {
        let mut matched = None;
        for (index, path) in paths.split('|').enumerate() {
            let Some(owner) = owner_key(file, path) else {
                continue;
            };
            let Some(owner) = self.rust_reexport_owner(file, &owner)? else {
                return Ok(None);
            };
            let Some(name) = owner.rsplit([':', '/']).next() else {
                continue;
            };
            let visible = self.store.symbols_named(name)?.iter().any(|definition| {
                matches!(definition.kind.as_str(), "type" | "class")
                    && owner_key(
                        &definition.file_path,
                        &format!("self::{}", definition.qualified_name.replace('.', "::")),
                    )
                    .as_deref()
                        == Some(owner.as_str())
            });
            if !visible {
                continue;
            }
            if matched.as_ref().is_some_and(|known| *known != owner) {
                return Ok(None);
            }
            matched = Some(owner);
            if index == 0 {
                break;
            }
        }
        let Some(owner) = matched else {
            return Ok(None);
        };
        let methods = self.rust_impls(&format!("@{owner}"), self.name, None)?;
        Ok(match methods.as_slice() {
            [method] => method.enclosing.clone(),
            _ => None,
        })
    }

    pub(super) fn classify_rust_call(
        &mut self,
        file: &str,
        row: &StoredReference,
    ) -> anyhow::Result<Verdict> {
        let ambiguous = Some((Quality::Ambiguous, None));
        let Some(owner) = row
            .qualifier
            .as_deref()
            .and_then(|path| receiver_key(file, path))
        else {
            return Ok(ambiguous);
        };
        let mode = row.flags & (ref_flags::RUST_SCOPED_CALL | ref_flags::RUST_CONSTRUCTED);
        let key = (file.to_owned(), format!("@rust-call:{mode}:{owner}"));
        if !self.cache.contains_key(&key) {
            let target = self.rust_target(file, &owner, mode)?;
            self.cache.insert(key.clone(), target);
        }
        let Some(id) = self.cache.get(&key).and_then(Option::as_deref) else {
            return Ok(ambiguous);
        };
        Ok(self
            .targets
            .iter()
            .position(|&t| self.definitions[t].id == id)
            .map(|t| (Quality::Resolved, Some(t))))
    }

    fn rust_target(&self, file: &str, owner: &str, mode: u32) -> anyhow::Result<Option<String>> {
        let mut parts = owner.split('|');
        let Some(mut owner) = self.rust_reexport_owner(file, parts.next().unwrap_or(""))? else {
            return Ok(None);
        };
        if mode & ref_flags::RUST_CONSTRUCTED != 0 {
            let constructors = self.rust_impls(&owner, "new", None)?;
            if !matches!(constructors.as_slice(), [new] if new.flags & ref_flags::RUST_CONSTRUCTED != 0)
            {
                return Ok(None);
            }
        }
        let mut explicit_trait = None;
        let mut deref_arc = false;
        for part in parts {
            if part == "^arc" {
                deref_arc = true;
            } else if let Some(path) = part.strip_prefix('@') {
                explicit_trait = self.rust_reexport_owner(file, path)?;
                if explicit_trait.is_none() {
                    return Ok(None);
                }
            } else if let Some(method) = part.strip_prefix('!') {
                let Some(result) = self.rust_result_type(file, &owner, method)? else {
                    return Ok(None);
                };
                (owner, deref_arc) = split_arc(result);
            } else {
                let Some(field_type) = self.rust_field_type(&owner, part)? else {
                    return Ok(None);
                };
                (owner, deref_arc) = split_arc(field_type);
            }
        }
        let implementations = self.rust_impls(&owner, self.name, explicit_trait.as_deref())?;
        if deref_arc {
            // Common wrapper trait methods can dispatch on Arc itself.
            if matches!(
                self.name,
                "clone"
                    | "clone_from"
                    | "as_ref"
                    | "borrow"
                    | "deref"
                    | "fmt"
                    | "hash"
                    | "eq"
                    | "ne"
                    | "cmp"
                    | "partial_cmp"
                    | "lt"
                    | "le"
                    | "gt"
                    | "ge"
                    | "into"
                    | "into_future"
                    | "drop"
            ) {
                return Ok(None);
            }
            return Ok(match implementations.as_slice() {
                [only] if only.specifier.is_none() => only.enclosing.clone(),
                _ => None,
            });
        }
        match implementations.as_slice() {
            [only] => return Ok(only.enclosing.clone()),
            [] if mode == ref_flags::RUST_SCOPED_CALL
                && explicit_trait.is_none()
                && !owner.starts_with('@') => {}
            _ => return Ok(None),
        }
        let Some(function_path) = self.rust_reexport_owner(file, &member_key(&owner, self.name))?
        else {
            return Ok(None);
        };
        let Some((owner, name)) = split_member_key(&function_path) else {
            return Ok(None);
        };
        // A renamed free function is indexed under its declaration name.
        if name != self.name {
            return Ok(None);
        }
        let mut functions = self.definitions.iter().filter(|def| {
            std::path::Path::new(&def.file_path)
                .extension()
                .is_some_and(|ext| ext == "rs")
                && def.kind == "function"
                && owner_key(
                    &def.file_path,
                    &format!(
                        "self::{}",
                        container(&def.qualified_name).replace('.', "::")
                    ),
                )
                .as_deref()
                    == Some(owner)
        });
        match (functions.next(), functions.next()) {
            (Some(only), None) => Ok(Some(only.id.clone())),
            _ => Ok(None),
        }
    }

    fn rust_result_type(
        &self,
        caller: &str,
        owner: &str,
        method: &str,
    ) -> anyhow::Result<Option<String>> {
        let (method, element) = method
            .split_once('#')
            .map_or((method, None), |(name, index)| {
                (name, index.parse::<usize>().ok())
            });
        let path = self.rust_reexport_owner(caller, &member_key(owner, method))?;
        let Some((owner, method)) = path.as_deref().and_then(split_member_key) else {
            return Ok(None);
        };
        let rows = self
            .store
            .references_named(&format!("@rust-result:{method}"))?;
        let mut types = rows.iter().filter_map(|(file, row)| {
            (receiver_key(file, row.qualifier.as_deref()?).as_deref() == Some(owner))
                .then(|| {
                    let ty = row.specifier.as_deref()?;
                    let ty = if let Some(index) = element {
                        ty.strip_prefix(';')?.split(';').nth(index)?
                    } else {
                        ty
                    };
                    receiver_key(file, ty)
                })
                .flatten()
                .map(|ty| (file, ty))
        });
        match (types.next(), types.next()) {
            (Some((file, ty)), None) => self.rust_reexport_type(file, ty),
            _ => Ok(None),
        }
    }

    fn rust_field_type(&self, owner: &str, name: &str) -> anyhow::Result<Option<String>> {
        let rows = self
            .store
            .references_named(&format!("@rust-field:{name}"))?;
        let mut fields = rows.iter().filter(|(file, row)| {
            row.qualifier
                .as_deref()
                .and_then(|path| owner_key(file, path))
                .as_deref()
                == Some(owner)
        });
        let (Some((file, row)), None) = (fields.next(), fields.next()) else {
            return Ok(None);
        };
        let Some(path) = row
            .specifier
            .as_deref()
            .and_then(|path| receiver_key(file, path))
        else {
            return Ok(None);
        };
        self.rust_reexport_type(file, path)
    }

    fn rust_reexport_type(&self, file: &str, ty: String) -> anyhow::Result<Option<String>> {
        let (owner, arc) = split_arc(ty);
        Ok(self.rust_reexport_owner(file, &owner)?.map(|mut owner| {
            if arc {
                owner.push_str("|^arc");
            }
            owner
        }))
    }

    fn rust_reexport_owner(&self, caller: &str, initial: &str) -> anyhow::Result<Option<String>> {
        let (marker, initial) = initial
            .strip_prefix('@')
            .map_or(("", initial), |path| ("@", path));
        let mut owner = self
            .rust_external_owner(caller, initial)?
            .unwrap_or_else(|| initial.to_owned());
        for _ in 0..8 {
            let mut prefix = owner.as_str();
            loop {
                if prefix != owner && self.rust_indexed_module(prefix)? {
                    return Ok(Some(format!("{marker}{owner}")));
                }
                let name = prefix.rsplit([':', '/']).next().unwrap_or("");
                let rows = self
                    .store
                    .references_named(&format!("{}{name}", ref_flags::RUST_REEXPORT_PREFIX))?;
                let mut destinations = rows.iter().filter_map(|(file, row)| {
                    (owner_key(file, row.specifier.as_deref()?).as_deref() == Some(prefix)
                        && (row.flags & ref_flags::RUST_PRIVATE_ALIAS == 0
                            || rust_private_visible(caller, prefix)))
                    .then(|| owner_key(file, row.qualifier.as_deref()?))
                    .flatten()
                });
                if let Some(destination) = destinations.next() {
                    if destinations.any(|other| other != destination) || destination == prefix {
                        return Ok(None);
                    }
                    owner = format!("{destination}{}", &owner[prefix.len()..]);
                    break;
                }
                if let Some(destination) = self.rust_glob_owner(prefix)? {
                    owner = format!("{destination}{}", &owner[prefix.len()..]);
                    break;
                }
                let Some((parent, _)) = prefix.rsplit_once("::") else {
                    return Ok(Some(format!("{marker}{owner}")));
                };
                prefix = parent;
            }
        }
        Ok(None)
    }

    fn rust_glob_owner(&self, key: &str) -> anyhow::Result<Option<String>> {
        let Some((module, name)) = split_member_key(key) else {
            return Ok(None);
        };
        let exports: Vec<_> = self
            .rust_globs
            .iter()
            .filter_map(|(file, row)| {
                (owner_key(file, row.specifier.as_deref()?).as_deref() == Some(module))
                    .then(|| owner_key(file, row.qualifier.as_deref()?))
                    .flatten()
            })
            .collect();
        let [export] = exports.as_slice() else {
            return Ok(None);
        };
        let candidate = member_key(export, name);
        if candidate == key {
            return Ok(None);
        }
        let mut found = false;
        for definition in self.store.symbols_named(name)? {
            if !matches!(definition.kind.as_str(), "class" | "type" | "function") {
                continue;
            }
            let path = owner_key(
                &definition.file_path,
                &format!("self::{}", definition.qualified_name.replace('.', "::")),
            );
            if path.as_deref() == Some(key) {
                return Ok(None);
            }
            if path.as_deref() == Some(candidate.as_str()) && std::mem::replace(&mut found, true) {
                return Ok(None);
            }
        }
        Ok(found.then_some(candidate))
    }

    fn rust_indexed_module(&self, key: &str) -> anyhow::Result<bool> {
        let Some((package, module)) = key.rsplit_once('/') else {
            return Ok(false);
        };
        if module.is_empty() {
            return Ok(false);
        }
        let package = if package.is_empty() {
            String::new()
        } else {
            format!("{package}/")
        };
        let module = module.replace("::", "/");
        Ok(self
            .store
            .file_exists(&format!("{package}src/{module}.rs"))?
            || self
                .store
                .file_exists(&format!("{package}src/{module}/mod.rs"))?)
    }

    fn rust_external_owner(&self, file: &str, owner: &str) -> anyhow::Result<Option<String>> {
        use std::path::Path;
        use symslice_language_support::languages::rust::{
            local_library_dependency, package_library_name,
        };

        let Some((folder, _)) = file.rsplit_once('/') else {
            return Ok(None);
        };
        let (parent, kind) = folder.rsplit_once('/').unwrap_or(("", folder));
        let integration = matches!(kind, "tests" | "examples" | "benches");
        let package = if integration {
            parent
        } else if let Some((package, _)) = file.rsplit_once("/src/") {
            package
        } else if file.starts_with("src/") {
            ""
        } else {
            return Ok(None);
        };
        let Some(module) = owner_key(file, "self") else {
            return Ok(None);
        };
        let prefix = member_key(&module, "");
        let Some((crate_name, path)) = owner
            .strip_prefix(&prefix)
            .and_then(|path| path.split_once("::"))
        else {
            return Ok(None);
        };
        if self.rust_indexed_module(&member_key(&module, crate_name))? {
            return Ok(None);
        }
        let root = self.store.root_path()?;
        let package = Path::new(package);
        let target = if integration
            && package_library_name(&root.join(package)).as_deref() == Some(crate_name)
        {
            package.to_path_buf()
        } else {
            let Some(target) = local_library_dependency(&root, package, crate_name, integration)
            else {
                return Ok(None);
            };
            target
        };
        if !self
            .store
            .file_exists(&target.join("src/lib.rs").to_string_lossy())?
        {
            return Ok(None);
        }
        Ok(Some(format!("{}/{path}", target.display())))
    }

    fn rust_impls(
        &self,
        owner: &str,
        name: &str,
        trait_path: Option<&str>,
    ) -> anyhow::Result<Vec<StoredReference>> {
        let rows = self
            .store
            .references_named(&format!("{}{name}", ref_flags::RUST_IMPL_PREFIX))?;
        let mut matches = Vec::new();
        for (file, row) in rows {
            if row.enclosing.is_none()
                || row
                    .qualifier
                    .as_deref()
                    .and_then(|path| receiver_key(&file, path))
                    .as_deref()
                    != Some(owner)
            {
                continue;
            }
            if let Some(trait_path) = trait_path {
                let Some(candidate) = row.specifier.as_deref().and_then(|ty| owner_key(&file, ty))
                else {
                    continue;
                };
                if self.rust_reexport_owner(&file, &candidate)?.as_deref() != Some(trait_path) {
                    continue;
                }
            }
            matches.push(row);
        }
        Ok(matches)
    }
}

fn split_arc(mut owner: String) -> (String, bool) {
    let arc = owner.ends_with("|^arc");
    while owner.ends_with("|^arc") {
        owner.truncate(owner.len() - 5);
    }
    (owner, arc)
}

fn member_key(owner: &str, member: &str) -> String {
    let separator = if owner.ends_with('/') { "" } else { "::" };
    format!("{owner}{separator}{member}")
}

fn split_member_key(key: &str) -> Option<(&str, &str)> {
    key.rsplit_once("::").or_else(|| {
        let (owner, name) = key.rsplit_once('/')?;
        Some((&key[..owner.len() + 1], name))
    })
}

fn rust_private_visible(caller: &str, binding: &str) -> bool {
    let Some(caller) = owner_key(caller, "self") else {
        return false;
    };
    if let Some((module, _)) = binding.rsplit_once("::") {
        return caller == module
            || caller
                .strip_prefix(module)
                .is_some_and(|tail| tail.starts_with("::"));
    }
    caller.rsplit_once('/').map(|(root, _)| root) == binding.rsplit_once('/').map(|(root, _)| root)
}

fn receiver_key(file: &str, path: &str) -> Option<String> {
    let (marker, path) = path
        .strip_prefix('@')
        .map_or(("", path), |path| ("@", path));
    let mut parts = path.split('|');
    let owner = owner_key(file, parts.next()?)?;
    let mut key = format!("{marker}{owner}");
    for part in parts {
        key.push('|');
        if let Some(trait_path) = part.strip_prefix('@') {
            key.push('@');
            key.push_str(&owner_key(file, trait_path)?);
        } else {
            key.push_str(part);
        }
    }
    Some(key)
}

// Rust source modules use either foo.rs or foo/mod.rs. Keep the source root
// in the key so a same-named type from another workspace member cannot win.
fn owner_key(file: &str, path: &str) -> Option<String> {
    let (root, relative) = if let Some((root, relative)) = file.rsplit_once("/src/") {
        (root, relative)
    } else if let Some(relative) = file.strip_prefix("src/") {
        ("", relative)
    } else {
        file.rsplit_once('/').unwrap_or(("", file))
    };
    let module = match relative {
        "lib.rs" | "main.rs" | "mod.rs" => "",
        _ => relative
            .strip_suffix("/mod.rs")
            .or_else(|| relative.strip_suffix(".rs"))?,
    };
    let mut segments: Vec<_> = module.split('/').filter(|part| !part.is_empty()).collect();
    let mut path = path.split("::").peekable();
    match path.peek().copied()? {
        "crate" => {
            path.next();
            segments.clear();
        }
        "self" => {
            path.next();
        }
        "super" => {
            while path.peek() == Some(&"super") {
                path.next();
                segments.pop()?;
            }
        }
        _ => return None,
    }
    segments.extend(path.filter(|part| !part.is_empty()));
    Some(format!("{root}/{}", segments.join("::")))
}
