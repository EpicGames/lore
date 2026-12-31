// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
use std::sync::Arc;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;

use lore_base::test_util::TempDir;
use lore_base::types::BranchId;
use lore_base::types::Context;
use lore_base::types::Hash;
use lore_error_set::FfiError;
use lore_revision::branch;
use lore_revision::filter::FilterMode;
use lore_revision::instance;
use lore_revision::link::LinkFlags;
use lore_revision::lock::causal_client::moves::check_source_scope;
use lore_revision::lock::causal_client::route::LockEntry;
use lore_revision::lock::causal_client::route::NoEntry;
use lore_revision::lock::causal_client::route::REPOSITORIES_AT_ONCE;
use lore_revision::lock::causal_client::route::RouteError;
use lore_revision::lock::causal_client::route::in_file_order;
use lore_revision::lock::causal_client::route::in_order_bounded;
use lore_revision::lock::causal_client::route::route;
use lore_revision::lock::file::query::QueryOptions;
use lore_revision::lock::file::query::query_causal;
use lore_revision::lock::file::release::ReleaseOptions;
use lore_revision::lock::file::release::release;
use lore_revision::lock::util::lock_path_node;
use lore_revision::lore::RepositoryId;
use lore_revision::metadata::Metadata;
use lore_revision::node::ROOT_NODE;
use lore_revision::repository::RemoteState;
use lore_revision::repository::RepositoryContext;
use lore_revision::repository::RepositoryPaths;
use lore_revision::scope::ScopeId;
use lore_revision::scope::default_scope_id;
use lore_revision::state::State;
use lore_revision::state::read_counting;
use lore_revision::state::read_counting::CountedRead;
use lore_revision::util::path::RelativePath;
use lore_transport::Connection;
use lore_transport::test_util::lock_server::ScriptedLockServer;

use crate::fs::filesystem_provider::test_store_create;
use crate::helper::in_execution;
use crate::helper::in_memory;
use crate::paged_remote::ClientStores;
use crate::refusal::BranchQueryAnswer;
use crate::refusal::RefusingRevision;
use crate::refusal::context_with_remote;

/// An in-memory repository of its own.
pub(super) async fn repository() -> Arc<RepositoryContext> {
    let (immutable, mutable, _execution) = test_store_create().await.expect("making test stores");
    in_memory::repository(immutable, mutable)
}

/// A file id of its own.
pub(super) fn file_id() -> Context {
    Context::from(uuid::Uuid::now_v7())
}

/// The entries of an acquisition go in ascending order of file id compared as bytes, which the
/// server requires, and a file named twice is sent once, by its first path.
#[test]
fn entries_go_in_ascending_file_id_order_each_file_once() {
    let files: Vec<Context> = (0..64).map(|_| file_id()).collect();
    let mut entries: Vec<LockEntry> = files
        .iter()
        .rev()
        .map(|file| (*file, 1, "p"))
        .chain([(files[3], 2, "again")])
        .map(|(file_id, node_id, path)| LockEntry {
            file_id,
            node_id,
            path: String::from(path),
        })
        .collect();
    in_file_order(&mut entries);
    assert_eq!(entries.len(), files.len());
    assert!(
        entries
            .windows(2)
            .all(|pair| <[u8; 16]>::from(pair[0].file_id) < <[u8; 16]>::from(pair[1].file_id))
    );
    assert!(entries.iter().all(|entry| entry.path == "p"));
}

/// Stores, through `repository`, metadata of `branch` that records `scope` where it is given, and
/// answers its hash.
async fn branch_metadata(
    repository: &Arc<RepositoryContext>,
    branch: BranchId,
    scope: Option<ScopeId>,
) -> Hash {
    child_metadata(repository, branch, scope, None).await
}

/// [`branch_metadata`] of a branch created from `parent`, where it is given.
async fn child_metadata(
    repository: &Arc<RepositoryContext>,
    branch: BranchId,
    scope: Option<ScopeId>,
    parent: Option<BranchId>,
) -> Hash {
    let mut metadata = Metadata::new();
    branch::metadata_populate(
        &mut metadata,
        branch,
        "routed",
        branch::default_category(),
        "test",
        0,
        parent
            .map(|branch| lore_base::types::BranchPoint {
                branch,
                revision: Hash::default(),
            })
            .into_iter()
            .collect(),
    )
    .expect("the branch metadata");
    if let Some(scope) = scope {
        metadata
            .set_binary(branch::SCOPE, scope.data())
            .expect("the branch scope");
    }
    metadata
        .serialize(repository.clone())
        .await
        .expect("the branch metadata stored")
}

/// Records metadata of `branch`, which records no scope, in the local store of each of
/// `repositories`, read through the stores of `repository`.
async fn record_branch(
    repository: &Arc<RepositoryContext>,
    repositories: &[RepositoryId],
    branch: BranchId,
) {
    for &id in repositories {
        let context = repository.to_link_context(id).await;
        let hash = branch_metadata(&context, branch, None).await;
        branch::mutable_store_metadata(context, branch, hash)
            .await
            .expect("the branch metadata recorded");
    }
}

/// A revision of a new repository holding `f.txt` and `g.txt`, and that repository's id.
async fn linked(repository: &Arc<RepositoryContext>) -> (RepositoryId, Hash) {
    let linked = RepositoryId::from(uuid::Uuid::now_v7());
    let pin = in_memory::linked_revision_holding(repository, linked, &["f.txt", "g.txt"]).await;
    (linked, pin)
}

/// Adds a link named `name` to the root of `pin` of `linked` at the root of `state`, with `flags`,
/// following its parent's branch.
async fn link_at(
    repository: &Arc<RepositoryContext>,
    state: &State,
    name: &str,
    pinned: (RepositoryId, Hash),
    flags: LinkFlags,
) {
    link_on(repository, state, name, pinned, BranchId::default(), flags).await;
}

/// [`link_at`] pinned to `branch`, the parent's branch where it is zero.
async fn link_on(
    repository: &Arc<RepositoryContext>,
    state: &State,
    name: &str,
    (linked, pin): (RepositoryId, Hash),
    branch: BranchId,
    flags: LinkFlags,
) {
    let node = in_memory::add(
        state,
        repository.clone(),
        ROOT_NODE,
        in_memory::link_node(name, linked, pin),
        name,
    )
    .await;
    state
        .link_add(repository.clone(), linked, branch, pin, node, flags)
        .await
        .expect("registering the link");
}

fn paths(names: &[&str]) -> Vec<RelativePath> {
    names
        .iter()
        .map(|name| RelativePath::new_from_initial_path(name).expect("a path"))
        .collect()
}

/// Each path is routed to the repository that owns its file, in that repository's scope, a later
/// path below a mount already resolved included; one linked file reached through two mounts is one
/// entry; and a path behind a link that doesn't follow its parent's branches has no entry.
#[tokio::test(flavor = "multi_thread")]
async fn paths_route_to_the_repository_that_owns_their_file() {
    in_execution(async {
        let repository = repository().await;
        let state = Arc::new(State::new());
        in_memory::add(
            &state,
            repository.clone(),
            ROOT_NODE,
            in_memory::file("top.txt"),
            "top.txt",
        )
        .await;
        let following = linked(&repository).await;
        link_at(&repository, &state, "a", following, LinkFlags::NoFlags).await;
        link_at(&repository, &state, "b", following, LinkFlags::NoFlags).await;
        let pinned = linked(&repository).await;
        link_at(
            &repository,
            &state,
            "p",
            pinned,
            LinkFlags::DisableAutoFollow,
        )
        .await;
        let branch = in_memory::branch_id();
        let revision = in_memory::commit(&repository, &state, Hash::default(), branch).await;
        let tree = in_memory::revision_state(&repository, revision).await;
        record_branch(&repository, &[repository.id, following.0], branch).await;
        let routes = route(
            &repository,
            &tree,
            branch,
            &paths(&["top.txt", "a/f.txt", "b/f.txt", "a/g.txt", "p/f.txt"]),
            FilterMode::Full,
        )
        .await
        .expect("routing the paths");
        assert_eq!(routes.repositories.len(), 2);
        let top = &routes.repositories[0];
        assert_eq!(top.repository.id, repository.id);
        assert_eq!(top.entries.len(), 1);
        assert_eq!(top.revision, revision);
        let owning = &routes.repositories[1];
        assert_eq!(owning.repository.id, following.0);
        assert_eq!(owning.revision, following.1);
        assert_eq!(owning.branch, branch);
        assert_eq!(owning.scope, default_scope_id(following.0));
        let mut routed: Vec<&str> = owning
            .entries
            .iter()
            .map(|entry| entry.path.as_str())
            .collect();
        routed.sort_unstable();
        assert_eq!(routed, ["a/f.txt", "a/g.txt"]);
        assert_eq!(
            routes.no_entry,
            [(
                String::from("p/f.txt"),
                NoEntry::Unfollowed {
                    mount: String::from("p"),
                    pin: pinned.1,
                }
            )]
        );
    })
    .await;
}

/// A path that names a directory, not a file, fails the routing as an invalid path.
#[tokio::test(flavor = "multi_thread")]
async fn a_path_naming_a_directory_is_an_invalid_path() {
    in_execution(async {
        let repository = repository().await;
        let state = Arc::new(State::new());
        let directory = in_memory::add(
            &state,
            repository.clone(),
            ROOT_NODE,
            in_memory::directory("dir"),
            "dir",
        )
        .await;
        in_memory::add(
            &state,
            repository.clone(),
            directory,
            in_memory::file("f.txt"),
            "f.txt",
        )
        .await;
        let branch = in_memory::branch_id();
        let revision = in_memory::commit(&repository, &state, Hash::default(), branch).await;
        let tree = in_memory::revision_state(&repository, revision).await;
        let routed = route(
            &repository,
            &tree,
            branch,
            &paths(&["dir"]),
            FilterMode::Full,
        )
        .await;
        assert!(routed.is_err_and(|err| err.is_invalid_path()));
    })
    .await;
}

/// A file the routed revision doesn't hold has no entry.
#[tokio::test(flavor = "multi_thread")]
async fn a_path_the_revision_does_not_hold_has_no_entry() {
    in_execution(async {
        let repository = repository().await;
        let state = Arc::new(State::new());
        in_memory::add(
            &state,
            repository.clone(),
            ROOT_NODE,
            in_memory::file("top.txt"),
            "top.txt",
        )
        .await;
        let branch = in_memory::branch_id();
        let revision = in_memory::commit(&repository, &state, Hash::default(), branch).await;
        let tree = in_memory::revision_state(&repository, revision).await;
        let routes = route(
            &repository,
            &tree,
            branch,
            &paths(&["missing.txt"]),
            FilterMode::Full,
        )
        .await
        .expect("routing the paths");
        assert!(routes.repositories.is_empty());
        assert_eq!(
            routes.no_entry,
            [(String::from("missing.txt"), NoEntry::NotInRevision)]
        );
    })
    .await;
}

/// A path the view leaves out has no route, and is routed where the view isn't asked: where only the
/// ignore rules are, and where no filter is.
#[tokio::test(flavor = "multi_thread")]
async fn a_path_the_view_leaves_out_is_routed_only_where_the_view_is_not_asked() {
    in_execution(async {
        let repository = repository().await;
        let state = Arc::new(State::new());
        for name in ["top.txt", "out.txt"] {
            in_memory::add(
                &state,
                repository.clone(),
                ROOT_NODE,
                in_memory::file(name),
                name,
            )
            .await;
        }
        let branch = in_memory::branch_id();
        let revision = in_memory::commit(&repository, &state, Hash::default(), branch).await;
        let tree = in_memory::revision_state(&repository, revision).await;
        record_branch(&repository, &[repository.id], branch).await;
        let filtered = Arc::new(
            repository.to_filter_context(Arc::new(crate::helper::test_filter(&[], &["/out.txt"]))),
        );
        for (filters, expected) in [
            (FilterMode::Full, &["top.txt"][..]),
            (FilterMode::Ignore, &["out.txt", "top.txt"]),
            (FilterMode::empty(), &["out.txt", "top.txt"]),
        ] {
            let routes = route(
                &filtered,
                &tree,
                branch,
                &paths(&["top.txt", "out.txt"]),
                filters,
            )
            .await
            .expect("routing the paths");
            let mut routed: Vec<&str> = routes
                .repositories
                .iter()
                .flat_map(|route| route.entries.iter().map(|entry| entry.path.as_str()))
                .collect();
            routed.sort_unstable();
            assert_eq!(routed, expected, "{filters:?}");
            assert!(routes.no_entry.is_empty());
        }
    })
    .await;
}

/// Where only the ignore rules are asked, a path below a link that they name and the linked revision
/// doesn't hold has no route, whether or not the link follows the branch. Any other path below the
/// link is answered as where no rule names it: a file the linked revision holds is routed, and a
/// missing one has no entry.
#[tokio::test(flavor = "multi_thread")]
async fn a_path_the_ignore_rules_leave_out_below_a_link_has_no_route() {
    in_execution(async {
        let repository = repository().await;
        let state = Arc::new(State::new());
        let following = linked(&repository).await;
        link_at(&repository, &state, "lib", following, LinkFlags::NoFlags).await;
        let pinned = linked(&repository).await;
        link_at(
            &repository,
            &state,
            "p",
            pinned,
            LinkFlags::DisableAutoFollow,
        )
        .await;
        let branch = in_memory::branch_id();
        let revision = in_memory::commit(&repository, &state, Hash::default(), branch).await;
        let tree = in_memory::revision_state(&repository, revision).await;
        record_branch(&repository, &[repository.id, following.0], branch).await;
        let ignoring = Arc::new(repository.to_filter_context(Arc::new(
            crate::helper::test_filter(&["/lib/f.txt", "*.log"], &["/lib/"]),
        )));
        let routes = route(
            &ignoring,
            &tree,
            branch,
            &paths(&["lib/f.txt", "lib/new.log", "p/new.log", "lib/missing.txt"]),
            FilterMode::Ignore,
        )
        .await
        .expect("routing the paths");
        let routed: Vec<&str> = routes
            .repositories
            .iter()
            .flat_map(|route| route.entries.iter().map(|entry| entry.path.as_str()))
            .collect();
        assert_eq!(routed, ["lib/f.txt"]);
        assert_eq!(
            routes.no_entry,
            [(String::from("lib/missing.txt"), NoEntry::NotInRevision)]
        );
    })
    .await;
}

/// With no filter asked, a path behind a link that doesn't follow its parent's branches reads no node:
/// one whose file the link's revision holds costs the reads of one it doesn't hold.
#[tokio::test]
async fn with_no_filter_a_path_behind_an_unfollowed_link_reads_no_node() {
    in_execution(async {
        let repository = repository().await;
        let state = Arc::new(State::new());
        let pinned = linked(&repository).await;
        link_at(
            &repository,
            &state,
            "p",
            pinned,
            LinkFlags::DisableAutoFollow,
        )
        .await;
        let branch = in_memory::branch_id();
        let revision = in_memory::commit(&repository, &state, Hash::default(), branch).await;
        let tree = in_memory::revision_state(&repository, revision).await;
        let routed = async |path: &str| {
            let routes = route(
                &repository,
                &tree,
                branch,
                &paths(&[path]),
                FilterMode::empty(),
            )
            .await
            .expect("routing the path");
            assert!(matches!(
                routes.no_entry[..],
                [(_, NoEntry::Unfollowed { .. })]
            ));
        };
        routed("p/f.txt").await;
        routed("p/missing.txt").await;
        let mut reads = Vec::new();
        for path in ["p/f.txt", "p/missing.txt"] {
            let _counting = read_counting::count(CountedRead::RuntimeLock);
            let before = read_counting::thread_count(CountedRead::RuntimeLock);
            routed(path).await;
            reads.push(read_counting::thread_count(CountedRead::RuntimeLock) - before);
        }
        assert_eq!(reads[0], reads[1], "reads of a held and a missing file");
    })
    .await;
}

/// Two mounts of one repository at different revisions, one at the top level and one inside
/// another linked repository, fail the routing as diverging pins naming both mounts, as one
/// request carries one revision.
#[tokio::test(flavor = "multi_thread")]
async fn two_mounts_of_one_repository_at_different_pins_diverge() {
    in_execution(async {
        let repository = repository().await;
        let inner = RepositoryId::from(uuid::Uuid::now_v7());
        let top_pin = in_memory::linked_revision_holding(&repository, inner, &["f.txt"]).await;
        let nested_pin =
            in_memory::linked_revision_holding(&repository, inner, &["f.txt", "g.txt"]).await;
        let outer = linking(&repository, (inner, nested_pin), BranchId::default()).await;
        let state = Arc::new(State::new());
        link_at(
            &repository,
            &state,
            "b",
            (inner, top_pin),
            LinkFlags::NoFlags,
        )
        .await;
        link_at(&repository, &state, "a", outer, LinkFlags::NoFlags).await;
        let branch = in_memory::branch_id();
        let revision = in_memory::commit(&repository, &state, Hash::default(), branch).await;
        let tree = in_memory::revision_state(&repository, revision).await;
        let routed = route(
            &repository,
            &tree,
            branch,
            &paths(&["b/f.txt", "a/x/f.txt"]),
            FilterMode::Full,
        )
        .await;
        let Err(RouteError::LinkPinsDiverge(diverging)) = routed else {
            panic!("the routing didn't fail as diverging pins");
        };
        assert_eq!(diverging.mounts, "b, a/x");
    })
    .await;
}

/// Two mounts of one repository at one revision, one following the branch and one inside another
/// linked repository pinned to another branch, fail the routing as diverging pins naming both
/// mounts, as one request carries one branch.
#[tokio::test(flavor = "multi_thread")]
async fn two_mounts_of_one_repository_on_different_branches_diverge() {
    in_execution(async {
        let repository = repository().await;
        let inner = linked(&repository).await;
        let other_branch = BranchId::from([5u8; 16].as_slice());
        let outer = linking(&repository, inner, other_branch).await;
        let state = Arc::new(State::new());
        link_at(&repository, &state, "b", inner, LinkFlags::NoFlags).await;
        link_at(&repository, &state, "a", outer, LinkFlags::NoFlags).await;
        let branch = in_memory::branch_id();
        let revision = in_memory::commit(&repository, &state, Hash::default(), branch).await;
        let tree = in_memory::revision_state(&repository, revision).await;
        let routed = route(
            &repository,
            &tree,
            branch,
            &paths(&["b/f.txt", "a/x/f.txt"]),
            FilterMode::Full,
        )
        .await;
        let Err(RouteError::LinkPinsDiverge(diverging)) = routed else {
            panic!("the routing didn't fail as diverging pins");
        };
        assert_eq!(diverging.mounts, "b, a/x");
    })
    .await;
}

/// A revision of a new repository holding `o.txt` and a link at `x` to `inner` pinned to `branch`,
/// the parent's where it is zero, and that repository's id.
async fn linking(
    repository: &Arc<RepositoryContext>,
    inner: (RepositoryId, Hash),
    branch: BranchId,
) -> (RepositoryId, Hash) {
    let outer = RepositoryId::from(uuid::Uuid::now_v7());
    let context = repository.to_link_context(outer).await;
    let state = Arc::new(State::new());
    in_memory::add(
        &state,
        context.clone(),
        ROOT_NODE,
        in_memory::file("o.txt"),
        "o.txt",
    )
    .await;
    link_on(&context, &state, "x", inner, branch, LinkFlags::NoFlags).await;
    let pin = in_memory::commit(&context, &state, Hash::default(), in_memory::branch_id()).await;
    (outer, pin)
}

/// A path below a link inside a linked repository is routed to the innermost repository, and a
/// later path below the outer mount alone to the outer linked repository, at its own revision.
#[tokio::test(flavor = "multi_thread")]
async fn paths_through_nested_links_route_to_each_owning_repository() {
    in_execution(async {
        let repository = repository().await;
        let inner = linked(&repository).await;
        let (outer, outer_pin) = linking(&repository, inner, BranchId::default()).await;
        let state = Arc::new(State::new());
        link_at(
            &repository,
            &state,
            "a",
            (outer, outer_pin),
            LinkFlags::NoFlags,
        )
        .await;
        let branch = in_memory::branch_id();
        let revision = in_memory::commit(&repository, &state, Hash::default(), branch).await;
        let tree = in_memory::revision_state(&repository, revision).await;
        record_branch(&repository, &[repository.id, inner.0, outer], branch).await;
        let routes = route(
            &repository,
            &tree,
            branch,
            &paths(&["a/x/f.txt", "a/o.txt", "a/x/g.txt"]),
            FilterMode::Full,
        )
        .await
        .expect("routing the paths");
        assert!(routes.no_entry.is_empty());
        let owners: Vec<(RepositoryId, Hash, usize)> = routes
            .repositories
            .iter()
            .map(|owning| (owning.repository.id, owning.revision, owning.entries.len()))
            .collect();
        assert_eq!(owners, [(inner.0, inner.1, 2), (outer, outer_pin, 1)]);
    })
    .await;
}

/// A path that crosses back into a repository it came from fails as a cycle, routed alone and
/// routed after a path that recorded the mount it resumes from: the resumed walk knows the
/// repositories the mount was reached through. The command's repository links `b` to a repository
/// that links `x` back to it.
#[tokio::test(flavor = "multi_thread")]
async fn a_path_crossing_back_into_a_repository_is_a_cycle_whatever_paths_came_before() {
    in_execution(async {
        let repository = repository().await;
        let earlier = Arc::new(State::new());
        in_memory::add(
            &earlier,
            repository.clone(),
            ROOT_NODE,
            in_memory::file("f.txt"),
            "f.txt",
        )
        .await;
        let back = in_memory::commit(
            &repository,
            &earlier,
            Hash::default(),
            in_memory::branch_id(),
        )
        .await;
        let linking_back = linking(&repository, (repository.id, back), BranchId::default()).await;
        let state = Arc::new(State::new());
        link_at(&repository, &state, "b", linking_back, LinkFlags::NoFlags).await;
        let branch = in_memory::branch_id();
        let revision = in_memory::commit(&repository, &state, Hash::default(), branch).await;
        let tree = in_memory::revision_state(&repository, revision).await;
        for names in [&["b/x/f.txt"][..], &["b/o.txt", "b/x/f.txt"]] {
            let routed = route(&repository, &tree, branch, &paths(names), FilterMode::Full).await;
            assert!(
                routed.as_ref().is_err_and(RouteError::is_internal),
                "{names:?}: {:?}",
                routed.err()
            );
        }
    })
    .await;
}

/// A revision holding `d/f.txt`, whose nodes a store fails to read, on a branch, with the
/// repository that reads it and its stores.
async fn revision_failing_reads() -> (Arc<RepositoryContext>, Arc<State>, BranchId, ClientStores) {
    let (immutable, mutable, _) = test_store_create().await.expect("making test stores");
    let (stores, counting) = crate::paged_remote::counted_stores_over(immutable, mutable);
    let writer = in_memory::repository(stores.immutable.clone(), stores.mutable.clone());
    let state = Arc::new(State::new());
    let directory = in_memory::add(
        &state,
        writer.clone(),
        ROOT_NODE,
        in_memory::directory("d"),
        "d",
    )
    .await;
    in_memory::add(
        &state,
        writer.clone(),
        directory,
        in_memory::file("f.txt"),
        "f.txt",
    )
    .await;
    let branch = in_memory::branch_id();
    let revision = in_memory::commit(&writer, &state, Hash::default(), branch).await;
    let reader = stores.strict_reader();
    let tree = in_memory::revision_state(&reader, revision).await;
    tree.block(reader.clone(), 0)
        .await
        .expect("the root's block reads");
    let block = tree
        .block_hash_for_tests(0)
        .expect("the root's block is stored");
    tree.set_block_cache_limit_for_tests(0);
    counting.fail_reads_of([block]);
    (reader, tree, branch, stores)
}

/// A path an ignore rule names whose read fails isn't left out: whether the tree holds it is
/// unknown, so the ignore rules, asked alone, answer the failed read.
#[tokio::test(flavor = "multi_thread")]
async fn the_ignore_rules_alone_do_not_leave_out_a_path_whose_read_fails() {
    in_execution(async {
        let (reader, tree, _, _) = revision_failing_reads().await;
        let ignoring = Arc::new(
            reader.to_filter_context(Arc::new(crate::helper::test_filter(&["f.txt"], &[]))),
        );
        let path = &paths(&["d/f.txt"])[0];
        let node = lock_path_node(&ignoring, &tree, path, FilterMode::Ignore)
            .await
            .expect("asking the ignore rules");
        assert!(
            matches!(&node, Some(Err(error)) if error.is_disconnected()),
            "{node:?}"
        );
    })
    .await;
}

/// A release through the original lock service fails with the failed read of a path it names,
/// whether or not an ignore rule names the path, not as a release of a path the tree doesn't hold.
#[tokio::test(flavor = "multi_thread")]
async fn an_original_release_fails_with_the_failed_read_of_its_path() {
    in_execution(async {
        let (reader, tree, branch, stores) = revision_failing_reads().await;
        let root = TempDir::new("lore-original-release-failed-read-");
        for ignored in [&[][..], &["f.txt"]] {
            let repository = Arc::new(
                RepositoryContext::new_with_state(
                    Some(RepositoryPaths::new(
                        root.path().to_path_buf(),
                        root.child(".lore"),
                    )),
                    stores.immutable.clone(),
                    stores.mutable.clone(),
                    reader.id,
                    reader.instance_id,
                    RemoteState::Connected(Connection::detached(Vec::new())),
                    Arc::new(crate::helper::test_filter(ignored, &[])),
                    None,
                )
                .with_write_token(in_memory::token())
                .strict_local_reads(),
            );
            instance::store_current_anchor(&repository, tree.revision())
                .await
                .expect("the current revision recorded");
            instance::store_current_anchor_branch(&repository, branch)
                .await
                .expect("the current branch recorded");
            let read = tree
                .find_node(repository.clone(), "d/f.txt")
                .await
                .expect_err("the read fails");
            assert!(!read.is_node_not_found() && !read.is_internal(), "{read:?}");
            let released = release(
                repository,
                ReleaseOptions {
                    paths: crate::helper::path_arguments(root.path(), &["d/f.txt"]),
                    branch: String::new(),
                    owner: String::new(),
                    owner_id: String::new(),
                    holder: String::new(),
                },
            )
            .await;
            assert_eq!(
                released.map_err(|error| error.ffi_code()),
                Err(read.ffi_code()),
                "ignored {ignored:?}"
            );
        }
    })
    .await;
}

/// A read on a path's way that fails, rather than finding no node, fails the routing with it: the
/// path isn't answered as one the revision doesn't hold.
#[tokio::test(flavor = "multi_thread")]
async fn a_failed_read_on_a_path_s_way_fails_the_routing() {
    in_execution(async {
        let (reader, tree, branch, _) = revision_failing_reads().await;
        let routed = route(
            &reader,
            &tree,
            branch,
            &paths(&["d/f.txt"]),
            FilterMode::empty(),
        )
        .await;
        assert!(
            routed.as_ref().is_err_and(RouteError::is_disconnected),
            "{:?}",
            routed.map(|routes| routes.no_entry)
        );
    })
    .await;
}

/// A path that crosses more links than a walk follows fails, routed alone and routed after a path
/// that recorded the first mount it crosses: the walk resumed from that mount counts the link
/// crossed to reach it. The command's repository links `a` to the outermost of eight repositories
/// that each link `x` to the next, the innermost to one holding `f.txt`.
#[tokio::test(flavor = "multi_thread")]
async fn a_path_past_the_link_depth_fails_whatever_paths_came_before() {
    in_execution(async {
        let repository = repository().await;
        let mut linked_at = linked(&repository).await;
        for _ in 0..lore_revision::state::MAX_LINK_DEPTH {
            linked_at = linking(&repository, linked_at, BranchId::default()).await;
        }
        let state = Arc::new(State::new());
        link_at(&repository, &state, "a", linked_at, LinkFlags::NoFlags).await;
        let branch = in_memory::branch_id();
        let revision = in_memory::commit(&repository, &state, Hash::default(), branch).await;
        let tree = in_memory::revision_state(&repository, revision).await;
        let deep = format!(
            "a{}/f.txt",
            "/x".repeat(lore_revision::state::MAX_LINK_DEPTH)
        );
        for names in [vec![deep.as_str()], vec!["a/o.txt", deep.as_str()]] {
            let routed = route(&repository, &tree, branch, &paths(&names), FilterMode::Full).await;
            assert!(
                routed.as_ref().is_err_and(RouteError::is_internal),
                "{names:?}: {:?}",
                routed.err()
            );
        }
    })
    .await;
}

/// A repository over in-memory stores whose remote is `revision`, holding `top.txt` on `branch` in
/// a revision of its own, with no metadata of the branch in its local store: the repository and
/// that revision's tree.
async fn routed_over(
    revision: RefusingRevision,
    branch: BranchId,
) -> (Arc<RepositoryContext>, Arc<State>) {
    let id = RepositoryId::from(uuid::Uuid::now_v7());
    let remote = Connection::detached_revision(Vec::new(), Ok(()), id, Arc::new(revision));
    let (repository, _, tree) = holding_top(id, remote, branch).await;
    (repository, tree)
}

/// The repository `id` over in-memory stores whose remote is `remote`, holding `top.txt` on
/// `branch` in a revision of its own, with no metadata of the branch in its local store: the
/// repository, that revision and its tree.
async fn holding_top(
    id: RepositoryId,
    remote: Arc<Connection>,
    branch: BranchId,
) -> (Arc<RepositoryContext>, Hash, Arc<State>) {
    let repository = context_with_remote(id, RemoteState::Connected(remote)).await;
    let state = Arc::new(State::new());
    in_memory::add(
        &state,
        repository.clone(),
        ROOT_NODE,
        in_memory::file("top.txt"),
        "top.txt",
    )
    .await;
    let revision = in_memory::commit(&repository, &state, Hash::default(), branch).await;
    let tree = in_memory::revision_state(&repository, revision).await;
    (repository, revision, tree)
}

/// A branch whose metadata only the remote holds routes to the scope that metadata records, not
/// the repository's default scope, and its metadata is then in the local store.
#[tokio::test(flavor = "multi_thread")]
async fn a_branch_only_the_remote_knows_routes_to_its_scope_and_is_cached() {
    in_execution(async {
        let branch = in_memory::branch_id();
        let scope = ScopeId::from(uuid::Uuid::now_v7());
        let metadata = branch_metadata(&repository().await, branch, Some(scope)).await;
        let (repository, tree) = routed_over(
            RefusingRevision {
                metadata: Some(metadata),
                ..RefusingRevision::holding_none()
            },
            branch,
        )
        .await;
        assert_eq!(
            branch_metadata(&repository, branch, Some(scope)).await,
            metadata
        );
        assert_eq!(
            branch::scope_of(repository.clone(), branch).await.unwrap(),
            None
        );
        let routes = route(
            &repository,
            &tree,
            branch,
            &paths(&["top.txt"]),
            FilterMode::Full,
        )
        .await
        .expect("routing the paths");
        assert_eq!(routes.repositories.len(), 1);
        assert_eq!(routes.repositories[0].scope, scope);
        assert_eq!(
            branch::scope_of(repository.clone(), branch).await.unwrap(),
            Some(scope)
        );
    })
    .await;
}

/// A move the server doesn't check is refused as invalid arguments where the source branch is in
/// another scope than the branch that takes the locks, and passes where both are in one scope or
/// neither the instance nor the remote knows the source. A branch the remote holds is in the scope
/// the remote's metadata records, or in the default scope where that records none, whatever its
/// parent's, and the check leaves the branch's local metadata as it is. A branch that isn't pushed
/// is in the scope it names, or else in that of the first branch of its stack the remote holds.
#[tokio::test(flavor = "multi_thread")]
async fn a_move_the_server_does_not_check_is_refused_from_another_scope() {
    in_execution(async {
        let [
            main,
            same,
            apart,
            back,
            remote_only,
            child,
            back_child,
            named,
            unknown,
        ] = std::array::from_fn(|_| in_memory::branch_id());
        let isolated = Some(ScopeId::from(uuid::Uuid::now_v7()));
        let pushed = [
            (main, None, None),
            (same, None, None),
            (apart, isolated, None),
            (back, None, Some(apart)),
            (remote_only, isolated, None),
        ];
        let stores = repository().await;
        let mut service = RefusingRevision::holding_none();
        for (branch, scope, parent) in pushed {
            let metadata = child_metadata(&stores, branch, scope, parent).await;
            service.metadata_of.insert(branch, metadata);
        }
        let (repository, _tree) = routed_over(service, remote_only).await;
        for (branch, scope, parent) in pushed {
            let metadata = child_metadata(&repository, branch, scope, parent).await;
            if branch != remote_only {
                branch::mutable_store_metadata(repository.clone(), branch, metadata)
                    .await
                    .expect("the branch metadata recorded");
            }
        }
        for (branch, scope, parent) in [
            (child, None, apart),
            (back_child, None, back),
            (named, isolated, main),
        ] {
            let metadata = child_metadata(&repository, branch, scope, Some(parent)).await;
            branch::mutable_store_metadata(repository.clone(), branch, metadata)
                .await
                .expect("the branch metadata recorded");
        }

        for (branch, from, passes) in [
            (main, same, true),
            (main, apart, false),
            (main, back, true),
            (apart, back, false),
            (main, remote_only, false),
            (child, apart, true),
            (apart, child, true),
            (child, main, false),
            (main, child, false),
            (main, back_child, true),
            (apart, back_child, false),
            (main, named, false),
            (apart, named, true),
            (main, unknown, true),
        ] {
            let checked = check_source_scope(&repository, branch, from).await;
            assert_eq!(checked.is_ok(), passes, "{checked:?}");
            assert!(checked.is_ok() || checked.is_err_and(|err| err.is_invalid_arguments()));
        }
        assert_eq!(
            branch::scope_of(repository.clone(), remote_only)
                .await
                .unwrap(),
            None
        );
    })
    .await;
}

/// The check of a move's scopes fails as a read of either branch's metadata on the remote fails,
/// though the instance knows both branches, rather than take what the instance knows.
#[tokio::test(flavor = "multi_thread")]
async fn a_failed_read_of_a_move_s_scopes_fails_the_check() {
    in_execution(async {
        let [branch, from] = std::array::from_fn(|_| in_memory::branch_id());
        let metadata = branch_metadata(&repository().await, from, None).await;
        for source_read in [false, true] {
            let mut service = RefusingRevision::answering(BranchQueryAnswer::Disconnected);
            if source_read {
                service.metadata_of.insert(from, metadata);
            }
            let (repository, _tree) = routed_over(service, branch).await;
            record_branch(&repository, &[repository.id], branch).await;
            record_branch(&repository, &[repository.id], from).await;
            let checked = check_source_scope(&repository, branch, from).await;
            assert!(
                checked.as_ref().is_err_and(|err| err.is_disconnected()),
                "source read: {source_read}, {checked:?}"
            );
        }
    })
    .await;
}

/// A branch neither the local store nor the remote holds fails the routing as `BranchNotFound`.
#[tokio::test(flavor = "multi_thread")]
async fn a_branch_neither_the_instance_nor_the_remote_holds_is_not_found() {
    in_execution(async {
        let branch = in_memory::branch_id();
        let (repository, tree) = routed_over(RefusingRevision::holding_none(), branch).await;
        let routed = route(
            &repository,
            &tree,
            branch,
            &paths(&["top.txt"]),
            FilterMode::Full,
        )
        .await;
        assert!(
            routed.as_ref().is_err_and(RouteError::is_branch_not_found),
            "{:?}",
            routed.err()
        );
    })
    .await;
}

/// A branch the local store lacks, whose metadata the remote answers as the zero hash, fails the
/// routing as `BranchNotFound`.
#[tokio::test(flavor = "multi_thread")]
async fn a_branch_the_remote_holds_no_metadata_of_is_not_found() {
    in_execution(async {
        let branch = in_memory::branch_id();
        let (repository, tree) = routed_over(
            RefusingRevision {
                metadata: Some(Hash::default()),
                ..RefusingRevision::holding_none()
            },
            branch,
        )
        .await;
        let routed = route(
            &repository,
            &tree,
            branch,
            &paths(&["top.txt"]),
            FilterMode::Full,
        )
        .await;
        assert!(
            routed.as_ref().is_err_and(RouteError::is_branch_not_found),
            "{:?}",
            routed.err()
        );
    })
    .await;
}

/// A branch the local store lacks, routed while the remote's read of its metadata fails on a lost
/// connection, fails the routing as that lost connection, to be retried, not as `BranchNotFound`.
#[tokio::test(flavor = "multi_thread")]
async fn a_branch_routed_while_the_remote_metadata_read_fails_fails_as_that_read() {
    in_execution(async {
        let branch = in_memory::branch_id();
        let (repository, tree) = routed_over(
            RefusingRevision::answering(BranchQueryAnswer::Disconnected),
            branch,
        )
        .await;
        let routed = route(
            &repository,
            &tree,
            branch,
            &paths(&["top.txt"]),
            FilterMode::Full,
        )
        .await;
        assert!(
            routed.as_ref().is_err_and(RouteError::is_disconnected),
            "{:?}",
            routed.err()
        );
    })
    .await;
}

/// `lore lock query` without a branch, on an instance whose local store holds no metadata of the
/// branch it is on, asks in the scope the remote's metadata of that branch records, not the
/// repository's default scope.
#[tokio::test(flavor = "multi_thread")]
async fn a_query_without_a_branch_asks_in_the_scope_the_remote_records() {
    in_execution(async {
        let branch = in_memory::branch_id();
        let scope = ScopeId::from(uuid::Uuid::now_v7());
        let metadata = branch_metadata(&repository().await, branch, Some(scope)).await;
        let id = RepositoryId::from(uuid::Uuid::now_v7());
        let server = ScriptedLockServer::new();
        let remote = Connection::detached_revision(
            Vec::new(),
            Ok(()),
            id,
            Arc::new(RefusingRevision {
                metadata: Some(metadata),
                ..RefusingRevision::holding_none()
            }),
        )
        .with_lock(id, server.lock(id).await);
        let (repository, revision, _) = holding_top(id, remote.clone(), branch).await;
        instance::store_current_anchor(&repository, revision)
            .await
            .expect("the current revision recorded");
        instance::store_current_anchor_branch(&repository, branch)
            .await
            .expect("the current branch recorded");
        assert_eq!(
            branch::scope_of(repository.clone(), branch).await.unwrap(),
            None
        );
        assert_eq!(
            branch_metadata(&repository, branch, Some(scope)).await,
            metadata
        );
        query_causal(
            repository,
            remote,
            QueryOptions {
                branch: String::new(),
                owner: String::new(),
                path: String::new(),
            },
        )
        .await
        .expect("the query");
        let queries = server.queries();
        assert_eq!(queries.len(), 1);
        assert!(queries[0].branch.is_empty());
        assert_eq!(queries[0].scope_id, bytes::Bytes::from(scope));
    })
    .await;
}

/// A lookup of [`in_order_bounded`] that counts the lookups in flight in `in_flight`, the most at
/// once in `peak`, and those that ended in `ended`, and fails where `failing` names its index.
async fn counted_lookup(
    at: usize,
    failing: Option<usize>,
    (in_flight, peak, ended): (&AtomicUsize, &AtomicUsize, &AtomicUsize),
) -> Result<usize, usize> {
    let now = in_flight.fetch_add(1, Ordering::Relaxed) + 1;
    peak.fetch_max(now, Ordering::Relaxed);
    tokio::time::sleep(std::time::Duration::from_millis(2)).await;
    in_flight.fetch_sub(1, Ordering::Relaxed);
    ended.fetch_add(1, Ordering::Relaxed);
    if failing == Some(at) { Err(at) } else { Ok(at) }
}

/// The scope lookups of more owning repositories than [`REPOSITORIES_AT_ONCE`] run at most that
/// many at once and answer in the repositories' order; after a failure no more start, and those
/// already started end before the failure returns.
#[tokio::test(flavor = "multi_thread")]
async fn scope_lookups_run_bounded_in_the_repositories_order() {
    let count = REPOSITORIES_AT_ONCE * 2 + 1;
    let (in_flight, peak, ended) = (
        AtomicUsize::new(0),
        AtomicUsize::new(0),
        AtomicUsize::new(0),
    );
    let counters = (&in_flight, &peak, &ended);
    let mut answered = Vec::new();
    in_order_bounded(
        count,
        |at| counted_lookup(at, None, counters),
        |at, found| answered.push((at, found)),
    )
    .await
    .expect("every lookup succeeds");
    assert_eq!(peak.load(Ordering::Relaxed), REPOSITORIES_AT_ONCE);
    assert_eq!(answered, (0..count).map(|at| (at, at)).collect::<Vec<_>>());

    let (in_flight, peak, ended) = (
        AtomicUsize::new(0),
        AtomicUsize::new(0),
        AtomicUsize::new(0),
    );
    let counters = (&in_flight, &peak, &ended);
    let started = AtomicUsize::new(0);
    let failure = in_order_bounded(
        count,
        |at| {
            started.fetch_add(1, Ordering::Relaxed);
            counted_lookup(at, Some(1), counters)
        },
        |_, _| {},
    )
    .await
    .expect_err("the failed lookup fails the lookups");
    assert_eq!(failure, 1);
    assert!(started.load(Ordering::Relaxed) < count);
    assert_eq!(
        ended.load(Ordering::Relaxed),
        started.load(Ordering::Relaxed)
    );
}
