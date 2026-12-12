use super::{build_env_from, owned, reference_rows};
use serde_json::json;

#[test]
fn go_methods_follow_returns_fields_ranges_and_embedding() {
    let env = build_env_from(
        false,
        &[
            (
                "go.mod",
                "module example.test/sample

go 1.24
",
            ),
            (
                "target.go",
                "package sample
type Command struct{}
func (*Command) Target() {}
type Other struct{}
func (*Other) Target() {}
",
            ),
            (
                "types.go",
                "package sample
type ByName []*Command
type Wrapper struct { *Command; Field *Command }
func (*Wrapper) Root() *Command { return nil }
func (*Wrapper) List() ByName { return nil }
func New() (*Wrapper, error) { return nil, nil }
",
            ),
            (
                "caller.go",
                "package sample
func Calls(w *Wrapper, a interface { Target() }) {
 w.Target()
 w.Field.Target()
 w.Root().Target()
 for _, c := range w.List() { c.Target() }
 w.List()[0].Target()
 x, err := New()
 if err == nil { x.Target() }
 { w := &Other{}; w.Target() }
 a.Target()
}
",
            ),
            (
                "sub/other.go",
                "package sample
type Command struct{}
func (*Command) Target() {}
func Calls(c *Command) { c.Target() }
",
            ),
        ],
    );
    let result = env
        .call(
            "references",
            json!({
                "kind": "symbol", "ref": "target.go::Command.Target#method"
            }),
        )
        .unwrap();
    assert_eq!(
        reference_rows(&result, "files"),
        owned(&[
            ("caller.go", 3),
            ("caller.go", 4),
            ("caller.go", 5),
            ("caller.go", 6),
            ("caller.go", 7),
            ("caller.go", 9),
        ]),
        "{result}"
    );
}

#[test]
fn go_methods_keep_competing_promotion_partial() {
    let env = build_env_from(
        false,
        &[
            (
                "go.mod",
                "module example.test/sample

go 1.24
",
            ),
            (
                "target.go",
                "package sample
type Base struct{}
func (*Base) Target() {}
type Left struct { *Base }
type Right struct { *Base }
type Diamond struct { Left; Right }
type Override struct { Left; Right }
func (*Override) Target() {}
",
            ),
            (
                "caller.go",
                "package sample
func Calls(d *Diamond, o *Override) {
 d.Target()
 o.Target()
}
",
            ),
        ],
    );
    let base = env
        .call(
            "references",
            json!({
                "kind": "symbol", "ref": "target.go::Base.Target#method"
            }),
        )
        .unwrap();
    assert!(reference_rows(&base, "files").is_empty(), "{base}");
    let direct = env
        .call(
            "references",
            json!({
                "kind": "symbol", "ref": "target.go::Override.Target#method"
            }),
        )
        .unwrap();
    assert_eq!(
        reference_rows(&direct, "files"),
        owned(&[("caller.go", 4)]),
        "{direct}"
    );
}

#[test]
fn go_methods_resolve_exact_module_imports_without_type_name_guessing() {
    let env = build_env_from(
        false,
        &[
            (
                "go.mod",
                "module example.test/sample

go 1.24
",
            ),
            (
                "main.go",
                "package sample
type Command struct{}
func (*Command) Target() {}
",
            ),
            (
                "internal/common/base.go",
                "package common
type Command struct{}
func (*Command) Target() {}
",
            ),
            (
                "doc/caller.go",
                "package doc
import root \"example.test/sample\"
import local \"example.test/sample/internal/common\"
import external \"external.test/sample\"
func call(a *root.Command, b *local.Command, c *external.Command) {
 a.Target()
 b.Target()
 c.Target()
}
",
            ),
        ],
    );
    for (target, line) in [("main.go", 6), ("internal/common/base.go", 7)] {
        let result = env
            .call(
                "references",
                json!({
                    "kind": "symbol", "ref": format!("{target}::Command.Target#method")
                }),
            )
            .unwrap();
        assert_eq!(
            reference_rows(&result, "files"),
            owned(&[("doc/caller.go", line)]),
            "{result}"
        );
    }
}
