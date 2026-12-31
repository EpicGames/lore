// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
//! The files behind branches and paths, over in-memory stores: through links and without, each
//! reason a path gives no file, reads that fail, what a caller may lock there, and the trees the
//! calls share.

use std::collections::HashMap;
use std::pin::Pin;

use lore_base::cancellation::Cancellation;
use lore_base::types::KeyType;
use lore_revision::lock::causal::IN_FLIGHT;
use lore_revision::state::Detach;
use lore_revision::state::MAX_LINK_DEPTH;
use lore_revision::state::MAX_LIVE_PATH;
use lore_revision::state::step_counting;
use lore_server::authnz::repository_authorizer::RepositoryAuthorizer;
use lore_server::grpc::causal_lock::paths::NoFile;
use lore_server::grpc::causal_lock::paths::OwnedFile;
use lore_server::grpc::causal_lock::paths::ResolvedPaths;
use lore_server::grpc::causal_lock::paths::read_all;
use lore_server::grpc::causal_lock::paths::resolve_paths;
use lore_server::grpc::causal_lock::paths::yield_after_long;
use lore_server::grpc::causal_lock::trees::KEPT_STATES;
use lore_server::grpc::causal_lock::trees::KeptStates;
use lore_server::grpc::causal_lock::trees::SharedTrees;
use lore_server::grpc::causal_lock::trees::TREE_PLACES;
use lore_storage::StoreError;
use lore_storage::test_util::CallGate;
use lore_storage::test_util::HookedImmutableStore;
use lore_storage::test_util::HookedStore;
use lore_storage::test_util::ImmutableCall;
use lore_storage::test_util::StoreCall;

use super::*;

/// The stores of a server, and the repositories a test makes in them.
#[derive(Clone)]
struct Stores {
    immutable: Arc<dyn lore_storage::ImmutableStore>,
    mutable: Arc<dyn lore_storage::MutableStore>,
}

/// A branch of a repository, with its latest revision.
#[derive(Clone, Copy)]
struct Line {
    repository: RepositoryId,
    branch: BranchId,
    latest: Hash,
}

impl Line {
    /// The link target a link to the line's latest revision pins.
    fn pin(&self) -> (RepositoryId, Hash) {
        (self.repository, self.latest)
    }
}

impl Stores {
    async fn new() -> Self {
        let (immutable, mutable, _) = test_store_create().await.expect("the stores open");
        Self { immutable, mutable }
    }

    fn context(&self, repository: RepositoryId) -> Arc<RepositoryContext> {
        Arc::new(RepositoryContext::new_server_context(
            self.immutable.clone(),
            self.mutable.clone(),
            repository,
            allow_all_repositories(),
        ))
    }

    fn trees(&self) -> SharedTrees {
        SharedTrees::new(self.immutable.clone(), self.mutable.clone())
    }

    /// Creates `branch` of `repository`, with no revision, off a branch the server doesn't have.
    async fn create_branch(&self, repository: RepositoryId, branch: BranchId) -> Line {
        let name = format!("branch-{branch}");
        self.create_branch_named(repository, branch, &name).await
    }

    /// [`Self::create_branch`], named `name`.
    async fn create_branch_named(
        &self,
        repository: RepositoryId,
        branch: BranchId,
        name: &str,
    ) -> Line {
        branch::create_record(
            self.context(repository),
            branch,
            name,
            branch::default_category(),
            "creator",
            1,
            vec![lore_base::types::BranchPoint {
                branch: in_memory::branch_id(),
                revision: Hash::default(),
            }],
            None,
            Hash::default(),
            BranchLatestStatus::Convergent,
            Context::default(),
        )
        .await
        .expect("the branch is created");
        Line {
            repository,
            branch,
            latest: Hash::default(),
        }
    }

    /// Creates `branch` of a new repository, with one revision that `edit` makes.
    async fn line(
        &self,
        branch: BranchId,
        edit: impl AsyncFnOnce(&State, &Arc<RepositoryContext>),
    ) -> Line {
        let repository = RepositoryId::from(uuid::Uuid::now_v7());
        let mut line = self.create_branch(repository, branch).await;
        self.commit(&mut line, edit).await;
        line
    }

    /// Commits on `line` the revision that `edit` makes of its latest one.
    async fn commit(
        &self,
        line: &mut Line,
        edit: impl AsyncFnOnce(&State, &Arc<RepositoryContext>),
    ) {
        let writer = in_memory::repository_in(
            self.immutable.clone(),
            self.mutable.clone(),
            line.repository,
        );
        let state = in_memory::revision_state(&writer, line.latest).await;
        edit(&state, &writer).await;
        line.latest = in_memory::commit(&writer, &state, line.latest, line.branch).await;
    }

    /// [`Self::commit`] by a save that leaves the detached nodes `edit` made in the tree, rather
    /// than free them first.
    async fn commit_unswept(
        &self,
        line: &mut Line,
        edit: impl AsyncFnOnce(&State, &Arc<RepositoryContext>),
    ) {
        let writer = in_memory::repository_in(
            self.immutable.clone(),
            self.mutable.clone(),
            line.repository,
        );
        let state = in_memory::revision_state(&writer, line.latest).await;
        edit(&state, &writer).await;
        state.set_parent_self(line.latest);
        let saved = state.serialize(writer.clone(), &in_memory::token()).await;
        let saved = saved.expect("the revision saves");
        let status = BranchLatestStatus::Convergent;
        branch::store_latest(writer, line.branch, line.latest, saved, status)
            .await
            .expect("the revision is the branch's latest");
        line.latest = saved;
    }

    async fn archive(&self, line: Line) {
        branch::archive_local(self.context(line.repository), line.branch)
            .await
            .expect("the branch archives");
    }

    /// What `paths` of `line`'s branch lead to, in a call with trees of its own.
    async fn resolve<'p>(
        &self,
        line: Line,
        paths: &[&'p str],
    ) -> Result<ResolvedPaths<'p>, Status> {
        let trees = self.trees();
        resolve_on(&trees, line, paths).await
    }
}

/// What `paths` of `line`'s branch lead to, in a call that takes a place of its own among `trees`.
async fn resolve_on<'p>(
    trees: &SharedTrees,
    line: Line,
    paths: &[&'p str],
) -> Result<ResolvedPaths<'p>, Status> {
    let paths: Vec<_> = paths.iter().map(|path| (line.branch, *path)).collect();
    let place = trees.place().await?;
    resolve_paths(&place, line.repository, &paths).await
}

/// Polls `call`, which doesn't end meanwhile, until `gate` holds `held` calls.
async fn poll_until_held(gate: &CallGate, held: usize, mut call: Pin<&mut impl Future>) {
    let polling = async {
        while gate.held() < held {
            assert!(futures::poll!(&mut call).is_pending());
            tokio::task::yield_now().await;
        }
    };
    tokio::time::timeout(ANSWER_WAIT, polling)
        .await
        .expect("the gate holds the calls");
}

/// Runs `call` as a request that `cancellation` cancels.
async fn cancelled_by<T>(cancellation: &Cancellation, call: impl Future<Output = T>) -> T {
    let execution =
        lore_server::util::core_hop::with_request_cancellation(cancellation.clone(), async {
            lore_server::util::setup_execution("test", String::new(), String::new())
        })
        .await;
    LORE_CONTEXT.scope(execution, call).await
}

/// The file `path`, the index of one of `resolved`'s paths, leads to, with the repository and
/// branch that own it.
fn owned<'r>(
    resolved: &'r ResolvedPaths<'_>,
    path: usize,
) -> Result<(RepositoryId, BranchId, &'r OwnedFile), NoFile> {
    let place = resolved.paths[path].file?;
    let owner = &resolved.branches[place.branch];
    Ok((owner.repository.id, owner.branch, &owner.files[place.file]))
}

/// The one reason each of `resolved`'s paths gives no file, in order.
fn reasons(resolved: &ResolvedPaths<'_>) -> Vec<NoFile> {
    resolved
        .paths
        .iter()
        .map(|path| path.file.expect_err("the path gives no file"))
        .collect()
}

/// Adds a file `name` under `parent`, with an id of its own, which it answers with its node.
async fn add_file(
    state: &State,
    writer: &Arc<RepositoryContext>,
    parent: NodeID,
    name: &str,
) -> (Context, NodeID) {
    let file = in_memory::file(name);
    let node = in_memory::add(state, writer.clone(), parent, file, name).await;
    (file.address.context, node)
}

/// [`add_link_below`] the root.
async fn add_link(
    state: &State,
    writer: &Arc<RepositoryContext>,
    name: &str,
    pin: (RepositoryId, Hash),
    exposed: NodeID,
    stored: (BranchId, LinkFlags),
) {
    add_link_below(state, writer, (ROOT_NODE, name), pin, exposed, stored).await;
}

/// Adds a link `name` under `parent` to node `exposed` of what `pin` names, stored on `branch`, or
/// following its parent's branch where that is zero, with `flags`.
async fn add_link_below(
    state: &State,
    writer: &Arc<RepositoryContext>,
    (parent, name): (NodeID, &str),
    pin: (RepositoryId, Hash),
    exposed: NodeID,
    (branch, flags): (BranchId, LinkFlags),
) {
    let node = lore_revision::node::Node {
        child: exposed,
        ..in_memory::link_node(name, pin.0, pin.1)
    };
    let node = in_memory::add(state, writer.clone(), parent, node, name).await;
    state
        .link_add(writer.clone(), pin.0, branch, pin.1, node, flags)
        .await
        .expect("the link registers");
}

/// [`add_link`] to the root of `pin`, following its parent's branch.
async fn add_following_link(
    state: &State,
    writer: &Arc<RepositoryContext>,
    name: &str,
    pin: (RepositoryId, Hash),
) {
    let following = (BranchId::default(), LinkFlags::NoFlags);
    add_link(state, writer, name, pin, ROOT_NODE, following).await;
}

/// The extensions of a request from a caller who may do `actions` in each of `repositories`, and
/// nothing elsewhere, with the authorizer that reads its token.
fn caller(
    repositories: &[RepositoryId],
    actions: &[&str],
) -> (Arc<dyn RepositoryAuthorizer>, tonic::Extensions) {
    let mut extensions = tonic::Extensions::new();
    extensions.insert(AuthorizationToken {
        user_id: "alice".into(),
        resources: Some(
            repositories
                .iter()
                .map(|repository| ResourcePermission {
                    resource_id: format!("urc-{repository}"),
                    permission: actions.iter().map(ToString::to_string).collect(),
                })
                .collect(),
        ),
        ..Default::default()
    });
    extensions.insert(RawToken("raw.jwt".to_string()));
    (Tier::AuthClient.authorizer(), extensions)
}

/// A branch's files are answered by id, node and path as its tree spells it, whatever the case a
/// path names them in, two spellings of one as one file, in the scope and at the latest revision of
/// the branch.
#[tokio::test(flavor = "multi_thread")]
async fn a_path_gives_the_file_its_branch_has_there() {
    run(|| async {
        let stores = Stores::new().await;
        let mut files = Vec::new();
        let line = stores
            .line(in_memory::branch_id(), async |state, writer| {
                let directory = add_directory(state, writer, "Art").await;
                files.push(add_file(state, writer, directory, "Hero.uasset").await);
                files.push(add_file(state, writer, ROOT_NODE, "top.txt").await);
            })
            .await;
        let resolved = stores
            .resolve(line, &["art/hero.UASSET", "top.txt", "Art/Hero.uasset"])
            .await
            .expect("the paths resolve");
        let [hero, top] = [(0, "Art/Hero.uasset"), (1, "top.txt")].map(|(index, path)| {
            let (file, node) = files[index];
            OwnedFile {
                file,
                node,
                path: path.to_string(),
            }
        });
        for (path, file) in [(0, &hero), (1, &top), (2, &hero)] {
            assert_eq!(
                owned(&resolved, path),
                Ok((line.repository, line.branch, file))
            );
        }
        let [branch] = &resolved.branches[..] else {
            panic!("one branch owns the files");
        };
        assert_eq!(branch.files.len(), 2);
        assert_eq!(branch.scope, default_scope_id(line.repository));
        assert_eq!(branch.latest.revision(), line.latest);
    })
    .await;
}

/// A call that names two branches answers each path by the file on its own branch.
#[tokio::test(flavor = "multi_thread")]
async fn each_path_is_looked_up_on_the_branch_named_with_it() {
    run(|| async {
        let stores = Stores::new().await;
        let mut first = (Context::default(), NodeID::default());
        let main = stores
            .line(in_memory::branch_id(), async |state, writer| {
                first = add_file(state, writer, ROOT_NODE, "f.txt").await;
            })
            .await;
        let mut second = (Context::default(), NodeID::default());
        let mut other = stores
            .create_branch(main.repository, in_memory::branch_id())
            .await;
        stores
            .commit(&mut other, async |state, writer| {
                second = add_file(state, writer, ROOT_NODE, "f.txt").await;
            })
            .await;
        let trees = stores.trees();
        let place = trees.place().await.expect("a place is free");
        let named = [(main.branch, "f.txt"), (other.branch, "f.txt")];
        let resolved = resolve_paths(&place, main.repository, &named)
            .await
            .expect("the paths resolve");
        for (path, line, file) in [(0, main, first), (1, other, second)] {
            let (_, branch, found) = owned(&resolved, path).expect("the path gives a file");
            assert_eq!((branch, found.file), (line.branch, file.0));
        }
        assert_eq!(resolved.branches.len(), 2);
        assert!(resolved.branches[0].branch < resolved.branches[1].branch);
    })
    .await;
}

/// Each reason a path gives no file on the branch it is named with.
#[tokio::test(flavor = "multi_thread")]
async fn a_path_that_gives_no_file_says_why() {
    run(|| async {
        let stores = Stores::new().await;
        let edit = async |state: &State, writer: &Arc<RepositoryContext>| {
            let directory = add_directory(state, writer, "dir").await;
            add_file(state, writer, directory, "f.txt").await;
        };
        let line = stores.line(in_memory::branch_id(), edit).await;
        let nothing = [
            "missing.txt",
            "missing/f.txt",
            "dir/missing.txt",
            "dir/f.txt/below",
            "dir//f.txt",
            "/dir/f.txt",
            "../dir/f.txt",
            ".lore/config.toml",
            "dir/f.txt/",
            "dir/f.txt//",
        ];
        let resolved = stores.resolve(line, &nothing).await.expect("they resolve");
        assert_eq!(reasons(&resolved), [NoFile::NotInBranch; 10]);
        assert!(resolved.branches.is_empty());
        let resolved = stores.resolve(line, &["dir", ""]).await;
        assert_eq!(
            reasons(&resolved.expect("they resolve")),
            [NoFile::NotAFile; 2]
        );

        let unborn = stores
            .create_branch(line.repository, in_memory::branch_id())
            .await;
        let missing = Line {
            branch: in_memory::branch_id(),
            ..line
        };
        let archived = stores.line(in_memory::branch_id(), edit).await;
        stores.archive(archived).await;
        let replaced = stores.line(in_memory::branch_id(), edit).await;
        stores.archive(replaced).await;
        let name = format!("branch-{}", replaced.branch);
        stores
            .create_branch_named(replaced.repository, in_memory::branch_id(), &name)
            .await;
        for (line, why) in [
            (unborn, NoFile::NotInBranch),
            (missing, NoFile::BranchMissing),
            (archived, NoFile::BranchArchived),
            (replaced, NoFile::BranchArchived),
        ] {
            let resolved = stores.resolve(line, &["dir/f.txt"]).await;
            assert_eq!(reasons(&resolved.expect("it resolves")), [why]);
        }
    })
    .await;
}

/// A file below a link is the linked repository's, on the branch the link resolves to: the
/// parent's where it follows it, and the one it stores otherwise. Its path is that in the linked
/// repository, where the link exposes a directory of it too. The link itself is no file.
#[tokio::test(flavor = "multi_thread")]
async fn a_path_below_a_link_gives_the_linked_repository_s_file() {
    run(|| async {
        let stores = Stores::new().await;
        let branch = in_memory::branch_id();
        let mut directory = NodeID::default();
        let mut file = (Context::default(), NodeID::default());
        let linked = stores
            .line(branch, async |state, writer| {
                directory = add_directory(state, writer, "Lib").await;
                file = add_file(state, writer, directory, "f.txt").await;
            })
            .await;
        let mut stored_file = Context::default();
        let stored = stores
            .line(in_memory::branch_id(), async |state, writer| {
                stored_file = add_file(state, writer, ROOT_NODE, "g.txt").await.0;
            })
            .await;
        let outer = stores
            .line(branch, async |state, writer| {
                let following = (BranchId::default(), LinkFlags::NoFlags);
                add_link(state, writer, "lib", linked.pin(), directory, following).await;
                let on_its_own = (stored.branch, LinkFlags::NoFlags);
                add_link(state, writer, "own", stored.pin(), ROOT_NODE, on_its_own).await;
            })
            .await;
        let resolved = stores
            .resolve(outer, &["lib/f.txt", "own/g.txt", "lib", "lib/missing.txt"])
            .await
            .expect("the paths resolve");
        let expected = OwnedFile {
            file: file.0,
            node: file.1,
            path: "Lib/f.txt".to_string(),
        };
        assert_eq!(
            owned(&resolved, 0),
            Ok((linked.repository, branch, &expected))
        );
        let (repository, on, found) = owned(&resolved, 1).expect("the path gives a file");
        assert_eq!((repository, on), (stored.repository, stored.branch));
        assert_eq!(found.file, stored_file);
        assert_eq!(resolved.paths[2].file, Err(NoFile::NotAFile));
        assert_eq!(resolved.paths[3].file, Err(NoFile::NotInBranch));
    })
    .await;
}

/// Two mounts of one repository, one of them inside another link, lead to one file.
#[tokio::test(flavor = "multi_thread")]
async fn paths_through_two_mounts_and_nested_links_lead_to_one_file() {
    run(|| async {
        let stores = Stores::new().await;
        let branch = in_memory::branch_id();
        let mut file = Context::default();
        let inner = stores
            .line(branch, async |state, writer| {
                file = add_file(state, writer, ROOT_NODE, "f.txt").await.0;
            })
            .await;
        let middle = stores
            .line(branch, async |state, writer| {
                add_following_link(state, writer, "inner", inner.pin()).await;
            })
            .await;
        let outer = stores
            .line(branch, async |state, writer| {
                add_following_link(state, writer, "middle", middle.pin()).await;
                add_following_link(state, writer, "a", inner.pin()).await;
                add_following_link(state, writer, "b", inner.pin()).await;
            })
            .await;
        let resolved = stores
            .resolve(outer, &["middle/inner/f.txt", "a/f.txt", "b/f.txt"])
            .await
            .expect("the paths resolve");
        for path in 0..3 {
            let (repository, _, found) = owned(&resolved, path).expect("the path gives a file");
            assert_eq!((repository, found.file), (inner.repository, file));
        }
        assert_eq!(resolved.branches.len(), 1);
        assert_eq!(resolved.branches[0].files.len(), 1);
    })
    .await;
}

/// A link shows its repository as of the revision it pins, and the lock is on the file as the
/// linked branch has it now: under the name it was given since, at another node where it was added
/// again at its path, and not at all where it was deleted.
#[tokio::test(flavor = "multi_thread")]
async fn a_file_below_a_link_is_found_at_the_linked_branch_s_latest_revision() {
    run(|| async {
        let stores = Stores::new().await;
        let branch = in_memory::branch_id();
        let mut files = HashMap::new();
        let mut linked = stores
            .line(branch, async |state, writer| {
                for name in ["renamed.txt", "again.txt", "replaced.txt", "deleted.txt"] {
                    files.insert(name, add_file(state, writer, ROOT_NODE, name).await);
                }
            })
            .await;
        let outer = stores
            .line(branch, async |state, writer| {
                add_following_link(state, writer, "l", linked.pin()).await;
            })
            .await;
        let mut again = NodeID::default();
        stores
            .commit(&mut linked, async |state, writer| {
                let directory = add_directory(state, writer, "New").await;
                move_node(state, writer, files["renamed.txt"].1, directory, "Name.txt").await;
                for name in ["again.txt", "replaced.txt", "deleted.txt"] {
                    state
                        .node_delete(writer.clone(), files[name].1)
                        .await
                        .expect("the file is deleted");
                }
                let mut same = in_memory::file("again.txt");
                same.address.context = files["again.txt"].0;
                again = in_memory::add(state, writer.clone(), ROOT_NODE, same, "again.txt").await;
                add_file(state, writer, ROOT_NODE, "replaced.txt").await;
            })
            .await;
        assert_ne!(again, files["again.txt"].1);
        let paths = [
            "l/renamed.txt",
            "l/again.txt",
            "l/replaced.txt",
            "l/deleted.txt",
        ];
        let resolved = stores
            .resolve(outer, &paths)
            .await
            .expect("the paths resolve");
        let renamed = OwnedFile {
            file: files["renamed.txt"].0,
            node: files["renamed.txt"].1,
            path: "New/Name.txt".to_string(),
        };
        let added_again = OwnedFile {
            file: files["again.txt"].0,
            node: again,
            path: "again.txt".to_string(),
        };
        for (path, file) in [(0, &renamed), (1, &added_again)] {
            assert_eq!(
                owned(&resolved, path),
                Ok((linked.repository, branch, file))
            );
        }
        for path in [2, 3] {
            assert_eq!(resolved.paths[path].file, Err(NoFile::NotInBranch));
        }
        assert_eq!(resolved.branches[0].latest.revision(), linked.latest);
    })
    .await;
}

/// A file the linked branch's latest revision holds only as a detached node, or below a detached
/// directory, as a save can store them, isn't in the branch, and one added there again is found at
/// its new node.
#[tokio::test(flavor = "multi_thread")]
async fn a_file_detached_in_the_linked_branch_is_not_in_it() {
    run(|| async {
        let stores = Stores::new().await;
        let branch = in_memory::branch_id();
        let mut detached = Vec::new();
        let mut again = in_memory::file("again.txt");
        let mut linked = stores
            .line(branch, async |state, writer| {
                detached.push(add_file(state, writer, ROOT_NODE, "f.txt").await.1);
                let directory = add_directory(state, writer, "dir").await;
                add_file(state, writer, directory, "g.txt").await;
                detached.push(directory);
                let name = "again.txt";
                detached.push(in_memory::add(state, writer.clone(), ROOT_NODE, again, name).await);
                again = state
                    .node(writer.clone(), detached[2])
                    .await
                    .expect("the file is there");
            })
            .await;
        let outer = stores
            .line(branch, async |state, writer| {
                add_following_link(state, writer, "l", linked.pin()).await;
            })
            .await;
        let mut added = NodeID::default();
        stores
            .commit_unswept(&mut linked, async |state, writer| {
                for node in &detached {
                    let gone = state.node_detach(writer.clone(), *node, Detach::Always);
                    assert!(gone.await.expect("the node is detached"));
                }
                let file = lore_revision::node::Node {
                    address: again.address,
                    ..in_memory::file("again.txt")
                };
                added = in_memory::add(state, writer.clone(), ROOT_NODE, file, "again.txt").await;
            })
            .await;
        assert_ne!(added, detached[2]);
        let paths = ["l/f.txt", "l/dir/g.txt", "l/again.txt"];
        let resolved = stores.resolve(outer, &paths).await;
        let resolved = resolved.expect("the paths resolve");
        assert_eq!(owned(&resolved, 0).err(), Some(NoFile::NotInBranch));
        assert_eq!(owned(&resolved, 1).err(), Some(NoFile::NotInBranch));
        let (_, _, file) = owned(&resolved, 2).expect("the file added again is found");
        assert_eq!((file.node, file.path.as_str()), (added, "again.txt"));
    })
    .await;
}

/// A path below a link gives no file where the link doesn't follow the branch, and where the linked
/// repository's branch is missing or archived.
#[tokio::test(flavor = "multi_thread")]
async fn a_path_below_a_link_without_a_live_branch_says_why() {
    run(|| async {
        let stores = Stores::new().await;
        let branch = in_memory::branch_id();
        let edit = async |state: &State, writer: &Arc<RepositoryContext>| {
            add_file(state, writer, ROOT_NODE, "f.txt").await;
        };
        let pinned = stores.line(branch, edit).await;
        let elsewhere = stores.line(in_memory::branch_id(), edit).await;
        let archived = stores.line(branch, edit).await;
        stores.archive(archived).await;
        let outer = stores
            .line(branch, async |state, writer| {
                let fixed = (BranchId::default(), LinkFlags::DisableAutoFollow);
                add_link(state, writer, "pinned", pinned.pin(), ROOT_NODE, fixed).await;
                add_following_link(state, writer, "missing", elsewhere.pin()).await;
                add_following_link(state, writer, "archived", archived.pin()).await;
            })
            .await;
        let paths = [
            "pinned/f.txt",
            "pinned/missing.txt",
            "missing/f.txt",
            "archived/f.txt",
        ];
        let resolved = stores
            .resolve(outer, &paths)
            .await
            .expect("the paths resolve");
        assert_eq!(
            reasons(&resolved),
            [
                NoFile::PinnedLink,
                NoFile::PinnedLink,
                NoFile::BranchMissing,
                NoFile::BranchArchived
            ]
        );
    })
    .await;
}

/// Adds `count` directories `name`, each below the one before, the first at the root, and answers them.
async fn add_nested(
    state: &State,
    writer: &Arc<RepositoryContext>,
    name: &str,
    count: usize,
) -> Vec<NodeID> {
    let mut nested = Vec::with_capacity(count);
    let mut parent = ROOT_NODE;
    for _ in 0..count {
        let node = lore_revision::node::Node {
            name_hash: lore_storage::hash::hash_string(name),
            ..Default::default()
        };
        parent = in_memory::add(state, writer.clone(), parent, node, name).await;
        nested.push(parent);
    }
    nested
}

/// A path of more names than one lookup goes through gives what a short one does, wherever the lookup
/// ends in it: its file, also below a link, and none where it names a directory or a link with a
/// separator after it, or has an empty name.
#[tokio::test(flavor = "multi_thread")]
async fn a_long_path_gives_what_a_short_one_does() {
    run(|| async {
        let stores = Stores::new().await;
        let branch = in_memory::branch_id();
        let linked = stores
            .line(branch, async |state, writer| {
                let nested = add_nested(state, writer, "d", 400).await;
                add_file(state, writer, nested[399], "f.txt").await;
            })
            .await;
        let depths = [1, 14, 15, 16, 17, 31, 32, 33, 300];
        let outer = stores
            .line(branch, async |state, writer| {
                let nested = add_nested(state, writer, "d", 300).await;
                for depth in depths {
                    let link = (nested[depth - 1], "l");
                    let following = (BranchId::default(), LinkFlags::NoFlags);
                    add_link_below(state, writer, link, linked.pin(), ROOT_NODE, following).await;
                }
            })
            .await;
        let own = format!("{}f.txt", "d/".repeat(400));
        let above = depths.map(|depth| "d/".repeat(depth));
        let files: Vec<String> = above
            .iter()
            .map(|above| format!("{above}l/{own}"))
            .collect();
        let files: Vec<&str> = files.iter().map(String::as_str).collect();
        let resolved = stores.resolve(outer, &files).await;
        let resolved = resolved.expect("the paths resolve");
        for path in 0..files.len() {
            let (repository, _, file) = owned(&resolved, path).expect("the path gives a file");
            assert_eq!((repository, &file.path), (linked.repository, &own));
        }

        let links: Vec<String> = above.iter().map(|above| format!("{above}l/")).collect();
        let ended = above.iter().chain(&links).map(String::as_str);
        let resolved = stores.resolve(outer, &ended.collect::<Vec<_>>()).await;
        let resolved = resolved.expect("the paths resolve");
        assert_eq!(reasons(&resolved), [NoFile::NotInBranch; 18]);

        let split = (1..=40).map(|depth| format!("{}/{}", &own[..2 * depth], &own[2 * depth..]));
        let split: Vec<String> = split.collect();
        let split: Vec<&str> = split.iter().map(String::as_str).collect();
        let resolved = stores.resolve(linked, &split).await;
        let resolved = resolved.expect("the paths resolve");
        assert_eq!(reasons(&resolved), [NoFile::NotInBranch; 40]);
    })
    .await;
}

/// A call checks for a cancel after every 16 names of one long path, and stops there. It follows none on
/// after the names that take it past the longest path a call takes.
#[tokio::test(flavor = "multi_thread")]
async fn a_cancelled_call_stops_in_a_long_path() {
    use lore_base::cancellation::test_util;
    run(|| async {
        let stores = Stores::new().await;
        let name = "d".repeat(199);
        let line = stores
            .line(in_memory::branch_id(), async |state, writer| {
                add_nested(state, writer, &name, 210).await;
            })
            .await;
        let trees = stores.trees();
        let cancelled_at = async |names: usize, check: usize| {
            let path = format!("{}x", format!("{name}/").repeat(names));
            let paths = [path.as_str()];
            let cancellation = Cancellation::new();
            let sweep = test_util::start_sweep(&cancellation, check);
            let resolved = resolve_on(&trees, line, &paths);
            let resolved = cancelled_by(&cancellation, resolved).await;
            test_util::end_sweep(&sweep);
            let reasons = resolved.map(|resolved| reasons(&resolved));
            (reasons, sweep.sites().len())
        };
        let mut checks = Vec::new();
        for names in [0, 0, 40, 210] {
            let (missing, made) = cancelled_at(names, 0).await;
            assert_eq!(missing.expect("the path resolves"), [NoFile::NotInBranch]);
            checks.push(made);
        }
        assert_eq!(checks[2], checks[1] + 40 / 16);
        let longest = MAX_LIVE_PATH.div_ceil(16 * (name.len() + 1));
        assert_eq!(checks[3], checks[1] + longest);
        for check in 1..=checks[2] {
            let (stopped, made) = cancelled_at(40, check).await;
            let status = stopped.expect_err("the call is cancelled");
            assert_eq!((status.code(), made), (Code::Cancelled, check));
        }
    })
    .await;
}

/// A file whose own path is longer than a call takes isn't in the branch, however short the path that
/// leads to it through a link: a call holds no such path.
#[tokio::test(flavor = "multi_thread")]
async fn a_file_with_too_long_a_path_of_its_own_is_not_in_the_branch() {
    run(|| async {
        let stores = Stores::new().await;
        let branch = in_memory::branch_id();
        let name = "d".repeat(MAX_LIVE_PATH / 40);
        let mut exposed = Vec::new();
        let linked = stores
            .line(branch, async |state, writer| {
                let nested = add_nested(state, writer, &name, 41).await;
                for parent in [nested[38], nested[40]] {
                    add_file(state, writer, parent, "f.txt").await;
                    exposed.push(parent);
                }
            })
            .await;
        let outer = stores
            .line(branch, async |state, writer| {
                let following = (BranchId::default(), LinkFlags::NoFlags);
                for (link, exposed) in ["fits", "long"].into_iter().zip(&exposed) {
                    add_link(state, writer, link, linked.pin(), *exposed, following).await;
                }
            })
            .await;
        let resolved = stores.resolve(outer, &["fits/f.txt", "long/f.txt"]).await;
        let resolved = resolved.expect("the paths resolve");
        let (_, _, file) = owned(&resolved, 0).expect("the shorter path gives its file");
        assert_eq!(file.path.len(), 39 * (name.len() + 1) + "f.txt".len());
        assert_eq!(owned(&resolved, 1).err(), Some(NoFile::NotInBranch));
    })
    .await;
}

/// A file with a name that no read answers, as a revision stored before the rules on names can hold
/// it, isn't in the branch, and the call's other files are found.
#[tokio::test(flavor = "multi_thread")]
async fn a_file_with_a_name_no_read_answers_is_not_in_the_branch() {
    run(|| async {
        let stores = Stores::new().await;
        let branch = in_memory::branch_id();
        let mut old = NodeID::default();
        let mut named = stores
            .line(branch, async |state, writer| {
                add_file(state, writer, ROOT_NODE, "fine.txt").await;
                old = add_file(state, writer, ROOT_NODE, "old.txt").await.1;
            })
            .await;
        stores
            .commit_unswept(&mut named, async |state, writer| {
                state
                    .plant_node_name_for_tests(writer.clone(), old, b"a/b.txt")
                    .await;
            })
            .await;
        let resolved = stores.resolve(named, &["fine.txt", "old.txt"]).await;
        let resolved = resolved.expect("the paths resolve");
        assert!(resolved.paths[0].file.is_ok());
        assert_eq!(resolved.paths[1].file, Err(NoFile::NotInBranch));
    })
    .await;
}

/// Links that lead back to a repository on their way loop, and so do more of them than a walk
/// follows, while as many as it follows lead to their file.
#[tokio::test(flavor = "multi_thread")]
async fn links_that_loop_or_nest_too_deep_give_no_file() {
    run(|| async {
        let stores = Stores::new().await;
        let branch = in_memory::branch_id();
        let mut chain = stores
            .line(branch, async |state, writer| {
                add_file(state, writer, ROOT_NODE, "f.txt").await;
            })
            .await;
        let mut below = chain;
        for _ in 0..=MAX_LINK_DEPTH {
            below = chain;
            chain = stores
                .line(branch, async |state, writer| {
                    add_following_link(state, writer, "l", below.pin()).await;
                })
                .await;
        }
        let deepest = format!("l/{}f.txt", "l/".repeat(MAX_LINK_DEPTH - 1));
        let too_deep = format!("l/{deepest}");
        let resolved = stores
            .resolve(chain, &[&too_deep, &deepest])
            .await
            .expect("the paths resolve");
        assert_eq!(resolved.paths[0].file, Err(NoFile::LinkLoop));
        assert_eq!(resolved.paths[1].file, Err(NoFile::NotInBranch));
        let resolved = stores.resolve(below, &[&deepest]).await;
        assert!(resolved.expect("the path resolves").paths[0].file.is_ok());

        let mut looping = stores.line(branch, async |_, _| {}).await;
        let linked = stores
            .line(branch, async |state, writer| {
                add_following_link(state, writer, "back", looping.pin()).await;
                add_file(state, writer, ROOT_NODE, "f.txt").await;
            })
            .await;
        stores
            .commit(&mut looping, async |state, writer| {
                add_following_link(state, writer, "l", linked.pin()).await;
            })
            .await;
        let resolved = stores
            .resolve(looping, &["l/back/l/f.txt", "l/back/missing", "l/f.txt"])
            .await
            .expect("the paths resolve");
        assert_eq!(resolved.paths[0].file, Err(NoFile::LinkLoop));
        assert_eq!(resolved.paths[1].file, Err(NoFile::LinkLoop));
        assert!(resolved.paths[2].file.is_ok());
    })
    .await;
}

/// Every read a call makes, of either store, fails the call where it fails, whichever read it is
/// and however it fails, and so does a revision, a block or a branch's metadata the store lacks:
/// none is taken for a reason a path gives no file.
#[tokio::test(flavor = "multi_thread")]
async fn a_failed_read_at_each_step_fails_the_call() {
    run(|| async {
        let stores = Stores::new().await;
        let branch = in_memory::branch_id();
        let mut moved = NodeID::default();
        let mut linked = stores
            .line(branch, async |state, writer| {
                moved = add_file(state, writer, ROOT_NODE, "f.txt").await.1;
                let gone = add_file(state, writer, ROOT_NODE, "g.txt").await;
                assert_ne!(gone.1, moved);
            })
            .await;
        let outer = stores
            .line(branch, async |state, writer| {
                add_following_link(state, writer, "l", linked.pin()).await;
                add_file(state, writer, ROOT_NODE, "top.txt").await;
            })
            .await;
        stores
            .commit(&mut linked, async |state, writer| {
                state
                    .node_delete(writer.clone(), moved)
                    .await
                    .expect("the file is deleted");
            })
            .await;
        let paths = ["top.txt", "l/g.txt", "l/f.txt"];
        let expected = [true, true, false];
        let failures: [fn() -> StoreError; 3] = [
            || StoreError::internal("a failed read"),
            || lore_base::error::Disconnected.into(),
            || lore_base::error::AddressNotFound { address: [0; 48] }.into(),
        ];
        for error in failures {
            for failing in 0.. {
                let read = Mutex::new(Vec::new());
                let immutable = HookedImmutableStore::wrap(
                    stores.immutable.clone(),
                    move |call, _, address| {
                        let mut read = read.lock().unwrap();
                        if call == ImmutableCall::Get && !read.contains(&address) {
                            read.push(address);
                        }
                        match read.get(failing) {
                            Some(fails) if *fails == address => Err(error()),
                            _ => Ok(()),
                        }
                    },
                );
                let faulty = Stores {
                    immutable,
                    ..stores.clone()
                };
                match faulty.resolve(outer, &paths).await {
                    Err(status) => assert!(
                        matches!(status.code(), Code::Internal | Code::Unavailable),
                        "read {failing}: {status}"
                    ),
                    Ok(resolved) => {
                        let files = resolved.paths.iter().map(|path| path.file.is_ok());
                        assert!(files.eq(expected), "read {failing}");
                        // The state, tree, block list, block and names of three revisions, where the
                        // linked branch's two share their names, the link list, and the metadata
                        // of two branches.
                        assert_eq!(failing, 3 * 5 - 1 + 1 + 2);
                        break;
                    }
                }
            }
        }
        let unborn = stores
            .create_branch(outer.repository, in_memory::branch_id())
            .await;
        for (line, paths, expected, loaded) in [
            (outer, &paths[..], &expected[..], 6),
            (unborn, &["f.txt"][..], &[false][..], 3),
        ] {
            for failing in 0.. {
                let loads = AtomicUsize::new(0);
                let mutable = HookedStore::wrap(
                    stores.mutable.clone(),
                    move |call, _: Hash, _: KeyType| {
                        let fails = call == StoreCall::Load
                            && loads.fetch_add(1, Ordering::Relaxed) == failing;
                        if fails {
                            Err(lore_base::error::Disconnected.into())
                        } else {
                            Ok(())
                        }
                    },
                    None,
                );
                let faulty = Stores {
                    mutable,
                    ..stores.clone()
                };
                match faulty.resolve(line, paths).await {
                    Err(status) => assert_eq!(status.code(), Code::Unavailable, "load {failing}"),
                    Ok(resolved) => {
                        let files = resolved.paths.iter().map(|path| path.file.is_ok());
                        assert!(files.eq(expected.iter().copied()), "load {failing}");
                        assert_eq!(failing, loaded, "three loads for each branch fail");
                        break;
                    }
                }
            }
        }
    })
    .await;
}

/// A path is covered where the caller's token covers every linked repository it leads into, the
/// ones on the way to its file included, and whatever it finds there: a file, nothing, or a branch
/// that is missing. Its file is resolved all the same.
#[tokio::test(flavor = "multi_thread")]
async fn a_path_through_a_repository_the_token_does_not_cover_is_marked() {
    run(|| async {
        let stores = Stores::new().await;
        let branch = in_memory::branch_id();
        let edit = async |state: &State, writer: &Arc<RepositoryContext>| {
            add_file(state, writer, ROOT_NODE, "f.txt").await;
        };
        let inner = stores.line(branch, edit).await;
        let middle = stores
            .line(branch, async |state, writer| {
                add_following_link(state, writer, "inner", inner.pin()).await;
                add_file(state, writer, ROOT_NODE, "f.txt").await;
            })
            .await;
        let elsewhere = stores.line(in_memory::branch_id(), edit).await;
        let outer = stores
            .line(branch, async |state, writer| {
                add_file(state, writer, ROOT_NODE, "f.txt").await;
                add_following_link(state, writer, "inner", inner.pin()).await;
                add_following_link(state, writer, "middle", middle.pin()).await;
                add_following_link(state, writer, "elsewhere", elsewhere.pin()).await;
            })
            .await;
        let paths = [
            "f.txt",
            "inner/f.txt",
            "middle/f.txt",
            "middle/missing.txt",
            "middle/inner/f.txt",
            "elsewhere/f.txt",
            "middle",
        ];
        let resolved = stores
            .resolve(outer, &paths)
            .await
            .expect("the paths resolve");
        let found = |path: usize| owned(&resolved, path).map(|(repository, _, _)| repository);
        assert_eq!(found(2), Ok(middle.repository));
        assert_eq!(found(4), Ok(inner.repository));
        let (authorizer, extensions) = caller(&[outer.repository, inner.repository], &["write"]);
        assert_eq!(
            resolved
                .covered(&authorizer, &extensions)
                .await
                .expect("the authorizer answers"),
            [true, true, false, false, false, false, true]
        );
        let authorizer = crate::util::test_support::allow_all_authorizer();
        assert_eq!(
            resolved
                .covered(&authorizer, &tonic::Extensions::new())
                .await
                .expect("the authorizer answers"),
            [true; 7],
            "an authorizer that answers for any repository covers every path"
        );
    })
    .await;
}

/// A lock below a link to a repository the caller's token doesn't cover is refused with one status,
/// the same where the path gives a file, where it gives none, and where the caller could push to
/// the repository that owns the file.
#[tokio::test(flavor = "multi_thread")]
async fn a_lock_below_an_uncovered_link_is_refused_whatever_is_there() {
    run(|| async {
        let stores = Stores::new().await;
        let branch = in_memory::branch_id();
        let holding = stores
            .line(branch, async |state, writer| {
                add_file(state, writer, ROOT_NODE, "f.txt").await;
            })
            .await;
        let empty = stores.line(branch, async |_, _| {}).await;
        let mut refusals = Vec::new();
        for linked in [holding, empty] {
            let outer = stores
                .line(branch, async |state, writer| {
                    add_following_link(state, writer, "l", linked.pin()).await;
                })
                .await;
            let resolved = stores
                .resolve(outer, &["l/f.txt"])
                .await
                .expect("the path resolves");
            assert_eq!(
                resolved.paths[0].file.is_ok(),
                linked.repository == holding.repository
            );
            let (authorizer, extensions) =
                caller(&[outer.repository], &["write", "push-protected", "migrate"]);
            for refused in [
                resolved.check_lock(&authorizer, &extensions).await,
                resolved.check_admin_lock(&authorizer, &extensions).await,
            ] {
                let status = refused.expect_err("the lock is refused");
                refusals.push((
                    status.code(),
                    status.message().to_string(),
                    status.details().to_vec(),
                ));
            }
        }
        assert_eq!(refusals[0].0, Code::FailedPrecondition);
        assert!(refusals.iter().all(|refusal| *refusal == refusals[0]));
    })
    .await;
}

/// A path below a link that mounts nothing, one that follows no branch, that loops or that its tree
/// doesn't list, leads into the repositories on its way all the same: where the token doesn't cover
/// one, the lock is refused as below any other link, and the refusal of a path of any length stays
/// short.
#[tokio::test(flavor = "multi_thread")]
async fn a_lock_below_an_uncovered_link_that_mounts_nothing_is_refused() {
    run(|| async {
        let stores = Stores::new().await;
        let branch = in_memory::branch_id();
        let elsewhere = stores.line(branch, async |_, _| {}).await;
        let mut outer = stores.line(branch, async |_, _| {}).await;
        let linked = stores
            .line(branch, async |state, writer| {
                add_following_link(state, writer, "back", outer.pin()).await;
            })
            .await;
        stores
            .commit(&mut outer, async |state, writer| {
                let pinned = (BranchId::default(), LinkFlags::DisableAutoFollow);
                add_link(state, writer, "pinned", elsewhere.pin(), ROOT_NODE, pinned).await;
                add_following_link(state, writer, "l", linked.pin()).await;
                let (repository, revision) = elsewhere.pin();
                let unlisted = in_memory::link_node("unlisted", repository, revision);
                in_memory::add(state, writer.clone(), ROOT_NODE, unlisted, "unlisted").await;
            })
            .await;
        let (authorizer, extensions) = caller(&[outer.repository], &["write"]);
        let long = format!("pinned/{}", "\u{e9}".repeat(20_000));
        for (path, why) in [
            ("pinned/f.txt", NoFile::PinnedLink),
            ("l/back/f.txt", NoFile::LinkLoop),
            ("unlisted/f.txt", NoFile::PinnedLink),
            (&long, NoFile::PinnedLink),
        ] {
            let resolved = stores.resolve(outer, &[path]).await;
            let resolved = resolved.expect("the path resolves");
            assert_eq!(reasons(&resolved), [why]);
            let covered = resolved.covered(&authorizer, &extensions).await;
            assert_eq!(covered.expect("the authorizer answers"), [false]);
            let refused = resolved.check_lock(&authorizer, &extensions).await;
            let status = refused.expect_err("the lock is refused");
            assert_eq!(status.code(), Code::FailedPrecondition);
            assert!(status.message().len() < 2_000);
        }
    })
    .await;
}

/// A lock takes, in each repository that owns one of its files, the access a push to the branch
/// takes, and one for another user `migrate`; without it, it is refused with `PERMISSION_DENIED`.
#[tokio::test(flavor = "multi_thread")]
async fn a_lock_takes_push_access_in_each_repository_that_owns_a_file() {
    run(|| async {
        let stores = Stores::new().await;
        let branch = in_memory::branch_id();
        let edit = async |state: &State, writer: &Arc<RepositoryContext>| {
            add_file(state, writer, ROOT_NODE, "f.txt").await;
        };
        let linked = stores.line(branch, edit).await;
        let outer = stores
            .line(branch, async |state, writer| {
                add_following_link(state, writer, "l", linked.pin()).await;
                add_file(state, writer, ROOT_NODE, "f.txt").await;
            })
            .await;
        let both = [outer.repository, linked.repository];
        let check = async |paths: &[&'static str], actions: &[&str]| {
            let resolved = stores.resolve(outer, paths).await.expect("they resolve");
            let (authorizer, extensions) = caller(&both, actions);
            [
                resolved.check_lock(&authorizer, &extensions).await,
                resolved.check_admin_lock(&authorizer, &extensions).await,
            ]
            .map(|checked| checked.map_err(|status| status.code()))
        };
        let denied = Err(Code::PermissionDenied);
        let paths = ["f.txt", "l/f.txt"];
        assert_eq!(check(&paths, &["read"]).await, [denied, denied]);
        assert_eq!(check(&paths, &["write"]).await, [Ok(()), denied]);
        assert_eq!(check(&paths, &["migrate"]).await, [denied, Ok(())]);

        branch::protect(stores.context(linked.repository), branch)
            .await
            .expect("the linked branch is protected");
        assert_eq!(check(&["f.txt"], &["write"]).await[0], Ok(()));
        assert_eq!(check(&paths, &["write"]).await[0], denied);
        let both_kinds = ["write", "push-protected"];
        assert_eq!(check(&paths, &both_kinds).await[0], Ok(()));
    })
    .await;
}

/// A lock on two branches of one repository takes the access a push to each of them takes, whichever
/// of them is protected.
#[tokio::test(flavor = "multi_thread")]
async fn a_lock_takes_push_access_to_each_branch_that_owns_a_file() {
    run(|| async {
        for protected in 0..2 {
            let stores = Stores::new().await;
            let repository = RepositoryId::from(uuid::Uuid::now_v7());
            let mut branches = [in_memory::branch_id(), in_memory::branch_id()];
            branches.sort_unstable();
            for branch in branches {
                let mut line = stores.create_branch(repository, branch).await;
                let edit = async |state: &State, writer: &Arc<RepositoryContext>| {
                    add_file(state, writer, ROOT_NODE, "f.txt").await;
                };
                stores.commit(&mut line, edit).await;
            }
            branch::protect(stores.context(repository), branches[protected])
                .await
                .expect("the branch is protected");
            let trees = stores.trees();
            let place = trees.place().await.expect("a place is free");
            let paths = branches.map(|branch| (branch, "f.txt"));
            let resolved = resolve_paths(&place, repository, &paths).await;
            let resolved = resolved.expect("the paths resolve");
            let (authorizer, extensions) = caller(&[repository], &["write"]);
            let refused = resolved.check_lock(&authorizer, &extensions).await;
            assert_eq!(
                refused.expect_err("the lock is refused").code(),
                Code::PermissionDenied
            );
        }
    })
    .await;
}

/// A check the authorizer can't make fails the call with the authorizer's status, rather than count
/// as a repository the token doesn't cover or an access the caller lacks.
#[tokio::test(flavor = "multi_thread")]
async fn a_check_that_can_t_be_made_fails_the_call() {
    run(|| async {
        let stores = Stores::new().await;
        let branch = in_memory::branch_id();
        let linked = stores
            .line(branch, async |state, writer| {
                add_file(state, writer, ROOT_NODE, "f.txt").await;
            })
            .await;
        let outer = stores
            .line(branch, async |state, writer| {
                add_following_link(state, writer, "l", linked.pin()).await;
                add_file(state, writer, ROOT_NODE, "f.txt").await;
            })
            .await;
        let failing: Arc<dyn RepositoryAuthorizer> =
            Arc::new(crate::authnz::repository_authorizer::RefusingAuthorizer(
                Status::resource_exhausted("the check can't be made"),
            ));
        let extensions = tonic::Extensions::new();
        for path in ["l/f.txt", "f.txt"] {
            let resolved = stores.resolve(outer, &[path]).await;
            let resolved = resolved.expect("the path resolves");
            for checked in [
                resolved.check_lock(&failing, &extensions).await,
                resolved.check_admin_lock(&failing, &extensions).await,
            ] {
                assert_eq!(
                    checked.expect_err("the check fails").code(),
                    Code::ResourceExhausted
                );
            }
        }
    })
    .await;
}

/// A cancelled call asks the authorizer about no repository.
#[tokio::test(flavor = "multi_thread")]
async fn a_cancelled_call_asks_for_no_permission() {
    run(|| async {
        let stores = Stores::new().await;
        let branch = in_memory::branch_id();
        let edit = async |state: &State, writer: &Arc<RepositoryContext>| {
            add_file(state, writer, ROOT_NODE, "f.txt").await;
        };
        let linked = stores.line(branch, edit).await;
        let outer = stores
            .line(branch, async |state, writer| {
                add_following_link(state, writer, "l", linked.pin()).await;
                add_file(state, writer, ROOT_NODE, "f.txt").await;
            })
            .await;
        let answering = crate::util::test_support::allow_all_authorizer();
        let extensions = tonic::Extensions::new();
        let cancellation = Cancellation::new();
        cancellation.cancel();
        for path in ["l/f.txt", "f.txt"] {
            let resolved = stores.resolve(outer, &[path]).await;
            let resolved = resolved.expect("the path resolves");
            let checks = async {
                [
                    resolved.check_lock(&answering, &extensions).await,
                    resolved.check_admin_lock(&answering, &extensions).await,
                ]
            };
            for checked in cancelled_by(&cancellation, checks).await {
                let status = checked.expect_err("the call is cancelled");
                assert_eq!(status.code(), Code::Cancelled);
            }
        }
    })
    .await;
}

/// A call whose request is cancelled reads no branch, tree or file after those it is reading: the
/// call is cancelled as it reads one of them, and fails with `CANCELLED` before the next.
#[tokio::test(flavor = "multi_thread")]
async fn a_cancelled_call_stops_before_its_next_read() {
    run(|| async {
        let stores = Stores::new().await;
        let branch = in_memory::branch_id();
        let mut linked = stores
            .line(branch, async |state, writer| {
                add_file(state, writer, ROOT_NODE, "f.txt").await;
            })
            .await;
        let pinned = linked.latest;
        let outer = stores
            .line(branch, async |state, writer| {
                add_following_link(state, writer, "l", linked.pin()).await;
            })
            .await;
        stores
            .commit(&mut linked, async |state, writer| {
                add_file(state, writer, ROOT_NODE, "g.txt").await;
            })
            .await;
        let upon = [None, Some(outer.latest), Some(pinned), Some(linked.latest)];
        for (step, upon) in upon.into_iter().enumerate() {
            let cancellation = Cancellation::new();
            if upon.is_none() {
                cancellation.cancel();
            }
            let read: Arc<Mutex<Vec<Hash>>> = Arc::default();
            let (cancels, reads) = (cancellation.clone(), read.clone());
            let immutable =
                HookedImmutableStore::wrap(stores.immutable.clone(), move |call, _, address| {
                    if call == ImmutableCall::Get {
                        reads.lock().unwrap().push(address.hash);
                        if upon == Some(address.hash) {
                            cancels.cancel();
                        }
                    }
                    Ok(())
                });
            let trees = SharedTrees::new(immutable, stores.mutable.clone());
            let place = trees.place().await.expect("a place is free");
            let resolved = cancelled_by(
                &cancellation,
                resolve_paths(&place, outer.repository, &[(branch, "l/f.txt")]),
            )
            .await;
            let status = resolved.err().expect("the call is cancelled");
            assert_eq!(status.code(), Code::Cancelled, "step {step}");
            let read = read.lock().unwrap();
            let states = [outer.latest, pinned, linked.latest];
            let begun = states.iter().filter(|state| read.contains(state)).count();
            assert_eq!(begun, step, "a state of the next step is read");
            assert_eq!(read.is_empty(), step == 0);
        }
    })
    .await;
}

/// A cancelled call that waits for a tree another call reads doesn't read it itself where that read
/// fails.
#[tokio::test(flavor = "multi_thread")]
async fn a_cancelled_call_reads_no_tree_it_waited_for() {
    run(|| async {
        let stores = Stores::new().await;
        let line = stores
            .line(in_memory::branch_id(), async |state, writer| {
                add_file(state, writer, ROOT_NODE, "f.txt").await;
            })
            .await;
        let reads = Arc::new(AtomicUsize::new(0));
        let counted = reads.clone();
        let failing = HookedImmutableStore::wrap_gated(
            stores.immutable.clone(),
            None,
            None,
            move |call, _, address| {
                if call == ImmutableCall::Get && address.hash == line.latest {
                    counted.fetch_add(1, Ordering::Relaxed);
                    return Err(lore_base::error::Disconnected.into());
                }
                Ok(())
            },
        );
        let code = |outcome: Result<ResolvedPaths<'_>, Status>| outcome.err().map(|s| s.code());
        let alone = SharedTrees::new(failing.clone(), stores.mutable.clone());
        let failed = resolve_on(&alone, line, &["f.txt"]).await;
        assert_eq!(code(failed), Some(Code::Unavailable));
        let one_call = reads.swap(0, Ordering::Relaxed);
        let gate = CallGate::new(move |call, address| {
            call == ImmutableCall::Get && address.hash == line.latest
        });
        let held =
            HookedImmutableStore::wrap_gated(failing, None, Some(gate.clone()), |_, _, _| Ok(()));
        let trees = SharedTrees::new(held, stores.mutable.clone());
        let cancellation = Cancellation::new();
        let mut reading = std::pin::pin!(resolve_on(&trees, line, &["f.txt"]));
        let waiting = resolve_on(&trees, line, &["f.txt"]);
        let mut waiting = std::pin::pin!(cancelled_by(&cancellation, waiting));
        poll_until_held(&gate, 1, reading.as_mut()).await;
        for _ in 0..8 {
            assert!(futures::poll!(&mut waiting).is_pending());
            tokio::task::yield_now().await;
        }
        cancellation.cancel();
        gate.open();
        let (reading, waiting) = tokio::join!(reading, waiting);
        assert_eq!(code(reading), Some(Code::Unavailable));
        assert_eq!(code(waiting), Some(Code::Cancelled));
        assert_eq!(reads.load(Ordering::Relaxed), one_call);
    })
    .await;
}

/// A call reads at most [`IN_FLIGHT`] branches at once, however many its paths name.
#[tokio::test]
async fn a_call_reads_a_bounded_number_of_branches_at_once() {
    run(|| async {
        let mut stores = Stores::new().await;
        let repository = RepositoryId::from(uuid::Uuid::now_v7());
        let mut paths = Vec::new();
        let mut metadata = Vec::new();
        for _ in 0..2 * IN_FLIGHT {
            let branch = in_memory::branch_id();
            stores.create_branch(repository, branch).await;
            let hash = branch::metadata_hash(stores.context(repository), branch).await;
            metadata.push(hash.expect("the branch has metadata"));
            paths.push((branch, "f.txt"));
        }
        let gate = CallGate::new(move |call, address| {
            call == ImmutableCall::Get && metadata.contains(&address.hash)
        });
        stores.immutable = HookedImmutableStore::wrap_gated(
            stores.immutable.clone(),
            None,
            Some(gate.clone()),
            |_, _, _| Ok(()),
        );
        let trees = stores.trees();
        let place = trees.place().await.expect("a place is free");
        let mut resolving = std::pin::pin!(resolve_paths(&place, repository, &paths));
        poll_until_held(&gate, IN_FLIGHT, resolving.as_mut()).await;
        for _ in 0..8 {
            assert!(futures::poll!(&mut resolving).is_pending());
            tokio::task::yield_now().await;
        }
        assert_eq!(gate.held(), IN_FLIGHT);
        gate.open();
        let resolved = resolving.await.expect("the paths resolve");
        assert_eq!(reasons(&resolved), [NoFile::NotInBranch; 2 * IN_FLIGHT]);
    })
    .await;
}

/// A call reads the list of a tree's links once where its paths reach the tree through as many
/// links, however many of the tree's links they cross and however many mounts they come through.
#[tokio::test(flavor = "multi_thread")]
async fn a_call_reads_the_links_of_a_tree_once() {
    run(|| async {
        let mut stores = Stores::new().await;
        let branch = in_memory::branch_id();
        let paths = ["a/f.txt", "b/f.txt", "c/f.txt"];
        let mut linked = Vec::new();
        for _ in paths {
            let edit = async |state: &State, writer: &Arc<RepositoryContext>| {
                add_file(state, writer, ROOT_NODE, "f.txt").await;
            };
            linked.push(stores.line(branch, edit).await);
        }
        let outer = stores
            .line(branch, async |state, writer| {
                for (path, linked) in paths.iter().zip(&linked) {
                    add_following_link(state, writer, &path[..1], linked.pin()).await;
                }
            })
            .await;
        let context = stores.context(outer.repository);
        let state = in_memory::revision_state(&context, outer.latest).await;
        let list = state.link_list_hash();
        let reads = Arc::new(AtomicUsize::new(0));
        let counted = reads.clone();
        stores.immutable =
            HookedImmutableStore::wrap(stores.immutable.clone(), move |call, _, address| {
                if call == ImmutableCall::Get && address.hash == list {
                    counted.fetch_add(1, Ordering::Relaxed);
                }
                Ok(())
            });
        let resolved = stores.resolve(outer, &paths).await;
        let resolved = resolved.expect("the paths resolve");
        for (path, linked) in linked.iter().enumerate() {
            let (repository, ..) = owned(&resolved, path).expect("the path gives a file");
            assert_eq!(repository, linked.repository);
        }
        assert_eq!(reads.load(Ordering::Relaxed), 1);

        let twice = stores
            .line(branch, async |state, writer| {
                for name in ["one", "two"] {
                    add_following_link(state, writer, name, outer.pin()).await;
                }
            })
            .await;
        reads.store(0, Ordering::Relaxed);
        let resolved = stores.resolve(twice, &["one/a/f.txt", "two/b/f.txt"]).await;
        let resolved = resolved.expect("the paths resolve");
        assert!(resolved.paths.iter().all(|path| path.file.is_ok()));
        assert_eq!(reads.load(Ordering::Relaxed), 1, "through both mounts");
    })
    .await;
}

/// A lookup that took long yields to the worker's other tasks once, and any other doesn't: of a
/// call's long lookups, the worker does a few before it turns to another task, not all that are
/// under way.
#[tokio::test]
async fn a_long_lookup_yields_to_other_tasks() {
    let long_ago = std::time::Instant::now() - Duration::from_secs(1);
    let mut long = std::pin::pin!(yield_after_long(long_ago));
    assert!(futures::poll!(&mut long).is_pending());
    assert!(futures::poll!(&mut long).is_ready());
    let ahead = std::time::Instant::now() + Duration::from_secs(60);
    let mut short = std::pin::pin!(yield_after_long(ahead));
    assert!(futures::poll!(&mut short).is_ready());

    let begun = AtomicUsize::new(0);
    let lookups = (0..IN_FLIGHT).map(|_| async {
        begun.fetch_add(1, Ordering::Relaxed);
        yield_after_long(long_ago).await;
        Ok(())
    });
    let mut all = std::pin::pin!(read_all(lookups.collect()));
    assert!(futures::poll!(&mut all).is_pending());
    let before_the_first_yield = begun.load(Ordering::Relaxed);
    assert!(
        before_the_first_yield < 4,
        "{before_the_first_yield} lookups"
    );
    assert_eq!(all.await.expect("no lookup fails").len(), IN_FLIGHT);
}

/// A repository with `count` branches, each on one revision of its own that links another
/// repository of its own holding `f.txt`, at `l`.
async fn branches_with_links(stores: &Stores, count: usize) -> Vec<Line> {
    let repository = RepositoryId::from(uuid::Uuid::now_v7());
    let mut lines = Vec::with_capacity(count);
    for _ in 0..count {
        let branch = in_memory::branch_id();
        let linked = stores
            .line(branch, async |state, writer| {
                add_file(state, writer, ROOT_NODE, "f.txt").await;
            })
            .await;
        let mut line = stores.create_branch(repository, branch).await;
        stores
            .commit(&mut line, async |state, writer| {
                add_following_link(state, writer, "l", linked.pin()).await;
            })
            .await;
        lines.push(line);
    }
    lines
}

/// Resolves `l/f.txt` of each of `lines` in a call of its own, all at once, and asserts that each
/// gives its file.
async fn resolve_each_at_once(trees: &Arc<SharedTrees>, lines: &[Line]) {
    let mut calls = tokio::task::JoinSet::new();
    for &line in lines {
        let trees = trees.clone();
        lore_base::lore_spawn!(calls, async move {
            let resolved = resolve_on(&trees, line, &["l/f.txt"]).await;
            assert!(resolved.expect("the path resolves").paths[0].file.is_ok());
        });
    }
    tokio::time::timeout(ANSWER_WAIT, calls.join_all())
        .await
        .expect("every call finishes");
}

/// A call opens as many trees as its paths need with one place, and calls that need more trees
/// between them than there are places or trees kept don't wait for each other for good.
#[tokio::test(flavor = "multi_thread")]
async fn calls_that_need_more_trees_than_there_are_places_all_finish() {
    run(|| async {
        let stores = Stores::new().await;
        let lines = branches_with_links(&stores, 2 * TREE_PLACES).await;
        let trees = Arc::new(stores.trees());

        let paths: Vec<_> = lines[..TREE_PLACES + 1]
            .iter()
            .map(|line| (line.branch, "l/f.txt"))
            .collect();
        let one_call = async {
            let place = trees.place().await?;
            resolve_paths(&place, lines[0].repository, &paths).await
        };
        let resolved = tokio::time::timeout(ANSWER_WAIT, one_call)
            .await
            .expect("the call finishes")
            .expect("the paths resolve");
        assert!(resolved.paths.iter().all(|path| path.file.is_ok()));
        assert_eq!(resolved.branches.len(), TREE_PLACES + 1);

        resolve_each_at_once(&trees, &lines[..24]).await;
        resolve_each_at_once(&trees, &lines).await;
        assert!(trees.kept().0 <= KEPT_STATES);
    })
    .await;
}

/// A call waits for a place while as many as there are have one, gets the next that is given back,
/// before a call that asked later, and stops waiting once its request is cancelled.
#[tokio::test(flavor = "multi_thread")]
async fn a_call_waits_for_a_place_in_order_and_until_it_is_cancelled() {
    run(|| async {
        let trees = Arc::new(Stores::new().await.trees());
        let mut places = Vec::new();
        for _ in 0..TREE_PLACES {
            places.push(trees.place().await.expect("a place is free"));
        }
        let cancellation = Cancellation::new();
        let mut cancelled = std::pin::pin!(cancelled_by(&cancellation, trees.place()));
        let mut first = std::pin::pin!(trees.place());
        let mut second = std::pin::pin!(trees.place());
        assert!(futures::poll!(&mut cancelled).is_pending());
        assert!(futures::poll!(&mut first).is_pending());
        assert!(futures::poll!(&mut second).is_pending());

        cancellation.cancel();
        let status = tokio::time::timeout(ANSWER_WAIT, cancelled)
            .await
            .expect("the cancelled call stops waiting")
            .err()
            .expect("the cancelled call has no place");
        assert_eq!(status.code(), Code::Cancelled);

        drop(places.pop());
        assert!(futures::poll!(&mut second).is_pending());
        let first = tokio::time::timeout(ANSWER_WAIT, first).await;
        assert!(first.expect("the first call gets the place").is_ok());
    })
    .await;
}

/// Calls that look files up in one directory at once share one tree: each of its fragments, its
/// blocks and their names among them, is read from the store once.
#[tokio::test(flavor = "multi_thread")]
async fn calls_at_once_in_one_directory_read_its_tree_once() {
    run(|| async {
        let mut stores = Stores::new().await;
        let names: Vec<String> = (0..1_100).map(|index| format!("f{index}.bin")).collect();
        let line = stores
            .line(in_memory::branch_id(), async |state, writer| {
                let directory = add_directory(state, writer, "dir").await;
                for name in &names {
                    add_file(state, writer, directory, name).await;
                }
            })
            .await;
        let context = stores.context(line.repository);
        let metadata = branch::metadata_hash(context, line.branch)
            .await
            .expect("the branch has metadata");
        let reads: Arc<Mutex<HashMap<Hash, usize>>> = Arc::default();
        let counted = reads.clone();
        stores.immutable =
            HookedImmutableStore::wrap(stores.immutable.clone(), move |call, _, address| {
                if call == ImmutableCall::Get {
                    *counted.lock().unwrap().entry(address.hash).or_default() += 1;
                }
                Ok(())
            });
        let trees = Arc::new(stores.trees());
        let mut calls = tokio::task::JoinSet::new();
        for call in 0..50 {
            let trees = trees.clone();
            let path = format!("dir/f{}.bin", call * 22);
            lore_base::lore_spawn!(calls, async move {
                let resolved = resolve_on(&trees, line, &[&path]).await;
                assert!(resolved.expect("the path resolves").paths[0].file.is_ok());
            });
        }
        calls.join_all().await;
        let mut reads = std::mem::take(&mut *reads.lock().unwrap());
        assert_eq!(
            reads.remove(&metadata),
            Some(50),
            "each call reads the branch"
        );
        assert!(reads.contains_key(&line.latest));
        assert_eq!(
            reads.len(),
            3 + 3 * 2,
            "the state, tree, block list and blocks"
        );
        assert!(reads.values().all(|reads| *reads == 1));
        assert_eq!(trees.kept(), (1, 3));
    })
    .await;
}

/// A call that looks many files up in a directory no lookup has gone through yet goes through its
/// nodes for two of them, and once more to index them, not for each file, though all of the files
/// are looked up while its blocks are still being read.
#[tokio::test]
async fn a_call_goes_through_a_wide_directory_a_few_times_whatever_it_looks_up() {
    run(|| async {
        let mut stores = Stores::new().await;
        let paths: Vec<String> = (0..1_000).map(|index| format!("dir/f{index}")).collect();
        let line = stores
            .line(in_memory::branch_id(), async |state, writer| {
                let directory = add_directory(state, writer, "dir").await;
                for path in &paths {
                    add_file(state, writer, directory, &path["dir/".len()..]).await;
                }
            })
            .await;
        let context = stores.context(line.repository);
        let state = in_memory::revision_state(&context, line.latest).await;
        state.block(context, 1).await.expect("the block reads");
        let last = state.block_hash_for_tests(1).expect("the block is stored");
        let gate =
            CallGate::new(move |call, address| call == ImmutableCall::Get && address.hash == last);
        stores.immutable = HookedImmutableStore::wrap_gated(
            stores.immutable.clone(),
            None,
            Some(gate.clone()),
            |_, _, _| Ok(()),
        );
        let paths: Vec<&str> = paths.iter().step_by(10).map(String::as_str).collect();
        step_counting::set_chain_step_counting(true);
        let before = step_counting::thread_chain_steps();
        let mut resolving = std::pin::pin!(stores.resolve(line, &paths));
        poll_until_held(&gate, 1, resolving.as_mut()).await;
        gate.open();
        let resolved = resolving.await.expect("the paths resolve");
        let steps = step_counting::thread_chain_steps() - before;
        assert_eq!(resolved.branches[0].files.len(), 100);
        assert!(
            steps <= 2 * 1_000 + 2 * 100,
            "{steps} nodes stepped through"
        );
    })
    .await;
}

/// Once a call gives its place back, the trees kept are the ones used last, no more than the limits
/// on their number and their blocks, and a tree still kept is not read again. A caller that read on
/// after that brings them back within the limits as it ends.
#[tokio::test(flavor = "multi_thread")]
async fn the_trees_kept_stay_within_their_limits() {
    run(|| async {
        let mut stores = Stores::new().await;
        let mut lines = Vec::new();
        for blocks in [1, 2, 1, 3] {
            let line = stores
                .line(in_memory::branch_id(), async |state, writer| {
                    for index in 0..blocks * 512 - 1 {
                        add_file(state, writer, ROOT_NODE, &format!("f{index}")).await;
                    }
                })
                .await;
            lines.push(line);
        }
        let read: Arc<Mutex<Vec<Hash>>> = Arc::default();
        let recorded = read.clone();
        stores.immutable =
            HookedImmutableStore::wrap(stores.immutable.clone(), move |call, _, address| {
                if call == ImmutableCall::Get {
                    recorded.lock().unwrap().push(address.hash);
                }
                Ok(())
            });
        let trees =
            SharedTrees::with_max_blocks(stores.immutable.clone(), stores.mutable.clone(), 4);
        let resolve = async |line: Line| {
            read.lock().unwrap().clear();
            let resolved = resolve_on(&trees, line, &["f0", "missing"]).await;
            assert!(resolved.expect("the paths resolve").paths[0].file.is_ok());
            (trees.kept(), read.lock().unwrap().contains(&line.latest))
        };
        assert_eq!(resolve(lines[0]).await, ((1, 1), true));
        assert_eq!(resolve(lines[1]).await, ((2, 3), true));
        assert_eq!(resolve(lines[2]).await, ((3, 4), true));
        assert_eq!(resolve(lines[0]).await, ((3, 4), false));
        assert_eq!(resolve(lines[3]).await, ((2, 4), true));
        assert_eq!(resolve(lines[0]).await, ((2, 4), false));
        assert_eq!(resolve(lines[1]).await, ((2, 3), true));

        let place = trees.place().await.expect("a place is free");
        let many = branches_with_links(&stores, KEPT_STATES + 1).await;
        let paths: Vec<_> = many.iter().map(|line| (line.branch, "l/f.txt")).collect();
        let resolved = resolve_paths(&place, many[0].repository, &paths).await;
        assert!(resolved.is_ok());
        assert_eq!(trees.kept().0, KEPT_STATES, "while the call has its place");
        drop(place);
        assert_eq!(trees.kept(), (4, 4));

        let wide = stores
            .line(in_memory::branch_id(), async |state, writer| {
                for index in 0..6 * 512 - 1 {
                    add_file(state, writer, ROOT_NODE, &format!("f{index}")).await;
                }
            })
            .await;
        let resolved = resolve_on(&trees, wide, &["f3070"]).await;
        let latest = resolved.expect("the path resolves").branches[0]
            .latest
            .clone();
        assert!(trees.kept().1 <= 4);
        for block in 0..latest.block_count() {
            let read = latest.block(stores.context(wide.repository), block).await;
            read.expect("the block reads");
        }
        assert!(trees.kept().1 > 4, "a caller read on after its place");
        trees.keep_within_limits();
        assert!(trees.kept().1 <= 4);

        let kept = trees.kept();
        let unborn = stores
            .create_branch(lines[0].repository, in_memory::branch_id())
            .await;
        let resolved = resolve_on(&trees, unborn, &["f0"]).await;
        let resolved = resolved.expect("the path resolves");
        assert_eq!(reasons(&resolved), [NoFile::NotInBranch]);
        assert_eq!(
            trees.kept(),
            kept,
            "a branch without a revision takes no place"
        );
    })
    .await;
}

/// The state replaced is the one used longest ago, not the one kept longest ago.
#[test]
fn the_state_used_longest_ago_is_replaced_first() {
    let mut kept = KeptStates::new();
    for state in 0..KEPT_STATES {
        assert_eq!(kept.keep(state, state), None);
    }
    assert_eq!(kept.get(&0), Some(&0));
    assert_eq!(kept.keep(KEPT_STATES, KEPT_STATES), Some(1));
    assert_eq!(kept.get(&1), None);
    assert_eq!(kept.get(&0), Some(&0));
}
