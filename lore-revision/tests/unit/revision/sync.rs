// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
#![allow(clippy::disallowed_methods)] // Test fixtures writing the copies in a temporary directory.

use std::path::Path;
use std::sync::Arc;

use lore_base::test_util::TempDir;
use lore_base::types::BranchId;
use lore_revision::fs::filesystem_provider::FilesystemProvider;
use lore_revision::fs::filesystem_provider::InstanceOperationImpl;
use lore_revision::fs::os::OsFilesystem;
use lore_revision::repository::MERGE_ARTIFACT_SUFFIXES;
use lore_revision::repository::MINE_SUFFIX;
use lore_revision::repository::RepositoryContext;
use lore_revision::revision::sync::*;
use lore_revision::state::State;
use lore_revision::util::path::RelativePath;

use crate::fs::filesystem_provider::TestFilesystemProvider;
use crate::helper::TestRepository;
use crate::paged_remote::PagedRemote;

/// An operation rooted at `root`, which is what the helpers name their paths against.
async fn os_operation(root: &Path) -> Arc<InstanceOperationImpl> {
    FilesystemProvider::begin_operation(&OsFilesystem::new(root))
        .await
        .expect("beginning an operation over the OS filesystem")
}

fn relative(path: &str) -> RelativePath {
    RelativePath::new_from_initial_path(path).expect("relative path")
}

/// Every copy on its own, so a helper that reads one suffix and stops is not mistaken for
/// one that reads all three.
#[tokio::test]
async fn a_copy_under_any_suffix_is_found() {
    for suffix in MERGE_ARTIFACT_SUFFIXES {
        let dir = TempDir::new("lore-merge-artifact-");
        let operation = os_operation(dir.path()).await;
        std::fs::write(dir.path().join(format!("file.txt{suffix}")), b"side").expect("write copy");

        assert!(
            exist_merge_artifacts(&operation, &relative("file.txt")).await,
            "the copy under {suffix} was not found"
        );
    }
}

#[tokio::test]
async fn a_file_no_merge_left_copies_beside_reports_none() {
    let dir = TempDir::new("lore-merge-artifact-");
    let operation = os_operation(dir.path()).await;
    std::fs::write(dir.path().join("file.txt"), b"merged").expect("write file");

    assert!(!exist_merge_artifacts(&operation, &relative("file.txt")).await);
}

/// The file the copies belong to is not one of them, and stays.
#[tokio::test]
async fn removing_takes_every_copy_and_leaves_the_file() {
    let dir = TempDir::new("lore-merge-artifact-");
    let operation = os_operation(dir.path()).await;
    std::fs::write(dir.path().join("file.txt"), b"merged").expect("write file");
    for suffix in MERGE_ARTIFACT_SUFFIXES {
        std::fs::write(dir.path().join(format!("file.txt{suffix}")), b"side").expect("write copy");
    }

    unlink_merge_artifacts(&operation, &relative("file.txt")).await;

    assert!(!exist_merge_artifacts(&operation, &relative("file.txt")).await);
    for suffix in MERGE_ARTIFACT_SUFFIXES {
        assert!(
            !dir.path().join(format!("file.txt{suffix}")).exists(),
            "the copy under {suffix} was left behind"
        );
    }
    assert!(
        dir.path().join("file.txt").exists(),
        "the file the copies belong to was removed"
    );
}

/// Read from the working tree rather than from the tree the path is tracked in: a
/// provider serving tracked content virtually holds no node for a sidecar, so one asked
/// through [`InstanceOperation::file_info`] answers that every copy is absent.
#[tokio::test]
async fn a_copy_is_looked_for_outside_the_tracked_tree() {
    let provider = Arc::new(TestFilesystemProvider::holding_every_path());
    let operation = provider
        .begin_operation()
        .await
        .expect("beginning an operation over the test provider");

    assert!(exist_merge_artifacts(&operation, &relative("file.txt")).await);
    assert_eq!(
        0,
        provider.file_infos(),
        "the copies were looked up through the tracked tree"
    );
}

/// A path under a directory, so the suffix lands on the name rather than anywhere in the
/// path it is reached by.
#[tokio::test]
async fn a_copy_beside_a_nested_file_is_found_and_removed() {
    let dir = TempDir::new("lore-merge-artifact-");
    let operation = os_operation(dir.path()).await;
    std::fs::create_dir_all(dir.path().join("sub")).expect("create directory");
    let copy = dir
        .path()
        .join("sub")
        .join(format!("file.txt{MINE_SUFFIX}"));
    std::fs::write(&copy, b"side").expect("write copy");

    let nested = relative("sub/file.txt");
    assert!(exist_merge_artifacts(&operation, &nested).await);

    unlink_merge_artifacts(&operation, &nested).await;

    assert!(
        !copy.exists(),
        "the copy beside a nested file was left behind"
    );
}

/// A filesystem error a sync meets keeps its kind: local modifications and a missing file reach
/// the caller as themselves, not as an internal error.
#[test]
fn a_filesystem_error_keeps_its_kind_through_a_sync() {
    use lore_base::error::FileNotFound;
    use lore_base::error::LocalModifications;
    use lore_revision::fs::filesystem_provider::FsError;

    let modified = SyncError::from(FsError::from(LocalModifications));
    assert!(
        matches!(modified, SyncError::LocalModifications(_)),
        "{modified:?}"
    );

    let missing = SyncError::from(FsError::from(FileNotFound {
        resource: "gone.txt".to_string(),
    }));
    assert!(matches!(missing, SyncError::FileNotFound(_)), "{missing:?}");
}

/// A realize that fails answers its own error only once the task run beside it has ended, so
/// the repository that task holds is released by the time the sync answers.
#[tokio::test]
async fn a_failed_realize_waits_for_the_task_beside_it() {
    use lore_base::error::LocalModifications;
    use lore_base::lore_spawn;
    use lore_revision::fs::filesystem_provider::FsError;

    let repository = Arc::new(());
    let (release, released) = tokio::sync::oneshot::channel::<()>();
    let held = repository.clone();
    let beside = lore_spawn!(async move {
        let _ = released.await;
        drop(held);
    });

    let mut realizing = std::pin::pin!(realize_joining(beside, async {
        Err(SyncError::from(FsError::from(LocalModifications)))
    }));
    assert!(
        futures::poll!(realizing.as_mut()).is_pending(),
        "the failed realize answered while the task beside it still ran"
    );

    release
        .send(())
        .expect("the task beside the realize is waiting");
    let realized = realizing.await;
    assert!(
        matches!(realized, Err(SyncError::LocalModifications(_))),
        "{realized:?}"
    );
    assert_eq!(
        1,
        Arc::strong_count(&repository),
        "the task beside the realize still holds the repository"
    );
}

/// A sync whose filesystem operation fails to begin starts no cache task, so nothing is left
/// holding the repository once the sync answers. The test runtime runs one thread, so a task
/// spawned and never awaited would still hold it at the check.
#[tokio::test]
async fn a_sync_that_cannot_begin_its_operation_leaves_the_repository_unheld() {
    use lore_base::runtime::LORE_CONTEXT;
    use lore_revision::lore::RepositoryId;
    use lore_revision::repository::RepositoryContext;

    use crate::fs::filesystem_provider::test_store_create;
    use crate::helper::RepositoryContextCreationArgsExt;
    use crate::helper::default_repository_creation_args;
    use crate::helper::test_commit_tree;
    use crate::helper::test_file_write;
    use crate::helper::test_repository_create;

    let (immutable, mutable, execution) = test_store_create().await.expect("creating the stores");
    LORE_CONTEXT
        .scope(execution, async move {
            let instance = test_repository_create(
                immutable.clone(),
                mutable.clone(),
                RepositoryId::from(uuid::Uuid::now_v7()),
            )
            .await;
            test_file_write(&instance.path.join("first.txt"), b"first");
            let first = test_commit_tree(&instance, "First").await.revision();
            test_file_write(&instance.path.join("second.txt"), b"second");
            test_commit_tree(&instance, "Second").await;

            let filesystem = Arc::new(TestFilesystemProvider::failing_begin());
            let repository = Arc::new(
                RepositoryContext::new(
                    default_repository_creation_args(immutable, mutable)
                        .with_path(&instance.path)
                        .with_id(instance.repository.id)
                        .with_instance_id(instance.repository.instance_id)
                        .with_filesystem_provider(filesystem.clone()),
                )
                .with_write_token(instance.write_token.share()),
            );

            let synced = sync_boxed(
                repository.clone(),
                &instance.write_token,
                SyncOptions {
                    revision: Some(first.to_string()),
                    ..Default::default()
                },
            )
            .await;

            assert!(synced.is_err(), "{synced:?}");
            assert_eq!(
                1,
                filesystem.begins(),
                "the sync never reached its operation"
            );
            assert_eq!(
                1,
                Arc::strong_count(&repository),
                "a task the sync started still holds the repository"
            );
        })
        .await;
}

/// An instance whose branch holds a commit of each file `files` names, in order, and a repository
/// context over it that reaches the remote `remote` builds from the branch and the commits' states,
/// as `(instance, context, branch, commits)`. Called in a `LORE_CONTEXT` scope.
async fn instance_over_remote(
    files: &[&str],
    remote: impl AsyncFnOnce(BranchId, &[Arc<State>]) -> PagedRemote,
) -> (
    TestRepository,
    Arc<RepositoryContext>,
    BranchId,
    Vec<Arc<State>>,
) {
    use lore_revision::instance::load_current_anchor_boxed;
    use lore_revision::lore::RepositoryId;
    use lore_transport::Connection;

    use crate::fs::filesystem_provider::test_store_create;
    use crate::helper::RepositoryContextCreationArgsExt;
    use crate::helper::default_repository_creation_args;
    use crate::helper::test_commit_tree;
    use crate::helper::test_file_write;
    use crate::helper::test_repository_create;

    let (immutable, mutable, _) = test_store_create().await.expect("creating the stores");
    let instance = test_repository_create(
        immutable.clone(),
        mutable.clone(),
        RepositoryId::from(uuid::Uuid::now_v7()),
    )
    .await;
    let mut commits = Vec::with_capacity(files.len());
    for file in files {
        test_file_write(&instance.path.join(format!("{file}.txt")), file.as_bytes());
        commits.push(test_commit_tree(&instance, file).await);
    }
    let (_, branch) = load_current_anchor_boxed(&instance.repository)
        .await
        .expect("reading the current anchor");
    let connection = Connection::detached_revision(
        Vec::new(),
        Ok(()),
        instance.repository.id,
        Arc::new(remote(branch, &commits).await),
    );
    let repository = Arc::new(
        RepositoryContext::new(
            default_repository_creation_args(immutable, mutable)
                .with_path(&instance.path)
                .with_id(instance.repository.id)
                .with_instance_id(instance.repository.instance_id)
                .with_remote(Ok(connection)),
        )
        .with_write_token(instance.write_token.share()),
    );
    (instance, repository, branch, commits)
}

/// The first check that the history walk of `lore-revision/src/find.rs` makes while `run` runs.
/// `run` is given the execution of a call whose checks a sweep counts.
async fn first_walk_check<T: std::fmt::Debug>(
    run: impl AsyncFnOnce(Arc<lore_revision::interface::ExecutionContext>) -> T,
) -> &'static std::panic::Location<'static> {
    use lore_base::cancellation::test_util;
    use lore_revision::runtime::Cancellation;

    use crate::helper::cancellable_test_execution;

    let counted = Cancellation::new();
    let counting = test_util::start_sweep(&counted, 0);
    let ran = run(cancellable_test_execution(counted)).await;
    test_util::end_sweep(&counting);
    counting
        .sites()
        .into_iter()
        .find(|site| Path::new(site.file()).ends_with("lore-revision/src/find.rs"))
        .unwrap_or_else(|| panic!("no walk checked: {ran:?}, {:?}", counting.sites()))
}

/// The walk a sync runs between the remote's latest revision of the branch and the local one.
mod branch_point {
    use std::time::Duration;

    use bytes::Bytes;
    use lore_base::error::NotAuthorized;
    use lore_base::runtime::LORE_CONTEXT;
    use lore_base::types::Hash;
    use lore_revision::branch;
    use lore_revision::lore::RepositoryId;
    use lore_transport::ProtocolError;
    use zerocopy::IntoBytes;

    use super::*;
    use crate::fs::filesystem_provider::test_store_create;
    use crate::helper::test_repository_create;
    use crate::paged_remote::Anchor;
    use crate::paged_remote::RemoteRevision;
    use crate::paged_remote::remote_revision;

    /// The result of a sync of an instance whose branch holds one local commit, from the remote
    /// that `remote` builds for the branch and that commit's state, with the options `options`
    /// builds for the commit's revision, and what `read` answers from the instance's repository
    /// once the sync ends, given the branch and the commit's revision. The sync is bounded by five
    /// seconds, so that a walk that loops fails the test.
    async fn sync_from<T>(
        remote: impl FnOnce(BranchId, &State) -> PagedRemote,
        options: impl FnOnce(Hash) -> SyncOptions,
        read: impl AsyncFnOnce(Arc<RepositoryContext>, BranchId, Hash) -> T,
    ) -> (Result<(), SyncError>, T) {
        sync_in(
            crate::helper::setup_test_execution(),
            async move |branch, local: &State| remote(branch, local),
            options,
            read,
        )
        .await
    }

    /// [`sync_from`] run in `execution`, with a remote `remote` builds asynchronously.
    pub(super) async fn sync_in<T>(
        execution: Arc<lore_revision::interface::ExecutionContext>,
        remote: impl AsyncFnOnce(BranchId, &State) -> PagedRemote,
        options: impl FnOnce(Hash) -> SyncOptions,
        read: impl AsyncFnOnce(Arc<RepositoryContext>, BranchId, Hash) -> T,
    ) -> (Result<(), SyncError>, T) {
        LORE_CONTEXT
            .scope(execution, async move {
                let (instance, repository, branch, commits) =
                    instance_over_remote(&["local"], async move |branch, commits| {
                        remote(branch, &commits[0]).await
                    })
                    .await;
                let local = commits[0].revision();
                let synced = sync_boxed(repository.clone(), &instance.write_token, options(local));
                let synced = tokio::time::timeout(Duration::from_secs(5), synced)
                    .await
                    .expect("the sync ends within five seconds");
                (synced, read(repository, branch, local).await)
            })
            .await
    }

    /// The result of a sync given no revision from the remote that `remote` builds for the branch.
    async fn sync_with_no_revision_from(
        remote: impl FnOnce(BranchId) -> PagedRemote,
    ) -> Result<(), SyncError> {
        sync_from(
            |branch, _| remote(branch),
            |_| SyncOptions::default(),
            async |_, _, _| (),
        )
        .await
        .0
    }

    /// A sync whose walk between the remote's latest revision and the local one stops fails with
    /// the walk's error, which keeps its code: an internal error where the remote's page does not
    /// continue the line, its cursor naming the page's own revision, and the remote's
    /// `NotAuthorized` where its list fails.
    #[tokio::test]
    async fn a_sync_whose_walk_stops_fails_with_the_walks_error() {
        let remote_latest = remote_revision(3, Hash::default(), Hash::from([0xA0; 32])).await;
        let top = remote_latest.signature;

        let stopped = sync_with_no_revision_from(|branch| {
            PagedRemote::new(branch, top)
                .holding([&remote_latest])
                .page(Anchor::Signature(top), vec![(3, top)], top)
        })
        .await;
        let refused = sync_with_no_revision_from(|branch| {
            PagedRemote::new(branch, top)
                .failing(Anchor::Signature(top), ProtocolError::from(NotAuthorized))
        })
        .await;

        assert_eq!(
            (
                stopped.as_ref().is_err_and(|error| error.is_internal()),
                refused
                    .as_ref()
                    .is_err_and(|error| error.is_not_authorized()),
            ),
            (true, true),
            "{stopped:?}; {refused:?}"
        );
    }

    /// Whether the latest of `branch` in `repository` is divergent, and its stored last
    /// synchronized revision, zero where none is stored.
    async fn latest_records(repository: Arc<RepositoryContext>, branch: BranchId) -> (bool, Hash) {
        let divergent = branch::load_latest_divergent(repository.clone(), branch)
            .await
            .expect("reading the latest status");
        (
            divergent,
            branch::load_stored_last_sync(repository, branch).await,
        )
    }

    /// A sync to a local latest a commit records divergent, which the remote's history line for
    /// the branch holds, records it convergent. At the remote latest, a sync given no revision and
    /// one given the revision store it as the last synchronized revision and clear the status.
    /// Below the remote latest, a sync given the revision the remote's revision list numbers so
    /// clears the status and stores no last synchronized revision.
    #[tokio::test]
    async fn a_sync_to_a_divergent_latest_the_remote_holds_records_it_convergent() {
        let at_latest = |branch, local: &State| PagedRemote::new(branch, local.revision());
        let below_latest = |branch, local: &State| {
            let held = RemoteRevision {
                signature: local.revision(),
                state: Bytes::copy_from_slice(local.state_data().as_bytes()),
            };
            let number = local.revision_number();
            PagedRemote::new(branch, Hash::from([0xB0; 32]))
                .holding([&held])
                .page(
                    Anchor::Number(number),
                    vec![(number, local.revision())],
                    Hash::default(),
                )
        };
        let given = |local: Hash| SyncOptions {
            revision: Some(local.to_string()),
            ..Default::default()
        };
        let records =
            async |repository, branch, local| (latest_records(repository, branch).await, local);

        let (no_revision, (no_revision_records, local)) =
            sync_from(at_latest, |_| SyncOptions::default(), records).await;
        let (at_tip, (at_tip_records, tip)) = sync_from(at_latest, given, records).await;
        let (below, (below_records, _)) = sync_from(below_latest, given, records).await;

        assert!(
            no_revision.is_ok() && at_tip.is_ok() && below.is_ok(),
            "{no_revision:?}; {at_tip:?}; {below:?}"
        );
        assert_eq!(
            (no_revision_records, at_tip_records, below_records),
            ((false, local), (false, tip), (false, Hash::default()))
        );
    }

    /// A sync given a revision that is both the divergent local latest and the remote latest of
    /// the branch the instance is on records that branch in sync only where the revision is taken
    /// on it. Taken on another branch, as a branch point named through the branch created at it
    /// is, it records nothing.
    #[tokio::test]
    async fn a_sync_given_a_revision_taken_on_another_branch_records_no_latest() {
        let (immutable, mutable, execution) =
            test_store_create().await.expect("creating the stores");
        LORE_CONTEXT
            .scope(execution, async move {
                let instance = test_repository_create(
                    immutable,
                    mutable,
                    RepositoryId::from(uuid::Uuid::now_v7()),
                )
                .await;
                let (anchor, feature) = (BranchId::from([1; 16]), BranchId::from([2; 16]));
                let shared = Hash::from([0xC0; 32]);
                let record = |target| {
                    branch_latest_record(
                        instance.repository.clone(),
                        shared,
                        1,
                        true,
                        SyncBranchLatest {
                            remote_latest: shared,
                            local_latest: shared,
                            diverged: true,
                            target,
                            anchor,
                        },
                    )
                };

                let on_anchor = record(anchor).await;
                let on_feature = record(feature).await;

                assert_eq!(
                    (
                        matches!(on_anchor, Ok(LatestRecord::InSync)),
                        matches!(on_feature, Ok(LatestRecord::Unchanged)),
                    ),
                    (true, true)
                );
            })
            .await;
    }
}

/// A sync whose read of the remote, or whose walk of the history, is cancelled reports `Cancelled`.
mod cancelled_reads {
    use bytes::Bytes;
    use lore_base::cancellation::test_util;
    use lore_base::error::Cancelled;
    use lore_base::runtime::LORE_CONTEXT;
    use lore_base::types::Hash;
    use lore_revision::branch;
    use lore_revision::branch::BranchLatestStatus;
    use lore_revision::runtime::Cancellation;
    use lore_transport::ProtocolError;
    use zerocopy::IntoBytes;

    use super::branch_point::sync_in;
    use super::*;
    use crate::helper::cancellable_test_execution;
    use crate::helper::setup_test_execution;
    use crate::paged_remote::Anchor;
    use crate::paged_remote::RemoteRevision;
    use crate::paged_remote::remote_revision;

    /// What a page item carries for `local`: its signature and its state.
    fn held(local: &State) -> RemoteRevision {
        RemoteRevision {
            signature: local.revision(),
            state: Bytes::copy_from_slice(local.state_data().as_bytes()),
        }
    }

    /// A remote holding `local`, the local commit of `branch`, and above it the remote latest,
    /// numbered one higher with `local` as its parent, listed on one page from the latest down.
    async fn descended_from_local(branch: BranchId, local: &State) -> PagedRemote {
        let next = remote_revision(
            local.revision_number() + 1,
            local.revision(),
            Hash::default(),
        )
        .await;
        PagedRemote::new(branch, next.signature)
            .holding([&next, &held(local)])
            .page(
                Anchor::Signature(next.signature),
                vec![
                    (local.revision_number() + 1, next.signature),
                    (local.revision_number(), local.revision()),
                ],
                Hash::default(),
            )
    }

    /// A sync given no revision, at its branch's latest, whose query of the remote latest answers
    /// `Cancelled` reports `Cancelled`, with the trace of the remote's answer.
    #[tokio::test]
    async fn a_sync_whose_remote_latest_query_is_cancelled_reports_cancelled() {
        let (synced, ()) = sync_in(
            setup_test_execution(),
            async |branch, local: &State| {
                PagedRemote::new(branch, local.revision()).refusing(ProtocolError::from(Cancelled))
            },
            |_| SyncOptions::default(),
            async |_, _, _| (),
        )
        .await;

        assert!(
            matches!(&synced, Err(SyncError::Cancelled(cancelled)) if cancelled
                .trace()
                .locations()
                .iter()
                .any(|at| Path::new(at.file).ends_with("tests/unit/revision/sync.rs"))),
            "{synced:?}"
        );
    }

    /// A sync given the divergent local latest, below the remote latest, whose call is cancelled
    /// as it asks the remote for the revision by number reports `Cancelled` and leaves the latest
    /// divergent.
    #[tokio::test]
    async fn a_sync_whose_remote_number_lookup_is_cancelled_reports_cancelled() {
        let call = Cancellation::new();
        let cancelling = call.clone();
        let (synced, divergent) = sync_in(
            cancellable_test_execution(call),
            async move |branch, local: &State| {
                PagedRemote::new(branch, Hash::from([0xB0; 32]))
                    .holding([&held(local)])
                    .cancelling(Anchor::Number(local.revision_number()), cancelling)
            },
            |local| SyncOptions {
                revision: Some(local.to_string()),
                ..Default::default()
            },
            async |repository, branch, _| {
                branch::load_latest_divergent(repository, branch)
                    .await
                    .expect("reading the latest status")
            },
        )
        .await;

        assert!(
            matches!(synced, Err(SyncError::Cancelled(_))) && divergent,
            "{synced:?}, divergent {divergent}"
        );
    }

    /// A sync given the current revision, numbered above the convergent local latest and not the
    /// remote latest, whose call is cancelled as it asks the remote for the revision by number
    /// reports `Cancelled` and leaves the latest where it was.
    #[tokio::test]
    async fn a_sync_whose_number_lookup_to_advance_the_latest_is_cancelled_reports_cancelled() {
        let call = Cancellation::new();
        let cancelling = call.clone();
        LORE_CONTEXT
            .scope(cancellable_test_execution(call), async move {
                let (instance, repository, branch, commits) =
                    instance_over_remote(&["first", "second"], async move |branch, commits| {
                        PagedRemote::new(branch, Hash::from([0xB0; 32]))
                            .cancelling(Anchor::Number(commits[1].revision_number()), cancelling)
                    })
                    .await;
                let (first, second) = (commits[0].revision(), commits[1].revision());
                branch::store_latest(
                    instance.repository.clone(),
                    branch,
                    second,
                    first,
                    BranchLatestStatus::Convergent,
                )
                .await
                .expect("moving the latest back");

                let synced = sync_boxed(
                    repository.clone(),
                    &instance.write_token,
                    SyncOptions {
                        revision: Some(second.to_string()),
                        ..Default::default()
                    },
                )
                .await;
                let latest = branch::load_latest(repository, branch)
                    .await
                    .expect("reading the latest");

                assert!(
                    matches!(synced, Err(SyncError::Cancelled(_))) && latest == first,
                    "{synced:?}, latest {latest}"
                );
            })
            .await;
    }

    /// A sync given no revision, of a divergent local latest the remote latest descends from, whose
    /// call is cancelled at the walk that checks the remote latest descends from the current
    /// revision reports `Cancelled` and makes no check after it.
    #[tokio::test]
    async fn a_sync_whose_history_walk_is_cancelled_starts_no_merge() {
        let stop = first_walk_check(async |execution| {
            sync_in(
                execution,
                descended_from_local,
                |_| SyncOptions::default(),
                async |_, _, _| (),
            )
            .await
        })
        .await;

        let call = Cancellation::new();
        let stopping = test_util::start_sweep_at(&call, stop);
        let (synced, ()) = sync_in(
            cancellable_test_execution(call),
            descended_from_local,
            |_| SyncOptions::default(),
            async |_, _, _| (),
        )
        .await;
        test_util::end_sweep(&stopping);
        let sites = stopping.sites();
        let after = sites
            .iter()
            .position(|site| *site == stop)
            .map_or(sites.len(), |at| sites.len() - at - 1);

        assert!(
            matches!(synced, Err(SyncError::Cancelled(_))) && after == 0,
            "{synced:?}, {after} checks after the stop: {sites:?}"
        );
    }
}

/// A branch switch whose read of the remote, or whose walk of the history, that picks the revision
/// it lands on is cancelled reports `Cancelled`.
mod cancelled_switch_reads {
    use lore_base::cancellation::test_util;
    use lore_base::error::Cancelled;
    use lore_base::runtime::LORE_CONTEXT;
    use lore_base::types::Hash;
    use lore_revision::branch;
    use lore_revision::branch::BranchLatestStatus;
    use lore_revision::interface::ExecutionContext;
    use lore_revision::interface::LoreBranchLocation;
    use lore_revision::repository;
    use lore_revision::repository::BranchSwitchOptions;
    use lore_revision::repository::RepositoryError;
    use lore_revision::runtime::Cancellation;
    use lore_transport::ProtocolError;

    use super::*;
    use crate::helper::cancellable_test_execution;
    use crate::helper::setup_test_execution;

    /// The target that a switch resolves, run in `execution`. The instance's branch holds two
    /// commits, and its local latest is moved back to the first. `remote` builds the remote from
    /// that branch and the second commit, and the switch is to the branch the remote holds.
    async fn switch_target_in(
        execution: Arc<ExecutionContext>,
        remote: impl FnOnce(BranchId, Hash) -> PagedRemote,
    ) -> Result<(Hash, Hash, LoreBranchLocation, Hash), RepositoryError> {
        LORE_CONTEXT
            .scope(execution, async move {
                let mut target = BranchId::default();
                let (instance, repository, branch, commits) =
                    instance_over_remote(&["first", "second"], async |branch, commits| {
                        let remote = remote(branch, commits[1].revision());
                        target = remote.branch();
                        remote
                    })
                    .await;
                branch::store_latest(
                    instance.repository.clone(),
                    branch,
                    commits[1].revision(),
                    commits[0].revision(),
                    BranchLatestStatus::Divergent,
                )
                .await
                .expect("moving the latest back");
                repository::branch_switch_target(
                    &repository,
                    &instance.write_token,
                    target,
                    "main",
                    Hash::default(),
                    &BranchSwitchOptions::default(),
                )
                .await
            })
            .await
    }

    /// A switch whose query of the remote latest answers `Cancelled` reports `Cancelled`.
    /// Undisturbed, it lands on the remote latest.
    #[tokio::test]
    async fn a_switch_target_whose_remote_query_is_cancelled_reports_cancelled() {
        let undisturbed = switch_target_in(setup_test_execution(), PagedRemote::new).await;
        let refused = switch_target_in(setup_test_execution(), |branch, latest| {
            PagedRemote::new(branch, latest).refusing(ProtocolError::from(Cancelled))
        })
        .await;

        assert!(
            matches!(undisturbed, Ok((_, _, LoreBranchLocation::Remote, _)))
                && matches!(refused, Err(RepositoryError::Cancelled(_))),
            "{undisturbed:?}; {refused:?}"
        );
    }

    /// A switch whose call is cancelled at the walk that checks the remote latest descends from
    /// the local one reports `Cancelled`.
    #[tokio::test]
    async fn a_switch_target_whose_history_walk_is_cancelled_reports_cancelled() {
        let stop =
            first_walk_check(async |execution| switch_target_in(execution, PagedRemote::new).await)
                .await;

        let call = Cancellation::new();
        let stopping = test_util::start_sweep_at(&call, stop);
        let target = switch_target_in(cancellable_test_execution(call), PagedRemote::new).await;
        test_util::end_sweep(&stopping);

        assert!(
            matches!(target, Err(RepositoryError::Cancelled(_))),
            "{target:?}"
        );
    }

    /// A switch to a branch the instance holds no record of, whose read of the branch from the
    /// remote for its local latest answers `Cancelled`, reports `Cancelled`.
    #[tokio::test]
    async fn a_switch_target_whose_local_latest_read_is_cancelled_reports_cancelled() {
        let target = switch_target_in(setup_test_execution(), |_, latest| {
            PagedRemote::new(BranchId::from([0x5A; 16]), latest)
                .refusing_first(ProtocolError::from(Cancelled))
        })
        .await;

        assert!(
            matches!(target, Err(RepositoryError::Cancelled(_))),
            "{target:?}"
        );
    }
}
