//! Compare each incremental generation to a clean index of the same tree.
#[path = "parity/fixture.rs"]
mod fixture;

use std::sync::Arc;

use fixture::{Index, MUTATIONS, Mutation, Tree, fresh_snapshot, ingest, snapshot};
use symslice_engine::indexing::{Indexer, code_index};
use symslice_storage::storage::IndexStore;

#[derive(Clone, Copy, Debug)]
enum Route {
    Delta,
    Ingest,
    Watcher,
}

fn enforce_parity() -> bool {
    std::env::var("SYMSLICE_PARITY").is_ok_and(|value| value == "1")
}

type CleanSnapshots = [Option<[Vec<String>; 6]>];

fn check(
    route: Route,
    operations: &[Mutation],
    strict: bool,
    mut clean: Option<&mut CleanSnapshots>,
) -> Result<(), (usize, String)> {
    let tree = Tree::new();
    let actual = Index::new(&tree.root);
    let store = IndexStore::open(actual.db.clone()).unwrap();
    let indexer = Arc::new(Indexer::new());
    let _watcher = matches!(route, Route::Watcher).then(|| actual.start_watcher(&tree));
    let ingest_service = matches!(route, Route::Ingest).then(|| actual.service());
    let mut state = 0;
    for (step, &operation) in operations.iter().enumerate() {
        let changed = tree.apply(operation);
        let updated = match route {
            Route::Delta => code_index::reindex_files(
                &actual.config,
                &tree.root,
                &actual.source,
                &store,
                &indexer,
                &changed,
            )
            .map(|_| ())
            .map_err(|error| error.to_string()),
            Route::Ingest => ingest(ingest_service.as_ref().unwrap(), &tree.root, true).map(|_| ()),
            Route::Watcher => actual.barrier(&tree, step + 1, false),
        };
        updated.map_err(|error| (step, error))?;
        // These fixture mutations touch disjoint paths. The index snapshot
        // excludes Git metadata and mtimes, so a subset has one clean result.
        state |= 1 << operation as usize;
        let fresh;
        let expected = if let Some(clean) = clean.as_deref_mut() {
            &*clean[state].get_or_insert_with(|| fresh_snapshot(&tree.root, &indexer))
        } else {
            fresh = fresh_snapshot(&tree.root, &indexer);
            &fresh
        };
        let observed = snapshot(&actual.db);
        assert!(!expected[2].is_empty(), "oracle has no symbols");
        assert!(
            expected[2].iter().all(|row| row.ends_with(",1]")),
            "oracle is missing vectors: {:?}",
            expected[2]
        );
        assert!(
            !expected[0]
                .iter()
                .any(|row| row.starts_with("[\"ignored.py\""))
        );
        if matches!(
            operation,
            Mutation::EditTarget | Mutation::AddFile | Mutation::DeleteFile | Mutation::RenameFile
        ) && !strict
            && observed[..2] != expected[..2]
        {
            return Err((
                step,
                format!(
                    "file/symbol smoke mismatch: expected {:?}, got {:?}",
                    &expected[..2],
                    &observed[..2]
                ),
            ));
        }
        if strict && &observed != expected {
            let differences = [
                "files",
                "symbols",
                "vector rows",
                "dependency edges",
                "symbol references",
                "import targets",
            ]
            .into_iter()
            .zip(observed.iter().zip(expected))
            .filter(|(_, (left, right))| left != right)
            .map(|(name, (left, right))| {
                format!(
                    "{name}: extra {:?}; missing {:?}",
                    left.iter()
                        .filter(|row| !right.contains(row))
                        .collect::<Vec<_>>(),
                    right
                        .iter()
                        .filter(|row| !left.contains(row))
                        .collect::<Vec<_>>()
                )
            })
            .collect::<Vec<_>>()
            .join("\n");
            return Err((step, differences));
        }
    }
    Ok(())
}

fn run(route: Route, seed: u64, operations: &[Mutation], strict: bool) {
    run_with_clean_snapshots(route, seed, operations, strict, None);
}

fn run_with_clean_snapshots(
    route: Route,
    seed: u64,
    operations: &[Mutation],
    strict: bool,
    clean: Option<&mut CleanSnapshots>,
) {
    let cached = clean.is_some();
    if let Err((step, mut why)) = check(route, operations, strict, clean) {
        let mut shortest = operations[..=step].to_vec();
        if cached {
            assert!(
                check(route, &shortest, strict, None).is_err(),
                "{route:?}, seed {seed}: clean snapshot varied with mutation order ({why})"
            );
        }
        // Every operation has distinct fixture paths. Replay deletions to minimize the prefix.
        let mut index = 0;
        while shortest.len() > 1 && index < shortest.len() {
            let mut candidate = shortest.clone();
            candidate.remove(index);
            if let Err((step, reason)) = check(route, &candidate, strict, None) {
                shortest = candidate[..=step].to_vec();
                why = reason;
                index = 0;
            } else {
                index += 1;
            }
        }
        panic!("{route:?}, seed {seed}: minimal failing sequence {shortest:?}\n{why}");
    }
}

fn seeded_mutations(mut seed: u64) -> [Mutation; 12] {
    let mut order = MUTATIONS;
    for upper in (1..order.len()).rev() {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        order.swap(upper, (seed % (upper as u64 + 1)) as usize);
    }
    order
}

fn seeded_cases(route: Route) {
    let strict = enforce_parity();
    let cases = std::env::var("SYMSLICE_PARITY_CASES").map_or(1, |value| {
        assert!(strict, "set SYMSLICE_PARITY=1 for the extended run");
        value
            .parse::<u64>()
            .expect("SYMSLICE_PARITY_CASES must be a positive integer")
    });
    assert!(cases > 0);
    let mut clean = (cases > 1).then(|| vec![None; 1 << MUTATIONS.len()]);
    for seed in 1..=cases {
        let order = seeded_mutations(seed);
        if strict {
            run_with_clean_snapshots(route, seed, &order, strict, clean.as_deref_mut());
            if seed % 1000 == 0 {
                eprintln!("{route:?}: finished {seed}/{cases} parity seeds");
            }
        } else {
            let smoke = order
                .into_iter()
                .find(|mutation| {
                    matches!(
                        mutation,
                        Mutation::AddFile | Mutation::DeleteFile | Mutation::RenameFile
                    )
                })
                .unwrap();
            run(route, seed, &[smoke], strict);
        }
    }
}

#[test]
fn explicit_delta() {
    seeded_cases(Route::Delta);
}

#[test]
fn incremental_ingest() {
    seeded_cases(Route::Ingest);
}

#[test]
fn watch_edits() {
    run(Route::Watcher, 1, &[Mutation::EditTarget], enforce_parity());
}

#[test]
fn watch_seeded_sequence() {
    if enforce_parity() {
        let order = seeded_mutations(1);
        let steps = if std::env::var_os("SYMSLICE_PARITY_CASES").is_some() {
            order.len()
        } else {
            // The production debounce alone takes more than 5 s for all 12 steps.
            2
        };
        run(Route::Watcher, 1, &order[..steps], true);
    }
}

// A fresh watcher per case makes the full mutation set fit the per-test deadline.
macro_rules! watch_case {
    ($name:ident, $operation:ident) => {
        #[test]
        fn $name() {
            if enforce_parity() {
                run(Route::Watcher, 1, &[Mutation::$operation], true);
            }
        }
    };
}

watch_case!(watch_add_file, AddFile);
watch_case!(watch_delete_file, DeleteFile);
watch_case!(watch_rename_file, RenameFile);
watch_case!(watch_move_directory, MoveDirectory);
watch_case!(watch_delete_directory, DeleteDirectory);
watch_case!(watch_change_ignore, ChangeIgnore);
watch_case!(watch_add_ignored_file, AddIgnoredFile);
watch_case!(watch_link_inside, LinkInside);
watch_case!(watch_link_outside, LinkOutside);
watch_case!(watch_invalid_utf8, InvalidUtf8);
watch_case!(watch_checkout, Checkout);
