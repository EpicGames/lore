// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
use std::collections::HashMap;
use std::collections::HashSet;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;
use std::time::Duration;

use lore_base::cancellation::test_util;
use lore_base::error::Cancelled;
use lore_base::runtime::LORE_CONTEXT;
use lore_base::types::Hash;
use lore_revision::branch;
use lore_revision::branch::BranchLatestStatus;
use lore_revision::commit::CommitError;
use lore_revision::commit::CommittedLink;
use lore_revision::commit::LinkCommits;
use lore_revision::commit::MovedLinkBranch;
use lore_revision::commit::UncommittedPin;
use lore_revision::commit::commit_in_memory_revision;
use lore_revision::commit::latest_behind_or_advanced;
use lore_revision::commit::latest_to_replace;
use lore_revision::commit::refuse_link_commits;
use lore_revision::commit::refuse_scoped_link_commit;
use lore_revision::commit::reject_unmovable_link_mounts;
use lore_revision::commit::reject_unsettled_discard;
use lore_revision::commit::repins;
use lore_revision::commit::roots_path_for_message;
use lore_revision::link::LinkFlags;
use lore_revision::lore::BranchId;
use lore_revision::lore::RepositoryId;
use lore_revision::node::NodeExtFlags;
use lore_revision::node::NodeFlags;
use lore_revision::node::NodeID;
use lore_revision::node::ROOT_NODE;
use lore_revision::repository::RemoteState;
use lore_revision::repository::RepositoryContext;
use lore_revision::runtime::Cancellation;
use lore_revision::state::Ext;
use lore_revision::state::LinkReference;
use lore_revision::state::Mark;
use lore_revision::state::State;
use lore_revision::util::path::RelativePath;
use lore_storage::MutableStore;
use lore_storage::StoreError;
use lore_storage::test_util::HookedStore;
use lore_storage::test_util::StoreCall;

use crate::fs::filesystem_provider::setup_test_execution;
use crate::fs::filesystem_provider::test_store_create;
use crate::helper::cancellable_test_execution;
use crate::helper::in_memory;
use crate::refusal::context_with_remote;

/// A link at `mount_path` to one repository, pinning `pin` on `branch`, held by the repository
/// linked where the path leads to `deps/`, else by the instance's own.
fn pin(mount_path: &str, pin: u8, branch: u8) -> UncommittedPin {
    let mut holder = [0; 16];
    let holder_path = mount_path
        .rsplit_once("/deps/")
        .map_or("", |(path, _)| path);
    for (i, byte) in holder_path.bytes().enumerate() {
        holder[i % 16] ^= byte;
    }
    UncommittedPin {
        holder: RepositoryId::from(holder),
        repository: RepositoryId::from([1; 16]),
        branch: BranchId::from([branch; 16]),
        pin: Hash::from([pin; 32]),
        mount_path: path(mount_path),
    }
}

fn path(text: &str) -> RelativePath {
    RelativePath::new_from_initial_path(text).expect("valid path")
}

fn messages(pairs: &[(&str, &str)]) -> HashMap<String, String> {
    pairs
        .iter()
        .map(|(path, message)| ((*path).to_owned(), (*message).to_owned()))
        .collect()
}

/// Links to one repository on one branch, held by different repositories, commit one revision
/// once where only a merge staged it and they take the same per-link messages, at them and below
/// them. A link on another branch commits apart, and the links one repository holds pinning one
/// revision commit together.
#[test]
fn links_sharing_a_merged_revision_commit_it_once() {
    let none = HashSet::new();
    let shared = [pin("vendor/b/deps/d", 1, 1), pin("vendor/c/deps/d", 1, 1)];
    for alike in [
        messages(&[]),
        messages(&[("vendor/b/deps/d", "one"), ("vendor/c/deps/d", "one")]),
        messages(&[("vendor/b/deps/d/e", "two"), ("vendor/c/deps/d/e", "two")]),
        messages(&[("vendor/a", "own"), ("vendor/bb", "own")]),
    ] {
        refuse_link_commits(&shared, &none, &alike).expect("the links share one commit");
    }
    refuse_link_commits(
        &[pin("vendor/b/deps/d", 1, 1), pin("vendor/c/deps/d", 2, 2)],
        &none,
        &messages(&[]),
    )
    .expect("links on two branches commit apart");
    refuse_link_commits(
        &[pin("libs/d", 1, 1), pin("libs/d-again", 1, 1)],
        &HashSet::from([Hash::from([1; 32])]),
        &messages(&[]),
    )
    .expect("the links of one repository commit together");
}

/// Links to one repository on one branch are refused where they pin two revisions, or, held by
/// different repositories, pin one that holds a file staged from the working tree, and where they
/// are given different per-link messages.
#[test]
fn links_to_one_repository_that_would_lose_work_are_refused() {
    let none = HashSet::new();
    let shared = [pin("vendor/b/deps/d", 1, 1), pin("vendor/c/deps/d", 1, 1)];
    for pins in [
        [pin("vendor/b/deps/d", 1, 1), pin("vendor/c/deps/d", 2, 1)],
        [pin("libs/d", 1, 1), pin("libs/d-again", 2, 1)],
    ] {
        assert!(matches!(
            refuse_link_commits(&pins, &none, &messages(&[])),
            Err(CommitError::NotSupported(_))
        ));
    }
    assert!(matches!(
        refuse_link_commits(
            &shared,
            &HashSet::from([Hash::from([1; 32])]),
            &messages(&[])
        ),
        Err(CommitError::NotSupported(_))
    ));
    for (pins, diverging) in [
        (
            &shared,
            messages(&[("vendor/b/deps/d", "one"), ("vendor/c/deps/d", "other")]),
        ),
        (&shared, messages(&[("vendor/c/deps/d", "one")])),
        (
            &[pin("libs/d", 1, 1), pin("libs/d-again", 1, 1)],
            messages(&[("libs/d-again/e", "two")]),
        ),
    ] {
        assert!(matches!(
            refuse_link_commits(pins, &none, &diverging),
            Err(CommitError::InvalidArguments(_))
        ));
    }
}

/// A commit of one link alone, and the links below it, is refused where a link outside it to one
/// of their repositories on the same branch pins an uncommitted revision too, other than a mount
/// pinning the same revision in the repository holding the link, which commits with it.
#[test]
fn a_link_committed_alone_is_refused_while_another_link_pins_its_repository() {
    for (pins, scope) in [
        (
            vec![pin("libs/d", 1, 1), pin("libs/d-again", 2, 1)],
            "libs/d",
        ),
        (
            vec![pin("vendor/b/deps/d", 1, 1), pin("vendor/c", 1, 1)],
            "vendor/b",
        ),
    ] {
        assert!(matches!(
            refuse_scoped_link_commit(&pins, &path(scope)),
            Err(CommitError::NotSupported(_))
        ));
    }
    for (pins, scope) in [
        (
            vec![pin("libs/d", 1, 1), pin("libs/d-again", 1, 1)],
            "libs/d",
        ),
        (
            vec![pin("libs/d", 1, 1), pin("libs/d/deps/d", 1, 1)],
            "libs/d",
        ),
        (
            vec![pin("libs/d", 1, 1), pin("libs/d-again", 1, 2)],
            "libs/d",
        ),
        (vec![pin("libs/d", 1, 1)], "libs/d"),
    ] {
        refuse_scoped_link_commit(&pins, &path(scope))
            .expect("no link outside the scope commits apart from it");
    }
}

fn committed(repository: u8, signature: u8, made: bool) -> CommittedLink {
    CommittedLink {
        repository: RepositoryId::from([repository; 16]),
        branch: BranchId::from([1; 16]),
        signature: Hash::from([signature; 32]),
        made,
    }
}

/// Every mount of a repository takes the revision a commit made through one of them, whatever
/// order the walk committed them in, and the revision its mounts kept where they kept one. Mounts
/// that kept different revisions stay where they are.
#[test]
fn a_repository_takes_the_revision_its_commit_made() {
    let taken = |links: Vec<CommittedLink>| -> Vec<(RepositoryId, Hash)> {
        repins(links)
            .iter()
            .map(|link| (link.repository, link.signature))
            .collect()
    };
    let (one, two) = (RepositoryId::from([1; 16]), RepositoryId::from([2; 16]));

    assert_eq!(
        taken(vec![
            committed(1, 1, false),
            committed(1, 2, true),
            committed(2, 3, false),
            committed(2, 3, false),
        ]),
        [(one, Hash::from([2; 32])), (two, Hash::from([3; 32]))]
    );
    assert_eq!(
        taken(vec![committed(1, 1, false), committed(1, 2, false)]),
        []
    );
}

/// A commit through a staged link node refuses where the mounts of its repository carry different
/// flags.
#[tokio::test]
async fn a_commit_refuses_a_staged_repository_whose_mounts_carry_different_flags() {
    LORE_CONTEXT
        .scope(setup_test_execution(), async {
            let (immutable, mutable, _execution) =
                test_store_create().await.expect("making test stores");
            let repository = in_memory::repository(immutable, mutable);
            let (state, linked, _, b) =
                in_memory::linking_twice(&repository, Hash::from_u64(1)).await;
            let row = state
                .link_find(repository.clone(), linked, b)
                .await
                .expect("finding the mount's row");
            state
                .link_replace(
                    repository.clone(),
                    LinkReference {
                        flags: LinkFlags::DisableAutoFollow.bits(),
                        ..row
                    },
                )
                .await
                .expect("changing one mount's flags");

            let refused = reject_unmovable_link_mounts(&repository, &state, None)
                .await
                .expect_err("the mounts carry different flags");

            assert!(refused.is_link_pins_diverge(), "{refused:?}");
        })
        .await;
}

/// A commit through a staged link node refuses where the mounts of its repository follow different
/// branches, as rows written before one pin per repository can. A commit of one link checks only
/// the repository it goes through.
#[tokio::test]
async fn a_commit_refuses_a_staged_repository_whose_mounts_follow_different_branches() {
    LORE_CONTEXT
        .scope(setup_test_execution(), async {
            let (immutable, mutable, _execution) =
                test_store_create().await.expect("making test stores");
            let repository = in_memory::repository(immutable, mutable);
            let (state, linked, _, b) =
                in_memory::linking_twice(&repository, Hash::from_u64(1)).await;
            let row = state
                .link_find(repository.clone(), linked, b)
                .await
                .expect("finding the mount's row");
            state
                .link_replace(
                    repository.clone(),
                    LinkReference {
                        branch: BranchId::from([7; 16]),
                        ..row
                    },
                )
                .await
                .expect("changing one mount's branch");

            let refused = reject_unmovable_link_mounts(&repository, &state, Some(linked))
                .await
                .expect_err("the mounts follow different branches");
            assert!(refused.is_link_pins_diverge(), "{refused:?}");

            reject_unmovable_link_mounts(&repository, &state, Some(RepositoryId::from([9; 16])))
                .await
                .expect("a commit of another link moves none of these mounts");
        })
        .await;
}

/// A commit refuses to drop a link node whose row the link registry keeps, staged for deletion
/// itself or below a deleted directory, and a conflict nobody resolved below a deleted directory,
/// and lets a link whose row is taken out of the registry, as `lore link remove` stages it, be
/// dropped.
#[tokio::test]
async fn a_commit_refuses_to_drop_a_link_the_registry_keeps_or_an_unresolved_conflict() {
    LORE_CONTEXT
        .scope(setup_test_execution(), async {
            let (immutable, mutable, _execution) =
                test_store_create().await.expect("making test stores");
            let repository = in_memory::repository(immutable, mutable);
            let (state, linked, a, b) =
                in_memory::linking_twice(&repository, Hash::from_u64(1)).await;
            let roots = [(RelativePath::new(), ROOT_NODE)];
            let link = NodeFlags::Link.bits();
            let directory = (ROOT_NODE + 100, 0);

            let refused = reject_unsettled_discard(&repository, &state, &roots, &[(a, link)], &[])
                .await
                .expect_err("the registry keeps the dropped link");
            assert!(refused.is_invalid_arguments(), "{refused:?}");
            let refused =
                reject_unsettled_discard(&repository, &state, &roots, &[directory], &[(b, link)])
                    .await
                    .expect_err("the registry keeps the link below the dropped directory");
            assert!(refused.is_invalid_arguments(), "{refused:?}");
            let refused = reject_unsettled_discard(
                &repository,
                &state,
                &roots,
                &[directory],
                &[(ROOT_NODE + 101, NodeFlags::StagedMergeConflict.bits())],
            )
            .await
            .expect_err("the conflict below the dropped directory is unresolved");
            assert!(refused.is_conflict(), "{refused:?}");

            state
                .link_remove(repository.clone(), linked, a)
                .await
                .expect("removing the link from the registry");
            reject_unsettled_discard(&repository, &state, &roots, &[(a, link)], &[])
                .await
                .expect("the registry no longer holds the dropped link");
        })
        .await;
}

/// A node below the root of a commit walk is named by its working-tree path below the walk's
/// working-tree path, and a link outside that root by its path in the tree, which is no
/// working-tree path. A commit still refuses to drop that link while the registry keeps it.
#[tokio::test]
async fn a_link_outside_the_walk_root_is_named_outside_the_working_tree() {
    LORE_CONTEXT
        .scope(setup_test_execution(), async {
            let (immutable, mutable, _execution) =
                test_store_create().await.expect("making test stores");
            let repository = in_memory::repository(immutable, mutable);
            let (state, linked, outside, _) =
                in_memory::linking_twice(&repository, Hash::from_u64(1)).await;
            let lib = in_memory::add(
                &state,
                repository.clone(),
                ROOT_NODE,
                in_memory::directory("lib"),
                "lib",
            )
            .await;
            let inside = in_memory::add(
                &state,
                repository.clone(),
                lib,
                in_memory::link_node("c", linked, Hash::from_u64(1)),
                "c",
            )
            .await;
            let roots = [(
                RelativePath::new_from_initial_path("m").expect("a path"),
                lib,
            )];
            let named = async |node| {
                let path = roots_path_for_message(&repository, &state, &roots, node).await;
                (path.text, path.in_working_tree)
            };

            assert_eq!(named(inside).await, ("m/c".to_string(), true));
            assert!(!named(outside).await.1);
            let link = NodeFlags::Link.bits();
            let refused =
                reject_unsettled_discard(&repository, &state, &roots, &[(outside, link)], &[])
                    .await
                    .expect_err("the registry keeps the dropped link");
            assert!(refused.is_invalid_arguments(), "{refused:?}");
        })
        .await;
}

/// How [`state_registering_a_link`] holds the link `lib/a`.
#[derive(Clone, Copy)]
enum LinkHeld {
    /// Staged as an add.
    Staged,
    /// Only marked dirty as an add.
    DirtyAdd,
    /// With no change flag, below the directory `lib` only marked dirty as an add.
    BelowADirtyAdd,
}

/// A state holding a staged file and the link `lib/a`, held as `held`, with its row in the link
/// registry. Answers the repository, the state and the link node.
async fn state_registering_a_link(held: LinkHeld) -> (Arc<RepositoryContext>, Arc<State>, NodeID) {
    let (immutable, mutable, _execution) = test_store_create().await.expect("making test stores");
    let repository = in_memory::repository(immutable, mutable);
    let state = State::new();
    in_memory::add(
        &state,
        repository.clone(),
        ROOT_NODE,
        in_memory::file("README.txt"),
        "README.txt",
    )
    .await;
    let dirty_add = Mark::dirty(NodeFlags::DirtyAdd, Ext::Set(NodeExtFlags::NoFlags), true);
    let lib = state
        .node_add(
            repository.clone(),
            ROOT_NODE,
            in_memory::directory("lib"),
            "lib",
        )
        .await
        .expect("adding the directory");
    let linked = RepositoryId::from(uuid::Uuid::now_v7());
    let pin = Hash::from_u64(1);
    let link = in_memory::link_node("a", linked, pin);
    let node = match held {
        LinkHeld::Staged => in_memory::add(&state, repository.clone(), lib, link, "a").await,
        LinkHeld::DirtyAdd | LinkHeld::BelowADirtyAdd => {
            let node = state
                .node_add(repository.clone(), lib, link, "a")
                .await
                .expect("adding the link node");
            let marked = if matches!(held, LinkHeld::DirtyAdd) {
                node
            } else {
                lib
            };
            state
                .node_mark(&repository, marked, dirty_add)
                .await
                .expect("marking the node dirty");
            node
        }
    };
    state
        .link_add(
            repository.clone(),
            linked,
            BranchId::default(),
            pin,
            node,
            LinkFlags::NoFlags,
        )
        .await
        .expect("registering the link");
    (repository, state, node)
}

/// The link nodes of the rows of the link registry of `state`.
async fn registered_nodes(repository: &Arc<RepositoryContext>, state: &State) -> Vec<NodeID> {
    state
        .link_list(repository.clone())
        .await
        .expect("listing the registry")
        .iter()
        .map(LinkReference::local_node)
        .collect()
}

/// A commit refuses a registry row whose link node is not staged and is new to the revision, which
/// the commit would leave out, before it changes the link node or the row.
#[tokio::test]
async fn a_commit_refuses_a_registered_link_that_is_not_staged() {
    LORE_CONTEXT
        .scope(setup_test_execution(), async {
            let branch = in_memory::branch_id();
            for held in [LinkHeld::DirtyAdd, LinkHeld::BelowADirtyAdd] {
                let (repository, state, link) = state_registering_a_link(held).await;
                let flags = state
                    .node(repository.clone(), link)
                    .await
                    .expect("reading the link node")
                    .flags;

                let refused = commit_in_memory_revision(
                    repository.clone(),
                    &in_memory::token(),
                    state.clone(),
                    in_memory::metadata_on(branch),
                    Hash::default(),
                    Hash::default(),
                    branch,
                )
                .await
                .expect_err("the registry keeps a link the commit leaves out");

                assert!(refused.error.is_invalid_arguments(), "{refused}");
                let node = state
                    .node(repository.clone(), link)
                    .await
                    .expect("reading the link node");
                assert_eq!(node.flags, flags);
                assert_eq!(registered_nodes(&repository, &state).await, [link]);
            }
        })
        .await;
}

/// A commit takes a registered link staged as an add, and a later commit keeps it, unstaged then.
#[tokio::test]
async fn a_commit_takes_a_registered_link_staged_or_committed() {
    LORE_CONTEXT
        .scope(setup_test_execution(), async {
            let branch = in_memory::branch_id();
            let (repository, state, link) = state_registering_a_link(LinkHeld::Staged).await;

            let first = in_memory::commit(&repository, &state, Hash::default(), branch).await;
            let committed = in_memory::revision_state(&repository, first).await;
            assert_eq!(registered_nodes(&repository, &committed).await, [link]);

            in_memory::add(
                &committed,
                repository.clone(),
                ROOT_NODE,
                in_memory::file("NOTES.txt"),
                "NOTES.txt",
            )
            .await;
            let second = in_memory::commit(&repository, &committed, first, branch).await;
            let committed = in_memory::revision_state(&repository, second).await;
            assert_eq!(registered_nodes(&repository, &committed).await, [link]);
        })
        .await;
}

/// Rolling back a failed commit moves each linked branch it moved back to the latest it replaced,
/// clearing the divergent status it stored, and leaves a branch another commit moved since there.
/// A commit that published the revision pinning them keeps them.
#[tokio::test]
async fn rolling_back_a_commit_restores_its_branches_and_keeps_one_moved_since() {
    LORE_CONTEXT
        .scope(setup_test_execution(), async {
            let (immutable, mutable, _execution) =
                test_store_create().await.expect("making test stores");
            let repository = in_memory::repository(immutable, mutable);
            let (restored, moved_since) = (BranchId::from([1; 16]), BranchId::from([2; 16]));
            let [previous, signature, other] = [1, 2, 3].map(|byte| Hash::from([byte; 32]));
            let link_commits = LinkCommits::default();
            for branch in [restored, moved_since] {
                for (from, to, status) in [
                    (Hash::default(), previous, BranchLatestStatus::Convergent),
                    (previous, signature, BranchLatestStatus::Divergent),
                ] {
                    branch::store_latest(repository.clone(), branch, from, to, status)
                        .await
                        .expect("moving the branch");
                }
                link_commits.record(MovedLinkBranch {
                    repository: repository.clone(),
                    branch,
                    previous,
                    signature,
                    divergent: false,
                });
            }
            branch::store_latest(
                repository.clone(),
                moved_since,
                signature,
                other,
                BranchLatestStatus::Divergent,
            )
            .await
            .expect("another commit moving the branch");
            let latest = async |branch| {
                branch::load_latest(repository.clone(), branch)
                    .await
                    .expect("reading the latest")
            };

            link_commits
                .roll_back_unpublished((&repository, restored, signature))
                .await;
            assert_eq!(latest(restored).await, signature);
            link_commits.roll_back().await;

            assert_eq!(latest(restored).await, previous);
            assert!(
                !branch::load_latest_divergent(repository.clone(), restored)
                    .await
                    .expect("reading the latest status")
            );
            assert_eq!(latest(moved_since).await, other);
        })
        .await;
}

/// A revision of `repository` on `parent` adding `name`.
async fn child(
    repository: &std::sync::Arc<lore_revision::repository::RepositoryContext>,
    parent: Hash,
    name: &str,
) -> Hash {
    let state = if parent.is_zero() {
        State::new()
    } else {
        in_memory::revision_state(repository, parent).await
    };
    in_memory::add(
        &state,
        repository.clone(),
        ROOT_NODE,
        in_memory::file(name),
        name,
    )
    .await;
    in_memory::commit(repository, &state, parent, in_memory::branch_id()).await
}

/// A commit through a link replaces a latest on the history of either revision it builds on, the
/// second parent of a merge included, and refuses a latest on neither as advanced.
#[tokio::test]
async fn a_link_commit_replaces_a_latest_behind_either_base_and_refuses_another() {
    let (immutable, mutable, execution) = test_store_create().await.expect("creating the stores");
    LORE_CONTEXT
        .scope(execution, async move {
            let repository = in_memory::repository(immutable, mutable);
            let branch = in_memory::branch_id();
            let first = child(&repository, Hash::default(), "a.bin").await;
            let second = child(&repository, first, "b.bin").await;
            let unrelated = child(&repository, Hash::default(), "u.bin").await;
            let mount = path("vendor/lib");

            let behind_other =
                latest_behind_or_advanced(&repository, branch, &mount, &[unrelated, second], first)
                    .await;
            let on_neither =
                latest_behind_or_advanced(&repository, branch, &mount, &[unrelated], first).await;

            assert_eq!(behind_other.ok(), Some(first));
            assert!(on_neither.is_err_and(|err| err.is_branch_advanced()));
        })
        .await;
}

/// A read of a linked branch's latest that fails, here with `Cancelled`, fails the link's commit
/// with that failure.
#[tokio::test]
async fn a_failed_read_of_a_linked_branch_latest_fails_the_link_commit() {
    let (immutable, mutable, execution) = test_store_create().await.expect("creating the stores");
    let armed = Arc::new(AtomicBool::new(false));
    let cancelling = armed.clone();
    let mutable: Arc<dyn MutableStore> = HookedStore::wrap(
        mutable,
        move |call, _, _| match call {
            StoreCall::Load if cancelling.load(Ordering::Acquire) => {
                Err(StoreError::from(Cancelled))
            }
            _ => Ok(()),
        },
        None,
    );
    LORE_CONTEXT
        .scope(execution, async move {
            let repository = in_memory::repository(immutable, mutable);
            let pin = child(&repository, Hash::default(), "a.bin").await;
            let state = in_memory::revision_state(&repository, pin).await;
            armed.store(true, Ordering::Release);

            let replaced = latest_to_replace(
                &repository,
                in_memory::branch_id(),
                &state,
                &path("vendor/lib"),
            )
            .await;

            assert!(replaced.is_err_and(|err| err.is_cancelled()));
        })
        .await;
}

/// The latest a link's commit replaces, of a branch the linked repository holds no record of,
/// reads as none from the local store alone, without waiting for the remote: here the remote's
/// connect never completes.
#[tokio::test]
async fn the_latest_a_link_commit_replaces_is_read_from_the_local_store_alone() {
    LORE_CONTEXT
        .scope(setup_test_execution(), async {
            let hanging = lore_revision::protocol::lazy_shared_connect(std::future::pending());
            let repository = context_with_remote(
                RepositoryId::from(uuid::Uuid::now_v7()),
                RemoteState::Pending(hanging),
            )
            .await;

            let replaced = tokio::time::timeout(
                Duration::from_secs(10),
                latest_to_replace(
                    &repository,
                    BranchId::from(uuid::Uuid::now_v7()),
                    &State::new(),
                    &path("vendor/lib"),
                ),
            )
            .await
            .expect("the read doesn't wait for the remote");

            assert_eq!(replaced.ok(), Some(Hash::default()));
        })
        .await;
}

/// A cancel of the call while a link's commit walks the history of its branch fails the commit
/// with `Cancelled`.
#[tokio::test]
async fn a_cancel_while_a_link_commit_walks_the_history_is_not_read_as_advanced() {
    let (immutable, mutable, execution) = test_store_create().await.expect("creating the stores");
    let (repository, first, unrelated) = LORE_CONTEXT
        .scope(execution, async move {
            let repository = in_memory::repository(immutable, mutable);
            let first = child(&repository, Hash::default(), "a.bin").await;
            let unrelated = child(&repository, Hash::default(), "u.bin").await;
            (repository, first, unrelated)
        })
        .await;
    let cancellation = Cancellation::new();
    cancellation.cancel();

    let refused = LORE_CONTEXT
        .scope(
            cancellable_test_execution(cancellation),
            latest_behind_or_advanced(
                &repository,
                in_memory::branch_id(),
                &path("vendor/lib"),
                &[unrelated],
                first,
            ),
        )
        .await;

    assert!(refused.is_err_and(|err| err.is_cancelled()));
}

/// A cancel of the call while a link's commit walks the history of the branch's latest for the pin,
/// once the latest is on the history of no revision the commit builds on, fails the commit with
/// `Cancelled`.
#[tokio::test]
async fn a_cancel_while_a_link_commit_walks_the_history_of_its_latest_is_not_read_as_advanced() {
    let (immutable, mutable, execution) = test_store_create().await.expect("creating the stores");
    let (repository, first, unrelated) = LORE_CONTEXT
        .scope(execution, async move {
            let repository = in_memory::repository(immutable, mutable);
            let first = child(&repository, Hash::default(), "a.bin").await;
            let unrelated = child(&repository, Hash::default(), "u.bin").await;
            (repository, first, unrelated)
        })
        .await;
    let (mount, bases) = (path("vendor/lib"), [unrelated]);
    let refuse = |call: &Cancellation| {
        LORE_CONTEXT.scope(
            cancellable_test_execution(call.clone()),
            latest_behind_or_advanced(&repository, in_memory::branch_id(), &mount, &bases, first),
        )
    };
    let call = Cancellation::new();
    let refused = refuse(&call).await;
    assert!(refused.is_err_and(|err| err.is_branch_advanced()));
    let call = Cancellation::new();
    let counting = test_util::start_sweep(&call, 0);
    let on_history = LORE_CONTEXT
        .scope(
            cancellable_test_execution(call.clone()),
            branch::is_on_history_of(&repository, first, unrelated),
        )
        .await;
    test_util::end_sweep(&counting);
    assert!(!on_history);

    let call = Cancellation::new();
    let stopping = test_util::start_sweep(&call, counting.sites().len() + 1);
    let refused = refuse(&call).await;
    test_util::end_sweep(&stopping);

    assert!(stopping.stopped_at().is_some(), "{:?}", stopping.sites());
    assert!(refused.is_err_and(|err| err.is_cancelled()));
}
