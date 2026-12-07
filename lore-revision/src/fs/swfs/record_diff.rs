use std::sync::Arc;

use crate::filter::FilterMode;
use crate::filter::FilterStates;
use crate::fs::filesystem_provider::FilesystemDiffContext;
use crate::fs::swfs::modified_tree::ModifiedTree;
use crate::fs::swfs::paths::at_or_below;
use crate::node::ROOT_NODE;
use crate::state::ChangeSender;
use crate::state::ChangeStream;
use crate::state::FilesystemDiffStats;
use crate::state::NodeMapping;
use crate::state::StateError;
use crate::state::both_hold_directory;
use crate::state::collect_dirty_paths;
use crate::state::diff_paths;
use crate::state::emit;
use crate::state::os_diff::diff_os_filesystem;
use crate::util::path::RelativePath;
use crate::util::path::RelativePathBuf;

/// Whether `diff` is one the modified-file record can answer for.
///
/// A diff that leaves ignored paths out, as the record does, and that does not reach across a
/// layer, whose paths the states compared hold nothing of: one of the whole tree, which the record
/// covers, or one of a path of the instance's own repository, which the record answers for as it
/// does for the whole tree, for the paths below that one ([`changes_from_record`]). A diff of the
/// whole tree across a link is answered: the record holds what SWFS reports below a link as below any
/// directory, and each path is diffed through the link's pin in the states compared, which is the
/// pin the mount serves (ADR-00036). The links a dirty marker leads into are followed by the dirty
/// paths' walk. A diff that starts inside a link is not: its states are the link's.
pub fn answers(diff: &FilesystemDiffContext) -> bool {
    diff.layer_mounts.is_empty()
        && diff.filter_mode.contains(FilterMode::Ignore)
        && (covers_whole_tree(diff) || !diff.from.repository.is_link())
}

/// Whether `diff` is one of the whole tree.
fn covers_whole_tree(diff: &FilesystemDiffContext) -> bool {
    diff.filesystem_path.is_empty() && diff.from.node == ROOT_NODE
}

/// The changes of `diff`, found by diffing the paths `record` holds rather than walking the tree.
/// A diff of one path diffs the paths the record, and the state compared against, hold changed
/// below it, and nothing where they hold none at, below or above it, as nothing there differs. It
/// walks the path, as a diff of it does on any working tree, only where one is held at the path or
/// above it, such as a directory deleted or created there, which changes all the path holds.
///
/// A changed path is diffed alone, not from a directory above it, so a change costs no read of
/// what else those directories hold. The directories leading to it are diffed only where a tree
/// compared lacks them ([`with_missing_ancestors`]).
///
/// The operation rebuilt the record as it began where it was untrusted, and fails where it could
/// not, so the record holds every change up to the freeze. One a callback distrusts since is diffed
/// as it stands: what the callback could not record came after the freeze, which nothing the
/// operation reads holds, and the next operation rebuilds the record from SWFS's own list.
pub fn changes_from_record(
    record: Arc<ModifiedTree>,
    diff: FilesystemDiffContext,
) -> ChangeStream<FilesystemDiffStats> {
    ChangeStream::spawn(move |changes| diff_from_record(record, diff, changes))
}

async fn diff_from_record(
    record: Arc<ModifiedTree>,
    diff: FilesystemDiffContext,
    changes: ChangeSender,
) -> Result<FilesystemDiffStats, StateError> {
    // The record holds differences from its revision, which a scan measures the working tree
    // against directly or through the staged state built on it. A diff from another revision, such
    // as the one a forced sync measures the working tree against, differs wherever the two
    // revisions do, which the record does not hold, so it walks the tree.
    if !measured_from_record_base(&record, &diff).await {
        return diff_os_filesystem(diff, &changes).await;
    }
    let mut candidates = record.paths().await?;
    // What the state compared against holds dirty, such as a path `lore dirty` marked or an
    // earlier scan found changed, may since have been restored, which leaves nothing for the
    // record to hold. A scan settles those as well.
    collect_dirty_paths(
        diff.from.state.clone(),
        diff.from.repository.clone(),
        ROOT_NODE,
        RelativePathBuf::new(),
        &mut candidates,
    )
    .await?;
    let whole_tree = covers_whole_tree(&diff);
    if !whole_tree {
        // A change above the path, such as a directory deleted or created there, changes what
        // the path holds as one at or below it does.
        let path = &diff.filesystem_path;
        candidates.retain(|candidate| at_or_below(candidate, path) || at_or_below(path, candidate));
        if candidates.is_empty() {
            return Ok(FilesystemDiffStats::default());
        }
    }
    // A path at or below a link's mount path is diffed from the directory holding the link: the
    // walk crosses a link from there, keeping the links nested in it and reporting a link added
    // or removed, which a diff started inside the link or at its node does not. A scan whose
    // changes all lie outside the links reads nothing of their trees.
    let candidates: Vec<RelativePath> = with_missing_ancestors(candidates, &diff)
        .await?
        .into_iter()
        .map(|path| {
            match diff
                .link_mounts
                .iter()
                .find(|mount| at_or_below(&path, &mount.mount_path))
            {
                Some(mount) => mount.mount_path.parent_path(),
                None => path,
            }
        })
        .collect();
    let diff = if whole_tree {
        diff
    } else {
        // The link mounts of a diff of one path are spelled from the root, as its paths are
        // here, only where neither side crossed a link to reach the path.
        let path = &diff.filesystem_path;
        if diff.current.repository.is_link()
            || candidates
                .iter()
                .any(|candidate| at_or_below(path, candidate))
        {
            return diff_os_filesystem(diff, &changes).await;
        }
        whole_tree_of(diff)
    };
    let mut listed = diff_paths(diff, candidates);
    loop {
        let Some(change) = listed.next().await else {
            break;
        };
        emit(&changes, || change).await?;
    }
    listed.finish().await
}

/// The diff of the whole tree that `diff`, one of a path of the instance's own repository, is part
/// of, for diffing paths below that one alone ([`diff_paths`]).
fn whole_tree_of(diff: FilesystemDiffContext) -> FilesystemDiffContext {
    FilesystemDiffContext {
        from: NodeMapping::root(diff.from.repository, diff.from.state),
        current: NodeMapping::root(diff.current.repository, diff.current.state),
        filesystem_path: RelativePath::new(),
        states: FilterStates::ROOT,
        from_states: FilterStates::ROOT,
        named_path: None,
        ..diff
    }
}

/// `paths` and the directories leading to them that a tree `diff` compares lacks.
///
/// Such a directory can be missing from `paths` though it is changed:
/// - [`ModifiedTree::paths`] and [`collect_dirty_paths`] leave out a created directory that holds
///   a node, for the paths below it to stand for it.
/// - The record holds a directory only as the way to a change below it where SWFS reported that
///   change and not the directory's creation.
///
/// Naming each such directory has the diff report it added on every scan, not only on one that
/// finds it missing from the state it compares against. A directory both trees hold has nothing
/// to report of its own, and naming it would have the diff walk all it holds, as [`diff_paths`]
/// walks the outermost path named, so it and the directories above it are left out.
async fn with_missing_ancestors(
    mut paths: Vec<RelativePath>,
    diff: &FilesystemDiffContext,
) -> Result<Vec<RelativePath>, StateError> {
    let mut named: std::collections::HashSet<String> =
        paths.iter().map(|path| path.as_str().to_owned()).collect();
    let mut held = std::collections::HashSet::new();
    let mut ancestors = Vec::new();
    for path in &paths {
        let mut parent = path.parent_path();
        while !parent.is_empty()
            && !held.contains(parent.as_str())
            && !named.contains(parent.as_str())
        {
            if both_hold_directory(diff, &parent).await? {
                held.insert(parent.as_str().to_owned());
                break;
            }
            named.insert(parent.as_str().to_owned());
            let next = parent.parent_path();
            ancestors.push(parent);
            parent = next;
        }
    }
    paths.extend(ancestors);
    Ok(paths)
}

/// Whether `diff` measures the working tree from the revision the record holds the differences
/// from, or from the staged state built on it.
async fn measured_from_record_base(record: &ModifiedTree, diff: &FilesystemDiffContext) -> bool {
    let from = diff.from.state.revision();
    if from == record.revision().unwrap_or_default() {
        return true;
    }
    matches!(
        crate::instance::load_staged_revision(&diff.from.repository).await,
        Ok(Some(staged)) if staged == from
    )
}
