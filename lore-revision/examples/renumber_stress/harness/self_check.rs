// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
//! The `self-check` mode: checks of the harness each fed a bad case it must report and a good case
//! it must pass, so a check that stops firing fails here rather than leaving a run clean.

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::collections::HashMap;

use lore_base::types::Hash;
use lore_revision::branch::DEFAULT_DEFAULT_NAME;
use lore_revision::change::FileAction;
use lore_revision::interface::LoreFileAction;
use lore_revision::node::NodeID;
use lore_revision::node::ROOT_NODE;

use super::checks;
use super::checks::HistoryEntry;
use super::checks::StoredTrees;
use super::checks::Violations;
use super::checks::WeaveExceptions;
use super::coverage::Coverage;
use super::coverage::Shortfall;
use super::history::Revisions;
use super::instance::Instance;
use super::model::File;
use super::model::Tree;
use super::observe::Observed;
use super::observe::Walk;

/// Runs every self-check, printing `SELF-CHECK <name> ok` or `SELF-CHECK <name> failed: <why>` for
/// each. Answers how many failed.
pub async fn run() -> usize {
    let results = [
        ("shortfalls", shortfalls()),
        ("walk", walk()),
        ("history", history()),
        ("weave", weave().await),
        ("weave merge", weave_merge().await),
    ];
    let mut failed = 0;
    for (name, result) in results {
        match result {
            Ok(()) => println!("SELF-CHECK {name} ok"),
            Err(why) => {
                failed += 1;
                println!("SELF-CHECK {name} failed: {why}");
            }
        }
    }
    failed
}

/// Checks that `violations` kept findings of the classes `expected`, in that order, for the case
/// `case` names.
fn expect(case: &str, violations: &Violations, expected: &[&str]) -> Result<(), String> {
    if violations.classes() == expected {
        Ok(())
    } else {
        Err(format!(
            "{case}: expected {expected:?}, found {:?}",
            violations.classes()
        ))
    }
}

/// The shortfalls every mode reports as it records them: a neighbor that took another slot than
/// the one left for it is a `coverage` violation, and a renumbering left out because no block could
/// give it a slot is a shortfall and no violation, both counted.
fn shortfalls() -> Result<(), String> {
    let mut coverage = Coverage::default();
    let mut violations = Violations::kept();
    coverage.fall_short(
        "reuse missed".to_string(),
        Shortfall {
            detail: "the neighbor took another slot than the one left for it".to_string(),
            no_free_slot: false,
        },
        &mut violations,
    );
    coverage.fall_short(
        "skipped SameBlock".to_string(),
        Shortfall {
            detail: "the renumbering was left out, as its block could give up no slot".to_string(),
            no_free_slot: true,
        },
        &mut violations,
    );
    expect(
        "a wrong slot and no free slot",
        &violations,
        &["coverage", "shortfall"],
    )?;
    let counted = (
        coverage.count_of("reuse missed"),
        coverage.count_of("skipped SameBlock"),
    );
    if counted != (1, 1) {
        return Err(format!("counted {counted:?}"));
    }
    Ok(())
}

/// The walk of a tree whose directory `a` holds `b`, beside a file, and of the same tree where `b`
/// also holds `a` again: it ends, having listed each directory once, and reports no node met again
/// in the first and `a`, met again at `a/b/a`, in the second, a `structure` violation.
fn walk() -> Result<(), String> {
    let (a, b, file): (NodeID, NodeID, NodeID) = (1, 2, 3);
    for (looped, repeats) in [(false, Vec::new()), (true, vec![(a, "a/b/a".to_string())])] {
        let children: HashMap<NodeID, Vec<(NodeID, &str, bool)>> = HashMap::from([
            (ROOT_NODE, vec![(a, "a", true), (file, "f.txt", false)]),
            (a, vec![(b, "b", true)]),
            (
                b,
                if looped {
                    vec![(a, "a", true)]
                } else {
                    Vec::new()
                },
            ),
        ]);
        let mut walk = Walk::default();
        let mut listed = 0;
        while let Some((directory, prefix)) = walk.next_directory() {
            listed += 1;
            if listed > children.len() {
                return Err(format!(
                    "looped {looped}: the walk listed {listed} directories of a tree of {}",
                    children.len()
                ));
            }
            for &(child, name, is_directory) in &children[&directory] {
                walk.visit(child, &Walk::child_path(&prefix, name), is_directory);
            }
        }
        if listed != children.len() || walk.repeats != repeats {
            return Err(format!(
                "looped {looped}: the walk listed {listed} directories and met again {:?}",
                walk.repeats
            ));
        }
        let observed = Observed {
            repeats: walk.repeats,
            ..Observed::default()
        };
        let mut violations = Violations::kept();
        observed.report_repeats("a walk", &mut violations);
        let expected: &[&str] = if looped { &["structure"] } else { &[] };
        expect(&format!("looped {looped}"), &violations, expected)?;
    }
    Ok(())
}

/// The history of a file at a merge whose delta records it though the merge leaves it as its first
/// parent holds it: one keep at the path the model holds it at is left out, and a second entry at
/// the merge, a move, a keep from another path or a keep at another path is a `history` violation.
fn history() -> Result<(), String> {
    const KEY: u32 = 1;
    let tree = Tree {
        files: BTreeMap::from([(
            "a/f.txt".to_string(),
            File {
                key: KEY,
                version: 0,
            },
        )]),
    };
    let (first, merge) = (Hash::from([1; 32]), Hash::from([2; 32]));
    let mut revisions = Revisions::default();
    let base = revisions.push(first, tree.clone(), None, None);
    let merged = revisions.push(merge, tree, Some(base), Some(base));
    revisions.recorded[merged].recorded_tracked.insert(KEY);
    let action = |action: FileAction| LoreFileAction::from(action) as u32;
    let added: HistoryEntry = (
        first,
        action(FileAction::Add),
        "a/f.txt".to_string(),
        String::new(),
    );
    let kept: HistoryEntry = (
        merge,
        action(FileAction::Keep),
        "a/f.txt".to_string(),
        String::new(),
    );
    let mut violations = Violations::kept();
    let left = revisions.without_tracked_unchanged(
        KEY,
        vec![kept.clone(), added.clone()],
        "one keep",
        &mut violations,
    );
    expect("one keep", &violations, &[])?;
    if left != [added.clone()] {
        return Err(format!("one keep: left {left:?}"));
    }
    let bad: [(&str, Vec<HistoryEntry>); 4] = [
        ("two keeps", vec![kept.clone(), kept.clone(), added.clone()]),
        (
            "a move",
            vec![
                (
                    merge,
                    action(FileAction::Move),
                    "a/f.txt".to_string(),
                    "a/g.txt".to_string(),
                ),
                added.clone(),
            ],
        ),
        (
            "a keep from another path",
            vec![
                (
                    merge,
                    action(FileAction::Keep),
                    "a/f.txt".to_string(),
                    "a/g.txt".to_string(),
                ),
                added.clone(),
            ],
        ),
        (
            "a keep at another path",
            vec![
                (
                    merge,
                    action(FileAction::Keep),
                    "a/g.txt".to_string(),
                    String::new(),
                ),
                added,
            ],
        ),
    ];
    for (case, found) in bad {
        let mut violations = Violations::kept();
        revisions.without_tracked_unchanged(KEY, found, case, &mut violations);
        expect(case, &violations, &["history"])?;
    }
    Ok(())
}

/// The weave check of a revision that adds a file: with no history pointer the file passes, and
/// pointing on either line to a revision, as a file that kept the history of the slot it took
/// would, it is a `weave` violation.
async fn weave() -> Result<(), String> {
    let instance = Instance::create("renumber-self-check").await;
    instance.write("a/f.txt", "added\n");
    instance.stage_all().await;
    let revision = commit(&instance, "Add").await?;
    let observed = instance.observe(revision).await;
    let expected: [BTreeMap<String, Hash>; 2] = Default::default();
    let exceptions = WeaveExceptions {
        added: BTreeSet::from(["a/f.txt".to_string()]),
        ..WeaveExceptions::default()
    };
    let expectations = (&expected, &exceptions);
    expect(
        "no pointer",
        &weave_violations(&instance, &observed, expectations).await,
        &[],
    )?;
    for line in 0..2 {
        let mut stale = observed.clone();
        stale
            .nodes
            .get_mut("a/f.txt")
            .ok_or("the revision holds no a/f.txt")?
            .history
            .revision[line] = revision;
        expect(
            &format!("a pointer on line {line}"),
            &weave_violations(&instance, &stale, expectations).await,
            &["weave"],
        )?;
    }
    Ok(())
}

/// The weave check of a merge that adds a file from its second parent: pointing to no revision on
/// the first-parent line and to the merged branch's revision that added it on the second-parent
/// line, the file passes, and pointing on the first-parent line where another file's pointer does
/// there, as a file that kept the first-parent pointer of the slot's previous file would, or where
/// its own second-parent pointer does, it is a `weave` violation.
async fn weave_merge() -> Result<(), String> {
    let instance = Instance::create("renumber-self-check-merge").await;
    instance.write("base.txt", "base\n");
    instance.stage_all().await;
    commit(&instance, "Base").await?;
    instance.create_branch("source").await;
    instance.write("a/f.txt", "added\n");
    instance.stage_all().await;
    let added = commit(&instance, "Add").await?;
    instance.switch_to(DEFAULT_DEFAULT_NAME).await;
    instance.write("base.txt", "edited\n");
    instance.stage_all().await;
    commit(&instance, "Edit").await?;
    instance
        .merge_staged("source")
        .await
        .map_err(|error| format!("the merge failed: {error:?}"))?;
    let merge = commit(&instance, "Merge").await?;
    let observed = instance.observe(merge).await;
    let expected: [BTreeMap<String, Hash>; 2] = [
        BTreeMap::new(),
        BTreeMap::from([("a/f.txt".to_string(), added)]),
    ];
    let added_paths = BTreeSet::from(["a/f.txt".to_string()]);
    let exceptions = WeaveExceptions {
        added: added_paths.clone(),
        added_from_second_parent: added_paths,
        ..WeaveExceptions::default()
    };
    let expectations = (&expected, &exceptions);
    expect(
        "no first-parent pointer",
        &weave_violations(&instance, &observed, expectations).await,
        &[],
    )?;
    let previous = observed
        .nodes
        .get("base.txt")
        .ok_or("the merge holds no base.txt")?
        .history;
    let own = observed
        .nodes
        .get("a/f.txt")
        .ok_or("the merge holds no a/f.txt")?
        .history;
    for (case, revision, node) in [
        (
            "base.txt's first-parent pointer",
            previous.revision[0],
            previous.node[0],
        ),
        (
            "its own second-parent pointer",
            own.revision[1],
            own.node[1],
        ),
    ] {
        let mut stale = observed.clone();
        let history = &mut stale
            .nodes
            .get_mut("a/f.txt")
            .ok_or("the merge holds no a/f.txt")?
            .history;
        history.revision[0] = revision;
        history.node[0] = node;
        expect(
            &format!("{case} on the first-parent line"),
            &weave_violations(&instance, &stale, expectations).await,
            &["weave"],
        )?;
    }
    Ok(())
}

/// Commits what `instance` stages with `message`, answering the revision.
async fn commit(instance: &Instance, message: &str) -> Result<Hash, String> {
    instance
        .commit(message)
        .await
        .map_err(|error| format!("the commit of {message:?} failed: {error:?}"))
}

/// What the weave check reports of `observed`, a tree of `instance`'s repository, with the
/// pointers `expected` and the files `exceptions` reads apart ([`checks::weave`]).
async fn weave_violations(
    instance: &Instance,
    observed: &Observed,
    (expected, exceptions): (&[BTreeMap<String, Hash>; 2], &WeaveExceptions),
) -> Violations {
    let mut violations = Violations::kept();
    checks::weave(
        "self-check",
        &instance.repository,
        observed,
        (expected, exceptions),
        &mut StoredTrees::default(),
        &mut violations,
    )
    .await;
    violations
}
