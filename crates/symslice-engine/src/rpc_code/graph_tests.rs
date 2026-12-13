use serde_json::json;

use crate::{config::AppConfig, service::CodeService};

#[test]
fn check_sites_finds_bound_and_same_file_uses_without_promoting_lookalikes() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("repo");
    std::fs::create_dir(&root).unwrap();
    for (path, code) in [
        (
            "api.py",
            "def target():\n    pass\n\nclass Base:\n    def handle(self):\n        pass\n\nclass Child(Base):\n    def handle(self):\n        pass\n\ndef chosen():\n    target()\n\ndef caller():\n    target()\n\ndef sibling(config):\n    return config.special_field\n\ndef nearby(other):\n    return other.special_field\n",
        ),
        ("lookalike.py", "def unrelated():\n    target()\n"),
        ("registry.txt", "registered_name = 'target'\n"),
    ] {
        std::fs::write(root.join(path), code).unwrap();
    }
    let service = CodeService::new(AppConfig::new(dir.path().join("index"))).unwrap();
    service.set_workspace(Some(root));
    service.warm_selected_workspace();
    let reply = super::super::call(
        &service,
        "code.run",
        &json!({"code": r#"
        const args = {
          roots: ['api.py::target', 'api.py::Base.handle', 'api.py::notHere'],
          candidates: ['api.py::chosen', 'api.py::nearby', 'lookalike.py::unrelated'],
          terms: ['config.special_field', 'special_field'], wiring: {pattern: 'registered_name', paths: ['registry.txt']},
        };
        return {...symslice.checkSites(args), short: symslice.checkSites({...args, limit: 2})};
    "#}),
    );
    assert!(reply.get("error").is_none(), "{reply}");
    let result = &reply["result"];
    assert_eq!(result["unresolved"], json!(["api.py::notHere"]), "{reply}");
    assert_eq!(
        result["candidates"],
        json!([
            ["api.py::chosen", "call", "api.py::target"],
            ["api.py::nearby", "unverified"],
            ["lookalike.py::unrelated", "name-only", "api.py::target"]
        ]),
        "{reply}"
    );
    let has = |field: &str, site: &str, label: &str| {
        result[field]
            .as_array()
            .unwrap()
            .iter()
            .any(|r| r[0] == site && r[1] == label)
    };
    assert!(has("missing", "api.py::caller", "call"), "{reply}");
    assert!(
        has("missing", "api.py::Child.handle", "implements"),
        "{reply}"
    );
    assert!(has("leads", "api.py::sibling", "same-file"), "{reply}");
    assert!(has("leads", "registry.txt:1", "wiring lead"), "{reply}");
    assert!(!has("leads", "api.py::nearby", "same-file"), "{reply}");
    assert_eq!(result["short"]["leads"], json!([]), "{reply}");
    assert_eq!(result["short"]["missing"][0][1], "implements", "{reply}");
    assert_eq!(result["short"]["missing"][1][1], "call", "{reply}");
    assert_eq!(result["short"]["omitted"], 2, "{reply}");
}

#[test]
fn callers_validates_refs_and_preserves_ambiguous_evidence() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("repo");
    std::fs::create_dir(&root).unwrap();
    std::fs::write(
        root.join("local.py"),
        "def target():\n    pass\n\ndef local():\n    target()\n",
    )
    .unwrap();
    std::fs::write(root.join("other.py"), "def other():\n    target()\n").unwrap();
    std::fs::create_dir(root.join("unrelated")).unwrap();
    std::fs::write(
        root.join("unrelated/orphan.py"),
        "def orphan():\n    target()\n",
    )
    .unwrap();
    let service = CodeService::new(AppConfig::new(dir.path().join("index"))).unwrap();
    service.set_workspace(Some(root));
    service.warm_selected_workspace();

    let reply = super::super::call(
        &service,
        "code.run",
        &json!({"code": r#"
        const failures = ['local.py::missing', 'absent.py::target'].map(ref => {
          try { symslice.callers(ref); } catch (error) { return error.code; }
        });
        const calls = symslice.callers('local.py::target');
        const byLine = symslice.callers('local.py:1');
        const badLine = (() => { try { symslice.callers('local.py:2'); } catch (e) { return e.code; } })();
        const impact = symslice.impact('local.py:1').data;
        const limited = symslice.callers('local.py::target', {limit: 1});
        const refs = symslice.references('local.py::target').data;
        const expanded = symslice.references(refs.follow_up.args).data;
        return {failures, calls, byLine, badLine, impact, refs, expanded, confidence: calls.confidence, truncated: limited.truncated,
                scoped: symslice.callers('local.py::target', {scope: 'other.py'})};
    "#}),
    );
    assert!(reply.get("error").is_none(), "{reply}");
    let result = &reply["result"];
    assert_eq!(
        result["failures"],
        json!(["NOT_FOUND", "NOT_FOUND"]),
        "{reply}"
    );
    assert_eq!(result["confidence"], "partial", "{reply}");
    assert_eq!(result["byLine"], result["calls"], "{reply}");
    assert_eq!(result["badLine"], "NOT_FOUND", "{reply}");
    assert_eq!(result["impact"]["identifier"], "target", "{reply}");
    assert_eq!(
        result["calls"][0]["ref"], "local.py::local#function",
        "{reply}"
    );
    assert_eq!(
        result["calls"][1]["ref"], "other.py::other#function",
        "{reply}"
    );
    assert_eq!(result["calls"][0]["ambiguous"], false, "{reply}");
    assert_eq!(result["calls"][1]["ambiguous"], true, "{reply}");
    assert_eq!(result["calls"][0]["evidence"], "same file", "{reply}");
    assert_eq!(result["calls"][1]["evidence"], "name only", "{reply}");
    assert_eq!(result["calls"].as_array().unwrap().len(), 2, "{reply}");
    assert_eq!(result["refs"]["name_only_count"], 1, "{reply}");
    assert!(
        result["refs"]["ambiguous"]["other.py"].is_array(),
        "{reply}"
    );
    assert!(result["refs"].get("weak").is_none(), "{reply}");
    assert!(
        result["expanded"]["weak"]["unrelated/orphan.py"].is_array(),
        "{reply}"
    );
    assert_eq!(result["truncated"], true, "{reply}");
    assert_eq!(result["scoped"][0]["file"], "other.py", "{reply}");
}
