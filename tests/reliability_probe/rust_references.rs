use super::{build_env_from, owned, reference_rows};
use serde_json::json;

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
                "pub use crate::{shape::{Size as PublicSize}};",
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
