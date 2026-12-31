// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
//! A release of the locks on named files for a user it names, through both lock services.

use bytes::Bytes;

use super::*;

/// The user the instance's calls come from.
const CALLER: &str = "test-identity";

/// Another user.
const OTHER: &str = "bob";

/// The access token of the user whose ID is `alice` and whose username is `alice.e`:
/// `{"iss":"lore","sub":"alice","preferred_username":"alice.e","exp":2000000000,"aud":["example.com"]}`.
const USERNAME_TOKEN: &str = "eyJhbGciOiJIUzI1NiIsInR5cCI6IkpXVCJ9.eyJpc3MiOiJsb3JlIiwic3ViIjoiYWxpY2UiLCJwcmVmZXJyZWRfdXNlcm5hbWUiOiJhbGljZS5lIiwiZXhwIjoyMDAwMDAwMDAwLCJhdWQiOlsiZXhhbXBsZS5jb20iXX0.signature";

/// An instance whose remote holds the lock on each of [`PATHS`] for a user.
struct Locked {
    root: TempDir,
    server: Arc<ScriptedLockServer>,
    /// The repository and the file of each of [`PATHS`], where the remote serves causal locks.
    files: Option<(RepositoryId, Vec<Bytes>)>,
}

impl Locked {
    /// Holds the lock on each of [`PATHS`] for the user of `holders` in its place, on a remote that
    /// takes each call as one from `caller`, authenticates its callers where `authenticated`, and
    /// serves causal locks where `causal`, and otherwise takes one file in a request.
    async fn by(holders: [&str; 2], caller: &str, causal: bool, authenticated: bool) -> Self {
        let root = TempDir::new("lore-lock-release-owner-");
        let server = ScriptedLockServer::new();
        server.serve_as(caller);
        let config = EnvironmentServerConfig {
            causal_locks: causal,
            max_lock_batch: Some(1),
            ..EnvironmentServerConfig::default()
        };
        instance_locking(root.path(), config, &server, authenticated).await;
        for (path, holder) in PATHS.iter().zip(holders) {
            let paths = paths_in(root.path(), &[path]);
            assert_eq!(acquire_paths(root.path(), paths).await.0, 0);
            if !causal {
                server.hold_legacy_for(path, holder);
            }
        }
        let files = causal.then(|| {
            let acquisitions = server.acquisitions();
            let repository = acquisitions[0].repository;
            let files = acquisitions.iter().zip(holders).map(|(acquired, holder)| {
                let file = acquired.entries[0].file_id.clone();
                let branch = acquired.open.branch.clone();
                server.hold_for(repository, file.clone(), branch, holder);
                file
            });
            (repository, files.collect())
        });
        Self {
            root,
            server,
            files,
        }
    }

    /// Releases the locks on [`PATHS`], forced as `force` says, for the user of ID `owner_id`, none
    /// where it is empty.
    async fn release(&self, force: bool, owner_id: &str) -> Release {
        let globals = LoreGlobalArgs {
            force: u8::from(force),
            ..online(self.root.path())
        };
        self.release_with(globals, "", owner_id).await
    }

    /// Releases the locks on [`PATHS`] as `globals` say, for the user `owner` or `owner_id` names.
    async fn release_with(&self, globals: LoreGlobalArgs, owner: &str, owner_id: &str) -> Release {
        file_release(
            globals,
            lore::lock::LoreLockFileReleaseArgs {
                paths: named_paths(self.root.path()),
                branch: LoreString::default(),
                owner: LoreString::from(owner),
                owner_id: LoreString::from(owner_id),
                holder: LoreString::default(),
            },
        )
        .await
    }

    /// The paths of [`PATHS`] whose lock the remote holds.
    fn held(&self) -> Vec<String> {
        match &self.files {
            None => self.server.legacy_held(),
            Some((repository, files)) => PATHS
                .iter()
                .zip(files)
                .filter(|(_, file)| self.server.holder(*repository, file).is_some())
                .map(|(path, _)| path.to_string())
                .collect(),
        }
    }

    /// The requests the remote answered since the locks were taken: those that read locks, those
    /// that release the caller's, and those that release any user's. The original lock service has
    /// one request for both releases.
    fn requests(&self) -> (usize, usize, usize) {
        match self.files {
            None => (
                self.server.legacy_statuses(),
                self.server.legacy_requests().1,
                0,
            ),
            Some(_) => (
                self.server.statuses().len(),
                self.server.releases().len(),
                self.server.force_releases(),
            ),
        }
    }
}

/// The release that `released`, of [`PATHS`], and leaves no path out.
fn releasing(released: &[&str]) -> Release {
    Release {
        status: 0,
        reports: vec![(released.len() as u64, u8::from(released.is_empty()))],
        released: released.iter().map(ToString::to_string).collect(),
        left_out: Vec::new(),
    }
}

/// A release of two files, one locked by the caller and one by another user, releases for a user it
/// names the lock that user holds and keeps the other, and for one that holds neither lock says
/// that there is no lock. Through the causal lock service, which releases another user's lock only
/// where the release is forced, one that isn't forced asks the server nothing for another user, and
/// a forced one makes no request beside those it makes for no user. Through the original one, the
/// locks are read first, in as many requests as the server's limit takes, and those the user holds
/// alone are asked for. For no user, neither service's requests change.
#[tokio::test(flavor = "multi_thread")]
async fn a_release_for_a_user_releases_the_locks_that_user_holds_alone() {
    let [callers, others] = PATHS;
    let both = &PATHS[..];
    for (causal, force, owner, released, requests) in [
        (true, false, CALLER, &[callers][..], (0, 1, 0)),
        (true, false, OTHER, &[], (0, 0, 0)),
        (true, false, "carol", &[], (0, 0, 0)),
        (true, false, "", &[callers], (0, 1, 0)),
        (true, true, CALLER, &[callers], (1, 1, 0)),
        (true, true, OTHER, &[others], (1, 0, 1)),
        (true, true, "carol", &[], (1, 0, 0)),
        (true, true, "", both, (1, 1, 1)),
        (false, false, CALLER, &[callers], (2, 1, 0)),
        (false, false, OTHER, &[others], (2, 1, 0)),
        (false, false, "carol", &[], (2, 0, 0)),
        (false, false, "", both, (0, 2, 0)),
        (false, true, CALLER, &[callers], (2, 1, 0)),
        (false, true, OTHER, &[others], (2, 1, 0)),
        (false, true, "carol", &[], (2, 0, 0)),
        (false, true, "", both, (0, 2, 0)),
    ] {
        let locked = Locked::by([CALLER, OTHER], CALLER, causal, true).await;

        let release = locked.release(force, owner).await;

        let case = format!("causal {causal}, force {force}, owner {owner:?}");
        assert_eq!(release, releasing(released), "{case}");
        assert_eq!(locked.requests(), requests, "{case}");
        let kept: Vec<&str> = both
            .iter()
            .copied()
            .filter(|path| !released.contains(path))
            .collect();
        assert_eq!(locked.held(), kept, "{case}");
    }
}

/// `owner` names a user by the name the caller's token gives them or by ID, through both lock
/// services, forced or not.
#[tokio::test(flavor = "multi_thread")]
async fn a_release_takes_the_owner_by_name_or_by_id() {
    for (causal, force) in [(true, false), (true, true), (false, false), (false, true)] {
        for owner in ["Alice", "alice"] {
            let locked = Locked::by(["alice", OTHER], "alice", causal, false).await;
            let globals = LoreGlobalArgs {
                force: u8::from(force),
                identity: LoreString::from_str("alice"),
                access_token: LoreString::from_str(ALICE_TOKEN),
                ..online(locked.root.path())
            };

            let release = locked.release_with(globals, owner, "").await;

            let case = format!("causal {causal}, force {force}, owner {owner:?}");
            assert_eq!(release, releasing(&PATHS[..1]), "{case}");
            assert_eq!(locked.held(), PATHS[1..], "{case}");
        }
    }
}

/// Where the call supplies an access token alone, a release of paths knows the caller by the
/// username that token carries, on a remote that looks users up, without asking it.
#[tokio::test(flavor = "multi_thread")]
async fn a_release_knows_the_caller_by_the_username_of_their_access_token() {
    for causal in [true, false] {
        let locked = Locked::by(["alice", OTHER], "alice", causal, true).await;
        let globals = LoreGlobalArgs {
            identity: LoreString::from_str("alice"),
            access_token: LoreString::from_str(USERNAME_TOKEN),
            ..online(locked.root.path())
        };

        let release = locked.release_with(globals, "alice.e", "").await;

        assert_eq!(release, releasing(&PATHS[..1]), "causal {causal}");
        assert_eq!(locked.held(), PATHS[1..], "causal {causal}");
    }
}

/// A release that leaves out every path it names succeeds without looking its owner up, here on a
/// remote whose user lookup can't be reached.
#[tokio::test(flavor = "multi_thread")]
async fn a_release_that_leaves_out_every_path_does_not_look_its_owner_up() {
    for causal in [true, false] {
        let locked = Locked::by([CALLER, OTHER], CALLER, causal, true).await;
        std::fs::write(locked.root.child(".loreignore"), "*.log\n").expect("write the ignore file");

        let release = file_release(
            online(locked.root.path()),
            lore::lock::LoreLockFileReleaseArgs {
                paths: paths_in(locked.root.path(), &["dir0/new.log"]),
                branch: LoreString::default(),
                owner: LoreString::from("nobody"),
                owner_id: LoreString::default(),
                holder: LoreString::default(),
            },
        )
        .await;

        assert_eq!(
            (release.status, release.reports),
            (0, vec![]),
            "causal {causal}"
        );
        assert_eq!(release.left_out.len(), 1, "causal {causal}");
        assert_eq!(locked.requests(), (0, 0, 0), "causal {causal}");
    }
}

/// Against a server without authentication that records its callers by the users they send, a
/// release for the user such a server records a caller that sends none as releases no lock of a
/// caller that sends one.
#[tokio::test(flavor = "multi_thread")]
async fn a_release_for_the_unnamed_user_keeps_a_named_callers_locks() {
    for (causal, force) in [(true, false), (true, true), (false, false), (false, true)] {
        let locked = Locked::by([CALLER, CALLER], CALLER, causal, false).await;

        let release = locked.release(force, UNAUTHENTICATED_USER).await;

        let case = format!("causal {causal}, force {force}");
        assert_eq!(release, releasing(&[]), "{case}");
        assert_eq!(locked.held(), PATHS, "{case}");
    }
}

/// Against a server without authentication, a release for the user the caller sends keeps the locks
/// the server records for the one user it knows every caller as, and releases the caller's on a
/// server that records its callers by the users they send. It reads each lock once and, forced or
/// not, asks for the release of that user's alone. A dry run reports the same locks.
#[tokio::test(flavor = "multi_thread")]
async fn a_release_without_authentication_keeps_a_lock_recorded_for_another_user() {
    let callers = &PATHS[..1];
    for (recorded, holders, released, releases) in [
        (UNAUTHENTICATED_USER, [UNAUTHENTICATED_USER; 2], &[][..], 0),
        (CALLER, [CALLER, UNAUTHENTICATED_USER], callers, 1),
        (CALLER, [CALLER, OTHER], callers, 1),
    ] {
        for force in [false, true] {
            let case = format!("recorded as {recorded}, holders {holders:?}, force {force}");
            let locked = Locked::by(holders, recorded, true, false).await;
            let planned = LoreGlobalArgs {
                force: u8::from(force),
                dry_run: 1,
                ..online(locked.root.path())
            };

            let dry_run = locked.release_with(planned, "", CALLER).await;
            assert_eq!(dry_run, releasing(released), "{case}");
            assert_eq!(locked.requests(), (1, 0, 0), "{case}");
            assert_eq!(locked.held(), PATHS, "{case}");

            let release = locked.release(force, CALLER).await;
            assert_eq!(release, releasing(released), "{case}");
            assert_eq!(locked.requests(), (2, releases, 0), "{case}");
            assert_eq!(locked.held(), PATHS[released.len()..], "{case}");
        }
    }
}

/// Without authentication, a release that isn't forced releases a lock only on the branch it names,
/// as any such release does, and its dry run leaves a lock of the user on another branch out.
#[tokio::test(flavor = "multi_thread")]
async fn a_release_without_authentication_keeps_the_users_lock_on_another_branch() {
    for dry_run in [1, 0] {
        let locked = Locked::by([CALLER, CALLER], CALLER, true, false).await;
        let (repository, files) = locked.files.as_ref().expect("the causal files");
        let elsewhere = Bytes::from_static(&[7; 16]);
        locked
            .server
            .hold_for(*repository, files[1].clone(), elsewhere, CALLER);
        let globals = LoreGlobalArgs {
            dry_run,
            ..online(locked.root.path())
        };

        let release = locked.release_with(globals, "", CALLER).await;

        assert_eq!(release, releasing(&PATHS[..1]), "dry run {dry_run}");
        assert!(locked.held().contains(&PATHS[1].to_string()));
    }
}

/// Against a server without authentication, a forced release for the user it records a caller that
/// sends none as releases that user's locks through `Release`, as such a server refuses
/// `ForceRelease`, whether it records every caller so or by the user they send.
#[tokio::test(flavor = "multi_thread")]
async fn a_forced_release_for_the_unnamed_user_goes_through_release() {
    for recorded in [UNAUTHENTICATED_USER, CALLER] {
        let locked = Locked::by([UNAUTHENTICATED_USER; 2], recorded, true, false).await;
        locked.server.refuse_force_release();

        let release = locked.release(true, UNAUTHENTICATED_USER).await;

        assert_eq!(release, releasing(&PATHS), "recorded as {recorded}");
        assert_eq!(locked.requests(), (1, 1, 0), "recorded as {recorded}");
    }
}

/// Without authentication, a lock that passes between the read of the locks and their release from
/// the user a release names to another user stays held, also where it passes to the caller.
#[tokio::test(flavor = "multi_thread")]
async fn a_lock_that_changes_hands_without_authentication_stays_held() {
    for (force, owner, next) in [
        (true, UNAUTHENTICATED_USER, CALLER),
        (true, CALLER, OTHER),
        (false, CALLER, OTHER),
    ] {
        let locked = Locked::by([owner, OTHER], CALLER, true, false).await;
        let (repository, files) = locked.files.as_ref().expect("the causal files");
        let branch = locked
            .server
            .holder(*repository, &files[0])
            .expect("the lock's branch");
        locked
            .server
            .hand_over_at_release(files[0].clone(), branch, next);

        let release = locked.release(force, owner).await;

        let case = format!("force {force}, from {owner} to {next}");
        assert_eq!(release, releasing(&[]), "{case}");
        assert_eq!(locked.requests(), (1, 1, 0), "{case}");
        assert_eq!(
            locked.server.owner(*repository, &files[0]).as_deref(),
            Some(next),
            "{case}"
        );
        assert_eq!(locked.held(), PATHS, "{case}");
    }
}

/// Lock requests carry the access token alone, so a server without authentication records a caller
/// who supplies only an identity token as one that sends no user. A release for the user that token
/// names releases no lock then: it isn't the caller's, and where forced, the server refuses it. One
/// for the name the server records releases the caller's.
#[tokio::test(flavor = "multi_thread")]
async fn a_release_knows_a_caller_with_an_identity_token_alone_by_the_name_the_server_records() {
    let refused = Release {
        status: LoreErrorCode::NotAuthorized as i32,
        reports: Vec::new(),
        ..releasing(&[])
    };
    for (force, owner, expected, requests) in [
        (false, "alice", releasing(&[]), (0, 0, 0)),
        (true, "alice", refused, (1, 0, 1)),
        (
            false,
            UNAUTHENTICATED_USER,
            releasing(&PATHS[1..]),
            (0, 1, 0),
        ),
    ] {
        let holders = ["alice", UNAUTHENTICATED_USER];
        let locked = Locked::by(holders, UNAUTHENTICATED_USER, true, false).await;
        locked.server.refuse_force_release();
        let globals = LoreGlobalArgs {
            force: u8::from(force),
            identity: LoreString::from_str("alice"),
            identity_token: LoreString::from_str(ALICE_TOKEN),
            access_token: LoreString::default(),
            ..online(locked.root.path())
        };

        let release = locked.release_with(globals, "", owner).await;

        let case = format!("force {force}, owner {owner}");
        assert_eq!(release, expected, "{case}");
        assert_eq!(locked.requests(), requests, "{case}");
        assert_eq!(locked.held().len(), PATHS.len() - release.released.len());
    }
}

/// A caller that sends no user, which a server without authentication records under a name of its
/// own, releases its locks by that name. As every such server records it so, a release through the
/// causal lock service that isn't forced reads no lock first.
#[tokio::test(flavor = "multi_thread")]
async fn a_caller_that_sends_no_user_releases_its_locks_by_the_name_the_server_gives_it() {
    for (causal, force, requests) in [
        (true, false, (0, 1, 0)),
        (true, true, (1, 1, 0)),
        (false, false, (2, 1, 0)),
        (false, true, (2, 1, 0)),
    ] {
        let holders = [UNAUTHENTICATED_USER, OTHER];
        let locked = Locked::by(holders, UNAUTHENTICATED_USER, causal, false).await;
        let globals = LoreGlobalArgs {
            force: u8::from(force),
            identity: LoreString::default(),
            ..online(locked.root.path())
        };

        let release = locked.release_with(globals, UNAUTHENTICATED_USER, "").await;

        let case = format!("causal {causal}, force {force}");
        assert_eq!(release, releasing(&PATHS[..1]), "{case}");
        assert_eq!(locked.requests(), requests, "{case}");
        assert_eq!(locked.held(), PATHS[1..], "{case}");
    }
}

/// A dry run for a user reports the locks of that user where the release reads the locks, or
/// that there is none, as it does for another user through the causal lock service where it isn't
/// forced, and releases none.
#[tokio::test(flavor = "multi_thread")]
async fn a_dry_run_for_a_user_reports_the_locks_the_user_holds() {
    let others = &PATHS[1..];
    for (causal, force, owner, reported) in [
        (true, true, OTHER, others),
        (false, false, OTHER, others),
        (false, true, OTHER, others),
        (true, false, OTHER, &[]),
        (true, true, "carol", &[]),
        (false, false, "carol", &[]),
        (false, true, "carol", &[]),
    ] {
        let locked = Locked::by([CALLER, OTHER], CALLER, causal, true).await;
        let globals = LoreGlobalArgs {
            force: u8::from(force),
            dry_run: 1,
            ..online(locked.root.path())
        };

        let release = locked.release_with(globals, "", owner).await;

        let case = format!("causal {causal}, force {force}, owner {owner:?}");
        assert_eq!(release, releasing(reported), "{case}");
        assert_eq!(locked.held(), PATHS, "{case}");
    }
}

/// A forced dry run for a user through the causal lock service reports the file the user has only
/// reserved, as the release releases a reservation too.
#[tokio::test(flavor = "multi_thread")]
async fn a_dry_run_for_a_user_reports_the_reservations_the_release_releases() {
    let locked = Locked::by([CALLER, OTHER], CALLER, true, true).await;
    let (_, files) = locked.files.as_ref().expect("the causal files");
    locked.server.report_unconfirmed(files[1].clone());
    let planned = LoreGlobalArgs {
        force: 1,
        dry_run: 1,
        ..online(locked.root.path())
    };

    assert_eq!(
        locked.release_with(planned, "", OTHER).await,
        releasing(&PATHS[1..])
    );
    assert_eq!(locked.release(true, OTHER).await, releasing(&PATHS[1..]));
    assert_eq!(locked.held(), PATHS[..1]);
}

/// Against a server without authentication, a forced release for another user asks for that user's
/// lock through `ForceRelease`, which such a server refuses, and fails, rather than report that the
/// lock doesn't exist.
#[tokio::test(flavor = "multi_thread")]
async fn a_forced_release_for_another_user_without_authentication_is_refused() {
    let locked = Locked::by([CALLER, OTHER], CALLER, true, false).await;
    locked.server.refuse_force_release();

    let release = locked.release(true, OTHER).await;

    assert_eq!(release.status, LoreErrorCode::NotAuthorized as i32);
    assert_eq!(release.reports, []);
    assert_eq!(locked.requests(), (1, 0, 1));
    assert_eq!(locked.held(), PATHS);
}

/// A release for a user whose read of the locks fails, in whole or, through the original lock
/// service, in one of its requests, fails as the read did, asks for no release and releases none.
#[tokio::test(flavor = "multi_thread")]
async fn a_release_for_a_user_that_cannot_read_the_locks_releases_none() {
    let refused = || Status::permission_denied("the test refuses this read");
    for (causal, force) in [(true, true), (false, false), (false, true)] {
        let locked = Locked::by([CALLER, CALLER], CALLER, causal, true).await;
        if causal {
            locked.server.fail_requests(refused());
        } else {
            locked.server.fail_legacy_statuses_of(PATHS[1], refused());
        }

        let release = locked.release(force, CALLER).await;

        let case = format!("causal {causal}, force {force}");
        assert_eq!(
            release.status,
            LoreErrorCode::NotAuthorized as i32,
            "{case}"
        );
        assert_eq!(release.reports, [], "{case}");
        let (reads, own, others) = locked.requests();
        let reads = reads + locked.server.failed_requests();
        assert_eq!(
            (reads, own, others),
            (if causal { 1 } else { 2 }, 0, 0),
            "{case}"
        );
        assert_eq!(locked.held(), PATHS, "{case}");
    }
}
