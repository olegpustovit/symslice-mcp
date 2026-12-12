use super::language_id::LanguageId;
use super::symbols::{ExtractionTier, FactQuality, SymbolKind};

#[derive(Debug, Clone)]
pub struct StoredSymbol {
    pub id: String,
    pub extraction_tier: ExtractionTier,
    pub language: LanguageId,
    pub file_path: String,
    pub qualified_name: String,
    pub name: String,
    pub kind: SymbolKind,
    pub signature: String,
    pub summary: String,
    pub start_line: u32,
    pub end_line: u32,
    pub start_byte: usize,
    pub end_byte: usize,
    pub source_hash: String,
    pub source_text: String,
    pub file_size_bytes: u64,
}

impl StoredSymbol {
    #[must_use]
    pub fn fact_quality(&self) -> FactQuality {
        self.extraction_tier.fact_quality()
    }
}

#[derive(Debug, Clone)]
pub struct FileFingerprint {
    pub file_path: String,
    pub language: LanguageId,
    pub size_bytes: u64,
    pub modified_ns: u64,
    pub content_hash: String,
}

#[derive(Debug, Clone)]
pub struct IndexedFileUpdate {
    pub file_path: String,
    pub language: LanguageId,
    pub size_bytes: u64,
    pub modified_ns: u64,
    pub content_hash: String,
    pub symbols: Vec<StoredSymbol>,
}

/// One identifier occurrence that may name an indexed symbol. Records depend
/// only on their own file; candidate targets are resolved when queried.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoredReference {
    /// Referenced name; for an aliased import, the original name.
    pub name: String,
    pub line: u32,
    /// 1-based byte column.
    pub column: u32,
    /// Stable id of the innermost enclosing symbol.
    pub enclosing: Option<String>,
    /// Receiver or path before `.` / `::`, e.g. `self`, `models`, `Foo`.
    pub qualifier: Option<String>,
    /// Import specifier the name (or its qualifier) is bound through.
    pub specifier: Option<String>,
    /// [`ref_flags`] bits.
    pub flags: u32,
}

/// Bits of [`StoredReference::flags`].
pub mod ref_flags {
    /// The name is the callee of a call or macro invocation.
    pub const CALL: u32 = 1;
    /// The name follows a receiver or path (`x.name`, `Path::name`).
    pub const MEMBER: u32 = 2;
    /// The name appears inside an import or use statement.
    pub const IMPORT: u32 = 4;
    /// Text or error-recovery evidence, not grammar identifier syntax.
    pub const LEXICAL: u32 = 8;
    /// The receiver is `self`, `this`, `cls` or `Self`.
    pub const SELF_RECEIVER: u32 = 16;
    /// A field read (Rust `a.b` not called): never a function or method.
    pub const FIELD: u32 = 32;
    /// Receiver type explicitly declared through a named import.
    pub const IMPORTED_TYPE: u32 = 64;
    /// An unqualified call in a language with directory-scoped packages.
    pub const PACKAGE_CALL: u32 = 128;
    /// Member access on a Python receiver with class evidence.
    pub const PYTHON_RECEIVER: u32 = 256;
    /// Zero-argument super() in an indexed Python method.
    pub const PYTHON_SUPER: u32 = 512;
    /// Prefix of internal Python records holding a class's ordered bases.
    pub const PYTHON_BASES: &str = "@python-bases:";
    /// Internal record for a Go file's package declaration.
    pub const GO_PACKAGE_RECORD: &str = "@go-package";
    /// Rust member call requiring evidence of its receiver owner.
    pub const RUST_CALL: u32 = 1024;
    /// Rust path-qualified call, which can also name a module function.
    pub const RUST_SCOPED_CALL: u32 = 2048;
    /// A receiver constructed with `Type::new` or an impl record proving its return type.
    pub const RUST_CONSTRUCTED: u32 = 4096;
    /// A Go selector with receiver type evidence or an unresolved value operand.
    pub const GO_RECEIVER: u32 = 8192;
    /// A Rust trait implementation method links to the indexed trait declaration.
    pub const RUST_TRAIT_LINK: u32 = 16384;
    /// A Rust module alias visible in its defining module and descendants.
    pub const RUST_PRIVATE_ALIAS: u32 = 32768;
    /// Go selector operand bound by a parameter declaration.
    pub const GO_PARAM: u32 = 65536;
    /// Go selector operand bound by a local declaration.
    pub const GO_LOCAL: u32 = 131072;
    /// Go selector whose operand is an imported package binding.
    pub const GO_PACKAGE_MEMBER: u32 = 262144;
    /// Python receiver can be any of the listed classes in a literal loop.
    pub const PYTHON_UNION: u32 = 524288;
    /// Internal evidence records identifying the owner of indexed impl functions.
    pub const RUST_IMPL_PREFIX: &str = "@rust-impl:";
    /// Internal evidence records for explicit Rust public use bindings.
    pub const RUST_REEXPORT_PREFIX: &str = "@rust-reexport:";
}

/// Give symbols that repeat an earlier symbol's id in the same file a `~n`
/// suffix before `#kind`, in source order; the first keeps its id. Rust
/// `impl Slim<V, 1>` and `impl Slim<V, 2>` both define `Slim.find_one`;
/// without this the second was dropped at storage time.
pub fn disambiguate_ids(symbols: &mut [StoredSymbol]) {
    let mut order: Vec<usize> = (0..symbols.len()).collect();
    order.sort_by_key(|&index| (symbols[index].start_byte, symbols[index].end_byte));
    let mut seen: std::collections::HashMap<String, u32> = std::collections::HashMap::new();
    for index in order {
        let symbol = &mut symbols[index];
        let count = seen.entry(symbol.id.clone()).or_insert(0);
        *count += 1;
        if *count > 1
            && let Some((head, kind)) = symbol.id.rsplit_once('#')
        {
            symbol.id = format!("{head}~{count}#{kind}");
        }
    }
}
