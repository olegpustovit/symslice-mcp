//! Bind Rust calls by their indexed impl owner, independently of query target selection.
use super::{Quality, Resolver, Verdict, container};
use symslice_core::{StoredReference, ref_flags};

impl Resolver<'_> {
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
        for part in parts {
            if let Some(path) = part.strip_prefix('@') {
                explicit_trait = self.rust_reexport_owner(file, path)?;
                if explicit_trait.is_none() {
                    return Ok(None);
                }
            } else {
                let Some(field_type) = self.rust_field_type(&owner, part)? else {
                    return Ok(None);
                };
                owner = field_type;
            }
        }
        let implementations = self.rust_impls(&owner, self.name, explicit_trait.as_deref())?;
        match implementations.as_slice() {
            [only] => return Ok(only.enclosing.clone()),
            [] if mode == ref_flags::RUST_SCOPED_CALL
                && explicit_trait.is_none()
                && !owner.starts_with('@') => {}
            _ => return Ok(None),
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
                    == Some(owner.as_str())
        });
        match (functions.next(), functions.next()) {
            (Some(only), None) => Ok(Some(only.id.clone())),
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
        self.rust_reexport_owner(file, &path)
    }

    fn rust_reexport_owner(&self, caller: &str, initial: &str) -> anyhow::Result<Option<String>> {
        let (marker, initial) = initial
            .strip_prefix('@')
            .map_or(("", initial), |path| ("@", path));
        let mut owner = initial.to_owned();
        for _ in 0..8 {
            let mut prefix = owner.as_str();
            loop {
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
                let Some((parent, _)) = prefix.rsplit_once("::") else {
                    return Ok(Some(format!("{marker}{owner}")));
                };
                prefix = parent;
            }
        }
        Ok(None)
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
