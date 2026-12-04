// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
#![allow(clippy::disallowed_methods)] // The tests read the working tree directly.

//! `lore file unmergeable`: the decision each verb stages, what it leaves as it is, the paths it
//! refuses, and what `show` reports from each source.

use lore_base::runtime::LORE_CONTEXT;
use lore_base::types::Hash;
use lore_revision::change::FileAction;
use lore_revision::file;
use lore_revision::file::unmergeable::LoreUnmergeableDecision;
use lore_revision::file::unmergeable::LoreUnmergeableSource;
use lore_revision::file::unmergeable::UnmergeableError;
use lore_revision::interface::LoreString;
use lore_revision::metadata::Metadata;
use lore_revision::metadata::MetadataType;
use lore_revision::metadata::repository::UNMERGEABLE;
use lore_revision::node::Node;
use lore_revision::node::NodeFileMode;
use lore_revision::node::NodeFlags;
use lore_revision::repository;

use super::instance::Instance;
use super::instance::commit;
use super::instance::current;
use super::instance::exclude;
use super::instance::named;
use super::instance::node_at;
use super::instance::revision_state;
use super::instance::run;
use super::instance::set_view;
use super::instance::stage;
use super::instance::write;
use super::merge_deletions::delta_entries;
use crate::helper::forced_execution;

/// The files every fixture starts from, each holding its own path.
const TREE: [&str; 4] = ["art/a.psd", "docs/b.txt", "docs/sub/c.txt", "Top.txt"];

/// `paths` as a command names them, each below the instance's working tree.
fn paths(instance: &Instance, paths: &[&str]) -> Vec<LoreString> {
    paths
        .iter()
        .map(|path| LoreString::from(instance.path.join(path).as_path()))
        .collect()
}

/// What a call reports of a file: its path, whether it is unmergeable, and what decided it.
type Reported = (String, bool, LoreUnmergeableSource);

/// Gives the files `names` names `decision`, answering the call's outcome and each file reported
/// with the unmergeability the call leaves it with, sorted by path.
async fn decide_files(
    instance: &Instance,
    names: &[&str],
    decision: LoreUnmergeableDecision,
) -> (Result<(), UnmergeableError>, Vec<Reported>) {
    let mut reported = Vec::new();
    let outcome = file::unmergeable::set(
        instance.repository.clone(),
        &instance.write_token,
        &paths(instance, names),
        decision,
        true,
        |path, unmergeable, source| reported.push((path.to_owned(), unmergeable, source)),
    )
    .await;
    reported.sort_by(|lhs, rhs| lhs.0.cmp(&rhs.0));
    (outcome, reported)
}

/// [`decide_files`], answering the files reported where the call succeeds.
async fn set(
    instance: &Instance,
    names: &[&str],
    decision: LoreUnmergeableDecision,
) -> Result<Vec<Reported>, UnmergeableError> {
    let (outcome, reported) = decide_files(instance, names, decision).await;
    outcome.map(|()| reported)
}

/// [`set`], forced, as `--force` forces a command.
async fn set_forced(
    instance: &Instance,
    names: &[&str],
    decision: LoreUnmergeableDecision,
) -> Result<Vec<Reported>, UnmergeableError> {
    LORE_CONTEXT
        .scope(forced_execution(), set(instance, names, decision))
        .await
}

/// What `show` reports for the files `names` names, sorted by path.
async fn show(instance: &Instance, names: &[&str]) -> Vec<(String, bool, LoreUnmergeableSource)> {
    let mut reported = Vec::new();
    file::unmergeable::show(
        instance.repository.clone(),
        &paths(instance, names),
        true,
        |path, unmergeable, source| reported.push((path.to_owned(), unmergeable, source)),
    )
    .await
    .expect("Failed to show the files");
    reported.sort_by(|lhs, rhs| lhs.0.cmp(&rhs.0));
    reported
}

/// The staged revision, `None` where nothing is staged.
async fn staged(instance: &Instance) -> Option<Hash> {
    lore_revision::instance::load_staged_revision(&instance.repository)
        .await
        .expect("Failed to read the staged anchor")
}

/// The node the staged revision holds at `path`.
async fn staged_node(instance: &Instance, path: &str) -> Node {
    let revision = staged(instance).await.expect("A staged revision");
    node_at(instance, revision, path).await
}

/// The flags of [`NodeFileMode::UNMERGEABLE`] `node`'s mode holds.
fn decision_bits(node: &Node) -> u16 {
    node.mode & NodeFileMode::UNMERGEABLE
}

/// Whether `node` is staged as modified and nothing else.
fn staged_as_modified(node: &Node) -> bool {
    node.flags & NodeFlags::StagedBits.bits() == NodeFlags::StagedModify.bits()
}

/// Gives the repository metadata holding `value`, of `kind`, under `key` alone, in the local
/// store.
async fn store_metadata(instance: &Instance, key: &str, value: &[u8], kind: MetadataType) {
    let mut metadata = Metadata::new();
    metadata
        .set(key.as_bytes(), value, kind)
        .expect("Failed to set the list");
    let hash = metadata
        .serialize(instance.repository.clone())
        .await
        .expect("Failed to store the metadata");
    repository::metadata_store_hash(instance.repository.clone(), hash)
        .await
        .expect("Failed to store the metadata hash");
}

/// Each verb stages its decision's flags in the file's mode, staged as a modify, the file's content
/// and every other bit of its mode as they were, and reports the state it leaves: the file's own
/// decision, or for auto the extension list, which can't be read where no metadata is stored. The
/// next verb replaces the decision.
#[tokio::test(flavor = "multi_thread")]
async fn each_verb_stages_its_decision() {
    run(
        "each_verb_stages_its_decision",
        &TREE,
        |instance| async move {
            let committed = node_at(&instance, current(&instance).await, "Top.txt").await;
            for (decision, bits, unmergeable, source) in [
                (
                    LoreUnmergeableDecision::Unmergeable,
                    NodeFileMode::UNMERGEABLE,
                    true,
                    LoreUnmergeableSource::File,
                ),
                (
                    LoreUnmergeableDecision::Mergeable,
                    NodeFileMode::UnmergeableSet.bits(),
                    false,
                    LoreUnmergeableSource::File,
                ),
                (
                    LoreUnmergeableDecision::Auto,
                    0,
                    false,
                    LoreUnmergeableSource::ListUnavailable,
                ),
            ] {
                assert_eq!(
                    set(&instance, &["Top.txt"], decision).await.unwrap(),
                    vec![("Top.txt".to_owned(), unmergeable, source)],
                    "{decision:?}"
                );
                let node = staged_node(&instance, "Top.txt").await;
                assert_eq!(decision_bits(&node), bits, "{decision:?}");
                assert_eq!(
                    node.mode & !NodeFileMode::UNMERGEABLE,
                    committed.mode,
                    "{decision:?}"
                );
                assert!(staged_as_modified(&node), "{decision:?}");
                assert_eq!(
                    (node.address, node.size),
                    (committed.address, committed.size),
                    "{decision:?}"
                );
            }
        },
    )
    .await;
}

/// Auto reports, for each file it leaves to the repository's extension list, the state the list
/// decides: unmergeable by the list where an entry matches, and by neither where none does.
#[tokio::test(flavor = "multi_thread")]
async fn auto_reports_what_the_extension_list_decides() {
    run(
        "auto_reports_what_the_extension_list_decides",
        &TREE,
        |instance| async move {
            store_metadata(&instance, UNMERGEABLE, b"psd", MetadataType::String).await;
            set(
                &instance,
                &["art/a.psd", "Top.txt"],
                LoreUnmergeableDecision::Unmergeable,
            )
            .await
            .unwrap();
            assert_eq!(
                set(
                    &instance,
                    &["art/a.psd", "Top.txt"],
                    LoreUnmergeableDecision::Auto
                )
                .await
                .unwrap(),
                vec![
                    ("Top.txt".to_owned(), false, LoreUnmergeableSource::Neither),
                    (
                        "art/a.psd".to_owned(),
                        true,
                        LoreUnmergeableSource::ExtensionList
                    ),
                ]
            );
        },
    )
    .await;
}

/// A file whose decision already is the one asked for is left as it is, and a call that changes
/// nothing stages nothing.
#[tokio::test(flavor = "multi_thread")]
async fn a_decision_already_held_is_left_as_it_is() {
    run(
        "a_decision_already_held_is_left_as_it_is",
        &TREE,
        |instance| async move {
            assert_eq!(
                set(&instance, &["Top.txt"], LoreUnmergeableDecision::Auto)
                    .await
                    .unwrap(),
                vec![(
                    "Top.txt".to_owned(),
                    false,
                    LoreUnmergeableSource::ListUnavailable
                )]
            );
            assert_eq!(staged(&instance).await, None, "nothing may be staged");

            set(&instance, &["Top.txt"], LoreUnmergeableDecision::Mergeable)
                .await
                .unwrap();
            let before = staged(&instance).await;
            assert_eq!(
                set(&instance, &["Top.txt"], LoreUnmergeableDecision::Mergeable)
                    .await
                    .unwrap(),
                vec![("Top.txt".to_owned(), false, LoreUnmergeableSource::File)]
            );
            assert_eq!(staged(&instance).await, before, "the staged revision stays");
        },
    )
    .await;
}

/// A directory stands for every file below it, marked dirty or not, each reported.
#[tokio::test(flavor = "multi_thread")]
async fn a_directory_stands_for_every_file_below_it() {
    run(
        "a_directory_stands_for_every_file_below_it",
        &TREE,
        |instance| async move {
            assert_eq!(
                set(&instance, &["docs"], LoreUnmergeableDecision::Unmergeable)
                    .await
                    .unwrap(),
                vec![
                    ("docs/b.txt".to_owned(), true, LoreUnmergeableSource::File),
                    (
                        "docs/sub/c.txt".to_owned(),
                        true,
                        LoreUnmergeableSource::File
                    )
                ]
            );
            for path in ["docs/b.txt", "docs/sub/c.txt"] {
                assert_eq!(
                    decision_bits(&staged_node(&instance, path).await),
                    NodeFileMode::UNMERGEABLE,
                    "{path}"
                );
            }
            for path in ["Top.txt", "art/a.psd"] {
                assert_eq!(decision_bits(&staged_node(&instance, path).await), 0);
            }
            assert_eq!(
                set(&instance, &[""], LoreUnmergeableDecision::Unmergeable)
                    .await
                    .unwrap()
                    .len(),
                TREE.len(),
                "the root stands for the whole tree"
            );
        },
    )
    .await;
}

/// A path names a file or directory whatever the case of its letters, and each file is reported as
/// the staged revision spells it, by `set` and by `show`.
#[tokio::test(flavor = "multi_thread")]
async fn a_file_is_reported_as_the_tree_spells_it() {
    run(
        "a_file_is_reported_as_the_tree_spells_it",
        &TREE,
        |instance| async move {
            assert_eq!(
                set(
                    &instance,
                    &["DOCS/B.TXT"],
                    LoreUnmergeableDecision::Unmergeable
                )
                .await
                .unwrap(),
                vec![("docs/b.txt".to_owned(), true, LoreUnmergeableSource::File)]
            );
            assert_eq!(
                set(
                    &instance,
                    &["Docs/SUB"],
                    LoreUnmergeableDecision::Unmergeable
                )
                .await
                .unwrap(),
                vec![(
                    "docs/sub/c.txt".to_owned(),
                    true,
                    LoreUnmergeableSource::File
                )]
            );
            assert_eq!(
                show(&instance, &["DOCS"]).await,
                vec![
                    ("docs/b.txt".to_owned(), true, LoreUnmergeableSource::File),
                    (
                        "docs/sub/c.txt".to_owned(),
                        true,
                        LoreUnmergeableSource::File
                    ),
                ]
            );
        },
    )
    .await;
}

/// A file named itself and through its directory in one call is reported for each path, with the
/// state the call leaves.
#[tokio::test(flavor = "multi_thread")]
async fn a_file_named_twice_is_reported_for_each_path() {
    run(
        "a_file_named_twice_is_reported_for_each_path",
        &TREE,
        |instance| async move {
            assert_eq!(
                set(
                    &instance,
                    &["docs", "docs/b.txt"],
                    LoreUnmergeableDecision::Unmergeable
                )
                .await
                .unwrap(),
                vec![
                    ("docs/b.txt".to_owned(), true, LoreUnmergeableSource::File),
                    ("docs/b.txt".to_owned(), true, LoreUnmergeableSource::File),
                    (
                        "docs/sub/c.txt".to_owned(),
                        true,
                        LoreUnmergeableSource::File
                    )
                ]
            );
        },
    )
    .await;
}

/// A new directory marked dirty as added, which the tree doesn't track, stands for the tracked file
/// moved into it, named itself or walked from the root, and the commit records the file's decision.
#[tokio::test(flavor = "multi_thread")]
async fn a_new_directory_stands_for_the_file_moved_into_it() {
    run(
        "a_new_directory_stands_for_the_file_moved_into_it",
        &TREE,
        |instance| async move {
            let (from, to) = (
                instance.path.join("Top.txt"),
                instance.path.join("new/Top.txt"),
            );
            std::fs::create_dir_all(instance.path.join("new")).expect("create");
            file::dirty::dirty(instance.repository.clone(), named(&instance, "new"))
                .await
                .expect("Failed to mark the directory dirty");
            std::fs::rename(&from, &to).expect("rename");
            file::dirty::dirty_move(
                instance.repository.clone(),
                from.to_string_lossy().into_owned(),
                to.to_string_lossy().into_owned(),
            )
            .await
            .expect("Failed to mark the move dirty");

            assert_eq!(
                set(&instance, &["new"], LoreUnmergeableDecision::Unmergeable)
                    .await
                    .unwrap(),
                vec![("new/Top.txt".to_owned(), true, LoreUnmergeableSource::File)]
            );
            assert!(
                set(&instance, &[""], LoreUnmergeableDecision::Mergeable)
                    .await
                    .unwrap()
                    .contains(&("new/Top.txt".to_owned(), false, LoreUnmergeableSource::File)),
                "the root stands for the file moved into the new directory"
            );

            commit(&instance, "Decide").await.expect("Failed to commit");
            let decided = node_at(&instance, current(&instance).await, "new/Top.txt").await;
            assert_eq!(decision_bits(&decided), NodeFileMode::UnmergeableSet.bits());
        },
    )
    .await;
}

/// A path outside the repository, one the staged revision doesn't hold, a deleted file and an
/// untracked one are each refused with invalid arguments, and nothing is reported or staged, even
/// for the paths beside them that the staged revision holds. A directory passes a deleted and an
/// untracked file below it by.
#[tokio::test(flavor = "multi_thread")]
async fn a_path_the_staged_revision_lacks_is_refused() {
    run(
        "a_path_the_staged_revision_lacks_is_refused",
        &TREE,
        |instance| async move {
            std::fs::remove_file(instance.path.join("docs/b.txt")).expect("remove");
            file::dirty::dirty(instance.repository.clone(), named(&instance, "docs/b.txt"))
                .await
                .expect("Failed to mark the deletion dirty");
            for added in ["new.txt", "docs/new.txt"] {
                write(&instance, added, "new");
                file::dirty::dirty(instance.repository.clone(), named(&instance, added))
                    .await
                    .expect("Failed to mark the addition dirty");
            }
            let outside = instance
                .path
                .parent()
                .expect("A parent")
                .join("outside.txt");
            for refused in [
                "missing.txt",
                "docs/missing",
                "docs/b.txt",
                "new.txt",
                outside.to_str().expect("A UTF-8 path"),
            ] {
                let (result, reported) = decide_files(
                    &instance,
                    &["Top.txt", refused],
                    LoreUnmergeableDecision::Unmergeable,
                )
                .await;
                assert!(
                    matches!(result, Err(UnmergeableError::InvalidArguments(_))),
                    "{refused}: {result:?}"
                );
                assert_eq!(reported, vec![], "{refused}: nothing may be reported");
            }
            assert_eq!(
                set(&instance, &["docs"], LoreUnmergeableDecision::Unmergeable)
                    .await
                    .unwrap(),
                vec![(
                    "docs/sub/c.txt".to_owned(),
                    true,
                    LoreUnmergeableSource::File
                )],
                "a directory passes the deleted and the untracked file by"
            );
            assert_eq!(
                decision_bits(&staged_node(&instance, "Top.txt").await),
                0,
                "nothing refused may be staged"
            );
            assert!(
                !staged_node(&instance, "docs/new.txt").await.is_staged(),
                "an untracked file passed by stays unstaged"
            );
        },
    )
    .await;
}

/// The decision commits with the content the working tree holds then: an edit staged before keeps
/// its staged content until committing, an edit not staged stays unstaged and goes into the commit,
/// and a file left as it is stays unstaged.
#[tokio::test(flavor = "multi_thread")]
async fn the_decision_commits_with_the_working_tree_content() {
    run(
        "the_decision_commits_with_the_working_tree_content",
        &TREE,
        |instance| async move {
            write(&instance, "docs/b.txt", "edited and staged");
            file::stage::stage(
                instance.repository.clone(),
                &instance.write_token,
                named(&instance, "docs/b.txt"),
                Default::default(),
            )
            .await
            .expect("Failed to stage the edit");
            let staged_edit = staged_node(&instance, "docs/b.txt").await;
            write(&instance, "Top.txt", "edited, not staged");
            write(&instance, "art/a.psd", "edited, not staged");
            for path in ["Top.txt", "art/a.psd"] {
                file::dirty::dirty(instance.repository.clone(), named(&instance, path))
                    .await
                    .expect("Failed to mark the edit dirty");
            }

            set(
                &instance,
                &["docs/b.txt", "Top.txt"],
                LoreUnmergeableDecision::Unmergeable,
            )
            .await
            .unwrap();
            let decided = staged_node(&instance, "docs/b.txt").await;
            assert_eq!(
                (decided.address, decided.size),
                (staged_edit.address, staged_edit.size),
                "the staged content stays"
            );
            let committed = node_at(&instance, current(&instance).await, "Top.txt").await;
            let decided = staged_node(&instance, "Top.txt").await;
            assert_eq!(
                (decided.address, decided.size),
                (committed.address, committed.size),
                "an edit not staged stays unstaged"
            );
            assert!(
                !staged_node(&instance, "art/a.psd").await.is_staged(),
                "a file not named stays unstaged"
            );

            commit(&instance, "Decide").await.expect("Failed to commit");
            let revision = current(&instance).await;
            for (path, content) in [
                ("docs/b.txt", "edited and staged"),
                ("Top.txt", "edited, not staged"),
            ] {
                let node = node_at(&instance, revision, path).await;
                assert_eq!(decision_bits(&node), NodeFileMode::UNMERGEABLE, "{path}");
                assert_eq!(node.size, content.len() as u64, "{path}");
            }
            let left = node_at(&instance, revision, "art/a.psd").await;
            assert_eq!(
                left.size,
                "art/a.psd".len() as u64,
                "unstaged edits stay out"
            );
        },
    )
    .await;
}

/// A decision committed alone is a modify of the file in the revision's delta, which file history
/// reads, and only the file whose decision changed is in it.
#[tokio::test(flavor = "multi_thread")]
async fn a_decision_alone_commits_into_the_delta() {
    run(
        "a_decision_alone_commits_into_the_delta",
        &TREE,
        |instance| async move {
            set(&instance, &["docs"], LoreUnmergeableDecision::Mergeable)
                .await
                .unwrap();
            set(&instance, &["Top.txt"], LoreUnmergeableDecision::Auto)
                .await
                .unwrap();
            commit(&instance, "Decide").await.expect("Failed to commit");
            let mut files: Vec<(u16, String)> = delta_entries(&instance, current(&instance).await)
                .await
                .into_iter()
                .filter(|(_, _, _, is_file)| *is_file)
                .map(|(action, path, _, _)| (action, path))
                .collect();
            files.sort();
            assert_eq!(
                files,
                vec![
                    (FileAction::Keep as u16, "docs/b.txt".to_owned()),
                    (FileAction::Keep as u16, "docs/sub/c.txt".to_owned()),
                ]
            );
        },
    )
    .await;
}

/// `show` reports a file's own decision from its staged node, a file left on auto by the extension
/// list where an entry matches and by neither where none does, the metadata holds no list or the
/// list isn't text, which reads as an empty list, and a file left on auto as
/// [`LoreUnmergeableSource::ListUnavailable`] where there is no metadata to read the list from, a
/// file with a decision of its own still reported by it.
#[tokio::test(flavor = "multi_thread")]
async fn show_reports_each_source() {
    run("show_reports_each_source", &TREE, |instance| async move {
        set(
            &instance,
            &["Top.txt"],
            LoreUnmergeableDecision::Unmergeable,
        )
        .await
        .unwrap();
        set(
            &instance,
            &["docs/b.txt"],
            LoreUnmergeableDecision::Mergeable,
        )
        .await
        .unwrap();
        let expected = |a: (bool, LoreUnmergeableSource), c: LoreUnmergeableSource| {
            vec![
                ("Top.txt".to_owned(), true, LoreUnmergeableSource::File),
                ("art/a.psd".to_owned(), a.0, a.1),
                ("docs/b.txt".to_owned(), false, LoreUnmergeableSource::File),
                ("docs/sub/c.txt".to_owned(), false, c),
            ]
        };

        let unavailable = expected(
            (false, LoreUnmergeableSource::ListUnavailable),
            LoreUnmergeableSource::ListUnavailable,
        );
        assert_eq!(
            show(&instance, &[""]).await,
            unavailable,
            "with no metadata to read the list from"
        );

        store_metadata(&instance, "description", b"no list", MetadataType::String).await;
        assert_eq!(
            show(&instance, &[""]).await,
            expected(
                (false, LoreUnmergeableSource::Neither),
                LoreUnmergeableSource::Neither
            ),
            "with metadata holding no list"
        );

        store_metadata(
            &instance,
            UNMERGEABLE,
            b" .PSD , uasset",
            MetadataType::String,
        )
        .await;
        assert_eq!(
            show(&instance, &[""]).await,
            expected(
                (true, LoreUnmergeableSource::ExtensionList),
                LoreUnmergeableSource::Neither
            ),
            "with a list"
        );

        store_metadata(
            &instance,
            UNMERGEABLE,
            &7u64.to_le_bytes(),
            MetadataType::Numeric,
        )
        .await;
        assert_eq!(
            show(&instance, &[""]).await,
            expected(
                (false, LoreUnmergeableSource::Neither),
                LoreUnmergeableSource::Neither
            ),
            "with a list that isn't text"
        );
    })
    .await;
}

/// A file staged as added or moved stays staged so with its decision, and a file marked dirty as
/// moved and not staged is staged as moved and modified, as an edit of it is staged.
#[tokio::test(flavor = "multi_thread")]
async fn a_decision_keeps_the_staged_action_an_edit_keeps() {
    run(
        "a_decision_keeps_the_staged_action_an_edit_keeps",
        &TREE,
        |instance| async move {
            write(&instance, "new.txt", "new");
            file::stage::stage(
                instance.repository.clone(),
                &instance.write_token,
                named(&instance, "new.txt"),
                Default::default(),
            )
            .await
            .expect("Failed to stage the addition");
            let (from, to) = (
                instance.path.join("Top.txt"),
                instance.path.join("Moved.txt"),
            );
            std::fs::rename(&from, &to).expect("rename");
            file::stage::stage_move(
                instance.repository.clone(),
                &instance.write_token,
                from.to_string_lossy().into_owned(),
                to.to_string_lossy().into_owned(),
                Default::default(),
            )
            .await
            .expect("Failed to stage the move");
            let (from, to) = (
                instance.path.join("art/a.psd"),
                instance.path.join("art/b.psd"),
            );
            std::fs::rename(&from, &to).expect("rename");
            file::dirty::dirty_move(
                instance.repository.clone(),
                from.to_string_lossy().into_owned(),
                to.to_string_lossy().into_owned(),
            )
            .await
            .expect("Failed to mark the move dirty");

            set(
                &instance,
                &["new.txt", "Moved.txt", "art/b.psd"],
                LoreUnmergeableDecision::Unmergeable,
            )
            .await
            .unwrap();
            for (path, action) in [
                ("new.txt", NodeFlags::StagedAdd),
                ("Moved.txt", NodeFlags::StagedMove),
                ("art/b.psd", NodeFlags::StagedMove | NodeFlags::StagedModify),
            ] {
                let node = staged_node(&instance, path).await;
                assert_eq!(decision_bits(&node), NodeFileMode::UNMERGEABLE, "{path}");
                assert_eq!(
                    node.flags & NodeFlags::StagedBits.bits(),
                    action.bits(),
                    "{path}"
                );
            }
        },
    )
    .await;
}

/// A file below a directory marked dirty as moved takes its decision with the directory's move
/// staged whole, which the commit records with the decision.
#[tokio::test(flavor = "multi_thread")]
async fn a_decision_below_a_directory_marked_dirty_as_moved_stages_the_move() {
    run(
        "a_decision_below_a_directory_marked_dirty_as_moved_stages_the_move",
        &TREE,
        |instance| async move {
            let (from, to) = (instance.path.join("docs"), instance.path.join("papers"));
            std::fs::rename(&from, &to).expect("rename");
            file::dirty::dirty_move(
                instance.repository.clone(),
                from.to_string_lossy().into_owned(),
                to.to_string_lossy().into_owned(),
            )
            .await
            .expect("Failed to mark the move dirty");

            set(
                &instance,
                &["papers/b.txt"],
                LoreUnmergeableDecision::Unmergeable,
            )
            .await
            .unwrap();
            for path in ["papers", "papers/sub/c.txt"] {
                assert!(
                    staged_node(&instance, path).await.is_staged_move(),
                    "{path}"
                );
            }

            commit(&instance, "Decide").await.expect("Failed to commit");
            let revision = current(&instance).await;
            let decided = node_at(&instance, revision, "papers/b.txt").await;
            assert_eq!(decision_bits(&decided), NodeFileMode::UNMERGEABLE);
            let moved = node_at(&instance, revision, "papers/sub/c.txt").await;
            assert_eq!(decision_bits(&moved), 0);
        },
    )
    .await;
}

/// A decision given and taken back before committing leaves the file out of the revision's delta.
#[tokio::test(flavor = "multi_thread")]
async fn a_decision_taken_back_before_committing_records_nothing() {
    run(
        "a_decision_taken_back_before_committing_records_nothing",
        &TREE,
        |instance| async move {
            set(
                &instance,
                &["Top.txt"],
                LoreUnmergeableDecision::Unmergeable,
            )
            .await
            .unwrap();
            set(
                &instance,
                &["docs/b.txt"],
                LoreUnmergeableDecision::Mergeable,
            )
            .await
            .unwrap();
            set(&instance, &["Top.txt"], LoreUnmergeableDecision::Auto)
                .await
                .unwrap();
            commit(&instance, "Decide").await.expect("Failed to commit");
            let files: Vec<String> = delta_entries(&instance, current(&instance).await)
                .await
                .into_iter()
                .filter(|(_, _, _, is_file)| *is_file)
                .map(|(_, path, _, _)| path)
                .collect();
            assert_eq!(files, vec!["docs/b.txt".to_owned()]);
        },
    )
    .await;
}

/// An unstage of a file takes its decision back with its stage, so the commit leaves the file as it
/// was, while the decision staged beside it commits.
#[tokio::test(flavor = "multi_thread")]
async fn an_unstage_takes_a_decision_back() {
    run(
        "an_unstage_takes_a_decision_back",
        &TREE,
        |instance| async move {
            set(
                &instance,
                &["Top.txt", "docs/b.txt"],
                LoreUnmergeableDecision::Unmergeable,
            )
            .await
            .unwrap();
            file::unstage::unstage(
                instance.repository.clone(),
                &instance.write_token,
                named(&instance, "Top.txt"),
                Default::default(),
            )
            .await
            .expect("Failed to unstage");
            let unstaged = staged_node(&instance, "Top.txt").await;
            assert!(!unstaged.is_staged());
            assert_eq!(decision_bits(&unstaged), 0);

            commit(&instance, "Decide").await.expect("Failed to commit");
            let revision = current(&instance).await;
            assert_eq!(
                decision_bits(&node_at(&instance, revision, "Top.txt").await),
                0
            );
            assert_eq!(
                decision_bits(&node_at(&instance, revision, "docs/b.txt").await),
                NodeFileMode::UNMERGEABLE
            );
        },
    )
    .await;
}

/// Without force, a call passes by the files the view leaves out below a directory it keeps in
/// part, and refuses a path the view leaves out, in whatever case the path is spelled, while
/// `show` reports every file. A forced call reaches those files, and a forced unstage takes the
/// decision back.
#[tokio::test(flavor = "multi_thread")]
async fn only_a_forced_call_reaches_past_the_view() {
    run(
        "only_a_forced_call_reaches_past_the_view",
        &TREE,
        |mut instance| async move {
            exclude(&mut instance, "docs/sub");
            assert_eq!(
                set(&instance, &["docs"], LoreUnmergeableDecision::Unmergeable)
                    .await
                    .unwrap(),
                vec![("docs/b.txt".to_owned(), true, LoreUnmergeableSource::File)]
            );
            for refused in ["docs/sub", "docs/sub/c.txt", "DOCS/SUB", "Docs/Sub/C.TXT"] {
                let (result, reported) =
                    decide_files(&instance, &[refused], LoreUnmergeableDecision::Unmergeable).await;
                assert!(
                    matches!(result, Err(UnmergeableError::InvalidArguments(_))),
                    "{refused}: {result:?}"
                );
                assert_eq!(reported, vec![], "{refused}: nothing may be reported");
            }
            assert_eq!(
                decision_bits(&staged_node(&instance, "docs/sub/c.txt").await),
                0
            );
            assert_eq!(
                show(&instance, &["docs"])
                    .await
                    .into_iter()
                    .map(|(path, _, _)| path)
                    .collect::<Vec<_>>(),
                vec!["docs/b.txt".to_owned(), "docs/sub/c.txt".to_owned()]
            );

            assert_eq!(
                set_forced(
                    &instance,
                    &["docs/sub"],
                    LoreUnmergeableDecision::Unmergeable
                )
                .await
                .unwrap(),
                vec![(
                    "docs/sub/c.txt".to_owned(),
                    true,
                    LoreUnmergeableSource::File
                )]
            );
            LORE_CONTEXT
                .scope(
                    forced_execution(),
                    file::unstage::unstage(
                        instance.repository.clone(),
                        &instance.write_token,
                        named(&instance, "docs/sub/c.txt"),
                        Default::default(),
                    ),
                )
                .await
                .expect("Failed to unstage");
            assert_eq!(
                decision_bits(&staged_node(&instance, "docs/sub/c.txt").await),
                0
            );
        },
    )
    .await;
}

/// A file the view keeps out of the working tree commits its decision with the content its node
/// holds, rather than as deleted, while a file the view keeps commits what the working tree holds,
/// an edit or a deletion.
#[tokio::test(flavor = "multi_thread")]
async fn a_decision_out_of_view_commits_the_content_the_node_holds() {
    run(
        "a_decision_out_of_view_commits_the_content_the_node_holds",
        &TREE,
        |mut instance| async move {
            exclude(&mut instance, "art");
            let committed = node_at(&instance, current(&instance).await, "art/a.psd").await;
            write(&instance, "Top.txt", "edited");
            std::fs::remove_file(instance.path.join("docs/b.txt")).expect("remove");

            set_forced(&instance, &[""], LoreUnmergeableDecision::Unmergeable)
                .await
                .unwrap();
            commit(&instance, "Decide").await.expect("Failed to commit");
            let revision = current(&instance).await;
            let kept = node_at(&instance, revision, "art/a.psd").await;
            assert_eq!(decision_bits(&kept), NodeFileMode::UNMERGEABLE);
            assert_eq!(
                (kept.address, kept.size),
                (committed.address, committed.size)
            );
            assert_eq!(
                node_at(&instance, revision, "Top.txt").await.size,
                "edited".len() as u64
            );
            assert!(
                !instance.path.join("art").exists(),
                "nothing is written past the view"
            );
            assert!(
                revision_state(&instance, revision)
                    .await
                    .find_node_link(instance.repository.clone(), "docs/b.txt")
                    .await
                    .is_err(),
                "a file in the view gone from disk commits as deleted"
            );
        },
    )
    .await;
}

/// A call naming a directory the view keeps below one it leaves out, for a file the view takes
/// back in, reaches that file and passes by the others below the directory.
#[tokio::test(flavor = "multi_thread")]
async fn a_walk_below_a_directory_the_view_leaves_out_reaches_what_the_view_takes_back() {
    run(
        "a_walk_below_a_directory_the_view_leaves_out_reaches_what_the_view_takes_back",
        &["docs/b.txt", "docs/sub/c.txt", "docs/sub/d.txt", "Top.txt"],
        |mut instance| async move {
            set_view(&mut instance, "/docs\n!/docs/sub/c.txt\n");
            assert_eq!(
                set(
                    &instance,
                    &["docs/sub"],
                    LoreUnmergeableDecision::Unmergeable
                )
                .await
                .unwrap(),
                vec![(
                    "docs/sub/c.txt".to_owned(),
                    true,
                    LoreUnmergeableSource::File
                )]
            );
        },
    )
    .await;
}

/// A committed empty file staged with content and emptied again before committing records
/// nothing beside another staged edit, and keeps its committed record.
#[tokio::test(flavor = "multi_thread")]
async fn an_empty_file_staged_with_content_and_emptied_again_records_nothing() {
    run(
        "an_empty_file_staged_with_content_and_emptied_again_records_nothing",
        &TREE,
        |instance| async move {
            write(&instance, "empty.txt", "");
            stage(&instance, &instance.path.join("empty.txt")).await;
            commit(&instance, "Empty")
                .await
                .expect("Failed to commit the empty file");
            let committed = node_at(&instance, current(&instance).await, "empty.txt").await;
            write(&instance, "empty.txt", "content");
            write(&instance, "Top.txt", "edited");
            for path in ["empty.txt", "Top.txt"] {
                stage(&instance, &instance.path.join(path)).await;
            }
            write(&instance, "empty.txt", "");

            commit(&instance, "Edit").await.expect("Failed to commit");
            let revision = current(&instance).await;
            let files: Vec<String> = delta_entries(&instance, revision)
                .await
                .into_iter()
                .filter(|(_, _, _, is_file)| *is_file)
                .map(|(_, path, _, _)| path)
                .collect();
            assert_eq!(files, vec!["Top.txt"]);
            let node = node_at(&instance, revision, "empty.txt").await;
            assert_eq!(
                (node.address, node.size),
                (committed.address, committed.size)
            );
        },
    )
    .await;
}

/// A file the view keeps out that a forced stage took from the working tree commits as the
/// working tree holds it against the revision it was staged on: unchanged, it records nothing and
/// keeps its committed record, and emptied, it records the change.
#[tokio::test(flavor = "multi_thread")]
async fn a_forced_stage_out_of_view_records_only_a_change_to_the_content() {
    for (case, content, changed) in [("unchanged", "docs/b.txt", false), ("emptied", "", true)] {
        run(
            &format!("a_forced_stage_out_of_view_records_only_a_change_to_the_content-{case}"),
            &TREE,
            move |mut instance| async move {
                let committed = node_at(&instance, current(&instance).await, "docs/b.txt").await;
                exclude(&mut instance, "docs");
                write(&instance, "docs/b.txt", content);
                write(&instance, "Top.txt", "edited");
                for (path, forced) in [("docs/b.txt", true), ("Top.txt", false)] {
                    let stage = file::stage::stage(
                        instance.repository.clone(),
                        &instance.write_token,
                        named(&instance, path),
                        Default::default(),
                    );
                    if forced {
                        LORE_CONTEXT.scope(forced_execution(), stage).await
                    } else {
                        stage.await
                    }
                    .unwrap_or_else(|error| panic!("{case}: staging {path}: {error:?}"));
                }

                commit(&instance, "Commit")
                    .await
                    .unwrap_or_else(|error| panic!("{case}: the commit: {error:?}"));
                let revision = current(&instance).await;
                let mut files: Vec<String> = delta_entries(&instance, revision)
                    .await
                    .into_iter()
                    .filter(|(_, _, _, is_file)| *is_file)
                    .map(|(_, path, _, _)| path)
                    .collect();
                files.sort();
                let node = node_at(&instance, revision, "docs/b.txt").await;
                if changed {
                    assert_eq!(files, vec!["Top.txt", "docs/b.txt"], "{case}");
                    assert_eq!(node.size, 0, "{case}");
                } else {
                    assert_eq!(files, vec!["Top.txt"], "{case}");
                    assert_eq!(
                        (node.address, node.size),
                        (committed.address, committed.size),
                        "{case}"
                    );
                }
            },
        )
        .await;
    }
}

/// A decision given to a file the view keeps out of the working tree, and taken back before
/// committing, leaves the file out of the revision's delta and keeps it as it was committed.
#[tokio::test(flavor = "multi_thread")]
async fn a_decision_taken_back_out_of_view_records_nothing() {
    run(
        "a_decision_taken_back_out_of_view_records_nothing",
        &TREE,
        |mut instance| async move {
            exclude(&mut instance, "art");
            let committed = node_at(&instance, current(&instance).await, "art/a.psd").await;
            for decision in [
                LoreUnmergeableDecision::Unmergeable,
                LoreUnmergeableDecision::Auto,
            ] {
                set_forced(&instance, &["art/a.psd"], decision)
                    .await
                    .unwrap();
            }
            set(
                &instance,
                &["Top.txt"],
                LoreUnmergeableDecision::Unmergeable,
            )
            .await
            .unwrap();

            commit(&instance, "Decide").await.expect("Failed to commit");
            let revision = current(&instance).await;
            let files: Vec<String> = delta_entries(&instance, revision)
                .await
                .into_iter()
                .filter(|(_, _, _, is_file)| *is_file)
                .map(|(_, path, _, _)| path)
                .collect();
            assert_eq!(files, vec!["Top.txt".to_owned()]);
            let kept = node_at(&instance, revision, "art/a.psd").await;
            assert_eq!(
                (kept.address, kept.size, kept.mode),
                (committed.address, committed.size, committed.mode)
            );
        },
    )
    .await;
}

/// A file the view keeps out that a forced stage took from the working tree commits as deleted
/// once the working tree no longer holds it, rather than with its committed content: one staged
/// with new content of another size or of the committed size, and one staged with its committed
/// content beside a decision, each staged by its own path and through its directory. The forced
/// stage alone is a change to commit, whatever the content it took.
#[tokio::test(flavor = "multi_thread")]
async fn a_forced_stage_out_of_view_gone_from_disk_commits_as_deleted() {
    for (case, content, decided) in [
        ("another_size", "new content of another size", false),
        ("same_size", "DOCS/B.TXT", false),
        ("unchanged", "docs/b.txt", true),
    ] {
        for (through, staged) in [("named", "docs/b.txt"), ("walked", "docs")] {
            run(
                &format!(
                    "a_forced_stage_out_of_view_gone_from_disk_commits_as_deleted-{case}-{through}"
                ),
                &TREE,
                move |mut instance| async move {
                    exclude(&mut instance, "docs");
                    if decided {
                        set_forced(
                            &instance,
                            &["docs/b.txt"],
                            LoreUnmergeableDecision::Unmergeable,
                        )
                        .await
                        .unwrap();
                    }
                    write(&instance, "docs/b.txt", content);
                    LORE_CONTEXT
                        .scope(
                            forced_execution(),
                            file::stage::stage(
                                instance.repository.clone(),
                                &instance.write_token,
                                named(&instance, staged),
                                Default::default(),
                            ),
                        )
                        .await
                        .expect("Failed to stage the file past the view");
                    std::fs::remove_file(instance.path.join("docs/b.txt")).expect("remove");

                    commit(&instance, "Commit")
                        .await
                        .unwrap_or_else(|error| panic!("{case}, {through}: the commit: {error:?}"));
                    assert!(
                        revision_state(&instance, current(&instance).await)
                            .await
                            .find_node_link(instance.repository.clone(), "docs/b.txt")
                            .await
                            .is_err(),
                        "{case}, {through}"
                    );
                },
            )
            .await;
        }
    }
}

/// A file committed empty that the view keeps out and a forced stage took from the working tree
/// empty keeps its committed record once the working tree no longer holds it: it holds no hash for
/// the stage to drop, so its record is the one a decision alone leaves.
#[tokio::test(flavor = "multi_thread")]
async fn an_empty_file_forced_past_the_view_and_gone_from_disk_keeps_its_record() {
    run(
        "an_empty_file_forced_past_the_view_and_gone_from_disk_keeps_its_record",
        &TREE,
        |mut instance| async move {
            write(&instance, "docs/empty.txt", "");
            stage(&instance, &instance.path.join("docs/empty.txt")).await;
            commit(&instance, "Empty")
                .await
                .expect("Failed to commit the empty file");
            let committed = node_at(&instance, current(&instance).await, "docs/empty.txt").await;
            exclude(&mut instance, "docs");
            write(&instance, "docs/empty.txt", "");
            LORE_CONTEXT
                .scope(
                    forced_execution(),
                    file::stage::stage(
                        instance.repository.clone(),
                        &instance.write_token,
                        named(&instance, "docs/empty.txt"),
                        Default::default(),
                    ),
                )
                .await
                .expect("Failed to stage the file past the view");
            std::fs::remove_file(instance.path.join("docs/empty.txt")).expect("remove");
            write(&instance, "Top.txt", "edited");
            stage(&instance, &instance.path.join("Top.txt")).await;

            commit(&instance, "Commit").await.expect("Failed to commit");
            let node = node_at(&instance, current(&instance).await, "docs/empty.txt").await;
            assert_eq!(
                (node.address, node.size),
                (committed.address, committed.size)
            );
        },
    )
    .await;
}
