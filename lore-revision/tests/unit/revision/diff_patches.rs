// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT

//! The patches `lore revision diff` and `lore branch diff` send with each listed file, against
//! those `lore file diff` sends for the same revisions, and what a revision diff without the view
//! lists and patches.

use std::sync::Arc;

use lore_base::runtime::LORE_CONTEXT;
use lore_base::types::FRAGMENT_SIZE_THRESHOLD;
use lore_base::types::Hash;
use lore_base::types::TypedBytes;
use lore_revision::branch;
use lore_revision::change::Flags;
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
use super::instance::exclude;
use super::instance::node_at;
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
                FilterMode::View,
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
                    FilterMode::View,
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

/// Whether `sent` lists or patches the file at `path`.
fn names(sent: &Sent, path: &str) -> bool {
    matches!(sent, Sent::Listed(_, named) | Sent::Patch(named, ..) if named == path)
}

/// A revision diff with patches through the view leaves out a file the view excludes. Without the
/// view it sends what it sent before the view excluded the file: the file's event and its patch,
/// the one a file diff of the same revisions sends. A diff scoped to the excluded directory lists
/// the file without the view and nothing through it.
#[tokio::test]
async fn revision_diff_patches_without_the_view_patch_a_file_it_excludes() {
    run("patches_without_view", &["seed.txt"], async |instance| {
        let mut instance = instance;
        let base = commit_edits(
            &instance,
            &[
                Edit::Write("excluded/kept.txt", LINES),
                Edit::Write("seen.txt", LINES),
            ],
            "Base",
        )
        .await;
        let edited = commit_edits(
            &instance,
            &[
                Edit::Write("excluded/kept.txt", LINES_MIDDLE_EDITED),
                Edit::Write("seen.txt", LINES_FIRST_EDITED),
            ],
            "Edited",
        )
        .await;
        let expected =
            file_diff_patches(&instance, base, edited, Vec::new(), false, OPTIONS[0]).await;
        assert!(
            expected.iter().any(|sent| names(sent, "excluded/kept.txt")),
            "{expected:#?}"
        );
        let before_view = sent(revision::diff::diff_with_patches_boxed(
            instance.repository.clone(),
            base,
            edited,
            None,
            FilterMode::View,
            OPTIONS[0],
        ))
        .await;
        exclude(&mut instance, "excluded");

        let through_view = sent(revision::diff::diff_with_patches_boxed(
            instance.repository.clone(),
            base,
            edited,
            None,
            FilterMode::View,
            OPTIONS[0],
        ))
        .await;
        assert!(
            !through_view
                .iter()
                .any(|sent| names(sent, "excluded/kept.txt")),
            "{through_view:#?}"
        );
        let in_view: Vec<Sent> = expected
            .iter()
            .filter(|sent| !names(sent, "excluded/kept.txt"))
            .cloned()
            .collect();
        assert_eq!(patches(&through_view), in_view);

        let without_view = sent(revision::diff::diff_with_patches_boxed(
            instance.repository.clone(),
            base,
            edited,
            None,
            FilterMode::empty(),
            OPTIONS[0],
        ))
        .await;
        assert_eq!(without_view, before_view);
        assert_eq!(patches(&without_view), expected);
        let listed = sent(revision::diff::diff_boxed(
            instance.repository.clone(),
            base,
            edited,
            None,
            FilterMode::empty(),
        ))
        .await;
        assert_eq!(without_patches(&without_view), listed);

        for (filter, scoped_listing) in [
            (FilterMode::View, Vec::new()),
            (
                FilterMode::empty(),
                vec![Sent::Listed("revision", "excluded/kept.txt".to_string())],
            ),
        ] {
            let scoped = sent(revision::diff::diff_boxed(
                instance.repository.clone(),
                base,
                edited,
                Some(relative_paths(&["excluded"])),
                filter,
            ))
            .await;
            assert_eq!(scoped, scoped_listing, "{filter:?}");
        }
    })
    .await;
}

/// A revision diff without the view walks the trees of both revisions where the view excludes them
/// too. Where the instance does not hold a node block below an excluded directory, as after a sync
/// to the view, the read falls through to the remote, and offline the diff fails with the read's
/// error even without patches. A diff scoped to the files below it fails the same way, rather than
/// taking a file it cannot look up for absent. Through the view the diff reads no such block, and
/// succeeds.
#[tokio::test]
async fn a_listing_without_the_view_of_a_tree_the_instance_lacks_fails_offline() {
    run(
        "listing_without_view_offline",
        &["seed.txt"],
        async |instance| {
            let mut instance = instance;
            let base = current(&instance).await;
            for index in 0..BLOCK_NODE_COUNT {
                write(&instance, &format!("excluded/{index}"), "text\n");
            }
            let filled = stage_and_commit(&instance, &instance.path, "Filled").await;
            exclude(&mut instance, "excluded");
            let (blocks, _file_metadata) = revision_state(&instance, filled)
                .await
                .block_address_lists(instance.repository.clone())
                .await
                .expect("the block address lists are held locally");
            drop_fragment(&instance.repository, blocks.as_type_slice::<Hash>()[1]).await;

            let through_view = sent(revision::diff::diff_boxed(
                instance.repository.clone(),
                base,
                filled,
                None,
                FilterMode::View,
            ))
            .await;
            assert!(
                !through_view.iter().any(
                    |sent| matches!(sent, Sent::Listed(_, path) if path.starts_with("excluded"))
                ),
                "{through_view:#?}"
            );

            let err = revision::diff::diff_boxed(
                instance.repository.clone(),
                base,
                filled,
                None,
                FilterMode::empty(),
            )
            .await
            .expect_err("the read of the node block the instance lacks fails the diff");
            assert!(err.is_address_not_found(), "{err:?}");

            let files: Vec<String> = (0..BLOCK_NODE_COUNT)
                .map(|index| format!("excluded/{index}"))
                .collect();
            let files: Vec<&str> = files.iter().map(String::as_str).collect();
            let err = revision::diff::diff_boxed(
                instance.repository.clone(),
                base,
                filled,
                Some(relative_paths(&files)),
                FilterMode::empty(),
            )
            .await
            .expect_err("the lookup of a path in the node block the instance lacks fails the diff");
            assert!(err.is_address_not_found(), "{err:?}");
        },
    )
    .await;
}

/// The patch of a file outside the view reads the file's content from its revision. Where the
/// instance does not hold that content, as after a sync to the view, the read falls through to the
/// remote, and offline the diff fails with the read's error. The listing without patches and the
/// patches through the view read no such content, and succeed.
#[tokio::test]
async fn a_patch_without_the_view_of_content_the_instance_lacks_fails_offline() {
    run(
        "patch_without_view_offline",
        &["seed.txt"],
        async |instance| {
            let mut instance = instance;
            let base = commit_edits(
                &instance,
                &[Edit::Write("excluded/kept.txt", LINES)],
                "Base",
            )
            .await;
            let edited = commit_edits(
                &instance,
                &[
                    Edit::Write("excluded/kept.txt", LINES_MIDDLE_EDITED),
                    Edit::Write("seen.txt", LINES),
                ],
                "Edited",
            )
            .await;
            exclude(&mut instance, "excluded");
            let content = node_at(&instance, edited, "excluded/kept.txt")
                .await
                .address;
            instance
                .repository
                .immutable_store()
                .obliterate(instance.repository.id, content, Arc::default())
                .await
                .expect("dropping the file's content");

            let listed = sent(revision::diff::diff_boxed(
                instance.repository.clone(),
                base,
                edited,
                None,
                FilterMode::empty(),
            ))
            .await;
            assert!(
                listed.contains(&Sent::Listed("revision", "excluded/kept.txt".to_string())),
                "{listed:#?}"
            );
            let through_view = sent(revision::diff::diff_with_patches_boxed(
                instance.repository.clone(),
                base,
                edited,
                None,
                FilterMode::View,
                OPTIONS[0],
            ))
            .await;
            let in_view = patches(&through_view);
            assert!(
                !in_view.is_empty() && in_view.iter().all(|sent| names(sent, "seen.txt")),
                "{through_view:#?}"
            );

            let err = revision::diff::diff_with_patches_boxed(
                instance.repository.clone(),
                base,
                edited,
                None,
                FilterMode::empty(),
                OPTIONS[0],
            )
            .await
            .expect_err("the read of the content the instance lacks fails the diff");
            assert!(err.is_address_not_found(), "{err:?}");
        },
    )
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
/// add or a move, which the diff marks as standing on that side's revision, is nothing, since
/// merging the other side leaves it as it is. A branch diff lists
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
            let mut changes = state::diff_collect(
                instance.repository.clone(),
                state_base.clone(),
                instance.repository.clone(),
                state_main.clone(),
                None,
                FilterMode::Full,
            )
            .await
            .expect("the main branch's changes");
            for change in &mut changes {
                change.flags |= Flags::ToTarget;
            }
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
            FilterMode::View,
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

/// A read of a patch's side that fails for a reason other than the side holding no file, here a
/// read of a node block the instance no longer holds while offline, fails the diff with its error
/// rather than leaving the file without a patch.
#[tokio::test]
async fn a_patch_whose_side_read_fails_fails_the_diff() {
    run("patch_lookup_fails", &["seed.txt"], async |instance| {
        let base = current(&instance).await;
        for index in 0..BLOCK_NODE_COUNT {
            write(&instance, &format!("dir/{index}"), "text\n");
        }
        let filled = stage_and_commit(&instance, &instance.path, "Filled").await;
        let state_base = revision_state(&instance, base).await;
        let mut changes = state::diff_collect(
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
        let state_filled = revision_state(&instance, filled).await;
        for change in &mut changes {
            change.to.mapping.state = state_filled.clone();
        }

        let err = file::diff::emit_diff3_changes(
            instance.repository.clone(),
            &state_base,
            DiffSide::Revision(&state_filled),
            &state_base,
            &changes,
            &[],
            OPTIONS[0],
        )
        .await
        .expect_err("the read fails the diff");
        assert!(err.is_address_not_found(), "{err:?}");
    })
    .await;
}

/// A revision diff whose walk cannot read a node block, here one the instance no longer holds
/// while offline, fails with the read's error. A diff limited to paths whose lookup reads that
/// block fails the same way, rather than taking a path it cannot look up for absent.
#[tokio::test]
async fn a_diff_whose_tree_read_fails_fails_with_the_read_error() {
    run("tree_read_fails", &["seed.txt"], async |instance| {
        let base = current(&instance).await;
        for index in 0..BLOCK_NODE_COUNT {
            write(&instance, &format!("dir/{index}"), "text\n");
        }
        let filled = stage_and_commit(&instance, &instance.path, "Filled").await;
        let (blocks, _file_metadata) = revision_state(&instance, filled)
            .await
            .block_address_lists(instance.repository.clone())
            .await
            .expect("the block address lists are held locally");
        drop_fragment(&instance.repository, blocks.as_type_slice::<Hash>()[1]).await;

        let err = revision::diff::diff_boxed(
            instance.repository.clone(),
            base,
            filled,
            None,
            FilterMode::View,
        )
        .await
        .expect_err("the read of the node block the instance lacks fails the diff");
        assert!(err.is_address_not_found(), "{err:?}");

        let files: Vec<String> = (0..BLOCK_NODE_COUNT)
            .map(|index| format!("dir/{index}"))
            .collect();
        let files: Vec<&str> = files.iter().map(String::as_str).collect();
        let err = revision::diff::diff_boxed(
            instance.repository.clone(),
            base,
            filled,
            Some(relative_paths(&files)),
            FilterMode::View,
        )
        .await
        .expect_err("the lookup of a path in the node block the instance lacks fails the diff");
        assert!(err.is_address_not_found(), "{err:?}");
    })
    .await;
}

const PINNED_TREE: [&str; 10] = [
    "clean.txt",
    "conflict.txt",
    "deleted.txt",
    "same_text.txt",
    "source_edit.txt",
    "source_move.txt",
    "target_edit.txt",
    "target_move.txt",
    "target_deleted.txt",
    "mode.txt",
];

async fn pinned_diverged(instance: &Instance) -> (Hash, Hash) {
    write_png(instance, "same_binary.png", 64, 0);
    commit_edits(
        instance,
        &[
            Edit::Write("clean.txt", LINES),
            Edit::Write("conflict.txt", LINES),
            Edit::Write("same_text.txt", LINES),
            Edit::Write("source_edit.txt", LINES),
            Edit::Write("source_move.txt", LINES),
            Edit::Write("target_edit.txt", LINES),
            Edit::Write("target_move.txt", LINES),
        ],
        "Base",
    )
    .await;
    create_branch(instance, "feature").await;
    write_png(instance, "same_binary.png", 64, 1);
    let feature = commit_edits(
        instance,
        &[
            Edit::Write("clean.txt", LINES_FIRST_EDITED),
            Edit::Write("conflict.txt", LINES_MIDDLE_EDITED),
            Edit::Write("same_text.txt", LINES_LAST_EDITED),
            Edit::Write("source_edit.txt", LINES_MIDDLE_EDITED),
            Edit::Write("source_move.txt", LINES_LAST_EDITED),
            Edit::Move("source_move.txt", "source_moved.txt"),
            Edit::Write("added.txt", "added\n"),
            Edit::Delete("deleted.txt"),
            #[cfg(unix)]
            Edit::Chmod("mode.txt", true),
        ],
        "Feature",
    )
    .await;
    switch_to(instance, branch::DEFAULT_DEFAULT_NAME).await;
    write_png(instance, "same_binary.png", 64, 1);
    let main = commit_edits(
        instance,
        &[
            Edit::Write("clean.txt", LINES_LAST_EDITED),
            Edit::Write("conflict.txt", LINES_MIDDLE_EDITED_ELSEWHERE),
            Edit::Write("same_text.txt", LINES_LAST_EDITED),
            Edit::Write("target_edit.txt", LINES_FIRST_EDITED),
            Edit::Move("target_move.txt", "target_moved.txt"),
            Edit::Write("target_added.txt", "target added\n"),
            Edit::Delete("target_deleted.txt"),
        ],
        "Main",
    )
    .await;
    (feature, main)
}

/// Without the changes both branches make alike, a three-way file diff sends no patch for a binary
/// file both branches change to one content, and every other patch as the diff of the two
/// revisions sent it with them: an add, a delete, a move and edits on one side, a clean merge and
/// a conflict.
#[tokio::test]
async fn file_diff3_patches_leave_out_a_binary_file_both_branches_change_alike() {
    run("file_diff3_pinned_patches", &PINNED_TREE, async |instance| {
        let (feature, main) = pinned_diverged(&instance).await;
        let (base, revision) = (2, 3);
        let expected = [
            ("added.txt", LoreFileAction::Add, format!("--- /dev/null\n+++ added.txt@{revision}\n@@ -0,0 +1 @@\n+added\n")),
            ("deleted.txt", LoreFileAction::Delete, format!("--- deleted.txt@{base}\n+++ /dev/null\n@@ -1 +0,0 @@\n-deleted.txt\n\\ No newline at end of file\n")),
            ("source_edit.txt", LoreFileAction::Keep, format!("--- source_edit.txt@{base}\n+++ source_edit.txt@{revision}\n@@ -2,7 +2,7 @@\n two\n three\n four\n-five\n+FIVE\n six\n seven\n 8\n")),
            ("source_moved.txt", LoreFileAction::Move, format!("move from source_move.txt\nmove to source_moved.txt\n--- source_move.txt@{base}\n+++ source_moved.txt@{revision}\n@@ -7,4 +7,4 @@\n seven\n 8\n nine\n-ten\n+TEN\n")),
            ("conflict.txt", LoreFileAction::Keep, format!("one\ntwo\nthree\nfour\n<<<<<<< source@{revision}\nfive!\n||||||| base@{base}\nfive\n=======\nFIVE\n>>>>>>> target@{revision}\nsix\nseven\n8\nnine\nten\n")),
            ("clean.txt", LoreFileAction::Keep, format!("--- source@{revision}\n+++ target@{revision} (merged)\n@@ -1,4 +1,4 @@\n-one\n+ONE\n two\n three\n four\n")),
        ]
        .map(|(path, action, patch)| Sent::Patch(path.to_string(), action, patch));
        assert_eq!(
            revision_state(&instance, main).await.revision_number(),
            revision
        );
        assert_eq!(
            file_diff_patches(&instance, main, feature, Vec::new(), true, OPTIONS[0]).await,
            expected
        );
    })
    .await;
}

/// The events of a diff of the branch `feature` into the main branch with patches, and with
/// auto-resolve, which must be the patches a three-way file diff from the main branch's latest
/// to the branch's sends for the listed files.
async fn assert_auto_resolved_branch_diff_patches_are_the_file_diff3_patches(
    instance: &Instance,
    feature: Hash,
    main: Hash,
) {
    let listed = branch_diff(instance, true, None).await;
    let events = branch_diff(instance, true, Some(OPTIONS[0])).await;
    assert_eq!(without_patches(&events), listed);
    assert_each_patch_follows_its_file(&events);
    let expected = listed_file_diff3_patches(instance, feature, main, &events, OPTIONS[0]).await;
    assert_eq!(patches(&events), expected, "{events:#?}");
}

/// The patch a three-way file diff from `main` to `feature` sends for `path`, where it sends one.
async fn file_diff3_patch(
    instance: &Instance,
    feature: Hash,
    main: Hash,
    path: &str,
) -> Option<String> {
    file_diff_patches(instance, main, feature, Vec::new(), true, OPTIONS[0])
        .await
        .into_iter()
        .find_map(|sent| match sent {
            Sent::Patch(patched, _, patch) if patched == path => Some(patch),
            _ => None,
        })
}

/// A change the source branch makes to a file the target branch moves, or a directory above it,
/// follows the file, and each three-way patch reads it where the target branch holds it: an edit
/// of a file the target moves, or moves alike, gets the patch of the edit where the move put the
/// file, and a move both make with no edit gets no patch. The branch diff's patches, with and
/// without auto-resolve, are those of the three-way file diff.
#[tokio::test]
async fn three_way_patches_follow_a_file_the_target_branch_moves() {
    type Case = (
        &'static str,
        &'static [Edit],
        &'static [Edit],
        &'static str,
        bool,
    );
    let cases: [Case; 4] = [
        (
            "file_moved_by_target",
            &[Edit::Write("a.txt", LINES_FIRST_EDITED)],
            &[Edit::Move("a.txt", "b.txt")],
            "b.txt",
            true,
        ),
        (
            "directory_moved_by_target",
            &[Edit::Write("d/a.txt", LINES_FIRST_EDITED)],
            &[Edit::Move("d", "e")],
            "e/a.txt",
            true,
        ),
        (
            "file_moved_alike_and_edited",
            &[
                Edit::Write("a.txt", LINES_FIRST_EDITED),
                Edit::Move("a.txt", "b.txt"),
            ],
            &[Edit::Move("a.txt", "b.txt")],
            "b.txt",
            true,
        ),
        (
            "file_moved_alike",
            &[Edit::Move("a.txt", "b.txt")],
            &[Edit::Move("a.txt", "b.txt")],
            "b.txt",
            false,
        ),
    ];
    for (name, feature_edits, main_edits, path, patched) in cases {
        run(name, &["seed.txt"], async move |instance| {
            commit_edits(
                &instance,
                &[Edit::Write("a.txt", LINES), Edit::Write("d/a.txt", LINES)],
                "Base",
            )
            .await;
            create_branch(&instance, "feature").await;
            let feature = commit_edits(&instance, feature_edits, "Feature").await;
            switch_to(&instance, branch::DEFAULT_DEFAULT_NAME).await;
            let main = commit_edits(&instance, main_edits, "Main").await;

            let patch = file_diff3_patch(&instance, feature, main, path).await;
            assert_eq!(
                patch.is_some_and(|patch| patch.contains("-one\n+ONE\n")),
                patched,
                "{name}"
            );
            assert_branch_diff_patches_are_the_file_diff3_patches(&instance, feature, main).await;
            assert_auto_resolved_branch_diff_patches_are_the_file_diff3_patches(
                &instance, feature, main,
            )
            .await;
        })
        .await;
    }
}

/// A delete by the source branch of a file the target branch moves conflicts where the move put
/// the file, and its three-way patch reads the base where the base holds the file: the merge of
/// the delete into the moved file. The branch diff's patches, with and without auto-resolve, are
/// those of the three-way file diff.
#[tokio::test]
async fn a_three_way_patch_of_a_delete_of_a_file_the_target_branch_moves_merges_the_delete() {
    run("delete_of_moved_file", &["a.txt"], async |instance| {
        commit_edits(&instance, &[Edit::Write("a.txt", LINES)], "Base").await;
        create_branch(&instance, "feature").await;
        let feature = commit_edits(&instance, &[Edit::Delete("a.txt")], "Feature").await;
        switch_to(&instance, branch::DEFAULT_DEFAULT_NAME).await;
        let main = commit_edits(&instance, &[Edit::Move("a.txt", "b.txt")], "Main").await;

        let patch = file_diff3_patch(&instance, feature, main, "b.txt")
            .await
            .expect("a patch of the moved file");
        assert!(patch.contains("-one\n"), "{patch}");
        let events =
            assert_branch_diff_patches_are_the_file_diff3_patches(&instance, feature, main).await;
        assert!(
            events.contains(&Sent::Listed("conflict", "b.txt".to_string())),
            "{events:#?}"
        );
        assert_auto_resolved_branch_diff_patches_are_the_file_diff3_patches(
            &instance, feature, main,
        )
        .await;
    })
    .await;
}

/// With auto-resolve, a branch diff with patches sends for a move both branches make, each editing
/// another line, the patch of the merge of the two edits where the move put the file: the hunks of
/// the clean merge a three-way file diff sends for the conflict.
#[tokio::test]
async fn an_auto_resolved_move_both_branches_make_gets_the_patch_of_its_merge() {
    run("auto_resolved_move", &["a.txt"], async |instance| {
        commit_edits(&instance, &[Edit::Write("a.txt", LINES)], "Base").await;
        create_branch(&instance, "feature").await;
        let feature = commit_edits(
            &instance,
            &[
                Edit::Write("a.txt", LINES_FIRST_EDITED),
                Edit::Move("a.txt", "b.txt"),
            ],
            "Feature",
        )
        .await;
        switch_to(&instance, branch::DEFAULT_DEFAULT_NAME).await;
        let main = commit_edits(
            &instance,
            &[
                Edit::Write("a.txt", LINES_LAST_EDITED),
                Edit::Move("a.txt", "b.txt"),
            ],
            "Main",
        )
        .await;

        let events = branch_diff(&instance, true, Some(OPTIONS[0])).await;
        assert!(
            events.contains(&Sent::Listed("change", "b.txt".to_string())),
            "{events:#?}"
        );
        let sent = patches(&events);
        let [Sent::Patch(path, LoreFileAction::Keep, patch)] = &sent[..] else {
            panic!("{events:#?}");
        };
        assert_eq!(path, "b.txt");
        let expected = file_diff3_patch(&instance, feature, main, "b.txt")
            .await
            .expect("a patch of the conflict");
        assert_eq!(hunks(patch), hunks(&expected), "{patch}");
    })
    .await;
}

/// The node of the file at `path` in `state`, with its node block, which the caller holds so that
/// reading the node decodes nothing.
async fn held_node(
    instance: &Instance,
    state: &Arc<state::State>,
    path: &str,
) -> (lore_revision::node::NodeID, impl Sized) {
    let repository = instance.repository.clone();
    let node = state
        .locate_node(repository.clone(), path)
        .await
        .and_then(|found| found.into_own_node())
        .expect("the revision holds the file");
    let block = state
        .block(repository, NodeBlock::index(node))
        .await
        .expect("the file's node block");
    (node, block)
}

/// The three-way patch of a change only the source branch makes reads the content of the base and
/// of the source branch's file, and not the target branch's, which holds the base's.
#[tokio::test]
async fn a_three_way_patch_of_a_change_one_branch_makes_reads_two_sides() {
    run("three_way_patch_reads", &["seed.txt"], async |instance| {
        let text = LINES.repeat(400);
        let edited = format!("{LINES_FIRST_EDITED}{text}");
        write(&instance, "text.txt", &text);
        let base = stage_and_commit(&instance, &instance.path, "Base").await;
        create_branch(&instance, "feature").await;
        write(&instance, "text.txt", &edited);
        let feature = stage_and_commit(&instance, &instance.path, "Feature").await;
        switch_to(&instance, branch::DEFAULT_DEFAULT_NAME).await;
        let main = commit_edits(&instance, &[Edit::Write("other.txt", "other\n")], "Main").await;
        let id = async |name: &str| {
            branch::resolve(instance.repository.clone(), name)
                .await
                .expect("the branch")
                .id
        };
        let diff = branch::diff3_collect(
            instance.repository.clone(),
            id("feature").await,
            feature,
            id(branch::DEFAULT_DEFAULT_NAME).await,
            main,
            None,
            false,
            false,
        )
        .await
        .expect("the branch diff");
        let change = diff
            .changes
            .iter()
            .find(|change| change.path().as_str() == "text.txt")
            .expect("the diff lists the file")
            .clone();
        let [state_base, state_feature, state_main] = [
            revision_state(&instance, base).await,
            revision_state(&instance, feature).await,
            revision_state(&instance, main).await,
        ];
        let mut held = Vec::new();
        let mut reads = Vec::new();
        for state in [&state_base, &state_feature, &state_main] {
            let (node, block) = held_node(&instance, state, "text.txt").await;
            held.push(block);
            let (read, decodes) = decoding(file::diff::read_node_content(
                instance.repository.clone(),
                state,
                node,
                &RelativePath::new_from_initial_path("text.txt").expect("a valid path"),
            ))
            .await;
            read.expect("the file reads");
            reads.push(decodes);
        }
        assert!(reads.iter().all(|&decodes| decodes > 0), "{reads:?}");

        let repository = instance.repository.clone();
        let (read, decodes) = decoding(file::diff::emit_diff3_changes(
            repository,
            &state_main,
            DiffSide::Revision(&state_feature),
            &state_base,
            std::slice::from_ref(&change),
            &[],
            OPTIONS[0],
        ))
        .await;
        read.expect("the patch");
        assert_eq!(decodes, reads[0] + reads[1], "{reads:?}");
        drop(held);
    })
    .await;
}

/// `changes`, each side standing at `elsewhere/` followed by its own path, where neither revision
/// holds a file.
fn respelled(changes: &mut [lore_revision::change::NodeChange]) {
    for change in changes {
        for side in [&mut change.from, &mut change.to] {
            side.mapping.path =
                RelativePath::new_from_initial_path(format!("elsewhere/{}", side.mapping.path))
                    .expect("a repository path");
        }
    }
}

/// A two-way patch and a three-way patch read each side from the node its change holds, not from
/// the file at the change's path: changes respelled to paths neither revision holds get the patches
/// of their nodes, at those paths.
#[tokio::test]
async fn patches_read_each_side_from_the_node_its_change_holds() {
    run("patches_read_nodes", &["kept.txt"], async |instance| {
        let base = commit_edits(&instance, &[Edit::Write("kept.txt", LINES)], "Base").await;
        let edited = commit_edits(
            &instance,
            &[Edit::Write("kept.txt", LINES_FIRST_EDITED)],
            "Edited",
        )
        .await;
        let [state_base, state_edited] = [
            revision_state(&instance, base).await,
            revision_state(&instance, edited).await,
        ];
        let mut changes = state::diff_collect(
            instance.repository.clone(),
            state_base.clone(),
            instance.repository.clone(),
            state_edited.clone(),
            None,
            FilterMode::Full,
        )
        .await
        .expect("the edited revision's changes");
        respelled(&mut changes);

        let patched = |events: Vec<Sent>| {
            let sent = patches(&events);
            assert!(
                matches!(&sent[..], [Sent::Patch(path, LoreFileAction::Keep, patch)]
                    if path == "elsewhere/kept.txt" && patch.contains("-one\n+ONE\n")),
                "{events:#?}"
            );
        };
        let (repository, source, target, two_way) = (
            instance.repository.clone(),
            state_base.clone(),
            state_edited.clone(),
            changes.clone(),
        );
        patched(
            sent(async move {
                file::diff::emit_unified_diffs(
                    repository,
                    &source,
                    DiffSide::Revision(&target),
                    &two_way,
                    &[],
                    OPTIONS[0],
                )
                .await
            })
            .await,
        );
        let repository = instance.repository.clone();
        patched(
            sent(async move {
                file::diff::emit_diff3_changes(
                    repository,
                    &state_base,
                    DiffSide::Revision(&state_edited),
                    &state_base,
                    &changes,
                    &[],
                    OPTIONS[0],
                )
                .await
            })
            .await,
        );
    })
    .await;
}

/// A patch whose read of one side fails while the read of another runs fails once that read has
/// ended, and with the failed read's error, whichever side fails: the read of the side a dropped
/// node block holds fails at once, while the other side's read is held.
#[tokio::test]
async fn a_patch_whose_side_read_fails_ends_once_every_other_read_has() {
    for fails_from in [false, true] {
        run(
            "patch_read_fails_beside",
            &["seed.txt"],
            async move |instance| {
                for index in 0..BLOCK_NODE_COUNT {
                    write(&instance, &format!("dir/{index}"), "text\n");
                }
                let base = stage_and_commit(&instance, &instance.path, "Filled").await;
                for index in 0..BLOCK_NODE_COUNT {
                    write(&instance, &format!("dir/{index}"), "edited\n");
                }
                let edited = stage_and_commit(&instance, &instance.path, "Edited").await;
                let mut changes = state::diff_collect(
                    instance.repository.clone(),
                    revision_state(&instance, base).await,
                    instance.repository.clone(),
                    revision_state(&instance, edited).await,
                    None,
                    FilterMode::Full,
                )
                .await
                .expect("the edited revision's changes");
                changes.retain(|change| NodeBlock::index(change.to.mapping.node) == 1);
                changes.truncate(1);
                assert_eq!(changes.len(), 1);
                let failing = if fails_from { base } else { edited };
                let (blocks, _file_metadata) = revision_state(&instance, failing)
                    .await
                    .block_address_lists(instance.repository.clone())
                    .await
                    .expect("the block address lists are held locally");
                drop_fragment(&instance.repository, blocks.as_type_slice::<Hash>()[1]).await;
                let (state_base, state_edited) = (
                    revision_state(&instance, base).await,
                    revision_state(&instance, edited).await,
                );
                let held =
                    RelativePath::new_from_initial_path("held.txt").expect("a repository path");
                let change = &mut changes[0];
                change.from.mapping.state = state_base.clone();
                change.to.mapping.state = state_edited.clone();
                if fails_from {
                    change.to.mapping.path = held.clone();
                } else {
                    change.from.mapping.path = held.clone();
                }

                let (reached, mut steps) = tokio::sync::mpsc::unbounded_channel();
                let _hold = lore_revision::test_util::hold_reads(instance.repository.id, reached);
                let repository = instance.repository.clone();
                let patch = lore_base::lore_spawn!(async move {
                    file::diff::emit_unified_diffs(
                        repository,
                        &state_base,
                        DiffSide::Revision(&state_edited),
                        &changes,
                        &[],
                        OPTIONS[0],
                    )
                    .await
                });
                let mut held_read = None;
                for _ in 0..2 {
                    let (step, answer) = steps.recv().await.expect("a read reaches its step");
                    match step {
                        lore_revision::test_util::ReadStep::PatchSide(path) if path == held => {
                            held_read = Some(answer);
                        }
                        _ => answer.send(()).expect("the read waits"),
                    }
                }
                let held_read = held_read.expect("the held side's read");
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
                assert!(!patch.is_finished(), "fails from {fails_from}");
                held_read.send(()).expect("the held read waits");
                let err = patch
                    .await
                    .expect("the patch task")
                    .expect_err("the failed read fails the patch");
                assert!(err.is_address_not_found(), "{err:?}");
            },
        )
        .await;
    }
}

/// A rename of a directory in case only, which a walk reports as a move of the directory, gets no
/// patch of its own in a two-way or a three-way patch, and the diffs succeed.
#[tokio::test]
async fn a_directory_renamed_in_case_gets_no_patch_of_its_own() {
    run("directory_case_rename", &["seed.txt"], async |instance| {
        let base = commit_edits(&instance, &[Edit::Write("d/a.txt", LINES)], "Base").await;
        create_branch(&instance, "feature").await;
        let feature = commit_edits(&instance, &[Edit::Move("d", "D")], "Feature").await;
        switch_to(&instance, branch::DEFAULT_DEFAULT_NAME).await;
        let main = commit_edits(&instance, &[Edit::Write("other.txt", "other\n")], "Main").await;

        let two_way =
            file_diff_patches(&instance, base, feature, Vec::new(), false, OPTIONS[0]).await;
        assert!(
            two_way
                .iter()
                .all(|patch| !matches!(patch, Sent::Patch(path, ..) if path == "D")),
            "{two_way:#?}"
        );
        let events = sent(revision::diff::diff_with_patches_boxed(
            instance.repository.clone(),
            base,
            feature,
            None,
            FilterMode::View,
            OPTIONS[0],
        ))
        .await;
        assert_eq!(patches(&events), two_way);
        assert_branch_diff_patches_are_the_file_diff3_patches(&instance, feature, main).await;
    })
    .await;
}

/// A binary file one branch changes only the executable bit of, while the other edits it, gets no
/// three-way patch: merging the bit leaves the other branch's content as it is.
#[cfg(unix)]
#[tokio::test]
async fn a_binary_file_one_branch_changes_only_the_mode_of_gets_no_three_way_patch() {
    run("binary_mode_only", &["seed.txt"], async |instance| {
        write_png(&instance, "image.png", 64, 0);
        stage_and_commit(&instance, &instance.path, "Base").await;
        create_branch(&instance, "feature").await;
        let feature = commit_edits(&instance, &[Edit::Chmod("image.png", true)], "Feature").await;
        switch_to(&instance, branch::DEFAULT_DEFAULT_NAME).await;
        write_png(&instance, "image.png", 64, 1);
        let main = stage_and_commit(&instance, &instance.path, "Main").await;

        assert_eq!(
            file_diff3_patch(&instance, feature, main, "image.png").await,
            None
        );
        assert_branch_diff_patches_are_the_file_diff3_patches(&instance, feature, main).await;
    })
    .await;
}

/// A binary file the source branch edits, while the target branch changes only its executable bit,
/// gets the binary marker as its three-way patch: merging brings the source branch's content.
#[cfg(unix)]
#[tokio::test]
async fn a_binary_file_the_source_edits_and_the_target_changes_the_mode_of_gets_the_marker() {
    run("binary_mode_on_target", &["seed.txt"], async |instance| {
        write_png(&instance, "image.png", 64, 0);
        stage_and_commit(&instance, &instance.path, "Base").await;
        create_branch(&instance, "feature").await;
        write_png(&instance, "image.png", 64, 1);
        let feature = stage_and_commit(&instance, &instance.path, "Feature").await;
        switch_to(&instance, branch::DEFAULT_DEFAULT_NAME).await;
        let main = commit_edits(&instance, &[Edit::Chmod("image.png", true)], "Main").await;

        assert_eq!(
            file_diff3_patch(&instance, feature, main, "image.png").await,
            Some("Binary files differ\n".to_string())
        );
        assert_branch_diff_patches_are_the_file_diff3_patches(&instance, feature, main).await;
    })
    .await;
}
