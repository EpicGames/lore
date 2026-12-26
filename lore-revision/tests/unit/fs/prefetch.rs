// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
//! A warm-up of a revision's tree that no mount serves: how a recorded path resolves in the
//! tree alone, and what the warm-up reports.
// Each test drives a stored revision, whose future is larger than the library's threshold; a
// test runs it once.
#![allow(clippy::large_futures)]
use std::sync::Arc;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;

use lore_base::runtime::LORE_CONTEXT;
use lore_base::test_util::TempDir;
use lore_revision::event::LoreEvent;
use lore_revision::fs::prefetch;
use lore_revision::fs::prefetch::PrefetchHost;
use lore_revision::fs::prefetch::PrefetchServed;
use lore_revision::fs::prefetch::PrefetchTasks;
use lore_revision::fs::prefetch::RECORDING_CONTENT_FETCHES;
use lore_revision::fs::prefetch::ReadContext;
use lore_revision::fs::prefetch::Resolved;
use lore_revision::fs::prefetch::Unmounted;
use lore_revision::fs::prefetch::UnmountedPrefetch;
use lore_revision::fs::prefetch::Watch;
use lore_revision::interface::ExecutionContext;
use lore_revision::interface::LoreEventCallback;
use lore_revision::interface::LoreGlobalArgs;
use lore_revision::layer::Layer;
use lore_revision::layer::layer_config_path;
use lore_revision::lore::RepositoryId;
use lore_revision::node::BLOCK_NODE_COUNT;
use lore_revision::node::Node;
use lore_revision::node::NodeFlags;
use lore_revision::node::ROOT_NODE;
use lore_revision::relay::EventDispatcher;
use lore_revision::repository::RepositoryContext;
use lore_revision::repository::clone::CloneError;
use lore_revision::repository::clone::Walked;
use lore_revision::repository::clone::WarmedTree;
use lore_revision::repository::clone::walk_files;
use lore_revision::repository::prefetch::PrefetchPlan;
use lore_revision::repository::prefetch::RecordedPath;
use lore_revision::repository::prefetch::Recording;
use lore_revision::repository::prefetch::TreePrefetch;
use lore_revision::repository::prefetch::command;
use lore_revision::repository::prefetch::command::FAILURES_REPORTED_EACH;
use lore_revision::repository::prefetch::command::Failed;
use lore_revision::repository::prefetch::command::Failures;
use lore_revision::repository::prefetch::command::PROGRESS_INTERVAL;
use lore_revision::repository::prefetch::command::PrefetchError;
use lore_revision::repository::prefetch::command::PrefetchOptions;
use lore_revision::repository::prefetch::command::Tally;
use lore_revision::state::State;

use super::swfs::listing_fixture::Held;
use super::swfs::listing_fixture::address_of;
use super::swfs::listing_fixture::in_context;
use super::swfs::listing_fixture::node;
use super::swfs::listing_fixture::revision_state;
use super::swfs::listing_fixture::store_content;
use super::swfs::listing_fixture::stored;
use super::swfs::listing_fixture::writable_test_repository;
use crate::helper::RepositoryContextCreationArgsExt;
use crate::helper::default_repository_creation_args;
use crate::immutable::serving::Serving;
use crate::immutable::serving::serving_remote;
use crate::immutable::serving::until;
use crate::paged_remote::PagedRemote;
use crate::paged_remote::client_on_storage;
use crate::paged_remote::client_stores;

/// The fixtures of this module that tests of other unit test binaries share, each binary using a
/// part of them.
#[allow(dead_code)]
mod fixture;
pub(crate) use fixture::*;

/// A stored revision that holds `dir/a.txt`, `dir/sub/c.txt` and `b.txt`.
async fn revision() -> (Arc<RepositoryContext>, Arc<State>) {
    let repository = writable_test_repository().await;
    let state = revision_state(
        &repository,
        &[
            ("dir/a.txt", Held::File(b"a")),
            ("dir/sub/c.txt", Held::File(b"c")),
            ("b.txt", Held::File(b"b")),
        ],
    )
    .await;
    stored(&repository, &state).await;
    (repository, state)
}

async fn resolve(host: &UnmountedPrefetch, path: &str, directory: bool) -> Resolved {
    let recorded = RecordedPath {
        path: node(path),
        directory,
    };
    host.resolve_recorded(&host.prefetch_served(), &recorded)
        .await
}

/// **A recorded path resolves to what the revision's tree holds there**: a file to its content
/// address, a directory and the root to themselves, and a path the revision lacks, or holds as
/// the other kind, to nothing.
#[tokio::test]
async fn a_recorded_path_resolves_in_the_tree_alone() {
    in_context(async {
        let (repository, state) = revision().await;
        let host = UnmountedPrefetch(Unmounted::new(repository, state));

        assert!(
            matches!(resolve(&host, "dir/a.txt", false).await, Resolved::File(address) if address == address_of(b"a"))
        );
        assert!(
            matches!(resolve(&host, "dir/sub/c.txt", false).await, Resolved::File(address) if address == address_of(b"c"))
        );
        assert!(matches!(resolve(&host, "dir", true).await, Resolved::Directory));
        assert!(matches!(resolve(&host, "", true).await, Resolved::Directory));
        assert!(matches!(resolve(&host, "dir", false).await, Resolved::Skipped));
        assert!(matches!(resolve(&host, "b.txt", true).await, Resolved::Skipped));
        assert!(matches!(resolve(&host, "missing.txt", false).await, Resolved::Skipped));
        assert!(matches!(resolve(&host, "dir/missing", true).await, Resolved::Skipped));
    })
    .await;
}

/// **A path the view filter excludes resolves to nothing**, and a path it keeps resolves as it
/// does without a view.
#[tokio::test]
async fn a_path_the_view_excludes_resolves_to_nothing() {
    in_context(async {
        let (repository, state) = revision().await;
        let viewed = Arc::new(RepositoryContext::new(
            crate::helper::default_repository_creation_args(
                repository.immutable_store(),
                repository
                    .try_mutable_store_arc()
                    .expect("a test repository carries a write token"),
            )
            .with_id(repository.id)
            .with_filter(Arc::new(crate::helper::test_filter(&[], &["/dir/"]))),
        ));
        let host = UnmountedPrefetch(Unmounted::new(viewed, state));

        assert!(matches!(resolve(&host, "dir/a.txt", false).await, Resolved::Skipped));
        assert!(matches!(resolve(&host, "dir", true).await, Resolved::Skipped));
        assert!(
            matches!(resolve(&host, "b.txt", false).await, Resolved::File(address) if address == address_of(b"b"))
        );
    })
    .await;
}

/// **Nothing supersedes a warm-up of a tree that no mount serves.**
#[tokio::test]
async fn a_tree_no_mount_serves_is_never_superseded() {
    in_context(async {
        let (repository, state) = revision().await;
        let host = UnmountedPrefetch(Unmounted::new(repository, state));

        assert!(!host.prefetch_served().superseded());
    })
    .await;
}

/// **A recorded path below a link resolves in the repository the link mounts**: the link's own
/// path to the directory it mounts, and a file below it to its content address with that
/// repository, which the shared task fetches it through.
#[tokio::test]
async fn a_recorded_path_below_a_link_resolves_in_the_linked_repository() {
    in_context(async {
        let repository = writable_test_repository().await;
        let linked_id = RepositoryId::from([7; 16]);
        let linked = repository.to_link_context(linked_id).await;
        let content = b"held by the linked repository";
        let linked_state = revision_state(
            &linked,
            &[("lib.txt", Held::File(content)), ("src/deep.txt", Held::File(b"deep"))],
        )
        .await;
        let pin = stored(&linked, &linked_state).await;
        let state = revision_state(
            &repository,
            &[
                ("b.txt", Held::File(b"b")),
                (
                    "vendor/lib",
                    Held::LinkTo {
                        repository: linked_id,
                        pin,
                        source: ROOT_NODE,
                    },
                ),
            ],
        )
        .await;
        stored(&repository, &state).await;
        let host = UnmountedPrefetch(Unmounted::new(repository, state));

        assert!(matches!(resolve(&host, "vendor/lib", true).await, Resolved::Directory));
        assert!(matches!(resolve(&host, "vendor/lib/src", true).await, Resolved::Directory));
        assert!(
            matches!(resolve(&host, "vendor/lib/lib.txt", false).await, Resolved::Linked(served, address) if served.id == linked_id && address == address_of(content))
        );
        assert!(
            matches!(resolve(&host, "vendor/lib/src/deep.txt", false).await, Resolved::Linked(served, address) if served.id == linked_id && address == address_of(b"deep"))
        );
        assert!(matches!(resolve(&host, "vendor/lib/missing.txt", false).await, Resolved::Skipped));
        assert!(matches!(resolve(&host, "vendor/lib", false).await, Resolved::Skipped));
        assert!(
            matches!(resolve(&host, "b.txt", false).await, Resolved::File(address) if address == address_of(b"b"))
        );
    })
    .await;
}

/// **A recorded path at or below a link whose tree cannot be loaded fails**, where one the
/// revision lacks is skipped, and a path outside the link resolves as it does without one. The
/// tree is loaded once: the first path to enter the link fails as the link, with the cause, and
/// each later one fails without loading it again.
#[tokio::test]
async fn a_recorded_path_below_a_link_that_cannot_be_loaded_fails() {
    in_context(async {
        let repository = writable_test_repository().await;
        let state = revision_state(
            &repository,
            &[
                ("b.txt", Held::File(b"b")),
                (
                    "vendor/lib",
                    Held::LinkTo {
                        repository: RepositoryId::from([7; 16]),
                        pin: lore_storage::hash::hash_slice(b"a revision no store holds"),
                        source: ROOT_NODE,
                    },
                ),
            ],
        )
        .await;
        stored(&repository, &state).await;
        let host = UnmountedPrefetch(Unmounted::new(repository, state));

        assert!(matches!(
            resolve(&host, "vendor/lib/lib.txt", false).await,
            Resolved::FailedLink { link, .. } if link.as_str() == "vendor/lib"
        ));
        assert!(matches!(resolve(&host, "vendor/lib/src", true).await, Resolved::FailedBelowLink));
        assert!(matches!(resolve(&host, "vendor/lib", true).await, Resolved::FailedBelowLink));
        assert!(matches!(resolve(&host, "vendor/missing.txt", false).await, Resolved::Skipped));
        assert!(
            matches!(resolve(&host, "b.txt", false).await, Resolved::File(address) if address == address_of(b"b"))
        );
    })
    .await;
}

/// **A link the repository may not read is passed over**, by a recorded path at or below it and
/// by a walk of every file, and neither counts it as failed.
#[tokio::test]
async fn a_link_the_repository_may_not_read_is_passed_over() {
    in_context(async {
        let repository = writable_test_repository().await;
        let linked_id = RepositoryId::from([7; 16]);
        let linked = repository.to_link_context(linked_id).await;
        let linked_state = revision_state(&linked, &[("lib.txt", Held::File(b"lib"))]).await;
        let pin = stored(&linked, &linked_state).await;
        let state = revision_state(
            &repository,
            &[
                ("b.txt", Held::File(b"b")),
                (
                    "vendor/lib",
                    Held::LinkTo {
                        repository: linked_id,
                        pin,
                        source: ROOT_NODE,
                    },
                ),
            ],
        )
        .await;
        stored(&repository, &state).await;
        let refused = Arc::new(
            RepositoryContext::new(
                crate::helper::default_repository_creation_args(
                    repository.immutable_store(),
                    repository
                        .try_mutable_store_arc()
                        .expect("a test repository carries a write token"),
                )
                .with_id(repository.id),
            )
            .with_link_read(Arc::new(|_| false)),
        );

        let host = UnmountedPrefetch(Unmounted::new(refused.clone(), state.clone()));
        assert!(matches!(
            resolve(&host, "vendor/lib/lib.txt", false).await,
            Resolved::Skipped
        ));
        assert!(matches!(
            resolve(&host, "vendor/lib", true).await,
            Resolved::Skipped
        ));

        let (files, failed) = walked(&refused, &state).await;
        assert_eq!(files, vec![("b.txt".to_string(), repository.id)]);
        assert!(failed.is_empty(), "{failed:?}");
    })
    .await;
}

/// What a walk of `state`'s whole tree hands on: the path of each file with the repository that
/// holds it, sorted, and the path of each part of the tree it failed to walk.
async fn walked(
    repository: &Arc<RepositoryContext>,
    state: &Arc<State>,
) -> (Vec<(String, RepositoryId)>, Vec<String>) {
    walked_with_layers(repository, state, Vec::new()).await
}

/// [`walked`], of an instance whose layers are `layers`.
async fn walked_with_layers(
    repository: &Arc<RepositoryContext>,
    state: &Arc<State>,
    layers: Vec<Layer>,
) -> (Vec<(String, RepositoryId)>, Vec<String>) {
    let (files, mut handed) = tokio::sync::mpsc::channel(64);
    let walk = walk_files(
        repository.clone(),
        state.clone(),
        layers,
        Arc::new(|| false),
        files,
    );
    let collect = async {
        let (mut found, mut failed) = (Vec::new(), Vec::new());
        while let Some(walked) = handed.recv().await {
            match walked {
                Walked::File(file) => found.push((file.path.to_string(), file.repository.id)),
                Walked::Failed { path, .. } => failed.push(path.to_string()),
            }
        }
        found.sort();
        (found, failed)
    };
    let (walk, collected) = tokio::join!(walk, collect);
    walk.expect("walking the tree");
    collected
}

/// **A walk that hands files on asks the view about a file as a file**: a rule that names
/// directories keeps a file of the same name, and a file the view excludes stays excluded where a
/// rule re-includes other files below its directory.
#[tokio::test]
async fn a_walk_of_every_file_keeps_to_the_view_for_files() {
    in_context(async {
        let repository = writable_test_repository().await;
        let state = revision_state(
            &repository,
            &[
                ("docs/guide.txt", Held::File(b"guide")),
                ("samples/docs", Held::File(b"a file named docs")),
                ("content/notes.txt", Held::File(b"notes")),
                ("content/deep/held.uasset", Held::File(b"asset")),
                ("b.txt", Held::File(b"b")),
            ],
        )
        .await;
        stored(&repository, &state).await;
        let viewed = Arc::new(RepositoryContext::new(
            crate::helper::default_repository_creation_args(
                repository.immutable_store(),
                repository
                    .try_mutable_store_arc()
                    .expect("a test repository carries a write token"),
            )
            .with_id(repository.id)
            .with_filter(Arc::new(crate::helper::test_filter(
                &[],
                &["docs/", "/content/*", "!/content/**/*.uasset"],
            ))),
        ));

        let (files, failed) = walked(&viewed, &state).await;

        assert!(failed.is_empty(), "{failed:?}");
        let paths: Vec<&str> = files.iter().map(|(path, _)| path.as_str()).collect();
        assert_eq!(
            paths,
            vec!["b.txt", "content/deep/held.uasset", "samples/docs"]
        );
    })
    .await;
}

/// **A walk that hands files on enters the links it reaches**, and hands each linked file on
/// with the repository the link mounts, which is the one that holds its content.
#[tokio::test]
async fn a_walk_of_every_file_enters_links() {
    in_context(async {
        let repository = writable_test_repository().await;
        let linked_id = RepositoryId::from([7; 16]);
        let linked = repository.to_link_context(linked_id).await;
        let linked_state = revision_state(
            &linked,
            &[
                ("lib.txt", Held::File(b"lib")),
                ("src/deep.txt", Held::File(b"deep")),
            ],
        )
        .await;
        let pin = stored(&linked, &linked_state).await;
        let state = revision_state(
            &repository,
            &[
                ("b.txt", Held::File(b"b")),
                (
                    "vendor/lib",
                    Held::LinkTo {
                        repository: linked_id,
                        pin,
                        source: ROOT_NODE,
                    },
                ),
            ],
        )
        .await;
        stored(&repository, &state).await;

        let (files, failed) = walked(&repository, &state).await;

        assert_eq!(
            files,
            vec![
                ("b.txt".to_string(), repository.id),
                ("vendor/lib/lib.txt".to_string(), linked_id),
                ("vendor/lib/src/deep.txt".to_string(), linked_id),
            ]
        );
        assert!(failed.is_empty(), "{failed:?}");
    })
    .await;
}

/// **A walk that hands files on keeps to the view below a link and at its mount**: a linked
/// file the view excludes by its path in the instance is not handed on, and a link whose mount
/// the view excludes is not entered and fails nothing.
#[tokio::test]
async fn a_walk_of_every_file_keeps_to_the_view_across_links() {
    in_context(async {
        let repository = writable_test_repository().await;
        let linked_id = RepositoryId::from([7; 16]);
        let linked = repository.to_link_context(linked_id).await;
        let linked_state = revision_state(
            &linked,
            &[
                ("lib.txt", Held::File(b"lib")),
                ("src/deep.txt", Held::File(b"deep")),
            ],
        )
        .await;
        let pin = stored(&linked, &linked_state).await;
        let link = Held::LinkTo {
            repository: linked_id,
            pin,
            source: ROOT_NODE,
        };
        let state = revision_state(
            &repository,
            &[
                ("b.txt", Held::File(b"b")),
                ("vendor/lib", link),
                ("hidden/lib", link),
            ],
        )
        .await;
        stored(&repository, &state).await;
        let viewed = Arc::new(RepositoryContext::new(
            crate::helper::default_repository_creation_args(
                repository.immutable_store(),
                repository
                    .try_mutable_store_arc()
                    .expect("a test repository carries a write token"),
            )
            .with_id(repository.id)
            .with_filter(Arc::new(crate::helper::test_filter(
                &[],
                &["/vendor/lib/src/", "/hidden/"],
            ))),
        ));

        let (files, failed) = walked(&viewed, &state).await;

        assert_eq!(
            files,
            vec![
                ("b.txt".to_string(), repository.id),
                ("vendor/lib/lib.txt".to_string(), linked_id),
            ]
        );
        assert!(failed.is_empty(), "{failed:?}");
    })
    .await;
}

/// **A link whose tree cannot be loaded is handed on as failed, and the walk goes on** with the
/// rest of the tree.
#[tokio::test]
async fn a_link_that_cannot_be_walked_fails_alone() {
    in_context(async {
        let repository = writable_test_repository().await;
        let state = revision_state(
            &repository,
            &[
                ("b.txt", Held::File(b"b")),
                (
                    "vendor/lib",
                    Held::LinkTo {
                        repository: RepositoryId::from([7; 16]),
                        pin: lore_storage::hash::hash_slice(b"a revision no store holds"),
                        source: ROOT_NODE,
                    },
                ),
            ],
        )
        .await;
        stored(&repository, &state).await;

        let (files, failed) = walked(&repository, &state).await;

        assert_eq!(files, vec![("b.txt".to_string(), repository.id)]);
        assert_eq!(failed, vec!["vendor/lib".to_string()]);
    })
    .await;
}

/// The entries of `b`, which a walk of every file reaches after a root entry the test adds after
/// them: the files `b/f1` and `b/f2`, walked in that order, then the directory `b/e`, which holds
/// `b/e/g`.
fn entries_walked_last<'a>() -> Vec<(&'a str, Held<'a>)> {
    vec![
        ("b/e/g", Held::Directory),
        ("b/f2", Held::File(b"f2")),
        ("b/f1", Held::File(b"f1")),
    ]
}

/// Walks every file of `state`, whose entries end with [`entries_walked_last`], with each file
/// waiting for room in a channel of one, and answers what the walk walked. The walk is told to
/// stop at the first time it asks once `store` holds a read: past `b/f2`, which waits until the
/// store holds one. The store's held reads are released once the walk has been told to stop, and
/// the walk must not have returned before.
async fn walked_past_a_held_read(
    repository: &Arc<RepositoryContext>,
    state: &Arc<State>,
    store: &Arc<crate::paged_remote::CountingStore>,
) -> Result<WarmedTree, CloneError> {
    let (stop, told) = store.stop_once_held(1);
    let (files, mut handed) = tokio::sync::mpsc::channel(1);
    let mut walk = std::pin::pin!(walk_files(
        repository.clone(),
        state.clone(),
        Vec::new(),
        stop,
        files,
    ));

    let returned = tokio::time::timeout(std::time::Duration::from_secs(30), async {
        tokio::select! {
            biased;
            _ = walk.as_mut() => true,
            () = async {
                until(|| store.most_held() > 0).await;
                let _first = handed.recv().await;
                until(|| told.load(Ordering::SeqCst)).await;
            } => false,
        }
    })
    .await;
    assert_eq!(
        returned,
        Ok(false),
        "the walk returned with a load of it in flight"
    );
    store.release_reads();
    tokio::time::timeout(std::time::Duration::from_secs(30), walk)
        .await
        .expect("the walk ends")
}

/// **A walk of every file that stops returns once the block loads it started have ended**: told
/// to stop while the store holds the load of the block that holds the entries of `a`, the walk
/// returns only once that load has ended, and counts its block.
#[tokio::test]
async fn a_walk_of_every_file_that_stops_returns_once_its_block_loads_end() {
    in_context(async {
        let (stores, store) = crate::paged_remote::counted_client_stores().await;
        let repository = stores.writer.clone();
        let entries_of_a: Vec<String> = (0..BLOCK_NODE_COUNT)
            .map(|entry| format!("a/{entry:04}"))
            .collect();
        let mut held = entries_walked_last();
        held.extend(
            entries_of_a
                .iter()
                .map(|path| (path.as_str(), Held::Directory)),
        );
        let written = revision_state(&repository, &held).await;
        let revision = stored(&repository, &written).await;
        drop(written);
        let (state, blocks) = read_anew(&repository, revision).await;
        assert_eq!(blocks.len(), 2, "the tree fills two node blocks");
        store.hold_reads_of([blocks[1]]);

        let walked = walked_past_a_held_read(&repository, &state, &store)
            .await
            .expect("walking the tree");

        assert_eq!(walked.blocks, 2);
    })
    .await;
}

/// **A walk of every file that stops returns once the walk of a linked tree it started has
/// ended**: told to stop while the store holds the load of the revision a link mounts, the walk
/// returns only once that load has ended.
#[tokio::test]
async fn a_walk_of_every_file_that_stops_returns_once_its_linked_tree_loads_end() {
    in_context(async {
        let (stores, store) = crate::paged_remote::counted_client_stores().await;
        let repository = stores.writer.clone();
        let linked_id = RepositoryId::from([7; 16]);
        let linked = repository.to_link_context(linked_id).await;
        let linked_state = revision_state(&linked, &[("lib.txt", Held::File(b"lib"))]).await;
        let pin = stored(&linked, &linked_state).await;
        let mut held = entries_walked_last();
        held.push((
            "vendor",
            Held::LinkTo {
                repository: linked_id,
                pin,
                source: ROOT_NODE,
            },
        ));
        let state = revision_state(&repository, &held).await;
        stored(&repository, &state).await;
        store.hold_reads_of([pin]);

        walked_past_a_held_read(&repository, &state, &store)
            .await
            .expect("walking the tree");
    })
    .await;
}

/// **A walk of every file loads the trees its links mount within its cap on loads in flight**:
/// with more links than the cap, no more linked revisions load at once than node blocks may.
#[tokio::test]
async fn a_walk_of_every_file_loads_linked_trees_within_its_cap() {
    /// The loads a warm-up walk keeps in flight (`WARM_BLOCK_LOADS`).
    const CAP: usize = 64;
    in_context(async {
        let (stores, store) = crate::paged_remote::counted_client_stores().await;
        let repository = stores.writer.clone();
        let linked_id = RepositoryId::from([7; 16]);
        let linked = repository.to_link_context(linked_id).await;
        let mut pins = Vec::new();
        for link in 0..CAP + 8 {
            let content = format!("lib {link}");
            let linked_state =
                revision_state(&linked, &[("lib.txt", Held::File(content.as_bytes()))]).await;
            pins.push(stored(&linked, &linked_state).await);
        }
        let paths: Vec<String> = (0..pins.len())
            .map(|link| format!("vendor/{link:02}"))
            .collect();
        let held: Vec<(&str, Held<'_>)> = paths
            .iter()
            .zip(&pins)
            .map(|(path, &pin)| {
                let link = Held::LinkTo {
                    repository: linked_id,
                    pin,
                    source: ROOT_NODE,
                };
                (path.as_str(), link)
            })
            .collect();
        let state = revision_state(&repository, &held).await;
        stored(&repository, &state).await;
        store.hold_reads_of(pins.iter().copied());

        let loading = async {
            until(|| store.most_held() >= CAP).await;
            // Every task that is to load a linked revision without a permit reaches the store.
            for _ in 0..1000 {
                tokio::task::yield_now().await;
            }
            let most = store.most_held();
            store.release_reads();
            most
        };
        let ((files, failed), most) = tokio::join!(walked(&repository, &state), loading);

        assert_eq!(most, CAP);
        assert_eq!(files.len(), pins.len());
        assert!(failed.is_empty(), "{failed:?}");
    })
    .await;
}

/// **A directory whose entries a walk of every file cannot read is handed on as failed, and the
/// walk goes on**, as a prefetch of a recording goes on past a path that fails.
#[tokio::test]
async fn a_node_block_that_cannot_be_loaded_fails_its_directory_alone() {
    in_context(async {
        let (stores, store) = crate::paged_remote::counted_client_stores().await;
        let repository = stores.writer.clone();
        let paths = more_than_a_block();
        let held: Vec<(&str, Held<'_>)> = paths
            .iter()
            .map(|path| (path.as_str(), Held::File(b"x")))
            .collect();
        let written = revision_state(&repository, &held).await;
        let revision = stored(&repository, &written).await;
        drop(written);
        let state = with_second_block_unreadable(&repository, &store, revision).await;

        let (files, failed) = walked(&repository, &state).await;

        assert_eq!(failed, vec!["big".to_string()]);
        // The chain of the entries of `big` starts in the block the store fails.
        assert_eq!(files, vec![("b.txt".to_string(), repository.id)]);
    })
    .await;
}

/// **A linked tree fails as the revision's own does**: a directory of it whose entries the walk
/// cannot read is handed on as failed, not the link, and the walk goes on in both trees.
#[tokio::test]
async fn a_node_block_of_a_linked_tree_that_cannot_be_loaded_fails_its_directory_alone() {
    in_context(async {
        let (stores, store) = crate::paged_remote::counted_client_stores().await;
        let repository = stores.writer.clone();
        let linked_id = RepositoryId::from([7; 16]);
        let linked = repository.to_link_context(linked_id).await;
        let paths = more_than_a_block();
        let held: Vec<(&str, Held<'_>)> = paths
            .iter()
            .map(|path| (path.as_str(), Held::File(b"x")))
            .collect();
        let written = revision_state(&linked, &held).await;
        let pin = stored(&linked, &written).await;
        drop(written);
        let state = revision_state(
            &repository,
            &[
                ("own.txt", Held::File(b"own")),
                (
                    "vendor/lib",
                    Held::LinkTo {
                        repository: linked_id,
                        pin,
                        source: ROOT_NODE,
                    },
                ),
            ],
        )
        .await;
        stored(&repository, &state).await;
        with_second_block_unreadable(&linked, &store, pin).await;

        let (files, failed) = walked(&repository, &state).await;

        assert_eq!(failed, vec!["vendor/lib/big".to_string()]);
        assert_eq!(
            files,
            vec![
                ("own.txt".to_string(), repository.id),
                ("vendor/lib/b.txt".to_string(), linked_id),
            ]
        );
    })
    .await;
}

/// **The shared task fetches a file a link serves as it fetches the revision's own**: through a
/// session of the repository that serves it, so with none, as without a remote, each counts as
/// failed and none counts for the caller. The first carries why the repository has no session,
/// and the next carries no cause of its own.
#[tokio::test]
async fn a_linked_file_is_fetched_by_the_task_that_fetches_the_revisions_own() {
    in_context(async {
        let repository = writable_test_repository().await;
        let linked_id = RepositoryId::from([7; 16]);
        let linked = repository.to_link_context(linked_id).await;
        let linked_state = revision_state(
            &linked,
            &[
                ("lib.txt", Held::File(b"lib")),
                ("held.txt", Held::File(b"held")),
            ],
        )
        .await;
        let pin = stored(&linked, &linked_state).await;
        let state = revision_state(
            &repository,
            &[(
                "vendor/lib",
                Held::LinkTo {
                    repository: linked_id,
                    pin,
                    source: ROOT_NODE,
                },
            )],
        )
        .await;
        stored(&repository, &state).await;
        let host = Arc::new(UnmountedPrefetch(Unmounted::new(repository, state)));
        let (failures, mut failed) = tokio::sync::mpsc::channel(8);
        let plan = PrefetchPlan {
            tree: TreePrefetch::Off,
            recording: Some(Recording {
                source: "recording".into(),
                paths: vec![
                    RecordedPath {
                        path: node("vendor/lib/lib.txt"),
                        directory: false,
                    },
                    RecordedPath {
                        path: node("vendor/lib/held.txt"),
                        directory: false,
                    },
                ],
                blocks: Vec::new(),
            }),
        };
        let files = Arc::new(AtomicU64::new(0));
        let watch = Watch {
            failures,
            files: files.clone(),
        };

        let warmed = prefetch::run(&host, plan, watch, UnmountedPrefetch::resolve_recorded)
            .await
            .expect("the warm-up ran to its end");
        let mut reported = Vec::new();
        while let Some(failed) = failed.recv().await {
            reported.push((failed.path.to_string(), failed.error.is_some()));
        }

        assert_eq!(warmed.recording.files, 2);
        assert_eq!(warmed.recording.failed, 2);
        assert_eq!(files.load(Ordering::Relaxed), 0);
        assert_eq!(
            reported,
            vec![
                ("vendor/lib/lib.txt".to_string(), true),
                ("vendor/lib/held.txt".to_string(), false)
            ]
        );
    })
    .await;
}

/// **A walk of every file enters the layers it is given as it enters links**: each at its
/// current revision, from its source path, with the repository the layer draws from. A layer
/// whose path the revision holds is not walked, and one whose tree cannot be loaded is handed on
/// as failed while the walk goes on.
#[tokio::test]
async fn a_walk_of_every_file_enters_the_layers_it_is_given() {
    in_context(async {
        let repository = writable_test_repository().await;
        let layered_id = RepositoryId::from([9; 16]);
        let layered = repository.to_layer_context(layered_id).await;
        let layered_state = revision_state(
            &layered,
            &[
                ("src/extra.txt", Held::File(b"extra")),
                ("src/deep/more.txt", Held::File(b"more")),
                ("elsewhere/not-drawn.txt", Held::File(b"no")),
            ],
        )
        .await;
        let current = stored(&layered, &layered_state).await;
        let state = revision_state(
            &repository,
            &[("b.txt", Held::File(b"b")), ("dir/a.txt", Held::File(b"a"))],
        )
        .await;
        stored(&repository, &state).await;
        let layer = |target_path: &str, current| Layer {
            target_path: target_path.to_string(),
            source_path: "src".to_string(),
            repository: layered_id,
            current,
            ..Layer::default()
        };
        let layers = vec![
            layer("layers/extra", current),
            // The revision holds this path, so its own tree is walked there.
            layer("dir", current),
            layer(
                "layers/broken",
                lore_storage::hash::hash_slice(b"a revision no store holds"),
            ),
        ];

        let (files, failed) = walked_with_layers(&repository, &state, layers).await;

        assert_eq!(
            files,
            vec![
                ("b.txt".to_string(), repository.id),
                ("dir/a.txt".to_string(), repository.id),
                ("layers/extra/deep/more.txt".to_string(), layered_id),
                ("layers/extra/extra.txt".to_string(), layered_id),
            ]
        );
        assert_eq!(failed, vec!["layers/broken".to_string()]);
    })
    .await;
}

/// **A prefetch that fails after its begin event still sends its end event**, which says the
/// prefetch is not complete, so that a caller that saw it begin sees it end. Here the repository
/// has no remote to fetch from.
#[tokio::test]
async fn a_prefetch_that_fails_after_it_began_still_ends() {
    let ended = Arc::new(parking_lot::Mutex::new(Vec::new()));
    let callback: LoreEventCallback = {
        let ended = ended.clone();
        Some(Box::new(move |event: &LoreEvent| match event {
            LoreEvent::RepositoryPrefetchBegin(_) => ended.lock().push(None),
            LoreEvent::RepositoryPrefetchEnd(end) => ended.lock().push(Some(end.complete)),
            _ => {}
        }))
    };
    let execution = Arc::new(ExecutionContext::new_client(
        LoreGlobalArgs::default(),
        EventDispatcher::new(callback),
    ));

    let outcome = Box::pin(LORE_CONTEXT.scope(execution.clone(), async {
        let (repository, state) = revision().await;
        let options = PrefetchOptions {
            revision: None,
            recording: None,
            all: true,
        };
        command::run(repository, state.revision(), None, &options).await
    }))
    .await;
    execution.dispatcher.drain().await;

    let error = outcome.expect_err("nothing was fetched");
    assert!(error.is_no_remote(), "{error:?}");
    assert_eq!(*ended.lock(), vec![None, Some(0)]);
}

/// **A prefetch that skips a recorded path and fetches the rest is complete**: a path the
/// revision does not hold is counted as skipped, fails nothing, and leaves the end event's
/// `complete` set.
#[tokio::test]
async fn a_prefetch_that_skips_a_recorded_path_is_complete() {
    let ended = Arc::new(parking_lot::Mutex::new(Vec::new()));
    let callback: LoreEventCallback = {
        let ended = ended.clone();
        Some(Box::new(move |event: &LoreEvent| {
            if let LoreEvent::RepositoryPrefetchEnd(end) = event {
                ended
                    .lock()
                    .push((end.complete, end.count.files, end.count.skipped));
            }
        }))
    };
    let execution = Arc::new(ExecutionContext::new_client(
        LoreGlobalArgs::default(),
        EventDispatcher::new(callback),
    ));

    let outcome = Box::pin(LORE_CONTEXT.scope(execution.clone(), async {
        let source = writable_test_repository().await;
        let stores = client_stores().await;
        let state = State::new();
        let content = b"the content of the held file";
        store_content(&source, content).await;
        let file = Node {
            flags: NodeFlags::File.bits(),
            name_hash: lore_storage::hash::hash_string("held.bin"),
            address: address_of(content),
            size: content.len() as u64,
            ..Default::default()
        };
        crate::state::add(&state, &stores.writer, ROOT_NODE, file, "held.bin").await;
        let revision = stored(&stores.writer, &state).await;
        let client = client_on_storage(
            &stores,
            Arc::new(PagedRemote::new(
                crate::helper::in_memory::branch_id(),
                revision,
            )),
            vec![serving_remote(&source, Serving::default())],
        );
        let recording = files_recorded(&["held.bin", "absent.bin"]).recording;
        let options = PrefetchOptions {
            revision: None,
            recording: None,
            all: false,
        };
        command::run(client, revision, recording, &options).await
    }))
    .await;
    execution.dispatcher.drain().await;

    outcome.expect("a skipped path fails nothing");
    assert_eq!(*ended.lock(), vec![(1, 1, 1)]);
}

/// **Layers that cannot be listed fail a prefetch of every file as one item**, and the walk
/// goes on with none, where it used to go on as though the instance had no layers. A repository
/// that is no instance, and an instance with no layer configuration, have no layers to list.
#[tokio::test]
async fn layers_that_cannot_be_listed_are_a_failed_item() {
    /// A layer configuration that lists no layers where it must.
    #[derive(serde::Serialize)]
    struct NotLayers {
        layers: u32,
    }

    in_context(async {
        let (no_instance, _) = revision().await;
        let listed = command::instance_layers(&no_instance).await;
        assert!(listed.is_ok_and(|layers| layers.is_empty()));

        let directory = TempDir::new("lore-prefetch-layers-");
        // An instance over the stores of a repository that can store a revision.
        let stores = writable_test_repository().await;
        let state = revision_state(&stores, &[]).await;
        stored(&stores, &state).await;
        let instance = Arc::new(RepositoryContext::new(
            default_repository_creation_args(
                stores.immutable_store(),
                stores.mutable_store.clone(),
            )
            .with_id(stores.id)
            .with_path(directory.path()),
        ));
        let listed = command::instance_layers(&instance).await;
        assert!(listed.is_ok_and(|layers| layers.is_empty()));

        let layers = layer_config_path(&instance).expect("the layer configuration's path");
        std::fs::create_dir_all(layers.parent().expect("the instance's Lore directory"))
            .expect("making the instance's Lore directory");
        lore_revision::util::config::save(&NotLayers { layers: 7 }, &layers)
            .await
            .expect("writing a layer configuration");
        let tally = Arc::new(Tally::default());
        let failures = Failures::start(tally.clone());

        assert!(command::instance_layers(&instance).await.is_err());
        command::fetch_every_file(&instance, &state, &failures).await;
        failures.finish().await.expect("every failure was reported");

        assert_eq!(tally.failed.load(Ordering::Relaxed), 1);
        assert!(tally.failure.lock().is_some());
    })
    .await;
}

/// **Severity, not arrival order, picks the failure a prefetch ends with**: a failure the caller
/// can fix, then one of the store or the remote, then a request to retry, then a lookup that
/// missed, however the miss arrived.
#[test]
fn a_failed_item_ranks_by_severity() {
    use lore_base::error::*;
    let caller_fixable = PrefetchError::from(InvalidArguments {
        reason: "a bad argument".to_string(),
    });
    let internal = PrefetchError::internal("a store failure");
    let retryable = PrefetchError::from(SlowDown);
    let misses = [
        PrefetchError::from(AddressNotFound { address: [0u8; 48] }),
        PrefetchError::from(PayloadNotFound { hash: [0u8; 32] }),
        PrefetchError::from(NotFound),
        PrefetchError::from(NoRemote),
    ];

    assert!(command::severity(&caller_fixable) > command::severity(&internal));
    assert!(command::severity(&internal) > command::severity(&retryable));
    assert!(command::severity(&PrefetchError::from(Disconnected)) > command::severity(&retryable));
    for miss in misses {
        assert!(
            command::severity(&retryable) > command::severity(&miss),
            "{miss} outranks a retry"
        );
    }
}

/// **Recorded paths below one link read one copy of the link's tree**: a warm-up opens the
/// repository and state a link mounts once, and resolves each path at or below the link in them.
#[tokio::test]
async fn recorded_paths_below_a_link_share_its_tree() {
    in_context(async {
        let repository = writable_test_repository().await;
        let linked_id = RepositoryId::from([7; 16]);
        let linked = repository.to_link_context(linked_id).await;
        let linked_state = revision_state(
            &linked,
            &[
                ("lib.txt", Held::File(b"lib")),
                ("src/deep.txt", Held::File(b"deep")),
            ],
        )
        .await;
        let pin = stored(&linked, &linked_state).await;
        let state = revision_state(
            &repository,
            &[(
                "vendor/lib",
                Held::LinkTo {
                    repository: linked_id,
                    pin,
                    source: ROOT_NODE,
                },
            )],
        )
        .await;
        stored(&repository, &state).await;
        let served = Unmounted::new(repository, state);
        let found = async |path: &str, directory: bool| {
            let recorded = RecordedPath {
                path: node(path),
                directory,
            };
            served
                .recorded_node(&recorded)
                .await
                .ok()
                .flatten()
                .expect("the link mounts the path")
        };

        let file = found("vendor/lib/lib.txt", false).await;
        let deep = found("vendor/lib/src/deep.txt", false).await;
        let mount = found("vendor/lib", true).await;

        assert!(file.linked && deep.linked && mount.linked);
        assert!(Arc::ptr_eq(file.held.state(), deep.held.state()));
        assert!(Arc::ptr_eq(file.held.state(), mount.held.state()));
        assert!(Arc::ptr_eq(file.held.repository(), deep.held.repository()));
    })
    .await;
}

/// A plan that warms the files at `paths` and no tree.
fn files_recorded(paths: &[&str]) -> PrefetchPlan {
    PrefetchPlan {
        tree: TreePrefetch::Off,
        recording: Some(Recording {
            source: "recording".into(),
            paths: paths
                .iter()
                .map(|path| RecordedPath {
                    path: node(path),
                    directory: false,
                })
                .collect(),
            blocks: Vec::new(),
        }),
    }
}

/// A host whose warm-up ends at its first recorded path: its mount stops the warm-up there, as
/// an unmount does.
struct Interrupted {
    served: Arc<Unmounted>,
    tasks: PrefetchTasks,
}

impl PrefetchHost for Interrupted {
    type Served = Unmounted;

    fn prefetch_tasks(&self) -> &PrefetchTasks {
        &self.tasks
    }

    fn prefetch_served(&self) -> Arc<Unmounted> {
        self.served.clone()
    }

    fn read_context(&self) -> ReadContext<'_> {
        ReadContext::WhereNone(None)
    }
}

impl Interrupted {
    /// Resolves no path: stops the warm-up's tasks, as an unmount does.
    async fn resolve_recorded(&self, _: &Unmounted, _: &RecordedPath) -> Resolved {
        self.tasks.stop();
        std::future::pending().await
    }
}

/// **A warm-up that an unmount stops fails its prefetch as cancelled**, and counts no item as
/// failed.
#[tokio::test]
async fn a_warm_up_that_an_unmount_stops_ends_its_prefetch_as_cancelled() {
    in_context(async {
        let (repository, state) = revision().await;
        let host = Arc::new(Interrupted {
            served: Unmounted::new(repository, state),
            tasks: PrefetchTasks::default(),
        });
        let tally = Arc::new(Tally::default());
        let failures = Failures::start(tally.clone());

        let unmounted = command::warm(
            &host,
            files_recorded(&["b.txt"]),
            &failures,
            Interrupted::resolve_recorded,
        )
        .await;
        failures.finish().await.expect("every failure was reported");

        assert!(unmounted.is_err_and(|error| error.is_cancelled()));
        assert_eq!(tally.failed.load(Ordering::Relaxed), 0);
    })
    .await;
}

/// A host whose lookups never answer: it says when the first is asked.
struct Unanswered {
    served: Arc<Unmounted>,
    tasks: PrefetchTasks,
    asked: tokio::sync::Notify,
}

impl PrefetchHost for Unanswered {
    type Served = Unmounted;

    fn prefetch_tasks(&self) -> &PrefetchTasks {
        &self.tasks
    }

    fn prefetch_served(&self) -> Arc<Unmounted> {
        self.served.clone()
    }

    fn read_context(&self) -> ReadContext<'_> {
        ReadContext::WhereNone(None)
    }
}

impl Unanswered {
    /// Resolves no path: says the lookup was asked, and never answers.
    async fn resolve_recorded(&self, _: &Unmounted, _: &RecordedPath) -> Resolved {
        self.asked.notify_one();
        std::future::pending().await
    }
}

/// **A warm-up a caller waits for stops when the caller stops waiting**, as the work of any
/// command stops with the call that runs it. Here the caller leaves while a lookup is
/// unanswered, and the host is left with no warm-up running.
#[tokio::test]
async fn a_warm_up_whose_caller_stops_waiting_stops() {
    in_context(async {
        let (repository, state) = revision().await;
        let host = Arc::new(Unanswered {
            served: Unmounted::new(repository, state),
            tasks: PrefetchTasks::default(),
            asked: tokio::sync::Notify::new(),
        });
        let (failures, _failed) = tokio::sync::mpsc::channel(8);
        let watch = Watch {
            failures,
            files: Arc::default(),
        };

        {
            let mut waiting = Box::pin(prefetch::run(
                &host,
                files_recorded(&["b.txt"]),
                watch,
                Unanswered::resolve_recorded,
            ));
            tokio::select! {
                _ = &mut waiting => panic!("a warm-up whose lookup never answers ended"),
                () = host.asked.notified() => {}
            }
            assert!(host.tasks.running());
        }

        tokio::time::timeout(std::time::Duration::from_secs(10), host.tasks.finished())
            .await
            .expect("the warm-up stops with its caller");
    })
    .await;
}

/// **Every item a warm-up counts as failed is counted for the caller, and one cause ends the
/// prefetch for all that share it.** Here the repository has no remote, so neither recorded
/// file's content can be fetched: the first fails with that, and the second is counted beside it.
#[tokio::test]
async fn files_that_fail_for_one_cause_are_counted_and_end_the_prefetch_with_it() {
    in_context(async {
        let (repository, state) = revision().await;
        let host = Arc::new(UnmountedPrefetch(Unmounted::new(repository, state)));
        let tally = Arc::new(Tally::default());
        let failures = Failures::start(tally.clone());

        let warmed = command::warm(
            &host,
            files_recorded(&["dir/a.txt", "b.txt"]),
            &failures,
            UnmountedPrefetch::resolve_recorded,
        )
        .await
        .expect("the warm-up ran to its end");
        failures.finish().await.expect("every failure was reported");

        assert_eq!(warmed.recording.failed, 2);
        assert_eq!(tally.failed.load(Ordering::Relaxed), 2);
        assert_eq!(tally.files.load(Ordering::Relaxed), 0);
        let failure = tally.failure.lock().take().expect("the prefetch failed");
        assert!(failure.is_no_remote(), "{failure:?}");
    })
    .await;
}

/// **Each part of a warm-up that ends before its work did is a failed item**, the second as the
/// first. Here the store fails every read, so the fetch of the recorded blocks and the fetch of
/// the tree's blocks both end at the list of block addresses.
#[tokio::test]
async fn each_part_of_a_warm_up_that_fails_is_counted() {
    in_context(async {
        let (stores, store) = crate::paged_remote::counted_client_stores().await;
        let repository = stores.writer.clone();
        let written = revision_state(&repository, &[("b.txt", Held::File(b"b"))]).await;
        let revision = stored(&repository, &written).await;
        drop(written);
        let state = State::deserialize(repository.clone(), revision)
            .await
            .expect("reading the stored revision");
        store.fail_reads();
        let host = Arc::new(UnmountedPrefetch(Unmounted::new(repository, state)));
        let tally = Arc::new(Tally::default());
        let failures = Failures::start(tally.clone());
        let plan = PrefetchPlan {
            tree: TreePrefetch::Blocks,
            recording: Some(Recording {
                source: "recorded".into(),
                paths: Vec::new(),
                blocks: vec![0],
            }),
        };

        let warmed = command::warm(&host, plan, &failures, UnmountedPrefetch::resolve_recorded)
            .await
            .expect("the warm-up ran to its end");
        failures.finish().await.expect("every failure was reported");

        assert_eq!(warmed.recording.failed, 0);
        assert_eq!(tally.failed.load(Ordering::Relaxed), 2);
    })
    .await;
}

/// **A prefetch of every file leaves the walk of the tree to its fetch of file content**: a
/// setting that walks the tree fetches it by block there, and any other setting stands.
#[test]
fn a_prefetch_of_every_file_does_not_walk_the_tree_twice() {
    let levels = TreePrefetch::Levels(std::num::NonZeroU32::new(2).expect("two is not zero"));
    for (setting, all, part) in [
        (levels, true, TreePrefetch::Blocks),
        (TreePrefetch::View, true, TreePrefetch::Blocks),
        (TreePrefetch::Blocks, true, TreePrefetch::Blocks),
        (TreePrefetch::Off, true, TreePrefetch::Off),
        (levels, false, levels),
        (TreePrefetch::View, false, TreePrefetch::View),
    ] {
        assert_eq!(command::tree_part(setting, all), part, "{setting:?}, {all}");
    }
}

/// **The prefetch events leave the event its size**: none carries more than the largest event
/// before them, so a caller built against an earlier `lore.h` reads events of the size it knows.
#[test]
fn a_prefetch_event_is_no_larger_than_the_largest_earlier_event() {
    let earlier = size_of::<lore_revision::commit::LoreRevisionCommitStatsEventData>();
    for (event, size) in [
        (
            "begin",
            size_of::<command::LoreRepositoryPrefetchBeginEventData>(),
        ),
        (
            "progress",
            size_of::<command::LoreRepositoryPrefetchProgressEventData>(),
        ),
        (
            "item failed",
            size_of::<command::LoreRepositoryPrefetchItemFailedEventData>(),
        ),
        (
            "many failed",
            size_of::<command::LoreRepositoryPrefetchManyFailedEventData>(),
        ),
        (
            "end",
            size_of::<command::LoreRepositoryPrefetchEndEventData>(),
        ),
    ] {
        assert!(
            size <= earlier,
            "the {event} event holds {size} bytes of {earlier}"
        );
    }
}

/// What a prefetch's caller heard of its failed items: each path reported by itself, and the
/// counts of each event that says more are failing.
#[derive(Default)]
struct Heard {
    each: Vec<String>,
    many: Vec<(u64, u64)>,
}

/// Runs `prefetch` under an execution context of its own and returns what its events said of
/// failed items.
async fn heard<F: Future>(prefetch: F) -> Heard {
    let heard = Arc::new(parking_lot::Mutex::new(Heard::default()));
    let callback: LoreEventCallback = {
        let heard = heard.clone();
        Some(Box::new(move |event: &LoreEvent| match event {
            LoreEvent::RepositoryPrefetchItemFailed(item) => {
                heard.lock().each.push(item.path.to_string());
            }
            LoreEvent::RepositoryPrefetchManyFailed(many) => {
                heard.lock().many.push((many.failed, many.reported));
            }
            _ => {}
        }))
    };
    let execution = Arc::new(ExecutionContext::new_client(
        LoreGlobalArgs::default(),
        EventDispatcher::new(callback),
    ));
    Box::pin(LORE_CONTEXT.scope(execution.clone(), prefetch)).await;
    execution.dispatcher.drain().await;
    std::mem::take(&mut *heard.lock())
}

/// The failure of the file `index` names, with a cause of its own.
fn failed_file(index: u64) -> Failed {
    Failed::new(
        node(&format!("dir/{index}.txt")),
        PrefetchError::from(lore_base::error::NotFound),
    )
}

/// **A prefetch reports its first failed items one by one, and then says once that more are
/// failing**: past [`FAILURES_REPORTED_EACH`] it names no further item, and counts every one.
#[tokio::test]
async fn failed_items_past_the_limit_are_counted_and_not_reported_each() {
    let tally = Arc::new(Tally::default());
    let past = 5;

    let heard = heard(async {
        let failures = Failures::start(tally.clone());
        for index in 0..FAILURES_REPORTED_EACH + past {
            failures.fail(failed_file(index)).await;
        }
        failures.finish().await.expect("every failure was reported");
    })
    .await;

    let each: Vec<String> = (0..FAILURES_REPORTED_EACH)
        .map(|index| format!("dir/{index}.txt"))
        .collect();
    assert_eq!(heard.each, each);
    assert_eq!(
        heard.many,
        vec![(FAILURES_REPORTED_EACH + 1, FAILURES_REPORTED_EACH)]
    );
    assert_eq!(
        tally.failed.load(Ordering::Relaxed),
        FAILURES_REPORTED_EACH + past
    );
}

/// **A prefetch that fails no more items than it reports one by one reports each and nothing
/// else.** An item that failed for a cause an earlier one carried is counted, takes no report,
/// and leaves the failure the prefetch ends with as it was.
#[tokio::test]
async fn failed_items_within_the_limit_are_each_reported() {
    let tally = Arc::new(Tally::default());

    let heard = heard(async {
        let failures = Failures::start(tally.clone());
        for index in 0..FAILURES_REPORTED_EACH {
            failures.fail(failed_file(index)).await;
            failures
                .fail(Failed::repeated(node(&format!("below/{index}.txt"))))
                .await;
        }
        failures.finish().await.expect("every failure was reported");
    })
    .await;

    assert_eq!(heard.each.len() as u64, FAILURES_REPORTED_EACH);
    assert!(heard.many.is_empty());
    assert_eq!(
        tally.failed.load(Ordering::Relaxed),
        FAILURES_REPORTED_EACH * 2
    );
    let failure = tally.failure.lock().take().expect("the prefetch failed");
    assert!(failure.is_not_found(), "{failure:?}");
}

/// **Recorded paths below a link whose tree cannot be loaded are reported as the link, once.**
/// Each of them is counted as failed, and none is named by itself.
#[tokio::test]
async fn recorded_paths_below_a_link_that_cannot_be_loaded_are_reported_as_the_link() {
    let tally = Arc::new(Tally::default());

    let heard = heard(async {
        let repository = writable_test_repository().await;
        let state = revision_state(
            &repository,
            &[(
                "vendor/lib",
                Held::LinkTo {
                    repository: RepositoryId::from([7; 16]),
                    pin: lore_storage::hash::hash_slice(b"a revision no store holds"),
                    source: ROOT_NODE,
                },
            )],
        )
        .await;
        stored(&repository, &state).await;
        let host = Arc::new(UnmountedPrefetch(Unmounted::new(repository, state)));
        let failures = Failures::start(tally.clone());
        let recorded = files_recorded(&["vendor/lib/a.txt", "vendor/lib/src/b.txt"]);
        command::warm(
            &host,
            recorded,
            &failures,
            UnmountedPrefetch::resolve_recorded,
        )
        .await
        .expect("the warm-up ran to its end");
        failures.finish().await.expect("every failure was reported");
    })
    .await;

    assert_eq!(heard.each, ["vendor/lib"]);
    assert_eq!(tally.failed.load(Ordering::Relaxed), 2);
}

/// **A warm-up fetches the contents of no more than [`RECORDING_CONTENT_FETCHES`] files at
/// once.** Here a recording names twice that many files, whose contents only the remote holds,
/// and the remote answers no get until the test lets it. The connection's own cap on gets is
/// set above the number of files, so it bounds nothing: the remote comes to hold the cap's
/// worth of gets, holds no more while it answers none, and never held more once every file is
/// fetched.
#[tokio::test]
async fn a_recording_of_more_files_than_fetch_at_once_fetches_them_a_cap_at_a_time() {
    const FILES: usize = 2 * RECORDING_CONTENT_FETCHES;
    in_context(async {
        let source = writable_test_repository().await;
        let stores = client_stores().await;
        let state = State::new();
        let mut names = Vec::with_capacity(FILES);
        for index in 0..FILES {
            let name = format!("{index}.bin");
            let content = format!("the content of file {index}");
            store_content(&source, content.as_bytes()).await;
            let file = Node {
                flags: NodeFlags::File.bits(),
                name_hash: lore_storage::hash::hash_string(&name),
                address: address_of(content.as_bytes()),
                size: content.len() as u64,
                ..Default::default()
            };
            crate::state::add(&state, &stores.writer, ROOT_NODE, file, &name).await;
            names.push(name);
        }
        let revision = stored(&stores.writer, &state).await;
        let answered = Arc::new(tokio::sync::Semaphore::new(0));
        let remote = serving_remote(&source, Serving::permitting(answered.clone()));
        let client = client_on_storage(
            &stores,
            Arc::new(PagedRemote::new(
                crate::helper::in_memory::branch_id(),
                revision,
            )),
            vec![remote.clone()],
        );
        let permits = client
            .remote()
            .await
            .expect("the client has a remote")
            .cache_get_permits(FILES)
            .expect("a cap");
        assert_eq!(
            permits.available_permits(),
            FILES,
            "the test sets its remote's cap before anything caches"
        );
        let host = Arc::new(UnmountedPrefetch(Unmounted::new(client, state)));
        let (failures, _failed) = tokio::sync::mpsc::channel(8);
        let files = Arc::new(AtomicU64::new(0));
        let watch = Watch {
            failures,
            files: files.clone(),
        };
        let paths: Vec<&str> = names.iter().map(String::as_str).collect();

        let (warmed, held) = tokio::time::timeout(std::time::Duration::from_secs(60), async {
            tokio::join!(
                prefetch::run(
                    &host,
                    files_recorded(&paths),
                    watch,
                    UnmountedPrefetch::resolve_recorded
                ),
                async {
                    until(|| remote.in_flight() >= RECORDING_CONTENT_FETCHES).await;
                    // Long enough for a fetch past the cap to reach the remote, were one started.
                    tokio::time::sleep(std::time::Duration::from_millis(15)).await;
                    let held = remote.in_flight();
                    answered.add_permits(FILES);
                    held
                }
            )
        })
        .await
        .expect("the remote comes to hold the cap's worth of gets, and every fetch ends");
        let warmed = warmed.expect("the warm-up ran to its end");

        assert_eq!(held, RECORDING_CONTENT_FETCHES);
        assert_eq!(warmed.recording.failed, 0);
        assert_eq!(files.load(Ordering::Relaxed), FILES as u64);
        assert_eq!(remote.peak(), RECORDING_CONTENT_FETCHES);
    })
    .await;
}

/// **A prefetch reports its progress once each interval while it fetches, and no more once it
/// ends.** Here the work takes three and a half intervals: three progress events carry the
/// count of files fetched so far, and the work's answer comes back.
#[tokio::test(start_paused = true)]
async fn a_running_prefetch_reports_its_progress_each_interval() {
    let reported = Arc::new(parking_lot::Mutex::new(Vec::new()));
    let callback: LoreEventCallback = {
        let reported = reported.clone();
        Some(Box::new(move |event: &LoreEvent| {
            if let LoreEvent::RepositoryPrefetchProgress(progress) = event {
                reported.lock().push(progress.count.files);
            }
        }))
    };
    let execution = Arc::new(ExecutionContext::new_client(
        LoreGlobalArgs::default(),
        EventDispatcher::new(callback),
    ));
    let tally = Tally::default();
    tally.files.store(7, Ordering::Relaxed);

    let answer = LORE_CONTEXT
        .scope(
            execution.clone(),
            command::reporting_progress(&tally, 0, async {
                tokio::time::sleep(PROGRESS_INTERVAL * 7 / 2).await;
                "done"
            }),
        )
        .await;
    execution.dispatcher.drain().await;

    assert_eq!(answer, "done");
    assert_eq!(*reported.lock(), [7, 7, 7]);
}
