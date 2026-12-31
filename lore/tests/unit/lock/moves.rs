// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
//! Moving locks between branches from the library: an acquisition that names the branch its locks
//! move from, and what a branch create or switch says of the locks left on the branch it leaves.

use lore_revision::lock::UNAUTHENTICATED_USER;

use super::*;

/// The branch every instance starts on.
const MAIN: &str = lore_revision::branch::DEFAULT_DEFAULT_NAME;

/// The branch the tests create.
const FEATURE: &str = "feature";

/// A lock server that records every caller as the one user a server without authentication does.
fn unauthenticating_server() -> Arc<ScriptedLockServer> {
    let server = ScriptedLockServer::new();
    server.serve_as(UNAUTHENTICATED_USER);
    server
}

/// Acquires in the instance `globals` name the locks on `paths`, moving those `from` holds, and
/// answers the call's status and the events it delivered.
async fn acquire_from(
    globals: LoreGlobalArgs,
    paths: LoreArray<LoreString>,
    from: &str,
) -> (i32, Vec<LoreEvent>) {
    acquire_from_partial(globals, paths, from, false).await
}

/// [`acquire_from`], keeping what is granted where others are denied where `partial`.
async fn acquire_from_partial(
    globals: LoreGlobalArgs,
    paths: LoreArray<LoreString>,
    from: &str,
    partial: bool,
) -> (i32, Vec<LoreEvent>) {
    let (events, callback) = recording_callback();
    let status = lore::lock::file_acquire(
        globals,
        lore::lock::LoreLockFileAcquireArgs {
            paths,
            branch: LoreString::default(),
            partial: u8::from(partial),
            override_indeterminate: 0,
            owner: LoreString::default(),
            branch_from: LoreString::from(from),
        },
        callback,
    )
    .await;
    let events = events.lock().expect("the events").clone();
    (status, events)
}

/// Creates the branch `name` in the instance `globals` name, and answers the events the create
/// delivered.
async fn create(globals: LoreGlobalArgs, name: &str) -> Vec<LoreEvent> {
    let (events, callback) = recording_callback();
    let status = lore::branch::create(
        globals,
        lore::branch::LoreBranchCreateArgs {
            branch: LoreString::from(name),
            category: LoreString::default(),
            id: LoreString::default(),
            scope: LoreString::default(),
        },
        callback,
    )
    .await;
    assert_eq!(status, 0, "create {name}");
    events.lock().expect("the events").clone()
}

/// Switches the instance at `root` to `name`, resetting its edits where `reset`, and answers the
/// events the switch delivered.
async fn switch(root: &std::path::Path, name: &str, reset: bool) -> Vec<LoreEvent> {
    switch_with(online(root), name, reset).await
}

/// [`switch`], in the instance `globals` name and under them.
async fn switch_with(globals: LoreGlobalArgs, name: &str, reset: bool) -> Vec<LoreEvent> {
    let (events, callback) = recording_callback();
    let status = lore::branch::switch(
        globals,
        lore::branch::LoreBranchSwitchArgs {
            branch: LoreString::from(name),
            revision: LoreString::default(),
            reset: u8::from(reset),
            bare: 0,
        },
        callback,
    )
    .await;
    assert_eq!(status, 0, "switch to {name}");
    events.lock().expect("the events").clone()
}

/// Writes other content to the first of [`PATHS`] in the instance at `root`, and marks it dirty.
async fn edit(root: &std::path::Path) {
    let path = root.join(PATHS[0]);
    std::fs::write(&path, "an edit").expect("write a file");
    let status = lore::file::dirty(
        online(root),
        lore::file::LoreFileDirtyArgs {
            paths: LoreArray::from(
                vec![LoreString::from(path.to_string_lossy().as_ref())].into_boxed_slice(),
            ),
            check_dirty: 0,
        },
        None,
    )
    .await;
    assert_eq!(status, 0, "mark the edit dirty");
}

/// The commands that move a lock from `from` the warnings of `events` name, by the file each moves.
fn suggested(events: &[LoreEvent], from: &str) -> Vec<String> {
    let command = format!("lore lock acquire --from {from} ");
    events
        .iter()
        .filter_map(|event| match event {
            LoreEvent::Log(log) if log.level == LoreLogLevel::Warn => Some(log.message.to_string()),
            _ => None,
        })
        .flat_map(|message| {
            message
                .lines()
                .filter_map(|line| line.trim().strip_prefix(&command).map(str::to_owned))
                .collect::<Vec<_>>()
        })
        .collect()
}

/// An acquisition that names no path and a branch to move locks from lists that branch's locks,
/// and asks for each of the caller's to move to the branch the instance is on.
#[tokio::test(flavor = "multi_thread")]
async fn with_no_path_every_lock_of_the_source_branch_moves() {
    let root = TempDir::new("lore-lock-move-all-");
    let server = unauthenticating_server();
    instance_holding(root.path(), &server, false).await;
    let main = server.acquisitions()[0].open.branch.clone();
    create(online(root.path()), FEATURE).await;
    server.answer_others(v1::EntryResult {
        moved: true,
        ..v1::EntryResult::default()
    });

    let (status, events) = acquire_from(online(root.path()), LoreArray::default(), MAIN).await;

    assert_eq!(status, 0);
    let mut moved = acquired(&events);
    moved.sort();
    assert_eq!(moved, PATHS);
    assert_eq!(server.queries()[0].branch, main);
    let acquisition = &server.acquisitions()[1];
    assert_eq!(acquisition.open.branch_from, main);
    assert!(acquisition.open.moves_only);
    assert_ne!(acquisition.open.branch, main);
    assert_eq!(acquisition.entries.len(), PATHS.len());
    assert!(acquisition.confirmed);
}

/// A move that names no path fails as not found where the server lacks the source branch once it has
/// listed its locks: it opens no acquisition without that branch, and takes no lock.
#[tokio::test(flavor = "multi_thread")]
async fn with_no_path_a_source_branch_gone_after_the_listing_fails_the_move() {
    let root = TempDir::new("lore-lock-move-gone-");
    let server = unauthenticating_server();
    instance_holding(root.path(), &server, false).await;
    create(online(root.path()), FEATURE).await;
    server.fail_acquisition(1, Status::not_found("Branch not found"));

    let (status, events) = acquire_from(online(root.path()), LoreArray::default(), MAIN).await;

    assert_eq!(status, LoreErrorCode::NotFound as i32);
    assert!(acquired(&events).is_empty());
    assert_eq!(server.acquisitions().len(), 2);
}

/// An acquisition that names paths and a branch to move locks from can take a new lock: it acquires
/// a file that branch holds no lock on.
#[tokio::test(flavor = "multi_thread")]
async fn with_paths_a_file_the_source_branch_holds_no_lock_on_is_acquired() {
    let root = TempDir::new("lore-lock-move-named-");
    let server = unauthenticating_server();
    instance_holding(root.path(), &server, false).await;
    create(online(root.path()), FEATURE).await;

    let (status, events) = acquire_from(online(root.path()), named_paths(root.path()), MAIN).await;

    assert_eq!((status, acquired(&events).len()), (0, PATHS.len()));
    let open = &server.acquisitions()[1].open;
    assert_eq!(open.branch_from.len(), 16);
    assert!(!open.moves_only);
}

/// Where a lock of the source branch is held for a named user, the server records callers by the
/// identity they send, so a move that names no path moves the caller's alone: it leaves out another
/// user's, and one held for a caller that sent no identity, each of which would deny it.
#[tokio::test(flavor = "multi_thread")]
async fn with_no_path_the_locks_of_other_callers_stay() {
    let root = TempDir::new("lore-lock-move-unnamed-");
    let server = ScriptedLockServer::new();
    server.serve_as("test-identity");
    instance_holding(root.path(), &server, false).await;
    let held = &server.acquisitions()[0];
    let main = held.open.branch.clone();
    let unnamed = held.entries[0].file_id.clone();
    server.hold_for(held.repository, vec![7; 16], main.clone(), "someone else");
    server.hold_for(held.repository, unnamed.clone(), main, UNAUTHENTICATED_USER);
    create(online(root.path()), FEATURE).await;
    server.answer(
        unnamed.clone(),
        v1::EntryResult {
            outcome: v1::Outcome::Contention as i32,
            ..v1::EntryResult::default()
        },
    );
    server.answer_others(v1::EntryResult {
        moved: true,
        ..v1::EntryResult::default()
    });

    let (status, events) = acquire_from(online(root.path()), LoreArray::default(), MAIN).await;

    assert_eq!((status, acquired(&events).len()), (0, PATHS.len() - 1));
    let asked = &server.acquisitions()[1].entries;
    assert_eq!(asked.len(), PATHS.len() - 1);
    assert!(asked.iter().all(|entry| entry.file_id != unnamed));
}

/// A lock of the source branch on a file the instance's revision doesn't hold is a denial: it stops
/// a move that names no path before it opens an acquisition, and a partial one moves the others and
/// fails. A dry run fails the same way, and reports what the command would ask for.
#[tokio::test(flavor = "multi_thread")]
async fn a_lock_on_a_file_the_revision_lacks_denies_a_move_that_names_no_path() {
    let root = TempDir::new("lore-lock-move-lacks-");
    let server = unauthenticating_server();
    instance_holding(root.path(), &server, false).await;
    let held = &server.acquisitions()[0];
    server.hold_for(
        held.repository,
        vec![7; 16],
        held.open.branch.clone(),
        UNAUTHENTICATED_USER,
    );
    create(online(root.path()), FEATURE).await;
    server.answer_others(v1::EntryResult {
        moved: true,
        ..v1::EntryResult::default()
    });

    for (dry_run, partial, asked, opened) in [
        (1, false, false, 1),
        (1, true, true, 1),
        (0, false, false, 1),
        (0, true, true, 2),
    ] {
        let globals = LoreGlobalArgs {
            dry_run,
            ..online(root.path())
        };
        let (status, events) =
            acquire_from_partial(globals, LoreArray::default(), MAIN, partial).await;
        let case = format!("dry run {dry_run}, partial {partial}");
        assert_eq!(status, LoreErrorCode::FileNotFound as i32, "{case}");
        let mut acquired = acquired(&events);
        acquired.sort();
        assert_eq!(acquired, if asked { &PATHS[..] } else { &[] }, "{case}");
        assert_eq!(server.acquisitions().len(), opened, "{case}");
    }
}

/// A dry run of a move that names no path reports each lock it would ask for, and a move from a
/// branch that holds no lock succeeds; neither opens an acquisition.
#[tokio::test(flavor = "multi_thread")]
async fn a_dry_run_or_an_empty_source_opens_no_acquisition() {
    let root = TempDir::new("lore-lock-move-dry-");
    let server = unauthenticating_server();
    instance_holding(root.path(), &server, false).await;
    create(online(root.path()), FEATURE).await;
    create(online(root.path()), "third").await;

    let dry_run = LoreGlobalArgs {
        dry_run: 1,
        ..online(root.path())
    };
    let (status, events) = acquire_from(dry_run, LoreArray::default(), MAIN).await;
    assert_eq!(status, 0);
    assert_eq!(acquired(&events), PATHS);

    let (status, events) = acquire_from(online(root.path()), LoreArray::default(), FEATURE).await;
    assert_eq!(status, 0);
    assert!(acquired(&events).is_empty());
    assert_eq!(server.acquisitions().len(), 1);
}

/// A move is refused as invalid arguments, with no lock request, from the branch that takes the
/// locks, and against a server that doesn't serve causal locks, with no warning that the command
/// uses the original lock service.
#[tokio::test(flavor = "multi_thread")]
async fn a_move_from_the_same_branch_or_without_causal_locks_is_refused() {
    lore::log::initialize();
    for (causal_locks, from) in [(true, MAIN), (false, FEATURE)] {
        let root = TempDir::new("lore-lock-move-refused-");
        let server = ScriptedLockServer::new();
        instance_locking(
            root.path(),
            EnvironmentServerConfig {
                causal_locks,
                ..EnvironmentServerConfig::default()
            },
            &server,
            false,
        )
        .await;
        create(online(root.path()), FEATURE).await;
        switch(root.path(), MAIN, false).await;

        for paths in [LoreArray::default(), named_paths(root.path())] {
            let (status, events) = acquire_from(online(root.path()), paths, from).await;
            assert_eq!(status, LoreErrorCode::InvalidArguments as i32);
            assert_eq!(fallback_warnings(&events), 0);
        }
        assert!(server.acquisitions().is_empty());
        assert!(server.queries().is_empty());
        assert_eq!(server.legacy_requests(), (0, 0));
    }
}

/// A move, with paths or with none, that fails because the server's lock store is unavailable
/// completes with `LORE_ERROR_CODE_UNAVAILABLE`, and one the server fails with a bare `UNAVAILABLE`
/// with `LORE_ERROR_CODE_DISCONNECTED`.
#[tokio::test(flavor = "multi_thread")]
async fn a_move_whose_store_is_unavailable_completes_as_unavailable() {
    let root = TempDir::new("lore-lock-move-unavailable-");
    let server = unauthenticating_server();
    instance_holding(root.path(), &server, false).await;
    create(online(root.path()), FEATURE).await;
    for (failure, code) in store_failures() {
        server.fail_requests(failure);
        for paths in [LoreArray::default(), named_paths(root.path())] {
            let named = paths.len();
            let (status, events) = acquire_from(online(root.path()), paths, MAIN).await;
            assert_eq!(status, code as i32, "{named} paths");
            assert!(acquired(&events).is_empty(), "{named} paths");
        }
    }
}

/// A dry run that names paths refuses a source branch the command refuses, with no request.
#[tokio::test(flavor = "multi_thread")]
async fn a_dry_run_with_paths_refuses_a_source_branch_the_command_refuses() {
    let root = TempDir::new("lore-lock-move-dry-source-");
    let server = unauthenticating_server();
    instance_holding(root.path(), &server, false).await;
    create(online(root.path()), FEATURE).await;
    for (from, refused) in [(MAIN, 0), (FEATURE, LoreErrorCode::InvalidArguments as i32)] {
        let dry_run = LoreGlobalArgs {
            dry_run: 1,
            ..online(root.path())
        };
        let (status, _) = acquire_from(dry_run, named_paths(root.path()), from).await;
        assert_eq!(status, refused, "{from}");
    }
    assert_eq!(server.acquisitions().len(), 1);
}

/// A create and a switch that carry an edit each name the edited file whose lock the branch left
/// holds, with the command that moves it, and move nothing; a file with no edit isn't named.
#[tokio::test(flavor = "multi_thread")]
async fn a_create_and_a_switch_name_the_locked_files_whose_edits_they_carry() {
    lore::log::initialize();
    let root = TempDir::new("lore-lock-carried-");
    let server = unauthenticating_server();
    instance_holding(root.path(), &server, false).await;
    edit(root.path()).await;

    let created = create(online(root.path()), FEATURE).await;
    assert_eq!(suggested(&created, MAIN), [PATHS[0]]);

    let back = switch(root.path(), MAIN, false).await;
    assert!(
        suggested(&back, FEATURE).is_empty(),
        "the branch left holds no lock"
    );
    let switched = switch(root.path(), FEATURE, false).await;
    assert_eq!(suggested(&switched, MAIN), [PATHS[0]]);
    assert_eq!(server.acquisitions().len(), 1, "no lock moves");
    let asked: Vec<usize> = server
        .statuses()
        .iter()
        .map(|(_, request)| request.file_ids.len())
        .collect();
    assert_eq!(
        asked, [1; 3],
        "each command asks once, about the edit alone"
    );
}

/// Moves `from` to `to` in the instance at `root`, and stages the move where `stage`, or marks it
/// dirty.
async fn move_marked(root: &std::path::Path, from: &str, to: &str, stage: bool) {
    std::fs::rename(root.join(from), root.join(to)).expect("move the file");
    let [from_path, to_path] =
        [from, to].map(|path| LoreString::from(root.join(path).to_string_lossy().as_ref()));
    let marked = if stage {
        let args = lore::file::LoreFileStageMoveArgs { from_path, to_path };
        lore::file::stage_move(online(root), args, None).await
    } else {
        let args = lore::file::LoreFileDirtyMoveArgs { from_path, to_path };
        lore::file::dirty_move(online(root), args, None).await
    };
    assert_eq!(marked, 0, "{from} to {to}, staged {stage}");
}

/// A file with an uncommitted move is named by the path the revision holds it at, whose lock the
/// branch left holds: a move marked dirty, a staged one, and one of the directory that holds it.
#[tokio::test(flavor = "multi_thread")]
async fn a_create_names_a_locked_file_it_carries_moved() {
    lore::log::initialize();
    for (from, to, stage) in [
        (PATHS[0], "dir0/moved.txt", false),
        (PATHS[0], "dir0/moved.txt", true),
        ("dir0", "moved", false),
    ] {
        let root = TempDir::new("lore-lock-carried-moved-");
        let server = unauthenticating_server();
        instance_holding(root.path(), &server, false).await;
        move_marked(root.path(), from, to, stage).await;

        let created = create(online(root.path()), FEATURE).await;
        assert_eq!(
            suggested(&created, MAIN),
            [PATHS[0]],
            "{from} to {to}, staged {stage}"
        );
    }
}

/// Commits a new file `path` in the instance at `root`.
async fn commit_file(root: &std::path::Path, path: &str) {
    let path = root.join(path);
    std::fs::write(&path, "a new file").expect("write a file");
    let staged = lore::file::stage(
        online(root),
        lore::file::LoreFileStageArgs {
            paths: LoreArray::from(
                vec![LoreString::from(path.to_string_lossy().as_ref())].into_boxed_slice(),
            ),
            case_change: 0,
            scan: 0,
        },
        None,
    )
    .await;
    assert_eq!(staged, 0, "stage the file");
    let committed = lore::revision::commit(
        online(root),
        lore::revision::LoreRevisionCommitArgs {
            message: LoreString::from("A new file"),
            ..Default::default()
        },
        None,
    )
    .await;
    assert_eq!(committed, 0, "commit the file");
}

/// A switch to a branch at another revision, whose sync marks the edits again there, names each
/// locked file it carries edited or moved, also where it is forced, which drops the marks.
#[tokio::test(flavor = "multi_thread")]
async fn a_switch_to_another_revision_names_the_locked_files_it_carries() {
    lore::log::initialize();
    for (moved, force) in [
        (None, 0),
        (None, 1),
        (Some((PATHS[0], "dir0/moved.txt")), 0),
        (Some(("dir0", "moved")), 0),
    ] {
        let root = TempDir::new("lore-lock-carried-revision-");
        let server = unauthenticating_server();
        instance_holding(root.path(), &server, false).await;
        create(online(root.path()), FEATURE).await;
        commit_file(root.path(), "new.txt").await;
        switch(root.path(), MAIN, false).await;
        match moved {
            None => edit(root.path()).await,
            Some((from, to)) => move_marked(root.path(), from, to, false).await,
        }

        let globals = LoreGlobalArgs {
            force,
            ..online(root.path())
        };
        let switched = switch_with(globals, FEATURE, false).await;
        assert_eq!(
            suggested(&switched, MAIN),
            [PATHS[0]],
            "moved {moved:?}, force {force}"
        );
    }
}

/// The locks of the edited files are asked for only where edits were carried, the server serves
/// causal locks and the command may ask it, and a failure to read them fails no command.
#[tokio::test(flavor = "multi_thread")]
async fn a_branch_command_asks_for_locks_only_for_carried_edits_and_survives_a_failure() {
    lore::log::initialize();
    let root = TempDir::new("lore-lock-carried-none-");
    let server = unauthenticating_server();
    instance_holding(root.path(), &server, false).await;

    create(online(root.path()), "clean").await;
    assert!(server.statuses().is_empty(), "nothing was edited");

    edit(root.path()).await;
    let offline = LoreGlobalArgs {
        offline: 1,
        ..online(root.path())
    };
    create(offline, "offline").await;
    assert!(server.statuses().is_empty(), "the create is offline");
    let dry_run = LoreGlobalArgs {
        dry_run: 1,
        ..online(root.path())
    };
    let created = create(dry_run.clone(), "dry").await;
    let switched = switch_with(dry_run, MAIN, false).await;
    assert!(server.statuses().is_empty(), "the commands are dry runs");
    assert!(
        suggested(&created, "offline").is_empty() && suggested(&switched, "offline").is_empty()
    );

    let reset = switch(root.path(), MAIN, true).await;
    assert!(server.statuses().is_empty(), "a reset carries no edit");
    assert!(suggested(&reset, "offline").is_empty());

    edit(root.path()).await;
    server.fail_status();
    let failed = create(online(root.path()), "failing").await;
    assert!(
        suggested(&failed, MAIN).is_empty(),
        "the lock main holds on the edited file couldn't be read"
    );

    let original = TempDir::new("lore-lock-carried-original-");
    let original_server = ScriptedLockServer::new();
    instance_locking(
        original.path(),
        EnvironmentServerConfig::default(),
        &original_server,
        false,
    )
    .await;
    edit(original.path()).await;
    let created = create(online(original.path()), FEATURE).await;
    assert!(original_server.statuses().is_empty());
    assert_eq!(fallback_warnings(&created), 0);
}
