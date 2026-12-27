// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
#![allow(clippy::disallowed_methods)] // Test fixtures read and edit the working tree directly.

//! A repository on a working tree of its own, for tests that commit, sync, switch branches and
//! merge through it and compare what the working tree holds.

use std::collections::BTreeMap;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;

use lore_base::runtime::LORE_CONTEXT;
use lore_base::test_util::TempDir;
use lore_base::types::Hash;
use lore_base::types::TypedBytes as _;
use lore_revision::branch;
use lore_revision::branch::merge::MergeError;
use lore_revision::commit;
use lore_revision::commit::CommitError;
use lore_revision::commit::CommitOptions;
use lore_revision::file;
use lore_revision::interface::ExecutionContext;
use lore_revision::interface::LoreArray;
use lore_revision::interface::LoreGlobalArgs;
use lore_revision::interface::LoreString;
use lore_revision::lore::BranchId;
use lore_revision::lore::RepositoryId;
use lore_revision::metadata::MetadataInherit;
use lore_revision::node::Node;
use lore_revision::node::NodeDelta;
use lore_revision::node::NodeFileMode;
use lore_revision::node::NodeID;
use lore_revision::node::ROOT_NODE;
use lore_revision::relay::EventDispatcher;
use lore_revision::repository;
use lore_revision::repository::BranchSwitchOptions;
use lore_revision::repository::RepositoryContext;
use lore_revision::repository::RepositoryWriteToken;
use lore_revision::revision::sync;
use lore_revision::revision::sync::SyncError;
use lore_revision::revision::sync::SyncOptions;
use lore_revision::stage::StageCaseChange;
use lore_revision::stage::StageOptions;
use lore_revision::state::State;
use lore_revision::state::StateError;

use crate::helper::create_branch_on_instance;
use crate::helper::in_place;
use crate::helper::test_store_create;

/// A repository on a working tree of its own, its stores in memory or in the tree's `.lore`
/// directory.
pub(super) struct Instance {
    pub(super) repository: Arc<RepositoryContext>,
    pub(super) write_token: RepositoryWriteToken,
    pub(super) path: PathBuf,
    pub(super) main: BranchId,
    _tempdir: TempDir,
}

/// Runs `test` offline on an instance with `tree` committed on the main branch and returns the
/// result of `test`. Each file contains its own path. The instance's directory name starts with
/// `name`, the calling test's name. It runs under the global `in_memory`, so its stores are in memory,
/// where an open of its path also reaches them, and its working tree and `.lore` directory are on
/// disk. Under [`lore_base::test_util::stores_on_disk`], it is [`run_on_disk`].
pub(super) async fn run<F, Fut>(name: &str, tree: &'static [&'static str], test: F) -> Fut::Output
where
    F: FnOnce(Instance) -> Fut,
    Fut: Future,
{
    if lore_base::test_util::stores_on_disk() {
        return run_on_disk(name, tree, test).await;
    }
    run_under(
        name,
        tree,
        LoreGlobalArgs {
            in_memory: 1,
            ..LoreGlobalArgs::default().set_offline()
        },
        test,
    )
    .await
}

/// [`run`] with the instance's stores on disk, in its `.lore` directory, for a test of a commit or a
/// push cut short, or of the checks for a cancel the stores' flush makes.
pub(super) async fn run_on_disk<F, Fut>(
    name: &str,
    tree: &'static [&'static str],
    test: F,
) -> Fut::Output
where
    F: FnOnce(Instance) -> Fut,
    Fut: Future,
{
    run_under(name, tree, LoreGlobalArgs::default().set_offline(), test).await
}

/// [`run`] under the global arguments `globals`.
async fn run_under<F, Fut>(
    name: &str,
    tree: &'static [&'static str],
    globals: LoreGlobalArgs,
    test: F,
) -> Fut::Output
where
    F: FnOnce(Instance) -> Fut,
    Fut: Future,
{
    test_store_create().await.expect("Failed to create stores");
    let execution = Arc::new(ExecutionContext::new_client(
        globals,
        EventDispatcher::no_dispatch(),
    ));
    execution.set_user_id("operator@example.com").await;
    let prefix = format!("{name}-");
    in_place(LORE_CONTEXT.scope(execution, async move {
        let tempdir = TempDir::new(&prefix);
        let path = tempdir.to_path_buf();
        let _release = ReleasedOnDrop(path.clone());
        let main = BranchId::from(uuid::Uuid::now_v7());
        let write_token = RepositoryWriteToken::acquire(&path).await;
        let repository = repository::create_local(
            &path,
            &write_token,
            RepositoryId::from(uuid::Uuid::now_v7()),
            main,
            branch::DEFAULT_DEFAULT_NAME.to_string(),
            repository::RepositoryConfig::default(),
            false,
        )
        .await
        .expect("Failed to create the repository");
        let instance = Instance {
            repository,
            write_token,
            path,
            main,
            _tempdir: tempdir,
        };
        for path in tree {
            write(&instance, path, path);
        }
        stage_and_commit(&instance, &instance.path, "First").await;
        test(instance).await
    }))
    .await
}

/// Releases the in-memory stores this process caches for the instance at its path
/// ([`repository::repository_release`]) when dropped, whether the test passed or failed.
struct ReleasedOnDrop(PathBuf);

impl Drop for ReleasedOnDrop {
    fn drop(&mut self) {
        repository::repository_release(&self.0);
    }
}

/// Writes `content` to the file at `path` in the working tree, creating its directory where a
/// first write fails.
pub(super) fn write(instance: &Instance, path: &str, content: &str) {
    let absolute = instance.path.join(path);
    if std::fs::write(&absolute, content).is_ok() {
        return;
    }
    std::fs::create_dir_all(absolute.parent().expect("A parent directory"))
        .expect("Failed to create the directory");
    std::fs::write(&absolute, content).expect("Failed to write the file");
}

/// How many files make a merge wide in these tests. [`write_wide`] sets it as the number of source
/// changes from which the instance's 3-way diffs walk the target unscoped, in place of
/// [`SOURCE_FILTER_THRESHOLD`](lore_revision::revision::SOURCE_FILTER_THRESHOLD), above the few
/// changes of a narrow merge. It is also more than a node block holds (`BLOCK_NODE_COUNT`, 512),
/// so the files a branch adds reach into the block a renumbering into a new block takes on another
/// branch, and a lookup by node ID there finds an unrelated file.
pub(super) const WIDE: usize = 600;

/// Writes `count` files below `Wide/`, 500 to a directory, each holding its index, and makes the
/// 3-way diffs of `instance` walk the target unscoped from [`WIDE`] source changes. A branch
/// committing [`WIDE`] of them changes at least as many paths as the threshold, so a 3-way diff of
/// it walks the target's changes unscoped, as one of a branch committing
/// [`SOURCE_FILTER_THRESHOLD`](lore_revision::revision::SOURCE_FILTER_THRESHOLD) files does.
pub(super) fn write_wide(instance: &Instance, count: usize) {
    lore_revision::revision::test_util::set_source_filter_threshold(instance.repository.id, WIDE);
    for index in 0..count {
        write(
            instance,
            &format!("Wide/{}/{index}.txt", index / 500),
            &index.to_string(),
        );
    }
}

/// Removes the file at `path` from the working tree.
pub(super) fn remove(instance: &Instance, path: &str) {
    std::fs::remove_file(instance.path.join(path)).expect("Failed to remove the file");
}

/// `path` in the working tree, as a command names it.
pub(super) fn named(instance: &Instance, path: &str) -> LoreArray<LoreString> {
    LoreArray::from_vec(vec![LoreString::from(instance.path.join(path).as_path())])
}

/// Each of `paths` in the working tree, as a command names them.
pub(super) fn named_all(instance: &Instance, paths: &[&str]) -> LoreArray<LoreString> {
    LoreArray::from_vec(
        paths
            .iter()
            .map(|path| LoreString::from(instance.path.join(path).as_path()))
            .collect(),
    )
}

/// Every file under `root` by its path, spelled as the file system holds it, with its content.
pub(super) fn working_tree(root: &Path) -> BTreeMap<String, Vec<u8>> {
    let mut files = BTreeMap::new();
    let mut pending = vec![(root.to_path_buf(), String::new())];
    while let Some((directory, prefix)) = pending.pop() {
        for entry in std::fs::read_dir(&directory).expect("Failed to list a directory") {
            let entry = entry.expect("Failed to read a directory entry");
            let name = entry.file_name().into_string().expect("A UTF-8 name");
            if prefix.is_empty() && name == repository::DOT_LORE {
                continue;
            }
            let path = format!("{prefix}{name}");
            if entry.file_type().expect("A file type").is_dir() {
                pending.push((entry.path(), format!("{path}/")));
            } else {
                files.insert(
                    path,
                    std::fs::read(entry.path()).expect("Failed to read a file"),
                );
            }
        }
    }
    files
}

/// `files` with `to` in place of `from` at the start of every path below or at `from`.
pub(super) fn renamed(
    files: &BTreeMap<String, Vec<u8>>,
    from: &str,
    to: &str,
) -> BTreeMap<String, Vec<u8>> {
    files
        .iter()
        .map(|(path, content)| {
            let path = match path.strip_prefix(from) {
                Some(rest) if rest.is_empty() || rest.starts_with('/') => format!("{to}{rest}"),
                _ => path.clone(),
            };
            (path, content.clone())
        })
        .collect()
}

/// `files` with `renames` made one after another, as [`renamed`] makes each.
pub(crate) fn renamed_all(
    files: &BTreeMap<String, Vec<u8>>,
    renames: &[(&str, &str)],
) -> BTreeMap<String, Vec<u8>> {
    renames
        .iter()
        .fold(files.clone(), |files, (from, to)| renamed(&files, from, to))
}

/// The edits of a branch renaming a directory only in case together with a move or a case-only
/// rename below it, or a move into it, and the renames that carry the tree it starts from to what
/// the branch holds.
pub(crate) type RenamingBelow = ([Edit; 2], [(&'static str, &'static str); 2]);

/// The [`RenamingBelow`]s of a tree holding `Dir/Sub/c.txt` and `Top.txt`, which the merge, sync
/// and FUSE merge tests start from.
pub(crate) const RENAMES_BELOW: [RenamingBelow; 3] = [
    (
        [
            Edit::Move("Dir", "dir"),
            Edit::Move("dir/Sub/c.txt", "dir/Sub/d.txt"),
        ],
        [("Dir", "dir"), ("dir/Sub/c.txt", "dir/Sub/d.txt")],
    ),
    (
        [
            Edit::Move("Dir/Sub", "Dir/sub"),
            Edit::Move("Top.txt", "Dir/sub/Top.txt"),
        ],
        [("Dir/Sub", "Dir/sub"), ("Top.txt", "Dir/sub/Top.txt")],
    ),
    (
        [Edit::Move("Dir", "dir"), Edit::Move("dir/Sub", "dir/sub")],
        [("Dir", "dir"), ("dir/Sub", "dir/sub")],
    ),
];

/// Stages `path` and everything below it, taking a name that differs from the tree's only in case
/// as a rename.
pub(super) async fn stage(instance: &Instance, path: &Path) {
    file::stage::stage(
        instance.repository.clone(),
        &instance.write_token,
        LoreArray::from_vec(vec![LoreString::from(path)]),
        StageOptions {
            case_change: StageCaseChange::Rename,
            scan: true,
            ..Default::default()
        },
    )
    .await
    .expect("Failed to stage");
}

/// Commits what is staged without forcing, answering the revision.
pub(super) async fn commit(instance: &Instance, message: &str) -> Result<Hash, CommitError> {
    commit::commit_boxed(
        instance.repository.clone(),
        &instance.write_token,
        CommitOptions::new(message.to_string()),
    )
    .await
}

/// [`stage`]s `path` and [`commit`]s it, answering the revision.
pub(super) async fn stage_and_commit(instance: &Instance, path: &Path, message: &str) -> Hash {
    stage(instance, path).await;
    commit(instance, message)
        .await
        .expect("The commit succeeds without --force")
}

/// An edit to the working tree.
#[derive(Clone, Copy, Debug)]
pub(crate) enum Edit {
    /// Renames the first path to the second.
    Move(&'static str, &'static str),
    /// Writes the content to the file at the path.
    Write(&'static str, &'static str),
    /// Deletes the file or the directory at the path.
    Delete(&'static str),
    /// Gives the file at the path the executable bit, or takes it away.
    #[cfg(unix)]
    Chmod(&'static str, bool),
    /// Gives the file at the path, once staged, the unmergeability decision the flags of
    /// [`NodeFileMode::UNMERGEABLE`] hold, in the staged revision: the working tree holds none.
    Unmergeable(&'static str, u16),
}

/// Moves the file or directory at `from` to `to` in the working tree and stages the move, as
/// `lore stage move` does.
pub(super) async fn stage_move(instance: &Instance, from: &str, to: &str) {
    let (from, to) = (instance.path.join(from), instance.path.join(to));
    std::fs::rename(&from, &to).expect("rename");
    file::stage::stage_move(
        instance.repository.clone(),
        &instance.write_token,
        from.to_string_lossy().into_owned(),
        to.to_string_lossy().into_owned(),
        StageOptions {
            case_change: StageCaseChange::Rename,
            scan: true,
            ..Default::default()
        },
    )
    .await
    .expect("Failed to stage the move");
}

/// Makes `edits` in the working tree, stages each move as one ([`stage_move`]), and commits them,
/// answering the revision.
pub(super) async fn commit_edits(instance: &Instance, edits: &[Edit], message: &str) -> Hash {
    for edit in edits {
        match *edit {
            Edit::Move(from, to) => stage_move(instance, from, to).await,
            Edit::Write(path, content) => write(instance, path, content),
            Edit::Delete(path) => {
                let absolute = instance.path.join(path);
                if absolute.is_dir() {
                    std::fs::remove_dir_all(absolute).expect("Failed to delete");
                } else {
                    std::fs::remove_file(absolute).expect("Failed to delete");
                }
            }
            #[cfg(unix)]
            Edit::Chmod(path, executable) => {
                use std::os::unix::fs::PermissionsExt;
                let mode = if executable { 0o755 } else { 0o644 };
                std::fs::set_permissions(
                    instance.path.join(path),
                    std::fs::Permissions::from_mode(mode),
                )
                .expect("Failed to change the mode");
            }
            Edit::Unmergeable(..) => {}
        }
    }
    stage(instance, &instance.path).await;
    for edit in edits {
        if let Edit::Unmergeable(path, flags) = *edit {
            crate::helper::stage_mode_bits(
                &instance.repository,
                &instance.write_token,
                path,
                NodeFileMode::UNMERGEABLE,
                flags,
            )
            .await;
        }
    }
    commit(instance, message)
        .await
        .expect("The commit succeeds without --force")
}

pub(super) async fn switch_to(instance: &Instance, branch: &str) {
    repository::branch_switch(
        instance.repository.clone(),
        &instance.write_token,
        branch.to_string(),
        BranchSwitchOptions {
            signature: None,
            local: true,
            reset: false,
            search_nearest: false,
            bare: false,
        },
    )
    .await
    .expect("Failed to switch branch");
}

pub(super) async fn create_branch(instance: &Instance, name: &str) {
    create_branch_on_instance(&instance.repository, name, None, "", false)
        .await
        .expect("Failed to create the branch");
}

pub(super) async fn current(instance: &Instance) -> Hash {
    lore_revision::instance::load_current_anchor_boxed(&instance.repository)
        .await
        .expect("Failed to load the current revision")
        .0
}

pub(super) async fn revision_state(instance: &Instance, revision: Hash) -> Arc<State> {
    State::deserialize(instance.repository.clone(), revision)
        .await
        .expect("Failed to read the revision")
}

/// The entries of the delta of `revision`, each its node, its action and its flags.
pub(super) async fn delta(instance: &Instance, revision: Hash) -> Vec<(u32, u16, u16)> {
    revision_state(instance, revision)
        .await
        .delta_block(instance.repository.clone())
        .await
        .expect("the delta")
        .as_type_slice::<NodeDelta>()
        .iter()
        .map(|entry| (entry.node, entry.action, entry.flags))
        .collect()
}

/// The node `revision` holds at `path`.
pub(super) async fn node_at(instance: &Instance, revision: Hash, path: &str) -> Node {
    let state = revision_state(instance, revision).await;
    let node = state
        .find_node_link(instance.repository.clone(), path)
        .await
        .expect("Failed to find the path")
        .node;
    state
        .node(instance.repository.clone(), node)
        .await
        .expect("Failed to read the node")
}

/// The ID of the node `revision` holds at `path`.
pub(super) async fn node_id_at(
    instance: &Instance,
    revision: Hash,
    path: &str,
) -> Result<NodeID, StateError> {
    revision_state(instance, revision)
        .await
        .find_node_link(instance.repository.clone(), path)
        .await
        .map(|link| link.node)
}

/// Merges branch `name` into the current one, answering whether the merge committed.
pub(super) async fn merge_branch(instance: &Instance, name: &str) -> bool {
    let before = current(instance).await;
    try_merge_branch(instance, name)
        .await
        .expect("Failed to merge");
    current(instance).await != before
}

/// Syncs the instance to `revision`, answering what the sync answers.
pub(super) async fn sync_to(instance: &Instance, revision: Hash) -> Result<(), SyncError> {
    sync::sync_boxed(
        instance.repository.clone(),
        &instance.write_token,
        SyncOptions {
            revision: Some(revision.to_string()),
            ..Default::default()
        },
    )
    .await
}

/// Merges branch `name` into the current one, answering what the merge answers.
pub(super) async fn try_merge_branch(instance: &Instance, name: &str) -> Result<Hash, MergeError> {
    start_merge(instance, name, false).await
}

/// Merges branch `name` into the current one, committing the merge unless `no_commit` asks to
/// leave it staged, and answers what the merge answers.
pub(super) async fn start_merge(
    instance: &Instance,
    name: &str,
    no_commit: bool,
) -> Result<Hash, MergeError> {
    let source = branch::resolve(instance.repository.clone(), name)
        .await
        .expect("Failed to resolve the branch to merge")
        .id;
    Box::pin(branch::merge::merge_start(
        instance.repository.clone(),
        &instance.write_token,
        source,
        branch::merge::MergeStartOptions {
            message: "Merge".to_string(),
            link_messages: std::collections::HashMap::new(),
            no_commit,
            scope: branch::merge::MergeScope::MainOnly,
            inherit_metadata: MetadataInherit::default(),
            metadata: Default::default(),
        },
    ))
    .await
}

/// The names `revision` stores along `path`, which is looked up ignoring case.
pub(super) async fn names_along(instance: &Instance, revision: Hash, path: &str) -> Vec<String> {
    let state = revision_state(instance, revision).await;
    let mut node: NodeID = state
        .find_node_link(instance.repository.clone(), path)
        .await
        .expect("Failed to find the path")
        .node;
    let mut names = Vec::new();
    while node != ROOT_NODE {
        names.push(
            state
                .node_name_clone(instance.repository.clone(), node)
                .await
                .expect("Failed to read a name"),
        );
        node = state
            .node(instance.repository.clone(), node)
            .await
            .expect("Failed to read a node")
            .parent;
    }
    names.reverse();
    names
}

/// Keeps `directory` out of the working tree: names it in the view and removes it from disk, as a
/// sync to the view does.
pub(super) fn exclude(instance: &mut Instance, directory: &str) {
    set_view(instance, &format!("/{directory}\n"));
    remove_directory(instance, directory);
}

/// Removes the directory at `path` from the working tree, with everything in it.
pub(super) fn remove_directory(instance: &Instance, path: &str) {
    std::fs::remove_dir_all(instance.path.join(path)).expect("Failed to remove the directory");
}

/// Gives the instance the view filter `view`, its lines, leaving the working tree as it is.
pub(super) fn set_view(instance: &mut Instance, view: &str) {
    let dot = instance.path.join(repository::DOT_LORE);
    std::fs::write(dot.join(repository::VIEW_FILTER), view).expect("Failed to write the view");
    let filter = repository::load_filter(&instance.path).expect("Failed to load the filter");
    instance.repository = Arc::new(instance.repository.to_filter_context(filter));
}

/// Cherry-picks `revision` onto the current branch and commits it with `message`, answering the
/// revision committed.
pub(super) async fn cherry_pick(instance: &Instance, revision: Hash, message: &str) -> Hash {
    try_cherry_pick(instance, revision, message)
        .await
        .expect("Failed to cherry-pick")
}

/// Cherry-picks `revision` onto the current branch and commits it with `message`, answering what
/// the cherry-pick answers.
pub(super) async fn try_cherry_pick(
    instance: &Instance,
    revision: Hash,
    message: &str,
) -> Result<Hash, MergeError> {
    lore_revision::revision::cherry_pick::cherry_pick_boxed(
        instance.repository.clone(),
        &instance.write_token,
        revision,
        lore_revision::revision::cherry_pick::CherryPickOptions {
            message: message.to_string(),
            no_commit: false,
            inherit_metadata: MetadataInherit::default(),
        },
    )
    .await
}

/// Reverts `reverted` and commits the revert, answering what the revert answers.
pub(super) async fn try_revert(instance: &Instance, reverted: Hash) -> Result<Hash, MergeError> {
    lore_revision::revision::revert::revert_boxed(
        instance.repository.clone(),
        &instance.write_token,
        reverted,
        lore_revision::revision::revert::RevertOptions {
            message: "Revert".to_string(),
            no_commit: false,
        },
    )
    .await
}

/// The revision and the node in it that the first-parent history of the file at `path` names, in
/// the tree of `revision`.
pub(super) async fn first_parent_history(
    instance: &Instance,
    revision: Hash,
    path: &str,
) -> (Hash, NodeID) {
    parent_history(instance, revision, path, 0).await
}

/// The revision and the node in it that the history of the file at `path` names on the line of
/// parent `parent`, 0 the first and 1 the second, in the tree of `revision`.
pub(super) async fn parent_history(
    instance: &Instance,
    revision: Hash,
    path: &str,
    parent: usize,
) -> (Hash, NodeID) {
    let state = revision_state(instance, revision).await;
    let node = state
        .find_node_link(instance.repository.clone(), path)
        .await
        .expect("Failed to find the file")
        .node;
    node_history(instance, &state, node, parent).await
}

/// The revision and the node in it that the history of node `node` of `state` names on the line
/// of parent `parent`, 0 the first and 1 the second.
pub(super) async fn node_history(
    instance: &Instance,
    state: &State,
    node: NodeID,
    parent: usize,
) -> (Hash, NodeID) {
    crate::helper::node_history(&instance.repository, state, node, parent).await
}

/// Runs `command` under the offline global arguments `flags` sets, as a command given those flags
/// runs.
pub(super) async fn with_flags<T>(
    flags: impl FnOnce(&mut LoreGlobalArgs),
    command: impl Future<Output = T>,
) -> T {
    let mut globals = LoreGlobalArgs::default().set_offline();
    flags(&mut globals);
    let execution = Arc::new(ExecutionContext::new_client(
        globals,
        EventDispatcher::no_dispatch(),
    ));
    execution.set_user_id("operator@example.com").await;
    LORE_CONTEXT.scope(execution, command).await
}
