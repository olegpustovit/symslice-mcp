//! Builtin tree-sitter grammar + query-pack lookup helpers.
//!
//! Each `GrammarSpec` lives inside its language's module
//! (`src/languages/<lang>/mod.rs`); this module just aggregates them for
//! name-keyed lookup and lists the query packs exposed by the catalog.

use std::sync::OnceLock;

use tree_sitter::Language;

use crate::builtin_registry;
use crate::languages;
use crate::manifest::GrammarSpec;

pub type BuiltinQueryPackRow = (
    &'static str,
    &'static str,
    Option<&'static str>,
    Option<&'static str>,
);

const fn pack(id: &'static str, grammar: &GrammarSpec) -> BuiltinQueryPackRow {
    (id, grammar.tags_scm, grammar.injections_scm, None)
}

// Keep this sorted by pack ID for a stable extractor version stamp.
pub const BUILTIN_QUERY_PACKS: &[BuiltinQueryPackRow] = &[
    pack("bash", &languages::bash::GRAMMAR),
    pack("cpp", &languages::cpp::GRAMMAR),
    pack("csharp", &languages::csharp::GRAMMAR),
    pack("css", &languages::css::GRAMMAR),
    pack("dart", &languages::dart::GRAMMAR),
    pack("ejs", &languages::ejs::GRAMMAR),
    pack("elixir", &languages::elixir::GRAMMAR),
    pack("erlang", &languages::erlang::GRAMMAR),
    pack("fortran", &languages::fortran::GRAMMAR),
    pack("gleam", &languages::gleam::GRAMMAR),
    pack("go", &languages::go::GRAMMAR),
    pack("java", &languages::java::GRAMMAR),
    pack("javascript", &languages::javascript::GRAMMAR),
    pack("json", &languages::json::GRAMMAR),
    pack("kotlin", &languages::kotlin::GRAMMAR),
    pack("lua", &languages::lua::GRAMMAR),
    pack("luau", &languages::luau::GRAMMAR),
    pack("nix", &languages::nix::GRAMMAR),
    pack("ocaml", &languages::ocaml::GRAMMAR),
    pack("perl", &languages::perl::GRAMMAR),
    pack("php", &languages::php::GRAMMAR),
    pack("python", &languages::python::GRAMMAR),
    pack("ruby", &languages::ruby::GRAMMAR),
    pack("rust", &languages::rust::GRAMMAR),
    pack("scss", &languages::scss::GRAMMAR),
    pack("sql", &languages::sql::GRAMMAR),
    pack("swift", &languages::swift::GRAMMAR),
    pack("tsx", &languages::tsx::GRAMMAR),
    pack("typescript", &languages::typescript::GRAMMAR),
    pack("xml", &languages::xml::GRAMMAR),
    pack("yaml", &languages::yaml::GRAMMAR),
];

/// Content-addressed stamp over the built-in query pack payload plus the
/// crate version.
pub fn builtin_extractor_version_stamp() -> &'static str {
    static STAMP: OnceLock<String> = OnceLock::new();
    STAMP
        .get_or_init(|| {
            let mut hasher = blake3::Hasher::new();
            hasher.update(b"import-resolution-quality-v1\0");
            hasher.update(env!("CARGO_PKG_VERSION").as_bytes());
            hasher.update(b"\0");
            for (pack_id, query, injections, metadata) in BUILTIN_QUERY_PACKS {
                hasher.update(pack_id.as_bytes());
                hasher.update(b"\0");
                hasher.update(query.as_bytes());
                hasher.update(b"\0");
                hasher.update(injections.unwrap_or("").as_bytes());
                hasher.update(b"\0");
                hasher.update(metadata.unwrap_or("").as_bytes());
                hasher.update(b"\0");
            }
            hasher.finalize().to_hex().to_string()
        })
        .as_str()
}

/// Embedded query packs in pack ID order.
pub fn builtin_query_packs() -> &'static [BuiltinQueryPackRow] {
    BUILTIN_QUERY_PACKS
}

/// Resolve a compiled tree-sitter `Language` by grammar name.
pub fn builtin_grammar(name: &str) -> Option<Language> {
    builtin_grammar_spec(name).map(|spec| (spec.loader)())
}

/// Resolve the static `GrammarSpec` for a builtin grammar name. Used when
/// workspace-level query packs need to reuse a builtin loader.
pub fn builtin_grammar_spec(name: &str) -> Option<&'static GrammarSpec> {
    builtin_registry()
        .all()
        .filter_map(|lang| lang.grammar_spec())
        .find(|spec| spec.grammar_name == name)
}

/// Iterate every registered builtin `GrammarSpec`.
pub fn builtin_grammars() -> Vec<&'static GrammarSpec> {
    builtin_registry()
        .all()
        .filter_map(|lang| lang.grammar_spec())
        .collect()
}
