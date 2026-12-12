use super::{
    FxHashMap, FxHashSet, NamedSymbol, Quality, Resolver, StoredReference, Verdict, container,
    last_segment, ref_flags, submodules,
};

const MAX_CLASS_DEPTH: usize = 24;
const MAX_EXPORT_MODULES: usize = 32;

#[derive(Default)]
pub(super) struct PythonClasses {
    bindings: FxHashMap<(String, String, Option<String>), Option<PythonClass>>,
    orders: FxHashMap<String, MethodOrder>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct PythonClass {
    id: String,
    file: String,
    name: String,
}

impl From<&NamedSymbol> for PythonClass {
    fn from(symbol: &NamedSymbol) -> Self {
        Self {
            id: symbol.id.clone(),
            file: symbol.file_path.clone(),
            name: symbol.qualified_name.clone(),
        }
    }
}

#[derive(Clone)]
struct MethodOrder {
    classes: Vec<PythonClass>,
    complete: bool,
}

impl Resolver<'_> {
    pub(super) fn python_overrides(&mut self) -> anyhow::Result<Vec<usize>> {
        let mut overrides = Vec::new();
        if !self.targets.iter().any(|&i| {
            self.definitions[i].kind == "method"
                && symslice_language_support::language_id_for_path(&self.definitions[i].file_path)
                    .as_str()
                    == "python"
        }) {
            return Ok(overrides);
        }
        for (index, definition) in self.definitions.iter().enumerate() {
            crate::rpc::check_cancelled()?;
            if definition.kind != "method"
                || symslice_language_support::language_id_for_path(&definition.file_path).as_str()
                    != "python"
            {
                continue;
            }
            let owner = container(&definition.qualified_name);
            let Some(class) = self.python_class(&definition.file_path, owner, None)? else {
                continue;
            };
            let order = self.python_order(&class, &mut Vec::new())?;
            if order.classes.iter().skip(1).any(|base| {
                self.targets.iter().any(|&target| {
                    let target = &self.definitions[target];
                    target.file_path == base.file && container(&target.qualified_name) == base.name
                })
            }) {
                overrides.push(index);
            }
        }
        Ok(overrides)
    }

    pub(super) fn classify_python(
        &mut self,
        file: &str,
        row: &StoredReference,
    ) -> anyhow::Result<Verdict> {
        let ambiguous = Some((Quality::Ambiguous, None));
        let Some(name) = row.qualifier.as_deref() else {
            return Ok(ambiguous);
        };
        if row.flags & ref_flags::PYTHON_UNION != 0 {
            return self.classify_python_union(file, name);
        }
        let Some(class) = self.python_class(file, name, row.specifier.as_deref())? else {
            return Ok(ambiguous);
        };
        let order = self.python_order(&class, &mut Vec::new())?;
        let skip = usize::from(row.flags & ref_flags::PYTHON_SUPER != 0);
        for class in order.classes.iter().skip(skip) {
            let mut candidates = self.definitions.iter().enumerate().filter(|(_, def)| {
                def.file_path == class.file && container(&def.qualified_name) == class.name
            });
            if let Some((index, _)) = candidates.next() {
                if candidates.next().is_some() {
                    return Ok(ambiguous);
                }
                return Ok(self
                    .targets
                    .iter()
                    .position(|&t| t == index)
                    .map(|t| (Quality::Resolved, Some(t))));
            }
        }
        Ok((!order.complete).then_some((Quality::Ambiguous, None)))
    }

    fn classify_python_union(&mut self, file: &str, classes: &str) -> anyhow::Result<Verdict> {
        let ambiguous = Some((Quality::Ambiguous, None));
        let mut common = None;
        for encoded in classes.split(';') {
            let Some((name, module)) = encoded.split_once('|') else {
                return Ok(ambiguous);
            };
            let Some(class) =
                self.python_class(file, name, (!module.is_empty()).then_some(module))?
            else {
                return Ok(ambiguous);
            };
            let order = self.python_order(&class, &mut Vec::new())?;
            let mut found = None;
            for (depth, base) in order.classes.iter().enumerate() {
                let mut candidates = self.definitions.iter().enumerate().filter(|(_, def)| {
                    def.file_path == base.file && container(&def.qualified_name) == base.name
                });
                if let Some((index, _)) = candidates.next() {
                    if depth == 0 || candidates.next().is_some() {
                        return Ok(ambiguous);
                    }
                    found = Some(index);
                    break;
                }
            }
            let Some(index) = found else {
                return Ok(ambiguous);
            };
            if common
                .replace(index)
                .is_some_and(|previous| previous != index)
            {
                return Ok(ambiguous);
            }
        }
        Ok(common
            .and_then(|index| self.targets.iter().position(|&target| target == index))
            .map(|target| (Quality::Resolved, Some(target))))
    }

    fn python_class(
        &mut self,
        file: &str,
        name: &str,
        specifier: Option<&str>,
    ) -> anyhow::Result<Option<PythonClass>> {
        let key = (
            file.to_owned(),
            name.to_owned(),
            specifier.map(str::to_owned),
        );
        if let Some(class) = self.python.bindings.get(&key) {
            return Ok(class.clone());
        }
        let class = self.find_python_class(file, name, specifier)?;
        self.python.bindings.insert(key, class.clone());
        Ok(class)
    }

    fn find_python_class(
        &mut self,
        file: &str,
        name: &str,
        specifier: Option<&str>,
    ) -> anyhow::Result<Option<PythonClass>> {
        if name == "?" {
            return Ok(None);
        }
        let Some(specifier) = specifier else {
            let definitions = self.store.symbols_named(last_segment(name))?;
            return Ok(unique_class(&definitions, file, name));
        };
        let Some(module) = self.import_target(file, specifier)? else {
            return Ok(None);
        };
        if let Some((submodule, class)) = name.split_once("::") {
            let paths = submodules(&module, submodule);
            let mut found = None;
            for path in &paths {
                if self.store.file_exists(path)? && found.replace(path).is_some() {
                    return Ok(None);
                }
            }
            return match found {
                Some(module) => self.exported_python_class(module, class),
                None => Ok(None),
            };
        }
        self.exported_python_class(&module, name)
    }

    fn exported_python_class(
        &mut self,
        module: &str,
        name: &str,
    ) -> anyhow::Result<Option<PythonClass>> {
        let definitions = self.store.symbols_named(last_segment(name))?;
        if let Some(class) = unique_class(&definitions, module, name) {
            return Ok(Some(class));
        }
        let imports = self.store.imports_named(name)?;
        let stars = self.store.imports_named("*")?;
        let mut pending = vec![module.to_owned()];
        let mut visited = FxHashSet::default();
        let mut found = None;
        while let Some(file) = pending.pop() {
            if !visited.insert(file.clone()) {
                continue;
            }
            if visited.len() > MAX_EXPORT_MODULES {
                return Ok(None);
            }
            let edges = imports
                .iter()
                .filter(|(source, r)| source == &file && r.enclosing.is_none());
            for (_, row) in edges.chain(
                stars
                    .iter()
                    .filter(|(source, r)| source == &file && r.enclosing.is_none()),
            ) {
                let Some(specifier) = row.specifier.as_deref() else {
                    continue;
                };
                let Some(target) = self.import_target(&file, specifier)? else {
                    return Ok(None);
                };
                pending.push(target);
            }
            if let Some(class) = unique_class(&definitions, &file, name) {
                if found.is_some() {
                    return Ok(None);
                }
                found = Some(class);
            }
        }
        Ok(found)
    }

    fn python_order(
        &mut self,
        class: &PythonClass,
        path: &mut Vec<String>,
    ) -> anyhow::Result<MethodOrder> {
        if let Some(order) = self.python.orders.get(&class.id) {
            return Ok(order.clone());
        }
        let mut order = MethodOrder {
            classes: vec![class.clone()],
            complete: false,
        };
        if path.len() == MAX_CLASS_DEPTH || path.contains(&class.id) {
            order.classes.clear();
            return Ok(order);
        }
        path.push(class.id.clone());
        let rows = self.store.references_named(&format!(
            "{}{}",
            ref_flags::PYTHON_BASES,
            last_segment(&class.name)
        ))?;
        let mut bases = Vec::new();
        for (file, row) in rows
            .iter()
            .filter(|(_, row)| row.enclosing.as_deref() == Some(&class.id))
        {
            if let Some(name) = row.qualifier.as_deref() {
                bases.push(self.python_class(file, name, row.specifier.as_deref())?);
            } else {
                order.complete = true;
            }
        }
        self.extend_python_order(&mut order, bases, path)?;
        path.pop();
        self.python.orders.insert(class.id.clone(), order.clone());
        Ok(order)
    }

    fn extend_python_order(
        &mut self,
        order: &mut MethodOrder,
        bases: Vec<Option<PythonClass>>,
        path: &mut Vec<String>,
    ) -> anyhow::Result<()> {
        let [Some(first), rest @ ..] = bases.as_slice() else {
            return Ok(());
        };
        let first = self.python_order(first, path)?;
        if rest.is_empty() {
            order.classes.extend(first.classes);
            order.complete = first.complete;
            return Ok(());
        }
        let mut parents = vec![first];
        for base in rest {
            let Some(base) = base else { break };
            parents.push(self.python_order(base, path)?);
        }
        if parents.len() != bases.len() || parents.iter().any(|parent| !parent.complete) {
            order.classes.extend(parents[0].classes.first().cloned());
            return Ok(());
        }
        let direct: Vec<_> = bases.iter().flatten().cloned().collect();
        let mut sequences: Vec<_> = parents
            .iter()
            .map(|parent| parent.classes.as_slice())
            .collect();
        sequences.push(&direct);
        if let Some(merged) = c3_merge(sequences) {
            order.classes.extend(merged);
            order.complete = true;
        }
        Ok(())
    }
}

fn unique_class(definitions: &[NamedSymbol], file: &str, name: &str) -> Option<PythonClass> {
    let mut same = definitions.iter().filter(|symbol| {
        symbol.kind == "class" && symbol.file_path == file && symbol.qualified_name == name
    });
    let class = same.next()?;
    same.next().is_none().then(|| class.into())
}

fn c3_merge(mut sequences: Vec<&[PythonClass]>) -> Option<Vec<PythonClass>> {
    let mut order = Vec::new();
    while sequences.iter().any(|seq| !seq.is_empty()) {
        let next = sequences
            .iter()
            .filter_map(|seq| seq.first())
            .find(|head| {
                !sequences
                    .iter()
                    .any(|seq| seq.get(1..).is_some_and(|tail| tail.contains(head)))
            })?;
        order.push(next.clone());
        for seq in &mut sequences {
            if seq.first() == Some(next) {
                *seq = &seq[1..];
            }
        }
    }
    Some(order)
}
