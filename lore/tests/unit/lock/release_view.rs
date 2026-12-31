// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
//! The lock commands on named files that the instance's view or its ignore rules name, a release
//! above all, through both lock services.
use std::path::Path;
use std::sync::Arc;

use lore_base::test_util::TempDir;
use lore_revision::event::LoreErrorCode;
use lore_revision::event::LoreEvent;
use lore_revision::filter::FilterReason;
use lore_revision::interface::LoreGlobalArgs;
use lore_revision::interface::LoreString;
use lore_transport::test_util::lock_server::ScriptedLockServer;
use lore_transport::types::EnvironmentServerConfig;

use super::PATHS;
use super::Release;
use super::acquire;
use super::acquire_paths;
use super::file_release;
use super::instance_locking;
use super::online;
use super::paths_in;
use crate::call::test_support::recording_callback;
use crate::check_sweep::globals_at;

/// The file of [`PATHS`] the view of an instance of [`instance_with_a_view`] keeps.
const INSIDE: &str = PATHS[0];

/// The file of [`PATHS`] that view leaves out, with the directory that holds it.
const OUTSIDE: &str = PATHS[1];

/// An instance at `root` that holds the lock of each of [`PATHS`], and whose view then leaves out
/// the directory of [`OUTSIDE`]. Its remote serves the causal lock service where `causal`, and the
/// original one alone otherwise, from `server`.
async fn instance_with_a_view(root: &Path, server: &Arc<ScriptedLockServer>, causal: bool) {
    let config = EnvironmentServerConfig {
        causal_locks: causal,
        ..EnvironmentServerConfig::default()
    };
    instance_locking(root, config, server, false).await;
    assert_eq!(acquire(root).await.0, 0);
    assert_eq!(held(server), PATHS.len());
    std::fs::write(root.join(".lore").join("view"), "/dir1/\n").expect("write the view");
}

/// Ignore rules that name every `.log` file, none of which the revision holds, and [`INSIDE`], which
/// it does.
const RULES: &str = "*.log\n/dir0/file0.txt\n";

/// [`RULES`], and one that includes a file again at any depth below the directory of [`INSIDE`].
const RULES_INCLUDING_BELOW: &str = "*.log\n/dir0/file0.txt\n!/dir0/**/keep.dll\n";

/// A rule that names a directory alone.
const RULES_NAMING_A_DIRECTORY: &str = "build/\n";

/// Rules that ignore every file but the `.txt` files, by including each directory again.
const RULES_LISTING_WHAT_TO_KEEP: &str = "*\n!*/\n!*.txt\n";

/// [`instance_with_a_view`], whose ignore file holds `rules`.
async fn instance_ignoring(
    root: &Path,
    server: &Arc<ScriptedLockServer>,
    causal: bool,
    rules: &str,
) {
    instance_with_a_view(root, server, causal).await;
    std::fs::write(root.join(".loreignore"), rules).expect("write the ignore file");
}

/// How many release requests `server` answered, through either service.
fn release_requests(server: &ScriptedLockServer) -> usize {
    server.releases().len() + server.legacy_requests().1
}

/// How many of the locks `server` granted, through either service, it holds.
fn held(server: &ScriptedLockServer) -> usize {
    let causal = server
        .acquisitions()
        .iter()
        .flat_map(|acquired| {
            acquired
                .entries
                .iter()
                .filter(|entry| server.holder(acquired.repository, &entry.file_id).is_some())
        })
        .count();
    causal + server.legacy_held().len()
}

/// Releases the locks on `paths` in the instance at `root`, forced as `force` says.
async fn release(root: &Path, force: bool, paths: &[&str]) -> Release {
    release_with(online(root), root, force, paths).await
}

/// [`release`] with the global arguments `globals`.
async fn release_with(
    globals: LoreGlobalArgs,
    root: &Path,
    force: bool,
    paths: &[&str],
) -> Release {
    file_release(
        LoreGlobalArgs {
            force: u8::from(force),
            ..globals
        },
        lore::lock::LoreLockFileReleaseArgs {
            paths: paths_in(root, paths),
            branch: LoreString::default(),
            owner: LoreString::default(),
            owner_id: LoreString::default(),
            holder: LoreString::default(),
        },
    )
    .await
}

/// Where the lock on each named file is held, a release of a file outside the view, named alone or
/// with a file inside it, forced or not, releases its lock and reports it as any file's.
#[tokio::test(flavor = "multi_thread")]
async fn a_release_releases_a_named_file_outside_the_view() {
    for causal in [true, false] {
        for force in [false, true] {
            for paths in [&[OUTSIDE][..], &[INSIDE, OUTSIDE]] {
                let root = TempDir::new("lore-lock-release-outside-view-");
                let server = ScriptedLockServer::new();
                instance_with_a_view(root.path(), &server, causal).await;

                let released = release(root.path(), force, paths).await;

                let case = format!("causal {causal}, force {force}, {paths:?}");
                let expected = Release {
                    status: 0,
                    reports: vec![(paths.len() as u64, 0)],
                    released: paths.iter().map(ToString::to_string).collect(),
                    left_out: Vec::new(),
                };
                assert_eq!(released, expected, "{case}");
                assert_eq!(held(&server), PATHS.len() - paths.len(), "{case}");
            }
        }
    }
}

/// A release of a file outside the view whose lock isn't held asks the server, and reports that it
/// found no lock.
#[tokio::test(flavor = "multi_thread")]
async fn a_release_of_a_file_outside_the_view_with_no_lock_reports_none_found() {
    for causal in [true, false] {
        let root = TempDir::new("lore-lock-release-outside-view-unheld-");
        let server = ScriptedLockServer::new();
        instance_with_a_view(root.path(), &server, causal).await;
        assert_eq!(release(root.path(), false, &[OUTSIDE]).await.status, 0);
        let before = release_requests(&server);

        let released = release(root.path(), false, &[OUTSIDE]).await;

        let expected = Release {
            status: 0,
            reports: vec![(0, 1)],
            released: Vec::new(),
            left_out: Vec::new(),
        };
        assert_eq!(released, expected, "causal {causal}");
        assert_eq!(release_requests(&server), before + 1, "causal {causal}");
        assert_eq!(held(&server), 1, "causal {causal}");
    }
}

/// A release of a path the revision doesn't hold, below a directory the view leaves out, fails as
/// one below a directory it keeps does, and releases none of the files named with it.
#[tokio::test(flavor = "multi_thread")]
async fn a_release_of_a_missing_path_outside_the_view_fails_as_any_missing_path() {
    for (causal, code) in [
        (true, LoreErrorCode::FileNotFound),
        (false, LoreErrorCode::Internal),
    ] {
        for missing in ["dir0/missing.txt", "dir1/missing.txt"] {
            let root = TempDir::new("lore-lock-release-outside-view-missing-");
            let server = ScriptedLockServer::new();
            instance_with_a_view(root.path(), &server, causal).await;

            let released = release(root.path(), false, &[INSIDE, missing]).await;

            let case = format!("causal {causal}, {missing}");
            let expected = Release {
                status: code as i32,
                reports: Vec::new(),
                released: Vec::new(),
                left_out: Vec::new(),
            };
            assert_eq!(released, expected, "{case}");
            assert_eq!(held(&server), PATHS.len(), "{case}");
        }
    }
}

/// The locks `events` report, by a status or a query, and the paths a filter left out, each with the
/// filter's reason.
fn listed(events: &[LoreEvent]) -> (Vec<String>, Vec<(String, u8)>) {
    let mut locked = Vec::new();
    let mut left_out = Vec::new();
    for event in events {
        match event {
            LoreEvent::LockFileStatus(data) => locked.push(data.path.to_string()),
            LoreEvent::LockFileQuery(data) => locked.push(data.path.to_string()),
            LoreEvent::FilterExclude(data) => left_out.push((data.path.to_string(), data.reason)),
            _ => {}
        }
    }
    (locked, left_out)
}

/// The status of the locks on `paths` in the instance at `root`: the call's status, and what
/// [`listed`] reads of its events.
async fn status(root: &Path, paths: &[&str]) -> (i32, (Vec<String>, Vec<(String, u8)>)) {
    let (events, callback) = recording_callback();
    let args = lore::lock::LoreLockFileStatusArgs {
        paths: paths_in(root, paths),
        branch: LoreString::default(),
    };
    let status = lore::lock::file_status(online(root), args, callback).await;
    let listed = listed(&events.lock().expect("the events"));
    (status, listed)
}

/// An acquisition, a status and a query of a file outside the view, not forced, leave it out,
/// through either lock service: the acquisition takes no lock, and the others report none.
#[tokio::test(flavor = "multi_thread")]
async fn an_acquisition_a_status_and_a_query_leave_out_a_file_outside_the_view() {
    let outside = vec![(String::from(OUTSIDE), FilterReason::View as u8)];
    for causal in [true, false] {
        let root = TempDir::new("lore-lock-outside-view-");
        let server = ScriptedLockServer::new();
        instance_with_a_view(root.path(), &server, causal).await;
        assert_eq!(
            status(root.path(), &[OUTSIDE]).await,
            (0, (Vec::new(), outside.clone())),
            "status, causal {causal}"
        );

        let (events, callback) = recording_callback();
        let args = lore::lock::LoreLockFileQueryArgs {
            branch: LoreString::default(),
            owner: LoreString::default(),
            path: LoreString::from(root.child(OUTSIDE).to_string_lossy().as_ref()),
        };
        let status = lore::lock::file_query(online(root.path()), args, callback).await;
        let reported = listed(&events.lock().expect("the events"));
        assert_eq!(
            (status, reported),
            (0, (Vec::new(), outside.clone())),
            "query, causal {causal}"
        );

        assert_eq!(release(root.path(), false, &[OUTSIDE]).await.status, 0);
        let (status, events) = acquire_paths(root.path(), paths_in(root.path(), &[OUTSIDE])).await;
        assert_eq!(
            (status, listed(&events).1),
            (0, outside.clone()),
            "acquisition, causal {causal}"
        );
        assert_eq!(held(&server), 1, "acquisition, causal {causal}");
    }
}

/// An acquisition of a path the tree doesn't hold fails, and leaves nothing out, where a release
/// leaves the path out: under rules that ignore a file there and include a directory.
#[tokio::test(flavor = "multi_thread")]
async fn an_acquisition_of_a_missing_path_fails_where_a_release_leaves_it_out() {
    for (causal, code) in [
        (true, LoreErrorCode::FileNotFound),
        (false, LoreErrorCode::NodeNotFound),
    ] {
        let root = TempDir::new("lore-lock-acquire-missing-");
        let server = ScriptedLockServer::new();
        let rules = RULES_LISTING_WHAT_TO_KEEP;
        instance_ignoring(root.path(), &server, causal, rules).await;

        let paths = paths_in(root.path(), &["dir0/new.log"]);
        let (status, events) = acquire_paths(root.path(), paths).await;

        assert_eq!(status, code as i32, "causal {causal}");
        assert_eq!(listed(&events).1, [], "causal {causal}");
    }
}

/// A status of a path the tree doesn't hold, below a directory the view leaves out, is left out by
/// the view.
#[tokio::test(flavor = "multi_thread")]
async fn a_status_of_a_missing_path_outside_the_view_is_left_out_by_the_view() {
    for causal in [true, false] {
        let root = TempDir::new("lore-lock-status-missing-");
        let server = ScriptedLockServer::new();
        instance_with_a_view(root.path(), &server, causal).await;

        let left_out = vec![(String::from("dir1/missing.txt"), FilterReason::View as u8)];
        assert_eq!(
            status(root.path(), &["dir1/missing.txt"]).await,
            (0, (Vec::new(), left_out)),
            "causal {causal}"
        );
    }
}

/// Through the causal lock service, a release of a directory the view leaves out fails as an invalid
/// path, as one of a directory it keeps does.
#[tokio::test(flavor = "multi_thread")]
async fn a_release_of_a_directory_outside_the_view_is_an_invalid_path() {
    let root = TempDir::new("lore-lock-release-outside-view-directory-");
    let server = ScriptedLockServer::new();
    instance_with_a_view(root.path(), &server, true).await;
    for directory in ["dir0", "dir1"] {
        let released = release(root.path(), false, &[directory]).await;
        assert_eq!(
            released.status,
            LoreErrorCode::InvalidPath as i32,
            "{directory}"
        );
    }
    assert_eq!(held(&server), PATHS.len());
}

/// A release leaves out a path the ignore rules name and the revision doesn't hold, inside the
/// view or outside it, reports it in a filter event, and releases the locks on the files named with
/// it, all of them held, one that the ignore rules name and the revision holds among them.
#[tokio::test(flavor = "multi_thread")]
async fn a_release_leaves_out_an_ignored_path_the_revision_does_not_hold() {
    for causal in [true, false] {
        for (ignored, rules) in [
            ("dir0/new.log", RULES),
            ("dir1/new.log", RULES),
            ("dir0/new.log", RULES_INCLUDING_BELOW),
            ("dir0/new.log", RULES_LISTING_WHAT_TO_KEEP),
            ("dir0/build", RULES_NAMING_A_DIRECTORY),
        ] {
            let root = TempDir::new("lore-lock-release-ignored-");
            let server = ScriptedLockServer::new();
            instance_ignoring(root.path(), &server, causal, rules).await;

            let released = release(root.path(), false, &[INSIDE, ignored, OUTSIDE]).await;

            let case = format!("causal {causal}, {ignored}, {rules:?}");
            let expected = Release {
                status: 0,
                reports: vec![(PATHS.len() as u64, 0)],
                released: PATHS.iter().map(ToString::to_string).collect(),
                left_out: vec![(String::from(ignored), FilterReason::Ignore as u8)],
            };
            assert_eq!(released, expected, "{case}");
            assert_eq!(held(&server), 0, "{case}");
        }
    }
}

/// Through the original lock service, a release checks its paths against the staged tree: it doesn't
/// leave out an ignored file that is staged and not committed, whose held lock it releases, and
/// leaves out the old path of an ignored file staged as moved, whose lock stays held.
#[tokio::test(flavor = "multi_thread")]
async fn an_original_release_checks_an_ignored_path_against_the_staged_tree() {
    let root = TempDir::new("lore-lock-release-ignored-staged-");
    let server = ScriptedLockServer::new();
    instance_ignoring(root.path(), &server, false, RULES).await;
    std::fs::write(root.child("dir0/new.log"), "new").expect("write a file");
    let path = |name: &str| LoreString::from(root.child(name).to_string_lossy().as_ref());
    let staged = lore::file::stage(
        LoreGlobalArgs {
            force: 1,
            ..globals_at(root.path())
        },
        lore::file::LoreFileStageArgs {
            paths: paths_in(root.path(), &["dir0/new.log"]),
            case_change: 0,
            scan: 0,
        },
        None,
    )
    .await;
    assert_eq!(staged, 0, "stage the ignored file");
    std::fs::rename(root.child(INSIDE), root.child("dir0/moved.txt")).expect("move the file");
    let moved = lore::file::stage_move(
        globals_at(root.path()),
        lore::file::LoreFileStageMoveArgs {
            from_path: path(INSIDE),
            to_path: path("dir0/moved.txt"),
        },
        None,
    )
    .await;
    assert_eq!(moved, 0, "stage the move");
    let new = paths_in(root.path(), &["dir0/new.log"]);
    assert_eq!(acquire_paths(root.path(), new).await.0, 0);

    let released = release(root.path(), false, &[INSIDE, "dir0/new.log"]).await;

    let expected = Release {
        status: 0,
        reports: vec![(1, 0)],
        released: vec![String::from("dir0/new.log")],
        left_out: vec![(String::from(INSIDE), FilterReason::Ignore as u8)],
    };
    assert_eq!(released, expected);
    assert_eq!(server.legacy_held(), PATHS);
}

/// A release that leaves out every path it names, a dry run or not, succeeds, asks the server
/// nothing and reports no release, so it says of no lock that it wasn't found.
#[tokio::test(flavor = "multi_thread")]
async fn a_release_that_leaves_out_every_path_reports_no_release() {
    for (causal, dry_run) in [(true, 0), (true, 1), (false, 0), (false, 1)] {
        let root = TempDir::new("lore-lock-release-all-ignored-");
        let server = ScriptedLockServer::new();
        instance_ignoring(root.path(), &server, causal, RULES).await;

        let globals = LoreGlobalArgs {
            dry_run,
            ..online(root.path())
        };
        let named = ["dir0/new.log", "dir1/new.log"];
        let released = release_with(globals, root.path(), false, &named).await;

        let expected = Release {
            status: 0,
            reports: Vec::new(),
            released: Vec::new(),
            left_out: named
                .map(|path| (String::from(path), FilterReason::Ignore as u8))
                .to_vec(),
        };
        assert_eq!(released, expected, "causal {causal}, dry run {dry_run}");
        assert_eq!(
            release_requests(&server),
            0,
            "causal {causal}, dry run {dry_run}"
        );
        assert_eq!(
            held(&server),
            PATHS.len(),
            "causal {causal}, dry run {dry_run}"
        );
    }
}

/// A forced release asks no filter: a path the ignore rules name and the revision doesn't hold
/// fails it through the causal lock service, as any missing path does, and through the original one
/// is asked for as any path is.
#[tokio::test(flavor = "multi_thread")]
async fn a_forced_release_does_not_leave_out_an_ignored_path() {
    for (causal, status, reports) in [
        (true, LoreErrorCode::FileNotFound as i32, Vec::new()),
        (false, 0, vec![(0, 1)]),
    ] {
        let root = TempDir::new("lore-lock-release-ignored-forced-");
        let server = ScriptedLockServer::new();
        instance_ignoring(root.path(), &server, causal, RULES).await;

        let released = release(root.path(), true, &["dir0/new.log"]).await;

        let expected = Release {
            status,
            reports,
            released: Vec::new(),
            left_out: Vec::new(),
        };
        assert_eq!(released, expected, "causal {causal}");
    }
}
