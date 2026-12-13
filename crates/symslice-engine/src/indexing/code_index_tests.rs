use super::*;
use std::fs;

#[test]
fn watched_encoding_change_removes_old_facts_and_recovers_on_a_valid_edit() {
    let (_folder, root, config, indexer) = fixture();
    let path = root.join("edited.py");
    fs::write(&path, "def old(): pass\n").unwrap();
    let initial = index_workspace(&config, &root, &indexer).unwrap();
    let db = config.repo_db_path(&initial.summary.repo);
    let store = IndexStore::open_existing(db).unwrap().unwrap();
    assert!(store.file_exists("edited.py").unwrap());
    let model = EmbedderSlot::new();
    let edit = || {
        reconcile_watched(
            &config,
            &root,
            &indexer,
            &model,
            Some(std::slice::from_ref(&path)),
            &|| Ok(()),
            &|| Ok(()),
        )
        .unwrap()
    };
    fs::write(&path, b"def old(): pass\n# \xff\n").unwrap();
    let skipped = edit();
    assert!(!store.file_exists("edited.py").unwrap());
    assert_eq!(
        store.get_meta("search_skipped_paths").unwrap().as_deref(),
        Some("[\"edited.py\"]")
    );
    assert!(
        !skipped
            .warnings
            .iter()
            .any(|w| w.code == "INDEX_FILES_FAILED")
    );
    fs::write(&path, "def recovered(): pass\n").unwrap();
    edit();
    assert_eq!(
        store.file_outline("edited.py").unwrap()[0]["name"],
        "recovered"
    );
    assert_eq!(
        store.get_meta("search_skipped_paths").unwrap().as_deref(),
        Some("[]")
    );
}

fn fixture() -> (tempfile::TempDir, PathBuf, AppConfig, Arc<Indexer>) {
    let folder = tempfile::tempdir().unwrap();
    let root = folder.path().canonicalize().unwrap().join("project");
    fs::create_dir(&root).unwrap();
    fs::create_dir(root.join(".git")).unwrap();
    let config = AppConfig::new(folder.path().join("index"));
    (folder, root, config, Arc::new(Indexer::new()))
}

#[test]
fn lexical_index_keeps_symbols_and_can_add_code_vectors() {
    let (_folder, root, mut config, indexer) = fixture();
    fs::write(root.join("a.py"), "def handler(): pass\n").unwrap();
    let model = EmbedderSlot::new();
    let ingest = |config: &AppConfig| {
        reconcile(config, &root, &indexer, Some(&model), false, None, &|| {
            Ok(())
        })
        .unwrap()
    };
    config.code_vectors = false;
    let initial = ingest(&config);
    let db = config.repo_db_path(&initial.summary.repo);
    let store = IndexStore::open_existing(db).unwrap().unwrap();
    assert_eq!(store.file_outline("a.py").unwrap()[0]["name"], "handler");
    assert!(store.files_missing_vectors().unwrap().contains("a.py"));

    config.code_vectors = true;
    ingest(&config);
    assert!(store.files_missing_vectors().unwrap().is_empty());
}

#[test]
fn append_after_symbols_keeps_existing_embeddings() {
    let (_folder, root, config, indexer) = fixture();
    let path = root.join("a.py");
    let original = "def handler():\n    return 'needle'\n";
    fs::write(&path, original).unwrap();
    let model = EmbedderSlot::new();
    build_if_missing(&config, &root, &indexer, &model).unwrap();
    let repo = normalize_repo_id(&root);
    let store = IndexStore::open_existing(config.repo_db_path(&repo))
        .unwrap()
        .unwrap();
    let query = model.get().unwrap().encode_query("needle").unwrap();
    let initial = store.query_symbol_knn(&query, 1).unwrap();
    assert_eq!(initial.len(), 1);
    fs::write(&path, format!("{original}\n# Appended comment\n")).unwrap();
    reconcile(
        &config,
        &root,
        &indexer,
        None,
        false,
        Some(&[path]),
        &|| Ok(()),
    )
    .unwrap();
    assert_eq!(store.query_symbol_knn(&query, 1).unwrap(), initial);
}

#[test]
fn changing_one_file_updates_cross_file_dispatch_strength() {
    let (_folder, root, config, indexer) = fixture();
    let first = root.join("first.ts");
    let second = root.join("second.ts");
    fs::write(root.join("target.ts"), "export function handler() {}\n").unwrap();
    fs::write(&first, "export const route = 'handler';\n").unwrap();
    fs::write(&second, "export const route = 'handler';\n").unwrap();
    let initial = index_workspace(&config, &root, &indexer).unwrap();
    let db = config.repo_db_path(&initial.summary.repo);
    let store = IndexStore::open_existing(db).unwrap().unwrap();
    assert!(
        store
            .dispatch_roots_cached()
            .unwrap()
            .0
            .iter()
            .any(|r| r.symbol_name == "handler")
    );

    fs::write(&second, "export const route = 'another';\n").unwrap();
    let result = reconcile(
        &config,
        &root,
        &indexer,
        None,
        false,
        Some(&[second]),
        &|| Ok(()),
    )
    .unwrap();
    assert_eq!(result.delta.files_reindexed, 1);
    let (strong, weak) = store.dispatch_roots_cached().unwrap();
    assert!(!strong.iter().any(|r| r.symbol_name == "handler"));
    assert!(weak.iter().any(|r| r.symbol_name == "handler"));
}

#[test]
fn edits_keep_inbound_edges_and_vectors_and_rebind_missing_imports() {
    let (_folder, root, config, indexer) = fixture();
    let consumer = root.join("consumer.ts");
    let provider = root.join("provider.ts");
    fs::write(
        &consumer,
        "import { provider } from './provider';
export function consumer() { return provider(); }
",
    )
    .unwrap();
    let outcome = index_workspace(&config, &root, &indexer).unwrap();
    let repo = outcome.summary.repo;
    let store = IndexStore::open(config.repo_db_path(&repo)).unwrap();
    assert_eq!(store.files_missing_vectors().unwrap().len(), 1);
    fs::write(
        &provider,
        "export function provider() { return 1; }
",
    )
    .unwrap();
    reindex_files(
        &config,
        &root,
        &repo,
        &store,
        &indexer,
        std::slice::from_ref(&provider),
    )
    .unwrap();
    assert!(store.files_missing_vectors().unwrap().is_empty());
    assert_eq!(
        store.dependency_graph().unwrap()["consumer.ts"],
        ["provider.ts"]
    );
    fs::write(
        &provider,
        "export function provider() { return 2; }
",
    )
    .unwrap();
    reindex_files(
        &config,
        &root,
        &repo,
        &store,
        &indexer,
        std::slice::from_ref(&provider),
    )
    .unwrap();
    assert!(store.files_missing_vectors().unwrap().is_empty());
    assert_eq!(
        store.dependency_graph().unwrap()["consumer.ts"],
        ["provider.ts"]
    );
    fs::remove_file(&provider).unwrap();
    reindex_files(&config, &root, &repo, &store, &indexer, &[provider]).unwrap();
    assert!(
        store
            .dependency_graph()
            .unwrap()
            .get("consumer.ts")
            .is_none_or(Vec::is_empty)
    );
}

#[test]
fn ignore_and_directory_only_updates_can_empty_the_index() {
    let (_folder, root, config, indexer) = fixture();
    let folder = root.join("src");
    fs::create_dir(&folder).unwrap();
    fs::write(
        folder.join("a.ts"),
        "export function a() {}
",
    )
    .unwrap();
    let outcome = index_workspace(&config, &root, &indexer).unwrap();
    let repo = outcome.summary.repo;
    assert_eq!(outcome.summary.file_count, 1);
    let store = IndexStore::open(config.repo_db_path(&repo)).unwrap();
    let ignore = root.join(".gitignore");
    fs::write(
        &ignore, "src/
",
    )
    .unwrap();
    reindex_files(
        &config,
        &root,
        &repo,
        &store,
        &indexer,
        std::slice::from_ref(&ignore),
    )
    .unwrap();
    assert!(store.file_fingerprints().unwrap().is_empty());
    fs::remove_file(ignore).unwrap();
    reindex_files(
        &config,
        &root,
        &repo,
        &store,
        &indexer,
        std::slice::from_ref(&folder),
    )
    .unwrap();
    assert!(store.file_exists("src/a.ts").unwrap());
    fs::remove_dir_all(&folder).unwrap();
    reindex_files(&config, &root, &repo, &store, &indexer, &[folder]).unwrap();
    assert!(store.file_fingerprints().unwrap().is_empty());
}

#[test]
fn unindexed_non_utf8_source_does_not_make_future_edits_retry_the_repo() {
    let (_folder, root, config, indexer) = fixture();
    fs::write(root.join("opaque.css"), [0xff]).unwrap();
    let path = root.join("valid.ts");
    fs::write(&path, "export function before() {}\n").unwrap();
    let initial = index_workspace(&config, &root, &indexer).unwrap();
    assert!(
        initial
            .warnings
            .iter()
            .any(|w| w.code == "INDEX_FILES_SKIPPED")
    );
    assert!(
        !initial
            .warnings
            .iter()
            .any(|w| w.code == "INDEX_FILES_FAILED")
    );
    fs::write(&path, "export function after() {}\n").unwrap();
    let update = reconcile(
        &config,
        &root,
        &indexer,
        None,
        false,
        Some(&[path]),
        &|| Ok(()),
    )
    .unwrap();
    assert_eq!(update.delta.files_reindexed, 1);
    assert!(update.warnings.is_empty(), "{:?}", update.warnings);

    let sweep = index_workspace(&config, &root, &indexer).unwrap();
    let store = IndexStore::open(config.repo_db_path(&sweep.summary.repo)).unwrap();
    assert_eq!(
        store.get_meta("unsupported_encoding").unwrap().as_deref(),
        Some("[\"opaque.css\"]")
    );
    fs::write(root.join("opaque.css"), "* { color: red; }\n").unwrap();
    let recovered = index_workspace(&config, &root, &indexer).unwrap();
    assert_eq!(recovered.summary.file_count, 2);
    assert_eq!(
        store.get_meta("unsupported_encoding").unwrap().as_deref(),
        Some("[]")
    );
}

#[test]
fn invalid_source_is_removed_and_recovers_on_a_valid_rebuild() {
    let (_folder, root, config, indexer) = fixture();
    let path = root.join("a.ts");
    fs::write(
        &path,
        "export function oldCode() {}
",
    )
    .unwrap();
    fs::write(
        root.join("b.ts"),
        "export function keepCode() {}
",
    )
    .unwrap();
    let outcome = index_workspace(&config, &root, &indexer).unwrap();
    let store = IndexStore::open(config.repo_db_path(&outcome.summary.repo)).unwrap();
    let old_hash = store.file_content_hash("a.ts").unwrap();
    fs::write(&path, [0xff]).unwrap();
    let failed = index_workspace(&config, &root, &indexer).unwrap();
    assert_eq!(failed.summary.file_count, 1);
    assert!(
        failed
            .warnings
            .iter()
            .any(|warning| warning.code == "INDEX_FILES_SKIPPED")
    );
    assert_eq!(store.file_content_hash("a.ts").unwrap(), None);
    fs::write(
        &path,
        "export function newCode() {}
",
    )
    .unwrap();
    index_workspace(&config, &root, &indexer).unwrap();
    assert_ne!(store.file_content_hash("a.ts").unwrap(), old_hash);
    assert_eq!(
        store.get_meta("index_failures").unwrap().as_deref(),
        Some("")
    );
}

#[test]
fn oversized_and_generated_sources_are_reported() {
    let (_folder, root, config, indexer) = fixture();
    fs::File::create(root.join("large.ts"))
        .unwrap()
        .set_len(MAX_SOURCE_BYTES + 1)
        .unwrap();
    fs::write(
        root.join("bundle.min.js"),
        "export function generated() {}
",
    )
    .unwrap();
    let yaml = "- name: endpoint\n  kind: service\n".repeat(5000);
    fs::write(root.join("endpoints.yaml"), yaml).unwrap();
    let generated = format!(
        "// Code generated by fixture. DO NOT EDIT.\npackage demo\n// {}\n",
        "x".repeat(512 * 1024)
    );
    fs::write(root.join("generated.go"), generated).unwrap();
    let outcome = index_workspace(&config, &root, &indexer).unwrap();
    assert_eq!(outcome.summary.file_count, 0);
    let message = &outcome
        .warnings
        .iter()
        .find(|warning| warning.code == "INDEX_FILES_SKIPPED")
        .unwrap()
        .message;
    for skipped in [
        "large.ts",
        "bundle.min.js",
        "endpoints.yaml",
        "generated.go",
    ] {
        assert!(message.contains(skipped), "{message}");
    }
}

#[test]
fn incomplete_walk_does_not_replace_generation() {
    let (_folder, root, config, indexer) = fixture();
    fs::write(
        root.join("a.ts"),
        "export function a() {}
",
    )
    .unwrap();
    let outcome = index_workspace(&config, &root, &indexer).unwrap();
    let store = IndexStore::open(config.repo_db_path(&outcome.summary.repo)).unwrap();
    let generation = store.current_index_version().unwrap();
    // A regular file in place of the previously indexed directory is an incomplete workspace.
    let old = root.with_extension("old");
    fs::rename(&root, &old).unwrap();
    fs::write(&root, "not a directory").unwrap();
    assert!(index_workspace(&config, &root, &indexer).is_err());
    assert_eq!(store.current_index_version().unwrap(), generation);
    assert!(store.file_exists("a.ts").unwrap());
}

#[test]
fn parser_error_does_not_publish_new_hash_or_empty_symbols() {
    use symslice_language_support::{Language, LanguageId, LanguageManifest, TYPESCRIPT};

    struct BrokenTypeScript;
    impl Language for BrokenTypeScript {
        fn id(&self) -> LanguageId {
            TYPESCRIPT
        }
        fn manifest(&self) -> &'static LanguageManifest {
            symslice_language_support::builtin_registry()
                .get(TYPESCRIPT)
                .unwrap()
                .manifest()
        }
        fn extract_symbols(
            &self,
            _file: &str,
            _source: &str,
        ) -> anyhow::Result<Vec<symslice_core::StoredSymbol>> {
            anyhow::bail!("injected parser failure")
        }
    }

    let (_folder, root, config, indexer) = fixture();
    let path = root.join("a.ts");
    fs::write(&path, "export function oldCode() {}\n").unwrap();
    let initial = index_workspace(&config, &root, &indexer).unwrap();
    let store = IndexStore::open(config.repo_db_path(&initial.summary.repo)).unwrap();
    let old_hash = store.file_content_hash("a.ts").unwrap();
    fs::write(&path, "export function newCode() {}\n").unwrap();
    let mut broken = LanguageRegistry::builtin();
    broken.register(Arc::new(BrokenTypeScript));
    indexer.set_test_registry(root.clone(), broken);
    let failed = index_workspace(&config, &root, &indexer).unwrap();
    assert!(
        failed
            .warnings
            .iter()
            .any(|warning| warning.message.contains("injected parser failure"))
    );
    assert_eq!(store.file_content_hash("a.ts").unwrap(), old_hash);
    assert!(
        store
            .symbol_record("a.ts::oldCode#function")
            .unwrap()
            .is_some()
    );
    indexer.set_test_registry(root.clone(), LanguageRegistry::builtin());
    index_workspace(&config, &root, &indexer).unwrap();
    assert_ne!(store.file_content_hash("a.ts").unwrap(), old_hash);
}

#[test]
fn abandoned_cold_batch_is_discarded_before_restart() {
    let (_folder, root, config, indexer) = fixture();
    let repo = normalize_repo_id(&root);
    let path = config.repo_db_path(&repo);
    let _guard = IndexStore::lock_writer(&path, &|| Ok(())).unwrap();
    let (crashed, staged) = ColdIndex::start(path.clone()).unwrap();
    let partial = staged.db_path().to_owned();
    let failed = staged.write_cold_index(&repo, &root, "interrupted", "", &mut |writer| {
        writer.set_meta("staged_marker", "partial")?;
        writer.flush_cold_batch()?;
        anyhow::bail!("interrupted")
    });
    assert!(failed.is_err());
    drop(staged);
    std::mem::forget(crashed); // A killed process leaves the staging file behind.
    assert!(partial.exists());
    assert!(IndexStore::open_existing(path.clone()).unwrap().is_none());
    drop(_guard);

    fs::write(
        root.join("a.ts"),
        "export function restarted() { return 'needle'; }\n",
    )
    .unwrap();
    index_workspace(&config, &root, &indexer).unwrap();
    let store = IndexStore::open_existing(path).unwrap().unwrap();
    assert_eq!(store.current_index_version().unwrap(), 1);
    assert!(store.get_meta("staged_marker").unwrap().is_none());
    assert!(!partial.exists());
    assert_eq!(
        store
            .search_symbols("needle", None, None, &[], 10)
            .unwrap()
            .len(),
        1
    );
}

#[test]
fn two_cold_builders_publish_only_one_ready_generation() {
    let (_folder, root, config, indexer) = fixture();
    fs::write(root.join("a.ts"), "export function cold() {}\n").unwrap();
    let model = EmbedderSlot::new();
    let barrier = std::sync::Barrier::new(2);
    std::thread::scope(|threads| {
        for _ in 0..2 {
            threads.spawn(|| {
                barrier.wait();
                build_if_missing(&config, &root, &indexer, &model).unwrap();
            });
        }
    });
    let db_path = config.repo_db_path(&normalize_repo_id(&root));
    let store = IndexStore::open_existing(db_path).unwrap().unwrap();
    assert_eq!(store.current_index_version().unwrap(), 1);
    assert!(
        store
            .symbol_record("a.ts::cold#function")
            .unwrap()
            .is_some()
    );
}

#[test]
fn changing_alias_configuration_rebinds_unchanged_importers() {
    let (_folder, root, config, indexer) = fixture();
    fs::write(
        root.join("client.ts"),
        "import { provider } from '@app/provider';\n",
    )
    .unwrap();
    fs::create_dir(root.join("first")).unwrap();
    fs::create_dir(root.join("second")).unwrap();
    for directory in ["first", "second"] {
        fs::write(
            root.join(directory).join("provider.ts"),
            "export function provider() {}\n",
        )
        .unwrap();
    }
    let manifest = root.join("tsconfig.json");
    fs::write(
        &manifest,
        r#"{"compilerOptions":{"paths":{"@app/*":["first/*"]}}}"#,
    )
    .unwrap();
    let repo = index_workspace(&config, &root, &indexer)
        .unwrap()
        .summary
        .repo;
    let store = IndexStore::open(config.repo_db_path(&repo)).unwrap();
    assert_eq!(
        store.dependency_graph().unwrap()["client.ts"],
        ["first/provider.ts"]
    );
    fs::write(
        &manifest,
        r#"{"compilerOptions":{"paths":{"@app/*":["second/*"]}}}"#,
    )
    .unwrap();
    index_workspace(&config, &root, &indexer).unwrap();
    assert_eq!(
        store.dependency_graph().unwrap()["client.ts"],
        ["second/provider.ts"]
    );
}

#[test]
fn full_ingest_commits_the_removal_of_an_undecodable_file() {
    let (_folder, root, config, _) = fixture();
    let path = root.join("a.ts");
    fs::write(&path, "export function keep() {}\n").unwrap();
    let database = config.repo_db_path(&normalize_repo_id(&root));
    let service = crate::service::CodeService::new(config).unwrap();
    let args = serde_json::json!({"path": root, "domains": "code", "incremental": false});
    let initial = service.dispatch("ingest_sources", args.clone()).unwrap();
    assert_eq!(initial["ok"], true, "{initial}");
    let store = IndexStore::open_existing(database).unwrap().unwrap();
    let previous = store.current_index_version().unwrap();
    fs::write(path, [0xff]).unwrap();
    let rebuilt = service.dispatch("ingest_sources", args).unwrap();
    assert_eq!(rebuilt["ok"], true, "{rebuilt}");
    assert!(store.current_index_version().unwrap() > previous);
    assert!(
        store
            .symbol_record("a.ts::keep#function")
            .unwrap()
            .is_none()
    );
}
