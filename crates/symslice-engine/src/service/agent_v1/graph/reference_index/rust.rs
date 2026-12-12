//! Bind Rust calls by their indexed impl owner, independently of query target selection.
use super::{Quality, Resolver, Verdict, container};
use symslice_core::{StoredReference, ref_flags};

impl Resolver<'_> {
    pub(super) fn classify_rust_call(
        &mut self,
        file: &str,
        row: &StoredReference,
    ) -> anyhow::Result<Verdict> {
        let ambiguous = Some((Quality::Ambiguous, None));
        let Some(owner) = row
            .qualifier
            .as_deref()
            .and_then(|path| owner_key(file, path))
        else {
            return Ok(ambiguous);
        };
        let mode = row.flags & (ref_flags::RUST_SCOPED_CALL | ref_flags::RUST_CONSTRUCTED);
        let key = (owner.clone(), format!("@rust-call:{mode}"));
        if !self.cache.contains_key(&key) {
            let target = self.rust_target(&owner, mode)?;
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

    fn rust_target(&self, owner: &str, mode: u32) -> anyhow::Result<Option<String>> {
        let Some(owner) = self.rust_reexport_owner(owner)? else {
            return Ok(None);
        };
        if mode == ref_flags::RUST_CONSTRUCTED {
            let constructors = self.rust_impls(&owner, "new")?;
            if !matches!(constructors.as_slice(), [new] if new.flags & ref_flags::RUST_CONSTRUCTED != 0)
            {
                return Ok(None);
            }
        }
        let implementations = self.rust_impls(&owner, self.name)?;
        match implementations.as_slice() {
            [only] => return Ok(only.enclosing.clone()),
            [] if mode == ref_flags::RUST_SCOPED_CALL => {}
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

    fn rust_reexport_owner(&self, initial: &str) -> anyhow::Result<Option<String>> {
        let mut owner = initial.to_owned();
        for _ in 0..8 {
            let name = owner.rsplit([':', '/']).next().unwrap_or("");
            let rows = self
                .store
                .references_named(&format!("{}{name}", ref_flags::RUST_REEXPORT_PREFIX))?;
            let mut destinations = rows.iter().filter_map(|(file, row)| {
                (owner_key(file, row.specifier.as_deref()?).as_deref() == Some(owner.as_str()))
                    .then(|| owner_key(file, row.qualifier.as_deref()?))
                    .flatten()
            });
            let Some(destination) = destinations.next() else {
                return Ok(Some(owner));
            };
            if destinations.any(|other| other != destination) || destination == owner {
                return Ok(None);
            }
            owner = destination;
        }
        Ok(None)
    }

    fn rust_impls(&self, owner: &str, name: &str) -> anyhow::Result<Vec<StoredReference>> {
        let rows = self
            .store
            .references_named(&format!("{}{name}", ref_flags::RUST_IMPL_PREFIX))?;
        Ok(rows
            .into_iter()
            .filter_map(|(file, row)| {
                (row.enclosing.is_some()
                    && owner_key(&file, row.qualifier.as_deref()?).as_deref() == Some(owner))
                .then_some(row)
            })
            .collect())
    }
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
