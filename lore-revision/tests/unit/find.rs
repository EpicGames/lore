// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT

mod batch_load_history {
    use std::sync::Arc;

    use lore_base::runtime::LORE_CONTEXT;
    use lore_base::types::Address;
    use lore_base::types::BranchId;
    use lore_base::types::Hash;
    use lore_revision::find::batch_load_history;
    use lore_revision::immutable::is_recorded_durable;
    use lore_revision::immutable::is_stored_local;

    use crate::branch::write_line;
    use crate::branch::write_not_a_state;
    use crate::helper::setup_test_execution;
    use crate::immutable::serving::Serving;
    use crate::immutable::serving::remote_copy;
    use crate::immutable::serving::serving_remote;
    use crate::paged_remote::Anchor;
    use crate::paged_remote::PagedRemote;
    use crate::paged_remote::above_unverified;
    use crate::paged_remote::branched_from_cached_segment;
    use crate::paged_remote::client_on;
    use crate::paged_remote::client_on_storage;
    use crate::paged_remote::client_stores;
    use crate::paged_remote::off_the_line;
    use crate::paged_remote::remote_revision;
    use crate::paged_remote::stored_locally;

    /// A batch caches the states the remote's page carries in the local immutable store, recorded
    /// as held by the remote, in a context that cannot write the mutable store: those of the
    /// revisions on the line, and those the page lists above the revision asked for.
    #[tokio::test]
    async fn a_batch_without_a_write_token_caches_the_listed_states_locally() {
        LORE_CONTEXT
            .scope(setup_test_execution(), async {
                let branched = branched_from_cached_segment().await;
                assert!(branched.client.try_write_token().is_none());
                let line = &branched.remote_line;
                let before = stored_locally(&branched.client, line).await;

                let history = batch_load_history(branched.client.clone(), branched.local)
                    .await
                    .expect("the page lists the line with its states");

                assert_eq!(
                    history,
                    vec![
                        (4, branched.local),
                        (3, line[2]),
                        (2, line[1]),
                        (1, line[0])
                    ]
                );
                assert_eq!(before, [false; 6]);
                assert_eq!(stored_locally(&branched.client, line).await, [true; 6]);
                for &listed in line {
                    let address = Address::zero_context_hash(listed);
                    assert!(is_recorded_durable(&branched.client, address).await);
                }
            })
            .await;
    }

    /// A page item's number is the server's claim, and the state it carries is the revision's own,
    /// so a batch numbers a listed revision from its state: here 3, where the item claims 9.
    #[tokio::test]
    async fn a_batch_numbers_a_listed_revision_from_its_state() {
        LORE_CONTEXT
            .scope(setup_test_execution(), async {
                let below = remote_revision(3, Hash::default(), Hash::from([0xA0; 32])).await;
                let stores = client_stores().await;
                let local = write_line(&stores.writer, below.signature, 4, 1).await[0];
                let remote = PagedRemote::new(BranchId::from([7; 16]), local)
                    .holding([&below])
                    .page(
                        Anchor::Signature(below.signature),
                        vec![(9, below.signature)],
                        Hash::default(),
                    );
                let client = client_on(&stores, Arc::new(remote));

                let history = batch_load_history(client, local)
                    .await
                    .expect("the page lists the line with its states");

                assert_eq!(history, vec![(4, local), (3, below.signature)]);
            })
            .await;
    }

    /// A batch caches the metadata of the revisions the remote's page lists on the line in the
    /// local immutable store, in a context that cannot write the mutable store.
    #[tokio::test]
    async fn a_batch_without_a_write_token_caches_the_listed_metadata_locally() {
        LORE_CONTEXT
            .scope(setup_test_execution(), async {
                let (source, stored, _) =
                    remote_copy(b"the metadata of a revision only the remote holds", 0, 0).await;
                let metadata = Address::zero_context_hash(stored.hash);
                let below = remote_revision(3, Hash::default(), metadata.hash).await;
                let stores = client_stores().await;
                let local = write_line(&stores.writer, below.signature, 4, 1).await[0];
                let remote = PagedRemote::new(BranchId::from([7; 16]), local)
                    .holding([&below])
                    .listing_metadata(below.signature, metadata.hash)
                    .page(
                        Anchor::Signature(below.signature),
                        vec![(3, below.signature)],
                        Hash::default(),
                    );
                let storage = serving_remote(&source, Serving::default());
                let client = client_on_storage(&stores, Arc::new(remote), vec![storage]);
                assert!(client.try_write_token().is_none());
                let before = is_stored_local(client.clone(), metadata).await;

                batch_load_history(client.clone(), local)
                    .await
                    .expect("the page lists the line with its states");

                assert!(!before);
                assert!(is_stored_local(client, metadata).await);
            })
            .await;
    }

    /// A page that lists a revision on the line without its own state fails the batch, whether
    /// the state is missing, cut short, or another revision's, and whether the revision is the one
    /// asked for or one below it.
    #[tokio::test]
    async fn a_page_listing_a_revision_without_its_own_state_fails_the_batch() {
        LORE_CONTEXT
            .scope(setup_test_execution(), async {
                for case in above_unverified(Hash::default()).await {
                    let history = batch_load_history(case.client, case.local).await;

                    assert!(
                        history.as_ref().is_err_and(|error| error.is_internal()),
                        "{} state for {}: {history:?}",
                        case.kind,
                        case.position
                    );
                }
            })
            .await;
    }

    /// A page that does not continue the line from the revision asked for fails the batch: one
    /// listing a revision whose state is not the first parent the revision above it names, one
    /// whose cursor is not its last revision's first parent, and one without the revision asked
    /// for. Each revision it lists carries its own state, numbered in order.
    #[tokio::test]
    async fn a_page_that_does_not_continue_the_line_fails_the_batch() {
        LORE_CONTEXT
            .scope(setup_test_execution(), async {
                let deeper = remote_revision(2, Hash::default(), Hash::from([0xA0; 32])).await;
                let below = remote_revision(3, deeper.signature, Hash::from([0xA0; 32])).await;
                let stray = remote_revision(2, Hash::default(), Hash::from([0xB0; 32])).await;
                for (kind, items, older) in
                    off_the_line((3, below.signature), deeper.signature, stray.signature)
                {
                    let stores = client_stores().await;
                    let local = write_line(&stores.writer, below.signature, 4, 1).await[0];
                    let remote = PagedRemote::new(BranchId::from([7; 16]), local)
                        .holding([&below, &deeper, &stray])
                        .page(Anchor::Signature(below.signature), items, older);
                    let client = client_on(&stores, Arc::new(remote));

                    let history = batch_load_history(client, local).await;

                    assert!(
                        history.as_ref().is_err_and(|error| error.is_internal()),
                        "{kind}: {history:?}"
                    );
                }
            })
            .await;
    }

    /// A batch stops its walk of the local store at a blob that is not a revision state, as at a
    /// state the store lacks, whether the start or a parent names it, rather than listing it with
    /// the number its bytes give. With no remote to list the line from there, the batch holds the
    /// revisions the walk read above it.
    #[tokio::test]
    async fn a_batch_stops_at_a_blob_that_is_not_a_state() {
        LORE_CONTEXT
            .scope(setup_test_execution(), async {
                let stores = client_stores().await;
                let not_a_state = write_not_a_state(&stores.writer).await;
                let start = write_line(&stores.writer, not_a_state, 2, 1).await[0];

                for (named_by, revision, read) in [
                    ("the start", not_a_state, vec![]),
                    ("a parent", start, vec![(2, start)]),
                ] {
                    let history = batch_load_history(stores.writer.clone(), revision)
                        .await
                        .expect("a batch without a remote to list the line from there succeeds");

                    assert_eq!(history, read, "named by {named_by}");
                }
            })
            .await;
    }

    /// A batch whose walk of the local store stops at a revision the store lacks, with no remote to
    /// list the line from there, holds the revisions the walk read, whether the context has no
    /// remote or one whose list of the line is not found.
    #[tokio::test]
    async fn a_batch_without_a_remote_to_list_the_line_holds_the_local_revisions() {
        LORE_CONTEXT
            .scope(setup_test_execution(), async {
                let stores = client_stores().await;
                let line = write_line(&stores.writer, Hash::from([9; 32]), 2, 3).await;
                let unlisted = Arc::new(PagedRemote::new(BranchId::from([7; 16]), line[2]));

                for (remote, client, lists) in [
                    ("none", stores.writer.clone(), 0),
                    ("not listing", client_on(&stores, unlisted.clone()), 1),
                ] {
                    let history = batch_load_history(client, line[2])
                        .await
                        .expect("a batch without a remote to list the line from there succeeds");

                    assert_eq!(
                        (history, unlisted.lists()),
                        (vec![(4, line[2]), (3, line[1]), (2, line[0])], lists),
                        "remote: {remote}"
                    );
                }
            })
            .await;
    }
}

mod revision_by_number_local {
    use bytes::Bytes;
    use lore_base::error::Disconnected;
    use lore_base::error::Oversized;
    use lore_base::runtime::LORE_CONTEXT;
    use lore_base::types::Context;
    use lore_base::types::Hash;
    use lore_revision::find::NumberWalk;
    use lore_revision::find::revision_by_number_local;
    use lore_revision::lore::RepositoryId;
    use lore_storage::WriteOptions;

    use crate::branch::write_branch_revision;
    use crate::branch::write_line;
    use crate::branch::write_not_a_state;
    use crate::helper::setup_test_execution;
    use crate::paged_remote::Reads;
    use crate::paged_remote::counted_client_stores;
    use crate::repository::test_helpers::built_context;
    use crate::repository::test_helpers::caused_by;
    use crate::repository::test_helpers::counted_endpoint;

    /// The reads of a walk of `steps` states: one payload read each, and no query.
    fn reads(steps: usize) -> Reads {
        Reads {
            payloads: steps,
            queries: 0,
        }
    }

    /// A walk finds each number on the line, the start's and the first revision's included,
    /// reading one state per revision it walks.
    #[tokio::test]
    async fn number_walk_finds_the_numbered_revision() {
        LORE_CONTEXT
            .scope(setup_test_execution(), async {
                let (stores, counting) = counted_client_stores().await;
                let line = write_line(&stores.writer, Hash::default(), 1, 3).await;
                counting.take_reads();

                for (index, &revision) in line.iter().enumerate() {
                    let number = index as u64 + 1;

                    let walk = revision_by_number_local(&stores.writer, line[2], number)
                        .await
                        .expect("the store holds every state on the line");

                    assert_eq!(
                        walk,
                        NumberWalk::Found {
                            revision,
                            metadata: Hash::default()
                        },
                        "number {number}"
                    );
                    assert_eq!(counting.take_reads(), reads(3 - index), "number {number}");
                }
            })
            .await;
    }

    /// A walk reports the metadata hash the found revision's state records, read in the step that
    /// finds it, whether that is the start or a revision the walk reaches below it.
    #[tokio::test]
    async fn number_walk_reports_the_found_revisions_metadata() {
        LORE_CONTEXT
            .scope(setup_test_execution(), async {
                let (stores, counting) = counted_client_stores().await;
                let first = write_branch_revision(&stores.writer, Hash::default(), 1, 6).await;
                let second = write_branch_revision(&stores.writer, first, 2, 7).await;
                counting.take_reads();

                for (number, revision, metadata, steps) in [
                    (2, second, Hash::from([7; 32]), 1),
                    (1, first, Hash::from([6; 32]), 2),
                ] {
                    let walk = revision_by_number_local(&stores.writer, second, number)
                        .await
                        .expect("the store holds every state on the line");

                    assert_eq!(
                        walk,
                        NumberWalk::Found { revision, metadata },
                        "number {number}"
                    );
                    assert_eq!(counting.take_reads(), reads(steps), "number {number}");
                }
            })
            .await;
    }

    /// A walk that reaches a revision numbered below the target stops there, without reading its
    /// parent, here one the store lacks.
    #[tokio::test]
    async fn number_walk_stops_below_the_target() {
        LORE_CONTEXT
            .scope(setup_test_execution(), async {
                let (stores, counting) = counted_client_stores().await;
                let below = write_line(&stores.writer, Hash::from([0xA0; 32]), 2, 1).await[0];
                let start = write_line(&stores.writer, below, 5, 1).await[0];
                counting.take_reads();

                let walk = revision_by_number_local(&stores.writer, start, 3)
                    .await
                    .expect("the walk reads only states the store holds");
                assert_eq!(walk, NumberWalk::Absent);
                assert_eq!(counting.take_reads(), reads(2));

                let walk = revision_by_number_local(&stores.writer, start, 6)
                    .await
                    .expect("the walk reads only the start");
                assert_eq!(walk, NumberWalk::Absent);
                assert_eq!(counting.take_reads(), reads(1));
            })
            .await;
    }

    /// A walk past the line's first revision, or from no revision, finds nothing.
    #[tokio::test]
    async fn number_walk_ends_at_the_first_revision() {
        LORE_CONTEXT
            .scope(setup_test_execution(), async {
                let (stores, counting) = counted_client_stores().await;
                let line = write_line(&stores.writer, Hash::default(), 2, 2).await;
                counting.take_reads();

                let walk = revision_by_number_local(&stores.writer, line[1], 1)
                    .await
                    .expect("the store holds every state on the line");
                assert_eq!(walk, NumberWalk::Absent);
                assert_eq!(counting.take_reads(), reads(2));

                let walk = revision_by_number_local(&stores.writer, Hash::default(), 1)
                    .await
                    .expect("a walk from no revision reads nothing");
                assert_eq!(walk, NumberWalk::Absent);
                assert_eq!(counting.take_reads(), reads(0));
            })
            .await;
    }

    /// A walk that reaches a revision whose state the store lacks reports that revision, whether
    /// it is a parent or the start.
    #[tokio::test]
    async fn number_walk_reports_a_missing_parent() {
        LORE_CONTEXT
            .scope(setup_test_execution(), async {
                let (stores, _counting) = counted_client_stores().await;
                let missing = Hash::from([0xA0; 32]);
                let start = write_line(&stores.writer, missing, 2, 1).await[0];

                let walk = revision_by_number_local(&stores.writer, start, 1)
                    .await
                    .expect("a state the store lacks is not a failed read");
                assert_eq!(walk, NumberWalk::Missing(missing));

                let walk = revision_by_number_local(&stores.writer, missing, 1)
                    .await
                    .expect("a state the store lacks is not a failed read");
                assert_eq!(walk, NumberWalk::Missing(missing));
            })
            .await;
    }

    /// A read that fails other than for a state the store lacks fails the walk: here the start
    /// names content too large to be a state.
    #[tokio::test]
    async fn number_walk_fails_on_a_read_that_is_not_a_miss() {
        LORE_CONTEXT
            .scope(setup_test_execution(), async {
                let (stores, _counting) = counted_client_stores().await;
                let oversized = lore_revision::immutable::write(
                    stores.writer.clone(),
                    Context::default(),
                    Bytes::from(vec![7u8; 400]),
                    WriteOptions::default(),
                )
                .await
                .expect("writes the content");

                let walk = revision_by_number_local(&stores.writer, oversized.hash, 1).await;

                let error = walk.expect_err("content too large to be a state fails the walk");
                assert!(caused_by::<Oversized>(&error), "{error:?}");
            })
            .await;
    }

    /// A walk that reaches a blob that is not a revision state fails with an internal error,
    /// whether the start or a parent names it, rather than reading the blob as a number and a
    /// parent.
    #[tokio::test]
    async fn number_walk_fails_on_a_blob_that_is_not_a_state() {
        LORE_CONTEXT
            .scope(setup_test_execution(), async {
                let (stores, _counting) = counted_client_stores().await;
                let not_a_state = write_not_a_state(&stores.writer).await;
                let start = write_line(&stores.writer, not_a_state, 2, 1).await[0];

                for (named_by, revision) in [("the start", not_a_state), ("a parent", start)] {
                    let walk = revision_by_number_local(&stores.writer, revision, 1).await;

                    assert!(
                        walk.as_ref().is_err_and(|error| error.is_internal()),
                        "named by {named_by}: {walk:?}"
                    );
                }
            })
            .await;
    }

    /// A failed store read fails the walk with the store's error on a strict-local context, and is
    /// a state the store lacks on any other.
    #[tokio::test]
    async fn number_walk_fails_on_a_failed_read_where_reads_are_strict() {
        LORE_CONTEXT
            .scope(setup_test_execution(), async {
                let (stores, counting) = counted_client_stores().await;
                let start = write_line(&stores.writer, Hash::default(), 1, 1).await[0];
                let strict_reader = stores.strict_reader();
                let probing_reader = stores.probing_reader();
                counting.fail_reads();

                let strict = revision_by_number_local(&strict_reader, start, 1).await;
                let lenient = revision_by_number_local(&probing_reader, start, 1).await;

                let error = strict.expect_err("a strict-local context fails a failed read");
                assert!(caused_by::<Disconnected>(&error), "{error:?}");
                assert_eq!(
                    lenient.expect("a failed read is a miss where reads are not strict"),
                    NumberWalk::Missing(start)
                );
            })
            .await;
    }

    /// A walk on a context whose remote is in reach asks it for nothing: a state the local store
    /// lacks is `Missing`, and no session is started.
    #[tokio::test]
    async fn number_walk_leaves_the_remote_off() {
        LORE_CONTEXT
            .scope(setup_test_execution(), async {
                let (endpoint, connection) = counted_endpoint(RepositoryId::default()).await;
                let context = built_context(|context| context.with_remote_endpoint(endpoint)).await;
                assert!(!context.is_offline());
                let missing = Hash::from([0xA0; 32]);

                let walk = revision_by_number_local(&context, missing, 1).await;

                assert_eq!(connection.storage_session_starts(), 0);
                assert_eq!(
                    walk.expect("a state the store lacks is not a failed read"),
                    NumberWalk::Missing(missing)
                );
            })
            .await;
    }

    /// A walk checks for a cancel of the call at each step, before its read, so a cancel at that
    /// check ends the walk as cancelled.
    #[tokio::test]
    async fn number_walk_checks_for_a_cancel_at_each_step() {
        use lore_base::cancellation::test_util;
        use lore_revision::find::FindError;

        let stores = LORE_CONTEXT
            .scope(setup_test_execution(), crate::paged_remote::client_stores())
            .await;
        let line = LORE_CONTEXT
            .scope(
                setup_test_execution(),
                write_line(&stores.writer, Hash::default(), 1, 3),
            )
            .await;
        let in_the_walk = |site: &&'static std::panic::Location<'static>| {
            std::path::Path::new(site.file()).ends_with(std::path::Path::new("src").join("find.rs"))
        };

        let call = lore_revision::runtime::Cancellation::new();
        let counting = test_util::start_sweep(&call, 0);
        let walk = LORE_CONTEXT
            .scope(
                crate::helper::cancellable_test_execution(call.clone()),
                revision_by_number_local(&stores.writer, line[2], 1),
            )
            .await;
        test_util::end_sweep(&counting);
        let sites: Vec<_> = counting.sites().into_iter().filter(in_the_walk).collect();
        assert!(
            matches!(walk, Ok(NumberWalk::Found { revision, .. }) if revision == line[0]),
            "{walk:?}"
        );
        assert_eq!(sites.len(), 3, "{:?}", counting.sites());

        let call = lore_revision::runtime::Cancellation::new();
        let stopping = test_util::start_sweep_at(&call, sites[0]);
        let walk = LORE_CONTEXT
            .scope(
                crate::helper::cancellable_test_execution(call.clone()),
                revision_by_number_local(&stores.writer, line[2], 1),
            )
            .await;
        test_util::end_sweep(&stopping);
        assert!(matches!(walk, Err(FindError::Cancelled(_))), "{walk:?}");
    }
}

mod listed_revision {
    use bytes::Bytes;
    use lore_base::runtime::LORE_CONTEXT;
    use lore_base::types::Hash;
    use lore_revision::find::LineRevision;
    use lore_revision::find::listed_revision;
    use lore_transport::RevisionItem;

    use crate::helper::setup_test_execution;
    use crate::paged_remote::remote_revision;

    /// A remote page's item for a revision, labelled `number`, carrying `state`.
    fn item(number: u64, signature: Hash, state: Bytes) -> RevisionItem {
        RevisionItem {
            number,
            signature,
            metadata: Hash::from([5; 32]),
            state,
        }
    }

    /// A remote page yields the revision whose own state has the number asked for, wherever the
    /// page holds it, with the metadata its state records rather than the item's, and none where
    /// no item is labelled the number. An item labelled the number whose state has another number,
    /// or isn't its revision's own though it has that number, fails as internal.
    #[tokio::test]
    async fn a_remote_page_yields_the_revision_its_state_numbers() {
        LORE_CONTEXT
            .scope(setup_test_execution(), async {
                let metadata = Hash::from([9; 32]);
                let first = remote_revision(1, Hash::default(), metadata).await;
                let second = remote_revision(2, first.signature, metadata).await;
                let third = remote_revision(3, second.signature, metadata).await;
                let elsewhere = remote_revision(2, Hash::from([0xB0; 32]), metadata).await;

                let page = [
                    item(3, third.signature, third.state.clone()),
                    item(2, second.signature, second.state.clone()),
                    item(1, first.signature, first.state.clone()),
                ];
                assert_eq!(
                    listed_revision(&page, 2).expect("the page holds number 2"),
                    Some(LineRevision {
                        revision: second.signature,
                        number: 2,
                        parent: first.signature,
                        metadata,
                    })
                );
                assert_eq!(
                    listed_revision(&page, 4).expect("no item is labelled 4"),
                    None
                );
                let mislabelled = [item(2, third.signature, third.state.clone())];
                let not_its_own = [item(2, second.signature, elsewhere.state)];
                for (named, page) in [("mislabelled", mislabelled), ("not its own", not_its_own)] {
                    let listed = listed_revision(&page, 2);

                    assert!(
                        listed.as_ref().is_err_and(|err| err.is_internal()),
                        "{named}: {listed:?}"
                    );
                }
            })
            .await;
    }
}

mod verified_state {
    use bytes::Bytes;
    use lore_base::types::Hash;
    use lore_revision::find::verified_state;
    use lore_revision::state::StateData;
    use lore_transport::RevisionItem;

    /// A page item whose bytes hash to its signature but lack the state magic carries no state of
    /// its own, as a read of the same blob as a state finds none.
    #[test]
    fn an_item_whose_state_lacks_the_magic_has_no_verified_state() {
        let state = Bytes::from(vec![0u8; size_of::<StateData>()]);
        let item = RevisionItem {
            number: 0,
            signature: Hash::hash_buffer(&state),
            metadata: Hash::default(),
            state,
        };

        assert!(verified_state(&item).is_none());
    }
}

mod revision_state {
    use lore_base::runtime::LORE_CONTEXT;
    use lore_base::types::Hash;
    use lore_revision::find::StateMiss;
    use lore_revision::find::revision_state;
    use lore_revision::immutable::read_options_from_repository;

    use crate::branch::write_line;
    use crate::branch::write_not_a_state;
    use crate::helper::setup_test_execution;
    use crate::paged_remote::Reads;
    use crate::paged_remote::counted_client_stores;

    /// A read of a revision's state tells its three answers apart: the state, a hash the store
    /// lacks, and a blob that is not a revision state. A zero revision is missing, and reads
    /// nothing.
    #[tokio::test]
    async fn a_state_read_tells_a_missing_state_from_a_blob_that_is_not_one() {
        LORE_CONTEXT
            .scope(setup_test_execution(), async {
                let (stores, counting) = counted_client_stores().await;
                let revision = write_line(&stores.writer, Hash::default(), 3, 1).await[0];
                let not_a_state = write_not_a_state(&stores.writer).await;
                let options = read_options_from_repository(&stores.writer);

                let state = revision_state(&stores.writer, revision, options)
                    .await
                    .expect("the read succeeds")
                    .expect("the store holds the state");
                assert_eq!(state.revision_number, 3);
                for (named, hash, miss) in [
                    (
                        "a hash the store lacks",
                        Hash::from([0xA0; 32]),
                        StateMiss::Missing,
                    ),
                    (
                        "a blob that is not a state",
                        not_a_state,
                        StateMiss::NotAState,
                    ),
                ] {
                    let read = revision_state(&stores.writer, hash, options)
                        .await
                        .expect("a miss is not a failed read");
                    assert_eq!(read.err(), Some(miss), "{named}");
                }
                counting.take_reads();

                let zero = revision_state(&stores.writer, Hash::default(), options)
                    .await
                    .expect("the read succeeds");

                assert_eq!(zero.err(), Some(StateMiss::Missing));
                assert_eq!(
                    counting.take_reads(),
                    Reads {
                        payloads: 0,
                        queries: 0
                    }
                );
            })
            .await;
    }
}

mod line_pager {
    use std::sync::Arc;
    use std::time::Duration;

    use lore_base::env::AUTH_PATH_VAR;
    use lore_base::env::CallEnvironment;
    use lore_base::lore_spawn;
    use lore_base::runtime::LORE_CONTEXT;
    use lore_base::runtime::Outstanding;
    use lore_base::runtime::outside_call;
    use lore_base::types::BranchId;
    use lore_base::types::Hash;
    use lore_revision::find::LINES_AHEAD;
    use lore_revision::find::PAGES_AHEAD;
    use lore_revision::find::PageCache;
    use lore_revision::find::WithMetadata;
    use lore_revision::find::lines_ahead;
    use lore_revision::interface::ExecutionContext;
    use lore_revision::interface::WorkContext;
    use lore_revision::metadata::Metadata;
    use lore_revision::repository::RepositoryContext;
    use lore_revision::runtime::execution_context;
    use lore_revision::state::State;
    use lore_transport::test_util::revision_server::Reply;
    use lore_transport::test_util::revision_server::ScriptedRevisionServer;
    use tokio::sync::Semaphore;

    use crate::branch::null_repository;
    use crate::branch::write_line;
    use crate::helper::cancellable_test_execution;
    use crate::helper::setup_test_execution;
    use crate::paged_remote::Anchor;
    use crate::paged_remote::ClientStores;
    use crate::paged_remote::PagedRemote;
    use crate::paged_remote::RemoteRevision;
    use crate::paged_remote::ServedLine;
    use crate::paged_remote::anchors;
    use crate::paged_remote::branch_metadata;
    use crate::paged_remote::client_on;
    use crate::paged_remote::client_on_revision;
    use crate::paged_remote::client_stores;
    use crate::paged_remote::counted_client_stores;
    use crate::paged_remote::paging_remote;
    use crate::paged_remote::remote_line;
    use crate::paged_remote::remote_revision;
    use crate::paged_remote::remote_revision_in;
    use crate::paged_remote::signature_of;
    use crate::paged_remote::span;
    use crate::paged_remote::stored_locally;
    use crate::paged_remote::thousand_pages;
    use crate::paged_remote::without_its_own_state;

    /// The pager of the walks these tests read, caching states alone.
    type LinePager = lore_revision::find::LinePager;

    /// The branch of the remote's line.
    fn branch() -> BranchId {
        BranchId::from([7; 16])
    }

    /// Walks the line from `revision` back through first parents as a walk of a search does,
    /// asking `pager` for each revision before reading it, down to the first revision numbered
    /// `floor` or lower. Answers the numbers of the revisions read, newest first, up to the first
    /// that could not be read.
    async fn walk(
        pager: &mut LinePager,
        client: &Arc<RepositoryContext>,
        revision: Hash,
        floor: u64,
    ) -> Vec<u64> {
        walk_until(pager, client, revision, floor, floor).await
    }

    /// [`walk`], ending at the first revision numbered `until` or lower.
    async fn walk_until(
        pager: &mut LinePager,
        client: &Arc<RepositoryContext>,
        mut revision: Hash,
        floor: u64,
        until: u64,
    ) -> Vec<u64> {
        let mut numbers = Vec::new();
        while !revision.is_zero() {
            if pager.paging() {
                let below = numbers.last().copied().unwrap_or(u64::MAX);
                pager
                    .page_in(revision, below, floor)
                    .await
                    .expect("no cancel ends a listing");
            }
            let Ok(state) = State::deserialize(client.clone(), revision).await else {
                break;
            };
            numbers.push(state.revision_number());
            if state.revision_number() <= until {
                break;
            }
            revision = state.parent_self();
        }
        numbers
    }

    fn permits() -> Arc<Semaphore> {
        Arc::new(Semaphore::new(1))
    }

    /// Has `pager` read the walk's first two pages of `line` by hash signature, so that it
    /// requests the pages ahead from revision numbers 800 down to 500.
    async fn request_pages_ahead<C: PageCache>(
        pager: &mut lore_revision::find::LinePager<C>,
        line: &[RemoteRevision],
    ) {
        pager
            .page_in(line[999].signature, u64::MAX, 0)
            .await
            .expect("no cancel ends a listing");
        pager
            .page_in(line[899].signature, 901, 0)
            .await
            .expect("no cancel ends a listing");
    }

    /// Waits for `wait` and answers its output, failing the test where it does not end within ten
    /// seconds.
    async fn within_limit<T>(wait: impl Future<Output = T>) -> T {
        tokio::time::timeout(Duration::from_secs(10), wait)
            .await
            .expect("the wait ends within its limit")
    }

    /// A client call that counts the tasks spawned under it, and that count.
    fn call_counting_its_tasks() -> (Arc<ExecutionContext>, Arc<Outstanding>) {
        let execution = Arc::new(ExecutionContext::new_client(
            Default::default(),
            lore_revision::relay::EventDispatcher::new(None),
        ));
        let tasks = execution
            .dispatcher
            .tasks()
            .expect("the call counts its tasks")
            .clone();
        (execution, tasks)
    }

    /// Whether the local store of `client` holds the state of each of `revisions` within `limit`,
    /// checked each millisecond.
    async fn stored_within(
        client: &Arc<RepositoryContext>,
        revisions: &[Hash],
        limit: Duration,
    ) -> bool {
        tokio::time::timeout(limit, async {
            while stored_locally(client, revisions).await.contains(&false) {
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
        })
        .await
        .is_ok()
    }

    /// A walk down a long line reads its first two pages by hash signature, and every page below
    /// them by revision number on the branch of the line, requested ahead of it.
    #[tokio::test]
    async fn a_long_line_is_read_ahead_by_number() {
        LORE_CONTEXT
            .scope(setup_test_execution(), async {
                let stores = client_stores().await;
                let line = remote_line(1000, branch_metadata(&stores, branch()).await).await;
                let remote = Arc::new(paging_remote(branch(), &line));
                let client = client_on(&stores, remote.clone());
                let mut pager = LinePager::new(client.clone(), permits());

                let walked = walk(&mut pager, &client, line[999].signature, 0).await;
                pager.finish().await;

                assert_eq!(walked, (1..=1000).rev().collect::<Vec<u64>>());
                assert_eq!(
                    anchors(&remote),
                    (
                        vec![signature_of(&line, 1000), signature_of(&line, 900)],
                        vec![800, 700, 600, 500, 400, 300, 200, 100],
                    )
                );
            })
            .await;
    }

    /// A remote holding `line` of a thousand revisions whose first two pages, listed by hash
    /// signature, end off its page boundaries, at revision number 812. By revision number, it
    /// lists the whole page of a hundred revisions that holds revision number 811, and each page
    /// below from its top.
    fn unaligned_paging_remote(line: &[RemoteRevision]) -> PagedRemote {
        let mut remote = PagedRemote::new(branch(), line[999].signature)
            .holding(line)
            .page(
                signature_of(line, 1000),
                span(line, 1000, 912),
                Hash::default(),
            )
            .page(
                signature_of(line, 911),
                span(line, 911, 812),
                Hash::default(),
            )
            .page(Anchor::Number(811), span(line, 900, 801), Hash::default());
        for top in (100..=800).rev().step_by(100) {
            remote = remote.page(
                Anchor::Number(top),
                span(line, top, top - 99),
                Hash::default(),
            );
        }
        remote
    }

    /// Where the walk's own pages end off a page boundary of the remote, the first page ahead,
    /// which the remote lists from the top of its page, is cached from the number below them, and
    /// those after it are requested at the tops of the pages below, so the pages leave no gap.
    #[tokio::test]
    async fn pages_ahead_follow_the_remote_page_boundaries() {
        LORE_CONTEXT
            .scope(setup_test_execution(), async {
                let stores = client_stores().await;
                let line = remote_line(1000, branch_metadata(&stores, branch()).await).await;
                let remote = Arc::new(unaligned_paging_remote(&line));
                let client = client_on(&stores, remote.clone());
                let mut pager = LinePager::new(client.clone(), permits());

                let walked = walk(&mut pager, &client, line[999].signature, 0).await;
                pager.finish().await;

                assert_eq!(walked, (1..=1000).rev().collect::<Vec<u64>>());
                assert_eq!(
                    anchors(&remote),
                    (
                        vec![signature_of(&line, 1000), signature_of(&line, 911)],
                        vec![811, 800, 700, 600, 500, 400, 300, 200, 100],
                    )
                );
            })
            .await;
    }

    /// The first page ahead, requested off a page boundary of the remote, is retired once the walk
    /// reads below the lowest revision number of the remote's page that holds it, and the next
    /// page is requested then. The walk reads on once the pages have landed, as a walk that waited
    /// for the first would take it from the pages itself.
    #[tokio::test]
    async fn a_page_ahead_off_a_page_boundary_is_retired_below_its_page() {
        LORE_CONTEXT
            .scope(setup_test_execution(), async {
                let stores = client_stores().await;
                let line = remote_line(1000, branch_metadata(&stores, branch()).await).await;
                let remote = Arc::new(unaligned_paging_remote(&line));
                let client = client_on(&stores, remote.clone());
                let mut pager = LinePager::new(client.clone(), permits());

                walk_until(&mut pager, &client, line[999].signature, 0, 812).await;
                let bottoms = [800, 700, 600, 500].map(|index| line[index].signature);
                assert!(
                    stored_within(&client, &bottoms, Duration::from_secs(5)).await,
                    "the pages requested ahead land"
                );
                let walked = walk_until(&mut pager, &client, line[810].signature, 0, 790).await;
                for _ in 0..16 {
                    tokio::task::yield_now().await;
                }

                assert_eq!(walked.last(), Some(&790));
                assert_eq!(anchors(&remote).1, [811, 800, 700, 600, 500]);
                pager.finish().await;
            })
            .await;
    }

    /// The numbers of the revisions of `line` that `signatures` anchor, newest first.
    fn numbers_of(line: &[RemoteRevision], signatures: &[Anchor]) -> Vec<u64> {
        let mut numbers: Vec<u64> = signatures
            .iter()
            .map(|anchor| {
                line.iter()
                    .position(|revision| Anchor::Signature(revision.signature) == *anchor)
                    .expect("an anchor of the line") as u64
                    + 1
            })
            .collect();
        numbers.sort_unstable_by(|a, b| b.cmp(a));
        numbers
    }

    /// A remote holding `line` of a thousand revisions that lists its first two pages whole by hash
    /// signature, and from each revision number below them a page that holds the revision so
    /// numbered among newer and older ones, and ends half way to the next page. The page below it
    /// is listed by its cursor where `cursors`, and by the revision number below its oldest
    /// revision where not, and holds that revision among newer ones.
    fn short_paging_remote(line: &[RemoteRevision], cursors: bool) -> PagedRemote {
        let mut remote = PagedRemote::new(branch(), line[999].signature)
            .holding(line)
            .page(
                signature_of(line, 1000),
                span(line, 1000, 901),
                Hash::default(),
            )
            .page(
                signature_of(line, 900),
                span(line, 900, 801),
                Hash::default(),
            );
        for top in (100..=800).rev().step_by(100) {
            let below = top - 50;
            let (cursor, anchor) = if cursors {
                (
                    line[below as usize - 1].signature,
                    signature_of(line, below),
                )
            } else {
                (Hash::default(), Anchor::Number(below))
            };
            remote = remote
                .page(Anchor::Number(top), span(line, top + 30, below + 1), cursor)
                .page(anchor, span(line, below + 30, top - 99), Hash::default());
        }
        remote
    }

    /// A page ahead that ends above the next page requested is followed by the page below it, by
    /// its cursor, so the pages leave no gap however the remote sizes and aligns its pages.
    #[tokio::test]
    async fn a_short_page_ahead_is_followed_by_its_cursor() {
        LORE_CONTEXT
            .scope(setup_test_execution(), async {
                let stores = client_stores().await;
                let line = remote_line(1000, branch_metadata(&stores, branch()).await).await;
                let remote = Arc::new(short_paging_remote(&line, true));
                let client = client_on(&stores, remote.clone());
                let mut pager = LinePager::new(client.clone(), permits());

                let walked = walk(&mut pager, &client, line[999].signature, 0).await;
                pager.finish().await;

                assert_eq!(walked, (1..=1000).rev().collect::<Vec<u64>>());
                let (signatures, numbers) = anchors(&remote);
                assert_eq!(
                    numbers_of(&line, &signatures),
                    [1000, 900, 750, 650, 550, 450, 350, 250, 150, 50]
                );
                assert_eq!(numbers, [800, 700, 600, 500, 400, 300, 200, 100]);
            })
            .await;
    }

    /// A short page ahead without a cursor to the page below it is followed by the page from the
    /// number below its oldest revision.
    #[tokio::test]
    async fn a_short_page_ahead_without_a_cursor_is_followed_by_number() {
        LORE_CONTEXT
            .scope(setup_test_execution(), async {
                let stores = client_stores().await;
                let line = remote_line(1000, branch_metadata(&stores, branch()).await).await;
                let remote = Arc::new(short_paging_remote(&line, false));
                let client = client_on(&stores, remote.clone());
                let mut pager = LinePager::new(client.clone(), permits());

                let walked = walk(&mut pager, &client, line[999].signature, 0).await;
                pager.finish().await;

                assert_eq!(walked, (1..=1000).rev().collect::<Vec<u64>>());
                assert_eq!(
                    anchors(&remote),
                    (
                        vec![signature_of(&line, 1000), signature_of(&line, 900)],
                        (1..=16).rev().map(|step| step * 50).collect::<Vec<u64>>(),
                    )
                );
            })
            .await;
    }

    /// A page ahead ends the line at a revision the remote lists out of order, and follows no
    /// cursor past it.
    #[tokio::test]
    async fn a_page_ahead_ends_at_a_revision_listed_out_of_order() {
        LORE_CONTEXT
            .scope(setup_test_execution(), async {
                let stores = client_stores().await;
                let line = remote_line(1000, branch_metadata(&stores, branch()).await).await;
                let mut out_of_order = span(&line, 750, 750);
                out_of_order.extend(span(&line, 760, 760));
                let mut remote = PagedRemote::new(branch(), line[999].signature)
                    .holding(&line)
                    .page(
                        signature_of(&line, 1000),
                        span(&line, 1000, 901),
                        Hash::default(),
                    )
                    .page(
                        signature_of(&line, 900),
                        span(&line, 900, 801),
                        Hash::default(),
                    )
                    .page(
                        Anchor::Number(800),
                        span(&line, 800, 751),
                        line[749].signature,
                    )
                    .page(signature_of(&line, 750), out_of_order, line[758].signature)
                    .page(
                        signature_of(&line, 759),
                        span(&line, 759, 701),
                        Hash::default(),
                    );
                for top in (100..=700).rev().step_by(100) {
                    remote = remote.page(
                        Anchor::Number(top),
                        span(&line, top, top - 99),
                        Hash::default(),
                    );
                }
                let remote = Arc::new(remote);
                let client = client_on(&stores, remote.clone());
                let mut pager = LinePager::new(client.clone(), permits());

                let walked = walk(&mut pager, &client, line[999].signature, 0).await;
                pager.finish().await;

                assert_eq!(
                    walked.last(),
                    Some(&750),
                    "the walk reads the line the page listed"
                );
                assert!(
                    !anchors(&remote).0.contains(&signature_of(&line, 759)),
                    "no cursor past the revision listed out of order is followed"
                );
            })
            .await;
    }

    /// A remote holding `line` of a thousand revisions and `stray`, a revision numbered 775 off
    /// it, which lists the line's pages of a hundred revisions: the first two by hash signature,
    /// and those below them by revision number, but the page at 800 as `page_800` gives its items
    /// and cursor. By hash signature, it also lists the page of `stray`, the page of revision 775
    /// as `page_775` gives its items, and each page below from its top.
    fn paging_remote_with_page_800(
        line: &[RemoteRevision],
        stray: &RemoteRevision,
        page_800: (Vec<(u64, Hash)>, Hash),
        page_775: Vec<(u64, Hash)>,
    ) -> PagedRemote {
        let mut remote = PagedRemote::new(branch(), line[999].signature)
            .holding(line)
            .holding([stray])
            .page(
                signature_of(line, 1000),
                span(line, 1000, 901),
                Hash::default(),
            )
            .page(
                signature_of(line, 900),
                span(line, 900, 801),
                Hash::default(),
            )
            .page(Anchor::Number(800), page_800.0, page_800.1)
            .page(
                Anchor::Signature(stray.signature),
                vec![(775, stray.signature)],
                Hash::default(),
            )
            .page(signature_of(line, 775), page_775, Hash::default());
        for top in (100..=700).rev().step_by(100) {
            remote = remote
                .page(
                    Anchor::Number(top),
                    span(line, top, top - 99),
                    Hash::default(),
                )
                .page(
                    signature_of(line, top),
                    span(line, top, top - 99),
                    Hash::default(),
                );
        }
        remote
    }

    /// A page ahead lists the line down to the first revision whose state is not the first parent
    /// the revision above it names, and caches no state from there, whether the page lists that
    /// revision or names it as its cursor. The walk reads the line below by hash signature, from
    /// the revision below the last the page listed.
    #[tokio::test]
    async fn a_page_ahead_ends_at_a_revision_off_the_line() {
        LORE_CONTEXT
            .scope(setup_test_execution(), async {
                for cursor in [false, true] {
                    let stores = client_stores().await;
                    let metadata = branch_metadata(&stores, branch()).await;
                    let line = remote_line(1000, metadata).await;
                    let stray = remote_revision(775, Hash::default(), metadata).await;
                    let page_800 = if cursor {
                        (span(&line, 800, 776), stray.signature)
                    } else {
                        let mut items = span(&line, 800, 776);
                        items.push((775, stray.signature));
                        items.extend(span(&line, 774, 701));
                        (items, Hash::default())
                    };
                    let remote = Arc::new(paging_remote_with_page_800(
                        &line,
                        &stray,
                        page_800,
                        span(&line, 775, 701),
                    ));
                    let client = client_on(&stores, remote.clone());
                    let mut pager = LinePager::new(client.clone(), permits());

                    let walked = walk(&mut pager, &client, line[999].signature, 0).await;
                    pager.finish().await;

                    assert_eq!(
                        walked,
                        (1..=1000).rev().collect::<Vec<u64>>(),
                        "cursor: {cursor}"
                    );
                    assert_eq!(
                        stored_locally(&client, &[stray.signature]).await,
                        [false],
                        "cursor: {cursor}"
                    );
                    let (signatures, _) = anchors(&remote);
                    assert!(
                        signatures.contains(&signature_of(&line, 775))
                            && !signatures.contains(&Anchor::Signature(stray.signature)),
                        "cursor: {cursor}: {signatures:?}"
                    );
                }
            })
            .await;
    }

    /// A page ahead read from a cursor lists nothing where it doesn't hold the revision the cursor
    /// names, and caches none of its states. Neither does the walk's own page of that revision, so
    /// the walk ends above it.
    #[tokio::test]
    async fn a_page_ahead_from_a_cursor_without_its_revision_lists_nothing() {
        LORE_CONTEXT
            .scope(setup_test_execution(), async {
                let stores = client_stores().await;
                let metadata = branch_metadata(&stores, branch()).await;
                let line = remote_line(1000, metadata).await;
                let stray = remote_revision(775, Hash::default(), metadata).await;
                let remote = Arc::new(paging_remote_with_page_800(
                    &line,
                    &stray,
                    (span(&line, 800, 776), line[774].signature),
                    span(&line, 774, 701),
                ));
                let client = client_on(&stores, remote.clone());
                let mut pager = LinePager::new(client.clone(), permits());

                let walked = walk(&mut pager, &client, line[999].signature, 0).await;
                pager.finish().await;

                assert_eq!(walked, (776..=1000).rev().collect::<Vec<u64>>());
                assert_eq!(
                    stored_locally(&client, &[line[773].signature, line[700].signature]).await,
                    [false, false]
                );
            })
            .await;
    }

    /// A walk's own page, read by hash signature, caches the line down to the first revision whose
    /// state is not the first parent the revision above it names, and no state from there. The
    /// walk reads the line below by hash signature.
    #[tokio::test]
    async fn a_page_of_the_walks_own_ends_at_a_revision_off_the_line() {
        LORE_CONTEXT
            .scope(setup_test_execution(), async {
                let stores = client_stores().await;
                let metadata = branch_metadata(&stores, branch()).await;
                let line = remote_line(5, metadata).await;
                let stray = remote_revision(3, Hash::default(), metadata).await;
                let mut items = span(&line, 5, 4);
                items.push((3, stray.signature));
                let remote = Arc::new(
                    PagedRemote::new(branch(), line[4].signature)
                        .holding(&line)
                        .holding([&stray])
                        .page(signature_of(&line, 5), items, Hash::default())
                        .page(signature_of(&line, 3), span(&line, 3, 1), Hash::default()),
                );
                let client = client_on(&stores, remote.clone());
                let mut pager = LinePager::new(client.clone(), permits());

                let walked = walk(&mut pager, &client, line[4].signature, 0).await;
                pager.finish().await;

                assert_eq!(walked, vec![5, 4, 3, 2, 1]);
                assert_eq!(stored_locally(&client, &[stray.signature]).await, [false]);
                assert_eq!(
                    anchors(&remote).0,
                    [signature_of(&line, 5), signature_of(&line, 3)]
                );
            })
            .await;
    }

    /// A page of the walk's own that lists a revision without its own state below the one asked
    /// for stores none of the page and stops the pager paging.
    #[tokio::test]
    async fn a_page_of_the_walks_own_listing_a_state_not_its_own_stores_nothing() {
        LORE_CONTEXT
            .scope(setup_test_execution(), async {
                let line = remote_line(5, Hash::default()).await;
                let other = remote_revision(4, Hash::default(), Hash::from([0xB0; 32])).await;
                for (kind, listed) in without_its_own_state(&line[3], &other) {
                    let stores = client_stores().await;
                    let held: Vec<RemoteRevision> = line
                        .iter()
                        .filter(|revision| revision.signature != line[3].signature)
                        .cloned()
                        .chain(listed)
                        .collect();
                    let remote = PagedRemote::new(branch(), line[4].signature)
                        .holding(&held)
                        .page(signature_of(&line, 5), span(&line, 5, 3), Hash::default());
                    let client = client_on(&stores, Arc::new(remote));
                    let mut pager = LinePager::new(client.clone(), permits());

                    pager
                        .page_in(line[4].signature, u64::MAX, 0)
                        .await
                        .expect("no cancel ends a listing");

                    assert!(!pager.paging(), "{kind}: the pager stops paging");
                    assert_eq!(
                        stored_locally(&client, &[line[4].signature]).await,
                        [false],
                        "{kind}: the page stores nothing"
                    );
                }
            })
            .await;
    }

    /// A remote that answers a revision number the line skips with the page holding the line's
    /// nearest revision below it, as Lore Server does, lists the line ahead from there: the walk
    /// reads no page by hash signature below its own two.
    #[tokio::test]
    async fn pages_ahead_list_the_line_from_a_page_answered_for_a_number_the_line_skips() {
        LORE_CONTEXT
            .scope(setup_test_execution(), async {
                let stores = client_stores().await;
                let line = skipping_line(branch_metadata(&stores, branch()).await, 640).await;
                let mut remote = PagedRemote::new(branch(), line[999].signature)
                    .holding(&line)
                    .page(
                        signature_of(&line, 1000),
                        span(&line, 1000, 901),
                        Hash::default(),
                    )
                    .page(
                        signature_of(&line, 900),
                        span(&line, 900, 805),
                        line[639].signature,
                    );
                for skipped in [804, 800, 700] {
                    remote = remote.page(
                        Anchor::Number(skipped),
                        span(&line, 640, 601),
                        line[599].signature,
                    );
                }
                for top in (100..=600).rev().step_by(100) {
                    remote = remote.page(
                        Anchor::Number(top),
                        span(&line, top, top - 99),
                        Hash::default(),
                    );
                }
                let remote = Arc::new(remote);
                let client = client_on(&stores, remote.clone());
                let mut pager = LinePager::new(client.clone(), permits());

                let walked = walk(&mut pager, &client, line[999].signature, 0).await;
                pager.finish().await;

                let line_numbers: Vec<u64> = (805..=1000).rev().chain((1..=640).rev()).collect();
                assert_eq!(walked, line_numbers);
                assert_eq!(
                    anchors(&remote).0,
                    [signature_of(&line, 1000), signature_of(&line, 900)]
                );
            })
            .await;
    }

    /// A page ahead that lists the line only part way down to the next page, as where the remote
    /// fails the request for the rest, leaves the walk to wait for every page requested and read
    /// its own page below the part listed. The pages go on below the last page requested: none is
    /// requested twice.
    #[tokio::test]
    async fn pages_ahead_go_on_below_a_page_that_lists_the_line_part_way() {
        LORE_CONTEXT
            .scope(setup_test_execution(), async {
                let stores = client_stores().await;
                let line = remote_line(1000, branch_metadata(&stores, branch()).await).await;
                let mut remote = PagedRemote::new(branch(), line[999].signature)
                    .holding(&line)
                    .page(
                        signature_of(&line, 1000),
                        span(&line, 1000, 901),
                        Hash::default(),
                    )
                    .page(
                        signature_of(&line, 900),
                        span(&line, 900, 801),
                        Hash::default(),
                    )
                    .page(Anchor::Number(700), span(&line, 700, 651), Hash::default())
                    .page(
                        signature_of(&line, 650),
                        span(&line, 650, 601),
                        Hash::default(),
                    );
                for top in [800, 600, 500, 400, 300, 200, 100] {
                    remote = remote.page(
                        Anchor::Number(top),
                        span(&line, top, top - 99),
                        Hash::default(),
                    );
                }
                let remote = Arc::new(remote);
                let client = client_on(&stores, remote.clone());
                let mut pager = LinePager::new(client.clone(), permits());

                let walked = walk(&mut pager, &client, line[999].signature, 0).await;
                pager.finish().await;

                assert_eq!(walked, (1..=1000).rev().collect::<Vec<u64>>());
                assert_eq!(
                    anchors(&remote),
                    (
                        vec![
                            signature_of(&line, 1000),
                            signature_of(&line, 900),
                            signature_of(&line, 650)
                        ],
                        vec![800, 700, 650, 600, 500, 400, 300, 200, 100],
                    )
                );
            })
            .await;
    }

    /// Where the last page requested ahead lists nothing, and the walk's own page read in its place
    /// ends above the bottom of that page's numbers, the pages go on below the walk's page: the
    /// rest of the numbers of the page that listed nothing is requested ahead, not read by hash
    /// signature.
    #[tokio::test]
    async fn the_rest_of_a_page_ahead_that_listed_nothing_is_requested_ahead() {
        LORE_CONTEXT
            .scope(setup_test_execution(), async {
                let stores = client_stores().await;
                let line = remote_line(1000, branch_metadata(&stores, branch()).await).await;
                let remote = Arc::new(
                    PagedRemote::new(branch(), line[999].signature)
                        .holding(&line)
                        .page(
                            signature_of(&line, 1000),
                            span(&line, 1000, 901),
                            Hash::default(),
                        )
                        .page(
                            signature_of(&line, 900),
                            span(&line, 900, 801),
                            Hash::default(),
                        )
                        .page(Anchor::Number(800), span(&line, 800, 701), Hash::default())
                        .page(Anchor::Number(700), span(&line, 700, 601), Hash::default())
                        .page(
                            signature_of(&line, 600),
                            span(&line, 600, 551),
                            Hash::default(),
                        )
                        .page(Anchor::Number(550), span(&line, 550, 501), Hash::default()),
                );
                let client = client_on(&stores, remote.clone());
                let mut pager = LinePager::new(client.clone(), permits());

                let walked = walk(&mut pager, &client, line[999].signature, 501).await;
                pager.finish().await;

                assert_eq!(walked.last(), Some(&501));
                assert_eq!(
                    anchors(&remote),
                    (
                        vec![
                            signature_of(&line, 1000),
                            signature_of(&line, 900),
                            signature_of(&line, 600)
                        ],
                        vec![800, 700, 600, 550],
                    )
                );
            })
            .await;
    }

    /// Where two pages of one window list the line only part way down to the next page, the walk
    /// reads its own page below each part listed, and each time the pages go on below the last
    /// page requested: none is requested twice, and the walk reads no other page of its own.
    #[tokio::test]
    async fn pages_ahead_go_on_below_two_pages_of_a_window_that_list_the_line_part_way() {
        LORE_CONTEXT
            .scope(setup_test_execution(), async {
                let stores = client_stores().await;
                let line = remote_line(1500, branch_metadata(&stores, branch()).await).await;
                let mut remote = PagedRemote::new(branch(), line[1499].signature)
                    .holding(&line)
                    .page(
                        signature_of(&line, 1500),
                        span(&line, 1500, 1401),
                        Hash::default(),
                    )
                    .page(
                        signature_of(&line, 1400),
                        span(&line, 1400, 1301),
                        Hash::default(),
                    )
                    .page(
                        Anchor::Number(1200),
                        span(&line, 1200, 1151),
                        Hash::default(),
                    )
                    .page(
                        Anchor::Number(1000),
                        span(&line, 1000, 951),
                        Hash::default(),
                    )
                    .page(
                        signature_of(&line, 1150),
                        span(&line, 1150, 1101),
                        Hash::default(),
                    )
                    .page(
                        signature_of(&line, 950),
                        span(&line, 950, 901),
                        Hash::default(),
                    );
                for top in [1300, 1100, 900, 800, 700, 600, 500, 400, 300, 200, 100] {
                    remote = remote.page(
                        Anchor::Number(top),
                        span(&line, top, top - 99),
                        Hash::default(),
                    );
                }
                let remote = Arc::new(remote);
                let client = client_on(&stores, remote.clone());
                let mut pager = LinePager::new(client.clone(), permits());

                let walked = walk(&mut pager, &client, line[1499].signature, 0).await;
                pager.finish().await;

                assert_eq!(walked, (1..=1500).rev().collect::<Vec<u64>>());
                let (signatures, numbers) = anchors(&remote);
                assert_eq!(numbers_of(&line, &signatures), [1500, 1400, 1150, 950]);
                assert_eq!(
                    numbers,
                    [
                        1300, 1200, 1150, 1100, 1000, 950, 900, 800, 700, 600, 500, 400, 300, 200,
                        100
                    ]
                );
            })
            .await;
    }

    /// The pages requested run ahead of where the walk reads, not of where the pages land: a walk
    /// that reads into the second page requested ahead has one more page requested than the first
    /// window, though every page lands at once.
    #[tokio::test]
    async fn pages_ahead_follow_the_walk() {
        LORE_CONTEXT
            .scope(setup_test_execution(), async {
                let stores = client_stores().await;
                let line = remote_line(1000, branch_metadata(&stores, branch()).await).await;
                let remote = Arc::new(paging_remote(branch(), &line));
                let client = client_on(&stores, remote.clone());
                let mut pager = LinePager::new(client.clone(), permits());

                let walked = walk_until(&mut pager, &client, line[999].signature, 0, 700).await;
                for _ in 0..16 {
                    tokio::task::yield_now().await;
                }

                assert_eq!(walked.last(), Some(&700));
                assert_eq!(anchors(&remote).1, [800, 700, 600, 500, 400]);
                pager.finish().await;
            })
            .await;
    }

    /// Pages are requested ahead down to the first that lists the floor, and each stores the line
    /// down to it, and none below.
    #[tokio::test]
    async fn pages_ahead_stop_at_the_floor() {
        LORE_CONTEXT
            .scope(setup_test_execution(), async {
                let stores = client_stores().await;
                let line = remote_line(1000, branch_metadata(&stores, branch()).await).await;
                let remote = Arc::new(paging_remote(branch(), &line));
                let client = client_on(&stores, remote.clone());
                let mut pager = LinePager::new(client.clone(), permits());

                let walked = walk(&mut pager, &client, line[999].signature, 450).await;
                pager.finish().await;

                assert_eq!(walked.last(), Some(&450));
                assert_eq!(anchors(&remote).1, [800, 700, 600, 500]);
                assert_eq!(
                    stored_locally(&client, &[line[449].signature, line[448].signature]).await,
                    [true, false]
                );
            })
            .await;
    }

    /// A walk that ends within its first two pages requests no page ahead, and takes no permit to.
    #[tokio::test]
    async fn a_short_walk_requests_no_pages_ahead() {
        LORE_CONTEXT
            .scope(setup_test_execution(), async {
                for floor in [950, 850, 801] {
                    let stores = client_stores().await;
                    let line = remote_line(1000, branch_metadata(&stores, branch()).await).await;
                    let remote = Arc::new(paging_remote(branch(), &line));
                    let client = client_on(&stores, remote.clone());
                    let lines_ahead = permits();
                    let mut pager = LinePager::new(client.clone(), lines_ahead.clone());

                    walk(&mut pager, &client, line[999].signature, floor).await;

                    assert_eq!(anchors(&remote).1, [] as [u64; 0], "floor {floor}");
                    assert_eq!(
                        lines_ahead.available_permits(),
                        1,
                        "floor {floor}: the pager took no permit"
                    );
                    pager.finish().await;
                }
            })
            .await;
    }

    /// A pager keeps at most [`PAGES_AHEAD`] pages requested ahead of its walk. Dropping it lets
    /// the requests of its pages run to their answers, and the pages store nothing after them. The
    /// search's permit is returned once the tasks of the pages end.
    #[tokio::test]
    async fn at_most_the_window_of_pages_is_requested_ahead() {
        LORE_CONTEXT
            .scope(setup_test_execution(), async {
                let stores = client_stores().await;
                let line = remote_line(1000, branch_metadata(&stores, branch()).await).await;
                let mut remote = paging_remote(branch(), &line);
                for number in (100..=800).step_by(100) {
                    remote = remote.stalling(Anchor::Number(number));
                }
                let remote = Arc::new(remote);
                let client = client_on(&stores, remote.clone());
                let lines_ahead = permits();
                let mut pager = LinePager::new(client.clone(), lines_ahead.clone());

                request_pages_ahead(&mut pager, &line).await;
                remote.unanswered(PAGES_AHEAD).await;
                tokio::task::yield_now().await;

                assert_eq!(anchors(&remote).1, [800, 700, 600, 500]);
                drop(pager);
                assert_eq!(
                    lines_ahead.available_permits(),
                    0,
                    "the tasks of the pages hold the permit"
                );
                remote.release_stalls();
                let ended = tokio::time::timeout(Duration::from_secs(5), remote.all_stalls_ended());
                assert!(
                    ended.await.is_ok(),
                    "the requests of the pages are answered"
                );
                let returned = tokio::time::timeout(Duration::from_secs(5), lines_ahead.acquire());
                assert!(
                    matches!(returned.await, Ok(Ok(_))),
                    "the permit is returned once the tasks of the pages end"
                );

                assert_eq!(remote.lists_abandoned(), 0, "no request is dropped");
                let pages = signatures(&line[400..800]);
                assert_eq!(stored_locally(&client, &pages).await, vec![false; 400]);
            })
            .await;
    }

    /// Finishing a pager ends its pages before it returns. A request a page has in flight runs to
    /// its answer, and the page sends no request and stores no state after it: here each page
    /// would go on to the page below it by its cursor.
    #[tokio::test]
    async fn finishing_a_pager_ends_its_pages() {
        LORE_CONTEXT
            .scope(setup_test_execution(), async {
                let stores = client_stores().await;
                let line = remote_line(1000, branch_metadata(&stores, branch()).await).await;
                let mut remote = short_paging_remote(&line, true);
                for number in (100..=800).step_by(100) {
                    remote = remote.stalling(Anchor::Number(number));
                }
                let remote = Arc::new(remote);
                let client = client_on(&stores, remote.clone());
                let lines_ahead = permits();
                let mut pager = LinePager::new(client.clone(), lines_ahead.clone());
                request_pages_ahead(&mut pager, &line).await;
                remote.unanswered(PAGES_AHEAD).await;

                tokio::join!(biased; pager.finish(), async { remote.release_stalls() });

                assert_eq!(remote.lists_unanswered(), 0);
                assert_eq!(remote.lists_abandoned(), 0, "no request is dropped");
                assert_eq!(
                    anchors(&remote),
                    (
                        vec![signature_of(&line, 1000), signature_of(&line, 900)],
                        vec![800, 700, 600, 500],
                    ),
                    "no page requests the page below it"
                );
                let pages = signatures(&line[450..800]);
                assert_eq!(stored_locally(&client, &pages).await, vec![false; 350]);
                assert_eq!(
                    lines_ahead.available_permits(),
                    1,
                    "the pager returns its permit"
                );
            })
            .await;
    }

    /// A walk's pager over the gRPC transport, whose remote, the server answered, answers each list
    /// by hash signature as `remote` does, and each list by revision number as `numbered` scripts
    /// it and then as `remote` does. The pager has read the walk's first two pages of `line`, so it
    /// has requested the pages ahead from revision numbers 800 down to 500. Answers the pager, its
    /// client and the server.
    async fn grpc_pager(
        stores: &ClientStores,
        line: &[RemoteRevision],
        remote: Arc<PagedRemote>,
        numbered: &[Reply],
        lines_ahead: Arc<Semaphore>,
    ) -> (
        LinePager,
        Arc<RepositoryContext>,
        Arc<ScriptedRevisionServer>,
    ) {
        let server = ScriptedRevisionServer::new(Default::default());
        server.answer_revision_listings_from(remote);
        server.script_numbered_revision_listings(numbered.iter().copied());
        let client = client_on_revision(stores, server.revision().await);
        let mut pager = LinePager::new(client.clone(), lines_ahead);
        request_pages_ahead(&mut pager, line).await;
        (pager, client, server)
    }

    /// [`grpc_pager`] over `line`'s [`paging_remote`], whose server asks every page ahead to slow
    /// down, `RESOURCE_EXHAUSTED`, at each of its requests, once each page ahead has been asked
    /// four times, so each waits out a back-off of at least 300 ms before it sends its request
    /// again.
    async fn pager_whose_pages_ahead_slow_down(
        stores: &ClientStores,
        line: &[RemoteRevision],
        lines_ahead: Arc<Semaphore>,
    ) -> (
        LinePager,
        Arc<RepositoryContext>,
        Arc<ScriptedRevisionServer>,
    ) {
        let remote = Arc::new(paging_remote(branch(), line));
        let pager = grpc_pager(stores, line, remote, &[Reply::Throttled], lines_ahead).await;
        tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                let listed = pager.2.numbers_listed();
                if (500..=800)
                    .step_by(100)
                    .all(|number| listed.iter().filter(|&&n| n == number).count() >= 4)
                {
                    return;
                }
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
        })
        .await
        .expect("each page ahead is asked to slow down four times");
        pager
    }

    /// Finishing a pager ends its pages' waits between the retries of a request: a page the remote
    /// asked to slow down sends its request no more once the pager stops it, and the pager
    /// finishes without waiting out the retries.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn finishing_a_pager_sends_no_retry_of_its_pages() {
        LORE_CONTEXT
            .scope(setup_test_execution(), async {
                let stores = client_stores().await;
                let line = remote_line(1000, branch_metadata(&stores, branch()).await).await;
                let lines_ahead = permits();
                let (mut pager, client, server) =
                    pager_whose_pages_ahead_slow_down(&stores, &line, lines_ahead.clone()).await;
                let listed = server.revision_listings();

                tokio::time::timeout(Duration::from_secs(10), pager.finish())
                    .await
                    .expect("the stop ends the pages' waits");

                assert_eq!(
                    server.revision_listings(),
                    listed,
                    "no page sends a retry after the stop"
                );
                assert_eq!(
                    lines_ahead.available_permits(),
                    1,
                    "the pager returns its permit"
                );
                let pages = signatures(&line[400..800]);
                assert_eq!(stored_locally(&client, &pages).await, vec![false; 400]);
            })
            .await;
    }

    /// A dropped pager ends its pages' waits between the retries of a request: its permit comes
    /// back once the pages' tasks have ended, and no page sends its request again after the drop.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_dropped_pager_sends_no_retry_of_its_pages() {
        LORE_CONTEXT
            .scope(setup_test_execution(), async {
                let stores = client_stores().await;
                let line = remote_line(1000, branch_metadata(&stores, branch()).await).await;
                let lines_ahead = permits();
                let (pager, _client, server) =
                    pager_whose_pages_ahead_slow_down(&stores, &line, lines_ahead.clone()).await;
                let listed = server.revision_listings();

                drop(pager);
                tokio::time::timeout(Duration::from_secs(10), async {
                    while lines_ahead.available_permits() == 0 {
                        tokio::time::sleep(Duration::from_millis(1)).await;
                    }
                })
                .await
                .expect("the pages' tasks end and let the permit go");

                assert_eq!(
                    server.revision_listings(),
                    listed,
                    "no page sends a retry after the drop"
                );
            })
            .await;
    }

    /// Finishing a pager lets a request its pages sent again after the remote asked them to slow
    /// down run to its answer, and the pages send no request after it.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn finishing_a_pager_lets_a_retried_request_run_to_its_answer() {
        LORE_CONTEXT
            .scope(setup_test_execution(), async {
                let stores = client_stores().await;
                let line = remote_line(1000, branch_metadata(&stores, branch()).await).await;
                let mut remote = paging_remote(branch(), &line);
                for number in (500..=800).step_by(100) {
                    remote = remote.stalling(Anchor::Number(number));
                }
                let remote = Arc::new(remote);
                let mut slowed = vec![Reply::Throttled; PAGES_AHEAD];
                slowed.push(Reply::Answered);
                let (mut pager, _client, server) =
                    grpc_pager(&stores, &line, remote.clone(), &slowed, permits()).await;
                within_limit(remote.unanswered(PAGES_AHEAD)).await;

                tokio::join!(biased; pager.finish(), async { remote.release_stalls() });
                within_limit(remote.all_stalls_ended()).await;

                assert_eq!(remote.lists_abandoned(), 0, "no request is dropped");
                assert_eq!(
                    server.numbers_listed().len(),
                    2 * PAGES_AHEAD,
                    "each page sends its request twice, and no request after the answer"
                );
            })
            .await;
    }

    /// The tasks of a dropped pager's pages are the call's: the call's count of its tasks holds
    /// them until they end.
    #[tokio::test]
    async fn a_dropped_pagers_pages_count_among_the_calls_tasks() {
        let (execution, tasks) = call_counting_its_tasks();
        LORE_CONTEXT
            .scope(execution, async {
                let stores = client_stores().await;
                let line = remote_line(1000, branch_metadata(&stores, branch()).await).await;
                let mut remote = paging_remote(branch(), &line);
                for number in (500..=800).step_by(100) {
                    remote = remote.stalling(Anchor::Number(number));
                }
                let remote = Arc::new(remote);
                let client = client_on(&stores, remote.clone());
                let mut pager = LinePager::new(client, permits());
                request_pages_ahead(&mut pager, &line).await;
                within_limit(remote.unanswered(PAGES_AHEAD)).await;

                drop(pager);
                let held = tasks.count();
                remote.release_stalls();
                tokio::time::timeout(Duration::from_secs(10), tasks.quiet())
                    .await
                    .expect("the pages' tasks end");

                assert!(
                    held >= PAGES_AHEAD,
                    "the call counts the {PAGES_AHEAD} pages' tasks, not {held}"
                );
                assert_eq!(remote.lists_abandoned(), 0, "no request is dropped");
            })
            .await;
    }

    /// A task spawned under the work context a call's pages run under reads the call's
    /// environment, and runs the work it starts outside the call under the call's detached context.
    #[tokio::test]
    async fn work_of_a_call_reads_the_calls_environment_and_detached_context() {
        let execution = Arc::new(
            ExecutionContext::new_client(
                Default::default(),
                lore_revision::relay::EventDispatcher::new(None),
            )
            .with_environment(CallEnvironment {
                values: [None, Some("/caller/auth".to_string()), None],
            }),
        );

        let (detached, (auth, detached_from_work)) = LORE_CONTEXT
            .scope(execution.clone(), async {
                let detached = outside_call(execution_context);
                let task = LORE_CONTEXT.sync_scope(WorkContext::of_current(), || {
                    lore_spawn!(async {
                        (
                            lore_base::env::var(AUTH_PATH_VAR),
                            outside_call(execution_context),
                        )
                    })
                });
                (detached, task.await.expect("the task ends"))
            })
            .await;

        assert_eq!(auth.as_deref(), Some("/caller/auth"));
        assert!(
            !Arc::ptr_eq(&detached, &execution),
            "the call's detached context is a context of its own"
        );
        assert!(
            Arc::ptr_eq(&detached_from_work, &detached),
            "the task starts work outside the call under the call's detached context"
        );
    }

    /// A cancel of the call ends the pages' waits between the retries of a request, as it ends
    /// those of the walk's own requests: the walk reads on past a page that the remote asked to
    /// slow down without waiting out its retries.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_cancel_of_the_call_ends_the_retries_of_the_pages() {
        let call = lore_revision::runtime::Cancellation::new();
        LORE_CONTEXT
            .scope(cancellable_test_execution(call.clone()), async {
                let stores = client_stores().await;
                let line = remote_line(1000, branch_metadata(&stores, branch()).await).await;
                let (mut pager, _client, _server) =
                    pager_whose_pages_ahead_slow_down(&stores, &line, permits()).await;

                call.cancel();
                let read_on = tokio::time::timeout(
                    Duration::from_secs(10),
                    pager.page_in(line[799].signature, 801, 0),
                )
                .await
                .expect("the walk does not wait out the page's retries");
                pager.finish().await;

                assert!(read_on.is_ok(), "{read_on:?}");
            })
            .await;
    }

    /// Finishing a pager whose pages cache the metadata of the revisions they list ends a page
    /// whose request is in flight once it is answered, before the page caches any metadata.
    #[tokio::test]
    async fn finishing_a_pager_ends_its_pages_before_their_metadata_cache() {
        LORE_CONTEXT
            .scope(setup_test_execution(), async {
                let served = ServedLine::new(branch(), 1000, 0).await;
                let line = &served.line;
                let mut remote = served.remote(&thousand_pages(line, false));
                for number in (500..=800).step_by(100) {
                    remote = remote.stalling(Anchor::Number(number));
                }
                let remote = Arc::new(remote);
                let stores = client_stores().await;
                let client = served.client(&stores, remote.clone());
                let mut pager =
                    lore_revision::find::LinePager::<WithMetadata>::new(client, permits());
                request_pages_ahead(&mut pager, line).await;
                within_limit(remote.unanswered(PAGES_AHEAD)).await;
                let asked = served.metadata_asked();

                tokio::join!(biased; pager.finish(), async { remote.release_stalls() });

                assert_eq!(remote.lists_unanswered(), 0);
                assert_eq!(remote.lists_abandoned(), 0, "no request is dropped");
                assert_eq!(
                    served.metadata_asked(),
                    asked,
                    "no page ahead caches metadata"
                );
            })
            .await;
    }

    /// A walk that ends while a page requested ahead writes the states it listed lets the write in
    /// progress run to its end, and the page starts no other write.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_page_ahead_writing_its_states_when_the_walk_ends_starts_no_other_write() {
        LORE_CONTEXT
            .scope(setup_test_execution(), async {
                let (stores, counting) = counted_client_stores().await;
                let line = remote_line(1000, branch_metadata(&stores, branch()).await).await;
                let remote = Arc::new(paging_remote(branch(), &line));
                let client = client_on(&stores, remote.clone());
                counting.hold_puts_of([line[799].signature]);
                let mut pager = LinePager::new(client.clone(), permits());

                walk_until(&mut pager, &client, line[999].signature, 0, 850).await;
                tokio::time::timeout(Duration::from_secs(10), counting.put_held())
                    .await
                    .expect("the first page ahead writes its newest state");
                tokio::join!(biased; pager.finish(), async { counting.release_puts() });

                assert_eq!(counting.puts_cut(), 0, "no write of a page ahead is cut");
                let page = signatures(&line[700..800]);
                let mut written = vec![false; 99];
                written.push(true);
                assert_eq!(stored_locally(&client, &page).await, written);
            })
            .await;
    }

    /// A pager dropped while a page requested ahead writes the states it listed lets the write in
    /// progress run to its end.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_page_ahead_writing_its_states_when_the_pager_is_dropped_ends_the_write() {
        LORE_CONTEXT
            .scope(setup_test_execution(), async {
                let (stores, counting) = counted_client_stores().await;
                let line = remote_line(1000, branch_metadata(&stores, branch()).await).await;
                let remote = Arc::new(paging_remote(branch(), &line));
                let client = client_on(&stores, remote.clone());
                counting.hold_puts_of([line[799].signature]);
                let mut pager = LinePager::new(client.clone(), permits());

                walk_until(&mut pager, &client, line[999].signature, 0, 850).await;
                tokio::time::timeout(Duration::from_secs(10), counting.put_held())
                    .await
                    .expect("the first page ahead writes its newest state");
                drop(pager);
                counting.release_puts();

                assert!(
                    stored_within(&client, &[line[799].signature], Duration::from_secs(10)).await,
                    "the write in progress ends"
                );
                assert_eq!(counting.puts_cut(), 0, "no write of a page ahead is cut");
            })
            .await;
    }

    /// A remote whose page by revision number 800 lists the line of `line` down to 501, more than
    /// its own revision numbers, and whose page by revision number 700, which goes on to the page
    /// below it by its cursor, the revision numbered 650, is left unanswered. Answers the remote
    /// and the cursor.
    fn remote_with_a_page_to_read_past(line: &[RemoteRevision]) -> (Arc<PagedRemote>, Hash) {
        let cursor = line[649].signature;
        let mut remote = PagedRemote::new(branch(), line[999].signature)
            .holding(line)
            .page(
                signature_of(line, 1000),
                span(line, 1000, 901),
                Hash::default(),
            )
            .page(
                signature_of(line, 900),
                span(line, 900, 801),
                Hash::default(),
            )
            .page(Anchor::Number(800), span(line, 800, 501), Hash::default())
            .page(Anchor::Number(700), span(line, 700, 651), cursor)
            .page(
                Anchor::Signature(cursor),
                span(line, 650, 601),
                Hash::default(),
            )
            .stalling(Anchor::Number(700));
        for top in (100..=600).rev().step_by(100) {
            remote = remote.page(
                Anchor::Number(top),
                span(line, top, top - 99),
                Hash::default(),
            );
        }
        (Arc::new(remote), cursor)
    }

    /// Walks `line` over `remote`, as [`remote_with_a_page_to_read_past`] makes it, down to the
    /// revision numbered 450, so that the walk reads past the page by revision number 700 while
    /// its request is in flight. Answers the numbers of the revisions read.
    async fn walk_past_a_page_in_flight(
        pager: &mut LinePager,
        client: &Arc<RepositoryContext>,
        remote: &PagedRemote,
        line: &[RemoteRevision],
    ) -> Vec<u64> {
        walk_until(pager, client, line[999].signature, 0, 801).await;
        assert!(
            stored_within(client, &signatures(&line[500..800]), Duration::from_secs(5)).await,
            "the first page ahead lands"
        );
        let walked = tokio::time::timeout(
            Duration::from_secs(5),
            walk_until(pager, client, line[799].signature, 0, 450),
        )
        .await
        .expect("the walk waits for no page it has read past");
        assert_eq!(
            remote.lists_unanswered(),
            1,
            "the page read past is in flight"
        );
        walked
    }

    /// A walk that reads past a page requested ahead whose request is in flight, as where an
    /// earlier page listed more of the line than its own revision numbers and landed, goes on
    /// without waiting for it. The request runs to its answer once the pager finishes, and the page
    /// sends no request after it.
    #[tokio::test]
    async fn a_walk_reads_past_a_page_in_flight_without_waiting_for_it() {
        LORE_CONTEXT
            .scope(setup_test_execution(), async {
                let stores = client_stores().await;
                let line = remote_line(1000, branch_metadata(&stores, branch()).await).await;
                let (remote, cursor) = remote_with_a_page_to_read_past(&line);
                let client = client_on(&stores, remote.clone());
                let mut pager = LinePager::new(client.clone(), permits());

                let walked = walk_past_a_page_in_flight(&mut pager, &client, &remote, &line).await;
                tokio::join!(biased; pager.finish(), async { remote.release_stalls() });

                assert_eq!(walked.last(), Some(&450));
                assert_eq!(remote.lists_unanswered(), 0, "the page read past has ended");
                assert_eq!(remote.lists_abandoned(), 0, "no request is dropped");
                assert!(
                    !remote.listed_anchors().contains(&Anchor::Signature(cursor)),
                    "the page read past requests no page below it"
                );
            })
            .await;
    }

    /// A page the walk read past while its request was in flight ends at the answer while the walk
    /// goes on, before the pager finishes: it requests no page below it.
    #[tokio::test]
    async fn a_page_read_past_ends_at_its_answer_while_the_walk_goes_on() {
        let (execution, tasks) = call_counting_its_tasks();
        LORE_CONTEXT
            .scope(execution, async {
                let stores = client_stores().await;
                let line = remote_line(1000, branch_metadata(&stores, branch()).await).await;
                let (remote, cursor) = remote_with_a_page_to_read_past(&line);
                let client = client_on(&stores, remote.clone());
                let mut pager = LinePager::new(client.clone(), permits());

                walk_past_a_page_in_flight(&mut pager, &client, &remote, &line).await;
                remote.release_stalls();
                within_limit(tasks.quiet()).await;

                assert_eq!(remote.lists_abandoned(), 0, "no request is dropped");
                assert!(
                    !remote.listed_anchors().contains(&Anchor::Signature(cursor)),
                    "the page read past requests no page below it"
                );
                pager.finish().await;
            })
            .await;
    }

    /// A page ahead that the remote fails stops the walk's wait at it. The walk reads the page it
    /// lacks by hash signature, and the pages after the failed one go on, since those above held
    /// what the walk asked for, so no page is requested twice.
    #[tokio::test]
    async fn a_page_ahead_that_lists_nothing_is_read_by_signature() {
        LORE_CONTEXT
            .scope(setup_test_execution(), async {
                let stores = client_stores().await;
                let line = remote_line(1000, branch_metadata(&stores, branch()).await).await;
                let remote = paging_remote(branch(), &line)
                    .failing(
                        Anchor::Number(700),
                        lore_transport::ProtocolError::from(lore_base::error::NotFound),
                    )
                    .page(
                        signature_of(&line, 700),
                        span(&line, 700, 601),
                        Hash::default(),
                    );
                let remote = Arc::new(remote);
                let client = client_on(&stores, remote.clone());
                let mut pager = LinePager::new(client.clone(), permits());

                let walked = walk(&mut pager, &client, line[999].signature, 0).await;
                pager.finish().await;

                assert_eq!(walked, (1..=1000).rev().collect::<Vec<u64>>());
                let (signatures, numbers) = anchors(&remote);
                assert_eq!(
                    signatures,
                    [
                        signature_of(&line, 1000),
                        signature_of(&line, 900),
                        signature_of(&line, 700)
                    ]
                );
                assert_eq!(numbers, [800, 700, 600, 500, 400, 300, 200, 100]);
            })
            .await;
    }

    /// Pages ahead that hold none of the revisions the walk asks for, as those of a line other
    /// than the walk's do, stop the pager requesting more, and the walk reads its line by hash
    /// signature.
    #[tokio::test]
    async fn pages_ahead_that_hold_nothing_asked_for_stop() {
        LORE_CONTEXT
            .scope(setup_test_execution(), async {
                let stores = client_stores().await;
                let metadata = branch_metadata(&stores, branch()).await;
                let line = remote_line(1000, metadata).await;
                let scratch = null_repository().await;
                let mut other = Vec::new();
                for number in 1..=1000 {
                    other.push(
                        remote_revision_in(
                            &scratch,
                            number,
                            Hash::default(),
                            Hash::from([0xB0; 32]),
                        )
                        .await,
                    );
                }
                let mut remote = PagedRemote::new(branch(), line[999].signature)
                    .holding(&line)
                    .holding(&other);
                for top in (100..=1000).rev().step_by(100) {
                    remote = remote
                        .page(
                            signature_of(&line, top),
                            span(&line, top, top - 99),
                            Hash::default(),
                        )
                        .page(
                            Anchor::Number(top),
                            span(&other, top, top - 99),
                            Hash::default(),
                        );
                }
                let remote = Arc::new(remote);
                let client = client_on(&stores, remote.clone());
                let lines_ahead = permits();
                let mut pager = LinePager::new(client.clone(), lines_ahead.clone());

                let walked = walk(&mut pager, &client, line[999].signature, 0).await;
                pager.finish().await;

                assert_eq!(walked, (1..=1000).rev().collect::<Vec<u64>>());
                let (signatures, numbers) = anchors(&remote);
                assert_eq!(numbers, [800, 700, 600, 500]);
                assert_eq!(signatures.len(), 10, "every page is read by signature");
                assert_eq!(
                    lines_ahead.available_permits(),
                    1,
                    "the pager returns its permit"
                );
            })
            .await;
    }

    /// A page ahead stores the line only down to the first state that isn't its revision's own,
    /// whether that is the revision the page starts at or one below it. A page ahead that so lists
    /// none of the line stops the walk's wait at it, and the walk waits for no page after it.
    #[tokio::test]
    async fn a_page_ahead_stores_no_state_not_its_own() {
        LORE_CONTEXT
            .scope(setup_test_execution(), async {
                let stores = client_stores().await;
                let metadata = branch_metadata(&stores, branch()).await;
                let line = remote_line(1000, metadata).await;
                for unowned in [750, 800] {
                    let index = unowned as usize - 1;
                    let other =
                        remote_revision(unowned, Hash::default(), Hash::from([0xB0; 32])).await;
                    for (kind, listed) in without_its_own_state(&line[index], &other) {
                        let stores = client_stores().await;
                        branch_metadata(&stores, branch()).await;
                        let held: Vec<RemoteRevision> = line
                            .iter()
                            .filter(|revision| revision.signature != line[index].signature)
                            .cloned()
                            .chain(listed)
                            .collect();
                        let mut remote =
                            PagedRemote::new(branch(), line[999].signature).holding(&held);
                        remote = remote
                            .page(
                                signature_of(&line, 1000),
                                span(&line, 1000, 901),
                                Hash::default(),
                            )
                            .page(
                                signature_of(&line, 900),
                                span(&line, 900, 801),
                                Hash::default(),
                            );
                        for top in (100..=800).rev().step_by(100) {
                            remote = remote.page(
                                Anchor::Number(top),
                                span(&line, top, top - 99),
                                Hash::default(),
                            );
                        }
                        if unowned == 800 {
                            for top in [700, 600, 500] {
                                remote = remote.stalling(Anchor::Number(top));
                            }
                            remote = remote.releasing_stalls_at(signature_of(&line, unowned));
                        }
                        let client = client_on(&stores, Arc::new(remote));
                        let mut pager = LinePager::new(client.clone(), permits());

                        let walked = tokio::time::timeout(
                            Duration::from_secs(5),
                            walk(&mut pager, &client, line[999].signature, 0),
                        )
                        .await
                        .expect("the walk waits for no page after one that lists none of the line");
                        pager.finish().await;

                        assert_eq!(
                            walked.last(),
                            Some(&(unowned + 1)),
                            "{kind} at {unowned}: the walk reads down to it"
                        );
                        assert_eq!(
                            stored_locally(
                                &client,
                                &[
                                    line[index + 1].signature,
                                    line[index].signature,
                                    line[index - 1].signature
                                ]
                            )
                            .await,
                            [true, false, false],
                            "{kind} at {unowned}"
                        );
                    }
                }
            })
            .await;
    }

    /// A pager that finds no permit free requests no page ahead, and reads its walk's pages by hash
    /// signature. A later pager takes the permit once the pager holding it finishes.
    #[tokio::test]
    async fn a_pager_without_a_permit_reads_its_own_pages() {
        LORE_CONTEXT
            .scope(setup_test_execution(), async {
                let lines_ahead = permits();
                let mut holding = None;
                for expected in [8, 0, 8] {
                    let stores = client_stores().await;
                    let line = remote_line(1000, branch_metadata(&stores, branch()).await).await;
                    let remote = Arc::new(paging_remote(branch(), &line));
                    let client = client_on(&stores, remote.clone());
                    let mut pager = LinePager::new(client.clone(), lines_ahead.clone());

                    walk(&mut pager, &client, line[999].signature, 0).await;

                    assert_eq!(anchors(&remote).1.len(), expected);
                    match holding.take() {
                        None => holding = Some(pager),
                        Some(mut first) => {
                            first.finish().await;
                            pager.finish().await;
                        }
                    }
                }
            })
            .await;
    }

    /// Revisions numbered 1 to 1000 that only the remote holds, as [`remote_line`] gives them, but
    /// revision 805 has the revision numbered `below` as its first parent, as a merged revision
    /// numbered above its other parent does. The line skips the revision numbers between them,
    /// whose revisions are off it.
    async fn skipping_line(metadata: Hash, below: u64) -> Vec<RemoteRevision> {
        let mut line = remote_line(1000, metadata).await;
        let scratch = null_repository().await;
        for number in 805..=1000 {
            let parent = if number == 805 { below } else { number - 1 };
            line[number as usize - 1] = remote_revision_in(
                &scratch,
                number,
                line[parent as usize - 1].signature,
                metadata,
            )
            .await;
        }
        line
    }

    /// Pages requested ahead from revision numbers the line skips list nothing. The walk reads the
    /// page below the skipped numbers by hash signature, which retires the pages it covers, and the
    /// pages below it go on, each requested once: after a page from the first window, where the
    /// skipped numbers end within it, or from the next page down, where they run past it.
    #[tokio::test]
    async fn pages_ahead_go_on_below_numbers_the_line_skips() {
        LORE_CONTEXT
            .scope(setup_test_execution(), async {
                for below in [640, 300] {
                    let stores = client_stores().await;
                    let line =
                        skipping_line(branch_metadata(&stores, branch()).await, below).await;
                    let bottom = (below - 1) / 100 * 100 + 1;
                    let mut remote = PagedRemote::new(branch(), line[999].signature)
                        .holding(&line)
                        .page(
                            signature_of(&line, 1000),
                            span(&line, 1000, 901),
                            Hash::default(),
                        )
                        .page(
                            signature_of(&line, 900),
                            span(&line, 900, 805),
                            line[below as usize - 1].signature,
                        )
                        .page(
                            signature_of(&line, below),
                            span(&line, below, bottom),
                            Hash::default(),
                        );
                    let tops: Vec<u64> = (100..bottom).rev().step_by(100).collect();
                    for &top in &tops {
                        remote = remote.page(
                            Anchor::Number(top),
                            span(&line, top, top - 99),
                            Hash::default(),
                        );
                    }
                    let remote = Arc::new(remote);
                    let client = client_on(&stores, remote.clone());
                    let mut pager = LinePager::new(client.clone(), permits());

                    let walked = walk(&mut pager, &client, line[999].signature, 0).await;
                    pager.finish().await;

                    let line_numbers: Vec<u64> =
                        (805..=1000).rev().chain((1..=below).rev()).collect();
                    assert_eq!(walked, line_numbers, "below {below}");
                    let (signatures, numbers) = anchors(&remote);
                    assert_eq!(
                        signatures,
                        [
                            signature_of(&line, 1000),
                            signature_of(&line, 900),
                            signature_of(&line, below)
                        ],
                        "below {below}"
                    );
                    assert_eq!(numbers.first(), Some(&804), "below {below}");
                    let (on_line, skipped): (Vec<u64>, Vec<u64>) =
                        numbers.iter().partition(|&&number| number <= below);
                    assert_eq!(
                        on_line, tops,
                        "below {below}: pages are requested ahead below the skipped numbers"
                    );
                    assert!(
                        skipped
                            .iter()
                            .all(|number| [804, 800, 700, 600].contains(number)),
                        "below {below}: no page is requested from a skipped number past the first window: {numbers:?}"
                    );
                    let mut once = numbers.clone();
                    once.dedup();
                    assert_eq!(once, numbers, "below {below}: no page is requested twice");
                }
            })
            .await;
    }

    /// Pages ahead that list nothing from revision numbers the walk's line holds stop the pager
    /// requesting more, as from a remote that lists no pages by number, and the walk reads its line
    /// by hash signature.
    #[tokio::test]
    async fn pages_ahead_that_list_nothing_the_line_holds_stop() {
        LORE_CONTEXT
            .scope(setup_test_execution(), async {
                let stores = client_stores().await;
                let line = remote_line(1000, branch_metadata(&stores, branch()).await).await;
                let mut remote = PagedRemote::new(branch(), line[999].signature).holding(&line);
                for top in (100..=1000).rev().step_by(100) {
                    remote = remote.page(
                        signature_of(&line, top),
                        span(&line, top, top - 99),
                        Hash::default(),
                    );
                }
                let remote = Arc::new(remote);
                let client = client_on(&stores, remote.clone());
                let lines_ahead = permits();
                let mut pager = LinePager::new(client.clone(), lines_ahead.clone());

                let walked = walk(&mut pager, &client, line[999].signature, 0).await;
                pager.finish().await;

                assert_eq!(walked, (1..=1000).rev().collect::<Vec<u64>>());
                let (signatures, numbers) = anchors(&remote);
                assert_eq!(signatures.len(), 10, "every page is read by signature");
                assert!(
                    numbers.iter().all(|&number| number >= 500),
                    "no page is requested past the first window: {numbers:?}"
                );
                assert_eq!(
                    lines_ahead.available_permits(),
                    1,
                    "the pager returns its permit"
                );
            })
            .await;
    }

    /// Pages ahead go on past a page the walk reads by hash signature where a page listed some of
    /// the line since the walk's last page of its own, and end at its next page where none has
    /// since.
    #[tokio::test]
    async fn pages_ahead_end_where_none_listed_the_line_since_the_walks_last_page() {
        LORE_CONTEXT
            .scope(setup_test_execution(), async {
                let stores = client_stores().await;
                let line = remote_line(1000, branch_metadata(&stores, branch()).await).await;
                let mut remote = paging_remote(branch(), &line);
                for top in [600, 500] {
                    remote = remote.failing(
                        Anchor::Number(top),
                        lore_transport::ProtocolError::from(lore_base::error::NotFound),
                    );
                }
                for top in (100..=600).rev().step_by(100) {
                    remote = remote.page(
                        signature_of(&line, top),
                        span(&line, top, top - 99),
                        Hash::default(),
                    );
                }
                let remote = Arc::new(remote);
                let client = client_on(&stores, remote.clone());
                let mut pager = LinePager::new(client.clone(), permits());

                let walked = walk(&mut pager, &client, line[999].signature, 0).await;
                pager.finish().await;

                assert_eq!(walked, (1..=1000).rev().collect::<Vec<u64>>());
                let (signatures, numbers) = anchors(&remote);
                assert_eq!(
                    signatures[..4],
                    [
                        signature_of(&line, 1000),
                        signature_of(&line, 900),
                        signature_of(&line, 600),
                        signature_of(&line, 500)
                    ]
                );
                assert_eq!(signatures.last(), Some(&signature_of(&line, 100)));
                assert!(
                    !numbers.contains(&100),
                    "the pages ahead end at the page from revision number 500: {numbers:?}"
                );
            })
            .await;
    }

    /// A walk whose line's metadata can't be read, or names no branch, requests no page ahead, and
    /// reads its line by hash signature.
    #[tokio::test]
    async fn a_line_without_a_known_branch_is_read_by_signature() {
        LORE_CONTEXT
            .scope(setup_test_execution(), async {
                for unreadable in [true, false] {
                    let stores = client_stores().await;
                    let metadata = if unreadable {
                        Hash::from([0xC0; 32])
                    } else {
                        Metadata::new()
                            .serialize_local(stores.writer.clone())
                            .await
                            .expect("writing the metadata")
                    };
                    let line = remote_line(1000, metadata).await;
                    let mut remote = PagedRemote::new(branch(), line[999].signature).holding(&line);
                    for top in (100..=1000).rev().step_by(100) {
                        remote = remote
                            .page(
                                signature_of(&line, top),
                                span(&line, top, top - 99),
                                Hash::default(),
                            )
                            .page(
                                Anchor::Number(top),
                                span(&line, top, top - 99),
                                Hash::default(),
                            );
                    }
                    let remote = Arc::new(remote);
                    let client = client_on(&stores, remote.clone());
                    let lines_ahead = permits();
                    let mut pager = LinePager::new(client.clone(), lines_ahead.clone());

                    let walked = walk(&mut pager, &client, line[999].signature, 0).await;

                    assert_eq!(walked.len(), 1000, "unreadable {unreadable}");
                    let (signatures, numbers) = anchors(&remote);
                    assert_eq!(signatures.len(), 10, "unreadable {unreadable}");
                    assert_eq!(numbers, [] as [u64; 0], "unreadable {unreadable}");
                    assert_eq!(
                        lines_ahead.available_permits(),
                        1,
                        "unreadable {unreadable}: the pager holds no permit"
                    );
                    pager.finish().await;
                }
            })
            .await;
    }

    /// A pager refused a permit takes one at a later page of its walk's own, once one is free, and
    /// requests the pages below that page ahead.
    #[tokio::test]
    async fn a_pager_takes_a_permit_freed_during_its_walk() {
        LORE_CONTEXT
            .scope(setup_test_execution(), async {
                let stores = client_stores().await;
                let line = remote_line(1000, branch_metadata(&stores, branch()).await).await;
                let remote = Arc::new(paging_remote(branch(), &line).page(
                    signature_of(&line, 800),
                    span(&line, 800, 701),
                    Hash::default(),
                ));
                let client = client_on(&stores, remote.clone());
                let lines_ahead = permits();
                let taken = lines_ahead
                    .clone()
                    .try_acquire_owned()
                    .expect("the only permit");
                let mut pager = LinePager::new(client.clone(), lines_ahead.clone());

                let above = walk_until(&mut pager, &client, line[999].signature, 0, 801).await;
                drop(taken);
                let below = walk(&mut pager, &client, line[799].signature, 0).await;
                pager.finish().await;

                assert_eq!((above.last(), below.last()), (Some(&801), Some(&1)));
                assert_eq!(
                    anchors(&remote),
                    (
                        vec![
                            signature_of(&line, 1000),
                            signature_of(&line, 900),
                            signature_of(&line, 800)
                        ],
                        vec![700, 600, 500, 400, 300, 200, 100],
                    )
                );
            })
            .await;
    }

    /// A page the remote lists neither by number nor by hash signature, while pages are requested
    /// ahead, stops the pager paging, and the pages requested have ended once it returns.
    #[tokio::test]
    async fn a_page_listed_neither_way_ends_the_pages_ahead() {
        LORE_CONTEXT
            .scope(setup_test_execution(), async {
                let stores = client_stores().await;
                let line = remote_line(1000, branch_metadata(&stores, branch()).await).await;
                let mut remote = paging_remote(branch(), &line).failing(
                    Anchor::Number(700),
                    lore_transport::ProtocolError::from(lore_base::error::NotFound),
                );
                for top in [600, 500, 400] {
                    remote = remote.stalling(Anchor::Number(top));
                }
                let remote = Arc::new(remote.releasing_stalls_at(signature_of(&line, 700)));
                let client = client_on(&stores, remote.clone());
                let lines_ahead = permits();
                let mut pager = LinePager::new(client.clone(), lines_ahead.clone());

                walk_until(&mut pager, &client, line[999].signature, 0, 701).await;
                remote.unanswered(2).await;
                pager
                    .page_in(line[699].signature, 701, 0)
                    .await
                    .expect("no cancel ends a listing");

                assert!(!pager.paging());
                assert_eq!(remote.lists_unanswered(), 0, "the pages ahead have ended");
                assert_eq!(remote.lists_abandoned(), 0, "no request is dropped");
                assert_eq!(
                    lines_ahead.available_permits(),
                    1,
                    "the pager returns its permit"
                );
            })
            .await;
    }

    /// Of the pagers sharing [`lines_ahead`], only [`LINES_AHEAD`] request pages ahead at once,
    /// [`PAGES_AHEAD`] each, however many walks read long lines.
    #[tokio::test]
    async fn pagers_sharing_their_permits_request_pages_ahead_for_at_most_their_lines() {
        LORE_CONTEXT
            .scope(setup_test_execution(), async {
                let lines_ahead = lines_ahead();
                let mut walks = Vec::new();
                for _ in 0..=LINES_AHEAD {
                    let stores = client_stores().await;
                    let line = remote_line(1000, branch_metadata(&stores, branch()).await).await;
                    let mut remote = paging_remote(branch(), &line);
                    for top in (100..=800).step_by(100) {
                        remote = remote.stalling(Anchor::Number(top));
                    }
                    let remote = Arc::new(remote);
                    let client = client_on(&stores, remote.clone());
                    let mut pager = LinePager::new(client.clone(), lines_ahead.clone());
                    request_pages_ahead(&mut pager, &line).await;
                    walks.push((pager, remote));
                }
                for (_, remote) in &walks[..LINES_AHEAD] {
                    remote.unanswered(PAGES_AHEAD).await;
                }
                tokio::task::yield_now().await;

                let requested: Vec<usize> = walks
                    .iter()
                    .map(|(_, remote)| anchors(remote).1.len())
                    .collect();
                let mut expected = vec![PAGES_AHEAD; LINES_AHEAD];
                expected.push(0);
                assert_eq!(requested, expected);
                for (mut pager, remote) in walks {
                    remote.release_stalls();
                    pager.finish().await;
                }
            })
            .await;
    }

    /// Five revisions numbered 1 to 5 that only the remote holds, and a remote holding them, which
    /// lists them whole from the newest, or refuses to.
    async fn short_line(refusing: bool) -> (Vec<RemoteRevision>, Arc<PagedRemote>) {
        let line = remote_line(5, Hash::from([0xA0; 32])).await;
        let newest = line[4].signature;
        let remote = PagedRemote::new(branch(), newest).holding(&line);
        let remote = if refusing {
            remote.failing(
                Anchor::Signature(newest),
                lore_transport::ProtocolError::from(lore_base::error::NotAuthorized),
            )
        } else {
            remote.page(
                Anchor::Signature(newest),
                span(&line, 5, 1),
                Hash::default(),
            )
        };
        (line, Arc::new(remote))
    }

    fn signatures(line: &[RemoteRevision]) -> Vec<Hash> {
        line.iter().map(|revision| revision.signature).collect()
    }

    /// The page from a revision the store lacks is read in one request and stored down to its
    /// first revision numbered at or below the floor, and none below that.
    #[tokio::test]
    async fn a_page_is_stored_down_to_the_floor() {
        LORE_CONTEXT
            .scope(setup_test_execution(), async {
                let stores = client_stores().await;
                let (line, remote) = short_line(false).await;
                let client = client_on(&stores, remote.clone());
                let mut pager = LinePager::new(client.clone(), permits());

                pager
                    .page_in(line[4].signature, u64::MAX, 3)
                    .await
                    .expect("no cancel ends a listing");

                assert!(pager.paging());
                assert_eq!(remote.lists(), 1);
                assert_eq!(
                    stored_locally(&client, &signatures(&line)).await,
                    [false, false, true, true, true]
                );
            })
            .await;
    }

    /// A revision the store holds asks the remote for nothing.
    #[tokio::test]
    async fn a_revision_the_store_holds_asks_the_remote_nothing() {
        LORE_CONTEXT
            .scope(setup_test_execution(), async {
                let stores = client_stores().await;
                let (line, remote) = short_line(false).await;
                let local = write_line(&stores.writer, line[4].signature, 6, 1).await[0];
                let client = client_on(&stores, remote.clone());
                let mut pager = LinePager::new(client, permits());

                pager
                    .page_in(local, u64::MAX, 3)
                    .await
                    .expect("no cancel ends a listing");

                assert!(pager.paging());
                assert_eq!(remote.lists(), 0);
            })
            .await;
    }

    /// A page the remote refuses stops the pager paging, so the walk stops asking.
    #[tokio::test]
    async fn a_refused_page_stops_the_pager_paging() {
        LORE_CONTEXT
            .scope(setup_test_execution(), async {
                let stores = client_stores().await;
                let (line, remote) = short_line(true).await;
                let client = client_on(&stores, remote);
                let mut pager = LinePager::new(client.clone(), permits());

                pager
                    .page_in(line[4].signature, u64::MAX, 3)
                    .await
                    .expect("no cancel ends a listing");

                assert!(!pager.paging());
                assert_eq!(
                    stored_locally(&client, &signatures(&line)).await,
                    [false; 5]
                );
            })
            .await;
    }

    /// An empty page stops the pager paging.
    #[tokio::test]
    async fn an_empty_page_stops_the_pager_paging() {
        LORE_CONTEXT
            .scope(setup_test_execution(), async {
                let line = remote_line(5, Hash::from([0xA0; 32])).await;
                let newest = line[4].signature;
                let stores = client_stores().await;
                let remote = Arc::new(PagedRemote::new(branch(), newest).holding(&line).page(
                    Anchor::Signature(newest),
                    Vec::new(),
                    Hash::default(),
                ));
                let client = client_on(&stores, remote.clone());
                let mut pager = LinePager::new(client, permits());

                pager
                    .page_in(newest, u64::MAX, 3)
                    .await
                    .expect("no cancel ends a listing");

                assert!(!pager.paging());
                assert_eq!(remote.lists(), 1);
            })
            .await;
    }

    /// A store that reports nothing held locally, as a server's does, without a remote, stops the
    /// pager paging without reading a payload, so a walk reads each revision from the store on its
    /// own.
    #[tokio::test]
    async fn a_store_without_a_remote_stops_the_pager_paging() {
        LORE_CONTEXT
            .scope(setup_test_execution(), async {
                let (stores, counting) = counted_client_stores().await;
                let revision = write_line(&stores.writer, Hash::default(), 1, 1).await[0];
                counting.report_durable_only();
                counting.take_reads();
                let mut pager = LinePager::new(stores.writer.clone(), permits());

                pager
                    .page_in(revision, u64::MAX, 0)
                    .await
                    .expect("no cancel ends a listing");

                assert!(!pager.paging());
                assert_eq!(counting.take_reads().payloads, 0);
            })
            .await;
    }
}

mod revision_by_metadata {
    use std::sync::Arc;

    use lore_base::runtime::LORE_CONTEXT;
    use lore_base::types::BranchId;
    use lore_base::types::Hash;
    use lore_revision::find::LineRevision;
    use lore_revision::find::MetadataWalk;
    use lore_revision::find::revision_by_metadata_local;
    use lore_revision::find::revision_by_metadata_paged;
    use lore_revision::find::revision_by_metadata_paged_from;
    use lore_revision::metadata::Metadata;
    use lore_revision::repository::RemoteState;
    use lore_revision::repository::RepositoryContext;
    use lore_revision::test_util::context_with_state;
    use lore_revision::test_util::write_state_revision;

    use crate::helper::setup_test_execution;
    use crate::immutable::serving::Serving;
    use crate::immutable::serving::serving_remote;
    use crate::paged_remote::Anchor;
    use crate::paged_remote::MARK;
    use crate::paged_remote::PagedRemote;
    use crate::paged_remote::RemoteRevision;
    use crate::paged_remote::ServedLine;
    use crate::paged_remote::anchors;
    use crate::paged_remote::client_on;
    use crate::paged_remote::client_on_storage;
    use crate::paged_remote::client_stores;
    use crate::paged_remote::paging_remote;
    use crate::paged_remote::remote_revision_in;
    use crate::paged_remote::served_remote;
    use crate::paged_remote::signature_of;
    use crate::paged_remote::stored_locally;
    use crate::paged_remote::thousand_pages;

    /// The key a marked revision's metadata holds.
    const MARKER: &str = "marker";

    /// The branch every revision's metadata names.
    fn branch() -> BranchId {
        BranchId::from([7; 16])
    }

    /// Metadata naming [`branch`], and holding [`MARKER`] with `marker` where given.
    fn metadata(marker: Option<&str>) -> Metadata {
        let mut metadata = Metadata::new();
        metadata.set_branch(branch()).expect("sets the branch");
        if let Some(marker) = marker {
            metadata
                .set_string(MARKER, marker)
                .expect("sets the marker");
        }
        metadata
    }

    /// Writes `metadata` to the local store of `write`, and returns its hash.
    async fn stored(write: &Arc<RepositoryContext>, metadata: &Metadata) -> Hash {
        metadata
            .serialize_local(write.clone())
            .await
            .expect("writes the metadata")
    }

    /// Writes through `write` a blob twice as large as revision metadata may be, of bytes generated
    /// from `seed` that do not compress, and answers its hash. The store splits a blob by its
    /// content, so the seed decides how many fragments the blob has.
    async fn stored_oversized(write: &Arc<RepositoryContext>, seed: u32) -> Hash {
        let mut bytes = vec![0u8; 2 * lore_revision::metadata::METADATA_MAX_SIZE];
        let mut seed = seed;
        for byte in &mut bytes {
            seed ^= seed << 13;
            seed ^= seed >> 17;
            seed ^= seed << 5;
            *byte = seed as u8;
        }
        lore_revision::immutable::write(
            write.clone(),
            Default::default(),
            bytes::Bytes::from(bytes),
            lore_storage::WriteOptions::default(),
        )
        .await
        .expect("writes the blob")
        .hash
    }

    /// Writes through `write` a line above `parent`, numbered from `first`, with the metadata hash
    /// of each revision in turn, and returns it oldest first.
    async fn write_line_of(
        write: &Arc<RepositoryContext>,
        mut parent: Hash,
        first: u64,
        metadata: &[Hash],
    ) -> Vec<Hash> {
        let mut line = Vec::with_capacity(metadata.len());
        for (offset, &metadata) in metadata.iter().enumerate() {
            parent = write_state_revision(write, parent, first + offset as u64, metadata).await;
            line.push(parent);
        }
        line
    }

    /// Whether metadata holds [`MARKER`].
    fn marked(metadata: &Metadata) -> bool {
        metadata.holds_key(MARKER)
    }

    /// The answer of a walk that finds `revision`, numbered `number`.
    fn found(revision: Hash, number: u64) -> MetadataWalk {
        MetadataWalk::Found {
            revision,
            number,
            branch: branch(),
        }
    }

    /// A local line of `count` revisions numbered from 1, marked at each of `marks`, and a context
    /// that reads it strictly. Returns the line oldest first.
    async fn local_line(count: u64, marks: &[u64]) -> (Arc<RepositoryContext>, Vec<Hash>) {
        let stores = client_stores().await;
        let plain = stored(&stores.writer, &metadata(None)).await;
        let mark = stored(&stores.writer, &metadata(Some("yes"))).await;
        let hashes: Vec<Hash> = (1..=count)
            .map(|number| if marks.contains(&number) { mark } else { plain })
            .collect();
        let line = write_line_of(&stores.writer, Hash::default(), 1, &hashes).await;
        (stores.strict_reader(), line)
    }

    /// A walk answers the newest revision whose metadata passes the test, the start included,
    /// whatever lies below it.
    #[tokio::test]
    async fn a_walk_answers_the_newest_revision_that_passes() {
        LORE_CONTEXT
            .scope(setup_test_execution(), async {
                let (reader, line) = local_line(5, &[2, 4]).await;

                for (start, expected) in [(4, 4), (3, 2), (5, 4), (2, 2)] {
                    let walk = revision_by_metadata_local(&reader, line[start - 1], 0, &marked)
                        .await
                        .expect("the store holds the line");

                    assert_eq!(
                        walk,
                        found(line[expected - 1], expected as u64),
                        "from {start}"
                    );
                }
            })
            .await;
    }

    /// A walk reads at most its depth of revisions, the start included: a match at the last
    /// revision the depth allows is found, and one a revision further is not.
    #[tokio::test]
    async fn a_walk_reads_at_most_its_depth() {
        LORE_CONTEXT
            .scope(setup_test_execution(), async {
                let (reader, line) = local_line(250, &[2, 100]).await;

                for (depth, expected) in [
                    (1, MetadataWalk::Absent),
                    (150, MetadataWalk::Absent),
                    (151, found(line[99], 100)),
                    (249, found(line[99], 100)),
                ] {
                    let walk = revision_by_metadata_local(&reader, line[249], depth, &marked)
                        .await
                        .expect("the store holds the line");

                    assert_eq!(walk, expected, "depth {depth}");
                }
                let (reader, line) = local_line(5, &[2]).await;
                for (depth, expected) in [(3, MetadataWalk::Absent), (4, found(line[1], 2))] {
                    let walk = revision_by_metadata_local(&reader, line[4], depth, &marked)
                        .await
                        .expect("the store holds the line");

                    assert_eq!(walk, expected, "depth {depth}");
                }
            })
            .await;
    }

    /// A walk that reaches the end of the line without a match is absent, whatever its depth.
    #[tokio::test]
    async fn a_walk_to_the_end_of_the_line_is_absent() {
        LORE_CONTEXT
            .scope(setup_test_execution(), async {
                let (reader, line) = local_line(3, &[]).await;

                for depth in [0, 3, 4, u32::MAX] {
                    let walk = revision_by_metadata_local(&reader, line[2], depth, &marked)
                        .await
                        .expect("the store holds the line");

                    assert_eq!(walk, MetadataWalk::Absent, "depth {depth}");
                }
            })
            .await;
    }

    /// A revision whose state names no metadata passes no test, and the walk reads on below it.
    #[tokio::test]
    async fn a_revision_without_metadata_passes_no_test() {
        LORE_CONTEXT
            .scope(setup_test_execution(), async {
                let stores = client_stores().await;
                let mark = stored(&stores.writer, &metadata(Some("yes"))).await;
                let line =
                    write_line_of(&stores.writer, Hash::default(), 1, &[mark, Hash::default()])
                        .await;

                let walk =
                    revision_by_metadata_local(&stores.strict_reader(), line[1], 0, &|_| true)
                        .await
                        .expect("the store holds the line");

                assert_eq!(walk, found(line[0], 1));
            })
            .await;
    }

    /// A parent link that names a blob larger than a revision state fails the walk as internal,
    /// as a blob that is not a revision state does, rather than as an oversized metadata blob.
    #[tokio::test]
    async fn a_parent_naming_a_larger_blob_fails_internal() {
        LORE_CONTEXT
            .scope(setup_test_execution(), async {
                let stores = client_stores().await;
                let large = stored(&stores.writer, &metadata(Some(&"x".repeat(1024)))).await;
                let plain = stored(&stores.writer, &metadata(None)).await;
                let start = write_state_revision(&stores.writer, large, 2, plain).await;

                let walk =
                    revision_by_metadata_local(&stores.strict_reader(), start, 0, &marked).await;

                assert!(
                    walk.as_ref().is_err_and(|err| err.is_internal()),
                    "{walk:?}"
                );
            })
            .await;
    }

    /// A state the local store lacks ends the walk as missing, naming the revision, where no
    /// revision above it passes; one above it that passes is found.
    #[tokio::test]
    async fn a_state_the_store_lacks_is_missing() {
        LORE_CONTEXT
            .scope(setup_test_execution(), async {
                let stores = client_stores().await;
                let plain = stored(&stores.writer, &metadata(None)).await;
                let mark = stored(&stores.writer, &metadata(Some("yes"))).await;
                let lacking = Hash::from([9; 32]);
                let line = write_line_of(&stores.writer, lacking, 2, &[mark, plain]).await;
                let reader = stores.strict_reader();

                let below = revision_by_metadata_local(&reader, line[0], 0, &|_| false).await;
                let above = revision_by_metadata_local(&reader, line[1], 0, &marked).await;

                assert_eq!(below.expect("reads"), MetadataWalk::Missing(lacking));
                assert_eq!(above.expect("reads"), found(line[0], 2));
            })
            .await;
    }

    /// Metadata the local store lacks ends the walk as missing, naming the revision whose metadata
    /// it is.
    #[tokio::test]
    async fn metadata_the_store_lacks_is_missing() {
        LORE_CONTEXT
            .scope(setup_test_execution(), async {
                let stores = client_stores().await;
                let mark = stored(&stores.writer, &metadata(Some("yes"))).await;
                let line = write_line_of(
                    &stores.writer,
                    Hash::default(),
                    1,
                    &[mark, Hash::from([8; 32])],
                )
                .await;

                let walk = revision_by_metadata_local(&stores.strict_reader(), line[1], 0, &marked)
                    .await
                    .expect("reads");

                assert_eq!(walk, MetadataWalk::Missing(line[1]));
            })
            .await;
    }

    /// A line of a thousand revisions only the remote holds, each with the metadata hash `plain`
    /// but the one numbered `marked_at`, whose metadata hash is `mark`.
    async fn remote_line_marked(plain: Hash, mark: Hash, marked_at: u64) -> Vec<RemoteRevision> {
        let scratch = crate::branch::null_repository().await;
        let mut line: Vec<RemoteRevision> = Vec::new();
        for number in 1..=1000 {
            let parent = line.last().map_or(Hash::default(), |below| below.signature);
            let metadata = if number == marked_at { mark } else { plain };
            line.push(remote_revision_in(&scratch, number, parent, metadata).await);
        }
        line
    }

    /// A walk through the remote pages its line in, and every page it requested has ended when it
    /// returns, whether it found a revision or read its depth. A walk with a depth requests no page
    /// below the last revision its depth lets it read.
    #[tokio::test]
    async fn a_paged_walk_ends_its_pages_on_return() {
        LORE_CONTEXT
            .scope(setup_test_execution(), async {
                for (depth, marked_at, expected, ahead) in [
                    (0, 750, Some(750), vec![800, 700, 600, 500]),
                    (250, 1, None, vec![800]),
                ] {
                    let stores = client_stores().await;
                    let plain = stored(&stores.writer, &metadata(None)).await;
                    let mark = stored(&stores.writer, &metadata(Some("yes"))).await;
                    let line = remote_line_marked(plain, mark, marked_at).await;
                    let mut remote = paging_remote(branch(), &line);
                    for number in [600, 500] {
                        remote = remote.stalling(Anchor::Number(number));
                    }
                    let remote = Arc::new(remote);
                    let client = client_on(&stores, remote.clone());

                    let walk =
                        revision_by_metadata_paged(&client, line[999].signature, depth, &marked);
                    tokio::pin!(walk);
                    let walk = tokio::select! {
                        walk = &mut walk => walk,
                        () = remote.unanswered(2) => {
                            remote.release_stalls();
                            walk.await
                        }
                    }
                    .expect("the remote lists the line");

                    let expected = expected.map_or(MetadataWalk::Absent, |number| {
                        found(line[number as usize - 1].signature, number)
                    });
                    assert_eq!(walk, expected, "depth {depth}");
                    assert_eq!(remote.lists_unanswered(), 0, "depth {depth}");
                    assert_eq!(remote.lists_abandoned(), 0, "depth {depth}");
                    assert_eq!(anchors(&remote).1, ahead, "depth {depth}");
                }
            })
            .await;
    }

    /// A walk through the remote whose start the local store holds, as a resolve at the remote
    /// leaves it, tests the start before it asks the remote for anything.
    #[tokio::test]
    async fn a_match_at_the_start_asks_the_remote_nothing() {
        LORE_CONTEXT
            .scope(setup_test_execution(), async {
                let stores = client_stores().await;
                let plain = stored(&stores.writer, &metadata(None)).await;
                let mark = stored(&stores.writer, &metadata(Some("yes"))).await;
                let line = remote_line_marked(plain, mark, 1000).await;
                let start =
                    write_state_revision(&stores.writer, line[998].signature, 1000, mark).await;
                assert_eq!(start, line[999].signature);
                let remote = Arc::new(paging_remote(branch(), &line));
                let client = client_on(&stores, remote.clone());

                let walk = revision_by_metadata_paged(&client, start, 0, &marked)
                    .await
                    .expect("the store holds the start");

                assert_eq!(walk, found(start, 1000));
                assert_eq!(remote.lists(), 0);
            })
            .await;
    }

    /// A walk through the remote with a depth, on a line whose revision numbers skip four numbers
    /// between revisions, reads several revisions with each page, and stores no state below the
    /// last revision its depth lets it read: its pages are bounded as if the line skipped no
    /// number, so the floor falls at each page.
    #[tokio::test]
    async fn a_depth_on_a_line_that_skips_numbers_pages_in_several_revisions_at_a_time() {
        LORE_CONTEXT
            .scope(setup_test_execution(), async {
                let stores = client_stores().await;
                let plain = stored(&stores.writer, &metadata(None)).await;
                let scratch = crate::branch::null_repository().await;
                let mut line: Vec<RemoteRevision> = Vec::new();
                for step in 1..=300 {
                    let parent = line.last().map_or(Hash::default(), |below| below.signature);
                    line.push(remote_revision_in(&scratch, step * 5, parent, plain).await);
                }
                let mut remote = PagedRemote::new(branch(), line[299].signature).holding(&line);
                for index in 0..line.len() {
                    let items = (index.saturating_sub(99)..=index)
                        .rev()
                        .map(|below| ((below as u64 + 1) * 5, line[below].signature))
                        .collect();
                    remote = remote.page(
                        Anchor::Signature(line[index].signature),
                        items,
                        Hash::default(),
                    );
                }
                let remote = Arc::new(remote);
                let client = client_on(&stores, remote.clone());
                let start =
                    write_state_revision(&stores.writer, line[298].signature, 1500, plain).await;

                let walk = revision_by_metadata_paged(&client, start, 100, &marked)
                    .await
                    .expect("the remote lists the line");

                assert_eq!(walk, MetadataWalk::Absent);
                assert_eq!(remote.lists(), 17);
                assert_eq!(
                    stored_locally(&client, &[line[200].signature, line[199].signature]).await,
                    [true, false]
                );
            })
            .await;
    }

    /// A context whose remote storage is `storage`, over a local store that holds the state of a
    /// revision with `metadata`. Returns the context and the revision.
    async fn start_over_remote_metadata(
        metadata: Hash,
        storage: Arc<crate::immutable::serving::ServingStorage>,
    ) -> (Arc<RepositoryContext>, Hash) {
        let stores = client_stores().await;
        let start = write_state_revision(&stores.writer, Hash::default(), 1, metadata).await;
        let remote = Arc::new(PagedRemote::new(branch(), start));
        (client_on_storage(&stores, remote, vec![storage]), start)
    }

    /// A walk through the remote that reaches metadata larger than revision metadata may be fails
    /// with `Oversized`.
    #[tokio::test]
    async fn oversized_metadata_at_the_remote_fails_oversized() {
        LORE_CONTEXT
            .scope(setup_test_execution(), async {
                let source = context_with_state(RemoteState::Offline).await;
                let oversized = stored_oversized(&source, 0x9e37_79b9).await;
                let storage = serving_remote(&source, Serving::default());
                let (client, start) = start_over_remote_metadata(oversized, storage).await;

                let walk = revision_by_metadata_paged(&client, start, 0, &|_| true).await;

                assert!(
                    walk.as_ref().is_err_and(|err| err.is_oversized()),
                    "{walk:?}"
                );
            })
            .await;
    }

    /// A remote that refuses the read of a revision's metadata fails the walk with its refusal.
    #[tokio::test]
    async fn a_refused_metadata_read_keeps_its_code() {
        LORE_CONTEXT
            .scope(setup_test_execution(), async {
                let source = context_with_state(RemoteState::Offline).await;
                let metadata = stored(&source, &metadata(Some("yes"))).await;
                let storage = serving_remote(
                    &source,
                    Serving::refusing(lore_transport::ProtocolError::from(
                        lore_base::error::NotAuthorized,
                    )),
                );
                let (client, start) = start_over_remote_metadata(metadata, storage).await;

                let walk = revision_by_metadata_paged(&client, start, 0, &marked).await;

                assert!(
                    walk.as_ref().is_err_and(|err| err.is_not_authorized()),
                    "{walk:?}"
                );
            })
            .await;
    }

    /// Whether metadata holds the mark of a [`ServedLine`].
    fn holds_mark(metadata: &Metadata) -> bool {
        metadata.holds_key(MARK)
    }

    /// A walk through the remote down a long line only the remote holds reads each revision's
    /// metadata with the page that lists it: a request a page, each metadata blob fetched once by
    /// its page's cache, the pages' fetches at once, and no state on its own. A second walk asks
    /// the remote's revision list and storage nothing.
    #[tokio::test]
    async fn a_paged_walk_reads_the_metadata_with_its_pages() {
        LORE_CONTEXT
            .scope(setup_test_execution(), async {
                let served = ServedLine::new(branch(), 1000, 1).await;
                let line = &served.line;
                let remote = Arc::new(served.remote(&thousand_pages(line, false)));
                let stores = client_stores().await;
                let client = served.client(&stores, remote.clone());

                let walk =
                    revision_by_metadata_paged(&client, line[999].signature, 0, &holds_mark).await;

                assert_eq!(
                    walk.expect("the remote lists the line"),
                    found(line[0].signature, 1)
                );
                assert_eq!(
                    anchors(&remote),
                    (
                        vec![signature_of(line, 1000), signature_of(line, 900)],
                        vec![800, 700, 600, 500, 400, 300, 200, 100]
                    )
                );
                assert_eq!(remote.lists(), 10);
                assert_eq!(served.states_asked(), 0);
                assert_eq!(served.metadata_asked(), 1000);
                assert_eq!(served.storage.gets(), 1000);
                assert!(served.storage.peak() > 1, "{}", served.storage.peak());
                assert_eq!(served.stored_in(&client).await, (true, true));

                let again =
                    revision_by_metadata_paged(&client, line[999].signature, 0, &holds_mark).await;

                assert_eq!(
                    again.expect("the store holds the line"),
                    found(line[0].signature, 1)
                );
                assert_eq!(remote.lists(), 10);
                assert_eq!(served.storage.gets(), 1000);
            })
            .await;
    }

    /// A walk through the remote with a depth reads its pages, and the metadata they cache, no
    /// further down the line than the last revision its depth lets it read, and requests no page
    /// ahead below it.
    #[tokio::test]
    async fn a_depth_bounds_the_pages_a_paged_walk_requests() {
        LORE_CONTEXT
            .scope(setup_test_execution(), async {
                let served = ServedLine::new(branch(), 1000, 0).await;
                let line = &served.line;
                let remote = Arc::new(served.remote(&thousand_pages(line, false)));
                let stores = client_stores().await;
                let client = served.client(&stores, remote.clone());

                let walk =
                    revision_by_metadata_paged(&client, line[999].signature, 250, &holds_mark)
                        .await;

                assert_eq!(
                    walk.expect("the remote lists the line"),
                    MetadataWalk::Absent
                );
                assert_eq!(
                    anchors(&remote),
                    (
                        vec![signature_of(line, 1000), signature_of(line, 900)],
                        vec![800]
                    )
                );
                assert_eq!(served.states_asked(), 0);
                assert_eq!(served.metadata_asked(), 250);
                assert_eq!(
                    stored_locally(&client, &[line[750].signature, line[749].signature]).await,
                    [true, false]
                );
                assert_eq!(
                    stored_locally(&client, &served.metadata[749..=750]).await,
                    [false, true]
                );
            })
            .await;
    }

    /// A walk through the remote from a start whose state the caller read reads no state of the
    /// start, tests the start's metadata first, goes on from its parent, and counts the start
    /// against its depth.
    #[tokio::test]
    async fn a_paged_walk_from_a_read_start_reads_no_state_of_it() {
        LORE_CONTEXT
            .scope(setup_test_execution(), async {
                let stores = client_stores().await;
                let plain = stored(&stores.writer, &metadata(None)).await;
                let mark = stored(&stores.writer, &metadata(Some("yes"))).await;
                let line = write_line_of(&stores.writer, Hash::default(), 1, &[mark]).await;
                let remote = Arc::new(PagedRemote::new(branch(), line[0]));
                let client = client_on(&stores, remote.clone());
                let start = LineRevision {
                    revision: Hash::from([9; 32]),
                    number: 2,
                    parent: line[0],
                    metadata: plain,
                };

                let walk = revision_by_metadata_paged_from(&client, start, 0, &marked)
                    .await
                    .expect("the store holds the parent");
                let shallow = revision_by_metadata_paged_from(&client, start, 1, &marked)
                    .await
                    .expect("the walk reads the start alone");
                let marked_start = LineRevision {
                    metadata: mark,
                    ..start
                };
                let at_start = revision_by_metadata_paged_from(&client, marked_start, 1, &marked)
                    .await
                    .expect("the walk reads the start alone");

                assert_eq!(walk, found(line[0], 1));
                assert_eq!(shallow, MetadataWalk::Absent);
                assert_eq!(at_start, found(start.revision, 2));
                assert_eq!(remote.lists(), 0);
            })
            .await;
    }

    /// A walk through the remote from a start whose state the caller read, and whose metadata only
    /// the remote holds, reads the start's page no further down the line than its depth lets it
    /// read.
    #[tokio::test]
    async fn a_depth_bounds_the_page_of_a_read_start() {
        LORE_CONTEXT
            .scope(setup_test_execution(), async {
                for depth in [1, 3] {
                    let served = ServedLine::new(branch(), 1000, 0).await;
                    let line = &served.line;
                    let remote = Arc::new(served.remote(&thousand_pages(line, false)));
                    let stores = client_stores().await;
                    let client = served.client(&stores, remote.clone());
                    let start = LineRevision {
                        revision: line[999].signature,
                        number: 1000,
                        parent: line[998].signature,
                        metadata: served.metadata[999],
                    };

                    let walk = revision_by_metadata_paged_from(&client, start, depth, &holds_mark)
                        .await
                        .expect("the remote lists the line");

                    assert_eq!(walk, MetadataWalk::Absent, "depth {depth}");
                    assert_eq!(remote.lists(), 1, "depth {depth}");
                    assert_eq!(served.metadata_asked(), depth as usize, "depth {depth}");
                    assert_eq!(served.states_asked(), 0, "depth {depth}");
                }
            })
            .await;
    }

    /// A walk through the remote whose read of a state fails answers the match it read above that
    /// state, and fails with the read's error where nothing above it matches.
    #[tokio::test]
    async fn a_failed_state_read_below_a_match_answers_the_match() {
        LORE_CONTEXT
            .scope(setup_test_execution(), async {
                let stores = client_stores().await;
                let plain = stored(&stores.writer, &metadata(None)).await;
                let mark = stored(&stores.writer, &metadata(Some("yes"))).await;
                let source = client_stores().await.writer;
                let remote_only = write_line_of(&source, Hash::default(), 1, &[plain, plain]).await;
                let line = write_line_of(&stores.writer, remote_only[1], 3, &[mark, plain]).await;
                let storage = serving_remote(
                    &source,
                    Serving::refusing(lore_transport::ProtocolError::from(
                        lore_base::error::NotAuthorized,
                    )),
                );
                let remote = Arc::new(PagedRemote::new(branch(), line[1]));
                let client = client_on_storage(&stores, remote, vec![storage]);

                let walk = revision_by_metadata_paged(&client, line[1], 0, &marked).await;
                let unmatched = revision_by_metadata_paged(&client, line[1], 0, &|_| false).await;

                assert_eq!(walk.expect("the match is read"), found(line[0], 3));
                assert!(
                    unmatched.as_ref().is_err_and(|err| err.is_not_authorized()),
                    "{unmatched:?}"
                );
            })
            .await;
    }

    /// A walk through the remote whose page fails to cache the metadata of the revisions it lists
    /// reads each metadata blob on its own, and answers the revision it would have answered.
    #[tokio::test]
    async fn a_failed_metadata_cache_of_a_page_answers_the_right_revision() {
        LORE_CONTEXT
            .scope(setup_test_execution(), async {
                let served = ServedLine::serving(branch(), 3, 1, |_| {
                    Serving::failing_first_gets(lore_transport::ProtocolError::internal(
                        "the first get of each content fails",
                    ))
                })
                .await;
                let line = &served.line;
                let remote = Arc::new(served.remote(&[(signature_of(line, 3), 3, 1)]));
                let stores = client_stores().await;
                let client = served.client(&stores, remote.clone());

                let walk =
                    revision_by_metadata_paged(&client, line[2].signature, 0, &holds_mark).await;

                assert_eq!(
                    walk.expect("each read fetches its metadata"),
                    found(line[0].signature, 1)
                );
                assert_eq!(remote.lists(), 1);
                assert_eq!(served.states_asked(), 0);
                for metadata in &served.metadata {
                    assert_eq!(
                        served
                            .storage
                            .gets_of(lore_base::types::Address::zero_context_hash(*metadata)),
                        2,
                        "the failed cache and the read each ask once"
                    );
                }
                assert_eq!(served.storage.gets(), 6);
            })
            .await;
    }

    /// A walk through the remote whose page lists a revision with metadata larger than revision
    /// metadata may be fetches every fragment of that blob with the page's metadata, then fails
    /// with `Oversized` where it reads it.
    #[tokio::test]
    async fn an_oversized_metadata_blob_a_page_lists_is_fetched_whole_before_its_read_refuses_it() {
        LORE_CONTEXT
            .scope(setup_test_execution(), async {
                let source = client_stores().await;
                let oversized = stored_oversized(&source.writer, 0x2545_f491).await;
                let plain = stored(&source.writer, &metadata(None)).await;
                let scratch_metadata = [plain, oversized, plain];
                let mut line: Vec<RemoteRevision> = Vec::new();
                for (number, &metadata) in (1..).zip(&scratch_metadata) {
                    let parent = line.last().map_or(Hash::default(), |below| below.signature);
                    line.push(remote_revision_in(&source.writer, number, parent, metadata).await);
                }
                let storage = serving_remote(&source.writer, Serving::default());
                let remote = Arc::new(served_remote(
                    branch(),
                    &line,
                    &scratch_metadata,
                    &[(signature_of(&line, 3), 3, 1)],
                ));
                let stores = client_stores().await;
                let client = client_on_storage(&stores, remote.clone(), vec![storage.clone()]);

                let walk = revision_by_metadata_paged(&client, line[2].signature, 0, &marked).await;

                let root = lore_base::types::Address::zero_context_hash(oversized);
                let plain = lore_base::types::Address::zero_context_hash(plain);
                assert!(
                    walk.as_ref().is_err_and(|err| err.is_oversized()),
                    "{walk:?}"
                );
                assert_eq!(storage.gets_of(root), 1);
                assert_eq!(storage.gets_of(plain), 1);
                assert_eq!(
                    storage.gets(),
                    31,
                    "the root, 29 leaves and the plain metadata"
                );
                assert_eq!(
                    storage.bytes() - storage.bytes_of(root) - storage.bytes_of(plain),
                    2 * lore_revision::metadata::METADATA_MAX_SIZE,
                    "the leaves carry the whole blob"
                );
                assert_eq!(remote.lists(), 1);
            })
            .await;
    }
}

mod find_walk {
    use std::sync::Arc;

    use lore_base::error::NotAuthenticated;
    use lore_base::error::NotAuthorized;
    use lore_base::runtime::LORE_CONTEXT;
    use lore_base::types::BranchId;
    use lore_base::types::Hash;
    use lore_error_set::FfiError;
    use lore_revision::branch::BranchError;
    use lore_revision::find::FindError;
    use lore_revision::find::revision_by_metadata;
    use lore_revision::find::revision_by_number;
    use lore_revision::find::walk_floor;
    use lore_revision::interface::LoreGlobalArgs;
    use lore_revision::repository::RepositoryContext;
    use lore_revision::repository::status::compare_with_remote;
    use lore_revision::state::State;
    use lore_transport::ProtocolError;

    use crate::helper::cancellable_test_execution;
    use crate::helper::setup_test_execution;
    use crate::helper::test_execution_with;
    use crate::paged_remote::Anchor;
    use crate::paged_remote::MARK;
    use crate::paged_remote::PagedRemote;
    use crate::paged_remote::RemoteRevision;
    use crate::paged_remote::ServedLine;
    use crate::paged_remote::anchors;
    use crate::paged_remote::client_stores;
    use crate::paged_remote::signature_of;
    use crate::paged_remote::span;
    use crate::paged_remote::store_damaged;
    use crate::paged_remote::stored_locally;
    use crate::paged_remote::thousand_pages;

    /// The branch of the remote's line.
    fn branch() -> BranchId {
        BranchId::from([7; 16])
    }

    /// The pages of a walk down a line of 300 revisions from its newest: two of its own by hash
    /// signature, and the one below by number.
    fn walk_pages(line: &[RemoteRevision]) -> [(Anchor, u64, u64); 3] {
        [
            (signature_of(line, 300), 300, 201),
            (signature_of(line, 200), 200, 101),
            (Anchor::Number(100), 100, 1),
        ]
    }

    /// Finds the marked revision from the branch latest of the remote of `client`.
    async fn find_marked(client: Arc<RepositoryContext>) -> Result<Hash, FindError> {
        revision_by_metadata(client, branch(), Hash::default(), MARK, None).await
    }

    /// Finds the revision numbered `number` from the branch latest of the remote of `client`, under
    /// the global arguments `globals`.
    async fn find_number(
        client: Arc<RepositoryContext>,
        number: u64,
        globals: LoreGlobalArgs,
    ) -> Result<Hash, FindError> {
        LORE_CONTEXT
            .scope(
                test_execution_with(globals),
                revision_by_number(client, branch(), Hash::default(), number),
            )
            .await
    }

    /// A find by metadata down a long line only the remote holds reads two pages of its own by
    /// hash signature and keeps the pages below requested ahead by revision number: a request a
    /// page, not a revision. The pages store every state and metadata blob of the line locally,
    /// each metadata blob fetched once, the pages' fetches at once, and no state on its own. A
    /// second find asks the remote's revision list and storage nothing.
    #[tokio::test]
    async fn a_long_find_by_metadata_reads_pages_ahead_with_their_metadata() {
        LORE_CONTEXT
            .scope(setup_test_execution(), async {
                let served = ServedLine::new(branch(), 1000, 1).await;
                let line = &served.line;
                let remote = Arc::new(served.remote(&thousand_pages(line, false)));
                let stores = client_stores().await;
                let client = served.client(&stores, remote.clone());

                let found = find_marked(client.clone()).await;

                assert_eq!(found.ok(), Some(line[0].signature));
                assert_eq!(
                    anchors(&remote),
                    (
                        vec![signature_of(line, 1000), signature_of(line, 900)],
                        vec![800, 700, 600, 500, 400, 300, 200, 100]
                    )
                );
                assert_eq!(remote.lists(), 10);
                assert_eq!(served.states_asked(), 0);
                assert_eq!(served.metadata_asked(), 1000);
                assert_eq!(served.storage.gets(), 1000);
                assert!(served.storage.peak() > 1, "{}", served.storage.peak());
                assert_eq!(served.stored_in(&client).await, (true, true));

                let again = find_marked(client).await;

                assert_eq!(again.ok(), Some(line[0].signature));
                assert_eq!(remote.lists(), 10);
                assert_eq!(served.storage.gets(), 1000);
            })
            .await;
    }

    /// A find by number down a long line the remote cannot list by that number reads its pages as
    /// a find by metadata does, and stores every state of the line locally, but fetches no metadata
    /// but that of the revision its pager reads the line's branch from. A second find walks the
    /// local store alone, and asks the remote's revision list and storage nothing.
    #[tokio::test]
    async fn a_long_find_by_number_reads_pages_ahead_without_metadata() {
        LORE_CONTEXT
            .scope(setup_test_execution(), async {
                let served = ServedLine::new(branch(), 1000, 0).await;
                let line = &served.line;
                let remote = Arc::new(served.remote(&thousand_pages(line, false)));
                let stores = client_stores().await;
                let client = served.client(&stores, remote.clone());

                let found = find_number(client.clone(), 1, LoreGlobalArgs::default()).await;

                assert_eq!(found.ok(), Some(line[0].signature));
                assert_eq!(
                    anchors(&remote),
                    (
                        vec![signature_of(line, 1000), signature_of(line, 900)],
                        vec![800, 700, 600, 500, 400, 300, 200, 100, 1]
                    )
                );
                assert_eq!(remote.lists(), 11);
                assert_eq!(served.states_asked(), 0);
                assert_eq!(served.metadata_asked(), 1);
                assert!(served.stored_in(&client).await.0);
                let gets = served.storage.gets();

                let again = find_number(client, 1, LoreGlobalArgs::default()).await;

                assert_eq!(again.ok(), Some(line[0].signature));
                assert_eq!(remote.lists(), 11);
                assert_eq!(served.storage.gets(), gets);
            })
            .await;
    }

    /// A find by number above that of the branch latest, on a line the local store holds, walks
    /// the store alone and finds no revision, asking the remote's revision list nothing.
    #[tokio::test]
    async fn a_find_by_number_above_the_line_the_store_holds_finds_none() {
        LORE_CONTEXT
            .scope(setup_test_execution(), async {
                let served = ServedLine::new(branch(), 300, 0).await;
                let line = &served.line;
                let remote = Arc::new(served.remote(&walk_pages(line)));
                let stores = client_stores().await;
                let client = served.client(&stores, remote.clone());
                let found = find_number(client.clone(), 250, LoreGlobalArgs::default()).await;
                assert_eq!(found.ok(), Some(line[249].signature));
                let lists = remote.lists();

                let above = find_number(client, 301, LoreGlobalArgs::default()).await;

                assert!(matches!(above, Err(FindError::Internal(_))), "{above:?}");
                assert_eq!(remote.lists(), lists);
            })
            .await;
    }

    /// A find with a search limit reads its pages no further down the line than the last revision
    /// the limit lets it read.
    #[tokio::test]
    async fn a_find_with_a_search_limit_reads_its_pages_down_to_the_limit() {
        LORE_CONTEXT
            .scope(setup_test_execution(), async {
                let served = ServedLine::new(branch(), 1000, 0).await;
                let line = &served.line;
                let remote = Arc::new(served.remote(&thousand_pages(line, false)));
                let stores = client_stores().await;
                let client = served.client(&stores, remote.clone());

                let found = lore_revision::find::find_revision(
                    client.clone(),
                    branch(),
                    Hash::default(),
                    0,
                    false,
                    Some(250),
                    |_, _| lore_revision::find::FindMatchResult::Continue,
                )
                .await;

                assert!(matches!(found, Err(FindError::Internal(_))), "{found:?}");
                assert_eq!(
                    stored_locally(&client, &[line[750].signature, line[749].signature]).await,
                    vec![true, false]
                );
            })
            .await;
    }

    /// A find that ends within its first page requests no page ahead.
    #[tokio::test]
    async fn a_short_find_requests_no_pages_ahead() {
        LORE_CONTEXT
            .scope(setup_test_execution(), async {
                let served = ServedLine::new(branch(), 300, 250).await;
                let line = &served.line;
                let remote = Arc::new(served.remote(&walk_pages(line)));
                let stores = client_stores().await;

                let found = find_marked(served.client(&stores, remote.clone())).await;

                assert_eq!(found.ok(), Some(line[249].signature));
                assert_eq!(
                    anchors(&remote),
                    (vec![signature_of(line, 300)], Vec::new())
                );
                assert_eq!(served.states_asked(), 0);
            })
            .await;
    }

    /// Where the remote refuses to list the line, a find reads each revision on its own.
    #[tokio::test]
    async fn a_find_the_remote_refuses_to_page_reads_each_revision_on_its_own() {
        LORE_CONTEXT
            .scope(setup_test_execution(), async {
                let served = ServedLine::new(branch(), 300, 290).await;
                let line = &served.line;
                let remote = Arc::new(
                    served
                        .remote(&[])
                        .failing(signature_of(line, 300), ProtocolError::internal("refused")),
                );
                let stores = client_stores().await;

                let found = find_marked(served.client(&stores, remote.clone())).await;

                assert_eq!(found.ok(), Some(line[289].signature));
                assert_eq!(remote.lists(), 1);
                assert_eq!(served.states_asked(), 11);
            })
            .await;
    }

    /// A find by number from the branch latest asks the remote for the page holding the number,
    /// and walks nothing.
    #[tokio::test]
    async fn a_find_by_number_asks_for_the_page_holding_it() {
        LORE_CONTEXT
            .scope(setup_test_execution(), async {
                let served = ServedLine::new(branch(), 300, 0).await;
                let line = &served.line;
                let remote = Arc::new(served.remote(&[(Anchor::Number(150), 199, 101)]));
                let stores = client_stores().await;

                let found = find_number(
                    served.client(&stores, remote.clone()),
                    150,
                    LoreGlobalArgs::default(),
                )
                .await;

                assert_eq!(found.ok(), Some(line[149].signature));
                assert_eq!(anchors(&remote), (Vec::new(), vec![150]));
                assert_eq!(served.states_asked(), 0);
                assert_eq!(served.metadata_asked(), 0);
            })
            .await;
    }

    /// Where the remote lists no page for the number, a find by number walks the line down to it,
    /// its pages read no further down than the number, and fetches no metadata.
    #[tokio::test]
    async fn a_find_by_number_the_remote_cannot_list_walks_down_to_it() {
        LORE_CONTEXT
            .scope(setup_test_execution(), async {
                let served = ServedLine::new(branch(), 300, 0).await;
                let line = &served.line;
                let remote = Arc::new(served.remote(&walk_pages(line)));
                let stores = client_stores().await;

                let found = find_number(
                    served.client(&stores, remote.clone()),
                    150,
                    LoreGlobalArgs::default(),
                )
                .await;

                assert_eq!(found.ok(), Some(line[149].signature));
                assert_eq!(
                    anchors(&remote),
                    (
                        vec![signature_of(line, 300), signature_of(line, 200)],
                        vec![150]
                    )
                );
                assert_eq!(served.states_asked(), 0);
                assert_eq!(served.metadata_asked(), 0);
            })
            .await;
    }

    /// Where the remote refuses the caller the page holding the number, a find by number fails with
    /// the refusal, and asks the remote nothing more.
    #[tokio::test]
    async fn a_find_by_number_the_remote_refuses_to_list_reports_the_refusal() {
        LORE_CONTEXT
            .scope(setup_test_execution(), async {
                for refusal in [
                    ProtocolError::from(NotAuthenticated),
                    ProtocolError::from(NotAuthorized),
                ] {
                    let served = ServedLine::new(branch(), 300, 0).await;
                    let line = &served.line;
                    let remote = Arc::new(
                        served
                            .remote(&walk_pages(line))
                            .failing(Anchor::Number(150), refusal.clone()),
                    );
                    let stores = client_stores().await;

                    let found = find_number(
                        served.client(&stores, remote.clone()),
                        150,
                        LoreGlobalArgs::default(),
                    )
                    .await;

                    let Err(err) = found else {
                        panic!("a refused find by number fails, found {found:?}");
                    };
                    assert_eq!(err.ffi_code(), refusal.ffi_code(), "{err:?}");
                    assert_eq!(anchors(&remote), (Vec::new(), vec![150]));
                    assert_eq!(served.states_asked(), 0);
                }
            })
            .await;
    }

    /// Where the page the remote lists for the number holds that revision without its own state, a
    /// find by number walks the line down to it, and reads none of the states that page carries on
    /// its own.
    #[tokio::test]
    async fn a_find_by_number_whose_listed_revision_lacks_its_state_walks_down_to_it() {
        LORE_CONTEXT
            .scope(setup_test_execution(), async {
                let served = ServedLine::new(branch(), 300, 0).await;
                let line = &served.line;
                let held: Vec<RemoteRevision> = line
                    .iter()
                    .filter(|revision| revision.signature != line[149].signature)
                    .cloned()
                    .collect();
                let remote = Arc::new(
                    PagedRemote::new(branch(), line[299].signature)
                        .holding(&held)
                        .page(Anchor::Number(150), span(line, 199, 101), Hash::default()),
                );
                let stores = client_stores().await;

                let found = find_number(
                    served.client(&stores, remote.clone()),
                    150,
                    LoreGlobalArgs::default(),
                )
                .await;

                assert_eq!(found.ok(), Some(line[149].signature));
                assert_eq!(anchors(&remote).1, [150]);
                assert_eq!(served.states_asked(), 102);
            })
            .await;
    }

    /// A find by number from a given revision asks the remote nothing by number, and walks the
    /// line from that revision.
    #[tokio::test]
    async fn a_find_by_number_from_a_given_revision_asks_nothing_by_number() {
        LORE_CONTEXT
            .scope(setup_test_execution(), async {
                let served = ServedLine::new(branch(), 300, 0).await;
                let line = &served.line;
                let mut pages = walk_pages(line).to_vec();
                pages.push((Anchor::Number(150), 199, 101));
                let remote = Arc::new(served.remote(&pages));
                let stores = client_stores().await;
                let client = served.client(&stores, remote.clone());

                let found = revision_by_number(client, branch(), line[299].signature, 150).await;

                assert_eq!(found.ok(), Some(line[149].signature));
                assert_eq!(anchors(&remote).1, Vec::<u64>::new());
            })
            .await;
    }

    /// A find by number from the branch latest whose local read of a state fails other than on a
    /// miss, on a client that tells the two apart, fails, and asks the remote's revision list
    /// nothing.
    #[tokio::test]
    async fn a_find_by_number_over_a_damaged_local_state_fails() {
        LORE_CONTEXT
            .scope(setup_test_execution(), async {
                let served = ServedLine::new(branch(), 300, 0).await;
                let line = &served.line;
                let remote = Arc::new(served.remote(&[(Anchor::Number(150), 199, 101)]));
                let stores = client_stores().await;
                let client = served.strict_client(&stores, remote.clone());
                store_damaged(&client, line[299].signature).await;

                let found = find_number(client, 150, LoreGlobalArgs::default()).await;

                assert!(
                    found.as_ref().is_err_and(|err| err.is_internal()),
                    "{found:?}"
                );
                assert_eq!(remote.lists(), 0);
            })
            .await;
    }

    /// A local-only find by number asks the remote nothing, and walks the local branch alone.
    #[tokio::test]
    async fn a_local_only_find_by_number_asks_the_remote_nothing() {
        LORE_CONTEXT
            .scope(setup_test_execution(), async {
                let served = ServedLine::new(branch(), 300, 0).await;
                let remote = Arc::new(served.remote(&[(Anchor::Number(150), 199, 101)]));
                let stores = client_stores().await;
                let globals = LoreGlobalArgs {
                    local: 1,
                    ..Default::default()
                };

                let found = find_number(served.client(&stores, remote.clone()), 150, globals).await;

                assert!(
                    found.as_ref().is_err_and(|err| err.is_internal()),
                    "{found:?}"
                );
                assert_eq!(remote.lists(), 0);
            })
            .await;
    }

    /// A find by metadata over a line whose states the local store holds, as a find by number
    /// leaves them, without their metadata, reads the line's pages again for the metadata: the
    /// pages' fetches at once rather than a blob a request.
    #[tokio::test]
    async fn a_find_by_metadata_over_states_stored_without_metadata_reads_their_pages() {
        LORE_CONTEXT
            .scope(setup_test_execution(), async {
                let served = ServedLine::new(branch(), 1000, 1).await;
                let line = &served.line;
                let remote = Arc::new(served.remote(&thousand_pages(line, false)));
                let stores = client_stores().await;
                let client = served.client(&stores, remote.clone());
                find_number(client.clone(), 1, LoreGlobalArgs::default())
                    .await
                    .expect("the line holds revision number 1");
                assert_eq!(served.stored_in(&client).await, (true, false));
                assert_eq!(served.storage.peak(), 1);
                let lists = remote.lists();

                let found = find_marked(client.clone()).await;

                assert_eq!(found.ok(), Some(line[0].signature));
                assert_eq!(remote.lists(), lists + 10);
                assert_eq!(served.states_asked(), 0);
                assert_eq!(served.metadata_asked(), 1000);
                assert!(served.storage.peak() > 1, "{}", served.storage.peak());
                assert_eq!(served.stored_in(&client).await, (true, true));
            })
            .await;
    }

    /// A walk for whether a revision is on the history of another reads the page of its first
    /// revision down to the revision's number, in one request, and stores no state below it.
    #[tokio::test]
    async fn an_on_history_walk_reads_its_first_page_down_to_the_revision() {
        LORE_CONTEXT
            .scope(setup_test_execution(), async {
                let served = ServedLine::new(branch(), 300, 0).await;
                let line = &served.line;
                let remote = Arc::new(served.remote(&walk_pages(line)));
                let stores = client_stores().await;
                let client = served.client(&stores, remote.clone());

                let on_history = lore_revision::find::try_is_on_history(
                    client.clone(),
                    line[299].signature,
                    line[249].signature,
                    250,
                    Some(lore_revision::branch::MAX_DIVERGENT_HISTORY_LENGTH),
                )
                .await;

                assert_eq!(on_history.ok(), Some(true));
                assert_eq!(
                    anchors(&remote),
                    (vec![signature_of(line, 300)], Vec::new())
                );
                assert_eq!(
                    crate::paged_remote::stored_locally(
                        &client,
                        &[line[249].signature, line[248].signature]
                    )
                    .await,
                    [true, false]
                );
            })
            .await;
    }

    /// A status check for whether the remote latest is on the history of a diverged branch latest,
    /// down a long line only the remote holds, reads its pages no further down than the remote
    /// latest's revision number, and requests no page ahead below it.
    #[tokio::test]
    async fn an_on_history_check_requests_no_page_below_its_stop() {
        LORE_CONTEXT
            .scope(setup_test_execution(), async {
                let served = ServedLine::new(branch(), 1000, 0).await;
                let line = &served.line;
                let mut pages = vec![
                    (signature_of(line, 999), 999, 900),
                    (signature_of(line, 899), 899, 800),
                ];
                for top in (99..=799).rev().step_by(100) {
                    pages.push((Anchor::Number(top), top, top.saturating_sub(99).max(1)));
                }
                let remote = Arc::new(served.remote(&pages));
                let stores = client_stores().await;
                let client = served.client(&stores, remote.clone());
                let latest = State::deserialize(client.clone(), line[999].signature)
                    .await
                    .expect("reading the branch latest");
                let remote_latest = State::deserialize(client.clone(), line[849].signature)
                    .await
                    .expect("reading the remote latest");

                let compared = compare_with_remote(
                    &client,
                    branch(),
                    &latest,
                    &remote_latest,
                    true,
                    Hash::default(),
                )
                .await;

                assert_eq!(compared, (true, false));
                assert_eq!(
                    anchors(&remote),
                    (
                        vec![signature_of(line, 999), signature_of(line, 899)],
                        Vec::new()
                    )
                );
                assert_eq!(
                    stored_locally(&client, &[line[850].signature, line[848].signature]).await,
                    [true, false]
                );
            })
            .await;
    }

    /// A common-ancestor search whose walks' page listing a cancel of the call ends fails as
    /// cancelled, and its walks read no revision on their own.
    #[tokio::test]
    async fn a_common_ancestor_search_whose_listing_a_cancel_of_the_call_ends_fails_as_cancelled() {
        let call = lore_revision::runtime::Cancellation::new();
        let served = ServedLine::new(branch(), 300, 0).await;
        let line = &served.line;
        let remote = Arc::new(
            served
                .remote(&[])
                .cancelling(signature_of(line, 300), call.clone()),
        );
        let stores = client_stores().await;
        let client = served.client(&stores, remote.clone());

        let search = LORE_CONTEXT
            .scope(
                cancellable_test_execution(call),
                Box::pin(lore_revision::branch::search_common_ancestor_from_merges(
                    client,
                    branch(),
                    line[299].signature,
                    branch(),
                    line[299].signature,
                    Hash::default(),
                )),
            )
            .await;

        assert!(
            matches!(search, Err(BranchError::Cancelled(_))),
            "{search:?}"
        );
        assert_eq!(served.states_asked(), 0);
    }

    /// A common-ancestor search whose walks' page listing the remote answers as cancelled, on a
    /// call that is not cancelled, stops paging: its walks read the revision on their own and find
    /// it as the common ancestor.
    #[tokio::test]
    async fn a_common_ancestor_search_the_remote_answers_as_cancelled_reads_on() {
        LORE_CONTEXT
            .scope(setup_test_execution(), async {
                let served = ServedLine::new(branch(), 300, 0).await;
                let line = &served.line;
                let remote = Arc::new(served.remote(&[]).failing(
                    signature_of(line, 300),
                    ProtocolError::from(lore_base::error::Cancelled),
                ));
                let stores = client_stores().await;
                let client = served.client(&stores, remote.clone());

                let search = Box::pin(lore_revision::branch::search_common_ancestor_from_merges(
                    client,
                    branch(),
                    line[299].signature,
                    branch(),
                    line[299].signature,
                    Hash::default(),
                ))
                .await
                .expect("the search reads each revision on its own");

                assert_eq!(search.found, Some(line[299].signature));
                assert!(served.states_asked() > 0);
            })
            .await;
    }

    /// The floor of a walk with a limit is the number of the last revision it can read on a line
    /// that skips no number, raised to the walk's own floor, and that own floor without a limit.
    /// Before the first revision the floor is above any revision number.
    #[test]
    fn a_walk_floor_bounds_the_pages_by_the_revisions_left() {
        assert_eq!(walk_floor(300, Some(4), 0), 296);
        assert_eq!(walk_floor(300, Some(4), 298), 298);
        assert_eq!(walk_floor(300, Some(400), 7), 7);
        assert_eq!(walk_floor(300, None, 7), 7);
        assert_eq!(walk_floor(u64::MAX, Some(5), 0), u64::MAX - 5);
    }
}

mod on_history {
    use lore_base::types::Hash;
    use lore_revision::find::try_is_on_history;

    use crate::branch::write_branch_revision;
    use crate::branch::write_line;
    use crate::branch::write_merge_revision;
    use crate::race_fixture::null_repository;
    use crate::race_fixture::with_execution;

    /// A merge holds the revision it merged in, its other parent, on its history, though the
    /// merge's line of first parents passes that revision's number without reaching it.
    #[tokio::test]
    async fn a_merge_holds_its_other_parent_on_its_history() {
        Box::pin(with_execution(async {
            let repository = null_repository().await;
            let line = write_line(&repository, Hash::default(), 1, 2).await;
            let merged_in = write_branch_revision(&repository, line[0], 2, 1).await;
            let merge = write_merge_revision(&repository, line[1], merged_in, 3).await;

            let on_history = try_is_on_history(repository, merge, merged_in, 2, None).await;

            assert_eq!(on_history.ok(), Some(true));
        }))
        .await;
    }
}
