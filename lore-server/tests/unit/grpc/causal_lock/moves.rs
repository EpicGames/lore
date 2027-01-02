// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
//! The `Acquire` stream moving the locks another branch holds for the caller: what `Open` refuses
//! of the source branch, which locks move, how each is judged, and what a confirm that moves them
//! writes, answers and announces.

use super::*;

/// The user every caller is without authentication.
pub(super) const ANYONE: &str = lore_revision::lock::UNAUTHENTICATED_USER;

/// `Open` on the fixture's branch, moving locks from `from`.
pub(super) fn open_from(fixture: &Fixture, from: BranchId) -> lock_v1::Open {
    lock_v1::Open {
        branch_from: Bytes::copy_from_slice(from.data()),
        ..fixture.open_message(fixture.branch)
    }
}

/// [`open_from`], taking no new lock.
pub(super) fn open_moving_only(fixture: &Fixture, from: BranchId) -> lock_v1::Open {
    lock_v1::Open {
        moves_only: true,
        ..open_from(fixture, from)
    }
}

/// The bounds of a transaction that gives up after `limit` backoffs, each of about a millisecond.
fn bounds_retrying(limit: usize) -> Bounds {
    Bounds {
        backoff: lore_base::retry::retry(1, 1, limit),
        ..Bounds::default()
    }
}

/// Takes the locks of the files at `indices` for `branch` through `service`.
pub(super) async fn hold(
    fixture: &Fixture,
    service: &LoreCausalLockService,
    branch: BranchId,
    indices: std::ops::Range<usize>,
) {
    let mut client = fixture.open_on(service, branch).await;
    let count = indices.len() as u32;
    for index in indices {
        fixture.entry(&client, index).await;
    }
    client.confirm().await;
    assert_eq!(client.confirmed().await.1.granted, count);
}

/// Releases the lock `from` holds on file `index`, as a release or an expiry ends it.
async fn end_lock(fixture: &Fixture, from: BranchId, index: usize) {
    let mut released = lore_revision::lock::causal::Released::default();
    let key = (from, fixture.file_key(fixture.files[index].0));
    CausalLockStore::release(&*fixture.store, None, &[key], &mut released)
        .await
        .expect("the source branch releases");
    assert_eq!(released.released.len(), 1);
}

/// A stream on the fixture's branch moving locks from `from`, with the results of the entries of
/// the files at `indices`, in entry order.
async fn moving(
    fixture: &Fixture,
    service: &LoreCausalLockService,
    from: BranchId,
    indices: std::ops::Range<usize>,
) -> (Client, Vec<lock_v1::EntryResult>) {
    decided(fixture, service, open_from(fixture, from), indices).await
}

/// A stream opened with `open`, with the results of the entries of the files at `indices`, in entry
/// order.
pub(super) async fn decided(
    fixture: &Fixture,
    service: &LoreCausalLockService,
    open: lock_v1::Open,
    indices: std::ops::Range<usize>,
) -> (Client, Vec<lock_v1::EntryResult>) {
    let mut client = fixture
        .open(service, open, |request| request)
        .await
        .expect("the acquisition opens");
    let count = indices.len();
    for index in indices {
        fixture.entry(&client, index).await;
    }
    client.end_of_entries().await;
    let mut results = Vec::with_capacity(count);
    for _ in 0..count {
        results.push(client.result().await);
    }
    results.sort_by(|a, b| a.file_id.cmp(&b.file_id));
    (client, results)
}

/// Commits `edit` on `branch`, at the fixture's revision, leaving the fixture on its own branch.
async fn edit_on(
    fixture: &mut Fixture,
    branch: BranchId,
    edit: impl AsyncFnOnce(&State, &Arc<RepositoryContext>),
) {
    let (own, revision) = (fixture.branch, fixture.revision);
    fixture.branch = branch;
    fixture.edit_branch(edit).await;
    (fixture.branch, fixture.revision) = (own, revision);
}

/// Each unlock and lock notification sent, in order: whether it locks, its branch, its user and
/// its paths.
type Announced = Arc<Mutex<Vec<(bool, BranchId, String, Vec<String>)>>>;

/// A notification sender that records each lock and unlock it is sent, and the record.
fn recording_both() -> (MockNotificationSender, Announced) {
    let sent = Announced::default();
    let mut notification = MockNotificationSender::new();
    let record = |sent: &Announced, locks: bool| {
        let sent = sent.clone();
        move |branch: BranchId, user: &str, resources: &[LockResource]| {
            let paths = resources
                .iter()
                .map(|resource| resource.description.clone())
                .collect();
            sent.lock()
                .unwrap()
                .push((locks, branch, user.to_string(), paths));
        }
    };
    let locked = record(&sent, true);
    notification
        .expect_resource_locked()
        .returning(move |_, branch, user, resources| locked(branch, user, resources));
    let unlocked = record(&sent, false);
    notification
        .expect_resource_unlocked()
        .returning(move |_, branch, user, resources| unlocked(branch, user, resources));
    (notification, sent)
}

/// A move takes the source branch's locks to the acquiring branch at the confirm and not before,
/// keeping each lock's user and the chain latest it was granted against, and an entry the source
/// branch doesn't hold is acquired beside them.
#[tokio::test(flavor = "multi_thread")]
async fn a_confirm_moves_the_source_branch_s_locks_and_acquires_the_files_it_doesn_t_hold() {
    run(|| async {
        let mut fixture = Fixture::new(3).await;
        fixture.seed_caught_up(None).await;
        let service = fixture.service();
        let from = fixture.another_branch("from").await;
        hold(&fixture, &service, from, 0..2).await;
        let before = fixture.holder(0).await.expect("the source holds it");
        assert_eq!(before.observed_latest, Some(fixture.revision));
        let granted_against = fixture.revision;
        fixture.change_files(2..3, 0x100).await;

        let (mut client, results) = moving(&fixture, &service, from, 0..3).await;
        for (result, moved) in results.iter().zip([true, true, false]) {
            assert_eq!(outcome(result), Outcome::Granted);
            assert_eq!(result.moved, moved);
            assert!(!result.already_held);
            assert!(!result.source_unconcluded);
        }
        assert_eq!(
            fixture.holder(0).await.as_ref(),
            Some(&before),
            "nothing is written before the confirm"
        );
        client.confirm().await;
        let (_, confirmed) = client.confirmed().await;
        assert_eq!(confirmed.granted, 3);
        assert_eq!(confirmed.not_moved_count, 0);
        for index in 0..2 {
            let holder = fixture.holder(index).await.expect("the lock is held");
            assert_eq!(holder.branch, fixture.branch);
            assert_eq!(&*holder.owner, ANYONE);
            assert!(holder.confirmed);
            assert_eq!(holder.observed_latest, Some(granted_against));
            assert_eq!(holder.resolved_revision, fixture.revision);
            assert_eq!(
                holder.transaction.as_bytes()[..],
                client.transaction[..],
                "the lock is in the moving transaction's session"
            );
        }
        assert!(fixture.holder(2).await.is_some_and(|lock| lock.confirmed));
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_stream_closed_before_its_confirm_leaves_each_lock_with_the_source_branch() {
    run(|| async {
        let fixture = Fixture::new(2).await;
        let service = fixture.service();
        let from = fixture.another_branch("from").await;
        hold(&fixture, &service, from, 0..1).await;
        let before = fixture.holder(0).await;

        let (client, results) = moving(&fixture, &service, from, 0..2).await;
        assert!(results[0].moved);
        drop(client);
        until(|| async { fixture.holder(1).await.is_none() }).await;
        assert_eq!(fixture.holder(0).await, before);
    })
    .await;
}

/// `source_unconcluded` says whether the source branch's content, or its lack of the file, is
/// neither the chain latest's nor the acquiring branch's.
#[tokio::test(flavor = "multi_thread")]
async fn a_move_names_the_edits_it_leaves_unconcluded_on_the_source_branch() {
    run(|| async {
        let mut fixture = Fixture::new(6).await;
        let service = fixture.service();
        let from = fixture.another_branch("from").await;
        hold(&fixture, &service, from, 0..6).await;
        let files: Vec<_> = fixture
            .files
            .iter()
            .map(|(file, node, _)| (*file, *node))
            .collect();
        edit_on(&mut fixture, from, async |state, writer| {
            for (index, file) in files.iter().enumerate().take(4).skip(1) {
                rewrite_content(state, writer, *file, 0x100 + index as u64).await;
            }
            for file in &files[4..] {
                state
                    .node_mark(
                        writer,
                        file.1,
                        Mark::staged_and_dirty(NodeFlags::StagedDelete, NodeFlags::DirtyDelete),
                    )
                    .await
                    .expect("the delete is staged");
            }
        })
        .await;
        fixture.change_files(2..3, 0x100).await;
        let seeds = [(3, None), (5, Some(fixture.revision))].map(|(index, deleted)| {
            let file = fixture.files[index].0;
            Seed {
                key: fixture.key(file),
                file,
                latest: Latest {
                    revision: fixture.revision,
                    content: Hash::from_u64(0x103),
                    deleted,
                    off_protocol: None,
                    kept: Kept::No,
                },
            }
        });
        fixture
            .store
            .set_if_absent(fixture.repository, fixture.scope(), &seeds)
            .await
            .expect("the chain latests seed");

        let (_client, results) = moving(&fixture, &service, from, 0..6).await;
        assert!(results.iter().all(|result| result.moved));
        let unconcluded: Vec<bool> = results
            .iter()
            .map(|result| result.source_unconcluded)
            .collect();
        assert_eq!(
            unconcluded,
            [false, true, false, false, true, false],
            "unedited, edited, edited to the acquiring branch's content, edited to the chain \
             latest's content, deleted, deleted as the chain latest is"
        );
    })
    .await;
}

/// The source branch's file is found at the path it has on the acquiring branch where the source
/// branch's latest revision holds another node at the one its lock records.
#[tokio::test(flavor = "multi_thread")]
async fn a_source_file_whose_node_changed_is_read_at_its_path() {
    run(|| async {
        let fixture = Fixture::new(1).await;
        let service = fixture.service();
        let from = fixture.another_branch("from").await;
        hold(&fixture, &service, from, 0..1).await;
        let (file, _, path) = fixture.files[0].clone();
        let writer = in_memory::repository_in(
            fixture.immutable.clone(),
            fixture.mutable.clone(),
            fixture.repository,
        );
        let content = in_memory::revision_state(&writer, fixture.revision)
            .await
            .node(writer.clone(), fixture.files[0].1)
            .await
            .expect("the node reads")
            .address;
        let state = State::new();
        for (name, address) in [
            ("a.bin", in_memory::file("a.bin").address),
            (path.as_str(), content),
        ] {
            let mut node = in_memory::file(name);
            node.address = address;
            in_memory::add(&state, writer.clone(), ROOT_NODE, node, name).await;
        }
        assert_eq!(content.context, file);
        in_memory::commit(&writer, &state, fixture.revision, from).await;

        let (_client, results) = moving(&fixture, &service, from, 0..1).await;
        assert!(results[0].moved);
        assert!(!results[0].source_unconcluded);
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn open_refuses_a_source_branch_it_can_t_move_locks_from() {
    run(|| async {
        let fixture = Fixture::new(1).await;
        let service = fixture.service();
        let elsewhere = fixture
            .branch_in_scope("elsewhere", ScopeId::from(uuid::Uuid::now_v7()))
            .await;
        let missing = BranchId::from(uuid::Uuid::now_v7());
        let refused = async |branch_from: Bytes| {
            let open = lock_v1::Open {
                branch_from,
                ..fixture.open_message(fixture.branch)
            };
            fixture
                .open(&service, open, |request| request)
                .await
                .err()
                .expect("the source is refused")
        };
        let bytes = |branch: BranchId| Bytes::copy_from_slice(branch.data());

        for from in [fixture.branch, elsewhere] {
            let status = refused(bytes(from)).await;
            assert_eq!(status.code(), Code::FailedPrecondition);
            assert_eq!(
                error_info(&status),
                (
                    ErrorReason::MoveSource.as_str_name().to_string(),
                    "branch_from".to_string()
                )
            );
        }
        assert_eq!(refused(bytes(missing)).await.code(), Code::NotFound);
        let sourceless = lock_v1::Open {
            moves_only: true,
            ..fixture.open_message(fixture.branch)
        };
        let status = fixture
            .open(&service, sourceless, |request| request)
            .await
            .err()
            .expect("a stream that only moves locks needs a source");
        assert_eq!(status.code(), Code::InvalidArgument);
        assert_eq!(
            error_info(&status),
            (
                ErrorReason::MissingRequiredField.as_str_name().to_string(),
                "branch_from".to_string()
            )
        );
        let malformed = refused(Bytes::from_static(&[1; 15])).await;
        assert_eq!(malformed.code(), Code::InvalidArgument);
        assert_eq!(
            error_info(&malformed),
            (
                ErrorReason::InvalidFormat.as_str_name().to_string(),
                "branch_from".to_string()
            )
        );
    })
    .await;
}

/// A lock whose session on the source branch ended before the confirm doesn't move, whether the
/// branch released it or took it again since: the confirm names its file and leaves the lock as it
/// finds it, and moves the others.
#[tokio::test(flavor = "multi_thread")]
async fn a_lock_whose_session_ended_before_the_confirm_is_named_not_moved() {
    run(|| async {
        let fixture = Fixture::new(3).await;
        let service = fixture.service();
        let from = fixture.another_branch("from").await;
        hold(&fixture, &service, from, 0..3).await;

        let (mut client, results) = moving(&fixture, &service, from, 0..3).await;
        assert!(results.iter().all(|result| result.moved));
        let keys = [0, 1].map(|index| (from, fixture.file_key(fixture.files[index].0)));
        let mut released = lore_revision::lock::causal::Released::default();
        CausalLockStore::release(&*fixture.store, None, &keys, &mut released)
            .await
            .expect("the source branch releases");
        assert_eq!(released.released.len(), 2);
        hold(&fixture, &service, from, 1..2).await;
        let again = fixture.holder(1).await;

        client.confirm().await;
        let (_, confirmed) = client.confirmed().await;
        assert_eq!(confirmed.granted, 1);
        assert_eq!(confirmed.not_moved_count, 2);
        assert_eq!(confirmed.not_confirmed_count, 0);
        assert_eq!(client.not_taken.len(), 1);
        assert_eq!(
            client.not_taken[0].not_moved,
            [file_of(&fixture, 0), file_of(&fixture, 1)]
        );
        assert!(client.not_taken[0].not_confirmed.is_empty());
        assert!(fixture.holder(0).await.is_none());
        assert_eq!(fixture.holder(1).await, again);
        assert_eq!(
            fixture.holder(2).await.map(|holder| holder.branch),
            Some(fixture.branch)
        );
    })
    .await;
}

/// A lock the source branch holds for another user is contention, and a caller that acquires for
/// another user moves its own locks, which stay its own.
#[tokio::test(flavor = "multi_thread")]
async fn only_the_caller_s_own_locks_move_whoever_the_acquisition_is_for() {
    run(|| async {
        let fixture = Fixture::new(2).await;
        let mut parts = fixture.parts(CausalStore::Local(fixture.store.clone()));
        parts.authorizer = Tier::Resource.authorizer();
        let service = Fixture::service_with(parts, AcquireLimits::default());
        let from = fixture.another_branch("from").await;
        lock_for(&fixture, &service, from, "alice").await;

        let (result, granted) = acquire_as(
            &fixture,
            &service,
            open_from(&fixture, from),
            "carol",
            &["read", "write", "admin"],
        )
        .await;
        assert_eq!(outcome(&result), Outcome::Contention);
        assert_eq!(result.holder, Bytes::copy_from_slice(from.data()));
        assert_eq!(result.holder_owner, "alice");
        assert_eq!(granted, 0);

        let open = lock_v1::Open {
            owner: "bob".into(),
            ..open_from(&fixture, from)
        };
        let repository = fixture.repository;
        let mut client = fixture
            .open(&service, open, move |request| {
                as_user(request, repository, "alice", &["read", "write", "admin"])
            })
            .await
            .expect("the acquisition opens");
        fixture.entry(&client, 0).await;
        fixture.entry(&client, 1).await;
        client.confirm().await;
        assert_eq!(client.confirmed().await.1.granted, 2);
        let owner = async |index| {
            let holder = fixture.holder(index).await.expect("the file is locked");
            assert_eq!(holder.branch, fixture.branch);
            holder.owner.to_string()
        };
        assert_eq!(owner(0).await, "alice", "a move keeps the lock's user");
        assert_eq!(owner(1).await, "bob");
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_confirm_is_refused_where_the_branch_moved_on_a_file_whose_lock_it_moves() {
    run(|| async {
        let mut fixture = Fixture::new(1).await;
        let service = fixture.service();
        let from = fixture.another_branch("from").await;
        hold(&fixture, &service, from, 0..1).await;
        let before = fixture.holder(0).await;
        let (mut client, _) = moving(&fixture, &service, from, 0..1).await;
        fixture.change_files(0..1, 0x100).await;
        client.confirm().await;
        let status = client.failure().await;
        assert_eq!(
            error_info(&status).0,
            ErrorReason::BranchMoved.as_str_name()
        );
        assert_eq!(fixture.holder(0).await, before);
    })
    .await;
}

/// A lock that moves is judged on the acquiring branch as an acquisition is: granted with the
/// strict denial where the branch is behind, denied where the branch lacks the file, and denied
/// for a lock the original lock service holds on its path. A denied lock stays with the source
/// branch.
#[tokio::test(flavor = "multi_thread")]
async fn a_lock_that_moves_is_judged_on_the_acquiring_branch() {
    run(|| async {
        let mut fixture = Fixture::new(3).await;
        let from = fixture.another_branch("from").await;
        let legacy = Arc::new(LocalLockStore::default());
        let mut parts = fixture.parts(CausalStore::Local(fixture.store.clone()));
        parts.legacy = Some(legacy.clone() as Arc<dyn LockStore>);
        let service = Fixture::service_with(parts, AcquireLimits::default());
        hold(&fixture, &service, from, 0..3).await;
        legacy
            .lock_resources(
                "dave",
                fixture.repository,
                &[assemble_resource_for_path(&fixture.files[2].2, from)],
            )
            .await
            .expect("the legacy lock is taken");
        fixture.seed_behind(0).await;
        let client_revision = fixture.revision;
        let node = fixture.files[1].1;
        fixture
            .edit_branch(async |state, writer| {
                state
                    .node_mark(
                        writer,
                        node,
                        Mark::staged_and_dirty(NodeFlags::StagedDelete, NodeFlags::DirtyDelete),
                    )
                    .await
                    .expect("the delete is staged");
            })
            .await;

        let open = lock_v1::Open {
            revision: Bytes::copy_from_slice(client_revision.data()),
            ..open_from(&fixture, from)
        };
        let mut client = fixture
            .open(&service, open, |request| request)
            .await
            .expect("the acquisition opens");
        for index in 0..3 {
            fixture.entry(&client, index).await;
        }
        client.confirm().await;
        let (mut results, confirmed) = client.confirmed().await;
        results.sort_by(|a, b| a.file_id.cmp(&b.file_id));
        assert_eq!(confirmed.granted, 1);
        assert_eq!(outcome(&results[0]), Outcome::Granted);
        assert!(results[0].moved);
        assert_eq!(results[0].strict_outcome(), Outcome::ChainBehind);
        assert_eq!(outcome(&results[1]), Outcome::NotInBranch);
        assert!(!results[1].moved);
        assert_eq!(outcome(&results[2]), Outcome::Contention);
        assert_eq!(results[2].holder_owner, "dave");
        let mut branches = Vec::new();
        for index in 0..3 {
            let holder = fixture.holder(index).await.expect("the file is locked");
            branches.push(holder.branch);
        }
        assert_eq!(branches, [fixture.branch, from, from]);
    })
    .await;
}

/// The confirm announces a lock that moved as unlocked on the source branch, by the path the file
/// has there, then as locked on the acquiring branch, by the path it has there.
#[tokio::test(flavor = "multi_thread")]
async fn a_move_is_announced_as_unlocked_on_the_source_then_locked_on_the_acquiring_branch() {
    run(|| async {
        let mut fixture = Fixture::new(1).await;
        let (notification, sent) = recording_both();
        let mut parts = fixture.parts(CausalStore::Local(fixture.store.clone()));
        parts.notification = Arc::new(notification);
        let service = Fixture::service_with(parts, AcquireLimits::default());
        let from = fixture.another_branch("from").await;
        hold(&fixture, &service, from, 0..1).await;
        until(|| async { sent.lock().unwrap().len() == 1 }).await;
        sent.lock().unwrap().clear();
        let node = fixture.files[0].1;
        fixture
            .edit_branch(async |state, writer| {
                move_node(state, writer, node, ROOT_NODE, "renamed.bin").await;
            })
            .await;

        let (mut client, _) = moving(&fixture, &service, from, 0..1).await;
        client.confirm().await;
        assert_eq!(client.confirmed().await.1.granted, 1);
        until(|| async { sent.lock().unwrap().len() == 2 }).await;
        assert_eq!(
            *sent.lock().unwrap(),
            [
                (
                    false,
                    from,
                    ANYONE.to_string(),
                    vec![fixture.files[0].2.clone()]
                ),
                (
                    true,
                    fixture.branch,
                    ANYONE.to_string(),
                    vec!["renamed.bin".to_string()]
                ),
            ]
        );
    })
    .await;
}

/// A transaction that gives up moves no lock it granted by moving it: its entry is reported afresh
/// as contention, and the lock stays with the source branch.
#[tokio::test(flavor = "multi_thread")]
async fn a_transaction_that_gives_up_moves_nothing() {
    run(|| async {
        let fixture = Fixture::new(2).await;
        let service = Fixture::service_with(
            fixture.parts(CausalStore::Local(fixture.store.clone())),
            AcquireLimits {
                bounds: bounds_retrying(1),
                ..AcquireLimits::default()
            },
        );
        let from = fixture.another_branch("from").await;
        hold(&fixture, &service, from, 0..1).await;
        let before = fixture.holder(0).await;
        let older = fixture.open_on(&service, from).await;
        fixture.entry(&older, 1).await;
        until(|| async { fixture.holder(1).await.is_some() }).await;

        let mut newer = fixture
            .open(&service, open_from(&fixture, from), |request| request)
            .await
            .expect("the acquisition opens");
        fixture.entry(&newer, 0).await;
        assert!(newer.result().await.moved);
        fixture.entry(&newer, 1).await;
        newer.confirm().await;
        let (results, confirmed) = newer.confirmed().await;
        let last = results
            .iter()
            .rev()
            .find(|result| result.file_id == file_of(&fixture, 0))
            .expect("the moved entry is reported afresh");
        assert_eq!(outcome(last), Outcome::Contention);
        assert!(!last.moved);
        assert_eq!(confirmed.granted, 0);
        assert_eq!(fixture.holder(0).await, before);
    })
    .await;
}

/// A confirm the store fails after it moved some of the locks fails the stream, and the locks it
/// moved are announced and counted; the others stay with the source branch.
#[tokio::test(flavor = "multi_thread")]
async fn a_confirm_that_fails_part_way_announces_the_locks_it_moved() {
    run(|| async {
        let fixture = Fixture::new(3).await;
        let from = fixture.another_branch("from").await;
        hold(&fixture, &fixture.service(), from, 0..2).await;
        let (notification, sent) = recording_both();
        let mut parts = fixture.parts(CausalStore::Plugin(Arc::new(FaultyCausalStore {
            inner: fixture.store.clone(),
            fault: Fault::MovesFailAfterOne,
        })));
        parts.notification = Arc::new(notification);
        let recorder = Recorder::new();
        let service = LoreCausalLockService::with_instruments(
            parts,
            NonZeroUsize::new(4).unwrap(),
            AcquireLimits::default(),
            &recorder,
        );
        let (mut client, _) = moving(&fixture, &service, from, 0..3).await;
        client.confirm().await;
        assert_eq!(client.failure().await.code(), Code::Unavailable);
        until(|| async { sent.lock().unwrap().len() >= 2 }).await;
        let path = |index: usize| vec![fixture.files[index].2.clone()];
        let user = ANYONE.to_string();
        let mut announced = sent.lock().unwrap().clone();
        for (_, _, _, files) in &mut announced {
            files.sort();
        }
        announced.sort();
        let mut expected = vec![
            (false, from, user.clone(), path(0)),
            (true, fixture.branch, user, [path(0), path(2)].concat()),
        ];
        expected.sort();
        assert_eq!(announced, expected);
        assert_eq!(
            fixture.holder(1).await.map(|holder| holder.branch),
            Some(from)
        );
        assert_eq!(
            recorder.counter_by("test.lock.moved", "outcome"),
            [("moved".to_string(), 1), ("not_moved".to_string(), 1)]
        );
    })
    .await;
}

/// A confirm whose reservations fail part way asks the store to move no lock, and counts each lock
/// it was to move as not moved: those stay with the source branch.
#[tokio::test(flavor = "multi_thread")]
async fn a_confirm_whose_reservations_fail_counts_its_moves_as_not_moved() {
    run(|| async {
        let mut fixture = Fixture::new(4).await;
        let from = fixture.another_branch("from").await;
        hold(&fixture, &fixture.service(), from, 0..3).await;
        let edited = (fixture.files[0].0, fixture.files[0].1);
        edit_on(&mut fixture, from, async |state, writer| {
            rewrite_content(state, writer, edited, 0x100).await;
        })
        .await;
        let recorder = Recorder::new();
        let service = LoreCausalLockService::with_instruments(
            fixture.parts(CausalStore::Plugin(Arc::new(FaultyCausalStore {
                inner: fixture.store.clone(),
                fault: Fault::ConfirmFailsAfterOne,
            }))),
            NonZeroUsize::new(4).unwrap(),
            AcquireLimits::default(),
            &recorder,
        );
        let (mut client, _) = moving(&fixture, &service, from, 0..4).await;
        client.confirm().await;
        assert_eq!(client.failure().await.code(), Code::Unavailable);
        assert_eq!(
            recorder.counter_by("test.lock.moved", "outcome"),
            [("not_moved".to_string(), 1), ("not_moved".to_string(), 2)],
            "a count for whether an edit is unconcluded"
        );
        assert_eq!(
            recorder.counter_by("test.lock.moved", "source_unconcluded"),
            [("false".to_string(), 2), ("true".to_string(), 1)]
        );
        for index in 0..3 {
            assert_eq!(
                fixture.holder(index).await.map(|holder| holder.branch),
                Some(from),
                "{index}"
            );
        }
    })
    .await;
}

/// A confirm whose moves fail once its reservations are confirmed announces the locks it reserved,
/// also where the store can't be read afterwards, but for one whose reservation lapsed before it,
/// and moves nothing.
#[tokio::test(flavor = "multi_thread")]
async fn a_confirm_whose_moves_fail_announces_the_locks_it_reserved() {
    run(|| async {
        let fixture = Fixture::new(3).await;
        let from = fixture.another_branch("from").await;
        hold(&fixture, &fixture.service(), from, 0..1).await;
        let before = fixture.holder(0).await;
        let (notification, sent) = recording_both();
        let mut parts = fixture.parts(CausalStore::Plugin(Arc::new(FaultyCausalStore {
            inner: fixture.store.clone(),
            fault: Fault::OutageAtMoves,
        })));
        parts.notification = Arc::new(notification);
        let service = Fixture::service_with(parts, AcquireLimits::default());
        let (mut client, _) = moving(&fixture, &service, from, 0..3).await;
        CausalLockStore::force_release(
            &*fixture.store,
            &[fixture.file_key(fixture.files[2].0)],
            None,
            &mut Vec::new(),
        )
        .await
        .expect("the reservation goes");
        client.confirm().await;
        assert_eq!(client.failure().await.code(), Code::Unavailable);
        until(|| async { sent.lock().unwrap().len() == 1 }).await;
        assert_eq!(
            *sent.lock().unwrap(),
            [(
                true,
                fixture.branch,
                ANYONE.to_string(),
                vec![fixture.files[1].2.clone()]
            )]
        );
        assert_eq!(fixture.holder(0).await, before);
        assert!(fixture.holder(1).await.is_some_and(|lock| lock.confirmed));
    })
    .await;
}

/// Runs a transaction opened as `opening` says that grants file 0 by moving its lock and then meets
/// an older one's reservation of file 1, on a branch of its own, while the source branch releases
/// file 0, with `meanwhile` run before the older one confirms. Answers the last result of each file
/// and the confirm's counts, with the `NotTaken` batches.
///
/// Each retry of a yield reserves file 0 again, and the retry that settles can read it before the
/// release and file 1 after the older one's confirm, leaving the move granted with no new result
/// for file 0. So the older one confirms only once the store has reserved file 0 for the
/// transaction, the first reservation it makes after the older one's. A stream that only moves
/// locks never yields: its conflicts are final.
async fn yield_after_a_move(
    fixture: &Fixture,
    opening: fn(&Fixture, BranchId) -> lock_v1::Open,
    meanwhile: impl AsyncFnOnce(&LoreCausalLockService),
) -> (
    [lock_v1::EntryResult; 2],
    lock_v1::Confirmed,
    Vec<lock_v1::NotTaken>,
) {
    let store = Arc::new(FaultyCausalStore {
        inner: fixture.store.clone(),
        fault: Fault::slow_reserve(Duration::ZERO),
    });
    let service = Fixture::service_with(
        fixture.parts(CausalStore::Plugin(store.clone())),
        AcquireLimits {
            bounds: bounds_retrying(usize::MAX),
            ..AcquireLimits::default()
        },
    );
    let from = fixture.another_branch("from").await;
    hold(fixture, &fixture.service(), from, 0..1).await;
    let other = fixture.another_branch("other").await;
    let mut older = fixture.open_on(&service, other).await;
    fixture.entry(&older, 1).await;
    assert_eq!(outcome(&older.result().await), Outcome::Granted);

    let open = opening(fixture, from);
    let yields = !open.moves_only;
    let mut newer = fixture
        .open(&service, open, |request| request)
        .await
        .expect("the acquisition opens");
    fixture.entry(&newer, 0).await;
    let granted = newer.result().await;
    assert!(granted.moved);
    fixture.entry(&newer, 1).await;
    until(|| async { store.completed_reservations() >= 3 }).await;
    end_lock(fixture, from, 0).await;
    if yields {
        until(|| async { store.reserved_count() >= 2 }).await;
    }
    meanwhile(&fixture.service()).await;
    older.confirm().await;
    assert_eq!(older.confirmed().await.1.granted, 1);

    newer.confirm().await;
    let (results, confirmed) = newer.confirmed().await;
    let last = [0, 1].map(|index| {
        std::iter::once(&granted)
            .chain(&results)
            .rev()
            .find(|result| result.file_id == file_of(fixture, index))
            .expect("the entry has a result")
            .clone()
    });
    (last, confirmed, newer.not_taken)
}

/// A lock an archived branch still holds moves, so that archiving a branch strands none.
#[tokio::test(flavor = "multi_thread")]
async fn a_lock_moves_from_an_archived_branch() {
    run(|| async {
        let fixture = Fixture::new(1).await;
        let service = fixture.service();
        let from = BranchId::from(uuid::Uuid::now_v7());
        branch::create(
            fixture.context(),
            &get_write_token(),
            from,
            "archived",
            branch::default_category(),
            "creator",
            1,
            vec![lore_base::types::BranchPoint {
                branch: fixture.branch,
                revision: fixture.revision,
            }],
            false,
            false,
        )
        .await
        .expect("the branch is created");
        hold(&fixture, &service, from, 0..1).await;
        branch::archive_local(fixture.context(), from)
            .await
            .expect("the branch archives");

        let (mut client, results) = moving(&fixture, &service, from, 0..1).await;
        assert!(results[0].moved);
        client.confirm().await;
        assert_eq!(client.confirmed().await.1.granted, 1);
        assert_eq!(
            fixture.holder(0).await.map(|holder| holder.branch),
            Some(fixture.branch)
        );
    })
    .await;
}

/// An entry granted by moving its lock, which a yield's retry reserves once the source branch has
/// released it, is confirmed as any reservation is and moves no lock.
#[tokio::test(flavor = "multi_thread")]
async fn a_moved_entry_a_retry_reserves_is_confirmed_and_not_moved() {
    run(|| async {
        let fixture = Fixture::new(2).await;
        let ([first, second], confirmed, not_taken) =
            yield_after_a_move(&fixture, open_from, async |_| {}).await;
        assert_eq!(outcome(&first), Outcome::Granted);
        assert!(!first.moved);
        assert_eq!(outcome(&second), Outcome::Contention);
        assert_eq!(confirmed.granted, 1);
        assert_eq!(confirmed.not_moved_count, 0);
        assert!(not_taken.is_empty());
        let holder = fixture.holder(0).await.expect("the file is locked");
        assert_eq!(holder.branch, fixture.branch);
        assert!(holder.confirmed);
    })
    .await;
}

/// An entry granted by moving its lock, whose key a yield's retry finds another branch holding, is
/// contention naming that branch, and moves no lock.
#[tokio::test(flavor = "multi_thread")]
async fn a_moved_entry_a_retry_finds_held_by_another_branch_is_contention() {
    run(|| async {
        let fixture = Fixture::new(2).await;
        let third = fixture.another_branch("third").await;
        let ([first, second], confirmed, not_taken) =
            yield_after_a_move(&fixture, open_from, async |service| {
                hold(&fixture, service, third, 0..1).await;
            })
            .await;
        assert_eq!(outcome(&first), Outcome::Contention);
        assert_eq!(first.holder, Bytes::copy_from_slice(third.data()));
        assert_eq!(outcome(&second), Outcome::Contention);
        assert_eq!(confirmed.granted, 0);
        assert_eq!(confirmed.not_moved_count, 0);
        assert!(not_taken.is_empty());
        assert_eq!(
            fixture.holder(0).await.map(|holder| holder.branch),
            Some(third)
        );
    })
    .await;
}

/// A stream that only moves locks takes none on a file whose lock the source branch no longer holds
/// when the server reserves it, alone or beside locks that move, also where it names another user to
/// hold the locks: it grants the entry as moved, keeps no reservation of it, and names it not moved.
#[tokio::test(flavor = "multi_thread")]
async fn a_stream_that_only_moves_takes_no_lock_that_ended_before_it_was_decided() {
    run(|| async {
        for (files, owner) in [(1, ""), (3, ""), (3, "bob")] {
            let fixture = Fixture::new(files).await;
            let recorder = Recorder::new();
            let mut parts = fixture.parts(CausalStore::Local(fixture.store.clone()));
            parts.authorizer = Tier::Resource.authorizer();
            let service = LoreCausalLockService::with_instruments(
                parts,
                NonZeroUsize::new(4).unwrap(),
                AcquireLimits::default(),
                &recorder,
            );
            let from = fixture.another_branch("from").await;
            lock_files_for(&fixture, &service, from, "alice", 0..files).await;
            end_lock(&fixture, from, 0).await;

            let open = lock_v1::Open {
                owner: owner.into(),
                ..open_moving_only(&fixture, from)
            };
            let repository = fixture.repository;
            let mut client = fixture
                .open(&service, open, move |request| {
                    as_user(request, repository, "alice", &["read", "write", "admin"])
                })
                .await
                .expect("the acquisition opens");
            for index in 0..files {
                fixture.entry(&client, index).await;
            }
            client.end_of_entries().await;
            for _ in 0..files {
                let result = client.result().await;
                assert_eq!(outcome(&result), Outcome::Granted);
                assert!(result.moved);
            }
            until(|| async { fixture.holder(0).await.is_none() }).await;
            client.confirm().await;
            let (_, confirmed) = client.confirmed().await;
            let moved = files - 1;
            assert_eq!(confirmed.granted as usize, moved);
            assert_eq!(confirmed.not_moved_count, 1);
            assert_eq!(confirmed.not_confirmed_count, 0);
            assert_eq!(client.not_taken.len(), 1);
            assert_eq!(client.not_taken[0].not_moved, [file_of(&fixture, 0)]);
            assert!(
                fixture.holder(0).await.is_none(),
                "{files} files, {owner:?}"
            );
            for index in 1..files {
                let holder = fixture.holder(index).await.expect("the lock moved");
                assert_eq!((holder.branch, &*holder.owner), (fixture.branch, "alice"));
            }
            let mut counted = vec![("not_moved".to_string(), 1)];
            if moved > 0 {
                counted.insert(0, ("moved".to_string(), moved as u64));
            }
            assert_eq!(recorder.counter_by("test.lock.moved", "outcome"), counted);
        }
    })
    .await;
}

/// A stream that only moves locks names not moved a file whose lock another branch took once the
/// source branch's ended, and moves the others; a lock its own branch already holds it answers as
/// already held.
#[tokio::test(flavor = "multi_thread")]
async fn a_stream_that_only_moves_names_a_lock_another_branch_took_not_moved() {
    run(|| async {
        let fixture = Fixture::new(3).await;
        let service = fixture.service();
        let from = fixture.another_branch("from").await;
        let third = fixture.another_branch("third").await;
        hold(&fixture, &service, from, 0..1).await;
        hold(&fixture, &service, third, 1..2).await;
        hold(&fixture, &service, fixture.branch, 2..3).await;
        let others = [fixture.holder(1).await, fixture.holder(2).await];

        let open = open_moving_only(&fixture, from);
        let (mut client, results) = decided(&fixture, &service, open, 0..3).await;
        let answered: Vec<_> = results
            .iter()
            .map(|result| (outcome(result), result.moved, result.already_held))
            .collect();
        assert_eq!(
            answered,
            [
                (Outcome::Granted, true, false),
                (Outcome::Granted, true, false),
                (Outcome::Granted, false, true)
            ]
        );
        client.confirm().await;
        let (_, confirmed) = client.confirmed().await;
        assert_eq!((confirmed.granted, confirmed.not_moved_count), (1, 1));
        assert_eq!(client.not_taken[0].not_moved, [file_of(&fixture, 1)]);
        assert_eq!(
            fixture.holder(0).await.map(|holder| holder.branch),
            Some(fixture.branch)
        );
        assert_eq!([fixture.holder(1).await, fixture.holder(2).await], others);
    })
    .await;
}

/// A stream that only moves locks names not moved a file its branch deleted, which the client's
/// revision still holds, once the file's lock ended, where any other stream denies the file.
#[tokio::test(flavor = "multi_thread")]
async fn a_deleted_file_with_no_lock_to_move_is_not_denied() {
    run(|| async {
        for moves_only in [true, false] {
            let mut fixture = Fixture::new(2).await;
            let service = fixture.service();
            let from = fixture.another_branch("from").await;
            hold(&fixture, &service, from, 1..2).await;
            let client_revision = fixture.revision;
            let node = fixture.files[0].1;
            fixture
                .edit_branch(async |state, writer| {
                    state
                        .node_mark(
                            writer,
                            node,
                            Mark::staged_and_dirty(NodeFlags::StagedDelete, NodeFlags::DirtyDelete),
                        )
                        .await
                        .expect("the delete is staged");
                })
                .await;
            let open = lock_v1::Open {
                revision: Bytes::copy_from_slice(client_revision.data()),
                moves_only,
                ..open_from(&fixture, from)
            };
            let (_client, results) = decided(&fixture, &service, open, 0..2).await;
            let expected = if moves_only {
                (Outcome::Granted, true)
            } else {
                (Outcome::NotInBranch, false)
            };
            assert_eq!((outcome(&results[0]), results[0].moved), expected);
            assert!(results[1].moved);
        }
    })
    .await;
}

/// A stream that only moves locks answers as already held a lock its own branch holds for the caller,
/// as one that moved there before stays the caller's, and names one that branch holds for another
/// user not moved, though it names that user to hold its locks and the caller may act for them.
#[tokio::test(flavor = "multi_thread")]
async fn a_stream_that_only_moves_holds_already_only_the_callers_own_lock() {
    run(|| async {
        for (holder, already_held) in [("alice", true), ("bob", false)] {
            let fixture = Fixture::new(1).await;
            let mut parts = fixture.parts(CausalStore::Local(fixture.store.clone()));
            parts.authorizer = Tier::Resource.authorizer();
            let service = Fixture::service_with(parts, AcquireLimits::default());
            let from = fixture.another_branch("from").await;
            lock_for(&fixture, &service, fixture.branch, holder).await;
            let open = lock_v1::Open {
                owner: "bob".into(),
                ..open_moving_only(&fixture, from)
            };
            let actions = &["read", "write", "admin"];
            let (result, granted) = acquire_as(&fixture, &service, open, "alice", actions).await;
            assert_eq!(outcome(&result), Outcome::Granted);
            assert_eq!(
                (result.already_held, result.moved),
                (already_held, !already_held),
                "held for {holder}"
            );
            assert_eq!(granted, 0);
        }
    })
    .await;
}

/// A stream that only moves locks doesn't wait for another transaction's reservation of a file whose
/// lock ended, older or newer: with no backoff to take, it names that file not moved and moves the
/// others while the other transaction still holds its reservation.
#[tokio::test(flavor = "multi_thread")]
async fn a_stream_that_only_moves_waits_for_no_other_transaction() {
    run(|| async {
        for older in [true, false] {
            let fixture = Fixture::new(2).await;
            let service = Fixture::service_with(
                fixture.parts(CausalStore::Local(fixture.store.clone())),
                AcquireLimits {
                    bounds: bounds_retrying(0),
                    ..AcquireLimits::default()
                },
            );
            let from = fixture.another_branch("from").await;
            hold(&fixture, &service, from, 0..1).await;
            let other = fixture.another_branch("other").await;
            let open = async || {
                fixture
                    .open(&service, open_moving_only(&fixture, from), |request| {
                        request
                    })
                    .await
                    .expect("the acquisition opens")
            };
            let (mut client, mut reserving) = if older {
                let reserving = fixture.open_on(&service, other).await;
                (open().await, reserving)
            } else {
                (open().await, fixture.open_on(&service, other).await)
            };
            fixture.entry(&reserving, 1).await;
            assert_eq!(outcome(&reserving.result().await), Outcome::Granted);

            fixture.entry(&client, 0).await;
            fixture.entry(&client, 1).await;
            client.confirm().await;
            let (_, confirmed) = client.confirmed().await;
            assert_eq!((confirmed.granted, confirmed.not_moved_count), (1, 1));
            assert_eq!(client.not_taken[0].not_moved, [file_of(&fixture, 1)]);
            assert_eq!(
                fixture.holder(0).await.map(|holder| holder.branch),
                Some(fixture.branch)
            );
            assert_eq!(
                fixture.holder(1).await.map(|holder| holder.branch),
                Some(other),
                "the other transaction keeps its reservation"
            );
        }
    })
    .await;
}

/// A stream that only moves locks and can't reserve its entries within the server's deadline fails
/// with `DEADLINE_EXCEEDED` where another transaction reserves one of its files too, and the source
/// branch keeps its lock.
#[tokio::test(start_paused = true)]
async fn a_stream_that_only_moves_past_its_deadline_fails_with_deadline_exceeded() {
    run(|| async {
        let fixture = Fixture::new(2).await;
        let from = fixture.another_branch("from").await;
        hold(&fixture, &fixture.service(), from, 0..1).await;
        let other = fixture.another_branch("other").await;
        let mut reserving = fixture.open_on(&fixture.service(), other).await;
        fixture.entry(&reserving, 1).await;
        assert_eq!(outcome(&reserving.result().await), Outcome::Granted);
        let past_the_settle_cutoff = Duration::from_secs(6);
        let service = Fixture::service_with(
            fixture.parts(CausalStore::Plugin(Arc::new(FaultyCausalStore {
                inner: fixture.store.clone(),
                fault: Fault::slow_reserve(past_the_settle_cutoff),
            }))),
            AcquireLimits {
                bounds: Bounds {
                    deadline: Duration::from_millis(1),
                    ..Bounds::default()
                },
                ..AcquireLimits::default()
            },
        );

        let mut client = fixture
            .open(&service, open_moving_only(&fixture, from), |request| {
                request
            })
            .await
            .expect("the acquisition opens");
        fixture.entry(&client, 0).await;
        fixture.entry(&client, 1).await;
        assert_eq!(client.failure().await.code(), Code::DeadlineExceeded);
        assert_eq!(
            fixture.holder(0).await.map(|holder| holder.branch),
            Some(from)
        );
    })
    .await;
}

/// A lock that ends after a stream that only moves locks granted it, while the stream meets an
/// older transaction's reservation, is named not moved and leaves no lock on its file.
#[tokio::test(flavor = "multi_thread")]
async fn a_lock_that_ends_after_its_grant_leaves_no_lock_where_the_stream_only_moves() {
    run(|| async {
        let fixture = Fixture::new(2).await;
        let (results, confirmed, not_taken) =
            yield_after_a_move(&fixture, open_moving_only, async |_| {}).await;
        for result in results {
            assert_eq!(outcome(&result), Outcome::Granted);
            assert!(result.moved);
        }
        assert_eq!((confirmed.granted, confirmed.not_moved_count), (0, 2));
        assert_eq!(not_taken.len(), 1);
        assert_eq!(
            not_taken[0].not_moved,
            [file_of(&fixture, 0), file_of(&fixture, 1)]
        );
        assert!(fixture.holder(0).await.is_none());
    })
    .await;
}

/// A stream that only moves locks and whose confirm the store fails part way counts the lock that
/// had ended as not moved beside the one the store didn't move.
#[tokio::test(flavor = "multi_thread")]
async fn a_failed_confirm_counts_a_lock_that_ended_as_not_moved() {
    run(|| async {
        let fixture = Fixture::new(3).await;
        let from = fixture.another_branch("from").await;
        hold(&fixture, &fixture.service(), from, 1..3).await;
        let recorder = Recorder::new();
        let service = LoreCausalLockService::with_instruments(
            fixture.parts(CausalStore::Plugin(Arc::new(FaultyCausalStore {
                inner: fixture.store.clone(),
                fault: Fault::MovesFailAfterOne,
            }))),
            NonZeroUsize::new(4).unwrap(),
            AcquireLimits::default(),
            &recorder,
        );
        let open = open_moving_only(&fixture, from);
        let (mut client, _) = decided(&fixture, &service, open, 0..3).await;
        client.confirm().await;
        assert_eq!(client.failure().await.code(), Code::Unavailable);
        let counted: u64 = recorder
            .counter_by("test.lock.moved", "outcome")
            .iter()
            .filter(|(outcome, _)| outcome == "not_moved")
            .map(|(_, count)| count)
            .sum();
        assert_eq!(counted, 2);
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn moved_locks_are_counted_by_whether_they_moved_and_left_an_edit() {
    run(|| async {
        let mut fixture = Fixture::new(3).await;
        let recorder = Recorder::new();
        let service = LoreCausalLockService::with_instruments(
            fixture.parts(CausalStore::Local(fixture.store.clone())),
            NonZeroUsize::new(4).unwrap(),
            AcquireLimits::default(),
            &recorder,
        );
        let from = fixture.another_branch("from").await;
        hold(&fixture, &service, from, 0..3).await;
        let edited = (fixture.files[0].0, fixture.files[0].1);
        edit_on(&mut fixture, from, async |state, writer| {
            rewrite_content(state, writer, edited, 0x100).await;
        })
        .await;
        let (mut client, _) = moving(&fixture, &service, from, 0..3).await;
        let key = (from, fixture.file_key(fixture.files[2].0));
        CausalLockStore::release(
            &*fixture.store,
            None,
            &[key],
            &mut lore_revision::lock::causal::Released::default(),
        )
        .await
        .expect("the source branch releases");
        client.confirm().await;
        client.confirmed().await;
        assert_eq!(
            recorder.counter_by("test.lock.moved", "outcome"),
            [
                ("moved".to_string(), 1),
                ("moved".to_string(), 1),
                ("not_moved".to_string(), 1)
            ],
            "a count for each outcome and whether an edit was left"
        );
        assert_eq!(
            recorder.counter_by("test.lock.moved", "source_unconcluded"),
            [
                ("false".to_string(), 1),
                ("false".to_string(), 1),
                ("true".to_string(), 1)
            ]
        );
    })
    .await;
}
