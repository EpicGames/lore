// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
//! The SWFS provider's part of the background warm-up: how a recorded path resolves through the
//! tree the mount serves, and when a warm-up counts as superseded.
// Each test drives a mount over its resources and a stored revision, whose future is larger
// than the library's threshold; a test runs it once.
#![allow(clippy::large_futures)]
use std::sync::Arc;

use lore_base::test_util::TempDir;
use lore_revision::fs::prefetch;
use lore_revision::fs::prefetch::PrefetchHost;
use lore_revision::fs::prefetch::PrefetchServed;
use lore_revision::fs::prefetch::Resolved;
use lore_revision::fs::prefetch::Watch;
use lore_revision::fs::swfs::api_interface::SwfsInterface;
use lore_revision::fs::swfs::mount_resources::MountResources;
use lore_revision::fs::swfs::paths::MountPath;
use lore_revision::fs::swfs::prefetch::SwfsPrefetch;
use lore_revision::fs::swfs::served_tree::ServedMount;
use lore_revision::fs::swfs::served_tree::ServedTree;
use lore_revision::node::ROOT_NODE;
use lore_revision::repository::RepositoryContext;
use lore_revision::repository::prefetch::PrefetchPlan;
use lore_revision::repository::prefetch::RecordedPath;
use lore_revision::repository::prefetch::Recording;
use lore_revision::repository::prefetch::TreePrefetch;
use lore_revision::state::State;
use lore_storage::StoreMatch;

use super::listing_fixture::Held;
use super::listing_fixture::address_of;
use super::listing_fixture::in_context;
use super::listing_fixture::node;
use super::listing_fixture::revision_state;
use super::listing_fixture::stored;
use super::listing_fixture::writable_test_repository;

/// A mount, with nothing mounted, serving a stored revision that holds `dir/a.txt` and `b.txt`.
async fn mount() -> (
    Arc<SwfsInterface>,
    Arc<RepositoryContext>,
    Arc<State>,
    TempDir,
) {
    let directory = TempDir::new("swfs-prefetch");
    let repository = writable_test_repository().await;
    let state = revision_state(
        &repository,
        &[("dir/a.txt", Held::File(b"a")), ("b.txt", Held::File(b"b"))],
    )
    .await;
    stored(&repository, &state).await;
    let mount_path = MountPath::new(directory.path()).expect("a mount path");
    let resources =
        MountResources::for_test(repository.clone(), Some(state.clone()), mount_path).await;
    (
        SwfsInterface::unmounted(resources),
        repository,
        state,
        directory,
    )
}

async fn resolve(host: &SwfsPrefetch, path: &str, directory: bool) -> Resolved {
    let recorded = RecordedPath {
        path: node(path),
        directory,
    };
    host.resolve_recorded(&host.prefetch_served(), &recorded)
        .await
}

/// **A recorded path resolves to what the mount serves there**: a file to its content address, a
/// directory to itself, and a path the revision lacks, or holds as the other kind, to nothing.
#[tokio::test]
async fn a_recorded_path_resolves_to_what_the_mount_serves() {
    in_context(async {
        let (mount, _repository, _state, _directory) = mount().await;
        let host = mount.prefetch_host().expect("the mount serves a revision");

        assert!(
            matches!(resolve(&host, "dir/a.txt", false).await, Resolved::File(address) if address == address_of(b"a"))
        );
        assert!(matches!(resolve(&host, "dir", true).await, Resolved::Directory));
        assert!(matches!(resolve(&host, "dir", false).await, Resolved::Skipped));
        assert!(matches!(resolve(&host, "b.txt", true).await, Resolved::Skipped));
        assert!(matches!(resolve(&host, "missing.txt", false).await, Resolved::Skipped));
    })
    .await;
}

/// **A mount that serves no revision has nothing to warm.**
#[tokio::test]
async fn a_mount_serving_no_revision_starts_no_warm_up() {
    in_context(async {
        let directory = TempDir::new("swfs-prefetch-empty");
        let repository = writable_test_repository().await;
        let mount_path = MountPath::new(directory.path()).expect("a mount path");
        let resources = MountResources::for_test(repository, None, mount_path).await;

        assert!(
            SwfsInterface::unmounted(resources)
                .prefetch_host()
                .is_none()
        );
    })
    .await;
}

/// **Only another revision supersedes a warm-up.** Every operation loads what the mount serves
/// again, a status among them, and a warm-up of the revision still served goes on.
#[tokio::test]
async fn a_warm_up_is_superseded_by_another_revision_alone() {
    in_context(async {
        let (mount, repository, state, _directory) = mount().await;
        let host = mount.prefetch_host().expect("the mount serves a revision");
        let served = host.prefetch_served();
        assert!(!served.superseded());

        // The same revision, loaded again.
        mount.resources().serve_for_test(ServedTree::new(
            repository.clone(),
            Some(state),
            Vec::new(),
        ));
        assert!(!served.superseded());

        let other = revision_state(&repository, &[("c.txt", Held::File(b"c"))]).await;
        stored(&repository, &other).await;
        mount.resources().serve_for_test(ServedTree::new(
            repository.clone(),
            Some(other),
            Vec::new(),
        ));
        assert!(served.superseded());
    })
    .await;
}

/// **A warm-up asked for by name outlasts the revision it names.** It starts only where the mount
/// serves that revision, and the mount serving another afterwards does not supersede it.
#[tokio::test]
async fn a_warm_up_of_a_named_revision_outlasts_a_hand_over() {
    in_context(async {
        let (mount, repository, state, _directory) = mount().await;
        let other = revision_state(&repository, &[("c.txt", Held::File(b"c"))]).await;
        stored(&repository, &other).await;
        assert!(mount.prefetch_host_serving(other.revision()).is_none());
        let host = mount
            .prefetch_host_serving(state.revision())
            .expect("the mount serves the revision");
        let served = host.prefetch_served();

        mount.resources().serve_for_test(ServedTree::new(
            repository.clone(),
            Some(other),
            Vec::new(),
        ));

        assert!(!served.superseded());
        assert!(
            matches!(resolve(&host, "b.txt", false).await, Resolved::File(address) if address == address_of(b"b"))
        );
    })
    .await;
}

/// **A path a warm-up fails to fetch reaches the caller that waits for it**, which reports it
/// under its own execution context and not the mount's, whose events reach no caller. A file a
/// mount serves whose content cannot be fetched arrives with the fetch's own error, as the
/// parent's does.
#[tokio::test]
async fn a_failed_path_reaches_the_caller_with_the_fetchs_own_error() {
    in_context(async {
        let (mount, repository, state, _directory) = mount().await;
        // A file below a mount whose repository holds none of its content and has no remote.
        let holder = writable_test_repository().await;
        let mounted_state =
            revision_state(&holder, &[("lib.txt", Held::File(b"held elsewhere"))]).await;
        mount.resources().serve_for_test(ServedTree::new(
            repository.clone(),
            Some(state),
            vec![ServedMount {
                path: node("libs/shared"),
                repository: writable_test_repository().await,
                state: mounted_state,
                source: ROOT_NODE,
            }],
        ));
        let host = mount.prefetch_host().expect("the mount serves a revision");
        let (failures, mut failed) = tokio::sync::mpsc::channel(8);
        let plan = PrefetchPlan {
            tree: TreePrefetch::Off,
            recording: Some(Recording {
                source: "recording".into(),
                paths: vec![RecordedPath {
                    path: node("libs/shared/lib.txt"),
                    directory: false,
                }],
                blocks: Vec::new(),
            }),
        };

        let watch = Watch {
            failures,
            files: Arc::default(),
        };
        let warmed = prefetch::run(&host, plan, watch, SwfsPrefetch::resolve_recorded)
            .await
            .expect("the warm-up ran to its end");
        let mut reported = Vec::new();
        while let Some(failed) = failed.recv().await {
            reported.push((
                failed.path.to_string(),
                failed
                    .error
                    .is_some_and(|error| error.is_address_not_found()),
            ));
        }

        assert_eq!(warmed.recording.failed, 1);
        assert_eq!(reported, vec![("libs/shared/lib.txt".to_string(), true)]);
    })
    .await;
}

/// **A recorded file below a link or layer is fetched through the repository that serves it**,
/// and resolves to the bytes fetched: the parent's repository, which the shared task fetches
/// through, holds none of a mounted repository's content.
#[tokio::test]
async fn a_recorded_file_below_a_mount_is_fetched_through_the_repository_serving_it() {
    in_context(async {
        let (mount, repository, state, _directory) = mount().await;
        // Over stores of its own, as a linked repository's are.
        let mounted = writable_test_repository().await;
        let content = b"held by the mounted repository alone";
        let mounted_state = revision_state(&mounted, &[("lib.txt", Held::File(content))]).await;
        stored(&mounted, &mounted_state).await;
        mount.resources().serve_for_test(ServedTree::new(
            repository.clone(),
            Some(state),
            vec![ServedMount {
                path: node("libs/shared"),
                repository: mounted.clone(),
                state: mounted_state,
                source: ROOT_NODE,
            }],
        ));
        let held_by = async |repository: &Arc<RepositoryContext>| {
            repository
                .immutable_store()
                .get_metadata(repository.id, address_of(content))
                .await
                .expect("asking the store")
                .match_made
                != StoreMatch::MatchNone
        };
        assert!(held_by(&mounted).await);
        assert!(!held_by(&repository).await);

        let host = mount.prefetch_host().expect("the mount serves a revision");
        let resolved = resolve(&host, "libs/shared/lib.txt", false).await;

        assert!(
            matches!(resolved, Resolved::Fetched(bytes) if bytes == content.len() as u64),
            "the file resolved otherwise than as fetched"
        );
        assert!(!held_by(&repository).await);
        // The mount path is the directory the link or layer mounts, and nothing below it is the
        // parent's to fetch.
        assert!(matches!(
            resolve(&host, "libs/shared", true).await,
            Resolved::Directory
        ));
        assert!(matches!(
            resolve(&host, "libs/shared/missing.txt", false).await,
            Resolved::Skipped
        ));
    })
    .await;
}

/// **A warm-up its caller waits for logs under the caller's execution context**, not the
/// mount's, whose log lines reach no caller.
#[tokio::test]
async fn a_warm_up_its_caller_waits_for_logs_to_the_caller() {
    use std::sync::atomic::AtomicUsize;
    use std::sync::atomic::Ordering;

    /// The caller's context, and how the summary line was logged: 1 under it, 2 under another.
    static CALLER: AtomicUsize = AtomicUsize::new(0);
    static LOGGED: AtomicUsize = AtomicUsize::new(0);

    fn capture(_level: lore_base::log::LoreLogLevel, _location: &str, message: &str) {
        if message.starts_with("Prefetch of 1 recorded paths from logs-to-the-caller") {
            let under = lore_base::runtime::try_lore_context()
                .map_or(0, |context| Arc::as_ptr(&context).cast::<()>() as usize);
            let logged = if under == CALLER.load(Ordering::Acquire) {
                1
            } else {
                2
            };
            LOGGED.store(logged, Ordering::Release);
        }
    }

    // The logger is the process's: no other test swaps it meanwhile.
    let _capture = crate::helper::LOG_CAPTURE.lock().await;
    in_context(async {
        let (mount, _repository, _state, _directory) = mount().await;
        let host = mount.prefetch_host().expect("the mount serves a revision");
        let plan = PrefetchPlan {
            tree: TreePrefetch::Off,
            recording: Some(Recording {
                source: "logs-to-the-caller".into(),
                paths: vec![RecordedPath {
                    path: node("b.txt"),
                    directory: false,
                }],
                blocks: Vec::new(),
            }),
        };
        let caller = lore_base::runtime::lore_context();
        CALLER.store(
            Arc::as_ptr(&caller).cast::<()>() as usize,
            Ordering::Release,
        );
        let level = lore_base::log::log_level();
        lore_base::log::set_log_level(lore_base::log::LoreLogLevel::Info);
        lore_base::log::set_log_callback(Some(capture));

        let warmed = prefetch::run(
            &host,
            plan,
            Watch {
                failures: tokio::sync::mpsc::channel(8).0,
                files: Arc::default(),
            },
            SwfsPrefetch::resolve_recorded,
        )
        .await;

        // The logger as it was, whatever the outcome.
        lore_base::log::set_log_callback(None);
        lore_base::log::set_log_level(level);
        warmed.expect("the warm-up ran to its end");
        assert_eq!(LOGGED.load(Ordering::Acquire), 1);
    })
    .await;
}
