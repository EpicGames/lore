// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
// Fixtures build filesystem state directly; what these test is how the helpers read it.
#![allow(clippy::disallowed_methods)]

#[cfg(target_os = "linux")]
use std::fs::Metadata;
use std::path::Path;
use std::sync::Arc;

use lore_revision::fs::filesystem_provider::InstanceWriteOperationImpl;
use lore_revision::node::NodeFileMode;
use lore_revision::util::fs::*;
use lore_revision::util::path::DepthPath;
use lore_revision::util::path::RelativePath;

use crate::helper::case_insensitive;

fn temp_dir() -> lore_base::test_util::TempDir {
    lore_base::test_util::TempDir::new("lore-fs-test-")
}

/// A path of `depth` components, each named for its level.
fn nested_path(depth: usize) -> RelativePath {
    let path = (1..=depth)
        .map(|level| format!("level{level}"))
        .collect::<Vec<_>>()
        .join("/");
    std::str::FromStr::from_str(path.as_str()).expect("relative path")
}

/// Resolving a path the filesystem holds costs one lookup however deep it is: the path
/// is read whole and its components are not walked. A per-component walk reintroduced
/// here would show as a count that grows with the depth asked about.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn a_held_path_is_looked_up_once_however_deep() {
    use lore_revision::fs::filesystem_provider::FilesystemProvider;

    use crate::fs::filesystem_provider::TestFilesystemProvider;

    for depth in [1usize, 9] {
        let filesystem = Arc::new(TestFilesystemProvider::holding_every_path());
        let operation = FilesystemProvider::begin_operation(filesystem.as_ref())
            .await
            .expect("beginning an operation");
        let asked = nested_path(depth);

        let (resolved, info) = filesystem_path_and_info(&operation, "", &asked, None)
            .await
            .expect("a held path must resolve");

        assert_eq!(resolved.as_str(), asked.as_str());
        assert!(
            info.is_some(),
            "the lookup that settled the path answers for it"
        );
        assert_eq!(
            1,
            filesystem.file_infos(),
            "a path at depth {depth} must cost one lookup"
        );
        assert_eq!(
            0,
            filesystem.name_lookups(),
            "no component was resolved on its own"
        );
        assert_eq!(0, filesystem.directory_reads(), "no directory was read");
    }
}

/// A path the filesystem does not hold falls back to resolving a component at a time,
/// which is the only path that reads per component. It stops at the first component that
/// is not there, so that cost does not grow with the depth asked about either.
#[tokio::test]
async fn a_path_that_is_not_there_stops_at_its_first_component() {
    use lore_revision::fs::filesystem_provider::FilesystemProvider;

    use crate::fs::filesystem_provider::TestFilesystemProvider;

    for depth in [1usize, 9] {
        let filesystem = Arc::new(TestFilesystemProvider::new());
        let operation = FilesystemProvider::begin_operation(filesystem.as_ref())
            .await
            .expect("beginning an operation");

        assert!(
            filesystem_path_and_info(&operation, "", &nested_path(depth), None)
                .await
                .is_err(),
            "a path no component of which is there must not resolve"
        );
        assert_eq!(
            1,
            filesystem.name_lookups(),
            "a path at depth {depth} must stop at its first component"
        );
        assert_eq!(1, filesystem.directory_reads(), "one directory settles it");
    }
}

/// An operation over the OS filesystem, which is what the resolver reads through.
async fn os_operation(root: &Path) -> Arc<InstanceWriteOperationImpl> {
    lore_revision::fs::filesystem_provider::FilesystemProvider::begin_operation(
        &lore_revision::fs::os::OsFilesystem::new(root),
    )
    .await
    .expect("beginning an operation over the OS filesystem")
}

#[test]
fn a_sole_variation_is_the_spelling_to_take() {
    let held = vec!["Assets".to_string()];
    assert_eq!(Some("Assets"), spelling_to_take(&held, "assets"));
}

/// The spelling asked for wins over its neighbours, which is what keeps a collision between
/// two variations from reading as an ambiguity for a caller that named one of them.
#[test]
fn the_spelling_asked_for_wins_over_a_coexisting_variation() {
    let held = vec!["Assets".to_string(), "assets".to_string()];
    assert_eq!(Some("assets"), spelling_to_take(&held, "assets"));
}

/// Several variations, none of them the one asked for, is the ambiguity the caller forks on.
#[test]
fn coexisting_variations_the_caller_did_not_name_are_no_answer() {
    let held = vec!["Assets".to_string(), "ASSETS".to_string()];
    assert_eq!(None, spelling_to_take(&held, "assets"));
}

#[test]
fn a_directory_holding_no_spelling_is_no_answer() {
    assert_eq!(None, spelling_to_take(&[], "assets"));
}

fn depth_paths(paths: &[&str]) -> Vec<DepthPath> {
    paths
        .iter()
        .map(|path| DepthPath::new((*path).to_string()))
        .collect()
}

/// A variation held beside the spelling asked for does not disturb resolving it. Where the
/// platform settles the lookup this never reads the directory; where it declines,
/// [`spelling_to_take`] answers the same. Only a case-sensitive filesystem can hold the two
/// directories this needs.
#[tokio::test]
async fn path_resolves_a_leaf_whose_case_variation_coexists() {
    let dir = temp_dir();
    if case_insensitive(dir.path()) {
        return;
    }
    let operation = os_operation(dir.path()).await;
    std::fs::create_dir(dir.path().join("Assets")).expect("create dir");
    std::fs::create_dir(dir.path().join("assets")).expect("create variation");

    let asked: RelativePath = std::str::FromStr::from_str("assets").expect("relative path");
    assert_eq!(
        "assets",
        filesystem_path(&operation, "", &asked, None)
            .await
            .expect("the spelling asked for must settle the directory")
            .as_str()
    );
}

/// A path the file system holds under two spellings, none of them the one asked for, is refused as
/// ambiguous, at the leaf and at a directory above a path both spellings hold, and the error names
/// the path asked for. Only a case-sensitive filesystem can hold the two spellings.
#[tokio::test]
async fn a_path_held_under_two_other_spellings_is_ambiguous() {
    let dir = temp_dir();
    if case_insensitive(dir.path()) {
        return;
    }
    let operation = os_operation(dir.path()).await;
    for directory in ["Assets", "ASSETS"] {
        std::fs::create_dir_all(dir.path().join(directory).join("Rock.mesh"))
            .expect("create a spelling");
    }
    std::fs::write(dir.path().join("Assets/Rock.mesh/a.txt"), b"a").expect("write");
    std::fs::write(dir.path().join("ASSETS/Rock.mesh/a.txt"), b"a").expect("write");

    for asked in ["assets", "assets/Rock.mesh/a.txt"] {
        let path: RelativePath = std::str::FromStr::from_str(asked).expect("relative path");
        let err = filesystem_path(&operation, "", &path, None)
            .await
            .expect_err("two spellings, neither asked for, are ambiguous");
        assert_eq!(ambiguous_path(&err), Some(asked), "{asked}: {err}");
    }
}

/// A path the file system holds under two spellings below one spelling of a directory, where
/// another spelling of the directory holds nothing of it, is refused as ambiguous, not as missing.
#[tokio::test]
async fn a_path_held_under_two_spellings_below_one_spelling_of_its_directory_is_ambiguous() {
    let dir = temp_dir();
    if case_insensitive(dir.path()) {
        return;
    }
    let operation = os_operation(dir.path()).await;
    std::fs::create_dir_all(dir.path().join("Assets")).expect("create a spelling");
    std::fs::create_dir_all(dir.path().join("ASSETS")).expect("create a spelling");
    std::fs::write(dir.path().join("ASSETS/Rock.mesh"), b"a").expect("write");
    std::fs::write(dir.path().join("ASSETS/ROCK.MESH"), b"a").expect("write");

    let asked = "assets/rock.mesh";
    let path: RelativePath = std::str::FromStr::from_str(asked).expect("relative path");
    let err = filesystem_path(&operation, "", &path, None)
        .await
        .expect_err("two spellings, neither asked for, are ambiguous");
    assert_eq!(ambiguous_path(&err), Some(asked), "{err}");
}

/// A path one spelling of a directory holds once, where another spelling of that directory holds it
/// under two spellings, none of them the one asked for, is refused as ambiguous as a whole: the
/// ambiguity below one spelling fails the path even though the other settles it.
#[tokio::test]
async fn an_ambiguity_below_one_spelling_fails_the_path_another_spelling_holds_once() {
    let dir = temp_dir();
    if case_insensitive(dir.path()) {
        return;
    }
    let operation = os_operation(dir.path()).await;
    for file in ["ASSETS/rock.mesh", "Assets/ROCK.mesh", "Assets/Rock.MESH"] {
        let path = dir.path().join(file);
        std::fs::create_dir_all(path.parent().expect("a parent")).expect("create a spelling");
        std::fs::write(path, b"a").expect("write");
    }

    let asked = "assets/rock.mesh";
    let path: RelativePath = std::str::FromStr::from_str(asked).expect("relative path");
    let err = filesystem_path(&operation, "", &path, None)
        .await
        .expect_err("the ambiguity below one spelling fails the path");
    assert_eq!(ambiguous_path(&err), Some(asked), "{err}");
}

/// The path an [`AmbiguousSpelling`] error names, `None` for any other error.
fn ambiguous_path(err: &std::io::Error) -> Option<&str> {
    err.get_ref()?
        .downcast_ref::<AmbiguousSpelling>()
        .map(|ambiguous| ambiguous.0.as_str())
}

/// The path already in the case the filesystem holds it in - the case
/// [`filesystem_path`] is built around - comes back unchanged.
#[tokio::test]
async fn path_resolves_a_path_already_in_the_case_on_disk() {
    let dir = temp_dir();
    let operation = os_operation(dir.path()).await;
    let nested = dir.path().join("Assets").join("Meshes");
    std::fs::create_dir_all(&nested).expect("create dirs");
    std::fs::write(nested.join("Rock.mesh"), b"").expect("write file");

    let asked: RelativePath =
        std::str::FromStr::from_str("Assets/Meshes/Rock.mesh").expect("relative path");
    let (resolved, info) = filesystem_path_and_info(&operation, "", &asked, None)
        .await
        .expect("the path must resolve");
    assert_eq!(resolved.as_str(), "Assets/Meshes/Rock.mesh");
    assert_eq!(
        info.is_some(),
        cfg!(target_os = "linux"),
        "the metadata comes back from the platforms that settle the path by reading it whole"
    );
}

/// A link or layer mount hands the resolver a base, and what comes back has to be relative
/// to that base rather than to the root the operation names paths from: a caller staging
/// inside a mount looks the answer up in the mount's own state, and a path with the mount
/// prefix still on it is one that state does not hold.
#[tokio::test]
async fn path_resolves_below_a_base_and_answers_relative_to_it() {
    let dir = temp_dir();
    let operation = os_operation(dir.path()).await;
    let nested = dir.path().join("Mount").join("Assets");
    std::fs::create_dir_all(&nested).expect("create dirs");
    std::fs::write(nested.join("Rock.mesh"), b"").expect("write file");

    let asked: RelativePath =
        std::str::FromStr::from_str("assets/rock.MESH").expect("relative path");
    let resolved = filesystem_path(&operation, "Mount", &asked, None)
        .await
        .expect("the path must resolve below the base");
    assert_eq!(resolved.as_str(), "Assets/Rock.mesh");
    assert_eq!(resolved.as_lowercase_str(), "assets/rock.mesh");
}

/// The lookup that settles a path already in the case on disk answers with the path as
/// asked, not with the base composed onto it. Only this shape reaches that lookup, since a
/// path in another case misses it and is settled a component at a time instead.
#[tokio::test]
async fn path_below_a_base_does_not_resolve_the_base_itself() {
    let dir = temp_dir();
    let operation = os_operation(dir.path()).await;
    let nested = dir.path().join("Mount").join("Deeper");
    std::fs::create_dir_all(&nested).expect("create dirs");
    std::fs::write(nested.join("leaf.txt"), b"").expect("write file");

    let asked: RelativePath =
        std::str::FromStr::from_str("Deeper/leaf.txt").expect("relative path");
    let resolved = filesystem_path(&operation, "Mount", &asked, None)
        .await
        .expect("the path must resolve below the base");
    assert_eq!(resolved.as_str(), "Deeper/leaf.txt");
}

/// A path is resolved a component at a time, so an ancestor in the wrong case has to be
/// corrected as well as the leaf.
#[tokio::test]
async fn path_resolves_every_component_to_its_stored_case_variation() {
    let dir = temp_dir();
    let operation = os_operation(dir.path()).await;
    if !case_insensitive(dir.path()) {
        return;
    }
    let nested = dir.path().join("Assets").join("Meshes");
    std::fs::create_dir_all(&nested).expect("create dirs");
    std::fs::write(nested.join("Rock.mesh"), b"").expect("write file");

    let asked = std::str::FromStr::from_str("assets/MESHES/rock.MESH")
        .expect("relative path is infallible");
    let resolved = filesystem_path(&operation, "", &asked, None)
        .await
        .expect("the path must resolve");
    assert_eq!(resolved.as_str(), "Assets/Meshes/Rock.mesh");
    assert_eq!(
        resolved.as_lowercase_str(),
        "assets/meshes/rock.mesh",
        "the lowercase form answers for the case that was resolved"
    );
}

/// Shared directories are resolved once, and every path under them then uses
/// what was established rather than looking again — including when the
/// case the caller has differs from the one on disk, which is the part
/// that would go wrong if the answer were not carried over.
///
/// Spellings are matched over a directory listing rather than by asking the
/// filesystem to look the name up, so this holds on a case-sensitive one as
/// much as on a case-insensitive one and is not conditioned on which it is.
#[tokio::test]
async fn resolved_prefixes_answer_for_the_paths_under_them() {
    let dir = temp_dir();
    let operation = os_operation(dir.path()).await;
    let nested = dir.path().join("Assets").join("Meshes");
    std::fs::create_dir_all(&nested).expect("create dirs");
    std::fs::write(nested.join("Rock.mesh"), b"").expect("write file");

    // Shallowest first, as the caller has them.
    let shared = depth_paths(&["assets", "assets/meshes"]);
    let prefixes = resolve_prefixes(operation.read_operation(), dir.path(), &shared).await;

    assert_eq!(prefixes.len(), 2);
    assert_eq!(prefixes.longest_prefix_of("assets"), Some((1, "Assets")));
    assert_eq!(
        prefixes.longest_prefix_of("assets/meshes"),
        Some((2, "Assets/Meshes"))
    );
    assert_eq!(
        prefixes.longest_prefix_of("assets/meshes/rock.MESH"),
        Some((2, "Assets/Meshes")),
        "a path is covered by the longest prefix above it, not by itself"
    );
    assert_eq!(prefixes.longest_prefix_of("elsewhere/file"), None);

    let asked: RelativePath =
        std::str::FromStr::from_str("assets/meshes/rock.MESH").expect("relative path");
    let (resolved, metadata) = filesystem_path_and_info(&operation, "", &asked, Some(&prefixes))
        .await
        .expect("the path must resolve");
    assert_eq!(resolved.as_str(), "Assets/Meshes/Rock.mesh");
    assert_eq!(
        resolved.as_lowercase_str(),
        "assets/meshes/rock.mesh",
        "the prefix the map answered with carries a lowercase form of its own"
    );
    assert!(
        metadata.is_none(),
        "a path settled a component at a time is never read whole"
    );
}

/// A prefix that is not there, or that several case variations answer for, is left
/// out — so a path under it resolves as it would have with no map at all,
/// rather than being resolved against a directory that was guessed.
#[tokio::test]
async fn resolved_prefixes_leave_out_what_they_cannot_settle() {
    let dir = temp_dir();
    let operation = os_operation(dir.path()).await;
    std::fs::create_dir(dir.path().join("Assets")).expect("create dir");

    let shared = depth_paths(&["absent", "absent/deeper"]);
    let prefixes = resolve_prefixes(operation.read_operation(), dir.path(), &shared).await;
    assert!(prefixes.is_empty(), "nothing there resolves");

    // The path still resolves through the walk, which reports it as missing
    // in the same way it would without a map.
    let asked: RelativePath = std::str::FromStr::from_str("absent/file").expect("relative path");
    assert!(
        filesystem_path(&operation, "", &asked, Some(&prefixes))
            .await
            .is_err()
    );

    if case_insensitive(dir.path()) {
        return;
    }
    std::fs::create_dir(dir.path().join("assets")).expect("create second variation");
    let shared = depth_paths(&["ASSETS"]);
    assert!(
        resolve_prefixes(operation.read_operation(), dir.path(), &shared)
            .await
            .is_empty(),
        "two case variations answer for it, so the caller has to fork and decide"
    );
}

/// The map is an answer about the filesystem as it was when it was built. A
/// caller that renames while it stages - which `StageCaseChange::Keep` does,
/// including to the directories these prefixes name - must not be given one,
/// and this is what that would look like: the path still resolves, to the
/// case variation that is no longer there.
#[tokio::test]
async fn a_resolved_prefix_does_not_survive_the_directory_being_renamed() {
    let dir = temp_dir();
    let operation = os_operation(dir.path()).await;
    std::fs::create_dir(dir.path().join("Assets")).expect("create dir");
    std::fs::write(dir.path().join("Assets").join("rock.mesh"), b"").expect("write file");

    let prefixes = resolve_prefixes(
        operation.read_operation(),
        dir.path(),
        &depth_paths(&["Assets"]),
    )
    .await;
    assert_eq!(prefixes.longest_prefix_of("Assets"), Some((1, "Assets")));

    std::fs::rename(dir.path().join("Assets"), dir.path().join("ASSETS")).expect("rename");

    let asked: RelativePath =
        std::str::FromStr::from_str("Assets/rock.mesh").expect("relative path");
    let afresh = filesystem_path(&operation, "", &asked, None).await.ok();
    assert_eq!(
        afresh.as_ref().map(RelativePath::as_str),
        Some("ASSETS/rock.mesh"),
        "resolving afresh finds the directory under the name it now has"
    );
    let mapped = filesystem_path(&operation, "", &asked, Some(&prefixes))
        .await
        .ok();
    assert_ne!(
        mapped.as_ref().map(RelativePath::as_str),
        Some("ASSETS/rock.mesh"),
        "the map still answers with the name the directory had"
    );
}

/// What the map is allowed to change is how long resolving takes, never what
/// it resolves to. Every shape that reaches it has to come back the same
/// either way, because everything downstream - the tree node the path is
/// compared against, and what a case change means for it - reads the result
/// and nothing else.
#[tokio::test]
async fn a_resolved_prefix_answers_exactly_as_the_walk_would() {
    let dir = temp_dir();
    let operation = os_operation(dir.path()).await;
    let nested = dir.path().join("Assets").join("Meshes");
    std::fs::create_dir_all(&nested).expect("create dirs");
    std::fs::write(nested.join("Rock.mesh"), b"").expect("write file");
    std::fs::create_dir(dir.path().join("Assets").join("Empty")).expect("create dir");

    let shared = depth_paths(&[
        "Assets",
        "assets",
        "Assets/Meshes",
        "assets/meshes",
        "absent",
    ]);
    let prefixes = resolve_prefixes(operation.read_operation(), dir.path(), &shared).await;

    for asked in [
        // Given exactly as the filesystem holds it.
        "Assets/Meshes/Rock.mesh",
        // Given in another case, at the leaf, at an ancestor, and at both.
        "Assets/Meshes/rock.MESH",
        "assets/meshes/Rock.mesh",
        "ASSETS/MESHES/ROCK.MESH",
        // Not there at all, below a prefix that is and one that is not.
        "Assets/Meshes/absent.mesh",
        "absent/deeper/absent.mesh",
        // A directory rather than a file, and a single component.
        "Assets/Empty",
        "Assets",
    ] {
        let asked: RelativePath = std::str::FromStr::from_str(asked).expect("relative path");
        assert_eq!(
            filesystem_path(&operation, "", &asked, Some(&prefixes))
                .await
                .ok(),
            filesystem_path(&operation, "", &asked, None).await.ok(),
            "{asked} must resolve the same with the map as without it"
        );
    }
}

/// An operation over an empty directory that makes no rename to another spelling, and the
/// directory: the record's lookups follow the renames of the operation they are given.
fn idle_operation() -> (lore_base::test_util::TempDir, InstanceWriteOperationImpl) {
    let root = lore_base::test_util::TempDir::new("idle-operation-");
    let operation = InstanceWriteOperationImpl::new(
        lore_revision::fs::filesystem_provider::StaticDispatchInstanceOperation::Os(
            lore_revision::fs::os::OsFilesystem::new(root.path()).begin_operation(),
        ),
        false,
    );
    (root, operation)
}

/// The spellings of the directory name folding to `fold` that `record` lists in `parent`.
fn directories_in(
    record: &ResolvedPrefixes,
    operation: &InstanceWriteOperationImpl,
    parent: &str,
    fold: u64,
) -> Option<Vec<String>> {
    record.recorded_group(operation, parent, fold, |group| {
        group
            .iter()
            .filter(|(_, is_dir)| *is_dir)
            .map(|(name, _)| name.clone())
            .collect()
    })
}

/// The spellings of the name folding to `fold`, files and directories alike, that `record` lists
/// in `parent`, sorted.
fn names_in(
    record: &ResolvedPrefixes,
    operation: &InstanceWriteOperationImpl,
    parent: &str,
    fold: u64,
) -> Option<Vec<String>> {
    record.recorded_group(operation, parent, fold, |group| {
        let mut names: Vec<String> = group.iter().map(|(name, _)| name.clone()).collect();
        names.sort();
        names
    })
}

/// A record whose root holds `Dir_Net` and `Dir_net` as the stage over `operation` listed it, and
/// the fold the two share.
fn record_of_two_spellings(operation: &InstanceWriteOperationImpl) -> (ResolvedPrefixes, u64) {
    let fold = lore_storage::hash::hash_string("Dir_Net");
    let record = ResolvedPrefixes::default();
    record.record_listing(
        operation,
        "",
        0,
        vec![
            (fold, "Dir_Net".to_owned(), true),
            (fold, "Dir_net".to_owned(), true),
        ],
    );
    (record, fold)
}

/// The walks that read one directory into the record take turns until its listing is recorded, a
/// read that failed included: a walk that comes while the read of a walk that waited for a failed
/// one runs waits too. Once a listing is recorded, none waits.
#[tokio::test]
async fn reads_of_a_directory_take_turns_until_its_listing_is_recorded() {
    let record = Arc::new(ResolvedPrefixes::default());
    let failed = record.reading_listing("D").await.expect("the first read");
    let (acquired, on_acquired) = tokio::sync::oneshot::channel();
    let (release, on_release) = tokio::sync::oneshot::channel::<()>();
    let waiting = tokio::spawn({
        let record = record.clone();
        async move {
            let read = record.reading_listing("D").await.expect("the waiting read");
            acquired.send(()).expect("report the read");
            on_release.await.expect("the release");
            drop(read);
        }
    });
    tokio::task::yield_now().await;
    assert!(
        on_acquired.is_empty(),
        "a walk waits while another reads the directory"
    );
    drop(failed);
    on_acquired.await.expect("the waiting walk reads");
    assert!(
        futures::FutureExt::now_or_never(record.reading_listing("D")).is_none(),
        "a walk that comes meanwhile waits"
    );
    release.send(()).expect("release the read");
    waiting.await.expect("joins");

    record.record_listing(&idle_operation().1, "D", 0, Vec::new());
    assert!(record.reading_listing("D").await.is_none());
}

/// Settling the spelling of a directory leaves the file of the same folded name its parent holds in
/// the record, so the stage still finds the file beside the directory it settled.
#[test]
fn a_directory_settling_keeps_a_file_of_its_folded_name() {
    let fold = lore_storage::hash::hash_string("Dir_Net");
    let (_root, operation) = idle_operation();
    let record = ResolvedPrefixes::default();
    record.record_listing(
        &operation,
        "",
        0,
        vec![
            (fold, "Dir_Net".to_owned(), true),
            (fold, "Dir_net".to_owned(), true),
            (fold, "DIR_NET".to_owned(), false),
        ],
    );
    record.record_settled_directory(&operation, "Dir_Net", "Dir_Net", Some(0));
    assert_eq!(
        directories_in(&record, &operation, "", fold),
        Some(vec!["Dir_Net".to_owned()])
    );
    assert_eq!(
        names_in(&record, &operation, "", fold),
        Some(vec!["DIR_NET".to_owned(), "Dir_Net".to_owned()])
    );
}

/// A listing of a directory recorded after the stage settled the spelling of a directory name in
/// it, as a read again after a dry run's merge records it, answers the settled spelling alone where
/// it lists it, keeping the file of that name, and as read where it doesn't.
#[test]
fn a_listing_recorded_after_a_settling_keeps_the_settling() {
    let fold = lore_storage::hash::hash_string("Dir_Net");
    let (_root, operation) = idle_operation();
    let record = ResolvedPrefixes::default();
    record.record_settled(&operation, "", fold, "Dir_net", Some(0));
    record.record_listing(
        &operation,
        "",
        0,
        vec![
            (fold, "Dir_Net".to_owned(), true),
            (fold, "Dir_net".to_owned(), true),
            (fold, "DIR_NET".to_owned(), false),
        ],
    );
    assert_eq!(
        names_in(&record, &operation, "", fold),
        Some(vec!["DIR_NET".to_owned(), "Dir_net".to_owned()])
    );

    let record = ResolvedPrefixes::default();
    record.record_settled(&operation, "", fold, "Dir_net", Some(0));
    record.record_listing(&operation, "", 0, vec![(fold, "Dir_Net".to_owned(), true)]);
    assert_eq!(
        directories_in(&record, &operation, "", fold),
        Some(vec!["Dir_Net".to_owned()])
    );
}

/// The directories of the name folding to `fold` that `record` lists in `parent`, sorted.
fn sorted_directories_in(
    record: &ResolvedPrefixes,
    operation: &InstanceWriteOperationImpl,
    parent: &str,
    fold: u64,
) -> Option<Vec<String>> {
    let mut directories = directories_in(record, operation, parent, fold)?;
    directories.sort();
    Some(directories)
}

/// A descent's rename of one spelling of a directory into another, beside a third spelling,
/// leaves the renamed spelling out of the listing recorded of the parent and keeps the third, with
/// no note of a change of the parent, so the listing answers on with no read; the name is not
/// recorded settled.
#[test]
fn a_descent_rename_beside_a_third_spelling_leaves_only_the_renamed_spelling_out() {
    let fold = lore_storage::hash::hash_string("DIR");
    let (_root, operation) = idle_operation();
    let record = ResolvedPrefixes::default();
    record.record_listing(
        &operation,
        "P",
        0,
        vec![
            (fold, "DIR".to_owned(), true),
            (fold, "dir".to_owned(), true),
            (fold, "Dir".to_owned(), true),
        ],
    );
    record.record_unified_directory(&operation, "P/dir", "P/DIR", Some(0));
    assert_eq!(
        operation.respellings(),
        0,
        "no change of the parent is noted"
    );
    assert_eq!(
        sorted_directories_in(&record, &operation, "P", fold),
        Some(vec!["DIR".to_owned(), "Dir".to_owned()])
    );
    assert_eq!(record.directory_spelling("P/DIR"), None);
}

/// A descent's rename between two spellings that name the one entry the listing holds under a
/// third, its stored spelling, as on a file system that folds case, settles the name: the listing
/// answers one directory.
#[test]
fn a_descent_rename_between_spellings_of_the_stored_entry_settles_the_name() {
    let fold = lore_storage::hash::hash_string("DIR");
    let (_root, operation) = idle_operation();
    let record = ResolvedPrefixes::default();
    record.record_listing(&operation, "P", 0, vec![(fold, "Dir".to_owned(), true)]);
    record.record_unified_directory(&operation, "P/dir", "P/DIR", Some(0));
    assert_eq!(
        sorted_directories_in(&record, &operation, "P", fold),
        Some(vec!["DIR".to_owned()])
    );
    assert_eq!(
        record.directory_spelling("P/DIR"),
        Some(DirectorySpelling::Settled("P/DIR".to_owned()))
    );
}

/// A listing of the parent recorded after a descent's rename that found no listing, whose read
/// began before the rename was recorded, has the renamed spelling leave it, and the spelling it was
/// renamed to join it where the read began before that spelling was made, and keeps the others.
#[test]
fn a_listing_read_during_a_descent_rename_has_the_renamed_spelling_leave_it() {
    let fold = lore_storage::hash::hash_string("DIR");
    let (_root, operation) = idle_operation();
    operation.note_listing_changed("elsewhere");
    let record = ResolvedPrefixes::default();
    record.record_unified_directory(&operation, "P/dir", "P/DIR", Some(1));
    record.record_listing(
        &operation,
        "P",
        0,
        vec![
            (fold, "dir".to_owned(), true),
            (fold, "Dir".to_owned(), true),
        ],
    );
    assert_eq!(
        sorted_directories_in(&record, &operation, "P", fold),
        Some(vec!["DIR".to_owned(), "Dir".to_owned()])
    );
}

/// Two descents' renames of two spellings of a directory into a third, made with no listing of the
/// parent recorded, have a listing whose read began before them read again rather than answer a
/// spelling either of them renamed away.
#[test]
fn a_second_descent_rename_of_a_name_has_a_listing_read_before_it_read_again() {
    let fold = lore_storage::hash::hash_string("DIR");
    let (_root, operation) = idle_operation();
    operation.note_listing_changed("elsewhere");
    let record = ResolvedPrefixes::default();
    record.record_unified_directory(&operation, "P/dir", "P/DIR", Some(1));
    record.record_unified_directory(&operation, "P/Dir", "P/DIR", Some(1));
    record.record_listing(
        &operation,
        "P",
        0,
        vec![
            (fold, "DIR".to_owned(), true),
            (fold, "dir".to_owned(), true),
            (fold, "Dir".to_owned(), true),
        ],
    );
    assert_eq!(sorted_directories_in(&record, &operation, "P", fold), None);
}

/// A descent's rename made with no listing of the parent recorded while the operation notes no
/// renames has a listing whose read began before it read again.
#[test]
fn a_descent_rename_while_no_rename_is_noted_has_a_listing_read_before_it_read_again() {
    let fold = lore_storage::hash::hash_string("DIR");
    let (_root, operation) = idle_operation();
    let record = ResolvedPrefixes::default();
    record.record_unified_directory(&operation, "P/dir", "P/DIR", None);
    record.record_listing(
        &operation,
        "P",
        0,
        vec![
            (fold, "DIR".to_owned(), true),
            (fold, "dir".to_owned(), true),
            (fold, "Dir".to_owned(), true),
        ],
    );
    assert_eq!(sorted_directories_in(&record, &operation, "P", fold), None);
}

/// A listing read again after a descent's rename, in a dry run, where it still lists the spelling
/// renamed away beside the one it was renamed to, leaves the spelling renamed away out, so the stage
/// doesn't rename it again; a listing without the spelling renamed to answers as read.
#[test]
fn a_listing_read_after_a_dry_run_descent_rename_leaves_the_renamed_spelling_out() {
    let fold = lore_storage::hash::hash_string("DIR");
    let (_root, operation) = idle_operation();
    let record = ResolvedPrefixes::default();
    record.record_unified_directory(&operation, "P/dir", "P/DIR", Some(0));
    record.record_listing(
        &operation,
        "P",
        0,
        vec![
            (fold, "DIR".to_owned(), true),
            (fold, "dir".to_owned(), true),
            (fold, "Dir".to_owned(), true),
        ],
    );
    assert_eq!(
        sorted_directories_in(&record, &operation, "P", fold),
        Some(vec!["DIR".to_owned(), "Dir".to_owned()])
    );

    let record = ResolvedPrefixes::default();
    record.record_unified_directory(&operation, "P/dir", "P/DIR", Some(0));
    record.record_listing(
        &operation,
        "P",
        0,
        vec![
            (fold, "dir".to_owned(), true),
            (fold, "Dir".to_owned(), true),
        ],
    );
    assert_eq!(
        sorted_directories_in(&record, &operation, "P", fold),
        Some(vec!["Dir".to_owned(), "dir".to_owned()])
    );
}

/// The directories of the name folding to `fold` that `parent` holds on disk, sorted, and the
/// listing of `parent` to record, each entry with its fold and whether it is a directory.
fn read_directories(parent: &Path, fold: u64) -> (Vec<String>, Vec<(u64, String, bool)>) {
    let mut listing = Vec::new();
    let mut directories = Vec::new();
    for entry in std::fs::read_dir(parent).expect("read the parent") {
        let entry = entry.expect("an entry of the parent");
        let name = entry.file_name().into_string().expect("a name in UTF-8");
        let is_dir = entry.file_type().expect("the entry's type").is_dir();
        let name_fold = lore_storage::hash::hash_string(&name);
        if is_dir && name_fold == fold {
            directories.push(name.clone());
        }
        listing.push((name_fold, name, is_dir));
    }
    directories.sort();
    (directories, listing)
}

/// A descent's rename recorded only after a rename above the parent that began after it, which
/// may have brought the spelling it renamed away back, leaves a listing of the parent read after
/// that rename as read: the record answers what a read of the parent finds, or has it read again.
#[tokio::test]
async fn a_descent_rename_recorded_after_a_rename_above_its_parent_answers_as_a_read() {
    let dir = temp_dir();
    if case_insensitive(dir.path()) {
        return;
    }
    for name in ["DIR", "Dir", "dir"] {
        std::fs::create_dir_all(dir.path().join("p").join(name)).expect("create a spelling");
    }
    let operation = os_operation(dir.path()).await;
    operation.note_respellings();
    let descent_began = Some(operation.respellings());
    operation
        .rename_to_settled_spelling(&"p".parse().expect("path"), &"P".parse().expect("path"))
        .await
        .expect("the rename above the parent");

    let fold = lore_storage::hash::hash_string("DIR");
    let record = ResolvedPrefixes::default();
    let (_, listing) = read_directories(&dir.path().join("P"), fold);
    record.record_listing(&operation, "P", operation.respellings(), listing);
    record.record_unified_directory(&operation, "P/dir", "P/DIR", descent_began);

    let (on_disk, _) = read_directories(&dir.path().join("P"), fold);
    let answered = sorted_directories_in(&record, &operation, "P", fold);
    assert!(
        answered
            .as_ref()
            .is_none_or(|answered| *answered == on_disk),
        "the record answers {answered:?} where the parent holds {on_disk:?}"
    );
}

/// A descent's rename that leaves a third spelling, made while the operation noted no renames,
/// leaves the current listing of the parent as read and has it read again, and drops the settling
/// of the name recorded before: a listing recorded after it answers as read.
#[test]
fn a_descent_rename_beside_a_third_spelling_while_no_rename_is_noted_has_the_parent_read_again() {
    let fold = lore_storage::hash::hash_string("DIR");
    let (_root, operation) = idle_operation();
    let read = || {
        ["DIR", "dir", "Dir", "dIr"]
            .map(|name| (fold, name.to_owned(), true))
            .to_vec()
    };
    let record = ResolvedPrefixes::default();
    record.record_unified_directory(&operation, "P/Dir", "P/DIR", Some(0));
    record.record_listing(&operation, "P", 0, read());
    assert_eq!(
        sorted_directories_in(&record, &operation, "P", fold),
        Some(vec!["DIR".to_owned(), "dIr".to_owned(), "dir".to_owned()])
    );
    record.record_unified_directory(&operation, "P/dir", "P/DIR", None);
    assert_eq!(sorted_directories_in(&record, &operation, "P", fold), None);

    record.record_listing(&operation, "P", operation.respellings(), read());
    assert_eq!(
        sorted_directories_in(&record, &operation, "P", fold),
        Some(["DIR", "Dir", "dIr", "dir"].map(str::to_owned).to_vec())
    );
}

/// A settling made while the operation noted no renames, after which a merge above the directory
/// may have gone unnoted, ends at the next listing of the directory read after it: that listing
/// answers as read.
#[test]
fn a_settling_made_while_no_rename_is_noted_ends_at_the_next_listing() {
    let fold = lore_storage::hash::hash_string("Dir_Net");
    let (_root, operation) = idle_operation();
    let record = ResolvedPrefixes::default();
    record.record_settled(&operation, "", fold, "Dir_net", None);
    record.record_listing(
        &operation,
        "",
        operation.respellings(),
        vec![
            (fold, "Dir_Net".to_owned(), true),
            (fold, "Dir_net".to_owned(), true),
        ],
    );
    assert_eq!(
        names_in(&record, &operation, "", fold),
        Some(vec!["Dir_Net".to_owned(), "Dir_net".to_owned()])
    );
}

/// A walk that reads the listing a settling left, one spelling, and finds the directory held
/// under the tree's spelling alone, takes the settling rather than recording over it: the
/// settling merged the other spelling in, which a walk taking the tree's spelling as held would
/// miss.
#[test]
fn a_directory_read_after_its_settling_keeps_the_settling() {
    let (_root, operation) = idle_operation();
    let (record, fold) = record_of_two_spellings(&operation);
    let expected_root = DirectorySpelling::Settled("Dir_Net".to_owned());
    assert_eq!(
        record.record_settled_directory(&operation, "Dir_Net", "Dir_Net", Some(0)),
        expected_root
    );
    assert_eq!(
        directories_in(&record, &operation, "", fold),
        Some(vec!["Dir_Net".to_owned()])
    );
    assert_eq!(
        record.record_directory_spelling("Dir_Net", DirectorySpelling::Tree),
        expected_root
    );
    assert_eq!(record.directory_spelling("Dir_Net"), Some(expected_root));
}

/// A nested directory whose settled disk path differs from the tree's spelling trims its
/// parent's listing and keeps the settling against a later `Missing` read.
#[test]
fn a_nested_directory_read_after_its_settling_keeps_the_settling() {
    let fold = lore_storage::hash::hash_string("Dir_Net");
    let (_root, operation) = idle_operation();
    let record = ResolvedPrefixes::default();
    record.record_listing(
        &operation,
        "sub",
        0,
        vec![
            (fold, "Dir_Net".to_owned(), true),
            (fold, "Dir_net".to_owned(), true),
        ],
    );
    let expected_nested = DirectorySpelling::Settled("sub/Dir_net".to_owned());
    assert_eq!(
        record.record_settled_directory(&operation, "Sub/Dir_Net", "sub/Dir_net", Some(0)),
        expected_nested
    );
    assert_eq!(
        directories_in(&record, &operation, "sub", fold),
        Some(vec!["Dir_net".to_owned()])
    );
    assert_eq!(
        record.record_directory_spelling("Sub/Dir_Net", DirectorySpelling::Missing),
        expected_nested
    );
    assert_eq!(
        record.directory_spelling("Sub/Dir_Net"),
        Some(expected_nested)
    );
}

/// The settling of a directory is recorded with the listing it leaves at once: a walk reading
/// on another thread while it is recorded finds the listing it leaves, one spelling, only
/// where it finds the settling too.
#[test]
fn a_settled_directory_is_recorded_with_the_listing_it_leaves() {
    let (work_tx, work_rx) = std::sync::mpsc::sync_channel::<Arc<ResolvedPrefixes>>(0);
    let (done_tx, done_rx) = std::sync::mpsc::sync_channel::<()>(1);

    let (_root, operation) = idle_operation();
    let operation = &operation;
    std::thread::scope(|scope| {
        scope.spawn(move || {
            while let Ok(record) = work_rx.recv() {
                record.record_settled_directory(operation, "Dir_Net", "Dir_Net", Some(0));
                if done_tx.send(()).is_err() {
                    break;
                }
            }
        });

        for _ in 0..20_000 {
            let (record, fold) = record_of_two_spellings(operation);
            let record = Arc::new(record);
            work_tx.send(record.clone()).expect("the settling thread");
            let mut finished = false;
            loop {
                let one_spelling = directories_in(&record, operation, "", fold)
                    .is_some_and(|listed| listed.len() == 1);
                let spelling = record.directory_spelling("Dir_Net");
                assert!(
                    !one_spelling || spelling.is_some(),
                    "the listing a settling leaves is read without the settling"
                );
                if spelling.is_some() {
                    break;
                }
                if !finished {
                    match done_rx.try_recv() {
                        Ok(()) => finished = true,
                        Err(std::sync::mpsc::TryRecvError::Empty) => {}
                        Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                            panic!("the settling thread stopped without recording the settling");
                        }
                    }
                }
                assert!(
                    !finished || record.directory_spelling("Dir_Net").is_some(),
                    "the settling thread ended without recording the settling"
                );
            }
            if !finished {
                done_rx.recv().expect("the settling thread");
            }
        }
        drop(work_tx);
    });
}

const EXEC: u16 = NodeFileMode::Executable.bits();

#[test]
fn an_observed_bit_replaces_the_stored_one() {
    assert_eq!(EXEC, mode_from_observed(true, Some(true), 0));
    assert_eq!(0, mode_from_observed(true, Some(false), EXEC));
}

#[test]
fn an_unobserved_bit_keeps_the_stored_one() {
    assert_eq!(EXEC, mode_from_observed(true, None, EXEC));
    assert_eq!(0, mode_from_observed(true, None, 0));
}

#[test]
fn only_a_file_carries_a_mode() {
    assert_eq!(0, mode_from_observed(false, Some(true), EXEC));
    assert_eq!(0, mode_from_observed(false, None, EXEC));
}

/// The disk holds no unmergeability decision, so a mode rebuilt from it keeps the stored one beside
/// the observed bit, and one rebuilt with no bit observed keeps the whole stored mode.
#[test]
fn an_observed_bit_keeps_the_stored_decision() {
    for decision in [
        NodeFileMode::UnmergeableSet.bits(),
        NodeFileMode::UNMERGEABLE,
        NodeFileMode::UnmergeableValue.bits(),
    ] {
        assert_eq!(
            EXEC | decision,
            mode_from_observed(true, Some(true), decision)
        );
        assert_eq!(
            decision,
            mode_from_observed(true, Some(false), EXEC | decision)
        );
        assert_eq!(
            EXEC | decision,
            mode_from_observed(true, None, EXEC | decision)
        );
        assert_eq!(0, mode_from_observed(false, Some(true), EXEC | decision));
    }
}

/// A change of the decision alone changes a node's mode, as a change of the executable bit does,
/// while the disk, which holds the executable bit alone, sees only the latter.
#[test]
fn a_decision_changes_the_mode_and_not_the_executable_bit() {
    let decision = NodeFileMode::UNMERGEABLE;
    assert!(mode_changed(0, decision));
    assert!(mode_changed(NodeFileMode::UnmergeableSet.bits(), decision));
    assert!(mode_changed(0, EXEC));
    assert!(!mode_changed(EXEC | decision, EXEC | decision));
    assert!(!executable_changed(0, decision));
    assert!(!executable_changed(EXEC, EXEC | decision));
    assert!(executable_changed(decision, EXEC | decision));
}

/// An unlink holds no `Metadata` across the removal it awaits: the stat it decides by is reduced
/// to the kind, and the permissions a retry needs are read in a boxed future of their own.
#[cfg(target_os = "linux")]
#[test]
fn an_unlink_holds_no_metadata() {
    let path = Path::new("unlinked");
    let query = lore_io::IoDriver::global().metadata(path);
    let removal = unlink(path);

    assert!(
        size_of_val(&removal) < size_of_val(&query) + size_of::<Metadata>(),
        "an unlink holds {} bytes, a metadata query {}",
        size_of_val(&removal),
        size_of_val(&query)
    );
}

/// A directory holding entries is kept as it stands: clearing its read-only flag could not let it
/// be removed, and would leave it writable by everyone.
#[cfg(unix)]
#[tokio::test]
async fn an_unlink_leaves_a_directory_holding_entries_as_it_stands() {
    use std::os::unix::fs::PermissionsExt;

    let temp = temp_dir();
    let directory = temp.path().join("held");
    std::fs::create_dir(&directory).expect("create the directory");
    std::fs::write(directory.join("entry"), b"held").expect("write the entry");
    std::fs::set_permissions(&directory, std::fs::Permissions::from_mode(0o755))
        .expect("set the directory's mode");

    assert!(
        unlink(&directory).await.is_err(),
        "a directory holding entries is not removed"
    );
    let mode = std::fs::metadata(&directory)
        .expect("the directory stays")
        .permissions()
        .mode();
    assert_eq!(mode & 0o777, 0o755, "the directory keeps its mode");
}

/// A file whose user bit already carries the executable bit asked for is left as it is, group
/// and other bits included, whether its mode is read from the file or given. Setting a mode moves
/// the file's change time even when the mode stays the same, so a matching bit must leave the
/// time where it was. Clearing the bit then clears it for user, group and others and moves the
/// time, which shows the clock had advanced far enough for a change to be seen.
#[cfg(unix)]
#[tokio::test]
async fn a_file_whose_user_bit_already_matches_is_left_as_it_is() {
    use std::os::unix::fs::MetadataExt;
    use std::os::unix::fs::PermissionsExt;

    lore_base::runtime::LORE_CONTEXT
        .scope(
            crate::fs::filesystem_provider::setup_test_execution(),
            async {
                let temp = temp_dir();
                let path = temp.path().join("tool");
                std::fs::write(&path, b"tool").expect("write the file");
                std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o744))
                    .expect("set the file's mode");
                let before = std::fs::metadata(&path).expect("stat the file");
                wait_for_change_time_past(temp.path(), &before);
                let stat = lore_io::Stat::from(&before);

                set_executable(&path, None, true)
                    .await
                    .expect("set the bit");
                set_executable(&path, Some(&stat), true)
                    .await
                    .expect("set the bit");
                let kept = std::fs::metadata(&path).expect("stat the file");
                assert_eq!(kept.mode() & 0o777, 0o744, "the group and other bits stay");
                assert_eq!(
                    (before.ctime(), before.ctime_nsec()),
                    (kept.ctime(), kept.ctime_nsec()),
                    "a matching user bit leaves the file untouched"
                );

                set_executable(&path, Some(&stat), false)
                    .await
                    .expect("clear the bit");
                let changed = std::fs::metadata(&path).expect("stat the file");
                assert_eq!(
                    changed.mode() & 0o777,
                    0o644,
                    "the bit is cleared for everyone"
                );
                assert_ne!(
                    (before.ctime(), before.ctime_nsec()),
                    (changed.ctime(), changed.ctime_nsec()),
                    "a differing user bit is set"
                );
            },
        )
        .await;
}

/// Setting the executable bit of a path that holds nothing fails rather than passing unnoticed.
#[cfg(unix)]
#[tokio::test]
async fn setting_the_executable_bit_of_a_missing_file_fails() {
    lore_base::runtime::LORE_CONTEXT
        .scope(
            crate::fs::filesystem_provider::setup_test_execution(),
            async {
                let temp = temp_dir();
                assert!(
                    set_executable(temp.path().join("absent"), None, true)
                        .await
                        .is_err()
                );
            },
        )
        .await;
}

/// An unlink removes a file and an empty directory, and answers a path that holds nothing as
/// already removed.
#[tokio::test]
async fn an_unlink_removes_a_file_and_an_empty_directory() {
    lore_base::runtime::LORE_CONTEXT
        .scope(
            crate::fs::filesystem_provider::setup_test_execution(),
            async {
                let temp = temp_dir();
                let file = temp.path().join("file");
                let directory = temp.path().join("directory");
                std::fs::write(&file, b"removed").expect("write the file");
                std::fs::create_dir(&directory).expect("create the directory");

                unlink(&file).await.expect("the file is removed");
                unlink(&directory).await.expect("the directory is removed");
                unlink(temp.path().join("absent"))
                    .await
                    .expect("a path holding nothing is removed");

                assert!(!file.exists(), "the file is gone");
                assert!(!directory.exists(), "the directory is gone");
            },
        )
        .await;
}

/// A recursive unlink removes a directory with all it holds, and a file on its own.
#[tokio::test]
async fn a_recursive_unlink_removes_a_tree_and_a_file() {
    lore_base::runtime::LORE_CONTEXT
        .scope(
            crate::fs::filesystem_provider::setup_test_execution(),
            async {
                let temp = temp_dir();
                let tree = temp.path().join("tree");
                let file = temp.path().join("file");
                std::fs::create_dir_all(tree.join("nested")).expect("create the tree");
                std::fs::write(tree.join("nested").join("leaf"), b"removed")
                    .expect("write the leaf");
                std::fs::write(&file, b"removed").expect("write the file");

                unlink_recursive(&tree).await.expect("the tree is removed");
                unlink_recursive(&file).await.expect("the file is removed");

                assert!(!tree.exists(), "the tree is gone");
                assert!(!file.exists(), "the file is gone");
            },
        )
        .await;
}

/// A directory whose mode keeps its entries from being removed is made writable by its owner and
/// removed by the retry. A privileged process, which the mode does not keep, has no retry to
/// show.
#[cfg(unix)]
#[tokio::test]
async fn a_recursive_unlink_retries_a_directory_its_mode_keeps() {
    lore_base::runtime::LORE_CONTEXT
        .scope(
            crate::fs::filesystem_provider::setup_test_execution(),
            async {
                let temp = temp_dir();
                let directory = temp.path().join("kept");
                std::fs::create_dir(&directory).expect("create the directory");
                std::fs::write(directory.join("entry"), b"kept").expect("write the entry");
                let _locked = LockedDirectory::new(&directory, 0o555);
                if !mode_keeps_entries(&directory) {
                    return;
                }

                unlink_recursive(&directory)
                    .await
                    .expect("the retry removes the directory");

                assert!(!directory.exists(), "the directory is gone");
            },
        )
        .await;
}

/// A tree whose retry still fails is left as the retry made it: its top directory writable by
/// its owner alone, and the directory below it as it was, nothing made writable by others.
#[cfg(unix)]
#[tokio::test]
async fn a_recursive_unlink_retry_adds_only_the_owners_write_permission() {
    use std::os::unix::fs::PermissionsExt;

    lore_base::runtime::LORE_CONTEXT
        .scope(
            crate::fs::filesystem_provider::setup_test_execution(),
            async {
                let temp = temp_dir();
                let top = temp.path().join("top");
                let below = top.join("below");
                std::fs::create_dir_all(&below).expect("create the tree");
                std::fs::write(below.join("entry"), b"kept").expect("write the entry");
                let _below = LockedDirectory::new(&below, 0o555);
                let _top = LockedDirectory::new(&top, 0o555);
                if !mode_keeps_entries(&below) {
                    return;
                }

                assert!(
                    unlink_recursive(&top).await.is_err(),
                    "the entry below keeps the tree"
                );

                let mode = |path: &Path| {
                    std::fs::metadata(path)
                        .expect("the directory stays")
                        .permissions()
                        .mode()
                        & 0o777
                };
                assert_eq!(
                    0o755,
                    mode(&top),
                    "the top directory gains its owner's write"
                );
                assert_eq!(0o555, mode(&below), "the directory below keeps its mode");
            },
        )
        .await;
}

/// A symbolic link standing where a directory was is removed as a link, by an unlink and a
/// recursive unlink alike, and the directory it stands for keeps its entry and its mode.
#[cfg(unix)]
#[tokio::test]
async fn an_unlink_removes_a_symbolic_link_to_a_directory_and_leaves_the_directory() {
    use std::os::unix::fs::PermissionsExt;

    lore_base::runtime::LORE_CONTEXT
        .scope(
            crate::fs::filesystem_provider::setup_test_execution(),
            async {
                let temp = temp_dir();
                let target = temp.path().join("target");
                let link = temp.path().join("link");
                let recursive_link = temp.path().join("recursive-link");
                std::fs::create_dir(&target).expect("create the directory");
                std::fs::write(target.join("entry"), b"kept").expect("write the entry");
                std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o755))
                    .expect("set the directory's mode");
                std::os::unix::fs::symlink(&target, &link).expect("create the link");
                std::os::unix::fs::symlink(&target, &recursive_link)
                    .expect("create the second link");

                unlink(&link).await.expect("the link is removed");
                unlink_recursive(&recursive_link)
                    .await
                    .expect("the second link is removed");

                assert!(
                    std::fs::symlink_metadata(&link).is_err(),
                    "the link is gone"
                );
                assert!(
                    std::fs::symlink_metadata(&recursive_link).is_err(),
                    "the second link is gone"
                );
                assert_eq!(
                    Some(b"kept".to_vec()),
                    std::fs::read(target.join("entry")).ok(),
                    "the directory keeps its entry"
                );
                let mode = std::fs::metadata(&target)
                    .expect("the directory stays")
                    .permissions()
                    .mode();
                assert_eq!(0o755, mode & 0o777, "the directory keeps its mode");
            },
        )
        .await;
}

/// A symbolic link naming nothing is removed, not taken for a path holding nothing.
#[cfg(unix)]
#[tokio::test]
async fn an_unlink_removes_a_dangling_symbolic_link() {
    lore_base::runtime::LORE_CONTEXT
        .scope(
            crate::fs::filesystem_provider::setup_test_execution(),
            async {
                let temp = temp_dir();
                let link = temp.path().join("dangling");
                std::os::unix::fs::symlink(temp.path().join("gone"), &link)
                    .expect("create the link");

                unlink(&link).await.expect("the link is removed");

                assert!(
                    std::fs::symlink_metadata(&link).is_err(),
                    "the link is gone"
                );
            },
        )
        .await;
}

/// A file whose directory's mode keeps it is refused and keeps its own mode: a file's own
/// permissions never decide its removal on Unix, so nothing is retried and nothing is made
/// writable.
#[cfg(unix)]
#[tokio::test]
async fn an_unlink_leaves_the_mode_of_a_file_its_directory_keeps() {
    use std::os::unix::fs::PermissionsExt;

    lore_base::runtime::LORE_CONTEXT
        .scope(
            crate::fs::filesystem_provider::setup_test_execution(),
            async {
                let temp = temp_dir();
                let directory = temp.path().join("kept");
                let file = directory.join("file");
                std::fs::create_dir(&directory).expect("create the directory");
                std::fs::write(&file, b"kept").expect("write the file");
                std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o644))
                    .expect("set the file's mode");
                let _locked = LockedDirectory::new(&directory, 0o555);
                if !mode_keeps_entries(&directory) {
                    return;
                }

                assert!(unlink(&file).await.is_err(), "the file is not removed");
                let mode = std::fs::metadata(&file)
                    .expect("the file stays")
                    .permissions()
                    .mode();
                assert_eq!(0o644, mode & 0o777, "the file keeps its mode");
            },
        )
        .await;
}

/// A directory a test sets to a mode that keeps its entries, given back its owner's full access
/// when dropped, so the scratch space holding it is removed however the test ends.
#[cfg(unix)]
struct LockedDirectory(std::path::PathBuf);

#[cfg(unix)]
impl LockedDirectory {
    fn new(directory: &Path, mode: u32) -> Self {
        use std::os::unix::fs::PermissionsExt;

        std::fs::set_permissions(directory, std::fs::Permissions::from_mode(mode))
            .expect("set the directory's mode");
        LockedDirectory(directory.to_path_buf())
    }
}

#[cfg(unix)]
impl Drop for LockedDirectory {
    fn drop(&mut self) {
        use std::os::unix::fs::PermissionsExt;

        let _ = std::fs::set_permissions(&self.0, std::fs::Permissions::from_mode(0o755));
    }
}

/// Whether the mode of `directory` keeps this process from adding an entry to it, which it does
/// not for a privileged process.
#[cfg(unix)]
fn mode_keeps_entries(directory: &Path) -> bool {
    let probe = directory.join("probe");
    if std::fs::write(&probe, b"probe").is_err() {
        return true;
    }
    std::fs::remove_file(&probe).expect("remove the probe");
    false
}

/// A read-only empty directory, which Windows refuses to remove, is made writable and removed by
/// the retry.
#[cfg(windows)]
#[tokio::test]
async fn an_unlink_retries_a_read_only_empty_directory() {
    lore_base::runtime::LORE_CONTEXT
        .scope(
            crate::fs::filesystem_provider::setup_test_execution(),
            async {
                let temp = temp_dir();
                let directory = temp.path().join("read-only");
                std::fs::create_dir(&directory).expect("create the directory");
                let mut permissions = std::fs::metadata(&directory)
                    .expect("stat the directory")
                    .permissions();
                permissions.set_readonly(true);
                std::fs::set_permissions(&directory, permissions)
                    .expect("make the directory read-only");

                unlink(&directory)
                    .await
                    .expect("the retry removes the directory");

                assert!(!directory.exists(), "the directory is gone");
            },
        )
        .await;
}

/// A junction, live or naming a directory that is gone, is removed as a link by an unlink and a
/// recursive unlink alike, and the directory a live one stands for keeps its entry.
#[cfg(windows)]
#[tokio::test]
async fn an_unlink_removes_a_junction_and_leaves_the_directory() {
    lore_base::runtime::LORE_CONTEXT
        .scope(
            crate::fs::filesystem_provider::setup_test_execution(),
            async {
                let temp = temp_dir();
                let target = temp.path().join("target");
                let gone = temp.path().join("gone");
                std::fs::create_dir(&target).expect("create the directory");
                std::fs::write(target.join("entry"), b"kept").expect("write the entry");
                std::fs::create_dir(&gone).expect("create the directory to remove");
                let links = ["live", "recursive-live", "dangling", "recursive-dangling"]
                    .map(|name| temp.path().join(name));
                for (link, to) in links.iter().zip([&target, &target, &gone, &gone]) {
                    junction(link, to);
                }
                std::fs::remove_dir(&gone).expect("remove the directory two junctions name");

                unlink(&links[0])
                    .await
                    .expect("the live junction is removed");
                unlink_recursive(&links[1])
                    .await
                    .expect("the second live junction is removed");
                unlink(&links[2])
                    .await
                    .expect("the dangling junction is removed");
                unlink_recursive(&links[3])
                    .await
                    .expect("the second dangling junction is removed");

                for link in &links {
                    assert!(
                        std::fs::symlink_metadata(link).is_err(),
                        "{} is gone",
                        link.display()
                    );
                }
                assert_eq!(
                    Some(b"kept".to_vec()),
                    std::fs::read(target.join("entry")).ok(),
                    "the directory keeps its entry"
                );
            },
        )
        .await;
}

/// A junction whose own read-only attribute refuses its removal is removed by the retry, which
/// clears the junction's attribute, and the read-only directory it stands for stays read-only
/// with its entry.
#[cfg(windows)]
#[tokio::test]
async fn an_unlink_removes_a_read_only_junction_and_leaves_its_target_read_only() {
    lore_base::runtime::LORE_CONTEXT
        .scope(
            crate::fs::filesystem_provider::setup_test_execution(),
            async {
                let temp = temp_dir();
                let target = temp.path().join("target");
                let link = temp.path().join("junction");
                std::fs::create_dir(&target).expect("create the directory");
                std::fs::write(target.join("entry"), b"kept").expect("write the entry");
                junction(&link, &target);
                let marked = std::process::Command::new("cmd")
                    .args(["/C", "attrib", "+r"])
                    .arg(&link)
                    .arg("/L")
                    .output()
                    .expect("run attrib");
                assert!(marked.status.success(), "attrib +r /L failed: {marked:?}");
                let mut permissions = std::fs::metadata(&target)
                    .expect("stat the directory")
                    .permissions();
                permissions.set_readonly(true);
                std::fs::set_permissions(&target, permissions)
                    .expect("make the directory read-only");

                unlink(&link).await.expect("the retry removes the junction");

                assert!(
                    std::fs::symlink_metadata(&link).is_err(),
                    "the junction is gone"
                );
                assert!(
                    std::fs::metadata(&target)
                        .expect("the directory stays")
                        .permissions()
                        .readonly(),
                    "the directory stays read-only"
                );
                assert_eq!(
                    Some(b"kept".to_vec()),
                    std::fs::read(target.join("entry")).ok(),
                    "the directory keeps its entry"
                );
            },
        )
        .await;
}

/// Creates a junction at `link` to the directory `target`, which Windows does without a privilege.
/// `mklink` takes neither a verbatim path nor a forward separator, so it is given neither.
#[cfg(windows)]
pub(crate) fn junction(link: &Path, target: &Path) {
    let plain = |path: &Path| {
        let text = path.to_string_lossy();
        text.strip_prefix(r"\\?\")
            .unwrap_or(&text)
            .replace('/', "\\")
    };
    let created = std::process::Command::new("cmd")
        .args(["/C", "mklink", "/J"])
        .arg(plain(link))
        .arg(plain(target))
        .output()
        .expect("run mklink");
    assert!(created.status.success(), "mklink /J failed: {created:?}");
}

/// Stamps a probe in `dir` until the filesystem gives it a later change time than `metadata`
/// carries, so that a change made from then on moves the time a file carries.
#[cfg(unix)]
fn wait_for_change_time_past(dir: &Path, metadata: &std::fs::Metadata) {
    use std::os::unix::fs::MetadataExt;

    let probe = dir.join("probe");
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    loop {
        std::fs::write(&probe, b"probe").expect("stamp the probe");
        let stamped = std::fs::metadata(&probe).expect("stat the probe");
        if (stamped.ctime(), stamped.ctime_nsec()) > (metadata.ctime(), metadata.ctime_nsec()) {
            return;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "the filesystem clock must advance"
        );
    }
}
