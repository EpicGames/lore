// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
//! Whether a plain instance creates a directory under its view
//! ([`lore_revision::fs::created_directory::creates_directory`]): the answers the view gives at
//! the directory, which read nothing below it, and the answers its subtree gives.

use std::sync::Arc;

use lore_base::runtime::LORE_CONTEXT;
use lore_revision::filter::FilterMode;
use lore_revision::filter::FilterStates;
use lore_revision::fs::created_directory::AheadTasks;
use lore_revision::fs::created_directory::creates_directory;
use lore_revision::fs::created_directory::fetch_ahead_limit;
use lore_revision::node::*;
use lore_revision::repository::RepositoryContext;
use lore_revision::state::State;
use lore_revision::state::StateError;
use lore_revision::util::path::RelativePath;
use lore_storage::hash::hash_string;

use crate::fs::filesystem_provider::setup_test_execution;
use crate::repository::clone::CLONED_TREE_CASES;
use crate::repository::clone::cloned_tree;
use crate::repository::clone::cloned_tree_with_links;
use crate::repository::clone::spanning_entries;
use crate::repository::clone::spanning_views;
use crate::repository::clone::staged_tree;
use crate::repository::test_helpers::working_tree_repository_filtered;
use crate::state::add;
use crate::state::directory;
use crate::state::file;
use crate::state::null_repository_viewing;

/// The example view: `a/b` named, `a/c/file.txt` named, `.bat` files below `a` kept.
const EXAMPLE_VIEW: &[&str] = &["**", "!/a/**/*.bat", "!/a/b/", "!/a/c/file.txt"];
/// A view of name rules, which applies at any depth and excludes no directory.
const NAME_VIEW: &[&str] = &["*.txt", "*.thing"];
/// The files of the tree the tests walk. `a/g` and `a/h/empty` are directories the tree holds
/// empty.
const FILES: &[&str] = &[
    "a/b/x.txt",
    "a/c/file.txt",
    "a/c/other.txt",
    "a/d/some.thing",
    "a/e/f/deep.bat",
    "top.txt",
    "z/y.txt",
];
const EMPTY_DIRECTORIES: &[&str] = &["a/g", "a/h/empty"];

/// A State holding [`FILES`] and [`EMPTY_DIRECTORIES`].
async fn tree(repository: &Arc<RepositoryContext>) -> Arc<State> {
    let state = State::new();
    for path in FILES.iter().chain(EMPTY_DIRECTORIES) {
        let mut parent = ROOT_NODE;
        let names: Vec<&str> = path.split('/').collect();
        for (depth, name) in names.iter().enumerate() {
            let is_file = depth + 1 == names.len() && FILES.contains(path);
            parent = match state
                .find_subnode(repository.clone(), parent, hash_string(name))
                .await
            {
                Ok(found) => found,
                Err(_) if is_file => add(&state, repository, parent, file(name), name).await,
                Err(_) => add(&state, repository, parent, directory(name), name).await,
            };
        }
    }
    state
}

/// The view states a walk stepping each directory down to `path` reaches there.
fn states_at(repository: &RepositoryContext, path: &str) -> FilterStates {
    let mut states = FilterStates::ROOT;
    let mut walked = RelativePath::new();
    for name in path.split('/') {
        walked = walked.join(name);
        states = repository
            .filter
            .child_excludes_tree(states, &walked, true, FilterMode::View)
            .0;
    }
    states
}

/// The id and record of the directory at `path` of `state`.
async fn directory_at(
    repository: &Arc<RepositoryContext>,
    state: &State,
    path: &str,
) -> (NodeID, Node) {
    let mut node_id = ROOT_NODE;
    for name in path.split('/') {
        node_id = state
            .find_subnode(repository.clone(), node_id, hash_string(name))
            .await
            .expect("the tree holds the directory");
    }
    let node = state
        .node(repository.clone(), node_id)
        .await
        .expect("the directory's record");
    (node_id, node)
}

/// [`creates_directory`] of the directory `node_id` at `path`, returning once the fetches ahead
/// it left running have ended.
async fn deciding(
    repository: &Arc<RepositoryContext>,
    state: &Arc<State>,
    (node_id, node): (NodeID, &Node),
    path: &RelativePath,
    states: FilterStates,
) -> Result<bool, StateError> {
    deciding_within(
        fetch_ahead_limit(),
        repository,
        state,
        (node_id, node),
        path,
        states,
    )
    .await
}

/// [`deciding`], fetching ahead within `limit`.
async fn deciding_within(
    limit: Arc<tokio::sync::Semaphore>,
    repository: &Arc<RepositoryContext>,
    state: &Arc<State>,
    (node_id, node): (NodeID, &Node),
    path: &RelativePath,
    states: FilterStates,
) -> Result<bool, StateError> {
    let mut tasks = AheadTasks::new(limit);
    let created =
        creates_directory(repository, state, (node_id, node), path, states, &mut tasks).await;
    tasks.finish().await;
    created
}

/// Whether a plain instance under the view of `repository` creates the directory at `path` of
/// `state`.
async fn decide(repository: &Arc<RepositoryContext>, state: &Arc<State>, path: &str) -> bool {
    let (node_id, node) = directory_at(repository, state, path).await;
    let states = states_at(repository, path);
    let path = RelativePath::new_from_initial_path(path).expect("a valid path");
    deciding(repository, state, (node_id, &node), &path, states)
        .await
        .expect("the decision reads the tree")
}

/// Whether a plain instance under `view` creates the directory at `path` of [`tree`].
async fn created(view: &[&str], path: &str) -> bool {
    let repository = null_repository_viewing(view).await;
    LORE_CONTEXT
        .scope(setup_test_execution(), async {
            let state = tree(&repository).await;
            decide(&repository, &state, path).await
        })
        .await
}

/// Whether a plain instance under the view of `repository` creates the directory at `path` of
/// `state`, as a listing decides it: not where the view excludes it, or a directory above it,
/// with everything below it, else as [`decide`] answers.
async fn listed_decision(
    repository: &Arc<RepositoryContext>,
    state: &Arc<State>,
    path: &str,
) -> bool {
    let mut states = FilterStates::ROOT;
    let mut walked = RelativePath::new();
    for name in path.split('/') {
        walked = walked.join(name);
        let (next, dropped) =
            repository
                .filter
                .child_excludes_tree(states, &walked, true, FilterMode::View);
        if dropped {
            return false;
        }
        states = next;
    }
    decide(repository, state, path).await
}

/// The directories a revision holding `entries` holds, as [`staged_tree`] stages them, sorted.
fn directories_of(entries: &[&str]) -> Vec<String> {
    let mut directories = std::collections::BTreeSet::new();
    for entry in entries {
        let components: Vec<&str> = entry.trim_end_matches('/').split('/').collect();
        let below = if entry.ends_with('/') {
            components.len()
        } else {
            components.len() - 1
        };
        for depth in 1..=below {
            directories.insert(components[..depth].join("/"));
        }
    }
    directories.into_iter().collect()
}

/// Checks, for each directory of a revision holding `entries` and the link nodes `links`, that
/// the decision under `rules` answers whether `cloned`, what an instance cloned at that revision
/// under those rules holds, holds the directory.
async fn assert_decided_as_cloned(
    rules: &[&str],
    (entries, links): (&[&str], &[&str]),
    cloned: &[String],
) {
    let directory = lore_base::test_util::TempDir::new("lore-decision-against-cloning-");
    let repository =
        working_tree_repository_filtered(directory.path(), crate::helper::test_filter(&[], rules))
            .await;
    let state = staged_tree(&repository, entries, links).await;
    let mut paths: Vec<&str> = entries.to_vec();
    paths.extend(links);
    for path in directories_of(&paths) {
        assert_eq!(
            listed_decision(&repository, &state, &path).await,
            cloned.contains(&format!("{path}/")),
            "{path} of {entries:?} and the links {links:?} under {rules:?}, cloned as {cloned:?}"
        );
    }
}

/// For every case of the cloning tests' tables ([`CLONED_TREE_CASES`]), and the views over the
/// entries that span node blocks, and every directory its revision holds, the decision answers
/// whether cloning that revision under that view creates the directory.
#[tokio::test(flavor = "multi_thread")]
async fn each_decision_matches_what_cloning_creates() {
    LORE_CONTEXT
        .scope(setup_test_execution(), async {
            let spanning = spanning_entries();
            let spanning: Vec<&str> = spanning.iter().map(String::as_str).collect();
            let views = spanning_views();
            let views: Vec<Vec<&str>> = views
                .iter()
                .map(|view| view.iter().map(String::as_str).collect())
                .collect();
            let cases = CLONED_TREE_CASES
                .iter()
                .flat_map(|table| table.iter())
                .map(|(rules, entries, _)| (*rules, *entries))
                .chain(views.iter().map(|view| (&view[..], &spanning[..])));
            for (rules, entries) in cases {
                let cloned = cloned_tree(rules, entries).await;
                assert_decided_as_cloned(rules, (entries, &[]), &cloned).await;
            }
        })
        .await;
}

/// A link at `a/d/link`, inside `a/d`, which the example view excludes and its `.bat`
/// re-inclusion reaches into: the decision of each directory answers whether cloning creates it,
/// and cloning, which excludes the link at its path, creates neither `a/d` nor the link.
#[tokio::test(flavor = "multi_thread")]
async fn a_link_inside_an_excluded_directory_is_decided_as_cloning_creates_it() {
    LORE_CONTEXT
        .scope(setup_test_execution(), async {
            let (entries, links): (&[&str], &[&str]) = (&["a/b/x.txt"], &["a/d/link"]);
            let cloned = cloned_tree_with_links(EXAMPLE_VIEW, entries, links).await;
            assert_eq!(cloned, ["a/", "a/b/", "a/b/x.txt"]);
            assert_decided_as_cloned(EXAMPLE_VIEW, (entries, links), &cloned).await;
        })
        .await;
}

/// The answer for a directory at `path` whose first child is a node no block holds, so an
/// answer that reads below the directory fails: `Some` only where the view decides at the
/// directory itself.
async fn decided_at_the_directory(view: &[&str], path: &str) -> Option<bool> {
    let repository = null_repository_viewing(view).await;
    LORE_CONTEXT
        .scope(setup_test_execution(), async {
            let state = State::new();
            let node = Node {
                child: 0x7FFF_0000,
                ..directory("unread")
            };
            let states = states_at(&repository, path);
            let path = RelativePath::new_from_initial_path(path).expect("a valid path");
            deciding(&repository, &state, (0x7FFF_0001, &node), &path, states)
                .await
                .ok()
        })
        .await
}

/// A directory below which no rule can re-include anything, under a view that excludes it, is
/// left out by the walk's step at it, so nothing is decided and nothing below it is read.
#[tokio::test]
async fn a_directory_the_view_excludes_whole_is_left_out_unread() {
    let repository = null_repository_viewing(EXAMPLE_VIEW).await;
    let path = RelativePath::new_from_initial_path("z").expect("a valid path");
    let (states, dropped) =
        repository
            .filter
            .child_excludes_tree(FilterStates::ROOT, &path, true, FilterMode::View);
    assert!(dropped, "the walk leaves z out");
    assert_eq!(
        repository
            .filter
            .view_creates_directory(states, &path, false, !dropped),
        Some(false)
    );
    LORE_CONTEXT
        .scope(setup_test_execution(), async {
            let state = tree(&repository).await;
            assert!(!listed_decision(&repository, &state, "z").await);
        })
        .await;
}

/// A directory a view line names is created, and nothing below it is read.
#[tokio::test]
async fn a_directory_a_line_names_is_created_unread() {
    assert_eq!(
        decided_at_the_directory(EXAMPLE_VIEW, "a/b").await,
        Some(true)
    );
    assert!(created(EXAMPLE_VIEW, "a/b").await);
}

/// A directory the repository holds empty is created where the view includes it, and stays
/// uncreated where the view excludes it, though a re-inclusion could reach below it.
#[tokio::test]
async fn an_empty_directory_is_created_where_the_view_includes_it() {
    assert!(created(NAME_VIEW, "a/g").await);
    assert!(!created(EXAMPLE_VIEW, "a/g").await);
}

/// Below a directory no rule can exclude anything, so every directory there holding something
/// is created, and nothing below it is read: under no view, and under a view whose rules all lie
/// elsewhere.
#[tokio::test]
async fn a_directory_nothing_below_can_exclude_is_created_unread() {
    assert_eq!(decided_at_the_directory(&[], "a/d").await, Some(true));
    assert_eq!(decided_at_the_directory(&["/z/"], "a/d").await, Some(true));
    assert!(created(&["/z/"], "a/d").await);
}

/// A directory the view decides only from what lies below it is read, as one whose first child
/// no block holds fails to.
#[tokio::test]
async fn a_directory_the_view_leaves_to_its_subtree_is_read() {
    assert_eq!(decided_at_the_directory(EXAMPLE_VIEW, "a/d").await, None);
}

/// Under the example view, `a` and `a/c` hold a file a line names or keeps, and `a/e` a kept
/// `.bat` two levels down, so a plain instance creates them; `a/d` holds only what the view
/// excludes, and is not created.
#[tokio::test]
async fn the_example_view_creates_the_directories_holding_a_kept_entry() {
    for (path, expected) in [
        ("a", true),
        ("a/c", true),
        ("a/e", true),
        ("a/d", false),
        ("a/h", false),
    ] {
        assert_eq!(created(EXAMPLE_VIEW, path).await, expected, "{path}");
    }
}

/// Under a view that excludes `a` and keeps `a/h/empty`, which the tree holds empty, `a/h` and
/// `a` are created as the parents of that directory, and `a/d` is not.
#[tokio::test]
async fn a_kept_empty_directory_creates_the_excluded_directories_above_it() {
    const VIEW: &[&str] = &["**", "!/a/h/empty/"];
    for (path, expected) in [("a", true), ("a/h", true), ("a/d", false)] {
        assert_eq!(created(VIEW, path).await, expected, "{path}");
    }
}

/// Under a view of name rules, which names no directory, a directory holding something is decided
/// from what lies below it: created where it holds, at any depth, a file the view keeps (`a`,
/// `a/e`) or a directory the repository holds empty (`a/h`), and not where it holds only files the
/// view excludes (`a/c`, `a/d`, `z`). A plain instance creates a directory the view keeps without
/// naming it only for what is placed in it.
#[tokio::test]
async fn a_name_view_creates_a_directory_only_for_what_it_holds() {
    for path in ["a", "a/c", "a/d", "a/h", "z"] {
        assert_eq!(
            decided_at_the_directory(NAME_VIEW, path).await,
            None,
            "{path}"
        );
    }
    for (path, expected) in [
        ("a", true),
        ("a/e", true),
        ("a/h", true),
        ("a/c", false),
        ("a/d", false),
        ("z", false),
    ] {
        assert_eq!(created(NAME_VIEW, path).await, expected, "{path}");
    }
}

/// What [`fetching_decision`] saw of the remote: the gets the decision made, whether it asked
/// no address twice, and the most gets at once before and during it.
struct Fetched {
    asked: usize,
    once: bool,
    peak_before: usize,
    peak: usize,
}

/// A decision over a remote that answers each get after `delay`, of `t3`, whose 9 directories
/// each hold only a `.thing` file the view excludes, in a block of its own after 511 files of
/// `z`, fetching ahead within `limit`.
async fn fetching_decision(
    limit: Arc<tokio::sync::Semaphore>,
    delay: std::time::Duration,
) -> Fetched {
    use crate::helper::in_memory;
    use crate::immutable::serving::Serving;
    use crate::immutable::serving::serving_remote;
    use crate::paged_remote::PagedRemote;
    use crate::paged_remote::client_stores;
    use crate::paged_remote::viewing_client_on_storage;

    const VIEW: &[&str] = &["/*", "!/*/**/*.txt"];
    let (immutable, mutable) = lore_revision::repository::create_client_memory_stores()
        .await
        .expect("in-memory stores");
    let source = in_memory::repository(immutable, mutable);
    let built = State::new();
    let t3 = in_memory::add(
        &built,
        source.clone(),
        ROOT_NODE,
        in_memory::directory("t3"),
        "t3",
    )
    .await;
    let z = in_memory::add(
        &built,
        source.clone(),
        ROOT_NODE,
        in_memory::directory("z"),
        "z",
    )
    .await;
    let mut directories = Vec::new();
    for index in 0..9 {
        let name = format!("d{index}");
        directories.push(
            in_memory::add(
                &built,
                source.clone(),
                t3,
                in_memory::directory(&name),
                &name,
            )
            .await,
        );
    }
    let mut filler = 0;
    for directory in directories {
        for _ in 0..511 {
            let name = format!("f{filler}.bin");
            filler += 1;
            in_memory::add(&built, source.clone(), z, in_memory::file(&name), &name).await;
        }
        in_memory::add(
            &built,
            source.clone(),
            directory,
            in_memory::file("x.thing"),
            "x.thing",
        )
        .await;
    }
    let branch = in_memory::branch_id();
    let revision =
        in_memory::commit(&source, &built, lore_base::types::Hash::default(), branch).await;

    let remote = serving_remote(&source, Serving::delaying(delay));
    let client = viewing_client_on_storage(
        &client_stores().await,
        Arc::new(PagedRemote::new(branch, revision)),
        vec![remote.clone()],
        Arc::new(crate::helper::test_filter(&[], VIEW)),
    );
    let state = State::deserialize(client.clone(), revision)
        .await
        .expect("the client reads the revision");
    let node = state.node(client.clone(), t3).await.expect("t3");
    let asked_before = remote.gets();
    let peak_before = remote.peak();
    let created = deciding_within(
        limit,
        &client,
        &state,
        (t3, &node),
        &RelativePath::new().join("t3"),
        states_at(&client, "t3"),
    )
    .await
    .expect("the decision reads the tree");
    assert!(!created, "t3 holds only what the view excludes");
    Fetched {
        asked: remote.gets() - asked_before,
        once: remote.asked().len() == remote.gets(),
        peak_before,
        peak: remote.peak(),
    }
}

/// [`fetching_decision`] over a remote answering after 2 ms asks the remote for no block or name
/// table twice, and has at most
/// [`FETCH_AHEAD`] fetches ahead in flight beside its own read, and some.
///
/// [`FETCH_AHEAD`]: lore_revision::fs::created_directory::FETCH_AHEAD
#[tokio::test(flavor = "multi_thread")]
async fn a_decision_fetches_each_block_once_and_at_most_the_bound_ahead() {
    LORE_CONTEXT
        .scope(setup_test_execution(), async {
            let fetched =
                fetching_decision(fetch_ahead_limit(), std::time::Duration::from_millis(2)).await;
            assert!(fetched.once, "no address is asked twice");
            assert!(
                fetched.asked > 2,
                "the decision reads several blocks: {}",
                fetched.asked
            );
            assert!(
                fetched.peak <= lore_revision::fs::created_directory::FETCH_AHEAD + 1,
                "{} gets at once",
                fetched.peak
            );
            assert!(
                fetched.peak > fetched.peak_before.max(1),
                "the walk fetches ahead"
            );
        })
        .await;
}

/// [`fetching_decision`] over a remote answering after 20 ms, within a provider's limit of 2
/// fetch-ahead tasks, has at most 2 in flight beside its own read, though it would start more.
#[tokio::test(flavor = "multi_thread")]
async fn a_decision_fetches_ahead_within_the_provider_limit() {
    LORE_CONTEXT
        .scope(setup_test_execution(), async {
            let fetched = fetching_decision(
                Arc::new(tokio::sync::Semaphore::new(2)),
                std::time::Duration::from_millis(20),
            )
            .await;
            assert!(fetched.once, "no address is asked twice");
            assert!(fetched.peak <= 3, "{} gets at once", fetched.peak);
        })
        .await;
}

/// A decision walking more directories than a task's budget, every block of them in memory, gives
/// the worker back to the runtime as it goes, and decides as it does in one pass: `t3`, under
/// `/*` with the `.txt` files below it kept, holds 1,000 directories each holding only a
/// `.thing`, and is not created.
#[tokio::test]
async fn a_decision_over_blocks_in_memory_yields_to_the_runtime() {
    let repository = null_repository_viewing(&["/*", "!/*/**/*.txt"]).await;
    LORE_CONTEXT
        .scope(setup_test_execution(), async {
            let state = State::new();
            let t3 = add(&state, &repository, ROOT_NODE, directory("t3"), "t3").await;
            for index in 0..1_000 {
                let name = format!("d{index}");
                let d = add(&state, &repository, t3, directory(&name), &name).await;
                add(&state, &repository, d, file("y.thing"), "y.thing").await;
            }
            let (node_id, node) = directory_at(&repository, &state, "t3").await;
            let states = states_at(&repository, "t3");
            let path = RelativePath::new_from_initial_path("t3").expect("a valid path");
            let mut decision = std::pin::pin!(deciding(
                &repository,
                &state,
                (node_id, &node),
                &path,
                states
            ));
            let mut yields = 0;
            let created = std::future::poll_fn(|cx| {
                let polled = decision.as_mut().poll(cx);
                yields += usize::from(polled.is_pending());
                polled
            })
            .await
            .expect("the decision reads the tree");
            assert!(!created, "t3 holds only what the view excludes");
            assert!(yields > 0, "the decision never gave the worker back");
        })
        .await;
}

/// A decision walking one flat directory, every block in memory, gives the worker back to the
/// runtime as it goes: `t3`, under `/*` with the `.txt` files below it kept, holds 20,000 `.thing`
/// files and no directory, more than a task's budget of 128 units covers at one unit for each 64
/// nodes the walk visits, and is not created.
#[tokio::test]
async fn a_decision_over_a_flat_directory_in_memory_yields_to_the_runtime() {
    let repository = null_repository_viewing(&["/*", "!/*/**/*.txt"]).await;
    LORE_CONTEXT
        .scope(setup_test_execution(), async {
            let state = State::new();
            let t3 = add(&state, &repository, ROOT_NODE, directory("t3"), "t3").await;
            for index in 0..20_000 {
                let name = format!("f{index}.thing");
                add(&state, &repository, t3, file(&name), &name).await;
            }
            let (node_id, node) = directory_at(&repository, &state, "t3").await;
            let states = states_at(&repository, "t3");
            let path = RelativePath::new_from_initial_path("t3").expect("a valid path");
            let mut decision = std::pin::pin!(deciding(
                &repository,
                &state,
                (node_id, &node),
                &path,
                states
            ));
            let mut yields = 0;
            let created = std::future::poll_fn(|cx| {
                let polled = decision.as_mut().poll(cx);
                yields += usize::from(polled.is_pending());
                polled
            })
            .await
            .expect("the decision reads the tree");
            assert!(!created, "t3 holds only what the view excludes");
            assert!(yields > 0, "the decision never gave the worker back");
        })
        .await;
}
