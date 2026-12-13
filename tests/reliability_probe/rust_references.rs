use super::{build_env_from, owned, reference_rows};
use serde_json::json;

#[test]
fn rust_cfg_definitions_reexports_and_nominal_receivers_are_bound() {
    let env = build_env_from(
        false,
        &[
            (
                "src/lib.rs",
                "mod values;\npub use self::values::*;\npub fn use_values() { crate::open().read(); }\n",
            ),
            (
                "src/values.rs",
                "cfg_values! {\n    pub struct Reader;\n    impl Reader {\n        pub fn read(&self) {}\n    }\n    pub fn open() -> Reader { Reader }\n    struct Wrapper { inner: Reader }\n    impl Wrapper {\n        fn test(&self) { self.inner.read(); }\n    }\n}\n",
            ),
        ],
    );
    let free = env
        .call("references", json!({"ref":"src/values.rs:6"}))
        .unwrap();
    assert!(
        reference_rows(&free, "files").contains(&("src/lib.rs".to_owned(), 3)),
        "{free}"
    );
    let method = env
        .call("references", json!({"ref":"src/values.rs:4"}))
        .unwrap();
    assert_eq!(
        reference_rows(&method, "files"),
        owned(&[("src/lib.rs", 3), ("src/values.rs", 9)]),
        "{method}"
    );
}

#[test]
fn rust_children_can_refer_to_a_private_parent_alias() {
    let env = build_env_from(
        false,
        &[
            (
                "src/parent/mod.rs",
                r#"mod inner {
    pub(super) struct Owner;
    impl Owner { pub(super) fn build() -> Self { Self } }
}
use self::inner::Owner;
pub mod child;
"#,
            ),
            (
                "src/parent/child.rs",
                "fn build() { super::Owner::build(); }\n",
            ),
            (
                "src/outside.rs",
                "fn outside() { crate::parent::Owner::build(); }\n",
            ),
        ],
    );
    let response = env
        .call(
            "references",
            json!({"kind":"symbol", "ref":"src/parent/mod.rs::inner.Owner.build#function"}),
        )
        .unwrap();
    assert_eq!(
        reference_rows(&response, "files"),
        owned(&[("src/parent/child.rs", 1)]),
        "{response}"
    );
}

#[test]
fn rust_impl_links_use_the_declared_trait_without_claiming_a_call() {
    let env = build_env_from(
        false,
        &[
            ("src/traits.rs", "pub trait Probe { fn check(&self) {} }\n"),
            ("src/other.rs", "pub trait Probe { fn check(&self) {} }\n"),
            (
                "src/implementation.rs",
                r#"use crate::traits::*;
struct Item;
impl Probe for Item { fn check(&self) {} }
impl crate::other::Probe for Item { fn check(&self) {} }
"#,
            ),
            (
                "src/local.rs",
                r#"use crate::traits::*;
trait Probe { fn check(&self); }
struct Item;
impl Probe for Item { fn check(&self) {} }
"#,
            ),
            (
                "src/ambiguous.rs",
                r#"use crate::{traits::*, other::*};
struct Item;
impl Probe for Item { fn check(&self) {} }
"#,
            ),
        ],
    );
    let response = env
        .call(
            "references",
            json!({"kind":"symbol", "ref":"src/traits.rs::Probe.check#function"}),
        )
        .unwrap();
    assert!(reference_rows(&response, "files").is_empty(), "{response}");
    assert_eq!(
        response["data"]["overrides"],
        json!({
            "src/implementation.rs": [[3, 26, "def", "check", "implements Probe"]]
        }),
        "{response}"
    );
}

#[test]
fn rust_receivers_resolve_to_the_indexed_impl() {
    let env = build_env_from(
        false,
        &[
            (
                "src/shape.rs",
                "pub struct Size {}
impl Size {
    pub fn new() -> Self { Self {} }
    pub fn measure(&self) {}
}
",
            ),
            (
                "src/other.rs",
                "pub struct Size {}
impl Size {
    pub fn measure(&self) {}
}
pub fn measure() {}
",
            ),
            (
                "src/re_exports.rs",
                "pub use crate::{other::Size as OtherSize, shape::{Size as PublicSize}};",
            ),
            (
                "src/callers.rs",
                concat!(
                    "use crate::shape::{Size as Alias};
",
                    "use crate::other;
",
                    "fn caller(x: &Alias) {
",
                    "    Alias::measure(x);
",
                    "    x.measure();
",
                    "    let x = Alias::new();
",
                    "    x.measure();
",
                    "    let y = &crate::shape::Size {};
",
                    "    y.measure();
",
                    "    { let x = other::Size {}; x.measure(); }
",
                    "    x.measure();
",
                    "    let x = other::Size {};
",
                    "    x.measure();
",
                    "    other::measure();
",
                    "    unknown().measure();\n",
                    "    crate::re_exports::PublicSize::measure(&Alias::new());\n",
                    "}
",
                    "fn measure(value: &Alias) { value.measure(); }\n",
                ),
            ),
        ],
    );
    let shape = env
        .call(
            "references",
            json!({"kind":"symbol", "ref":"src/shape.rs::Size.measure#function"}),
        )
        .unwrap();
    assert_eq!(
        reference_rows(&shape, "files"),
        owned(&[
            ("src/callers.rs", 4),
            ("src/callers.rs", 5),
            ("src/callers.rs", 7),
            ("src/callers.rs", 9),
            ("src/callers.rs", 11),
            ("src/callers.rs", 16),
            ("src/callers.rs", 18),
        ]),
        "{shape}"
    );
    let free = env
        .call(
            "references",
            json!({"kind":"symbol", "ref":"src/other.rs::measure#function"}),
        )
        .unwrap();
    assert_eq!(
        reference_rows(&free, "files"),
        owned(&[("src/callers.rs", 14)]),
        "{free}"
    );
}

#[test]
fn rust_competing_traits_and_constructors_with_other_return_types_stay_weak() {
    let env = build_env_from(
        false,
        &[
            (
                "src/target.rs",
                concat!(
                    "pub struct Size {}
",
                    "pub trait Left { fn measure(&self); }
",
                    "pub trait Right { fn measure(&self); }
",
                    "impl Left for Size { fn measure(&self) {} }
",
                    "impl Right for Size { fn measure(&self) {} }
",
                    "impl Size { pub fn new() -> u32 { 0 } pub fn width(&self) {} }
",
                    "pub fn measure() {}
",
                ),
            ),
            (
                "src/caller.rs",
                concat!(
                    "use crate::target::{Size, Left, Right};
",
                    "fn caller(x: &Size) {
",
                    "    x.measure();
",
                    "    let y = Size::new();
",
                    "    y.width();
",
                    "}
",
                ),
            ),
        ],
    );
    for reference in [
        "src/target.rs::measure#function",
        "src/target.rs::Size.width#function",
    ] {
        let response = env
            .call("references", json!({"kind":"symbol", "ref":reference}))
            .unwrap();
        assert_eq!(response["ok"], true, "{response}");
        assert!(reference_rows(&response, "files").is_empty(), "{response}");
        assert_eq!(response["data"]["ambiguous_count"], 1, "{response}");
    }
}

#[test]
fn rust_fields_bounds_and_qualified_paths_resolve_with_owner_evidence() {
    let env = build_env_from(
        false,
        &[
            (
                "src/shape.rs",
                r#"pub struct Size {}
impl Size { pub fn measure(&self) {} fn reuse(&self) { Self::measure(self); } }
pub trait Left { fn adjust(&self) {} }
pub trait Right { fn adjust(&self) {} }
impl Left for Size {}
impl Right for Size {}
pub trait Convert { fn convert(&self); }
impl Convert for Size { fn convert(&self) {} }
pub fn select<T>() {}
"#,
            ),
            (
                "src/wrapper.rs",
                r#"use crate::shape::Size;
pub struct Inner { pub value: Size }
pub struct Outer { pub inner: Inner }
impl Outer { fn inspect(&self) { self.inner.value.measure(); } }
"#,
            ),
            ("src/exports.rs", "pub use crate::shape as alias;\n"),
            (
                "src/caller.rs",
                r#"use crate::shape::{Convert, Left, Right, Size};
use crate::wrapper::Outer;
fn fields(value: &Outer) { value.inner.value.measure(); }
fn bound<T: Left>(value: &T) { value.adjust(); }
fn clause<T>(value: &T) where T: Left { value.adjust(); }
fn competing<T: Left + Right>(value: &T) { value.adjust(); }
fn qualified(value: &Size) { <Size as Convert>::convert(value); }
fn exported() { crate::exports::alias::select::<u8>(); }
fn unknown(value: &Missing) { value.inner.value.measure(); }
"#,
            ),
        ],
    );
    for (reference, expected) in [
        (
            "src/shape.rs::Size.measure#function",
            owned(&[
                ("src/caller.rs", 3),
                ("src/shape.rs", 2),
                ("src/wrapper.rs", 4),
            ]),
        ),
        (
            "src/shape.rs::Left.adjust#function",
            owned(&[("src/caller.rs", 4), ("src/caller.rs", 5)]),
        ),
        (
            "src/shape.rs::Size.convert#function",
            owned(&[("src/caller.rs", 7)]),
        ),
        (
            "src/shape.rs::select#function",
            owned(&[("src/caller.rs", 8)]),
        ),
    ] {
        let response = env
            .call("references", json!({"kind":"symbol", "ref":reference}))
            .unwrap();
        assert_eq!(reference_rows(&response, "files"), expected, "{response}");
    }
}

#[test]
fn rust_integer_receivers_preserve_primitive_owner_identity() {
    let env = build_env_from(
        false,
        &[
            (
                "src/size.rs",
                "pub trait Width { fn bit_width(self) -> u32; }\n\
                 impl Width for usize { fn bit_width(self) -> u32 { self as u32 } }\n",
            ),
            (
                "src/byte.rs",
                "use crate::size::Width;\n\
                 impl Width for u8 { fn bit_width(self) -> u32 { self as u32 } }\n",
            ),
            (
                "src/caller.rs",
                "use crate::size::Width;\n\
                 fn measure(n: usize, byte: u8) {\n\
                     if n > 0 { n.bit_width(); }\n\
                     usize::MAX.bit_width();\n\
                     byte.bit_width();\n\
                 }\n",
            ),
        ],
    );
    let response = env
        .call(
            "references",
            json!({"kind":"symbol", "ref":"src/size.rs::bit_width#function"}),
        )
        .unwrap();
    assert_eq!(
        reference_rows(&response, "files"),
        owned(&[("src/caller.rs", 3), ("src/caller.rs", 4)]),
        "{response}"
    );
}

#[test]
fn rust_follows_standard_arc_clone_and_typed_fields() {
    let env = build_env_from(
        false,
        &[(
            "src/lib.rs",
            r#"use std::sync::Arc;
struct Reader;
impl Reader {
    fn new() -> Self { Self }
    fn wait(&self) {}
}
struct Wrapper { inner: Arc<Reader> }
impl Wrapper { fn poll(&self) { self.inner.wait(); } }
fn run() {
    let shared = Arc::new(Reader::new());
    let copy = shared.clone();
    move || copy.wait();
}
mod custom {
    struct Arc(super::Reader);
    impl Arc { fn new(value: super::Reader) -> Self { Self(value) } fn wait(&self) {} }
    fn run() { Arc::new(super::Reader::new()).wait(); }
}
"#,
        )],
    );
    let refs = env
        .call("references", json!({"ref":"src/lib.rs:5"}))
        .unwrap();
    assert_eq!(
        reference_rows(&refs, "files"),
        owned(&[("src/lib.rs", 8), ("src/lib.rs", 12)]),
        "{refs}"
    );
}
