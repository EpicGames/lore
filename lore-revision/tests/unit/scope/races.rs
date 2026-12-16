// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
//! Creates, renames, archives and restores of scopes, raced through one chosen order of the steps
//! [`BranchStep`] marks between their reads and writes. The races through every order of them are
//! in `tests/race_orders`.

use std::sync::Arc;

use lore_revision::repository::RepositoryContext;
use lore_revision::test_util::BranchStep;

use crate::race_fixture::null_repository;
use crate::race_fixture::scoped;
use crate::scope_races::Advanced;
use crate::scope_races::BEE;
use crate::scope_races::Model;
use crate::scope_races::OLD;
use crate::scope_races::OTHER;
use crate::scope_races::Op;
use crate::scope_races::Outcome;
use crate::scope_races::RACED;
use crate::scope_races::Racer;
use crate::scope_races::SEA;
use crate::scope_races::Start;
use crate::scope_races::advance_to;

/// Lets `racer` in `repository` go on to its end, answering how it ended.
async fn finish(racer: &mut Racer, repository: &Arc<RepositoryContext>) -> Outcome {
    loop {
        if let Advanced::Ended(outcome) = racer.advance(repository).await {
            return outcome;
        }
    }
}

/// A write of a scope whose claim stopped settles it: the name the claim held is free again, and
/// the scope keeps the state it had.
#[tokio::test]
async fn a_stopped_claim_is_settled_by_the_next_write() {
    scoped(async {
        for (start, op, end) in [
            (Start::StoppedRename, Op::Archive(RACED), (OLD, true)),
            (Start::StoppedRename, Op::Rename(RACED, SEA), (SEA, false)),
            (Start::StoppedRestore, Op::Archive(RACED), (OLD, true)),
            (Start::StoppedRestore, Op::Restore(RACED, SEA), (SEA, false)),
        ] {
            let repository = null_repository().await;
            start.prepare(&repository).await;
            assert_eq!(
                op.run(repository.clone()).await,
                Outcome::Succeeded,
                "{start:?} {op:?}"
            );
            let model = Model::read(&repository).await;
            assert_eq!(model.pending, None, "{start:?} {op:?}");
            assert_eq!(model.scopes.get(&RACED), Some(&end), "{start:?} {op:?}");
            assert!(
                !model.names.contains_key(BEE),
                "{start:?} {op:?}: {model:?}"
            );
            assert!(model.agrees(), "{start:?} {op:?}: {model:?}");
            assert_eq!(
                Op::Create(OTHER, BEE).run(repository.clone()).await,
                Outcome::Succeeded,
                "{start:?} {op:?}"
            );
        }
    })
    .await;
}

/// An archive that finds the scope's metadata changed by a rename since it read it reads it again
/// and archives the scope: both writes succeed, and the scope ends archived, with the name the
/// rename gave it released.
#[tokio::test]
async fn an_archive_raced_by_a_rename_reads_the_scope_again() {
    scoped(async {
        let repository = null_repository().await;
        Start::Live.prepare(&repository).await;
        let mut archive = Racer::new(Op::Archive(RACED));
        advance_to(&mut archive, &repository, BranchStep::ArchiveLookedUp).await;

        assert_eq!(
            Op::Rename(RACED, BEE).run(repository.clone()).await,
            Outcome::Succeeded
        );
        assert_eq!(finish(&mut archive, &repository).await, Outcome::Succeeded);
        let model = Model::read(&repository).await;
        assert_eq!(model.scopes.get(&RACED), Some(&(BEE, true)), "{model:?}");
        assert!(model.names.is_empty(), "{model:?}");
    })
    .await;
}

/// A create that finds the scope's metadata stored by its repeat since it read none answers the
/// scope: both creates succeed, and the name maps to the scope.
#[tokio::test]
async fn a_create_raced_by_its_repeat_answers_the_scope() {
    scoped(async {
        let repository = null_repository().await;
        let mut first = Racer::new(Op::Create(OTHER, BEE));
        advance_to(&mut first, &repository, BranchStep::CreateNameRead).await;

        assert_eq!(
            Op::Create(OTHER, BEE).run(repository.clone()).await,
            Outcome::Succeeded
        );
        assert_eq!(finish(&mut first, &repository).await, Outcome::Succeeded);
        let model = Model::read(&repository).await;
        assert_eq!(model.names.get(BEE), Some(&OTHER), "{model:?}");
    })
    .await;
}

/// A restore whose claim finds the name's mapping released, by an archive that raced it, since it
/// read the mapping claims the name from none: the restore succeeds, and the name maps to the
/// scope.
#[tokio::test]
async fn a_claim_finding_its_name_released_since_its_read_claims_it_from_none() {
    scoped(async {
        let repository = null_repository().await;
        Start::StoppedArchive.prepare(&repository).await;
        let mut restore = Racer::new(Op::Restore(RACED, OLD));
        advance_to(&mut restore, &repository, BranchStep::RestoreChecked).await;

        assert_eq!(
            Op::Archive(RACED).run(repository.clone()).await,
            Outcome::Succeeded
        );
        assert_eq!(finish(&mut restore, &repository).await, Outcome::Succeeded);
        let model = Model::read(&repository).await;
        assert_eq!(model.scopes.get(&RACED), Some(&(OLD, false)), "{model:?}");
        assert_eq!(model.names.get(OLD), Some(&RACED), "{model:?}");
    })
    .await;
}

/// Of two renames of one scope, the one that records its claim first wins: the other, which finds
/// the metadata changed and that claim recorded, fails as taken before it claims anything.
#[tokio::test]
async fn a_rename_that_loses_its_first_swap_yields_to_the_claim_recorded() {
    scoped(async {
        let repository = null_repository().await;
        Start::Live.prepare(&repository).await;
        let mut later = Racer::new(Op::Rename(RACED, SEA));
        advance_to(&mut later, &repository, BranchStep::RestoreChecked).await;
        let mut first = Racer::new(Op::Rename(RACED, BEE));
        advance_to(&mut first, &repository, BranchStep::RestoreRecorded).await;

        assert_eq!(finish(&mut later, &repository).await, Outcome::Taken);
        assert_eq!(finish(&mut first, &repository).await, Outcome::Succeeded);
        let model = Model::read(&repository).await;
        assert_eq!(model.scopes.get(&RACED), Some(&(BEE, false)), "{model:?}");
        assert_eq!(model.names.get(SEA), None, "{model:?}");
    })
    .await;
}

/// A purge's mark that finds the scope's metadata changed by a restore since it read it reads it
/// again and refuses the scope it finds live, so the removal doesn't run, and the restore's name
/// stays mapped to the scope.
#[tokio::test]
async fn a_removal_raced_by_a_restore_reads_the_scope_again_and_refuses_it() {
    scoped(async {
        let repository = null_repository().await;
        Start::Archived.prepare(&repository).await;
        let mut remove = Racer::new(Op::Remove(RACED));
        advance_to(&mut remove, &repository, BranchStep::ArchivedMetadataRead).await;

        assert_eq!(
            Op::Restore(RACED, BEE).run(repository.clone()).await,
            Outcome::Succeeded
        );
        assert_eq!(finish(&mut remove, &repository).await, Outcome::Refused);
        let model = Model::read(&repository).await;
        assert_eq!(model.scopes.get(&RACED), Some(&(BEE, false)), "{model:?}");
        assert_eq!(model.names.get(BEE), Some(&RACED), "{model:?}");
    })
    .await;
}

/// A removal leaves no name mapped to the scope: the name a stopped restore claimed, which it
/// settles first, and the scope's own name, which an archive that stopped before its release
/// leaves mapped.
#[tokio::test]
async fn a_removal_leaves_no_name_mapped_to_the_scope() {
    scoped(async {
        for start in [Start::StoppedRestore, Start::StoppedArchive] {
            let repository = null_repository().await;
            start.prepare(&repository).await;
            assert_eq!(
                Op::Remove(RACED).run(repository.clone()).await,
                Outcome::Succeeded,
                "{start:?}"
            );
            assert_eq!(
                Model::read(&repository).await,
                Model::default(),
                "{start:?}"
            );
        }
    })
    .await;
}

/// An archive whose metadata swap lands before a removal of the scope answers the scope archived,
/// as an archive ordered before the removal does, and leaves no name mapped.
#[tokio::test]
async fn an_archive_followed_by_a_removal_before_its_release_succeeds() {
    scoped(async {
        let repository = null_repository().await;
        Start::Live.prepare(&repository).await;
        let mut archive = Racer::new(Op::Archive(RACED));
        advance_to(&mut archive, &repository, BranchStep::ArchiveReleasing).await;

        assert_eq!(
            Op::Remove(RACED).run(repository.clone()).await,
            Outcome::Succeeded
        );
        assert_eq!(finish(&mut archive, &repository).await, Outcome::Succeeded);
        assert_eq!(Model::read(&repository).await, Model::default());
    })
    .await;
}
