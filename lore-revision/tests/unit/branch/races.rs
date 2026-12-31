// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
//! Creates, restores, archives and protects of one branch, raced through one chosen order of the
//! steps [`BranchStep`] marks between their reads and writes. The races through every order of
//! them are in `tests/race_orders`.

use std::collections::BTreeMap;
use std::sync::Arc;

use lore_base::runtime::LORE_CONTEXT;
use lore_base::types::BranchPoint;
use lore_revision::branch;
use lore_revision::branch::BranchError;
use lore_revision::repository::RepositoryContext;
use lore_revision::test_util::BranchStep;

use crate::branch_races::Advanced;
use crate::branch_races::BEE;
use crate::branch_races::EVERY_ORDER;
use crate::branch_races::Model;
use crate::branch_races::OLD;
use crate::branch_races::Op;
use crate::branch_races::RACED;
use crate::branch_races::Racer;
use crate::branch_races::SEA;
use crate::branch_races::Stamps;
use crate::branch_races::Start;
use crate::branch_races::advance_to;
use crate::branch_races::archive;
use crate::branch_races::create;
use crate::branch_races::metadata_name;
use crate::branch_races::run_order;
use crate::branch_races::stamps;
use crate::branch_races::stop_at;
use crate::helper::committed_repository;
use crate::helper::create_branch_on_instance;
use crate::helper::in_memory;
use crate::helper::setup_test_execution;
use crate::race_fixture::branch_id;
use crate::race_fixture::branch_point;
use crate::race_fixture::create_on;
use crate::race_fixture::mapped;
use crate::race_fixture::null_repository;
use crate::race_fixture::with_execution;

/// Lets `racer` go on in `repository` to its end, answering its outcome.
async fn finish(racer: &mut Racer, repository: &Arc<RepositoryContext>) -> Result<(), BranchError> {
    loop {
        if let Advanced::Ended(outcome) = racer.advance(repository).await {
            return outcome;
        }
    }
}

/// What stopped, leaving [`BEE`] mapped to the raced branch, archived from [`OLD`], after a restore
/// of the branch under it.
#[derive(Clone, Copy, Debug)]
enum Stop {
    /// The restore, after its claim.
    Restore,
    /// The restore after its claim, then an archive that settled it, before its release.
    Settle,
    /// The restore after it recorded itself, which an archive then settled, and after it then
    /// claimed the name.
    LateClaim,
}

/// Leaves [`BEE`] mapped to the raced branch, archived from [`OLD`] in `repository`, as `left`
/// stops.
async fn leave_bee_mapped(repository: &Arc<RepositoryContext>, left: Stop) {
    match left {
        Stop::Restore => {
            stop_at(
                repository,
                create(RACED, BEE),
                BranchStep::RestoreNameClaimed,
            )
            .await;
        }
        Stop::Settle => {
            stop_at(
                repository,
                create(RACED, BEE),
                BranchStep::RestoreNameClaimed,
            )
            .await;
            stop_at(
                repository,
                archive(RACED),
                BranchStep::PendingRestoreSettled,
            )
            .await;
        }
        Stop::LateClaim => {
            let mut restore = Racer::new(create(RACED, BEE));
            advance_to(&mut restore, repository, BranchStep::RestoreRecorded).await;
            settle_unclaimed_restore(repository).await;
            advance_to(&mut restore, repository, BranchStep::RestoreNameClaimed).await;
        }
    }
    assert_eq!(
        mapped(repository, BEE).await,
        Some(branch_id(RACED)),
        "{left:?}"
    );
}

/// Archives the raced branch in `repository`, which settles a restore of it that recorded itself
/// and hasn't claimed its name: the archive releases no name, so it fails with `BranchNotFound`.
async fn settle_unclaimed_restore(repository: &Arc<RepositoryContext>) {
    let outcome = archive(RACED).run(repository.clone()).await;
    assert!(
        outcome.as_ref().is_err_and(|err| err.is_branch_not_found()),
        "got {outcome:?}"
    );
}

/// A create, a restore that renames a branch, and an archive, each run alone, stop at each of
/// their steps in order and succeed.
#[tokio::test]
async fn an_operation_run_alone_stops_at_each_of_its_steps() {
    use BranchStep::*;
    Box::pin(with_execution(async {
        for (start, op, steps) in [
            (
                Start::Absent,
                create(RACED, BEE),
                &[
                    CreateNameRead,
                    CreateUnrestored,
                    CreateMetadataStored,
                    CreateNameClaimed,
                ][..],
            ),
            (
                Start::Archived,
                create(RACED, BEE),
                &[
                    RestoreMetadataRead,
                    RestoreChecked,
                    RestoreRecorded,
                    RestoreNameClaimed,
                ][..],
            ),
            (
                Start::Stopped,
                create(RACED, SEA),
                &[
                    RestoreMetadataRead,
                    PendingRestoreSettled,
                    RestoreMetadataRead,
                    RestoreChecked,
                    RestoreRecorded,
                    RestoreNameClaimed,
                ][..],
            ),
            (
                Start::Stopped,
                archive(RACED),
                &[
                    ArchiveMetadataRead,
                    PendingRestoreSettled,
                    ArchiveMetadataRead,
                ][..],
            ),
            (
                Start::Live,
                archive(RACED),
                &[ArchiveMetadataRead, ArchiveLookedUp, ArchiveReleasing][..],
            ),
        ] {
            let run = run_order(start, &[op], EVERY_ORDER, |_, _| 0).await;
            let reached: Vec<BranchStep> = run.trace.iter().filter_map(|&(_, step)| step).collect();
            assert_eq!(reached, steps, "{start:?} {op:?}");
            assert!(
                run.finished[0].outcome.is_ok(),
                "{start:?} {op:?}: got {:?}",
                run.finished[0].outcome
            );
        }
    }))
    .await;
}

/// A create of a branch under a new name, run while the branch's own create has stored its
/// metadata and not yet claimed its name, fails with `BranchAlreadyExists` naming the branch, and
/// the first create then succeeds: its name maps to the branch, the metadata holds it, and the
/// other name maps to nothing.
#[tokio::test]
async fn a_rename_refuses_a_branch_whose_create_has_not_claimed_its_name() {
    Box::pin(with_execution(async {
        let mut order = [0, 0, 0].into_iter();
        let run = run_order(
            Start::Absent,
            &[create(RACED, OLD), create(RACED, BEE)],
            EVERY_ORDER,
            |_, choices| {
                let racer = order.next().unwrap_or(1);
                choices.iter().position(|&i| i == racer).unwrap_or(0)
            },
        )
        .await;

        assert_eq!(
            run.trace[2],
            (0, Some(BranchStep::CreateMetadataStored)),
            "steps: {:?}",
            run.trace
        );
        let Err(BranchError::BranchAlreadyExists(exists)) = &run.finished[1].outcome else {
            panic!("got {:?}", run.finished[1].outcome);
        };
        assert_eq!(exists.branch, branch_id(RACED).to_string());
        assert!(
            run.finished[1].ended < run.finished[0].ended,
            "steps: {:?}",
            run.trace
        );
        assert!(
            run.finished[0].outcome.is_ok(),
            "got {:?}",
            run.finished[0].outcome
        );
        assert_eq!(
            run.end,
            Model {
                names: BTreeMap::from([(OLD, RACED)]),
                metadata: BTreeMap::from([(RACED, OLD)]),
                ..Model::default()
            }
        );
    }))
    .await;
}

/// A restore that stops after it recorded itself or after its claim, as one whose process ends
/// there does, is settled by the next restore or archive of the branch, under any name. A restore
/// succeeds, and so does an archive where the stopped restore had claimed its name; one where it
/// hadn't releases no name and fails with `BranchNotFound`. The stopped restore's name maps to
/// nothing it didn't restore, and no record of it stays.
#[tokio::test]
async fn a_stopped_restore_is_settled_by_the_next_restore_or_archive() {
    Box::pin(with_execution(async {
        for stop in [BranchStep::RestoreRecorded, BranchStep::RestoreNameClaimed] {
            for (op, names) in [
                (create(RACED, BEE), BTreeMap::from([(BEE, RACED)])),
                (create(RACED, SEA), BTreeMap::from([(SEA, RACED)])),
                (create(RACED, OLD), BTreeMap::from([(OLD, RACED)])),
                (archive(RACED), BTreeMap::new()),
            ] {
                let repository = null_repository().await;
                Start::Archived.prepare(&repository).await;
                stop_at(&repository, create(RACED, BEE), stop).await;

                let outcome = op.run(repository.clone()).await;

                if stop == BranchStep::RestoreRecorded && matches!(op, Op::Archive { .. }) {
                    assert!(
                        outcome.as_ref().is_err_and(|err| err.is_branch_not_found()),
                        "{stop:?} {op:?}: got {outcome:?}"
                    );
                } else {
                    assert!(outcome.is_ok(), "{stop:?} {op:?}: got {outcome:?}");
                }
                let end = Model::read(&repository).await;
                assert_eq!(end.names, names, "{stop:?} {op:?}");
                assert_eq!(end.pending, None, "{stop:?} {op:?}");
            }
        }
    }))
    .await;
}

/// Of two archives that settle two stopped restores of one branch, the one that settles the restore
/// that had claimed its name archives the branch, though the other, which settled the restore that
/// hadn't, reads the metadata again before the name is released.
#[tokio::test]
async fn an_archive_leaves_a_claim_to_the_archive_that_settled_it() {
    use BranchStep::*;
    Box::pin(with_execution(async {
        let repository = null_repository().await;
        Start::Archived.prepare(&repository).await;
        stop_at(&repository, create(RACED, BEE), RestoreRecorded).await;
        let mut unclaimed = Racer::new(archive(RACED));
        advance_to(&mut unclaimed, &repository, PendingRestoreSettled).await;
        stop_at(&repository, create(RACED, SEA), RestoreNameClaimed).await;
        let mut claimed = Racer::new(archive(RACED));
        advance_to(&mut claimed, &repository, PendingRestoreSettled).await;

        let nothing_archived = finish(&mut unclaimed, &repository).await;
        let archived = finish(&mut claimed, &repository).await;

        assert!(
            nothing_archived
                .as_ref()
                .is_err_and(|err| err.is_branch_not_found()),
            "got {nothing_archived:?}"
        );
        assert!(archived.is_ok(), "got {archived:?}");
        for name in [OLD, BEE, SEA] {
            assert_eq!(mapped(&repository, name).await, None, "{name}");
        }
    }))
    .await;
}

/// An archive that looked up a name a failed restore had claimed, which the restore then released,
/// swaps the metadata, and a restore under the name, or under the name in another case, that reads
/// the archived metadata claims it and finishes before the archive releases it: the archive leaves
/// the name to that restore, and both succeed, the branch live under the name, as an archive
/// followed by the restore leaves it.
#[tokio::test]
async fn an_archive_leaves_the_name_to_a_restore_that_claimed_it_after_its_swap() {
    use BranchStep::*;
    Box::pin(with_execution(async {
        for name in [OLD, "Old"] {
            let repository = null_repository().await;
            Start::Archived.prepare(&repository).await;
            let mut failed = Racer::new(create(RACED, OLD));
            advance_to(&mut failed, &repository, RestoreNameClaimed).await;
            let mut restore = Racer::new(create(RACED, name));
            advance_to(&mut restore, &repository, PendingRestoreSettled).await;
            let mut archiver = Racer::new(archive(RACED));
            advance_to(&mut archiver, &repository, ArchiveLookedUp).await;
            let outcome = finish(&mut failed, &repository).await;
            assert!(
                outcome
                    .as_ref()
                    .is_err_and(|err| err.is_branch_already_exists()),
                "{name}: got {outcome:?}"
            );
            advance_to(&mut restore, &repository, RestoreChecked).await;
            advance_to(&mut archiver, &repository, ArchiveReleasing).await;

            let restored = finish(&mut restore, &repository).await;
            let archived = finish(&mut archiver, &repository).await;

            assert!(restored.is_ok(), "{name}: got {restored:?}");
            assert!(archived.is_ok(), "{name}: got {archived:?}");
            assert_eq!(
                mapped(&repository, name).await,
                Some(branch_id(RACED)),
                "{name}"
            );
            assert!(
                stamps(&repository, RACED)
                    .await
                    .is_some_and(|stamps| stamps.restored),
                "{name}: the branch is restored"
            );
        }
    }))
    .await;
}

/// An archive whose metadata swap lands before a removal of the branch's records
/// ([`branch::purge_mapped_branches`]) answers success, as an archive ordered before the removal
/// does, and leaves the name unmapped.
#[tokio::test]
async fn an_archive_followed_by_a_removal_before_its_release_succeeds() {
    Box::pin(with_execution(async {
        let repository = null_repository().await;
        Start::Live.prepare(&repository).await;
        let mut archiver = Racer::new(archive(RACED));
        advance_to(&mut archiver, &repository, BranchStep::ArchiveReleasing).await;

        branch::purge_mapped_branches(repository.clone()).await;
        let archived = finish(&mut archiver, &repository).await;

        assert!(archived.is_ok(), "got {archived:?}");
        assert_eq!(mapped(&repository, OLD).await, None);
    }))
    .await;
}

/// A restore under a name in one case that records itself and stalls, while an archive settles it
/// and a restore under the name in another case restores the branch, finds its final swap refused
/// and leaves the name, which maps to the branch through the same key, to the restore that holds
/// it.
#[tokio::test]
async fn a_failed_restore_leaves_its_name_to_a_restore_under_it_in_another_case() {
    use BranchStep::*;
    Box::pin(with_execution(async {
        let repository = null_repository().await;
        Start::Archived.prepare(&repository).await;
        let mut slow = Racer::new(create(RACED, "Bee"));
        advance_to(&mut slow, &repository, RestoreRecorded).await;
        settle_unclaimed_restore(&repository).await;
        create(RACED, BEE)
            .run(repository.clone())
            .await
            .expect("the branch is restored");

        let outcome = finish(&mut slow, &repository).await;

        assert!(
            outcome
                .as_ref()
                .is_err_and(|err| err.is_branch_already_exists()),
            "got {outcome:?}"
        );
        assert_eq!(mapped(&repository, BEE).await, Some(branch_id(RACED)));
    }))
    .await;
}

/// An archive of a branch whose metadata marks its own name released in another case, as a stopped
/// settle of a restore under that case leaves it while the name maps to the branch, archives it as
/// a branch its name maps to, rather than releasing the name first and failing with
/// `BranchNotFound`.
#[tokio::test]
async fn an_archive_reads_a_released_name_in_another_case_as_its_own() {
    use BranchStep::*;
    Box::pin(with_execution(async {
        let repository = null_repository().await;
        create(RACED, BEE)
            .run(repository.clone())
            .await
            .expect("the branch is created");
        archive(RACED)
            .run(repository.clone())
            .await
            .expect("the branch is archived");
        stop_at(&repository, create(RACED, "Bee"), RestoreNameClaimed).await;
        stop_at(&repository, archive(RACED), PendingRestoreSettled).await;
        assert_eq!(mapped(&repository, BEE).await, Some(branch_id(RACED)));

        let outcome = archive(RACED).run(repository.clone()).await;

        assert!(outcome.is_ok(), "got {outcome:?}");
        assert_eq!(mapped(&repository, BEE).await, None);
    }))
    .await;
}

/// A protect that reads a restored branch's metadata before an archive and swaps it after finds
/// the metadata changed and reads it again: the branch ends archived and protected, where a store
/// of the metadata it read first would say the branch is live again.
#[tokio::test]
async fn a_protect_racing_an_archive_keeps_the_archive() {
    Box::pin(with_execution(async {
        let repository = null_repository().await;
        Start::Archived.prepare(&repository).await;
        create(RACED, OLD)
            .run(repository.clone())
            .await
            .expect("the branch is restored");
        let mut protect = Racer::new(Op::Protect { id: RACED });
        assert!(matches!(
            protect.advance(&repository).await,
            Advanced::Stopped(BranchStep::ProtectMetadataRead)
        ));

        archive(RACED)
            .run(repository.clone())
            .await
            .expect("the branch is archived");
        let outcome = loop {
            match protect.advance(&repository).await {
                Advanced::Stopped(_) => {}
                Advanced::Ended(outcome) => break outcome,
            }
        };

        assert!(outcome.is_ok(), "got {outcome:?}");
        let metadata = branch::metadata(repository.clone(), branch_id(RACED))
            .await
            .expect("the branch has metadata");
        assert_eq!(metadata.get_bool(branch::PROTECT).ok(), Some(true));
        assert_eq!(
            stamps(&repository, RACED).await,
            Some(Stamps {
                archived: true,
                restored: false,
                restoring: None,
                released: None,
            })
        );
        assert_eq!(mapped(&repository, OLD).await, None);
    }))
    .await;
}

/// A restore under a name that stopped after its claim, a settle of it that stopped before its
/// release, or a restore that claimed after its settle and stopped, as processes that end there
/// do, leaves the name mapped to the branch. A create of another branch under the name then fails
/// with `BranchAlreadyExists`, and a forced create takes the name over: it settles the stopped
/// restore, or releases the name a settle left marked released without archiving the branch, so
/// the name maps to the new branch and the branch stays archived under its old name, with no
/// record of the restore and the name marked released.
#[tokio::test]
async fn a_forced_create_takes_over_the_name_a_stopped_restore_left() {
    Box::pin(LORE_CONTEXT.scope(setup_test_execution(), async {
        for left in [Stop::Restore, Stop::Settle, Stop::LateClaim] {
            let (repository, _tempdir) = committed_repository("", &[]).await;
            let (latest, main) = lore_revision::instance::load_current_anchor_boxed(&repository)
                .await
                .expect("the committed revision is current");
            create_on(
                &repository,
                branch_id(RACED),
                OLD,
                vec![BranchPoint {
                    branch: main,
                    revision: latest,
                }],
            )
            .await
            .expect("an unclaimed name is created");
            branch::delete(repository.clone(), branch_id(RACED))
                .await
                .expect("the branch is archived");
            leave_bee_mapped(&repository, left).await;

            let unforced = create_branch_on_instance(&repository, BEE, None, "", false).await;
            assert!(
                unforced
                    .as_ref()
                    .is_err_and(|err| err.is_branch_already_exists()),
                "{left:?}: got {unforced:?}"
            );
            create_branch_on_instance(&repository, BEE, None, "", true)
                .await
                .unwrap_or_else(|err| {
                    panic!("{left:?}: a forced create takes the name over: {err:?}")
                });

            let holder = mapped(&repository, BEE).await;
            assert!(
                holder.is_some_and(|holder| holder != branch_id(RACED)),
                "{left:?}: got {holder:?}"
            );
            assert_eq!(
                metadata_name(&repository, RACED).await,
                Some(OLD),
                "{left:?}"
            );
            assert_eq!(
                stamps(&repository, RACED).await,
                Some(Stamps {
                    archived: true,
                    restored: false,
                    restoring: None,
                    released: Some(BEE),
                }),
                "{left:?}"
            );
        }
    }))
    .await;
}

/// A restore under a name that records itself and stalls, while an archive settles it and a
/// restore under another name releases the marked name and restores the branch, then claims the
/// name and stops, leaves the name mapped to the branch with nothing in its metadata naming it. A
/// forced create of the name releases that mapping and takes the name, and leaves the branch live
/// under its other name, where archiving it would archive the live branch.
#[tokio::test]
async fn a_forced_create_takes_over_a_name_the_live_branch_holds_no_record_of() {
    use BranchStep::*;
    Box::pin(LORE_CONTEXT.scope(setup_test_execution(), async {
        let (repository, _tempdir) = committed_repository("", &[]).await;
        let (latest, main) = lore_revision::instance::load_current_anchor_boxed(&repository)
            .await
            .expect("the committed revision is current");
        create_on(
            &repository,
            branch_id(RACED),
            OLD,
            vec![BranchPoint {
                branch: main,
                revision: latest,
            }],
        )
        .await
        .expect("an unclaimed name is created");
        branch::delete(repository.clone(), branch_id(RACED))
            .await
            .expect("the branch is archived");
        let mut stalled = Racer::new(create(RACED, BEE));
        advance_to(&mut stalled, &repository, RestoreRecorded).await;
        settle_unclaimed_restore(&repository).await;
        create(RACED, SEA)
            .run(repository.clone())
            .await
            .expect("the branch is restored under another name");
        advance_to(&mut stalled, &repository, RestoreNameClaimed).await;
        drop(stalled);
        assert_eq!(mapped(&repository, BEE).await, Some(branch_id(RACED)));

        create_branch_on_instance(&repository, BEE, None, "", true)
            .await
            .expect("a forced create takes the name over");

        let holder = mapped(&repository, BEE).await;
        assert!(
            holder.is_some_and(|holder| holder != branch_id(RACED)),
            "got {holder:?}"
        );
        assert_eq!(mapped(&repository, SEA).await, Some(branch_id(RACED)));
        assert!(
            stamps(&repository, RACED)
                .await
                .is_some_and(|stamps| stamps.restored),
            "the branch stays live"
        );
    }))
    .await;
}

/// A forced create of a name in another case than the one its holder's metadata names, or than the
/// one a stopped restore of the holder records, reads the holder as holding it, as the name's
/// mapping key does: it archives a live holder, and settles the stopped restore, rather than
/// release the mapping alone, so no branch is left live without its name or with a restore record.
#[tokio::test]
async fn a_forced_create_reads_a_name_in_another_case_as_its_holders() {
    Box::pin(LORE_CONTEXT.scope(setup_test_execution(), async {
        for stopped in [false, true] {
            let (repository, _tempdir) = committed_repository("", &[]).await;
            let (latest, main) = lore_revision::instance::load_current_anchor_boxed(&repository)
                .await
                .expect("the committed revision is current");
            let held = if stopped { OLD } else { "Bee" };
            create_on(
                &repository,
                branch_id(RACED),
                held,
                vec![BranchPoint {
                    branch: main,
                    revision: latest,
                }],
            )
            .await
            .expect("an unclaimed name is created");
            if stopped {
                branch::delete(repository.clone(), branch_id(RACED))
                    .await
                    .expect("the branch is archived");
                stop_at(
                    &repository,
                    create(RACED, "Bee"),
                    BranchStep::RestoreNameClaimed,
                )
                .await;
            }
            assert_eq!(
                mapped(&repository, BEE).await,
                Some(branch_id(RACED)),
                "{stopped}"
            );

            create_branch_on_instance(&repository, BEE, None, "", true)
                .await
                .unwrap_or_else(|err| {
                    panic!("{stopped}: a forced create takes the name over: {err:?}")
                });

            let holder = mapped(&repository, BEE).await;
            assert!(
                holder.is_some_and(|holder| holder != branch_id(RACED)),
                "{stopped}: got {holder:?}"
            );
            let metadata = branch::metadata(repository.clone(), branch_id(RACED))
                .await
                .expect("the old holder keeps its metadata");
            assert!(
                metadata.get_u64(branch::ARCHIVED).is_ok()
                    && metadata.get_u64(branch::RESTORED).is_err(),
                "{stopped}: the old holder is archived"
            );
            assert!(
                metadata.get_string(branch::RESTORING).is_err(),
                "{stopped}: no restore record stays"
            );
        }
    }))
    .await;
}

/// A settle that stopped before its release, or a restore that claimed after its settle and then
/// stopped, leaves its name mapped to the archived branch and marked released in its metadata. The
/// next restore of the branch, under any name, releases it and removes the mark, and succeeds; the
/// next archive releases it and keeps the mark, and fails with `BranchNotFound`, as the branch is
/// archived. Either way no name but the restored one maps to the branch.
#[tokio::test]
async fn a_name_a_stopped_settle_left_is_released_by_the_next_restore_or_archive() {
    Box::pin(with_execution(async {
        for left in [Stop::Settle, Stop::LateClaim] {
            for (op, names, released) in [
                (create(RACED, BEE), BTreeMap::from([(BEE, RACED)]), None),
                (create(RACED, SEA), BTreeMap::from([(SEA, RACED)]), None),
                (create(RACED, OLD), BTreeMap::from([(OLD, RACED)]), None),
                (archive(RACED), BTreeMap::new(), Some(BEE)),
            ] {
                let repository = null_repository().await;
                Start::Archived.prepare(&repository).await;
                leave_bee_mapped(&repository, left).await;

                let outcome = op.run(repository.clone()).await;

                match op {
                    Op::Archive { .. } => assert!(
                        outcome.as_ref().is_err_and(|err| err.is_branch_not_found()),
                        "{left:?} {op:?}: got {outcome:?}"
                    ),
                    _ => assert!(outcome.is_ok(), "{left:?} {op:?}: got {outcome:?}"),
                }
                let end = Model::read(&repository).await;
                assert_eq!(end.names, names, "{left:?} {op:?}");
                assert_eq!(
                    stamps(&repository, RACED)
                        .await
                        .and_then(|stamps| stamps.released),
                    released,
                    "{left:?} {op:?}"
                );
            }
        }
    }))
    .await;
}

/// A dry run of a restore under a new name, where a stopped restore claimed the branch's old name,
/// or a stopped settle of it left that name marked released, succeeds as the restore does, and
/// changes nothing.
#[tokio::test]
async fn a_dry_run_rename_over_a_stopped_restore_of_the_old_name_succeeds() {
    use BranchStep::*;
    Box::pin(with_execution(async {
        for settle_stopped in [false, true] {
            let repository = null_repository().await;
            Start::Archived.prepare(&repository).await;
            stop_at(&repository, create(RACED, OLD), RestoreNameClaimed).await;
            if settle_stopped {
                stop_at(&repository, archive(RACED), PendingRestoreSettled).await;
            }
            assert_eq!(mapped(&repository, OLD).await, Some(branch_id(RACED)));
            let before = Model::read(&repository).await;

            let outcome = branch::create(
                repository.clone(),
                &in_memory::token(),
                branch_id(RACED),
                BEE,
                branch::default_category(),
                "creator",
                1,
                vec![branch_point(9, 9)],
                true,
                false,
            )
            .await;

            assert!(outcome.is_ok(), "{settle_stopped}: got {outcome:?}");
            assert_eq!(Model::read(&repository).await, before, "{settle_stopped}");
        }
    }))
    .await;
}

/// A dry run of a restore under the name a stopped restore claimed, or one a stopped settle left
/// marked released, succeeds as the restore does, and changes nothing.
#[tokio::test]
async fn a_dry_run_restore_under_a_stopped_restores_name_succeeds() {
    Box::pin(with_execution(async {
        for left in [Stop::Restore, Stop::Settle] {
            let repository = null_repository().await;
            Start::Archived.prepare(&repository).await;
            leave_bee_mapped(&repository, left).await;
            let before = Model::read(&repository).await;

            let outcome = branch::create(
                repository.clone(),
                &in_memory::token(),
                branch_id(RACED),
                BEE,
                branch::default_category(),
                "creator",
                1,
                vec![branch_point(9, 9)],
                true,
                false,
            )
            .await;

            assert!(outcome.is_ok(), "{left:?}: got {outcome:?}");
            assert_eq!(Model::read(&repository).await, before, "{left:?}");
        }
    }))
    .await;
}
