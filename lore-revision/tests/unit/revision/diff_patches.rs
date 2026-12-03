// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT

//! The patches `lore revision diff` and `lore branch diff` send with each listed file, against
//! those `lore file diff` sends for the same revisions.

use std::sync::Arc;

use lore_base::runtime::LORE_CONTEXT;
use lore_base::types::FRAGMENT_SIZE_THRESHOLD;
use lore_base::types::Hash;
use lore_base::types::TypedBytes;
use lore_revision::branch;
use lore_revision::event::LoreEvent;
use lore_revision::file;
use lore_revision::file::diff::DiffOptions;
use lore_revision::file::diff::DiffSide;
use lore_revision::filter::FilterMode;
use lore_revision::immutable;
use lore_revision::immutable::read_options_from_repository;
use lore_revision::interface::ExecutionContext;
use lore_revision::interface::LoreEventCallback;
use lore_revision::interface::LoreFileAction;
use lore_revision::interface::LoreGlobalArgs;
use lore_revision::node::BLOCK_NODE_COUNT;
use lore_revision::node::NodeBlock;
use lore_revision::relay::EventDispatcher;
use lore_revision::revision;
use lore_revision::state;
use lore_revision::util::path::RelativePath;

use super::instance::Edit;
use super::instance::Instance;
use super::instance::commit_edits;
use super::instance::create_branch;
use super::instance::current;
use super::instance::revision_state;
use super::instance::run;
use super::instance::stage_and_commit;
use super::instance::switch_to;
use super::instance::write;
use crate::helper::drop_fragment;
use crate::helper::test_file_write;

const LINES: &str = "one\ntwo\nthree\nfour\nfive\nsix\nseven\n8\nnine\nten\n";
const LINES_FIRST_EDITED: &str = "ONE\ntwo\nthree\nfour\nfive\nsix\nseven\n8\nnine\nten\n";
const LINES_MIDDLE_EDITED: &str = "one\ntwo\nthree\nfour\nFIVE\nsix\nseven\n8\nnine\nten\n";
const LINES_MIDDLE_EDITED_ELSEWHERE: &str =
    "one\ntwo\nthree\nfour\nfive!\nsix\nseven\n8\nnine\nten\n";
const LINES_LAST_EDITED: &str = "one\ntwo\nthree\nfour\nfive\nsix\nseven\n8\nnine\nTEN\n";
const SPACED: &str = "alpha beta\ngamma\n";
const SPACED_AT_EOL: &str = "alpha beta  \ngamma\n";
const SPACED_INLINE: &str = "alpha   beta\ngamma\n";

const TREE: [&str; 5] = [
    "deleted.txt",
    "inline.txt",
    "kept.txt",
    "moved.txt",
    "spaced.txt",
];

const BRANCH_TREE: [&str; 7] = [
    "clean.txt",
    "conflict.txt",
    "deleted.txt",
    "inline.txt",
    "kept.txt",
    "moved.txt",
    "spaced.txt",
];

/// One event a diff sends, reduced to what the tests compare.
#[derive(Clone, Debug, PartialEq)]
enum Sent {
    /// The event listing a file: a `RevisionDiffFile`, `BranchDiffChange` or
    /// `BranchDiffConflict` event, by its kind and the file's path.
    Listed(&'static str, String),
    /// A `FileDiff` event.
    Patch(String, LoreFileAction, String),
    /// Another event of a branch diff, by its kind and the count it carries.
    Other(&'static str, usize),
}

impl Sent {
    fn of(event: &LoreEvent) -> Option<Sent> {
        Some(match event {
            LoreEvent::RevisionDiffFile(data) => {
                Sent::Listed("revision", data.path.as_str().to_string())
            }
            LoreEvent::BranchDiffChange(data) => {
                Sent::Listed("change", data.change.path.as_str().to_string())
            }
            LoreEvent::BranchDiffConflict(data) => {
                Sent::Listed("conflict", data.source_change.path.as_str().to_string())
            }
            LoreEvent::FileDiff(data) => Sent::Patch(
                data.path.as_str().to_string(),
                data.action,
                data.patch.as_str().to_string(),
            ),
            LoreEvent::BranchDiffBegin(_) => Sent::Other("begin", 0),
            LoreEvent::BranchDiffChangeBegin(data) => Sent::Other("changes", data.changes_count),
            LoreEvent::BranchDiffChangeEnd(_) => Sent::Other("changes end", 0),
            LoreEvent::BranchDiffConflictBegin(data) => {
                Sent::Other("conflicts", data.conflicts_count)
            }
            LoreEvent::BranchDiffConflictEnd(_) => Sent::Other("conflicts end", 0),
            LoreEvent::BranchDiffEnd(_) => Sent::Other("end", 0),
            _ => return None,
        })
    }

    fn is_patch(&self) -> bool {
        matches!(self, Sent::Patch(..))
    }
}

/// The events `call` sends, in order, run offline in an execution context of its own.
async fn sent<E: std::fmt::Debug>(
    call: impl Future<Output = Result<(), E>> + Send + 'static,
) -> Vec<Sent> {
    let found = Arc::new(std::sync::Mutex::new(Vec::new()));
    let captured = found.clone();
    let callback: LoreEventCallback = Some(Box::new(move |event| {
        if let Some(sent) = Sent::of(event) {
            captured.lock().expect("events").push(sent);
        }
    }));
    let execution = Arc::new(ExecutionContext::new_client(
        LoreGlobalArgs::default().set_offline(),
        EventDispatcher::new(callback),
    ));
    LORE_CONTEXT
        .scope(execution.clone(), Box::pin(call))
        .await
        .expect("the diff succeeds");
    execution.dispatcher.drain().await;
    std::mem::take(&mut *found.lock().expect("events"))
}

fn patches(events: &[Sent]) -> Vec<Sent> {
    events
        .iter()
        .filter(|sent| sent.is_patch())
        .cloned()
        .collect()
}

fn without_patches(events: &[Sent]) -> Vec<Sent> {
    events
        .iter()
        .filter(|sent| !sent.is_patch())
        .cloned()
        .collect()
}

/// Asserts that each patch in `events` directly follows the event listing its file.
fn assert_each_patch_follows_its_file(events: &[Sent]) {
    for (index, sent) in events.iter().enumerate() {
        let Sent::Patch(path, ..) = sent else {
            continue;
        };
        assert!(
            matches!(index.checked_sub(1).map(|before| &events[before]),
                Some(Sent::Listed(_, listed)) if listed == path),
            "the patch of {path} follows no event listing it: {events:#?}"
        );
    }
}

/// The patches of a file diff from `source` to `target` of `paths`, or of every file where
/// `paths` is empty, three-way where `diff3` is set.
async fn file_diff_patches(
    instance: &Instance,
    source: Hash,
    target: Hash,
    paths: Vec<RelativePath>,
    diff3: bool,
    options: DiffOptions,
) -> Vec<Sent> {
    patches(
        &sent(file::diff::diff(
            instance.repository.clone(),
            Some(source.to_string()),
            Some(target.to_string()),
            paths,
            diff3,
            options,
        ))
        .await,
    )
}

/// `paths` as repository paths.
fn relative_paths(paths: &[&str]) -> Vec<RelativePath> {
    paths
        .iter()
        .map(|path| RelativePath::new_from_initial_path(path).expect("a repository path"))
        .collect()
}

/// Asserts that each set of options after the first gives patches other than the first's.
fn assert_each_option_changes_the_patches(patches_by_options: &[Vec<Sent>]) {
    for (index, options) in OPTIONS.iter().enumerate().skip(1) {
        assert_ne!(
            patches_by_options[0], patches_by_options[index],
            "{options:?}"
        );
    }
}

const OPTIONS: [DiffOptions; 4] = [
    DiffOptions {
        context_lines: 3,
        ignore_whitespace_eol: false,
        ignore_whitespace_inline: false,
    },
    DiffOptions {
        context_lines: 0,
        ignore_whitespace_eol: false,
        ignore_whitespace_inline: false,
    },
    DiffOptions {
        context_lines: 3,
        ignore_whitespace_eol: true,
        ignore_whitespace_inline: false,
    },
    DiffOptions {
        context_lines: 3,
        ignore_whitespace_eol: false,
        ignore_whitespace_inline: true,
    },
];

/// A revision diff with patches sends after each file's event the patch a file diff of the same
/// revisions and paths sends for the file, under each set of options, and otherwise the events of
/// a revision diff without them. The options change the patches as they change a file diff's.
#[tokio::test]
async fn revision_diff_patches_are_the_file_diff_patches() {
    run("revision_diff_patches", &TREE, async |instance| {
        let base = commit_edits(
            &instance,
            &[
                Edit::Write("kept.txt", LINES),
                Edit::Write("spaced.txt", SPACED),
                Edit::Write("inline.txt", SPACED),
            ],
            "Base",
        )
        .await;
        let edited = commit_edits(
            &instance,
            &[
                Edit::Write("kept.txt", LINES_MIDDLE_EDITED),
                Edit::Write("spaced.txt", SPACED_AT_EOL),
                Edit::Write("inline.txt", SPACED_INLINE),
                Edit::Write("added.txt", "added\n"),
                Edit::Delete("deleted.txt"),
                Edit::Move("moved.txt", "renamed.txt"),
            ],
            "Edited",
        )
        .await;

        for paths in [
            Vec::new(),
            relative_paths(&["inline.txt", "kept.txt", "renamed.txt", "spaced.txt"]),
        ] {
            let filter = (!paths.is_empty()).then(|| paths.clone());
            let listed = sent(revision::diff::diff_boxed(
                instance.repository.clone(),
                base,
                edited,
                filter.clone(),
            ))
            .await;
            assert!(patches(&listed).is_empty(), "{listed:#?}");

            let mut patches_by_options = Vec::new();
            for options in OPTIONS {
                let events = sent(revision::diff::diff_with_patches_boxed(
                    instance.repository.clone(),
                    base,
                    edited,
                    filter.clone(),
                    options,
                ))
                .await;

                assert_eq!(without_patches(&events), listed);
                assert_each_patch_follows_its_file(&events);
                let expected =
                    file_diff_patches(&instance, base, edited, paths.clone(), false, options).await;
                assert!(!expected.is_empty(), "{paths:?}");
                assert_eq!(patches(&events), expected, "{paths:?} {options:?}");
                patches_by_options.push(expected);
            }
            assert_each_option_changes_the_patches(&patches_by_options);
        }
    })
    .await;
}

/// The latest revisions of a main branch and a `feature` branch made from it: a clean text merge,
/// a conflict, an add, a delete, a move, and changes on one side only, of which one is to trailing
/// and one to inline whitespace alone.
async fn diverged(instance: &Instance) -> (Hash, Hash) {
    commit_edits(
        instance,
        &[
            Edit::Write("clean.txt", LINES),
            Edit::Write("conflict.txt", LINES),
            Edit::Write("kept.txt", LINES),
            Edit::Write("spaced.txt", SPACED),
            Edit::Write("inline.txt", SPACED),
        ],
        "Base",
    )
    .await;
    create_branch(instance, "feature").await;
    let feature = commit_edits(
        instance,
        &[
            Edit::Write("clean.txt", LINES_FIRST_EDITED),
            Edit::Write("conflict.txt", LINES_MIDDLE_EDITED),
            Edit::Write("kept.txt", LINES_MIDDLE_EDITED),
            Edit::Write("spaced.txt", SPACED_AT_EOL),
            Edit::Write("inline.txt", SPACED_INLINE),
            Edit::Write("added.txt", "added\n"),
            Edit::Delete("deleted.txt"),
            Edit::Move("moved.txt", "renamed.txt"),
        ],
        "Feature",
    )
    .await;
    switch_to(instance, branch::DEFAULT_DEFAULT_NAME).await;
    let main = commit_edits(
        instance,
        &[
            Edit::Write("clean.txt", LINES_LAST_EDITED),
            Edit::Write("conflict.txt", LINES_MIDDLE_EDITED_ELSEWHERE),
        ],
        "Main",
    )
    .await;
    (feature, main)
}

/// The events of a diff of the branch `feature` into the main branch, with patches under
/// `options` where they are given.
async fn branch_diff(
    instance: &Instance,
    auto_resolve: bool,
    options: Option<DiffOptions>,
) -> Vec<Sent> {
    let repository = instance.repository.clone();
    let source = "feature".to_string();
    let target = branch::DEFAULT_DEFAULT_NAME.to_string();
    match options {
        None => {
            sent(branch::diff::diff(
                repository,
                source,
                target,
                String::new(),
                auto_resolve,
            ))
            .await
        }
        Some(options) => {
            sent(branch::diff::diff_with_patches(
                repository,
                source,
                target,
                String::new(),
                auto_resolve,
                options,
            ))
            .await
        }
    }
}

/// `patch` with the side names of its conflict labels swapped.
fn sides_swapped(patch: &str) -> String {
    patch
        .replace("source@", "\0")
        .replace("target@", "source@")
        .replace('\0', "target@")
}

/// The patches a three-way file diff from `main` to `feature` sends for the files `events` list,
/// with the side names of its labels swapped.
async fn listed_file_diff3_patches(
    instance: &Instance,
    feature: Hash,
    main: Hash,
    events: &[Sent],
    options: DiffOptions,
) -> Vec<Sent> {
    file_diff_patches(instance, main, feature, Vec::new(), true, options)
        .await
        .into_iter()
        .filter(|patch| {
            let Sent::Patch(path, ..) = patch else {
                return false;
            };
            events
                .iter()
                .any(|sent| matches!(sent, Sent::Listed(_, listed) if listed == path))
        })
        .map(|patch| match patch {
            Sent::Patch(path, action, patch) => Sent::Patch(path, action, sides_swapped(&patch)),
            other => other,
        })
        .collect()
}

/// A branch diff with patches sends after each listed file's event the patch a three-way file
/// diff from the target branch's latest to the source branch's sends for it, its conflict labels
/// naming the branch diff's sides, and otherwise the events of a branch diff without them. The
/// options change the patches as they change a file diff's.
#[tokio::test]
async fn branch_diff_patches_are_the_file_diff3_patches() {
    run("branch_diff_patches", &BRANCH_TREE, async |instance| {
        let (feature, main) = diverged(&instance).await;
        let listed = branch_diff(&instance, false, None).await;
        assert!(patches(&listed).is_empty(), "{listed:#?}");
        assert!(
            listed.contains(&Sent::Listed("conflict", "clean.txt".to_string())),
            "{listed:#?}"
        );

        let mut patches_by_options = Vec::new();
        for options in OPTIONS {
            let events = branch_diff(&instance, false, Some(options)).await;

            assert_eq!(without_patches(&events), listed);
            assert_each_patch_follows_its_file(&events);
            let expected =
                listed_file_diff3_patches(&instance, feature, main, &events, options).await;
            assert_eq!(patches(&events), expected, "{options:?}");
            for path in [
                "added.txt",
                "clean.txt",
                "conflict.txt",
                "deleted.txt",
                "kept.txt",
                "renamed.txt",
            ] {
                assert!(
                    expected
                        .iter()
                        .any(|patch| matches!(patch, Sent::Patch(patched, ..) if patched == path)),
                    "no patch of {path}: {events:#?}"
                );
            }
            patches_by_options.push(expected);
        }
        assert_each_option_changes_the_patches(&patches_by_options);
    })
    .await;
}

/// The path of a patch, and the empty path of any other event.
fn patch_path(sent: &Sent) -> String {
    match sent {
        Sent::Patch(path, ..) => path.clone(),
        _ => String::new(),
    }
}

/// The hunks of a patch, without its two label lines.
fn hunks(patch: &str) -> Vec<&str> {
    patch.lines().skip(2).collect()
}

/// With auto-resolve, a branch diff with patches sends for a conflict it resolves the patch of a
/// change, whose hunks are those of the clean merge a three-way file diff sends for the conflict,
/// and for every other listed file the patch a three-way file diff sends, under each set of
/// options. The resolved conflict is listed among the changes, so the patches are compared by
/// path.
#[tokio::test]
async fn auto_resolved_branch_diff_patches_are_the_patches_of_changes() {
    run(
        "auto_resolved_branch_diff_patches",
        &BRANCH_TREE,
        async |instance| {
            let (feature, main) = diverged(&instance).await;
            let listed = branch_diff(&instance, true, None).await;
            let mut patches_by_options = Vec::new();
            for options in OPTIONS {
                let events = branch_diff(&instance, true, Some(options)).await;

                assert_eq!(without_patches(&events), listed);
                assert_each_patch_follows_its_file(&events);
                let position = events
                    .iter()
                    .position(|sent| matches!(sent, Sent::Patch(path, ..) if path == "clean.txt"))
                    .expect("a patch of the resolved file");
                assert_eq!(
                    events[position - 1],
                    Sent::Listed("change", "clean.txt".to_string())
                );

                let mut expected =
                    listed_file_diff3_patches(&instance, feature, main, &events, options).await;
                let mut sent_patches = patches(&events);
                expected.sort_by_key(patch_path);
                sent_patches.sort_by_key(patch_path);
                assert_eq!(sent_patches.len(), expected.len(), "{events:#?}");
                for (sent_patch, expected_patch) in sent_patches.iter().zip(&expected) {
                    let (
                        Sent::Patch(path, action, patch),
                        Sent::Patch(expected_path, expected_action, expected_patch),
                    ) = (sent_patch, expected_patch)
                    else {
                        unreachable!("only patches are compared");
                    };
                    assert_eq!((path, action), (expected_path, expected_action));
                    if path == "clean.txt" {
                        assert_ne!(patch, expected_patch);
                        assert_eq!(hunks(patch), hunks(expected_patch));
                    } else {
                        assert_eq!(patch, expected_patch);
                    }
                }
                patches_by_options.push(sent_patches);
            }
            assert_each_option_changes_the_patches(&patches_by_options);
        },
    )
    .await;
}

/// The patches a branch diff with patches sends, which must equal those a three-way file diff
/// from the target branch's latest to the source branch's sends for the files the diff lists.
async fn assert_branch_diff_patches_are_the_file_diff3_patches(
    instance: &Instance,
    feature: Hash,
    main: Hash,
) -> Vec<Sent> {
    let listed = branch_diff(instance, false, None).await;
    let events = branch_diff(instance, false, Some(OPTIONS[0])).await;
    assert_eq!(without_patches(&events), listed);
    assert_each_patch_follows_its_file(&events);
    let expected = listed_file_diff3_patches(instance, feature, main, &events, OPTIONS[0]).await;
    assert_eq!(patches(&events), expected, "{events:#?}");
    events
}

/// A file the source branch moves and edits while the target branch edits it in place is a
/// conflict whose two sides stand at different paths. Its patch reads the base and the target
/// branch's latest at the path where they hold the file, and shows the source branch's edit
/// merged into the target branch's.
#[tokio::test]
async fn branch_diff_patches_read_a_conflict_moved_on_one_side_where_each_side_holds_it() {
    run(
        "branch_diff_patches_moved_conflict",
        &["moved.txt"],
        async |instance| {
            commit_edits(&instance, &[Edit::Write("moved.txt", LINES)], "Base").await;
            create_branch(&instance, "feature").await;
            commit_edits(&instance, &[Edit::Move("moved.txt", "renamed.txt")], "Move").await;
            let feature = commit_edits(
                &instance,
                &[Edit::Write("renamed.txt", LINES_FIRST_EDITED)],
                "Feature",
            )
            .await;
            switch_to(&instance, branch::DEFAULT_DEFAULT_NAME).await;
            let main = commit_edits(
                &instance,
                &[Edit::Write("moved.txt", LINES_LAST_EDITED)],
                "Main",
            )
            .await;

            let events =
                assert_branch_diff_patches_are_the_file_diff3_patches(&instance, feature, main)
                    .await;
            assert!(
                events.contains(&Sent::Listed("conflict", "renamed.txt".to_string())),
                "{events:#?}"
            );
            assert!(
                patches(&events).iter().any(|patch| matches!(patch,
                    Sent::Patch(path, _, text) if path == "renamed.txt" && text.contains("+ONE"))),
                "{events:#?}"
            );
        },
    )
    .await;
}

/// The three-way patch of a change only the side a three-way diff reads as its source made, an
/// add or a move, is nothing, since merging the other side leaves it as it is. A branch diff lists
/// such changes of the target branch once the source branch has 10,000 changes or more.
#[tokio::test]
async fn three_way_patches_send_nothing_for_changes_only_the_other_side_made() {
    run(
        "three_way_patches_other_side_only",
        &["dir/kept.txt", "dir/moved.txt"],
        async |instance| {
            let base = current(&instance).await;
            create_branch(&instance, "feature").await;
            let feature = commit_edits(
                &instance,
                &[Edit::Write("feature.txt", "feature\n")],
                "Feature",
            )
            .await;
            switch_to(&instance, branch::DEFAULT_DEFAULT_NAME).await;
            let main = commit_edits(
                &instance,
                &[
                    Edit::Write("dir/main.txt", "main\n"),
                    Edit::Move("dir/moved.txt", "dir/renamed.txt"),
                ],
                "Main",
            )
            .await;
            let state_base = revision_state(&instance, base).await;
            let state_feature = revision_state(&instance, feature).await;
            let state_main = revision_state(&instance, main).await;
            let changes = state::diff_collect(
                instance.repository.clone(),
                state_base.clone(),
                instance.repository.clone(),
                state_main.clone(),
                None,
                FilterMode::Full,
            )
            .await
            .expect("the main branch's changes");
            assert!(
                changes
                    .iter()
                    .any(|change| change.path().as_str() == "dir/main.txt"),
                "{changes:#?}"
            );
            assert!(
                changes.iter().any(|change| change.move_source().is_some()),
                "{changes:#?}"
            );

            let repository = instance.repository.clone();
            let events = sent(async move {
                file::diff::emit_diff3_changes(
                    repository,
                    &state_main,
                    DiffSide::Revision(&state_feature),
                    &state_base,
                    &changes,
                    &[],
                    OPTIONS[0],
                )
                .await
            })
            .await;
            assert!(patches(&events).is_empty(), "{events:#?}");
        },
    )
    .await;
}

/// Writes a PNG of `size` bytes, its signature followed by numbered lines from `first` on, to the
/// file at `path` in the working tree.
fn write_png(instance: &Instance, path: &str, size: usize, first: usize) {
    let mut bytes = vec![0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A];
    let mut line = first;
    while bytes.len() < size {
        bytes.extend_from_slice(format!("{line:08}\n").as_bytes());
        line += 1;
    }
    bytes.truncate(size);
    test_file_write(&instance.path.join(path), &bytes);
}

/// The output of `read`, and the fragments the store decodes on this thread while it runs.
async fn decoding<T>(read: impl Future<Output = T>) -> (T, usize) {
    lore_storage::test_util::reset_counts();
    let output = read.await;
    let (_fetches, decodes, _hashes) = lore_storage::test_util::counts();
    (output, decodes)
}

/// A patch decodes a file small enough for the store to hold as one fragment once, as a read of it
/// whole does, up to a file of the largest size one fragment holds, and a binary file larger than
/// one fragment in part, in fewer fragments than a read of it whole. The patches are those a file
/// diff sends.
#[tokio::test]
async fn a_patch_decodes_a_small_file_once_and_a_large_binary_file_in_part() {
    run("patch_content_decodes", &["text.txt"], async |instance| {
        let mut text = LINES.repeat(400);
        let mut largest = LINES.repeat(FRAGMENT_SIZE_THRESHOLD / LINES.len() + 1);
        largest.truncate(FRAGMENT_SIZE_THRESHOLD);
        write(&instance, "text.txt", &text);
        write(&instance, "largest.txt", &largest);
        write_png(&instance, "image.png", 4 * FRAGMENT_SIZE_THRESHOLD, 0);
        let base = stage_and_commit(&instance, &instance.path, "Base").await;
        text.push_str(LINES_FIRST_EDITED);
        largest.replace_range(..LINES.len(), LINES_FIRST_EDITED);
        write(&instance, "text.txt", &text);
        write(&instance, "largest.txt", &largest);
        write_png(&instance, "image.png", 4 * FRAGMENT_SIZE_THRESHOLD, 1);
        let edited = stage_and_commit(&instance, &instance.path, "Edited").await;

        let events = sent(revision::diff::diff_with_patches_boxed(
            instance.repository.clone(),
            base,
            edited,
            None,
            OPTIONS[0],
        ))
        .await;
        let expected =
            file_diff_patches(&instance, base, edited, Vec::new(), false, OPTIONS[0]).await;
        assert_eq!(patches(&events), expected);
        assert!(
            expected.contains(&Sent::Patch(
                "image.png".to_string(),
                LoreFileAction::Keep,
                "Binary files differ\n".to_string()
            )),
            "{expected:#?}"
        );

        let repository = instance.repository.clone();
        let state = revision_state(&instance, edited).await;
        let mut decodes = Vec::new();
        for path in ["text.txt", "largest.txt", "image.png"] {
            let node = state
                .locate_node(repository.clone(), path)
                .await
                .and_then(|found| found.into_own_node())
                .expect("the revision holds the file");
            let _block = state
                .block(repository.clone(), NodeBlock::index(node))
                .await
                .expect("the file's node block");
            let address = state
                .node(repository.clone(), node)
                .await
                .expect("the file's node")
                .address;
            let (read, patch) = decoding(file::diff::read_node_content(
                repository.clone(),
                &state,
                node,
                &RelativePath::new_from_initial_path(path).expect("a valid path"),
            ))
            .await;
            read.expect("the patch reads the file");
            let (read, whole) = decoding(immutable::read(
                repository.clone(),
                address,
                None,
                read_options_from_repository(&repository).with_decompress(),
            ))
            .await;
            read.expect("the file reads whole");
            decodes.push((path, patch, whole));
        }
        let [
            (_, text_patch, text_whole),
            (_, largest_patch, largest_whole),
            (_, image_patch, image_whole),
        ] = decodes[..]
        else {
            panic!("{decodes:?}");
        };
        assert!(
            text_whole > 0
                && text_patch == text_whole
                && largest_whole > 0
                && largest_patch == largest_whole
                && image_patch < image_whole,
            "{decodes:?}"
        );
    })
    .await;
}

/// A lookup of a patch's file that fails for a reason other than the side holding no file there,
/// here a read of a node block the instance no longer holds while offline, fails the diff with its
/// error rather than leaving the file without a patch.
#[tokio::test]
async fn a_patch_whose_file_lookup_fails_fails_the_diff() {
    run("patch_lookup_fails", &["seed.txt"], async |instance| {
        let base = current(&instance).await;
        for index in 0..BLOCK_NODE_COUNT {
            write(&instance, &format!("dir/{index}"), "text\n");
        }
        let filled = stage_and_commit(&instance, &instance.path, "Filled").await;
        let state_base = revision_state(&instance, base).await;
        let changes = state::diff_collect(
            instance.repository.clone(),
            state_base.clone(),
            instance.repository.clone(),
            revision_state(&instance, filled).await,
            None,
            FilterMode::Full,
        )
        .await
        .expect("the filled revision's changes");
        let (blocks, _file_metadata) = revision_state(&instance, filled)
            .await
            .block_address_lists(instance.repository.clone())
            .await
            .expect("the block address lists are held locally");
        drop_fragment(&instance.repository, blocks.as_type_slice::<Hash>()[1]).await;

        let err = file::diff::emit_diff3_changes(
            instance.repository.clone(),
            &state_base,
            DiffSide::Revision(&revision_state(&instance, filled).await),
            &state_base,
            &changes,
            &[],
            OPTIONS[0],
        )
        .await
        .expect_err("the lookup fails the diff");
        assert!(err.is_address_not_found(), "{err:?}");
    })
    .await;
}
