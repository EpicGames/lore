// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
//! Renewing the leases of locks from the library: which locks a call asks to renew, and what it
//! reports of each file.

use lore_revision::filter::FilterReason;
use lore_transport::test_util::lock_server::RENEWED_UNTIL;

use super::*;

/// A group of a renewal's report: whether its files are those not renewed, which follow one
/// another, and each file's path and expiry, zero for a file not renewed.
type Group = (bool, Vec<(String, u64)>);

/// Renews in the instance `globals` name the locks `branch` holds on `paths`, and answers the
/// call's status and the groups it reported. Checks that it left out no path, and otherwise as
/// [`renew_leaving_out`] does.
async fn renew(
    globals: LoreGlobalArgs,
    paths: LoreArray<LoreString>,
    branch: &str,
) -> (i32, Vec<Group>) {
    let (status, groups, left_out) = renew_leaving_out(globals, paths, branch).await;
    assert_eq!(left_out, []);
    (status, groups)
}

/// [`renew`], answering also each path a filter left out, with the filter's reason. Checks that the
/// locks renewed are as many as their begin event says, and the error code of each file not renewed.
async fn renew_leaving_out(
    globals: LoreGlobalArgs,
    paths: LoreArray<LoreString>,
    branch: &str,
) -> (i32, Vec<Group>, Vec<(String, u8)>) {
    let (events, callback) = recording_callback();
    let status = lore::lock::file_renew(
        globals,
        lore::lock::LoreLockFileRenewArgs {
            paths,
            branch: LoreString::from(branch),
        },
        callback,
    )
    .await;
    let mut groups: Vec<Group> = Vec::new();
    let mut counts = Vec::new();
    let mut left_out = Vec::new();
    for event in events.lock().expect("the events").iter() {
        match event {
            LoreEvent::LockFileRenewBegin(data) => {
                counts.push(data.count as usize);
                groups.push((false, Vec::new()));
            }
            LoreEvent::LockFileNotRenewed(data) => {
                assert_eq!(data.error_code, LoreErrorCode::LockNotFound);
                if !groups.last().is_some_and(|(not_renewed, _)| *not_renewed) {
                    groups.push((true, Vec::new()));
                }
                let (_, files) = groups.last_mut().expect("the group");
                files.push((data.path.to_string(), 0));
            }
            LoreEvent::LockFileRenew(data) => groups
                .last_mut()
                .expect("a group starts before its files")
                .1
                .push((data.path.to_string(), data.expires_at)),
            LoreEvent::FilterExclude(data) => {
                left_out.push((data.path.to_string(), data.reason));
            }
            _ => {}
        }
    }
    let renewed: Vec<usize> = groups
        .iter()
        .filter(|(not_renewed, _)| !not_renewed)
        .map(|(_, files)| files.len())
        .collect();
    assert_eq!(counts, renewed);
    (status, groups, left_out)
}

/// The user a server that is `authenticated`, or neither that nor trusting unsigned identities,
/// records the caller of [`online`] as.
fn recorded_as(authenticated: bool) -> &'static str {
    if authenticated {
        "test-identity"
    } else {
        UNAUTHENTICATED_USER
    }
}

/// `paths`, each with the expiry `expires_at`.
fn until(paths: &[&str], expires_at: u64) -> Vec<(String, u64)> {
    paths
        .iter()
        .map(|path| (path.to_string(), expires_at))
        .collect()
}

/// The repository and branch the locks the instance of `server` acquired are held in.
fn repository_and_branch(server: &ScriptedLockServer) -> (RepositoryId, bytes::Bytes) {
    let acquisition = &server.acquisitions()[0];
    (acquisition.repository, acquisition.open.branch.clone())
}

/// The id of the file at `path` in the instance at `root`, as a renewal of its lock names it.
async fn file_id_of(
    root: &std::path::Path,
    server: &ScriptedLockServer,
    path: &str,
) -> bytes::Bytes {
    let path = LoreString::from(root.join(path).to_string_lossy().as_ref());
    renew(
        online(root),
        LoreArray::from(vec![path].into_boxed_slice()),
        "",
    )
    .await;
    let renewals = server.renewals();
    renewals.last().expect("the renewal").file_ids[0].clone()
}

/// A renewal reports each lock renewed with its new expiry, and each file another user holds, or
/// nobody does, in a group of its own, for which it fails once it has renewed the others, with one
/// `Renew` request and no other.
#[tokio::test(flavor = "multi_thread")]
async fn a_renewal_reports_each_expiry_and_the_files_not_held_apart() {
    let root = TempDir::new("lore-lock-renew-");
    let server = ScriptedLockServer::new();
    instance_holding(root.path(), &server, true).await;

    let (status, groups) = renew(online(root.path()), named_paths(root.path()), "").await;
    assert_eq!(status, 0);
    assert_eq!(groups, [(false, until(&PATHS, RENEWED_UNTIL))]);

    let (repository, branch) = repository_and_branch(&server);
    let first = file_id_of(root.path(), &server, PATHS[0]).await;
    server.hold_for(repository, first, branch.clone(), "bob");
    let (status, groups) = renew(online(root.path()), named_paths(root.path()), "").await;
    assert_eq!(status, LoreErrorCode::LockNotFound as i32);
    assert_eq!(
        groups,
        [
            (false, until(&PATHS[1..], RENEWED_UNTIL)),
            (true, until(&PATHS[..1], 0))
        ]
    );

    for entry in &server.acquisitions()[0].entries {
        server.hold_for(repository, entry.file_id.clone(), branch.clone(), "bob");
    }
    let (status, groups) = renew(online(root.path()), named_paths(root.path()), "").await;
    assert_eq!(status, LoreErrorCode::LockNotFound as i32);
    assert_eq!(groups, [(true, until(&PATHS, 0))]);

    let renewals = server.renewals();
    assert_eq!(
        renewals.len(),
        4,
        "three renewals, and the one that finds the file"
    );
    assert!(renewals.iter().all(|request| request.branch == branch));
    assert!(server.queries().is_empty());
    assert!(server.statuses().is_empty());
}

/// A renewal that names no path renews every lock the branch holds for the caller, a file the
/// instance's revision doesn't hold named by its ID, and asks for no other user's.
#[tokio::test(flavor = "multi_thread")]
async fn with_no_path_every_lock_of_the_caller_is_renewed() {
    for authenticated in [true, false] {
        let root = TempDir::new("lore-lock-renew-all-");
        let server = ScriptedLockServer::new();
        server.serve_as(recorded_as(authenticated));
        instance_holding(root.path(), &server, authenticated).await;
        let (repository, branch) = repository_and_branch(&server);
        let gone = lore_base::types::Context::from([0xff; 16]);
        server.hold(repository, bytes::Bytes::from(gone), branch.clone());
        if authenticated {
            server.hold_for(repository, vec![7; 16], branch.clone(), "bob");
        }

        let (status, groups) = renew(online(root.path()), LoreArray::default(), "").await;
        assert_eq!(status, 0);
        let mut expected = until(&PATHS, RENEWED_UNTIL);
        expected.push((format!("file {gone}"), RENEWED_UNTIL));
        assert_eq!(groups, [(false, expected)], "authenticated {authenticated}");
        assert_eq!(server.queries().len(), 1);
        assert_eq!(server.queries()[0].branch, branch);
        let owner = if authenticated { "test-identity" } else { "" };
        assert_eq!(server.queries()[0].owner, owner);
        let renewals = server.renewals();
        assert_eq!(renewals.len(), 1);
        assert_eq!(renewals[0].file_ids.len(), PATHS.len() + 1);
    }
}

/// A renewal that names no path, where the branch holds no lock for the caller, reports an empty
/// group, asks to renew nothing, and succeeds.
#[tokio::test(flavor = "multi_thread")]
async fn with_no_path_and_no_lock_nothing_is_renewed() {
    let root = TempDir::new("lore-lock-renew-none-");
    let server = ScriptedLockServer::new();
    instance_locking(
        root.path(),
        EnvironmentServerConfig {
            causal_locks: true,
            ..EnvironmentServerConfig::default()
        },
        &server,
        false,
    )
    .await;

    let renewed = renew(online(root.path()), LoreArray::default(), "").await;
    assert_eq!(renewed, (0, vec![(false, Vec::new())]));
    assert!(server.renewals().is_empty());
}

/// A dry run reports the locks it would ask to renew, with no expiry, and renews none.
#[tokio::test(flavor = "multi_thread")]
async fn a_dry_run_renews_nothing() {
    let root = TempDir::new("lore-lock-renew-dry-");
    let server = unauthenticating_server();
    instance_holding(root.path(), &server, false).await;
    for (paths, queries) in [(named_paths(root.path()), 0), (LoreArray::default(), 1)] {
        let dry_run = LoreGlobalArgs {
            dry_run: 1,
            ..online(root.path())
        };
        let renewed = renew(dry_run, paths, "").await;
        assert_eq!(renewed, (0, vec![(false, until(&PATHS, 0))]));
        assert_eq!(server.queries().len(), queries);
    }
    assert!(server.renewals().is_empty());
}

/// A renewal asks for the locks of the branch it names rather than the one the instance is on. A
/// branch the server doesn't have, as before its first push, holds no lock.
#[tokio::test(flavor = "multi_thread")]
async fn a_renewal_renews_on_the_branch_it_names() {
    let root = TempDir::new("lore-lock-renew-branch-");
    let server = unauthenticating_server();
    instance_holding(root.path(), &server, false).await;
    let (_, main) = repository_and_branch(&server);
    create(online(root.path()), "feature").await;

    let (status, groups) = renew(online(root.path()), named_paths(root.path()), "").await;
    assert_eq!(status, LoreErrorCode::LockNotFound as i32);
    assert_eq!(groups, [(true, until(&PATHS, 0))]);
    let feature = server.renewals()[0].branch.clone();
    assert_ne!(feature, main);
    server.lack_branch(feature);
    assert_eq!(
        renew(online(root.path()), named_paths(root.path()), "").await,
        (LoreErrorCode::LockNotFound as i32, groups)
    );
    assert_eq!(
        renew(online(root.path()), LoreArray::default(), "").await,
        (0, vec![(false, Vec::new())])
    );
    for paths in [named_paths(root.path()), LoreArray::default()] {
        let name = lore_revision::branch::DEFAULT_DEFAULT_NAME;
        let (status, groups) = renew(online(root.path()), paths, name).await;
        assert_eq!(status, 0);
        assert_eq!(groups, [(false, until(&PATHS, RENEWED_UNTIL))]);
    }
    assert!(
        server.renewals()[1..]
            .iter()
            .all(|request| request.branch == main)
    );
}

/// A renewal renews the lock on a file the view leaves out, by its path and with no path named.
#[tokio::test(flavor = "multi_thread")]
async fn a_lock_outside_the_view_is_renewed() {
    let root = TempDir::new("lore-lock-renew-view-");
    let server = unauthenticating_server();
    instance_holding(root.path(), &server, false).await;
    std::fs::write(root.path().join(".lore").join("view"), "/dir1/\n").expect("write the view");

    for paths in [named_paths(root.path()), LoreArray::default()] {
        let renewed = renew(online(root.path()), paths, "").await;
        assert_eq!(renewed, (0, vec![(false, until(&PATHS, RENEWED_UNTIL))]));
    }
}

/// Where a lock on the branch is held for a named user, a server without authentication records
/// callers by the identity they send, so a renewal that names no path leaves out a lock held for a
/// caller that sent none.
#[tokio::test(flavor = "multi_thread")]
async fn a_lock_of_a_caller_without_an_identity_is_left_out() {
    let root = TempDir::new("lore-lock-renew-unsigned-");
    let server = ScriptedLockServer::new();
    server.serve_as("test-identity");
    instance_holding(root.path(), &server, false).await;
    let (repository, branch) = repository_and_branch(&server);
    let first = file_id_of(root.path(), &server, PATHS[0]).await;
    let user = UNAUTHENTICATED_USER;
    server.hold_for(repository, first, branch, user);

    for (dry_run, expires_at) in [(0, RENEWED_UNTIL), (1, 0)] {
        let globals = LoreGlobalArgs {
            dry_run,
            ..online(root.path())
        };
        let renewed = renew(globals, LoreArray::default(), "").await;
        assert_eq!(renewed, (0, vec![(false, until(&PATHS[1..], expires_at))]));
    }
}

/// A renewal that names no path fails where a lock it lists has gone by the time it is renewed,
/// whether or not the server names its users, and names the file apart from those renewed.
#[tokio::test(flavor = "multi_thread")]
async fn with_no_path_a_listed_lock_that_went_fails_the_renewal() {
    for authenticated in [true, false] {
        let root = TempDir::new("lore-lock-renew-gone-");
        let server = ScriptedLockServer::new();
        server.serve_as(recorded_as(authenticated));
        instance_holding(root.path(), &server, authenticated).await;
        let (repository, _) = repository_and_branch(&server);
        let gone = file_id_of(root.path(), &server, PATHS[0]).await;
        server.drop_at_renewal(repository, gone);

        let (status, groups) = renew(online(root.path()), LoreArray::default(), "").await;
        assert_eq!(status, LoreErrorCode::LockNotFound as i32);
        assert_eq!(
            groups,
            [
                (false, until(&PATHS[1..], RENEWED_UNTIL)),
                (true, until(&PATHS[..1], 0))
            ],
            "authenticated {authenticated}"
        );
    }
}

/// A file the server leaves out of its answers counts as one whose lock isn't held.
#[tokio::test(flavor = "multi_thread")]
async fn a_file_the_server_doesn_t_answer_fails_the_renewal() {
    let root = TempDir::new("lore-lock-renew-unanswered-");
    let server = unauthenticating_server();
    instance_holding(root.path(), &server, false).await;
    let first = file_id_of(root.path(), &server, PATHS[0]).await;
    server.leave_renewal_unanswered(first);

    for paths in [named_paths(root.path()), LoreArray::default()] {
        let (status, groups) = renew(online(root.path()), paths, "").await;
        assert_eq!(status, LoreErrorCode::LockNotFound as i32);
        assert_eq!(
            groups,
            [
                (false, until(&PATHS[1..], RENEWED_UNTIL)),
                (true, until(&PATHS[..1], 0))
            ]
        );
    }
}

/// A renewal the server refuses, can't serve as its lock store is unavailable, or whose connection
/// drops, fails with a code of its own, and reports no file.
#[tokio::test(flavor = "multi_thread")]
async fn a_renewal_the_server_refuses_fails_and_reports_nothing() {
    let root = TempDir::new("lore-lock-renew-refused-");
    let server = unauthenticating_server();
    instance_holding(root.path(), &server, false).await;
    let (repository, _) = repository_and_branch(&server);
    let refused = (
        Status::permission_denied("refused"),
        LoreErrorCode::NotAuthorized,
    );
    for (refusal, code) in std::iter::once(refused).chain(store_failures()) {
        server.fail_renewals_of(repository, refusal);
        for paths in [named_paths(root.path()), LoreArray::default()] {
            let renewed = renew(online(root.path()), paths, "").await;
            assert_eq!(renewed, (code as i32, Vec::new()));
        }
    }
}

/// A renewal that names no path fails with `LORE_ERROR_CODE_UNAVAILABLE` where the listing of the
/// locks meets an unavailable lock store, and with `LORE_ERROR_CODE_DISCONNECTED` where it meets a
/// dropped connection; either way it sends no request after the listing's own attempts.
#[tokio::test(flavor = "multi_thread")]
async fn a_renewal_whose_listing_fails_asks_for_nothing() {
    let root = TempDir::new("lore-lock-renew-listing-");
    let server = unauthenticating_server();
    instance_holding(root.path(), &server, false).await;
    for (failure, code) in store_failures() {
        server.fail_requests(failure);
        let renewed = renew(online(root.path()), LoreArray::default(), "").await;
        assert_eq!(renewed, (code as i32, Vec::new()));
    }
    assert_eq!(
        server.failed_requests(),
        2 * usize::from(lore_transport::grpc::MAX_RECONNECTS_PER_OP)
    );
}

/// A renewal leaves out a path the ignore rules name and the revision doesn't hold, inside the view
/// or outside it, reports it in a filter event, and renews the locks on the files named with it,
/// one that the ignore rules name and the revision holds and one outside the view among them.
#[tokio::test(flavor = "multi_thread")]
async fn a_renewal_leaves_out_an_ignored_path_the_revision_does_not_hold() {
    for (ignored, rules) in [
        ("dir0/new.log", RULES),
        ("dir1/new.log", RULES),
        ("dir0/new.log", RULES_LISTING_WHAT_TO_KEEP),
        ("dir0/build", RULES_NAMING_A_DIRECTORY),
    ] {
        let root = TempDir::new("lore-lock-renew-ignored-");
        let server = ScriptedLockServer::new();
        instance_ignoring(root.path(), &server, true, rules).await;

        let paths = paths_in(root.path(), &[PATHS[0], ignored, PATHS[1]]);
        let renewed = renew_leaving_out(online(root.path()), paths, "").await;

        let left_out = vec![(String::from(ignored), FilterReason::Ignore as u8)];
        assert_eq!(
            renewed,
            (0, vec![(false, until(&PATHS, RENEWED_UNTIL))], left_out),
            "{ignored}, {rules:?}"
        );
    }
}

/// A file the ignore rules name and the revision holds is renewed as any other, named alone too.
#[tokio::test(flavor = "multi_thread")]
async fn an_ignored_file_the_revision_holds_is_renewed() {
    let root = TempDir::new("lore-lock-renew-ignored-held-");
    let server = ScriptedLockServer::new();
    instance_ignoring(root.path(), &server, true, RULES).await;

    let paths = paths_in(root.path(), &[INSIDE]);
    let renewed = renew(online(root.path()), paths, "").await;

    assert_eq!(renewed, (0, vec![(false, until(&[INSIDE], RENEWED_UNTIL))]));
}

/// A renewal that leaves out every path it names, a dry run or not, succeeds, asks the server
/// nothing and reports no lock, so it doesn't say that there was none to renew.
#[tokio::test(flavor = "multi_thread")]
async fn a_renewal_that_leaves_out_every_path_reports_no_lock() {
    let root = TempDir::new("lore-lock-renew-all-ignored-");
    let server = ScriptedLockServer::new();
    instance_ignoring(root.path(), &server, true, RULES).await;
    for dry_run in [0, 1] {
        let globals = LoreGlobalArgs {
            dry_run,
            ..online(root.path())
        };
        let paths = paths_in(root.path(), &["dir0/new.log"]);
        let renewed = renew_leaving_out(globals, paths, "").await;

        let left_out = vec![(String::from("dir0/new.log"), FilterReason::Ignore as u8)];
        assert_eq!(renewed, (0, Vec::new(), left_out), "dry run {dry_run}");
    }
    assert!(server.renewals().is_empty());
    assert!(server.queries().is_empty());
    assert!(server.statuses().is_empty());
}

/// A forced renewal asks no filter, as a forced release does: a path the ignore rules name and the
/// revision doesn't hold fails it as any missing path does, and it renews no lock.
#[tokio::test(flavor = "multi_thread")]
async fn a_forced_renewal_does_not_leave_out_an_ignored_path() {
    let root = TempDir::new("lore-lock-renew-ignored-forced-");
    let server = ScriptedLockServer::new();
    instance_ignoring(root.path(), &server, true, RULES).await;

    let globals = LoreGlobalArgs {
        force: 1,
        ..online(root.path())
    };
    let paths = paths_in(root.path(), &[INSIDE, "dir0/new.log"]);
    let renewed = renew(globals, paths, "").await;

    assert_eq!(renewed, (LoreErrorCode::FileNotFound as i32, Vec::new()));
    assert!(server.renewals().is_empty());
}

/// A path the instance's revision doesn't hold and no ignore rule names, and one that names a
/// directory, each fails the renewal with a code of its own before it asks to renew any lock.
#[tokio::test(flavor = "multi_thread")]
async fn a_renewal_of_a_path_that_names_no_file_asks_for_nothing() {
    let root = TempDir::new("lore-lock-renew-missing-");
    let server = ScriptedLockServer::new();
    instance_holding(root.path(), &server, false).await;
    std::fs::write(root.path().join(".loreignore"), RULES).expect("write the ignore file");

    for (path, code) in [
        ("dir0/missing.txt", LoreErrorCode::FileNotFound),
        ("dir1", LoreErrorCode::InvalidPath),
    ] {
        let paths = [PATHS[0], path]
            .map(|path| LoreString::from(root.path().join(path).to_string_lossy().as_ref()));
        let paths = LoreArray::from(paths.to_vec().into_boxed_slice());
        let renewed = renew(online(root.path()), paths, "").await;
        assert_eq!(renewed, (code as i32, Vec::new()), "{path}");
    }
    assert!(server.renewals().is_empty());
}

/// Against a server that doesn't serve causal locks, a renewal fails with no request and no lock
/// event, and doesn't say that it uses the original lock service.
#[tokio::test(flavor = "multi_thread")]
async fn a_renewal_without_causal_locks_is_refused() {
    lore::log::initialize();
    let root = TempDir::new("lore-lock-renew-original-");
    let server = ScriptedLockServer::new();
    instance_locking(
        root.path(),
        EnvironmentServerConfig::default(),
        &server,
        false,
    )
    .await;
    for paths in [named_paths(root.path()), LoreArray::default()] {
        let (events, callback) = recording_callback();
        let status = lore::lock::file_renew(
            online(root.path()),
            lore::lock::LoreLockFileRenewArgs {
                paths,
                branch: LoreString::default(),
            },
            callback,
        )
        .await;
        let events = events.lock().expect("the events").clone();
        assert_eq!(status, LoreErrorCode::InvalidArguments as i32);
        assert_eq!(fallback_warnings(&events), 0);
        assert!(!events.iter().any(|event| matches!(
            event,
            LoreEvent::LockFileRenewBegin(_)
                | LoreEvent::LockFileRenew(_)
                | LoreEvent::LockFileNotRenewed(_)
        )));
    }
    assert!(server.renewals().is_empty());
    assert!(server.queries().is_empty());
    assert_eq!(server.legacy_requests(), (0, 0));
}
