// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
use std::sync::Arc;

use futures::FutureExt;
use lore_base::lore_spawn;
use lore_error_set::prelude::*;
use lore_storage::ContentSource;

use crate::change;
use crate::change::NodeChange;
use crate::fs::filesystem_provider::FsError;
use crate::fs::filesystem_provider::InstanceReadOperation;
use crate::fs::filesystem_provider::InstanceWriteOperation;
use crate::fs::filesystem_provider::InstanceWriteOperationImpl;
use crate::immutable;
use crate::immutable::ImmutableError;
use crate::infer::infer_is_diffable;
use crate::node::Node;
use crate::node::NodeFlags;
use crate::repository::RepositoryContext;
use crate::repository::RepositoryWriteToken;
use crate::state::StateError;
use crate::util::path::RelativePath;

/// Merge two files given a common ancestor.
///
/// # Arguments
///
/// * `base` - A &str that holds the common ancestor of mine and theirs.
/// * `mine` - A &str that holds the mine / left / current version.
/// * `theirs` - A &str that holds the theirs / right / incoming version.
/// * `base_marker` - An optional &str that holds the text to mark the common ancestor version. Defaults to 'original'.
/// * `mine_marker` - An optional &str that holds the text to mark the mine / left / current version. Defaults to 'ours'.
/// * `theirs_marker` - An optional &str that holds the text to mark the theirs / right / incoming version. Defaults to 'theirs'.
///
/// # Return value
///
/// * `Ok(String)` if there was a successful merge.
/// * `Err(String)` if there were conflicts, with the conflicting regions marked with conflict markers.
///
pub fn merge3_text(
    base: &str,
    mine: &str,
    theirs: &str,
    base_marker: Option<&str>,
    mine_marker: Option<&str>,
    theirs_marker: Option<&str>,
) -> Result<String, String> {
    // `Git`, not diffy's `Diff3` default: `Diff3` glues the next marker onto a
    // final line that lacks a newline, which is unparsable.
    let merge_result = diffy::MergeOptions::new()
        .set_incomplete_hunk_style(diffy::IncompleteHunkStyle::Git)
        .merge(base, mine, theirs);
    let merge_conflicts = merge_result.is_err();
    let mut merge_output = match merge_result {
        Ok(str) | Err(str) => str,
    };

    if merge_conflicts {
        if let Some(str) = base_marker {
            merge_output = merge_output.replace("||||||| original", &format!("||||||| {str}"));
        }
        if let Some(str) = mine_marker {
            merge_output = merge_output.replace("<<<<<<< ours", &format!("<<<<<<< {str}"));
        }
        if let Some(str) = theirs_marker {
            merge_output = merge_output.replace(">>>>>>> theirs", &format!(">>>>>>> {str}"));
        }

        Err(merge_output)
    } else {
        Ok(merge_output)
    }
}

/// Whether a text merge should persist its output to disk.
///
/// `DryRun` computes the merge and reports conflicts without writing. `Write`
/// performs the same computation and then writes the merged result to the
/// `result` path; because writing is a repository mutation it carries a
/// borrowed [`RepositoryWriteToken`] as compile-time proof of authorization.
pub enum MergeTextMode<'a> {
    DryRun,
    Write(&'a RepositoryWriteToken),
}

/// Merges the three texts: whether they conflicted, and the merged text where `mode` asks for it
/// to be written.
///
/// A conflict yields text like any other merge, the conflicting regions carrying markers, so the
/// caller writes it either way. A side that is not valid UTF-8 is a conflict with nothing written,
/// so that the merge never replaces a byte it cannot read as text.
fn merge3_text_outcome(
    base: &[u8],
    mine: &[u8],
    theirs: &[u8],
    mode: &MergeTextMode<'_>,
) -> (bool, Option<String>) {
    let (Ok(base), Ok(mine), Ok(theirs)) = (
        std::str::from_utf8(base),
        std::str::from_utf8(mine),
        std::str::from_utf8(theirs),
    ) else {
        return (true, None);
    };

    let merged = merge3_text(base, mine, theirs, None, None, None);
    let conflicted = merged.is_err();
    let output = matches!(mode, MergeTextMode::Write(_)).then(|| match merged {
        Err(text) | Ok(text) => text,
    });
    (conflicted, output)
}

/// One side of a merge, as the task spawned to read it left it.
fn merge_side(
    read: Result<Result<bytes::Bytes, lore_storage::StorageError>, tokio::task::JoinError>,
) -> Result<bytes::Bytes, FsError> {
    read.map_err(std::io::Error::other)?
        .forward_any::<FsError>("Failed to read a side of the merge")
}

/// [`merge3_text`] over three files the operation names, writing the result at `result` where
/// `mode` asks for it.
///
/// The three are read at once: none of them waits on another, and a merge is as slow as the
/// slowest of them rather than the sum.
#[lore_macro::test_pub]
pub(crate) async fn merge3_text_in_operation(
    operation: &InstanceWriteOperationImpl,
    base: &RelativePath,
    mine: &RelativePath,
    theirs: &RelativePath,
    result: &RelativePath,
    mode: MergeTextMode<'_>,
) -> Result<bool, FsError> {
    let (base_source, mine_source, theirs_source) = tokio::try_join!(
        operation.content_source(base),
        operation.content_source(mine),
        operation.content_source(theirs)
    )
    .forward::<FsError>("naming the sides of the merge")?;

    let base_read = lore_spawn!(async move { base_source.read_all().await });
    let mine_read = lore_spawn!(async move { mine_source.read_all().await });
    let theirs_read = lore_spawn!(async move { theirs_source.read_all().await });

    let base_buffer = merge_side(base_read.await)?;
    let mine_buffer = merge_side(mine_read.await)?;
    let theirs_buffer = merge_side(theirs_read.await)?;

    let (conflicted, output) =
        merge3_text_outcome(&base_buffer, &mine_buffer, &theirs_buffer, &mode);
    if let Some(output) = output {
        operation
            .write_file(result, bytes::Bytes::from(output))
            .await?;
    }

    Ok(conflicted)
}

/// The rules [`merge_conflict_as_text`] merges a conflict by.
#[lore_macro::test_pub]
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum TextRules {
    /// The ones `branch diff --auto-resolve` has always reported a conflict resolved by: sides
    /// read lossily, the source's alone checked for being text.
    Lossy,
    /// For a merge that stores what it merges: every side text by its first bytes and UTF-8, so
    /// that the merge keeps every byte it writes.
    Exact,
}

/// A conflict [`merge_conflict_as_text`] merges: one file both sides changed, and the nodes of its
/// base, which may hold none, of the target and of the source.
pub(crate) struct TextConflict<'a> {
    pub(crate) source: &'a NodeChange,
    pub(crate) target: &'a NodeChange,
    rules: TextRules,
    base: Option<Node>,
    pub(crate) mine: Node,
    theirs: Node,
}

/// The conflict between the source's change `source` and the target's change `target` as one
/// [`merge_conflict_as_text`] merges by `rules`, or `None` where it is no such conflict.
pub(crate) async fn text_conflict<'a>(
    source: &'a NodeChange,
    target: &'a NodeChange,
    rules: TextRules,
) -> Result<Option<TextConflict<'a>>, StateError> {
    if source.path() != target.path() || change::merged_mode(source, target).is_none() {
        return Ok(None);
    }
    let base = async {
        if source.from.flags.contains(NodeFlags::File) {
            source.from.get_node().await.map(Some)
        } else {
            Ok(None)
        }
    };
    let (base, mine, theirs) = tokio::try_join!(base, target.to.get_node(), source.to.get_node())?;
    Ok(Some(TextConflict {
        source,
        target,
        rules,
        base,
        mine,
        theirs,
    }))
}

/// The text merge of `conflict` by its rules, `None` where it is left a conflict: a side of it is
/// over [`TEXT_MERGE_MAX_SIDE_SIZE`] or not text the rules merge, or the text conflicts.
///
/// Not an `async fn`, which would hold [`merge3_stored`]'s future beside its own state.
pub(crate) fn merge_conflict_as_text<'a>(
    conflict: &'a TextConflict<'_>,
) -> impl Future<Output = Result<Option<String>, ImmutableError>> + 'a {
    let repository = &conflict.target.to.mapping.repository;
    merge3_stored(
        conflict.base.as_ref().map(|base| (repository, base)),
        (repository, &conflict.mine),
        (repository, &conflict.theirs),
        conflict.rules,
    )
    .map(|merged| Ok(merged?.and_then(Result::ok)))
}

/// `node` holding `text`, stored in `repository` and left for the merge's push to send.
///
/// Not an `async fn`, which would hold the write's future beside its own state.
pub(crate) fn store_text(
    repository: &Arc<RepositoryContext>,
    mut node: Node,
    text: String,
) -> impl Future<Output = Result<Node, ImmutableError>> + use<> {
    node.size = text.len() as u64;
    immutable::write(
        repository.clone(),
        node.address.context,
        bytes::Bytes::from(text),
        immutable::write_options_from_repository(repository.clone()).no_remote_write(),
    )
    .map(move |address| {
        node.address = address?;
        Ok(node)
    })
}

/// Largest side of a three-way merge that [`merge3_stored`] merges. A file with a larger side is
/// left unmerged.
pub const TEXT_MERGE_MAX_SIDE_SIZE: u64 = 64 * 1024 * 1024;

/// A side of a three-way merge, a file with the repository whose store holds it.
#[lore_macro::test_pub]
pub(crate) type StoredSide<'a> = (&'a Arc<RepositoryContext>, &'a Node);

/// The text merge of three files by `rules`, with markers where the text conflicts, `None` where a
/// side is not text the rules merge.
///
/// Read from the stores and merged in memory. A side whose node has a `size` over
/// [`TEXT_MERGE_MAX_SIDE_SIZE`] is not merged, nor is a binary side, refused from its first bytes;
/// both before any side is read whole. A side whose node has a `size` of 0 is read as empty, and
/// one holding more than its node's `size` fails as [`Oversized`](lore_base::error::Oversized).
#[lore_macro::test_pub]
pub(crate) async fn merge3_stored(
    base: Option<StoredSide<'_>>,
    mine: StoredSide<'_>,
    theirs: StoredSide<'_>,
    rules: TextRules,
) -> Result<Option<Result<String, String>>, ImmutableError> {
    if [base, Some(mine), Some(theirs)]
        .into_iter()
        .flatten()
        .any(|(_, node)| node.size > TEXT_MERGE_MAX_SIDE_SIZE)
    {
        return Ok(None);
    }
    let exact = rules == TextRules::Exact;
    let content = |(repository, node): StoredSide<'_>| immutable::stored_content(repository, node);
    let base_content = base.filter(|(_, base)| exact && base.size > 0).map(content);
    let mine_content = exact.then(|| content(mine));
    let theirs_content = content(theirs);
    let diffable = tokio::try_join!(
        is_text(base_content.as_ref()),
        is_text(mine_content.as_ref()),
        infer_is_diffable(&theirs_content)
    )
    .internal("reading the first bytes of a file's merge")?;
    if diffable != (true, true, true) {
        return Ok(None);
    }

    let (base, mine, theirs) = tokio::try_join!(
        read_side(base),
        read_side(Some(mine)),
        read_side(Some(theirs))
    )?;
    Ok(merge_sides(&base, &mine, &theirs, rules))
}

/// Whether `side` is text by its first bytes, `true` where no side is checked.
async fn is_text(side: Option<&ContentSource<'static>>) -> std::io::Result<bool> {
    match side {
        Some(side) => infer_is_diffable(side).await,
        None => Ok(true),
    }
}

/// The merge of three sides by `rules`, with markers where the text conflicts, `None` where, by
/// [`TextRules::Exact`], a side is not UTF-8 text.
#[lore_macro::test_pub]
fn merge_sides(
    base: &[u8],
    mine: &[u8],
    theirs: &[u8],
    rules: TextRules,
) -> Option<Result<String, String>> {
    if rules == TextRules::Lossy {
        let [base, mine, theirs] = [base, mine, theirs].map(String::from_utf8_lossy);
        return Some(merge3_text(&base, &mine, &theirs, None, None, None));
    }
    let [base, mine, theirs] = [base, mine, theirs].map(|side| std::str::from_utf8(side).ok());
    Some(merge3_text(base?, mine?, theirs?, None, None, None))
}

/// The content of `side`, empty where there is none, refused as
/// [`Oversized`](lore_base::error::Oversized) past its node's `size`.
async fn read_side(side: Option<StoredSide<'_>>) -> Result<bytes::Bytes, ImmutableError> {
    let Some((repository, node)) = side.filter(|(_, node)| node.size > 0) else {
        return Ok(bytes::Bytes::new());
    };
    let options =
        immutable::read_options_from_repository(repository).with_max_content_size(node.size);
    immutable::read(repository.clone(), node.address, None, options).await
}
