use super::*;

fn rows(path: &str, source: &str) -> Vec<StoredReference> {
    let registry = crate::builtin_registry();
    let language = registry
        .get(registry.identify_path(std::path::Path::new(path)))
        .unwrap();
    let symbols = language.extract_symbols(path, source).unwrap();
    extract(
        language,
        source,
        &symbols,
        &language.extract_imports(source),
    )
}

fn named<'a>(rows: &'a [StoredReference], name: &str) -> Vec<&'a StoredReference> {
    rows.iter().filter(|row| row.name == name).collect()
}

#[test]
fn comments_strings_and_definitions_are_not_records() {
    let source =
        "# target()\ndef target():\n    return 'target'\n\ndef run():\n    return target()\n";
    let found = rows("m.py", source);
    let hits = named(&found, "target");
    assert_eq!(hits.len(), 1, "{found:?}");
    assert_eq!((hits[0].line, hits[0].column), (6, 12));
    assert_eq!(hits[0].flags & ref_flags::CALL, ref_flags::CALL);
    assert_eq!(hits[0].enclosing.as_deref(), Some("m.py::run#function"));
}

#[test]
fn local_bindings_shadow_module_names() {
    let source = "def helper():\n    pass\n\ndef run(helper):\n    return helper\n\ndef other():\n    helper = 1\n    return helper\n\ndef caller():\n    return helper()\n";
    let found = rows("m.py", source);
    let lines: Vec<u32> = named(&found, "helper").iter().map(|row| row.line).collect();
    assert_eq!(lines, vec![12]);
}

#[test]
fn aliased_imports_carry_the_original_name_and_specifier() {
    let source = "from .models import Widget as W\nimport pkg.util as u\n\ndef run():\n    W()\n    u.helper()\n";
    let found = rows("m.py", source);
    let widget = named(&found, "Widget");
    assert_eq!(widget.len(), 2, "{found:?}");
    assert!(
        widget
            .iter()
            .all(|row| row.specifier.as_deref() == Some(".models"))
    );
    assert_eq!(widget[0].flags & ref_flags::IMPORT, ref_flags::IMPORT);
    assert!(named(&found, "W").is_empty());
    let helper = named(&found, "helper");
    assert_eq!(helper[0].specifier.as_deref(), Some("pkg.util"));
    assert_eq!(helper[0].flags & ref_flags::MEMBER, ref_flags::MEMBER);
}

#[test]
fn receivers_are_recorded() {
    let source = "class A:\n    def get(self):\n        return self.get()\n\ndef run(obj):\n    return obj.get()\n";
    let found = rows("m.py", source);
    let get = named(&found, "get");
    assert_eq!(get.len(), 2);
    assert_eq!(
        get[0].flags & ref_flags::SELF_RECEIVER,
        ref_flags::SELF_RECEIVER
    );
    assert_eq!(get[0].enclosing.as_deref(), Some("m.py::A.get#method"));
    assert_eq!(get[1].qualifier.as_deref(), Some("obj"));
    assert_eq!(get[1].flags & ref_flags::SELF_RECEIVER, 0);
}

#[test]
fn rust_paths_uses_and_patterns() {
    let source = "use crate::shapes::Circle as Round;\nfn area(r: Round) -> f64 { let Round { radius } = r; Self::helper(radius); radius }\n// Round\n";
    let found = rows("src/lib.rs", source);
    let circle = named(&found, "Circle");
    assert_eq!(circle.len(), 3, "{found:?}");
    assert!(
        circle
            .iter()
            .all(|row| row.specifier.as_deref() == Some("crate::shapes"))
    );
    assert!(named(&found, "radius").is_empty(), "{found:?}");
    let helper = named(&found, "helper");
    assert_eq!(helper[0].qualifier.as_deref(), Some("Self"));
    assert_eq!(helper[0].flags & ref_flags::CALL, ref_flags::CALL);
}

#[test]
fn files_without_grammar_are_lexical() {
    let found = lexical("alpha beta alpha\nx gamma");
    let names: Vec<_> = found
        .iter()
        .map(|row| (row.name.as_str(), row.line))
        .collect();
    assert_eq!(names, vec![("alpha", 1), ("beta", 1), ("gamma", 2)]);
    assert!(found.iter().all(|row| row.flags == ref_flags::LEXICAL));
}

#[test]
fn constructed_locals_qualify_their_member_calls() {
    let source = "from t import Template

def run():
    t = Template('x')
    t.render()
    Template('y').render()
    t = make()
    t.render()
";
    let found = rows("m.py", source);
    let qualifiers: Vec<_> = named(&found, "render")
        .iter()
        .map(|row| (row.line, row.qualifier.as_deref()))
        .collect();
    assert_eq!(
        qualifiers,
        vec![(5, Some("Template")), (6, Some("Template")), (8, Some("t"))]
    );
    let rust = rows(
        "m.rs",
        "fn run() {\n    let m = Matcher::new();\n    m.find();\n}\n",
    );
    assert_eq!(
        named(&rust, "find")[0].qualifier.as_deref(),
        Some("self::Matcher")
    );
}

#[test]
fn star_imports_are_recorded() {
    let found = rows(
        "pkg/__init__.py",
        "from .fields import *
from .other import Thing
",
    );
    let stars = named(&found, "*");
    assert_eq!(stars.len(), 1, "{found:?}");
    assert_eq!(stars[0].specifier.as_deref(), Some(".fields"));
    assert_eq!(stars[0].flags, ref_flags::IMPORT);
}

#[test]
fn rust_enum_paths_and_return_types_are_plain_references() {
    let src = "use crate::p::Candidate;\nfn f() -> Candidate {\n    match g() {\n        Candidate::Match(m) => m,\n    }\n}\n";
    let found = rows("m.rs", src);
    let candidate: Vec<_> = named(&found, "Candidate")
        .iter()
        .map(|row| (row.line, row.qualifier.clone()))
        .collect();
    assert_eq!(
        candidate,
        vec![(1, None), (2, None), (4, None)],
        "{found:?}"
    );
    assert!(
        found.iter().all(|row| !row.name.contains("::")),
        "{found:?}"
    );
}

#[test]
fn rust_field_reads_are_flagged() {
    let found = rows(
        "m.rs",
        "fn f(s: &S) {\n    s.set.len();\n    s.set(1);\n}\n",
    );
    let set: Vec<_> = named(&found, "set")
        .iter()
        .map(|row| (row.line, row.flags & (ref_flags::FIELD | ref_flags::CALL)))
        .collect();
    assert_eq!(set, vec![(2, ref_flags::FIELD), (3, ref_flags::CALL)]);
}

#[test]
fn go_receivers_take_their_declared_types() {
    let source = "package p\n\nfunc make() *Set { return nil }\n\nfunc (f *FlagSet) Run(g *Other) {\n\tf.Parse()\n\tg.Parse()\n\tvar v Value\n\tv.Parse()\n\tl := &List{}\n\tl.Parse()\n\ts, err := make(), 1\n\ts.Parse()\n\tn := pkg.NewTree(1)\n\tn.Parse()\n\t_ = err\n}\n";
    let found = rows("m.go", source);
    let qualifiers: Vec<_> = named(&found, "Parse")
        .iter()
        .map(|row| (row.line, row.qualifier.as_deref().unwrap_or("")))
        .collect();
    assert_eq!(
        qualifiers,
        vec![
            (6, "FlagSet"),
            (7, "Other"),
            (9, "Value"),
            (11, "List"),
            (13, "make()"),
            (15, ""),
        ]
    );
}

#[test]
fn python_parameters_keep_their_declared_receiver_types() {
    let found = rows(
        "pkg/user.py",
        "from .model import Widget as W\n\ndef use(plain: W, default: W = None, unknown: list[W] = None):\n    plain.run()\n    default.run()\n    unknown.run()\n    plain = None\n    plain.run()\n",
    );
    let hits = named(&found, "run");
    assert_eq!(hits.len(), 4, "{found:?}");
    for row in &hits[..2] {
        assert_eq!(row.qualifier.as_deref(), Some("Widget"));
        assert_eq!(row.specifier.as_deref(), Some(".model"));
    }
    assert_eq!(hits[2].qualifier.as_deref(), Some("unknown"));
    assert_eq!(hits[3].qualifier.as_deref(), Some("plain"));
}

#[test]
fn python_private_constructor_qualifies_the_receiver() {
    let found = rows(
        "pkg/client.py",
        "from .model import _Template\ndef run():\n    value = _Template()\n    value.render()\n",
    );
    let hit = named(&found, "render")[0];
    assert_eq!(hit.qualifier.as_deref(), Some("_Template"));
    assert_eq!(hit.specifier.as_deref(), Some(".model"));
}

#[test]
fn result_types_come_from_signatures() {
    assert_eq!(
        result_type("func NewFlagSet(name string) *FlagSet {"),
        Some("FlagSet")
    );
    assert_eq!(result_type("def build(x) -> Tree:"), Some("Tree"));
    assert_eq!(result_type("func pair() (*T, error) {"), None);
    assert_eq!(result_type("func list() []T {"), None);
    assert_eq!(result_type("func one() *T { return g() }"), Some("T"));
}

#[test]
fn member_calls_through_aliased_python_constructors_keep_the_import_target() {
    let found = rows(
        "pkg/shadow.py",
        "from pkg.a import Alpha as Beta\n\ndef invoke():\n    Beta().run()\n    instance = Beta()\n    instance.run()\n",
    );
    let hits = named(&found, "run");
    assert_eq!(hits.len(), 2, "{found:?}");
    assert!(
        hits.iter()
            .all(|hit| hit.qualifier.as_deref() == Some("Alpha")
                && hit.specifier.as_deref() == Some("pkg.a")),
        "{found:?}"
    );
}

#[test]
fn c_function_declarators_are_not_uses() {
    let found = rows(
        "example.c",
        "#define API(type) type\nAPI(int) api_target(void) { return 1; }\nint caller(void) { return api_target(); }\n",
    );
    let hits = named(&found, "api_target");
    assert_eq!(hits.len(), 1, "{found:?}");
    assert_eq!(hits[0].line, 3);
}

#[test]
fn rust_scoped_call_matches_parametric_inherent_owner() {
    let found = rows(
        "src/collections/mod.rs",
        r#"
struct DrainGuard<'a, T, C>(&'a mut C, Vec<T>);
impl<'a, T, C> DrainGuard<'a, T, C>
where C: Default + From<Vec<T>>, Vec<T>: From<C>,
{
    fn new(collection: &'a mut C) -> Self { Self(collection, Vec::new()) }
}
mod binary_heap {
    fn drain(heap: &mut std::collections::BinaryHeap<u8>) {
        super::DrainGuard::new(heap);
    }
}
struct Other<T>(T);
impl Other<u8> {
    fn new() -> Self { Self(0) }
}
impl<'a, T> DrainGuard<'a, T, T> {
    fn repeated() {}
}
"#,
    );
    let declarations = named(&found, &format!("{}new", ref_flags::RUST_IMPL_PREFIX));
    let [declaration] = declarations.as_slice() else {
        panic!("expected one parametric constructor: {declarations:?}");
    };
    assert_eq!(declaration.qualifier.as_deref(), Some("self::DrainGuard"));
    assert_ne!(declaration.flags & ref_flags::RUST_CONSTRUCTED, 0);
    assert!(named(&found, &format!("{}repeated", ref_flags::RUST_IMPL_PREFIX)).is_empty());
    let calls = named(&found, "new");
    assert!(calls.iter().any(|row| {
        row.flags & ref_flags::RUST_SCOPED_CALL != 0
            && row.qualifier.as_deref() == Some("self::DrainGuard")
    }));
}
