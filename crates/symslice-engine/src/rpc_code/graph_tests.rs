use serde_json::json;

use crate::{config::AppConfig, service::CodeService};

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
        const limited = symslice.callers('local.py::target', {limit: 1});
        return {failures, calls, confidence: calls.confidence, truncated: limited.truncated,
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
    assert_eq!(result["truncated"], true, "{reply}");
    assert_eq!(result["scoped"][0]["file"], "other.py", "{reply}");
}
