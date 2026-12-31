// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
//! The `Lock` hook of the `Acquire` stream: what its post-handlers are told of the locks a
//! transaction newly granted, and the transactions that run none.

use lore_server::hooks::HookContext;
use lore_server::hooks::HookPoint;
use lore_server::hooks::context::METADATA_CALLER;
use lore_server::hooks::context::METADATA_LOCK_COUNT;
use lore_transport::grpc::CORRELATION_ID_HEADER;
use tokio::sync::mpsc::UnboundedReceiver;
use tonic::metadata::MetadataValue;

use super::moves::ANYONE;
use super::moves::decided;
use super::moves::hold;
use super::moves::open_from;
use super::moves::open_moving_only;
use super::*;
use crate::grpc::stalled_notification::StalledNotification;
use crate::util::hook_recorder::context_recording_dispatcher;
use crate::util::hook_recorder::next_context;

/// A service of `parts` whose `Lock` post-handler records each context it is given.
fn hooked_parts(
    parts: CausalLockServiceParts,
) -> (LoreCausalLockService, UnboundedReceiver<HookContext>) {
    let (hook_dispatcher, contexts) = context_recording_dispatcher(&[HookPoint::Lock]);
    let parts = CausalLockServiceParts {
        hook_dispatcher,
        ..parts
    };
    let service = Fixture::service_with(parts, AcquireLimits::default());
    (service, contexts)
}

/// [`hooked_parts`] over `fixture`'s store.
fn hooked(fixture: &Fixture) -> (LoreCausalLockService, UnboundedReceiver<HookContext>) {
    let parts = fixture.parts(CausalStore::Local(fixture.store.clone()));
    hooked_parts(parts)
}

/// [`hooked`], with `fault` in the store.
fn hooked_with_fault(
    fixture: &Fixture,
    fault: Fault,
) -> (LoreCausalLockService, UnboundedReceiver<HookContext>) {
    let store = FaultyCausalStore {
        inner: fixture.store.clone(),
        fault,
    };
    let parts = fixture.parts(CausalStore::Plugin(Arc::new(store)));
    hooked_parts(parts)
}

/// Every context the post-handler of `service` was given. The service, its streams and the
/// post-handlers they spawned hold the hook, and the hook holds the sending side of `contexts`, so
/// `contexts` ends once the last of them has: a hook that ran late is among the contexts, and a
/// hook that isn't never ran. A client that hasn't confirmed must be dropped first.
async fn reported(
    service: LoreCausalLockService,
    mut contexts: UnboundedReceiver<HookContext>,
) -> Vec<HookContext> {
    drop(service);
    let mut reported = Vec::new();
    tokio::time::timeout(ANSWER_WAIT, async {
        while let Some(context) = contexts.recv().await {
            reported.push(context);
        }
    })
    .await
    .expect("every stream of the service ends");
    reported
}

/// The lock count of each of `contexts`, in ascending order.
fn counts(contexts: &[HookContext]) -> Vec<&str> {
    let mut counts: Vec<_> = contexts
        .iter()
        .map(|context| {
            context
                .get_metadata(METADATA_LOCK_COUNT)
                .expect("a Lock context carries its count")
        })
        .collect();
    counts.sort_unstable();
    counts
}

#[tokio::test(flavor = "multi_thread")]
async fn a_confirm_reports_its_new_locks_once_and_who_asked_for_them() {
    run(|| async {
        let fixture = Fixture::new(3).await;
        let (service, contexts) = hooked(&fixture);
        let repository = fixture.repository;
        let mut client = fixture
            .open(&service, fixture.open_message(fixture.branch), |request| {
                let mut request = as_user(request, repository, "alice", &["read", "write"]);
                let metadata = request.metadata_mut();
                metadata.insert("user-agent", MetadataValue::from_static("lore-test/1.0"));
                metadata.insert(CORRELATION_ID_HEADER, MetadataValue::from_static("abc-123"));
                request
            })
            .await
            .expect("the acquisition opens");
        for index in 0..3 {
            fixture.entry(&client, index).await;
        }
        client.confirm().await;
        assert_eq!(client.confirmed().await.1.granted, 3);

        let reported = reported(service, contexts).await;
        let [context] = &reported[..] else {
            panic!("a transaction reports once, not {reported:?}");
        };
        assert_eq!(context.hook_point(), HookPoint::Lock);
        assert_eq!(context.repository(), fixture.repository);
        assert_eq!(context.branch(), Some(fixture.branch));
        assert_eq!(context.user(), Some("alice"));
        assert_eq!(context.user_agent(), Some("lore-test/1.0"));
        assert_eq!(context.correlation_id(), "abc-123");
        assert_eq!(context.get_metadata(METADATA_LOCK_COUNT), Some("3"));
        assert_eq!(context.get_metadata(METADATA_CALLER), Some("alice"));
        assert_eq!(context.revision(), None);
    })
    .await;
}

/// The count leaves out the lock the branch held and the two the transaction moved to it. The
/// client sent no user agent and no correlation ID, and the context names none.
#[tokio::test(flavor = "multi_thread")]
async fn only_the_new_locks_count_beside_held_and_moved_ones() {
    run(|| async {
        let fixture = Fixture::new(6).await;
        let from = fixture.another_branch("from").await;
        hold(&fixture, &fixture.service(), fixture.branch, 0..1).await;
        hold(&fixture, &fixture.service(), from, 1..3).await;

        let (service, contexts) = hooked(&fixture);
        let (mut client, results) =
            decided(&fixture, &service, open_from(&fixture, from), 0..6).await;
        assert!(results[0].already_held);
        client.confirm().await;
        assert_eq!(
            client.confirmed().await.1.granted,
            5,
            "three new, two moved"
        );

        let reported = reported(service, contexts).await;
        assert_eq!(counts(&reported), ["3"]);
        assert_eq!(reported[0].branch(), Some(fixture.branch));
        assert_eq!(reported[0].user(), Some(ANYONE));
        assert_eq!(reported[0].user_agent(), None);
        assert_eq!(reported[0].correlation_id(), "");
    })
    .await;
}

/// A confirm that moved a lock, one that found a lock it was to move gone, and one of a lock the
/// branch already held report nothing. The acquisition of a free file among them does.
#[tokio::test(flavor = "multi_thread")]
async fn a_confirm_that_grants_nothing_new_runs_no_hook() {
    run(|| async {
        let fixture = Fixture::new(4).await;
        let from = fixture.another_branch("from").await;
        hold(&fixture, &fixture.service(), from, 0..1).await;
        hold(&fixture, &fixture.service(), from, 2..3).await;
        hold(&fixture, &fixture.service(), fixture.branch, 3..4).await;

        let (service, contexts) = hooked(&fixture);
        for (open, files, granted) in [
            (open_moving_only(&fixture, from), 0..2, 1),
            (open_from(&fixture, from), 2..3, 1),
            (fixture.open_message(fixture.branch), 3..4, 0),
            (fixture.open_message(fixture.branch), 1..2, 1),
        ] {
            let (mut client, _) = decided(&fixture, &service, open, files).await;
            client.confirm().await;
            assert_eq!(client.confirmed().await.1.granted, granted);
        }

        assert_eq!(counts(&reported(service, contexts).await), ["1"]);
    })
    .await;
}

/// A client that takes all or nothing closes its stream at a denial, which reports nothing. One
/// that takes what it can confirms the rest, which reports only what it was granted.
#[tokio::test(flavor = "multi_thread")]
async fn a_denied_lock_counts_in_no_report() {
    run(|| async {
        let fixture = Fixture::new(3).await;
        let other = fixture.another_branch("other").await;
        hold(&fixture, &fixture.service(), other, 0..1).await;

        let (service, contexts) = hooked(&fixture);
        for confirms in [false, true] {
            let open = fixture.open_message(fixture.branch);
            let (mut client, results) = decided(&fixture, &service, open, 0..3).await;
            assert_eq!(outcome(&results[0]), Outcome::Contention);
            if confirms {
                client.confirm().await;
                assert_eq!(client.confirmed().await.1.granted, 2);
            } else {
                drop(client);
                until(|| async { fixture.holder(2).await.is_none() }).await;
            }
        }

        assert_eq!(counts(&reported(service, contexts).await), ["2"]);
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_stream_closed_without_a_confirm_runs_no_hook() {
    run(|| async {
        let fixture = Fixture::new(2).await;
        let (service, contexts) = hooked(&fixture);
        let open = fixture.open_message(fixture.branch);
        let (client, results) = decided(&fixture, &service, open, 0..2).await;
        assert!(
            results
                .iter()
                .all(|result| outcome(result) == Outcome::Granted)
        );
        drop(client);

        assert_eq!(counts(&reported(service, contexts).await), [""; 0]);
    })
    .await;
}

/// A client locks a file it reaches through a link with a request that names the repository that
/// owns the file, which the hook reports with that repository's branch. A request that names the
/// linking repository takes no lock on the file, and reports nothing.
#[tokio::test(flavor = "multi_thread")]
async fn a_lock_on_a_linked_repository_s_file_is_reported_in_the_repository_that_owns_it() {
    run(|| async {
        let mut root = Fixture::new(1).await;
        let linked = root.beside(1).await;
        root.edit_branch(async |state, writer| {
            add_link(
                state,
                writer,
                linked.repository,
                linked.branch,
                linked.revision,
            )
            .await;
        })
        .await;

        let (service, contexts) = hooked(&root);
        let mut client = root.open_on(&service, root.branch).await;
        client.send(linked.entry_message(0)).await;
        client.confirm().await;
        let (results, _) = client.confirmed().await;
        assert_eq!(outcome(&results[0]), Outcome::NotInBranch);
        hold(&linked, &service, linked.branch, 0..1).await;

        let reported = reported(service, contexts).await;
        assert_eq!(counts(&reported), ["1"]);
        assert_eq!(reported[0].repository(), linked.repository);
        assert_eq!(reported[0].branch(), Some(linked.branch));
    })
    .await;
}

/// An administrator's acquisition for another user reports that user's new lock, and the
/// administrator as the caller. The lock it moves stays the administrator's, and doesn't count.
#[tokio::test(flavor = "multi_thread")]
async fn an_acquisition_for_another_user_reports_the_owner_and_the_caller() {
    run(|| async {
        let fixture = Fixture::new(2).await;
        let from = fixture.another_branch("from").await;
        lock_files_for(&fixture, &fixture.service(), from, "admin", 0..1).await;

        let mut parts = fixture.parts(CausalStore::Local(fixture.store.clone()));
        parts.authorizer = Tier::Resource.authorizer();
        let (service, contexts) = hooked_parts(parts);
        let open = lock_v1::Open {
            owner: "bob".into(),
            ..open_from(&fixture, from)
        };
        let repository = fixture.repository;
        let mut client = fixture
            .open(&service, open, |request| {
                as_user(request, repository, "admin", &["read", "write", "admin"])
            })
            .await
            .expect("the acquisition opens");
        for index in 0..2 {
            fixture.entry(&client, index).await;
        }
        client.confirm().await;
        assert_eq!(client.confirmed().await.1.granted, 2, "one new, one moved");

        let reported = reported(service, contexts).await;
        assert_eq!(counts(&reported), ["1"]);
        assert_eq!(reported[0].user(), Some("bob"));
        assert_eq!(reported[0].get_metadata(METADATA_CALLER), Some("admin"));
    })
    .await;
}

/// Without a `Lock` hook a stream keeps nothing for one, no reference to the dispatcher included,
/// and its confirm runs no hook of another point.
#[tokio::test(flavor = "multi_thread")]
async fn a_stream_keeps_and_runs_nothing_where_no_lock_hook_is_registered() {
    run(|| async {
        let fixture = Fixture::new(1).await;
        let (hook_dispatcher, contexts) = context_recording_dispatcher(&[HookPoint::BranchPush]);
        let parts = CausalLockServiceParts {
            hook_dispatcher: hook_dispatcher.clone(),
            ..fixture.parts(CausalStore::Local(fixture.store.clone()))
        };
        let service = Fixture::service_with(parts, AcquireLimits::default());
        let references = Arc::strong_count(&hook_dispatcher);
        let mut client = fixture.open_on(&service, fixture.branch).await;
        assert_eq!(Arc::strong_count(&hook_dispatcher), references);
        drop(hook_dispatcher);
        fixture.entry(&client, 0).await;
        client.confirm().await;
        assert_eq!(client.confirmed().await.1.granted, 1);

        assert!(reported(service, contexts).await.is_empty());
    })
    .await;
}

/// A confirm the store fails part way reports the new locks it took all the same, whether the
/// store failed the reservations or the moves after them, and leaves out a lock it moved. It
/// reports nothing where the store can't answer which new locks it took.
#[tokio::test(flavor = "multi_thread")]
async fn a_confirm_that_fails_part_way_reports_the_new_locks_it_took() {
    run(|| async {
        for (fault, expected) in [
            (Fault::ConfirmFailsAfterOne, vec!["1"]),
            (Fault::MovesFailAfterOne, vec!["3"]),
            (Fault::OutageAtMoves, vec!["3"]),
            (Fault::OutageAtConfirm, vec![]),
        ] {
            let fixture = Fixture::new(5).await;
            let from = fixture.another_branch("from").await;
            hold(&fixture, &fixture.service(), from, 0..2).await;

            let (service, contexts) = hooked_with_fault(&fixture, fault);
            let (mut client, _) =
                decided(&fixture, &service, open_from(&fixture, from), 0..5).await;
            client.confirm().await;
            assert_eq!(client.failure().await.code(), Code::Unavailable);

            assert_eq!(counts(&reported(service, contexts).await), expected);
        }
    })
    .await;
}

/// A transaction announces its locks one path read at a time, and the hook doesn't wait for that:
/// it runs while the first announcement, of the lock that left the source branch, is still held up.
#[tokio::test(flavor = "multi_thread")]
async fn the_hook_runs_before_the_locks_are_announced() {
    run(|| async {
        let fixture = Fixture::new(2).await;
        let from = fixture.another_branch("from").await;
        hold(&fixture, &fixture.service(), from, 0..1).await;

        let notification = StalledNotification::default();
        let release = notification.release.clone();
        let mut parts = fixture.parts(CausalStore::Local(fixture.store.clone()));
        parts.notification = Arc::new(notification);
        let (service, mut contexts) = hooked_parts(parts);
        let (mut client, _) = decided(&fixture, &service, open_from(&fixture, from), 0..2).await;
        client.confirm().await;
        assert_eq!(client.confirmed().await.1.granted, 2, "one new, one moved");

        let context = next_context(&mut contexts).await;
        assert_eq!(counts(&[context]), ["1"]);
        release.cancel();
        assert!(reported(service, contexts).await.is_empty());
    })
    .await;
}
