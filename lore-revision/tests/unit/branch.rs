// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
use std::collections::VecDeque;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;
use std::time::Duration;

use bytes::Bytes;
use futures::TryStreamExt;
use lore_base::error::AddressNotFound;
use lore_base::error::BranchNotFound;
use lore_base::error::Cancelled;
use lore_base::error::Disconnected;
use lore_base::error::NotAuthorized;
use lore_base::error::SlowDown;
use lore_base::lore_spawn;
use lore_base::lore_spawn_blocking;
use lore_base::runtime::LORE_CONTEXT;
use lore_base::runtime::core_blocking_threads;
use lore_base::runtime::thread_counts;
use lore_base::types::Address;
use lore_base::types::BranchPoint;
use lore_base::types::Context;
use lore_base::types::Hash;
use lore_error_set::FfiError;
use lore_error_set::Internal;
use lore_revision::change;
use lore_revision::change::FileAction;
use lore_revision::change::NodeChange;
use lore_revision::event::LoreEvent;
use lore_revision::immutable;
use lore_revision::interface::ExecutionContext;
use lore_revision::interface::LoreEventCallback;
use lore_revision::interface::LoreGlobalArgs;
use lore_revision::lore::*;
use lore_revision::node::Node;
use lore_revision::node::NodeFlags;
use lore_revision::node::ROOT_NODE;
use lore_revision::relay::EventDispatcher;
use lore_revision::repository::BranchSwitchOptions;
use lore_revision::repository::LocalReads;
use lore_revision::repository::RepositoryContext;
use lore_revision::repository::SALT_LORE;
use lore_revision::revision;
use lore_revision::revision::DiffItem;
use lore_revision::state;
use lore_revision::state::State;
use lore_revision::state::allow_all_repositories;
use lore_storage::KeyType;
use lore_storage::MutableStore;
use lore_storage::ReadOptions;
use lore_storage::StoreError;
use lore_storage::WriteOptions;
use lore_storage::hash_function_arg;
use lore_transport::ProtocolError;
use tokio::sync::mpsc;
use tokio::task::JoinSet;

mod advance;
mod carry;
mod forced_create;
mod merge_pins;
mod merge_source;
mod push;
mod races;
mod repin;

use lore_revision::branch::*;
use lore_revision::test_util::BranchStep;
use lore_revision::util::path::RelativePathBuf;
use lore_storage::test_util::Answered;
use lore_storage::test_util::HookedImmutableStore;
use lore_storage::test_util::HookedStore;
use lore_storage::test_util::ImmutableCall;
use lore_storage::test_util::ReadFault;
use lore_storage::test_util::StoreCall;
use lore_storage::test_util::answered;

use crate::branch_races::BEE;
use crate::branch_races::OLD;
use crate::branch_races::RACED;
use crate::branch_races::SEA;
use crate::branch_races::Start;
use crate::helper::committed_repository;
use crate::helper::create_branch_on_instance;
use crate::helper::forced_execution;
use crate::helper::in_memory;
use crate::helper::in_place;
use crate::helper::recorded;
use crate::helper::setup_test_execution;
use crate::helper::stage_paths;
use crate::helper::test_execution_with;
use crate::helper::test_file_write;
use crate::paged_remote::PagedRemote;
use crate::paged_remote::above_unverified;
use crate::paged_remote::anchors;
use crate::paged_remote::branch_metadata;
use crate::paged_remote::client_stores;
use crate::paged_remote::hooked_client_stores;
use crate::paged_remote::paging_remote;
use crate::paged_remote::remote_line;
use crate::paged_remote::writing_client_on;
use crate::race_fixture::branch_id;
use crate::race_fixture::branch_point;
use crate::race_fixture::create_on;
use crate::race_fixture::mapped;
use crate::race_fixture::revision;
use crate::race_fixture::with_execution;

/// The fixtures of this module that tests of other unit test binaries share, each binary using a
/// part of them.
#[allow(dead_code)]
mod fixture;
pub(crate) use fixture::*;

/// The keys of a branch's values in the mutable store hash the lower-case hex of the repository
/// and branch ids, whose digits here cover `0` to `f`: the expected values are the keys the stores
/// already hold for these ids, so a change to the encoding fails here.
#[test]
fn branch_keys_hash_the_lower_case_hex_of_the_ids() {
    let repository: RepositoryId = "00112233445566778899aabbccddeeff"
        .parse()
        .expect("a repository id");
    let branch: BranchId = "fedcba98765432100123456789abcdef"
        .parse()
        .expect("a branch id");
    let key = |hex: &str| hex.parse::<Hash>().expect("a key");

    assert_eq!(
        [
            mutable_key(SALT_LORE, LATEST, repository, branch),
            revision_step_key(SALT_LORE, repository, branch, 1234, 100),
            revision_list_step_key(SALT_LORE, repository, branch, 1234, 100),
        ],
        [
            (
                key("8814b6c01de6ebaf28014bba0d7c525fa2e22d65fe9edb78be95e0cb6c6c0a3d"),
                KeyType::BranchLatestPointer
            ),
            (
                key("0559528277025a9a765665a5912c0c47993dc4d4a4cfd1a641f3c2ca999aad10"),
                KeyType::Untyped
            ),
            (
                key("c85784409597ca859b4bc8922b30ccf7b2300de0080ce9da7ff2ee3dced2f4a6"),
                KeyType::Untyped
            ),
        ]
    );
}

/// A branch merging the branch it was created from: the shared branch is the
/// target itself, so the target side contributes its tip and the source side
/// the revision it branched at.
#[test]
fn shared_branch_point_when_target_is_a_parent_of_source() {
    let shared = find_shared_branch_point(
        branch_id(1),
        revision(10),
        &[branch_point(2, 20), branch_point(3, 30)],
        branch_id(2),
        revision(21),
        &[branch_point(3, 30)],
    )
    .expect("The target branch is named by the source stack");

    assert_eq!(
        shared.branch,
        branch_id(2),
        "The target branch is the shared one"
    );
    assert_eq!(shared.source_point, revision(20));
    assert_eq!(shared.target_point, revision(21));
}

/// The same relation seen from the other side.
#[test]
fn shared_branch_point_when_source_is_a_parent_of_target() {
    let shared = find_shared_branch_point(
        branch_id(2),
        revision(21),
        &[branch_point(3, 30)],
        branch_id(1),
        revision(10),
        &[branch_point(2, 20), branch_point(3, 30)],
    )
    .expect("The source branch is named by the target stack");

    assert_eq!(
        shared.branch,
        branch_id(2),
        "The source branch is the shared one"
    );
    assert_eq!(shared.source_point, revision(21));
    assert_eq!(shared.target_point, revision(20));
}

/// Siblings created from the default branch, which is where both stacks end.
#[test]
fn sibling_branches_of_the_root_branch_meet_at_their_branch_points() {
    let shared = find_shared_branch_point(
        branch_id(1),
        revision(10),
        &[branch_point(9, 20)],
        branch_id(2),
        revision(11),
        &[branch_point(9, 21)],
    )
    .expect("Both stacks name the same branch");

    assert_eq!(
        shared.branch,
        branch_id(9),
        "A third branch both descend from"
    );
    assert_eq!(shared.source_point, revision(20));
    assert_eq!(shared.target_point, revision(21));
}

/// Branch points are matched on branch id, so stacks recording different
/// revisions below the shared branch make no difference to which branch is
/// shared or which points are returned.
#[test]
fn stacks_are_matched_on_branch_id_alone() {
    let shared = find_shared_branch_point(
        branch_id(1),
        revision(10),
        &[branch_point(5, 20), branch_point(9, 30)],
        branch_id(2),
        revision(11),
        &[branch_point(5, 21), branch_point(9, 31)],
    )
    .expect("Both stacks name branch 5");

    assert_eq!(shared.source_point, revision(20));
    assert_eq!(shared.target_point, revision(21));
}

/// The nearest shared branch wins, not the deepest.
#[test]
fn nearest_shared_branch_is_matched_first() {
    let shared = find_shared_branch_point(
        branch_id(1),
        revision(10),
        &[branch_point(5, 20), branch_point(9, 30)],
        branch_id(2),
        revision(11),
        &[branch_point(5, 21), branch_point(9, 30)],
    )
    .expect("Both stacks name branch 5 and branch 9");

    assert_eq!(
        shared.source_point,
        revision(20),
        "Branch 5 is nearer than branch 9 and has to be the shared branch"
    );
}

#[test]
fn stacks_sharing_no_branch_are_unresolvable() {
    assert!(
        find_shared_branch_point(
            branch_id(1),
            revision(10),
            &[branch_point(5, 20)],
            branch_id(2),
            revision(11),
            &[branch_point(6, 21)],
        )
        .is_none(),
        "Stacks naming unrelated branches cannot be resolved"
    );
}

#[test]
fn empty_stacks_are_unresolvable() {
    assert!(
        find_shared_branch_point(
            branch_id(1),
            revision(10),
            &[],
            branch_id(2),
            revision(11),
            &[],
        )
        .is_none(),
        "Without stacks there is nothing to match"
    );
}

/// A child branch's stack is its branch point, then the parent's stack: the one the parent's
/// metadata holds, the one branch point an older client recorded without a stack, or none.
#[test]
fn child_stack_puts_the_branch_point_ahead_of_the_parents_stack() {
    let point = branch_point(9, 90);
    let parent = |stack: Vec<BranchPoint>| {
        let mut metadata = lore_revision::metadata::Metadata::new();
        metadata_populate(&mut metadata, branch_id(1), "parent", "", "ana", 0, stack)
            .expect("populates the parent's metadata");
        metadata
    };
    let mut older = lore_revision::metadata::Metadata::new();
    older
        .set_context(PARENT_DEPRECATED, branch_id(2))
        .expect("sets the parent");
    older
        .set_hash(BRANCH_POINT_DEPRECATED, revision(20))
        .expect("sets the branch point");

    assert_eq!(
        child_stack(
            point.clone(),
            &parent(vec![branch_point(2, 20), branch_point(3, 30)])
        ),
        [point.clone(), branch_point(2, 20), branch_point(3, 30)]
    );
    assert_eq!(
        child_stack(point.clone(), &older),
        [point.clone(), branch_point(2, 20)]
    );
    assert_eq!(child_stack(point.clone(), &parent(Vec::new())), [point]);
}

/// The creator filter reads a blob's creator only where it names one: with no filter, a blob
/// without a creator, as older clients wrote, costs no allocation, where a read of the missing
/// entry would build an error. A filter keeps a blob whose creator equals it, compared
/// case-sensitively, and leaves out a blob without a creator.
#[test]
fn metadata_creator_matches_reads_the_creator_only_for_a_filter() {
    let mut creatorless = lore_revision::metadata::Metadata::new();
    creatorless
        .set_string(NAME, "older")
        .expect("sets the name");
    let mut by_ana = lore_revision::metadata::Metadata::new();
    by_ana.set_string(CREATOR, "ana").expect("sets the creator");

    let (kept, allocated) = crate::util::allocations_during(|| {
        metadata_creator_matches(None, std::hint::black_box(&creatorless))
    });

    assert!(kept);
    assert_eq!(
        allocated, 0,
        "allocations of a creator read no filter needs"
    );
    assert!(!metadata_creator_matches(Some("ana"), &creatorless));
    assert!(metadata_creator_matches(Some("ana"), &by_ana));
    assert!(!metadata_creator_matches(Some("Ana"), &by_ana));
}

/// Write a merge revision, carrying the revision merged in as its other parent.
pub(crate) async fn write_merge_revision(
    repository: &Arc<RepositoryContext>,
    parent_self: Hash,
    parent_other: Hash,
    revision_number: u64,
) -> Hash {
    let token = repository
        .try_write_token()
        .expect("a null context carries a write token");
    let state = State::new();
    state.set_parent_self(parent_self);
    state.set_parent_other(parent_other);
    state.set_revision_number(revision_number);
    state
        .serialize(repository.clone(), token)
        .await
        .expect("serializing the revision state")
}

/// The branch point of a branch that has not moved since it was created is
/// still on the line of the branch it was created from.
#[tokio::test]
async fn history_line_reaches_the_older_revision() {
    Box::pin(with_execution(async {
        let repository = null_repository().await;
        let line = write_line(&repository, Hash::default(), 1, 3).await;

        let found = find_revision_in_history_line(repository, line[2], 3, line[0], 1)
            .await
            .expect("the search must not fail on readable lines");

        assert_eq!(found, HistoryLineSearch::Reached);
    }))
    .await;
}

/// Two branch points at the same revision need no search at all.
#[tokio::test]
async fn history_line_reaches_the_same_revision_on_both_sides() {
    Box::pin(with_execution(async {
        let repository = null_repository().await;
        let line = write_line(&repository, Hash::default(), 1, 2).await;

        let found = find_revision_in_history_line(repository, line[1], 2, line[1], 2)
            .await
            .expect("the search must not fail");

        assert_eq!(found, HistoryLineSearch::Reached);
    }))
    .await;
}

/// The rewritten-branch shape: two revisions on sibling lines under a common
/// parent. The line passes the sibling's number without reaching it, which is
/// what tells the caller to go looking for where the lines meet.
#[tokio::test]
async fn history_line_diverges_from_a_sibling_line() {
    Box::pin(with_execution(async {
        let repository = null_repository().await;
        let shared = write_line(&repository, Hash::default(), 1, 2).await;
        let newer = write_revision(&repository, shared[1], 13).await;
        let older = write_revision(&repository, shared[1], 3).await;

        let found = find_revision_in_history_line(repository, newer, 13, older, 3)
            .await
            .expect("passing the older revision's number is not a failure");

        assert_eq!(
            found,
            HistoryLineSearch::Diverged,
            "The sibling is not on the line, and claiming it is would put an unproven base in the diff"
        );
    }))
    .await;
}

#[tokio::test]
async fn history_line_diverges_from_a_line_sharing_no_revision() {
    Box::pin(with_execution(async {
        let repository = null_repository().await;
        let newer = write_line(&repository, Hash::default(), 11, 3).await;
        let older = write_line(&repository, Hash::default(), 1, 3).await;

        let found = find_revision_in_history_line(
            repository,
            *newer.last().unwrap(),
            13,
            *older.last().unwrap(),
            3,
        )
        .await
        .expect("running out of line is not a failure");

        assert_eq!(
            found,
            HistoryLineSearch::Diverged,
            "Reporting a base here would put a revision in the diff that is on neither line"
        );
    }))
    .await;
}

mod find_common_revision_in_history_lines {
    use lore_revision::runtime::Cancellation;

    use super::*;
    use crate::helper::cancellable_test_execution;
    use crate::paged_remote::CountingStore;
    use crate::paged_remote::PagedRemote;
    use crate::paged_remote::RemoteRevision;
    use crate::paged_remote::branch_metadata;
    use crate::paged_remote::client_on;
    use crate::paged_remote::counted_client_stores;
    use crate::paged_remote::remote_line;
    use crate::paged_remote::signature_of;
    use crate::paged_remote::span;
    use crate::paged_remote::stored_locally;

    /// A line whose load fails, here at a cancel of the call, lets the other line's load write
    /// the states it read to the local store before the search fails, rather than cutting the
    /// writes short.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_failed_line_lets_the_other_line_write_the_states_it_read() {
        let call = Cancellation::new();
        LORE_CONTEXT
            .scope(cancellable_test_execution(call.clone()), async {
                let (stores, counting) = counted_client_stores().await;
                let failing =
                    remote_line(100, branch_metadata(&stores, BranchId::from([3; 16])).await).await;
                let read =
                    remote_line(100, branch_metadata(&stores, BranchId::from([4; 16])).await).await;
                let remote = Arc::new(
                    PagedRemote::new(BranchId::from([4; 16]), read[99].signature)
                        .holding(&read)
                        .page(
                            signature_of(&read, 100),
                            span(&read, 100, 1),
                            Hash::default(),
                        )
                        .cancelling(signature_of(&failing, 100), call.clone()),
                );
                let client = client_on(&stores, remote);
                counting.hold_puts_of([read[99].signature]);

                assert_the_read_line_is_stored_before_the_search_fails(
                    client, &counting, &call, &failing, &read,
                )
                .await;
            })
            .await;
    }

    /// A line whose next batch fails, here at a cancel of the call, lets the other line's next
    /// batch write the states it read to the local store before the search fails.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_failed_next_batch_lets_the_other_line_write_the_states_it_read() {
        let call = Cancellation::new();
        LORE_CONTEXT
            .scope(cancellable_test_execution(call.clone()), async {
                let (stores, counting) = counted_client_stores().await;
                let failing =
                    remote_line(150, branch_metadata(&stores, BranchId::from([5; 16])).await).await;
                let read =
                    remote_line(150, branch_metadata(&stores, BranchId::from([6; 16])).await).await;
                let remote = Arc::new(
                    PagedRemote::new(BranchId::from([6; 16]), read[149].signature)
                        .holding(&read)
                        .holding(&failing)
                        .page(
                            signature_of(&read, 150),
                            span(&read, 150, 51),
                            Hash::default(),
                        )
                        .page(signature_of(&read, 50), span(&read, 50, 1), Hash::default())
                        .page(
                            signature_of(&failing, 150),
                            span(&failing, 150, 51),
                            Hash::default(),
                        )
                        .cancelling(signature_of(&failing, 50), call.clone()),
                );
                let client = client_on(&stores, remote);
                counting.hold_puts_of([read[49].signature]);

                assert_the_read_line_is_stored_before_the_search_fails(
                    client, &counting, &call, &failing, &read,
                )
                .await;
            })
            .await;
    }

    /// Searches from the heads of `failing` and `read`, where a cancel of `call` ends a page
    /// request of `failing` and `counting` holds a write of a state of `read` until both have
    /// happened, and asserts that the search fails as cancelled after every state of `read` is
    /// stored, with no held write cut short.
    async fn assert_the_read_line_is_stored_before_the_search_fails(
        client: Arc<RepositoryContext>,
        counting: &CountingStore,
        call: &Cancellation,
        failing: &[RemoteRevision],
        read: &[RemoteRevision],
    ) {
        let head = |line: &[RemoteRevision]| line.last().expect("a line has a head").signature;
        let mut search = std::pin::pin!(find_common_revision_in_history_lines(
            client.clone(),
            head(failing),
            head(read),
        ));
        let searched = tokio::time::timeout(Duration::from_secs(10), async move {
            tokio::select! {
                biased;
                searched = &mut search => searched,
                () = async {
                    counting.put_held().await;
                    call.cancelled().await;
                } => {
                    counting.release_puts();
                    search.await
                }
            }
        })
        .await
        .expect("the search ends within ten seconds");

        let error = searched.expect_err("the cancelled line fails the search");
        assert!(error.is_cancelled(), "{error:?}");
        assert_eq!(counting.puts_cut(), 0, "no write of the other line is cut");
        let line: Vec<Hash> = read.iter().map(|revision| revision.signature).collect();
        assert_eq!(stored_locally(&client, &line).await, vec![true; line.len()]);
    }

    /// Two lines that split under a shared parent meet again at that parent.
    #[tokio::test]
    async fn history_lines_meet_where_they_split() {
        Box::pin(with_execution(async {
            let repository = null_repository().await;
            let shared = write_line(&repository, Hash::default(), 1, 2).await;
            let one = write_revision(&repository, shared[1], 13).await;
            let other = write_revision(&repository, shared[1], 3).await;

            let met = Box::pin(find_common_revision_in_history_lines(
                repository, one, other,
            ))
            .await
            .expect("the search must not fail on readable lines");

            assert_eq!(
                met,
                Some(shared[1]),
                "The revision the two lines split at is the newest they share"
            );
        }))
        .await;
    }

    /// The newest shared revision wins, not the first one reached on either line.
    #[tokio::test]
    async fn history_lines_meet_at_the_newest_shared_revision() {
        Box::pin(with_execution(async {
            let repository = null_repository().await;
            let shared = write_line(&repository, Hash::default(), 1, 3).await;
            let one = write_revision(&repository, shared[2], 13).await;
            let other = write_revision(&repository, shared[2], 4).await;

            let met = Box::pin(find_common_revision_in_history_lines(
                repository, one, other,
            ))
            .await
            .expect("the search must not fail on readable lines");

            assert_eq!(met, Some(shared[2]));
        }))
        .await;
    }

    /// A line that reaches the newest shared revision a batch before the other still meets the
    /// other there, not at an older shared revision both lines load in the later batch.
    #[tokio::test]
    async fn history_lines_meet_at_the_newest_shared_revision_a_batch_apart() {
        Box::pin(with_execution(async {
            let repository = null_repository().await;
            let shared = write_line(&repository, Hash::default(), 1, 120).await;
            let one = write_line(&repository, shared[119], 1000, 5).await;
            let other = write_line(&repository, shared[119], 2000, 100).await;

            let met = Box::pin(find_common_revision_in_history_lines(
                repository, one[4], other[99],
            ))
            .await
            .expect("the search must not fail on readable lines");

            assert_eq!(met, Some(shared[119]));
        }))
        .await;
    }

    /// Siblings at equal numbers are not shared, so both lines pass them and meet at
    /// the shared revision below.
    #[tokio::test]
    async fn history_lines_pass_siblings_at_equal_numbers_to_the_shared_revision_below() {
        Box::pin(with_execution(async {
            let repository = null_repository().await;
            let shared = write_line(&repository, Hash::default(), 1, 3).await;
            let one_sibling = write_branch_revision(&repository, shared[2], 4, 1).await;
            let other_sibling = write_branch_revision(&repository, shared[2], 4, 2).await;
            let one = write_line(&repository, one_sibling, 5, 2).await;
            let other = write_line(&repository, other_sibling, 5, 1).await;

            let met = Box::pin(find_common_revision_in_history_lines(
                repository, one[1], other[0],
            ))
            .await
            .expect("the search must not fail on readable lines");

            assert_eq!(met, Some(shared[2]));
        }))
        .await;
    }

    /// A line whose revision numbers do not decrease does not follow self parents,
    /// so the search fails rather than answering from it.
    #[tokio::test]
    async fn a_history_line_whose_numbers_do_not_decrease_fails_the_search() {
        Box::pin(with_execution(async {
            let repository = null_repository().await;
            let parent = write_revision(&repository, Hash::default(), 5).await;
            let child = write_revision(&repository, parent, 3).await;
            let other = write_line(&repository, Hash::default(), 1, 2).await;

            let error = Box::pin(find_common_revision_in_history_lines(
                repository, child, other[1],
            ))
            .await
            .expect_err("the line from child rises in number to its parent");

            assert!(error.is_internal(), "{error:?}");
        }))
        .await;
    }

    /// A batch is loaded only for the line whose oldest revision has the higher
    /// number, so the store is read for the line below only once the lines need it:
    /// three batches of `one`, and the first of `other`, which reaches the shared
    /// revision before `one` does.
    #[tokio::test]
    async fn history_lines_load_the_line_below_only_once_it_is_needed() {
        Box::pin(with_execution(async {
            let (stores, counting) = crate::paged_remote::counted_client_stores().await;
            let repository = stores.writer.clone();
            let shared = write_line(&repository, Hash::default(), 1, 150).await;
            let one = write_line(&repository, shared[149], 1000, 250).await;
            let other = write_line(&repository, shared[149], 151, 1).await;
            counting.take_reads();

            let met = Box::pin(find_common_revision_in_history_lines(
                repository, one[249], other[0],
            ))
            .await
            .expect("the search must not fail on readable lines");

            assert_eq!(met, Some(shared[149]));
            assert_eq!(
                counting.take_reads().payloads,
                400,
                "a state read for each revision of four batches of 100"
            );
        }))
        .await;
    }

    /// A page that lists a revision on a line without its own state fails the search, whether
    /// the state is missing, cut short, or another revision's, and whether the revision is the one
    /// asked for or one below it.
    #[tokio::test]
    async fn history_lines_fail_where_a_page_lists_a_revision_without_its_own_state() {
        Box::pin(with_execution(async {
            for case in above_unverified(Hash::default()).await {
                let unrelated = write_line(&case.writer, Hash::default(), 1, 2).await;

                let met = Box::pin(find_common_revision_in_history_lines(
                    case.client,
                    case.local,
                    unrelated[1],
                ))
                .await;

                assert!(
                    met.as_ref().is_err_and(|error| error.is_internal()),
                    "{} state for {}: {met:?}",
                    case.kind,
                    case.position
                );
            }
        }))
        .await;
    }

    #[tokio::test]
    async fn history_lines_that_share_no_revision_meet_nowhere() {
        Box::pin(with_execution(async {
            let repository = null_repository().await;
            let one = write_line(&repository, Hash::default(), 1, 3).await;
            let other = write_line(&repository, Hash::default(), 11, 3).await;

            let met = Box::pin(find_common_revision_in_history_lines(
                repository,
                *one.last().unwrap(),
                *other.last().unwrap(),
            ))
            .await
            .expect("running out of line is not a failure");

            assert_eq!(met, None);
        }))
        .await;
    }

    #[tokio::test]
    async fn history_lines_that_cannot_be_read_meet_nowhere() {
        Box::pin(with_execution(async {
            let repository = null_repository().await;

            let met = Box::pin(find_common_revision_in_history_lines(
                repository,
                revision(200),
                revision(201),
            ))
            .await
            .expect("an unreadable line is not a failure of the search");

            assert_eq!(met, None);
        }))
        .await;
    }

    /// A page the remote serves from a cached segment also holds revisions newer than the one it
    /// was asked for. Those are not on the line below it, so they cannot be where the lines meet.
    #[tokio::test]
    async fn history_lines_meet_where_they_split_when_a_remote_page_starts_above_its_anchor() {
        Box::pin(with_execution(async {
            let branched = crate::paged_remote::branched_from_cached_segment().await;

            let met = Box::pin(find_common_revision_in_history_lines(
                branched.client,
                branched.remote_line[5],
                branched.local,
            ))
            .await
            .expect("the search must not fail on readable lines");

            assert_eq!(
                met,
                Some(branched.remote_line[2]),
                "The local branch was created from revision 3"
            );
        }))
        .await;
    }
}

/// A branch that has not moved since it was created: its branch point is still
/// on the line of the branch it was created from, so that point is the answer.
#[tokio::test]
async fn common_ancestor_is_the_branch_point_still_on_the_line() {
    Box::pin(with_execution(async {
        let repository = null_repository().await;
        let main_line = write_line(&repository, Hash::default(), 1, 4).await;

        let found = find_common_ancestor_from_branch_points(
            repository,
            branch_id(1),
            revision(10),
            &[BranchPoint {
                branch: branch_id(9),
                revision: main_line[1],
            }],
            branch_id(9),
            main_line[3],
            &[],
        )
        .await
        .expect("the search must not fail on readable lines");

        assert_eq!(
            found,
            Some(main_line[1]),
            "The branch point is reached by following the shared branch back"
        );
    }))
    .await;
}

/// A rewritten shared branch: the two points sit on lines that split below
/// them, and the answer is where those lines meet.
#[tokio::test]
async fn common_ancestor_is_where_rewritten_lines_meet() {
    Box::pin(with_execution(async {
        let repository = null_repository().await;
        let shared = write_line(&repository, Hash::default(), 1, 2).await;
        let source_point = write_revision(&repository, shared[1], 13).await;
        let target_point = write_revision(&repository, shared[1], 3).await;

        let found = find_common_ancestor_from_branch_points(
            repository,
            branch_id(1),
            revision(10),
            &[BranchPoint {
                branch: branch_id(9),
                revision: source_point,
            }],
            branch_id(2),
            revision(11),
            &[BranchPoint {
                branch: branch_id(9),
                revision: target_point,
            }],
        )
        .await
        .expect("the search must not fail on readable lines");

        assert_eq!(found, Some(shared[1]));
    }))
    .await;
}

/// Branch points of equal revision number cannot reach one another, whatever
/// their hashes. The answer still comes from following both lines to where
/// they meet, rather than from taking one of the points.
#[tokio::test]
async fn common_ancestor_of_equal_numbered_points_is_where_lines_meet() {
    Box::pin(with_execution(async {
        let repository = null_repository().await;
        // Same number, different parents, so the two are distinct revisions
        // that provably cannot reach one another.
        let shared = write_line(&repository, Hash::default(), 1, 2).await;
        let source_point = write_revision(&repository, shared[1], 3).await;
        let target_point = write_revision(&repository, shared[0], 3).await;

        let found = find_common_ancestor_from_branch_points(
            repository,
            branch_id(1),
            revision(10),
            &[BranchPoint {
                branch: branch_id(9),
                revision: source_point,
            }],
            branch_id(2),
            revision(11),
            &[BranchPoint {
                branch: branch_id(9),
                revision: target_point,
            }],
        )
        .await
        .expect("the search must not fail on readable lines");

        assert_eq!(
            found,
            Some(shared[0]),
            "The lines meet at the revision they both descend from"
        );
    }))
    .await;
}

/// Nothing found either way still answers, with the older of the two branch
/// points. That point is a guess. The caller's merge search checks it.
#[tokio::test]
async fn common_ancestor_falls_back_to_the_older_branch_point() {
    Box::pin(with_execution(async {
        let repository = null_repository().await;
        let source_line = write_line(&repository, Hash::default(), 11, 2).await;
        let target_line = write_line(&repository, Hash::default(), 1, 2).await;

        let found = find_common_ancestor_from_branch_points(
            repository,
            branch_id(1),
            revision(10),
            &[BranchPoint {
                branch: branch_id(9),
                revision: source_line[1],
            }],
            branch_id(2),
            revision(11),
            &[BranchPoint {
                branch: branch_id(9),
                revision: target_line[1],
            }],
        )
        .await
        .expect("falling back is not a failure");

        assert_eq!(
            found,
            Some(target_line[1]),
            "The lower numbered branch point is the guess, and it is never zero"
        );
    }))
    .await;
}

/// The common ancestor [`search_common_ancestor_from_merges`] finds.
async fn find_common_ancestor_from_merges(
    repository: Arc<RepositoryContext>,
    source_branch: BranchId,
    source_revision: Hash,
    target_branch: BranchId,
    target_revision: Hash,
    floor_revision: Hash,
) -> Result<Option<Hash>, BranchError> {
    Box::pin(search_common_ancestor_from_merges(
        repository,
        source_branch,
        source_revision,
        target_branch,
        target_revision,
        floor_revision,
    ))
    .await
    .map(|search| search.found)
}

/// A trunk 2000 revisions past the branch point, against a search depth of 500,
/// with the branch having merged the trunk once in between. The base is the
/// revision that merge carried across, which only the merge search can find.
#[tokio::test]
async fn common_ancestor_finds_an_earlier_merge_beyond_the_search_depth() {
    Box::pin(with_execution(async {
        let repository = null_repository().await;
        // Numbers chosen to sit either side of the search depth the way the
        // reported case does: 2000 revisions of trunk since the branch point,
        // against a depth of 500.
        let trunk = write_line(&repository, Hash::default(), 1, 3000).await;
        let branch_point = trunk[999];
        let merged_in = trunk[1499];
        let trunk_tip = *trunk.last().expect("the trunk has revisions");

        let branch_first = write_branch_revision(&repository, branch_point, 1001, 200).await;
        let branch_merge = write_merge_revision(&repository, branch_first, merged_in, 1501).await;

        let target_stack = [BranchPoint {
            branch: branch_id(9),
            revision: branch_point,
        }];

        let from_points = Box::pin(find_common_ancestor_from_branch_points(
            repository.clone(),
            branch_id(9),
            trunk_tip,
            &[],
            branch_id(1),
            branch_merge,
            &target_stack,
        ))
        .await
        .expect("exhausting the depth is not a failure");

        assert_eq!(
            from_points,
            Some(branch_point),
            "Out of depth, the branch points can only offer the branch point"
        );

        let from_merges = find_common_ancestor_from_merges(
            repository,
            branch_id(9),
            trunk_tip,
            branch_id(1),
            branch_merge,
            branch_point,
        )
        .await
        .expect("the walk must not fail on readable history");

        assert_eq!(
            from_merges,
            Some(merged_in),
            "The revision the earlier merge carried across is the base, not the branch point"
        );
    }))
    .await;
}

/// The trunk merged the branch 1499 revisions below its tip, three times the
/// search depth. The base is the branch revision the trunk holds, reached through
/// the trunk's merge revision.
#[tokio::test]
async fn common_ancestor_is_what_the_trunk_already_merged_of_the_branch() {
    Box::pin(with_execution(async {
        let repository = null_repository().await;
        let trunk_below = write_line(&repository, Hash::default(), 1, 1500).await;
        let branch_point = trunk_below[999];

        let branch_first = write_branch_revision(&repository, branch_point, 1001, 220).await;
        let branch_merged = write_branch_revision(&repository, branch_first, 1002, 221).await;
        // The branch carried on after the trunk took it, so its tip is not what
        // the trunk holds.
        let branch_tip = write_branch_revision(&repository, branch_merged, 1003, 222).await;

        let trunk_merge = write_merge_revision(
            &repository,
            *trunk_below.last().expect("the trunk has revisions"),
            branch_merged,
            1501,
        )
        .await;
        let trunk_above = write_line(&repository, trunk_merge, 1502, 1499).await;
        let trunk_tip = *trunk_above.last().expect("the trunk has revisions");

        let target_stack = [BranchPoint {
            branch: branch_id(9),
            revision: branch_point,
        }];

        let from_points = Box::pin(find_common_ancestor_from_branch_points(
            repository.clone(),
            branch_id(9),
            trunk_tip,
            &[],
            branch_id(1),
            branch_tip,
            &target_stack,
        ))
        .await
        .expect("exhausting the depth is not a failure");

        assert_eq!(
            from_points,
            Some(branch_point),
            "Out of depth, the branch points can only offer the branch point"
        );

        let from_merges = find_common_ancestor_from_merges(
            repository,
            branch_id(9),
            trunk_tip,
            branch_id(1),
            branch_tip,
            branch_point,
        )
        .await
        .expect("the walk must not fail on readable history");

        assert_eq!(
            from_merges,
            Some(branch_merged),
            "The base is the branch revision the trunk already merged, not the branch point"
        );
    }))
    .await;
}

/// Two branches that parted at a branch point and never merged. Both walks reach the branch
/// point, and nothing above it, so the search proves that no merge joins them.
#[tokio::test]
async fn merges_search_proves_nothing_joins_branches_that_never_merged() {
    Box::pin(with_execution(async {
        let repository = null_repository().await;
        let trunk = write_line(&repository, Hash::default(), 1, 1500).await;
        let branch_point = trunk[999];
        let trunk_tip = *trunk.last().expect("the trunk has revisions");
        let branch_first = write_branch_revision(&repository, branch_point, 1001, 230).await;
        let branch_tip = write_branch_revision(&repository, branch_first, 1002, 231).await;

        let search = search_common_ancestor_from_merges(
            repository,
            branch_id(9),
            trunk_tip,
            branch_id(1),
            branch_tip,
            branch_point,
        )
        .await
        .expect("the walk must not fail on readable history");

        assert_eq!(
            search,
            MergeSearch {
                found: Some(branch_point),
                none_above_floor: true,
                floor_unrefuted: false,
            },
            "Only the branch point is reached from both sides"
        );
    }))
    .await;
}

/// The branch merged the trunk once since the branch point, so the search finds a base above
/// the floor and proves nothing about merges.
#[tokio::test]
async fn merges_search_proves_nothing_once_a_merge_joins_the_branches() {
    Box::pin(with_execution(async {
        let repository = null_repository().await;
        let trunk = write_line(&repository, Hash::default(), 1, 1500).await;
        let branch_point = trunk[999];
        let merged_in = trunk[1199];
        let trunk_tip = *trunk.last().expect("the trunk has revisions");
        let branch_first = write_branch_revision(&repository, branch_point, 1001, 240).await;
        let branch_merge = write_merge_revision(&repository, branch_first, merged_in, 1201).await;

        let search = search_common_ancestor_from_merges(
            repository,
            branch_id(9),
            trunk_tip,
            branch_id(1),
            branch_merge,
            branch_point,
        )
        .await
        .expect("the walk must not fail on readable history");

        assert_eq!(
            search,
            MergeSearch {
                found: Some(merged_in),
                none_above_floor: false,
                floor_unrefuted: false,
            },
            "The merged revision is the base, above the floor"
        );
    }))
    .await;
}

/// Both walks first reach a revision below the floor, the branch point of a floor only the source
/// holds, so the search stops above a revision the target merged from the source's history, which
/// it never read. That revision is numbered above the base, so the search proves nothing about
/// merges.
#[tokio::test]
async fn merges_search_proves_nothing_where_the_walks_meet_below_the_floor() {
    Box::pin(with_execution(async {
        let repository = null_repository().await;
        let trunk = write_line(&repository, Hash::default(), 1, 5).await;
        let branch_point = trunk[4];
        let merged = write_branch_revision(&repository, branch_point, 6, 200).await;
        let floor = write_branch_revision(&repository, merged, 10, 201).await;
        let source = write_merge_revision(&repository, branch_point, floor, 11).await;
        let target = write_merge_revision(&repository, branch_point, merged, 12).await;

        let search = search_common_ancestor_from_merges(
            repository,
            branch_id(9),
            source,
            branch_id(1),
            target,
            floor,
        )
        .await
        .expect("the walk must not fail on readable history");

        assert_eq!(
            search,
            MergeSearch {
                found: Some(branch_point),
                none_above_floor: false,
                floor_unrefuted: false,
            },
            "The target merged a revision of the source's history above the base"
        );
    }))
    .await;
}

/// A merged revision one walk cannot read leaves part of its history unwalked, so the search
/// finds the branch point both walks reach and proves nothing about merges.
#[tokio::test]
async fn merges_search_proves_nothing_where_a_revision_cannot_be_read() {
    Box::pin(with_execution(async {
        let repository = null_repository().await;
        let trunk = write_line(&repository, Hash::default(), 1, 20).await;
        let branch_point = trunk[9];
        let trunk_tip = *trunk.last().expect("the trunk has revisions");
        let branch_first = write_branch_revision(&repository, branch_point, 11, 250).await;
        let unreadable = Hash::from([0x5A; 32]);
        let branch_merge = write_merge_revision(&repository, branch_first, unreadable, 21).await;

        let search = search_common_ancestor_from_merges(
            repository,
            branch_id(9),
            trunk_tip,
            branch_id(1),
            branch_merge,
            branch_point,
        )
        .await
        .expect("the walks meet at the branch point");

        assert_eq!(
            search,
            MergeSearch {
                found: Some(branch_point),
                none_above_floor: false,
                floor_unrefuted: false,
            },
            "The merged revision may join the branches above the branch point"
        );
    }))
    .await;
}

/// A base that cannot be read leaves the search without a floor, so walks that never meet prove
/// nothing about merges above it.
#[tokio::test]
async fn merges_search_proves_nothing_where_the_base_cannot_be_read() {
    Box::pin(with_execution(async {
        let repository = null_repository().await;
        let one = write_line(&repository, Hash::default(), 1, 5).await;
        let other = write_line(&repository, Hash::default(), 101, 5).await;

        let search = search_common_ancestor_from_merges(
            repository,
            branch_id(9),
            *one.last().expect("the line has revisions"),
            branch_id(1),
            *other.last().expect("the line has revisions"),
            Hash::from([0x5B; 32]),
        )
        .await
        .expect("the walks read both lines");

        assert_eq!(
            search,
            MergeSearch {
                found: None,
                none_above_floor: false,
                floor_unrefuted: false,
            },
            "Without the base the search has no floor to prove anything above"
        );
    }))
    .await;
}

/// The walks read a line the local store lacks from the remote a page at a time, down to the
/// floor, rather than a revision per request.
#[tokio::test]
async fn merges_search_reads_a_remote_line_a_page_at_a_time() {
    LORE_CONTEXT
        .scope(setup_test_execution(), async {
            let mut line: Vec<crate::paged_remote::RemoteRevision> = Vec::new();
            for number in 1..=20 {
                let parent = line.last().map_or(Hash::default(), |below| below.signature);
                line.push(
                    crate::paged_remote::remote_revision(number, parent, Hash::from([0xA0; 32]))
                        .await,
                );
            }
            let tip = line[19].signature;
            let remote = Arc::new(
                PagedRemote::new(branch_id(9), tip).holding(&line).page(
                    crate::paged_remote::Anchor::Signature(tip),
                    line.iter()
                        .rev()
                        .zip((1..=20).rev())
                        .map(|(revision, number)| (number, revision.signature))
                        .collect(),
                    Hash::default(),
                ),
            );
            let stores = client_stores().await;
            // A local revision on a branch from revision 4 of the remote line, the floor.
            let state = State::new();
            state.set_parent_self(line[3].signature);
            state.set_revision_number(5);
            let token = stores
                .writer
                .try_write_token()
                .expect("a null context carries a write token");
            let local = state
                .serialize(stores.writer.clone(), token)
                .await
                .expect("serializing the local revision");
            let client = crate::paged_remote::client_on(&stores, remote.clone());

            let search = search_common_ancestor_from_merges(
                client,
                branch_id(9),
                tip,
                branch_id(1),
                local,
                local,
            )
            .await
            .expect("the walks read the remote line");

            assert_eq!(
                search,
                MergeSearch {
                    found: None,
                    none_above_floor: true,
                    floor_unrefuted: false,
                }
            );
            assert_eq!(
                remote.lists(),
                1,
                "One page holds the line down to the floor"
            );
        })
        .await;
}

/// A line too long for the walk's first two pages is read by its pages ahead, by number on the
/// branch its revisions were created on, and the search answers as it does reading each page by
/// hash signature.
#[tokio::test]
async fn merges_search_reads_a_long_remote_line_ahead_by_number() {
    LORE_CONTEXT
        .scope(setup_test_execution(), async {
            let stores = client_stores().await;
            let metadata = branch_metadata(&stores, branch_id(9)).await;
            let line = remote_line(1000, metadata).await;
            let latest = line[999].signature;
            let remote = Arc::new(paging_remote(branch_id(9), &line));
            // A local revision on a branch from revision 4 of the remote line, the floor.
            let state = State::new();
            state.set_parent_self(line[3].signature);
            state.set_revision_number(5);
            let token = stores
                .writer
                .try_write_token()
                .expect("a null context carries a write token");
            let local = state
                .serialize(stores.writer.clone(), token)
                .await
                .expect("serializing the local revision");
            let client = crate::paged_remote::client_on(&stores, remote.clone());

            let search = search_common_ancestor_from_merges(
                client,
                branch_id(9),
                latest,
                branch_id(1),
                local,
                local,
            )
            .await
            .expect("the walks read the remote line");

            assert_eq!(
                search,
                MergeSearch {
                    found: None,
                    none_above_floor: true,
                    floor_unrefuted: false,
                }
            );
            let (signatures, numbers) = anchors(&remote);
            assert_eq!(
                (signatures.len(), numbers.len()),
                (2, 8),
                "The two pages from latest are read by signature, the eight below by number"
            );
        })
        .await;
}

/// The source carries the earlier merge, and the revision it took sits 1500
/// revisions below the target tip. Reaching it means walking the target's line
/// three times past the search depth, which the merge search is not bound by.
#[tokio::test]
async fn common_ancestor_finds_a_merge_the_source_took_far_below_the_target_tip() {
    Box::pin(with_execution(async {
        let repository = null_repository().await;
        let trunk = write_line(&repository, Hash::default(), 1, 3000).await;
        let branch_point = trunk[999];
        let merged_in = trunk[1499];
        let trunk_tip = *trunk.last().expect("the trunk has revisions");

        let source_first = write_branch_revision(&repository, branch_point, 1001, 210).await;
        let source_merge =
            write_merge_revision(&repository, source_first, merged_in, 1501).await;

        let source_stack = [BranchPoint {
            branch: branch_id(9),
            revision: branch_point,
        }];

        let from_points = Box::pin(find_common_ancestor_from_branch_points(
            repository.clone(),
            branch_id(1),
            source_merge,
            &source_stack,
            branch_id(9),
            trunk_tip,
            &[],
        ))
        .await
        .expect("exhausting the depth is not a failure");

        assert_eq!(
            from_points,
            Some(branch_point),
            "Out of depth, the branch points can only offer the branch point"
        );

        let from_merges = find_common_ancestor_from_merges(
            repository,
            branch_id(1),
            source_merge,
            branch_id(9),
            trunk_tip,
            branch_point,
        )
        .await
        .expect("the walk must not fail on readable history");

        assert_eq!(
            from_merges,
            Some(merged_in),
            "The walk has to follow the target's line 1500 revisions down to the revision the source already took"
        );
    }))
    .await;
}

/// A branch of two commits that never merged the trunk, with the trunk 1417
/// revisions further on. The branch point is the answer, and the merge search
/// confirms it rather than leaving it a guess.
#[tokio::test]
async fn common_ancestor_of_a_branch_that_never_merged_is_its_branch_point() {
    Box::pin(with_execution(async {
        let repository = null_repository().await;
        let trunk = write_line(&repository, Hash::default(), 1, 2624).await;
        let branch_point = trunk[1206];
        let trunk_tip = *trunk.last().expect("the trunk has revisions");

        let branch_first = write_branch_revision(&repository, branch_point, 1208, 201).await;
        let branch_tip = write_branch_revision(&repository, branch_first, 1209, 202).await;

        let target_stack = [BranchPoint {
            branch: branch_id(9),
            revision: branch_point,
        }];

        let from_points = Box::pin(find_common_ancestor_from_branch_points(
            repository.clone(),
            branch_id(9),
            trunk_tip,
            &[],
            branch_id(1),
            branch_tip,
            &target_stack,
        ))
        .await
        .expect("exhausting the depth is not a failure");

        assert_eq!(from_points, Some(branch_point));

        let from_merges = find_common_ancestor_from_merges(
            repository,
            branch_id(9),
            trunk_tip,
            branch_id(1),
            branch_tip,
            branch_point,
        )
        .await
        .expect("the walk must not fail on readable history");

        assert_eq!(
            from_merges,
            Some(branch_point),
            "The walk reaches the branch point from both sides, which is what makes it the answer rather than a guess"
        );
    }))
    .await;
}

/// Stacks naming no branch in common are the one case with no answer, which
/// the caller reports as an invalid branch configuration.
#[tokio::test]
async fn common_ancestor_is_absent_only_for_unshared_stacks() {
    Box::pin(with_execution(async {
        let repository = null_repository().await;

        let found = find_common_ancestor_from_branch_points(
            repository,
            branch_id(1),
            revision(10),
            &[BranchPoint {
                branch: branch_id(5),
                revision: revision(20),
            }],
            branch_id(2),
            revision(11),
            &[BranchPoint {
                branch: branch_id(6),
                revision: revision(21),
            }],
        )
        .await
        .expect("unshared stacks are not a failure of the search");

        assert_eq!(found, None);
    }))
    .await;
}

/// A stack naming its parent alone, as a linked repository's branches record it, completes from
/// the stacks of the branches it names, up to the branch that names none.
#[tokio::test]
async fn a_stack_naming_its_parent_alone_completes_from_its_parents_stack() {
    Box::pin(with_execution(async {
        let stores = client_stores().await;
        let writer = &stores.writer;
        let (main, feature) = (branch_id(1), branch_id(2));
        for (branch, stack) in [(main, vec![]), (feature, stack_of(&[main]))] {
            let mut metadata = lore_revision::metadata::Metadata::new();
            metadata_populate(&mut metadata, branch, "branch", "", "ana", 0, stack)
                .expect("populating the branch's metadata");
            let hash = metadata
                .serialize(writer.clone())
                .await
                .expect("storing the branch's metadata");
            mutable_store_metadata(writer.clone(), branch, hash)
                .await
                .expect("storing the branch's local metadata hash");
        }

        let mut stack = stack_of(&[feature]);
        complete_stack(writer, &mut stack)
            .await
            .expect("completing the stack");

        assert_eq!(stack, stack_of(&[feature, main]));
    }))
    .await;
}

/// A trunk of eight revisions on branch 9, and a revision of branch 1 made on trunk revision 3.
/// The stack of branch 1 records the trunk revision numbered `recorded` as its branch point.
/// Answers the repository, the trunk oldest first, and the revision of branch 1.
async fn branched_at_three_recording(recorded: usize) -> (Arc<RepositoryContext>, Vec<Hash>, Hash) {
    let repository = null_repository().await;
    let trunk = write_line(&repository, Hash::default(), 1, 8).await;
    let branched = write_branch_revision(&repository, trunk[2], 4, 210).await;
    store_local_metadata(
        &repository,
        branch_id(1),
        vec![BranchPoint {
            branch: branch_id(9),
            revision: trunk[recorded - 1],
        }],
        None,
    )
    .await;
    (repository, trunk, branched)
}

/// Resolves the base of the branch [`branched_at_three_recording`] makes and the trunk's latest
/// revision, first with the branch as the source and then as the target. Answers the trunk and
/// the two results.
async fn bases_of_branch_and_trunk(
    recorded: usize,
) -> (Vec<Hash>, [(&'static str, Result<Hash, BranchError>); 2]) {
    let (repository, trunk, branched) = branched_at_three_recording(recorded).await;
    let into_trunk = resolve_diff3_base(
        repository.clone(),
        branch_id(1),
        branched,
        branch_id(9),
        trunk[7],
    )
    .await;
    let into_branch =
        resolve_diff3_base(repository, branch_id(9), trunk[7], branch_id(1), branched).await;
    let bases = [
        ("the branch into the trunk", into_trunk),
        ("the trunk into the branch", into_branch),
    ];
    (trunk, bases)
}

/// A recorded branch point that both histories hold is the base. The result is the same with
/// the branch as the source and as the target.
#[tokio::test]
async fn diff_base_is_the_branch_point_both_histories_hold() {
    Box::pin(with_execution(async {
        let (trunk, bases) = bases_of_branch_and_trunk(3).await;

        for (direction, base) in bases {
            assert_eq!(base.expect(direction), trunk[2], "{direction}");
        }
    }))
    .await;
}

/// The branch was made on trunk revision 3, and its stack records trunk revision 6 as its branch
/// point. The branch's history does not hold revision 6. With revision 6 as the base, the branch
/// appears to have undone the trunk's changes in revisions 4 to 6, and a merge would revert
/// them. The resolve refuses that base, with the branch as the source and as the target.
#[tokio::test]
async fn diff_base_outside_the_history_of_a_branch_is_refused() {
    Box::pin(with_execution(async {
        let (_, bases) = bases_of_branch_and_trunk(6).await;

        for (direction, base) in bases {
            let error = base.expect_err(direction);
            assert!(error.is_divergent(), "{direction}: {error:?}");
        }
    }))
    .await;
}

/// Two revisions of one branch that share no history have no base. A branch with no branch
/// point has no candidate, and the resolve is refused. A branch point that only the source's
/// history holds is no base either, and the resolve is refused.
#[tokio::test]
async fn diff_base_of_one_branch_is_refused_where_its_revisions_share_no_history() {
    Box::pin(with_execution(async {
        let repository = null_repository().await;
        let trunk = write_line(&repository, Hash::default(), 1, 6).await;
        let on_trunk = write_branch_revision(&repository, trunk[5], 7, 220).await;
        let elsewhere = write_line(&repository, Hash::default(), 101, 3).await;

        let error = resolve_diff3_base(
            repository.clone(),
            branch_id(1),
            on_trunk,
            branch_id(1),
            elsewhere[2],
        )
        .await
        .expect_err("a branch with no branch point");
        assert!(error.is_divergent(), "no branch point: {error:?}");

        store_local_metadata(
            &repository,
            branch_id(1),
            vec![BranchPoint {
                branch: branch_id(9),
                revision: trunk[5],
            }],
            None,
        )
        .await;
        let error = resolve_diff3_base(
            repository,
            branch_id(1),
            on_trunk,
            branch_id(1),
            elsewhere[2],
        )
        .await
        .expect_err("a branch point only the source's history holds");
        assert!(error.is_divergent(), "a branch point: {error:?}");
    }))
    .await;
}

/// One side is a staged state, numbered 0. The walk from the staged state stops on that state
/// and reads none of its history, so the walks neither confirm nor refute the branch point that
/// the state's branch records. That branch point stays the base, and the resolve answers
/// `NoneAboveBase`. The result is the same with the staged state as the source and as the
/// target. A staged merge state resolves the same way: its walk reads neither parent, so the
/// revision it merged does not become the base.
#[tokio::test]
async fn diff_base_of_a_staged_state_is_its_recorded_branch_point() {
    Box::pin(with_execution(async {
        let (repository, trunk, branched) = branched_at_three_recording(3).await;
        let staged = write_branch_revision(&repository, branched, 0, 212).await;
        let staged_merge = write_merge_revision(&repository, branched, trunk[5], 0).await;

        for (kind, staged) in [("a staged state", staged), ("a staged merge", staged_merge)] {
            let into_trunk = resolve_diff3_base_and_merges(
                repository.clone(),
                branch_id(1),
                staged,
                branch_id(9),
                trunk[7],
            )
            .await;
            let into_branch = resolve_diff3_base_and_merges(
                repository.clone(),
                branch_id(9),
                trunk[7],
                branch_id(1),
                staged,
            )
            .await;

            for (direction, resolved) in [("into the trunk", into_trunk), ("from it", into_branch)]
            {
                assert_eq!(
                    resolved.unwrap_or_else(|error| panic!("{kind} {direction}: {error:?}")),
                    (trunk[2], revision::MergesAcross::NoneAboveBase),
                    "{kind} {direction}"
                );
            }
        }

        let search = search_common_ancestor_from_merges(
            repository,
            branch_id(1),
            staged,
            branch_id(9),
            trunk[7],
            trunk[2],
        )
        .await;
        assert_eq!(
            search.expect("the walks read both lines"),
            MergeSearch {
                found: None,
                none_above_floor: true,
                floor_unrefuted: true,
            },
            "The staged side's walk reads none of its history"
        );
    }))
    .await;
}

/// One side is a staged state, numbered 0, and the other side's history does not hold the
/// candidate. The walk from the other side reads its whole history and never reaches the
/// candidate, so the candidate is not in both histories and the resolve is refused. The result
/// is the same with the staged state as the source and as the target.
#[tokio::test]
async fn diff_base_of_a_staged_state_is_refused_where_the_other_history_lacks_the_candidate() {
    Box::pin(with_execution(async {
        let (repository, trunk, branched) = branched_at_three_recording(3).await;
        let staged = write_branch_revision(&repository, branched, 0, 216).await;
        let elsewhere = write_line(&repository, Hash::default(), 101, 3).await;

        let from_staged = resolve_diff3_base(
            repository.clone(),
            branch_id(1),
            staged,
            branch_id(9),
            elsewhere[2],
        )
        .await;
        let into_staged = resolve_diff3_base(
            repository.clone(),
            branch_id(9),
            elsewhere[2],
            branch_id(1),
            staged,
        )
        .await;

        for (direction, base) in [
            ("the staged state as the source", from_staged),
            ("the staged state as the target", into_staged),
        ] {
            let error = base.expect_err(direction);
            assert!(error.is_divergent(), "{direction}: {error:?}");
        }

        let search = search_common_ancestor_from_merges(
            repository,
            branch_id(1),
            staged,
            branch_id(9),
            elsewhere[2],
            trunk[2],
        )
        .await;
        assert_eq!(
            search.expect("the walks read both lines"),
            MergeSearch {
                found: None,
                none_above_floor: true,
                floor_unrefuted: false,
            },
            "The other side's walk reads its whole history and never reaches the floor"
        );
    }))
    .await;
}

/// A staged state on the branch that the other branch was created from is one of the two branch
/// points, and the branch points can give it as the candidate. The other side's walk reads its
/// history and never reaches that state, so the resolve is refused. A staged side with no
/// candidate is refused too. The staged state here has no parent. With one, its line would run
/// from number 0 up to the parent's number, and `find_common_revision_in_history_lines` fails
/// on a line whose numbers do not decrease.
#[tokio::test]
async fn diff_base_of_a_staged_state_is_refused_without_a_candidate_the_other_side_reaches() {
    Box::pin(with_execution(async {
        let (repository, _, branched) = branched_at_three_recording(3).await;
        let staged_root = write_branch_revision(&repository, Hash::default(), 0, 213).await;
        let elsewhere = write_line(&repository, Hash::default(), 101, 3).await;

        let candidate_is_staged = resolve_diff3_base(
            repository.clone(),
            branch_id(1),
            branched,
            branch_id(9),
            staged_root,
        )
        .await;
        let no_candidate = resolve_diff3_base(
            repository,
            branch_id(5),
            staged_root,
            branch_id(5),
            elsewhere[2],
        )
        .await;

        for (case, base) in [
            ("the staged state is the candidate", candidate_is_staged),
            ("a branch with no branch point", no_candidate),
        ] {
            let error = base.expect_err(case);
            assert!(error.is_divergent(), "{case}: {error:?}");
        }
    }))
    .await;
}

/// A link merge committed over a change staged inside the link leaves the staged state,
/// numbered 0, as the first parent of the link's merge revision. The parent of that staged
/// state is the revision the link pinned before the change was staged.
/// `test_link_merge_after_one_committed_over_a_staged_change` in
/// `scripts/test/link/test_link_merge_scoped.py` builds that history with commands. Here that
/// revision is the candidate. A walk stops on the state numbered 0, so the merge revision's
/// side never reaches the candidate. That side starts on the merge revision, not on the state
/// numbered 0, so the resolve is refused although the merge revision's history holds the
/// candidate, with the merge revision as the source and as the target. A merge revision whose
/// second parent is the state numbered 0 is refused the same way.
#[tokio::test]
async fn diff_base_search_that_stops_on_a_state_numbered_0_below_its_start_is_refused() {
    Box::pin(with_execution(async {
        let (repository, trunk, _) = branched_at_three_recording(3).await;
        let merged_in = write_branch_revision(&repository, trunk[1], 3, 214).await;
        let staged = write_branch_revision(&repository, trunk[2], 0, 215).await;
        let merge = write_merge_revision(&repository, staged, merged_in, 4).await;
        let second_parent_merge = write_merge_revision(&repository, merged_in, staged, 4).await;

        for (kind, merge) in [
            ("first parent", merge),
            ("second parent", second_parent_merge),
        ] {
            let into_trunk = resolve_diff3_base(
                repository.clone(),
                branch_id(1),
                merge,
                branch_id(9),
                trunk[7],
            )
            .await;
            let into_branch = resolve_diff3_base(
                repository.clone(),
                branch_id(9),
                trunk[7],
                branch_id(1),
                merge,
            )
            .await;

            for (direction, base) in [
                ("the merge revision as the source", into_trunk),
                ("the merge revision as the target", into_branch),
            ] {
                let error = base.expect_err(&format!("{kind}, {direction}"));
                assert!(error.is_divergent(), "{kind}, {direction}: {error:?}");
            }
        }
    }))
    .await;
}

/// A commit numbers a revision one above its highest-numbered parent, and a staged parent
/// counts as 0.
/// So a merge revision committed on a staged state can be numbered at or below the revision
/// that state was staged on. Here that revision is the candidate. A walk stops at a revision
/// numbered at or below the candidate without reading its parents, so the walk from the merge
/// revision never reaches the state numbered 0. The resolve is refused although the merge
/// revision's history holds the candidate.
#[tokio::test]
async fn diff_base_below_a_merge_revision_numbered_no_higher_is_refused() {
    Box::pin(with_execution(async {
        let (repository, trunk, _) = branched_at_three_recording(3).await;
        let merged_in = write_branch_revision(&repository, trunk[0], 2, 218).await;
        let staged = write_branch_revision(&repository, trunk[2], 0, 219).await;
        let merge = write_merge_revision(&repository, staged, merged_in, 3).await;

        let into_trunk = resolve_diff3_base(
            repository.clone(),
            branch_id(1),
            merge,
            branch_id(9),
            trunk[7],
        )
        .await;
        let into_branch =
            resolve_diff3_base(repository, branch_id(9), trunk[7], branch_id(1), merge).await;

        for (direction, base) in [
            ("the merge revision as the source", into_trunk),
            ("the merge revision as the target", into_branch),
        ] {
            let error = base.expect_err(direction);
            assert!(error.is_divergent(), "{direction}: {error:?}");
        }
    }))
    .await;
}

/// Both sides are staged states, each on a revision of its own branch, and both branches record
/// the same branch point. Neither walk reads its side's history, so neither refutes the branch
/// point, and it stays the base.
#[tokio::test]
async fn diff_base_of_two_staged_states_is_their_recorded_branch_point() {
    Box::pin(with_execution(async {
        let (repository, trunk, branched) = branched_at_three_recording(3).await;
        store_local_metadata(
            &repository,
            branch_id(2),
            vec![BranchPoint {
                branch: branch_id(9),
                revision: trunk[2],
            }],
            None,
        )
        .await;
        let other_branched = write_branch_revision(&repository, trunk[2], 4, 220).await;
        let staged = write_branch_revision(&repository, branched, 0, 221).await;
        let other_staged = write_branch_revision(&repository, other_branched, 0, 222).await;

        let base = resolve_diff3_base(repository, branch_id(1), staged, branch_id(2), other_staged)
            .await
            .expect("no walk refutes the branch point");

        assert_eq!(base, trunk[2]);
    }))
    .await;
}

/// Two branches whose stacks record the zero revision as their branch point on the branch they
/// share have no candidate. Each side is a staged state on a line of its own branch, so the walk
/// of each side starts and stops on a state numbered 0 that has a parent, and the search answers
/// `floor_unrefuted`. With no candidate to keep, the resolve is refused. It does not answer the
/// zero revision.
#[tokio::test]
async fn diff_base_is_refused_where_both_walks_stop_on_staged_states_and_there_is_no_candidate() {
    Box::pin(with_execution(async {
        let repository = null_repository().await;
        for branch in [branch_id(1), branch_id(2)] {
            store_local_metadata(
                &repository,
                branch,
                vec![BranchPoint {
                    branch: branch_id(9),
                    revision: Hash::default(),
                }],
                None,
            )
            .await;
        }
        let line = write_line(&repository, Hash::default(), 101, 3).await;
        let other_line = write_line(&repository, Hash::default(), 201, 3).await;
        let staged = write_branch_revision(&repository, line[2], 0, 223).await;
        let other_staged = write_branch_revision(&repository, other_line[2], 0, 224).await;

        let search = search_common_ancestor_from_merges(
            repository.clone(),
            branch_id(1),
            staged,
            branch_id(2),
            other_staged,
            Hash::default(),
        )
        .await
        .expect("the walks read both lines");
        let error =
            resolve_diff3_base(repository, branch_id(1), staged, branch_id(2), other_staged)
                .await
                .expect_err("branch points that give no candidate");

        assert!(
            search.found.is_none() && search.floor_unrefuted,
            "{search:?}"
        );
        assert!(error.is_divergent(), "{error:?}");
    }))
    .await;
}

/// A staged state with no parent has no history below it, so its walk leaves nothing unread.
/// The other side reaches the candidate and the staged side does not, so the resolve is
/// refused, with the staged state as the source and as the target.
#[tokio::test]
async fn diff_base_of_a_staged_state_with_no_parent_is_refused() {
    Box::pin(with_execution(async {
        let (repository, trunk, _) = branched_at_three_recording(3).await;
        let staged_root = write_branch_revision(&repository, Hash::default(), 0, 225).await;

        let from_staged = resolve_diff3_base(
            repository.clone(),
            branch_id(1),
            staged_root,
            branch_id(9),
            trunk[7],
        )
        .await;
        let into_staged = resolve_diff3_base(
            repository.clone(),
            branch_id(9),
            trunk[7],
            branch_id(1),
            staged_root,
        )
        .await;

        for (direction, base) in [
            ("the staged state as the source", from_staged),
            ("the staged state as the target", into_staged),
        ] {
            let error = base.expect_err(direction);
            assert!(error.is_divergent(), "{direction}: {error:?}");
        }

        let search = search_common_ancestor_from_merges(
            repository,
            branch_id(1),
            staged_root,
            branch_id(9),
            trunk[7],
            trunk[2],
        )
        .await;
        assert_eq!(
            search.expect("the walks read both lines"),
            MergeSearch {
                found: None,
                none_above_floor: true,
                floor_unrefuted: false,
            },
            "The staged state's walk leaves no history unread"
        );
    }))
    .await;
}

/// A walk stops at a revision it cannot read, and the history below that revision stays unread.
/// Where the walks then find no common revision, the resolve fails with the read's error. It
/// does not report the histories as divergent.
#[tokio::test]
async fn diff_base_search_that_cannot_read_a_revision_fails_with_the_read() {
    Box::pin(with_execution(async {
        let repository = null_repository().await;
        let trunk = write_line(&repository, Hash::default(), 1, 8).await;
        let on_missing_parent = write_branch_revision(&repository, revision(0x5C), 4, 211).await;
        store_local_metadata(
            &repository,
            branch_id(1),
            vec![BranchPoint {
                branch: branch_id(9),
                revision: trunk[2],
            }],
            None,
        )
        .await;

        let error = resolve_diff3_base(
            repository,
            branch_id(1),
            on_missing_parent,
            branch_id(9),
            trunk[7],
        )
        .await
        .expect_err("the source's walk reads a revision the store lacks");

        assert!(error.is_not_found(), "{error:?}");
    }))
    .await;
}

/// The remote serves a page from a cached segment, and the page also holds revisions newer than
/// the one asked for. A branch created from revision 3 of the remote's line does not have those
/// revisions on its line. The base of that branch and the remote's latest revision is revision 3.
#[tokio::test]
async fn diff_base_is_the_branch_point_when_a_remote_page_starts_above_its_anchor() {
    Box::pin(with_execution(async {
        let branched = crate::paged_remote::branched_from_cached_segment().await;
        store_local_metadata(
            &branched.writer,
            branch_id(1),
            vec![BranchPoint {
                branch: branch_id(7),
                revision: branched.remote_line[2],
            }],
            None,
        )
        .await;

        let base = resolve_diff3_base(
            branched.client,
            branch_id(1),
            branched.local,
            branch_id(7),
            branched.remote_line[5],
        )
        .await
        .expect("the remote lists both lines");

        assert_eq!(
            base, branched.remote_line[2],
            "The local branch was created from revision 3"
        );
    }))
    .await;
}

/// An unreadable line cannot be followed, and the search says so rather than
/// answering with the revision it was asked to look for.
#[tokio::test]
async fn history_line_that_cannot_be_read_diverges() {
    Box::pin(with_execution(async {
        let repository = null_repository().await;

        let found = find_revision_in_history_line(repository, revision(200), 2, revision(201), 1)
            .await
            .expect("an unreadable line is not a failure of the search");

        assert_eq!(found, HistoryLineSearch::Diverged);
    }))
    .await;
}

/// A page that lists a revision on the line without its own state fails the search for a
/// revision on that line, whether the state is missing, cut short, or another revision's, and
/// whether the revision is the one asked for or one below it.
#[tokio::test]
async fn history_line_search_fails_where_a_page_lists_a_revision_without_its_own_state() {
    Box::pin(with_execution(async {
        for case in above_unverified(Hash::default()).await {
            let found =
                find_revision_in_history_line(case.client, case.local, 4, revision(201), 1).await;

            assert!(
                found.as_ref().is_err_and(|error| error.is_internal()),
                "{} state for {}: {found:?}",
                case.kind,
                case.position
            );
        }
    }))
    .await;
}

#[tokio::test]
async fn history_line_of_an_unknown_revision_is_empty() {
    Box::pin(with_execution(async {
        let repository = null_repository().await;

        assert!(
            load_history_line(repository, revision(200))
                .await
                .expect("an unknown revision is not a failure")
                .is_empty(),
            "A revision that is not stored yields no line to search"
        );
    }))
    .await;
}

/// A line whose first batch holds the revisions the local store holds ends where
/// it leaves the store, where the remote's list of the line from there is not
/// found, though the remote serves the state there.
#[tokio::test]
async fn history_line_the_remote_cannot_list_ends_where_it_leaves_the_store() {
    Box::pin(with_execution(async {
        let source = null_repository().await;
        let gap = write_line(&source, Hash::default(), 1, 1).await[0];
        let stores = client_stores().await;
        let line = write_line(&stores.writer, gap, 2, 2).await;
        let remote = PagedRemote::new(branch_id(7), line[1]);
        let storage = crate::immutable::serving::serving_remote(
            &source,
            crate::immutable::serving::Serving::default(),
        );
        let client =
            crate::paged_remote::client_on_storage(&stores, Arc::new(remote), vec![storage]);

        let history = load_history_line(client.clone(), line[1])
            .await
            .expect("a line the remote cannot list is not a failure");

        assert_eq!(history, vec![(3, line[1]), (2, line[0])]);
        State::deserialize(client, gap)
            .await
            .expect("the remote serves the state where the line leaves the store");
    }))
    .await;
}

/// Whether a line reached its floor is read from the number its oldest revision
/// carries. An unreadable oldest revision numbered above the floor is not at it;
/// the next batch, which cannot read it either, ends the line.
#[tokio::test]
async fn reaching_the_floor_is_read_from_the_oldest_revision_number() {
    Box::pin(with_execution(async {
        let repository = null_repository().await;
        let line = write_line(&repository, Hash::default(), 1, 3).await;

        assert!(
            history_reached_floor(&[], 0),
            "An empty line has nothing left to load"
        );
        assert!(
            history_reached_floor(&[(1, line[0])], 1),
            "Revision number 1 is at a floor of 1"
        );
        assert!(
            !history_reached_floor(&[(3, line[2])], 1),
            "Revision number 3 is above a floor of 1, so the line can still be followed"
        );

        let mut unreadable = vec![(3, revision(200))];
        assert!(
            !history_reached_floor(&unreadable, 1),
            "An unreadable revision numbered above the floor is not at it"
        );
        assert!(
            load_additional_history(repository, &mut unreadable)
                .await
                .expect("an unreadable revision is not a failure"),
            "The next batch cannot read the revision either, so the line has nothing left to load"
        );
        assert_eq!(unreadable, vec![(3, revision(200))]);
    }))
    .await;
}

/// A line whose first batch passes the older revision's number without reaching
/// it has diverged, which the search answers without loading another batch.
#[tokio::test]
async fn history_line_diverges_without_loading_past_the_older_revisions_number() {
    Box::pin(with_execution(async {
        let (stores, counting) = crate::paged_remote::counted_client_stores().await;
        let repository = stores.writer.clone();
        let shared = write_line(&repository, Hash::default(), 1, 2).await;
        let newer = write_revision(&repository, shared[1], 13).await;
        let older = write_revision(&repository, shared[1], 3).await;
        counting.take_reads();

        let found = find_revision_in_history_line(repository, newer, 13, older, 3)
            .await
            .expect("passing the older revision's number is not a failure");

        assert_eq!(found, HistoryLineSearch::Diverged);
        assert_eq!(
            counting.take_reads().payloads,
            3,
            "one state read for each revision of the newer line's first batch"
        );
    }))
    .await;
}

/// Extending a line that has reached its root revision adds nothing. Reporting
/// progress instead would keep the caller re-comparing the same line until its
/// depth limit stopped it.
#[tokio::test]
async fn extending_an_exhausted_line_reports_it_exhausted() {
    Box::pin(with_execution(async {
        let repository = null_repository().await;
        let line = write_line(&repository, Hash::default(), 1, 2).await;
        let mut history = vec![(2, line[1]), (1, line[0])];

        assert!(
            load_additional_history(repository.clone(), &mut history)
                .await
                .expect("an exhausted line is not a failure"),
            "A line followed to its root revision has nothing further to load"
        );
        assert_eq!(
            history,
            vec![(2, line[1]), (1, line[0])],
            "An exhausted line must not grow"
        );

        let mut empty = Vec::new();
        assert!(
            load_additional_history(repository, &mut empty)
                .await
                .expect("an empty line is not a failure"),
            "There is nothing to extend an empty line from"
        );
        assert!(empty.is_empty());
    }))
    .await;
}

/// Extending a line that leaves the local store, with no remote to list it from
/// there, adds the revisions the store holds below the line's oldest revision, and
/// the next extension ends the line where it leaves the store.
#[tokio::test]
async fn extending_a_line_that_leaves_the_store_adds_the_revisions_it_holds() {
    Box::pin(with_execution(async {
        let repository = null_repository().await;
        let line = write_line(&repository, revision(200), 1, 3).await;
        let mut history = vec![(3, line[2])];

        let ended = load_additional_history(repository.clone(), &mut history)
            .await
            .expect("a line that leaves the store is not a failure");
        let ended_again = load_additional_history(repository, &mut history)
            .await
            .expect("a line that leaves the store is not a failure");

        assert_eq!((ended, ended_again), (false, true));
        assert_eq!(history, vec![(3, line[2]), (2, line[1]), (1, line[0])]);
    }))
    .await;
}

/// A change between two nodes of one kind, carrying the path a move or copy
/// came from.
fn node_change(
    repository: &Arc<RepositoryContext>,
    state: &Arc<State>,
    action: FileAction,
    flags: NodeFlags,
    path: &str,
    from_path: Option<&str>,
) -> NodeChange {
    let side = |node, side_path: &str| change::NodeChangeState {
        mapping: state::NodeMapping {
            repository: repository.clone(),
            state: state.clone(),
            path: RelativePathBuf::new().push_and_freeze(side_path),
            node,
        },
        observed: None,
        flags,
        address: Address::default(),
        mode: 0,
    };
    NodeChange {
        action,
        flags: change::Flags::None,
        from: side(1, from_path.unwrap_or_default()),
        to: side(2, path),
    }
}

/// Without the source path a receiver reads a move as an add at the new path
/// and cannot tell where the content came from.
#[tokio::test]
async fn diff_change_carries_the_move_source_path() {
    Box::pin(with_execution(async {
        let repository = null_repository().await;
        let state = State::new();
        let change = node_change(
            &repository,
            &state,
            FileAction::Move,
            NodeFlags::File,
            "new.txt",
            Some("old.txt"),
        );

        let data = LoreBranchDiffNodeData::new(&change);

        assert_eq!(data.path.as_str(), "new.txt");
        assert_eq!(data.from_path.as_str(), "old.txt");
    }))
    .await;
}

/// A change that moved nothing maps to the empty string the C API documents,
/// not to a dangling pointer a receiver would read past.
#[tokio::test]
async fn diff_change_without_a_move_reports_no_source_path() {
    Box::pin(with_execution(async {
        let repository = null_repository().await;
        let state = State::new();
        let change = node_change(
            &repository,
            &state,
            FileAction::Add,
            NodeFlags::File,
            "new.txt",
            None,
        );

        let data = LoreBranchDiffNodeData::new(&change);

        assert!(data.from_path.is_empty());
        assert_eq!(data.from_path.as_str(), "");
    }))
    .await;
}

/// Both paths of a moved directory get the trailing separator that tells a
/// directory from a file, so the two can be compared as they are reported.
#[tokio::test]
async fn diff_change_marks_a_moved_directory_on_both_paths() {
    Box::pin(with_execution(async {
        let repository = null_repository().await;
        let state = State::new();
        let change = node_change(
            &repository,
            &state,
            FileAction::Move,
            NodeFlags::NoFlags,
            "new",
            Some("old"),
        );

        let data = LoreBranchDiffNodeData::new(&change);

        assert_eq!(data.path.as_str(), "new/");
        assert_eq!(data.from_path.as_str(), "old/");
    }))
    .await;
}

/// Every three-way diff item passes through the auto-resolve step and few reach the text
/// merge, so the step does not hold the merge.
#[tokio::test]
async fn the_auto_resolve_step_does_not_hold_the_text_merge() {
    Box::pin(with_execution(async {
        let repository = null_repository().await;
        let state = State::new();
        let change = node_change(
            &repository,
            &state,
            FileAction::Add,
            NodeFlags::File,
            "file.txt",
            None,
        );
        let (tx, _rx) = mpsc::channel(1);

        let merge = try_auto_resolve_conflict(&change, &change);
        let step = emit_diff_item_with_auto_resolve(DiffItem::Change(change.clone()), true, &tx);

        assert!(
            size_of_val(&step) < size_of_val(&merge),
            "the step holds {} bytes, the merge {}",
            size_of_val(&step),
            size_of_val(&merge)
        );
    }))
    .await;
}

/// The text merge runs on the core workers, so a conflict auto-resolves while every core blocking
/// thread is held.
#[tokio::test]
async fn a_conflict_auto_resolves_while_the_core_blocking_pool_is_held() {
    Box::pin(with_execution(async {
        let repository = null_repository().await;
        let state = State::new();
        let context = Context::from(uuid::Uuid::now_v7());
        let file = async |name: &str, text: &'static str| {
            let address = immutable::write(
                repository.clone(),
                context,
                Bytes::from_static(text.as_bytes()),
                WriteOptions::default(),
            )
            .await
            .expect("writing the file's content");
            let node = Node {
                size: text.len() as u64,
                address,
                ..in_memory::file(name)
            };
            in_memory::add(&state, repository.clone(), ROOT_NODE, node, name).await
        };
        let base = file("base", "one\ntwo\nthree\n").await;
        let mine = file("mine", "one\ntwo\nmine\n").await;
        let theirs = file("theirs", "theirs\ntwo\nthree\n").await;
        let change = |to| {
            let mut change = node_change(
                &repository,
                &state,
                FileAction::Keep,
                NodeFlags::File,
                "file.txt",
                None,
            );
            change.from.mapping.node = base;
            change.to.mapping.node = to;
            change
        };
        let (source, target) = (change(theirs), change(mine));

        let mut releases = Vec::new();
        for _ in 0..core_blocking_threads(thread_counts()) {
            let (parked, ready) = tokio::sync::oneshot::channel::<()>();
            let (release, released) = std::sync::mpsc::channel::<()>();
            drop(lore_spawn_blocking!(move || {
                let _ = parked.send(());
                let _ = released.recv();
            }));
            ready.await.expect("a blocking thread parks");
            releases.push(release);
        }
        let resolved = tokio::time::timeout(
            Duration::from_secs(10),
            try_auto_resolve_conflict(&source, &target),
        )
        .await;
        drop(releases);

        let resolved = resolved
            .expect("the merge must not wait on the blocking pool")
            .expect("auto-resolving must succeed")
            .expect("the text merges cleanly");
        assert!(resolved.flags.contains(change::Flags::ConflictAutomerged));
        assert_eq!(resolved.to.mapping.node, mine);
    }))
    .await;
}

/// A resolved conflict replaces the item in place, so the auto-resolve step holds its item
/// once, and the relay holds no item beside the step.
#[tokio::test]
async fn each_relayed_diff_item_is_held_once() {
    Box::pin(with_execution(async {
        let repository = null_repository().await;
        let state = State::new();
        let change = node_change(
            &repository,
            &state,
            FileAction::Add,
            NodeFlags::File,
            "file.txt",
            None,
        );
        let (tx, _rx) = mpsc::channel(1);
        let (inner_tx, inner_rx) = mpsc::channel(1);
        let hash = Hash::default();

        let step = emit_diff_item_with_auto_resolve(DiffItem::Change(change), true, &tx);
        let driver = std::pin::pin!(revision::diff3_with_source_cap(
            repository.clone(),
            hash,
            hash,
            hash,
            None,
            false,
            None,
            None,
            None,
            revision::MergesAcross::Unknown,
            revision::LinkSettlement::Tree,
            inner_tx,
        ));
        let relay = relay_revision_diff3(driver, inner_rx, true, &tx);

        assert!(
            size_of_val(&step) < 2 * size_of::<DiffItem>(),
            "the step holds {} bytes for an item of {}",
            size_of_val(&step),
            size_of::<DiffItem>()
        );
        assert!(
            size_of_val(&relay) < size_of_val(&step) + size_of::<DiffItem>(),
            "the relay holds {} bytes, its step {}",
            size_of_val(&relay),
            size_of_val(&step)
        );
    }))
    .await;
}

/// The name the name-claim tests claim, release and look up.
const CLAIMED_NAME: &str = "claimed";

/// Stores `latest` as the latest revision of the id derived from `name`, the shape of a branch
/// that takes its id from its name.
async fn store_derived_latest(repository: &Arc<RepositoryContext>, name: &str, latest: Hash) {
    mutable_try_store(
        repository.clone(),
        LATEST,
        fallback_id(name),
        Hash::default(),
        latest,
    )
    .await
    .expect("storing the derived id's latest");
}

/// The value of every name mapping in `repository`'s local store.
async fn name_entries(repository: &Arc<RepositoryContext>) -> Vec<BranchId> {
    let mut entries: Vec<BranchId> = lore_revision::branch::list(repository.clone())
        .await
        .expect("listing the name mappings")
        .try_collect::<Vec<_>>()
        .await
        .expect("the listing ends without an error");
    entries.sort();
    entries
}

/// A client that can write, on in-memory stores, with `remote` as its remote or none, whose mutable
/// store runs `hook` before each load, store, compare-and-swap and list it forwards, and a context
/// over the same stores with no remote.
async fn hooked_client(
    remote: Option<Arc<PagedRemote>>,
    hook: impl Fn(StoreCall, Hash, KeyType) -> Result<(), StoreError> + Send + Sync + 'static,
) -> (Arc<RepositoryContext>, Arc<RepositoryContext>) {
    let stores = hooked_client_stores(hook).await;
    let client = if remote.is_some() {
        writing_client_on(&stores, remote)
    } else {
        stores.writer.clone()
    };
    (client, stores.writer)
}

/// A hook that answers a load of a key of type `missed` as not found while `misses` is above zero,
/// and counts it down.
fn missing_loads(
    missed: KeyType,
    misses: Arc<AtomicUsize>,
) -> impl Fn(StoreCall, Hash, KeyType) -> Result<(), StoreError> + Send + Sync + 'static {
    move |call: StoreCall, _key: Hash, key_type: KeyType| {
        if call == StoreCall::Load
            && key_type == missed
            && misses
                .try_update(Ordering::SeqCst, Ordering::SeqCst, |left| {
                    left.checked_sub(1)
                })
                .is_ok()
        {
            return Err(StoreError::from(AddressNotFound { address: [0; 48] }));
        }
        Ok(())
    }
}

/// A hook that fails a load of a key of type `failed` with `Disconnected` while `failing` is set.
fn failing_loads(
    failed: KeyType,
    failing: Arc<AtomicBool>,
) -> impl Fn(StoreCall, Hash, KeyType) -> Result<(), StoreError> + Send + Sync + 'static {
    move |call: StoreCall, _key: Hash, key_type: KeyType| {
        if call == StoreCall::Load && key_type == failed && failing.load(Ordering::SeqCst) {
            return Err(StoreError::from(Disconnected));
        }
        Ok(())
    }
}

/// A hook that fails with `Disconnected` the load numbered `nth`, from zero, of those of a key of
/// type `failed` it sees while `armed` is set.
fn failing_nth_load(
    failed: KeyType,
    armed: Arc<AtomicBool>,
    nth: usize,
) -> impl Fn(StoreCall, Hash, KeyType) -> Result<(), StoreError> + Send + Sync + 'static {
    let disconnected = || StoreError::from(Disconnected);
    failing_numbered_loads(failed, armed, nth..nth + 1, disconnected)
}

/// [`failing_nth_load`] for each load numbered in `numbers`, with the error `error` makes.
fn failing_numbered_loads(
    failed: KeyType,
    armed: Arc<AtomicBool>,
    numbers: std::ops::Range<usize>,
    error: impl Fn() -> StoreError + Send + Sync + 'static,
) -> impl Fn(StoreCall, Hash, KeyType) -> Result<(), StoreError> + Send + Sync + 'static {
    let loads = AtomicUsize::new(0);
    move |call: StoreCall, _key: Hash, key_type: KeyType| {
        if call == StoreCall::Load
            && key_type == failed
            && armed.load(Ordering::SeqCst)
            && numbers.contains(&loads.fetch_add(1, Ordering::SeqCst))
        {
            return Err(error());
        }
        Ok(())
    }
}

/// The calls a [`recording_hook`] saw, in order.
type RecordedCalls = Arc<Mutex<Vec<(StoreCall, KeyType)>>>;

/// A hook that records each call it sees and its key type, and the list it records them in.
fn recording_hook() -> (
    RecordedCalls,
    impl Fn(StoreCall, Hash, KeyType) -> Result<(), StoreError> + Send + Sync + 'static,
) {
    let calls = RecordedCalls::default();
    let recorded = calls.clone();
    let hook = move |call: StoreCall, _key: Hash, key_type: KeyType| -> Result<(), StoreError> {
        recorded
            .lock()
            .expect("the recorded calls")
            .push((call, key_type));
        Ok(())
    };
    (calls, hook)
}

/// Asserts that `calls` holds a write of branch metadata, a store or a compare-and-swap, and after
/// it a compare-and-swap of a name mapping.
#[track_caller]
fn assert_metadata_stored_before_the_claim(calls: &RecordedCalls) {
    let calls = calls.lock().expect("the recorded calls");
    let metadata = calls.iter().position(|&(call, key_type)| {
        matches!(call, StoreCall::Store | StoreCall::CompareAndSwap)
            && key_type == KeyType::BranchMetadata
    });
    let claim = calls
        .iter()
        .position(|&made| made == (StoreCall::CompareAndSwap, KeyType::BranchId));
    assert!(
        metadata.is_some() && claim.is_some() && metadata < claim,
        "got {calls:?}"
    );
}

/// A repository where `name` was claimed and then released, as an archive does, which removes
/// its mapping.
async fn archived_name_repository(name: &str) -> Arc<RepositoryContext> {
    let repository = null_repository().await;
    claim_name(repository.clone(), name, BranchId::default(), branch_id(1))
        .await
        .expect("an absent mapping is claimed");
    release_name(repository.clone(), name, branch_id(1))
        .await
        .expect("the holder releases its name");
    repository
}

/// A teardown whose listing of the name mappings gives up after its first mapping removes the
/// mapping it listed and leaves the one it never reached.
#[tokio::test]
async fn purging_mapped_branches_removes_the_mappings_listed_before_the_listing_gives_up() {
    Box::pin(with_execution(async {
        let repository = null_repository().await;
        let giving_up = Arc::new(RepositoryContext::new_null_context(
            repository.immutable_store(),
            HookedStore::giving_up_listing_after(
                repository
                    .try_mutable_store_arc()
                    .expect("a null context holds a write token"),
                KeyType::BranchId,
                1,
            ),
            allow_all_repositories(),
        ));
        let names = [("first", branch_id(1)), ("second", branch_id(2))];
        for (name, id) in names {
            claim_name(repository.clone(), name, BranchId::default(), id)
                .await
                .expect("an absent mapping is claimed");
        }

        purge_mapped_branches(giving_up).await;

        let mut left = Vec::new();
        for (name, id) in names {
            match mapped(&repository, name).await {
                None => {}
                Some(mapped) => {
                    assert_eq!(mapped, id, "{name}");
                    left.push(name);
                }
            }
        }
        assert_eq!(left.len(), 1, "{left:?}");
    }))
    .await;
}

/// A claim against an absent mapping takes the name, and a second claim that read it absent is
/// refused and leaves the first in place.
#[tokio::test]
async fn claim_name_against_absent_then_refuses_a_second_claim() {
    Box::pin(with_execution(async {
        let repository = null_repository().await;

        claim_name(
            repository.clone(),
            CLAIMED_NAME,
            BranchId::default(),
            branch_id(1),
        )
        .await
        .expect("an absent mapping is claimed");
        let second = claim_name(
            repository.clone(),
            CLAIMED_NAME,
            BranchId::default(),
            branch_id(2),
        )
        .await;

        assert!(
            second
                .as_ref()
                .is_err_and(|err| err.is_branch_already_exists()),
            "got {second:?}"
        );
        assert_eq!(mapped(&repository, CLAIMED_NAME).await, Some(branch_id(1)));
    }))
    .await;
}

/// A release removes the mapping, and a claim that read the name as absent takes it.
#[tokio::test]
async fn claim_name_succeeds_over_an_archived_name() {
    Box::pin(with_execution(async {
        let repository = archived_name_repository(CLAIMED_NAME).await;
        assert_eq!(
            mapped(&repository, CLAIMED_NAME).await,
            None,
            "an archived name reads as no mapping"
        );

        claim_name(
            repository.clone(),
            CLAIMED_NAME,
            BranchId::default(),
            branch_id(2),
        )
        .await
        .expect("an archived name is claimed as an absent mapping");

        assert_eq!(mapped(&repository, CLAIMED_NAME).await, Some(branch_id(2)));
    }))
    .await;
}

/// A claim against the id it read replaces that mapping. One against an id the mapping no longer
/// holds, because it holds another id or nothing, archived or never written, is refused and writes
/// nothing.
#[tokio::test]
async fn claim_name_swaps_only_from_the_id_it_read() {
    Box::pin(with_execution(async {
        let repository = null_repository().await;
        claim_name(
            repository.clone(),
            CLAIMED_NAME,
            BranchId::default(),
            branch_id(1),
        )
        .await
        .expect("an absent mapping is claimed");

        claim_name(repository.clone(), CLAIMED_NAME, branch_id(1), branch_id(2))
            .await
            .expect("the mapping read is replaced");
        assert_eq!(mapped(&repository, CLAIMED_NAME).await, Some(branch_id(2)));

        let archived = archived_name_repository(CLAIMED_NAME).await;
        let unwritten = null_repository().await;
        for (held, repository) in [
            ("another id", repository),
            ("an archived name", archived),
            ("nothing", unwritten),
        ] {
            let before = name_entries(&repository).await;
            let claimed =
                claim_name(repository.clone(), CLAIMED_NAME, branch_id(1), branch_id(3)).await;
            assert!(
                claimed
                    .as_ref()
                    .is_err_and(|err| err.is_branch_already_exists()),
                "a mapping holding {held}: got {claimed:?}"
            );
            assert_eq!(name_entries(&repository).await, before, "{held}");
        }
    }))
    .await;
}

/// A claim over a mapping that already names the claiming branch succeeds and leaves the mapping
/// as it is, whatever value the claim read.
#[tokio::test]
async fn claim_name_succeeds_when_the_mapping_names_the_claiming_branch() {
    Box::pin(with_execution(async {
        let repository = null_repository().await;
        claim_name(
            repository.clone(),
            CLAIMED_NAME,
            BranchId::default(),
            branch_id(1),
        )
        .await
        .expect("an absent mapping is claimed");

        for read in [BranchId::default(), branch_id(2)] {
            claim_name(repository.clone(), CLAIMED_NAME, read, branch_id(1))
                .await
                .expect("the mapping already names the claiming branch");
            assert_eq!(
                name_entries(&repository).await,
                [branch_id(1)],
                "read {read:?}"
            );
        }
    }))
    .await;
}

/// A claim for branch zero fails `InvalidArguments` and leaves the mapping as it is, absent or
/// held.
#[tokio::test]
async fn claim_name_for_branch_zero_fails_invalid_arguments() {
    Box::pin(with_execution(async {
        let held = null_repository().await;
        claim_name(
            held.clone(),
            CLAIMED_NAME,
            BranchId::default(),
            branch_id(1),
        )
        .await
        .expect("an absent mapping is claimed");

        for (read, repository) in [
            (BranchId::default(), null_repository().await),
            (branch_id(1), held),
        ] {
            let before = name_entries(&repository).await;
            let claimed =
                claim_name(repository.clone(), CLAIMED_NAME, read, BranchId::default()).await;
            assert!(
                claimed
                    .as_ref()
                    .is_err_and(|err| err.is_invalid_arguments()),
                "read {read:?}: got {claimed:?}"
            );
            assert_eq!(name_entries(&repository).await, before, "read {read:?}");
        }
    }))
    .await;
}

/// A release of a name with no mapping, never written or archived, fails `BranchNotFound` and
/// writes nothing.
#[tokio::test]
async fn release_name_refuses_a_name_with_no_mapping() {
    Box::pin(with_execution(async {
        for (shape, repository) in [
            ("never written", null_repository().await),
            (
                "an archived name",
                archived_name_repository(CLAIMED_NAME).await,
            ),
        ] {
            let before = name_entries(&repository).await;
            let released = release_name(repository.clone(), CLAIMED_NAME, branch_id(1)).await;
            assert!(
                released
                    .as_ref()
                    .is_err_and(|err| err.is_branch_not_found()),
                "a mapping {shape}: got {released:?}"
            );
            assert_eq!(name_entries(&repository).await, before, "a mapping {shape}");
        }
    }))
    .await;
}

/// A release by branch zero fails `BranchNotFound` and writes nothing, over a name never written
/// or archived.
#[tokio::test]
async fn release_name_by_branch_zero_fails_and_writes_nothing() {
    Box::pin(with_execution(async {
        for (shape, repository) in [
            ("never written", null_repository().await),
            (
                "an archived name",
                archived_name_repository(CLAIMED_NAME).await,
            ),
        ] {
            let before = name_entries(&repository).await;
            let released =
                release_name(repository.clone(), CLAIMED_NAME, BranchId::default()).await;
            assert!(
                released
                    .as_ref()
                    .is_err_and(|err| err.is_branch_not_found()),
                "a mapping {shape}: got {released:?}"
            );
            assert_eq!(name_entries(&repository).await, before, "a mapping {shape}");
        }
    }))
    .await;
}

/// A claim and a release on a context without a write token fail with `WriteRequired`.
#[tokio::test]
async fn claim_name_and_release_name_need_a_write_token() {
    Box::pin(with_execution(async {
        let repository = Arc::new(null_repository().await.without_command_locks());

        let claimed = claim_name(
            repository.clone(),
            CLAIMED_NAME,
            BranchId::default(),
            branch_id(1),
        )
        .await;
        let released = release_name(repository, CLAIMED_NAME, branch_id(1)).await;

        assert!(
            claimed.as_ref().is_err_and(|err| err.is_write_required()),
            "claim: got {claimed:?}"
        );
        assert!(
            released.as_ref().is_err_and(|err| err.is_write_required()),
            "release: got {released:?}"
        );
    }))
    .await;
}

/// A claim and a release whose compare-and-swap of the name's mapping fails report the store's
/// error.
#[tokio::test]
async fn claim_name_and_release_name_report_a_failed_swap() {
    Box::pin(with_execution(async {
        let repository = hooked_repository(|call, _key, key_type| match (call, key_type) {
            (StoreCall::CompareAndSwap, KeyType::BranchId) => Err(StoreError::from(Disconnected)),
            _ => Ok(()),
        })
        .await;

        let claimed = claim_name(
            repository.clone(),
            CLAIMED_NAME,
            BranchId::default(),
            branch_id(1),
        )
        .await;
        let released = release_name(repository, CLAIMED_NAME, branch_id(1)).await;

        assert!(
            claimed.as_ref().is_err_and(|err| err.is_disconnected()),
            "claim: got {claimed:?}"
        );
        assert!(
            released.as_ref().is_err_and(|err| err.is_disconnected()),
            "release: got {released:?}"
        );
    }))
    .await;
}

/// A release by a branch the mapping no longer names is refused and leaves the mapping alone.
#[tokio::test]
async fn release_name_leaves_a_mapping_that_names_another_branch() {
    Box::pin(with_execution(async {
        let repository = null_repository().await;
        claim_name(
            repository.clone(),
            CLAIMED_NAME,
            BranchId::default(),
            branch_id(2),
        )
        .await
        .expect("an absent mapping is claimed");

        let released = release_name(repository.clone(), CLAIMED_NAME, branch_id(1)).await;

        assert!(
            released
                .as_ref()
                .is_err_and(|err| err.is_branch_not_found()),
            "got {released:?}"
        );
        assert_eq!(mapped(&repository, CLAIMED_NAME).await, Some(branch_id(2)));
    }))
    .await;
}

/// A lookup that answers the id derived from the name leaves the name unmapped.
#[tokio::test]
async fn lookup_name_local_unwritten_writes_nothing() {
    Box::pin(with_execution(async {
        let repository = null_repository().await;
        store_derived_latest(&repository, CLAIMED_NAME, revision(1)).await;

        let found = lookup_name_local_unwritten(repository.clone(), CLAIMED_NAME)
            .await
            .expect("the lookup reads the local store");

        assert_eq!(found, Some(NamedBranch::Derived(fallback_id(CLAIMED_NAME))));
        assert_eq!(
            name_entries(&repository).await,
            Vec::<BranchId>::new(),
            "the lookup leaves the name unmapped"
        );
    }))
    .await;
}

/// A name with no mapping, never written or archived, names the id derived from it when that id
/// has a latest revision, and a claim against the answer's mapping value takes the name.
#[tokio::test]
async fn lookup_name_local_unwritten_answers_the_derived_id_for_an_absent_key() {
    Box::pin(with_execution(async {
        for (shape, repository) in [
            ("never written", null_repository().await),
            (
                "an archived name",
                archived_name_repository(CLAIMED_NAME).await,
            ),
        ] {
            store_derived_latest(&repository, CLAIMED_NAME, revision(1)).await;

            let found = lookup_name_local_unwritten(repository.clone(), CLAIMED_NAME)
                .await
                .expect("the lookup reads the local store")
                .expect("the derived id names the branch");

            assert_eq!(
                found,
                NamedBranch::Derived(fallback_id(CLAIMED_NAME)),
                "a mapping {shape}"
            );
            claim_name(
                repository.clone(),
                CLAIMED_NAME,
                found.mapping(),
                branch_id(2),
            )
            .await
            .expect("a claim against the mapping value read takes the name");
            assert_eq!(
                mapped(&repository, CLAIMED_NAME).await,
                Some(branch_id(2)),
                "a mapping {shape}"
            );
        }
    }))
    .await;
}

/// A name with no mapping names no branch when the id derived from it has no latest revision.
#[tokio::test]
async fn lookup_name_local_unwritten_answers_none_without_a_derived_latest() {
    Box::pin(with_execution(async {
        let found = lookup_name_local_unwritten(null_repository().await, CLAIMED_NAME)
            .await
            .expect("the lookup reads the local store");

        assert_eq!(found, None);
    }))
    .await;
}

/// A held mapping answers the id it holds, the derived id included, ahead of an id derived from
/// the name that has a latest revision, and a claim against the answer's mapping value takes the
/// name.
#[tokio::test]
async fn lookup_name_local_unwritten_answers_a_held_mapping() {
    Box::pin(with_execution(async {
        for held in [branch_id(1), fallback_id(CLAIMED_NAME)] {
            let repository = null_repository().await;
            claim_name(repository.clone(), CLAIMED_NAME, BranchId::default(), held)
                .await
                .expect("an absent mapping is claimed");
            store_derived_latest(&repository, CLAIMED_NAME, revision(1)).await;

            let found = lookup_name_local_unwritten(repository.clone(), CLAIMED_NAME)
                .await
                .expect("the lookup reads the local store")
                .expect("the mapping names the branch");

            assert_eq!(found, NamedBranch::Mapped(held));
            claim_name(
                repository.clone(),
                CLAIMED_NAME,
                found.mapping(),
                branch_id(2),
            )
            .await
            .expect("a claim against the mapping value read takes the name");
            assert_eq!(
                mapped(&repository, CLAIMED_NAME).await,
                Some(branch_id(2)),
                "held {held:?}"
            );
        }
    }))
    .await;
}

/// A repository holding a latest revision of the id derived from [`CLAIMED_NAME`], whose metadata
/// key names bytes that are not metadata.
async fn corrupt_derived_metadata() -> Arc<RepositoryContext> {
    let repository = null_repository().await;
    store_derived_latest(&repository, CLAIMED_NAME, revision(1)).await;
    store_unreadable_metadata(&repository, fallback_id(CLAIMED_NAME)).await;
    repository
}

/// A failed read of the name's mapping, or of the latest revision, the metadata key or the metadata
/// blob of the id derived from the name, fails the lookup with the read's error.
#[tokio::test]
async fn lookup_name_local_unwritten_reports_a_failed_read() {
    Box::pin(with_execution(async {
        let failing_mapping = hooked_repository(|call, _key, key_type| match call {
            StoreCall::Load if key_type == KeyType::BranchId => Err(StoreError::from(Disconnected)),
            _ => Ok(()),
        })
        .await;
        let failing_mapping: (&str, _, fn(&BranchError) -> bool) = (
            "a failed mapping load",
            failing_mapping,
            BranchError::is_disconnected,
        );
        for (shape, repository, failed) in
            std::iter::once(failing_mapping).chain(unreadable_derived_branches().await)
        {
            let found = lookup_name_local_unwritten(repository, CLAIMED_NAME).await;

            assert!(found.as_ref().is_err_and(failed), "{shape}: got {found:?}");
        }
    }))
    .await;
}

/// A branch whose id derives from its name, archived as this version archives it (name released,
/// metadata stamped archived, latest revision kept), names no branch: the lookup in the local
/// store answers none, the name lookup finds no branch and maps the name to nothing, and a create
/// takes the name.
#[tokio::test]
async fn an_archived_derived_branch_names_no_branch() {
    Box::pin(with_execution(async {
        let repository = null_repository().await;
        archive_branch(&repository, fallback_id(CLAIMED_NAME), CLAIMED_NAME).await;

        let found = lookup_name_local_unwritten(repository.clone(), CLAIMED_NAME)
            .await
            .expect("the lookup reads the local store");
        let loaded = load_name_to_id(repository.clone(), CLAIMED_NAME).await;

        assert_eq!(found, None);
        assert!(
            loaded.as_ref().is_err_and(|err| err.is_branch_not_found()),
            "got {loaded:?}"
        );
        assert_eq!(
            name_entries(&repository).await,
            Vec::<BranchId>::new(),
            "the name lookup maps the name to nothing"
        );
        create_root(&repository, branch_id(2), CLAIMED_NAME)
            .await
            .expect("the archived branch's name is free");
        assert_eq!(mapped(&repository, CLAIMED_NAME).await, Some(branch_id(2)));
    }))
    .await;
}

/// The metadata of a branch whose id derives from [`CLAIMED_NAME`], naming it `name`.
fn derived_metadata(name: &str) -> lore_revision::metadata::Metadata {
    let mut metadata = lore_revision::metadata::Metadata::new();
    metadata_populate(
        &mut metadata,
        fallback_id(CLAIMED_NAME),
        name,
        default_category(),
        "creator",
        1,
        Vec::new(),
    )
    .expect("populating the branch's metadata");
    metadata
}

/// A repository whose local store holds `metadata` as the metadata of the id derived from
/// [`CLAIMED_NAME`].
async fn with_derived_metadata(
    metadata: lore_revision::metadata::Metadata,
) -> Arc<RepositoryContext> {
    let repository = null_repository().await;
    let hash = metadata
        .serialize(repository.clone())
        .await
        .expect("storing the branch's metadata");
    mutable_store_metadata(repository.clone(), fallback_id(CLAIMED_NAME), hash)
        .await
        .expect("storing the branch's metadata hash");
    repository
}

/// A name with no mapping names the id derived from it where that id has a latest revision and no
/// metadata that says it is archived or names it otherwise: none, metadata naming the branch so in
/// any case, metadata a restore left, metadata without a name, or a key naming a blob the store
/// doesn't hold. Metadata naming the branch so is also what an older version's archive leaves
/// (name released, metadata unchanged), which reads as live: the known limit. The name lookup maps
/// the name to it.
#[tokio::test]
async fn a_live_derived_branch_still_resolves() {
    Box::pin(with_execution(async {
        let id = fallback_id(CLAIMED_NAME);
        let mut restored = derived_metadata(CLAIMED_NAME);
        restored
            .set_u64(ARCHIVED, 1)
            .expect("sets the archive time");
        restored
            .set_u64(RESTORED, 2)
            .expect("sets the restore time");
        let mut nameless = lore_revision::metadata::Metadata::new();
        nameless.set_binary(ID, id.data()).expect("sets the id");
        let unheld = null_repository().await;
        mutable_store_metadata(unheld.clone(), id, revision(9))
            .await
            .expect("storing a metadata hash");

        for (shape, repository) in [
            ("no metadata", null_repository().await),
            (
                "live metadata, as an older version's archive leaves it",
                with_derived_metadata(derived_metadata(CLAIMED_NAME)).await,
            ),
            (
                "metadata naming it in another case",
                with_derived_metadata(derived_metadata(&CLAIMED_NAME.to_uppercase())).await,
            ),
            ("restored metadata", with_derived_metadata(restored).await),
            (
                "metadata without a name",
                with_derived_metadata(nameless).await,
            ),
            ("a metadata blob the store doesn't hold", unheld),
        ] {
            store_derived_latest(&repository, CLAIMED_NAME, revision(1)).await;

            let found = lookup_name_local_unwritten(repository.clone(), CLAIMED_NAME)
                .await
                .expect("the lookup reads the local store");
            let loaded = load_name_to_id(repository.clone(), CLAIMED_NAME).await;

            assert_eq!(found, Some(NamedBranch::Derived(id)), "{shape}");
            assert_eq!(loaded.ok(), Some(id), "{shape}");
            assert_eq!(
                mapped(&repository, CLAIMED_NAME).await,
                Some(id),
                "{shape}: the name lookup maps the name"
            );
        }
    }))
    .await;
}

/// A branch whose id derives from its name, archived, then restored under another name, holds the
/// new name alone: the old name names no branch in the local store, the name lookup finds no
/// branch and maps it to nothing, and a create takes it.
#[tokio::test]
async fn a_derived_branch_restored_under_another_name_frees_its_old_name() {
    Box::pin(with_execution(async {
        let repository = null_repository().await;
        let id = fallback_id(CLAIMED_NAME);
        archive_branch(&repository, id, CLAIMED_NAME).await;
        create_root(&repository, id, "renamed")
            .await
            .expect("the archived branch is restored under another name");

        let found = lookup_name_local_unwritten(repository.clone(), CLAIMED_NAME)
            .await
            .expect("the lookup reads the local store");
        let loaded = load_name_to_id(repository.clone(), CLAIMED_NAME).await;

        assert_eq!(found, None);
        assert!(
            loaded.as_ref().is_err_and(|err| err.is_branch_not_found()),
            "got {loaded:?}"
        );
        assert_eq!(
            name_entries(&repository).await,
            [id],
            "the new name alone maps to the branch"
        );
        create_root(&repository, branch_id(2), CLAIMED_NAME)
            .await
            .expect("the old name is free");
        assert_eq!(mapped(&repository, CLAIMED_NAME).await, Some(branch_id(2)));
        assert_eq!(mapped(&repository, "renamed").await, Some(id));
    }))
    .await;
}

/// A branch whose id derives from its name, archived, is restored under its name by a create given
/// its id, and the name maps to it again.
#[tokio::test]
async fn an_archived_derived_branch_is_restored_under_its_name() {
    Box::pin(with_execution(async {
        let repository = null_repository().await;
        let id = fallback_id(CLAIMED_NAME);
        archive_branch(&repository, id, CLAIMED_NAME).await;

        let restored = create_root(&repository, id, CLAIMED_NAME).await;

        assert_eq!(restored.as_ref().ok(), Some(&id), "got {restored:?}");
        assert_eq!(mapped(&repository, CLAIMED_NAME).await, Some(id));
        assert_eq!(
            lookup_name_local_unwritten(repository.clone(), CLAIMED_NAME)
                .await
                .expect("the lookup reads the local store"),
            Some(NamedBranch::Mapped(id))
        );
    }))
    .await;
}

/// The lookup in the local store reads the metadata of the id derived from the name from the local
/// store alone: metadata only the remote holds, which says the branch is archived, reads as a blob
/// the store doesn't hold, so the branch reads as live, and the local store still lacks the blob.
#[tokio::test]
async fn derived_metadata_only_the_remote_holds_reads_as_live() {
    Box::pin(with_execution(async {
        let id = fallback_id(CLAIMED_NAME);
        let source = null_repository().await;
        let mut archived = derived_metadata(CLAIMED_NAME);
        archived
            .set_u64(ARCHIVED, 1)
            .expect("sets the archive time");
        let hash = archived
            .serialize(source.clone())
            .await
            .expect("storing the branch's metadata at the remote");
        let stores = client_stores().await;
        store_derived_latest(&stores.writer, CLAIMED_NAME, revision(1)).await;
        mutable_store_metadata(stores.writer.clone(), id, hash)
            .await
            .expect("storing the branch's metadata hash");
        let storage = crate::immutable::serving::serving_remote(
            &source,
            crate::immutable::serving::Serving::default(),
        );
        let remote = PagedRemote::new(branch_id(7), Hash::default());
        let client =
            crate::paged_remote::client_on_storage(&stores, Arc::new(remote), vec![storage]);

        let found = lookup_name_local_unwritten(client, CLAIMED_NAME)
            .await
            .expect("the lookup reads the local store");

        assert_eq!(found, Some(NamedBranch::Derived(id)));
        let local = lore_revision::metadata::Metadata::deserialize_with(
            stores.writer.clone(),
            hash,
            ReadOptions::default().no_remote(),
        )
        .await;
        assert!(
            matches!(&local, Err(err) if err.is_address_not_found()),
            "the local store holds no copy of the blob"
        );
    }))
    .await;
}

/// Without a remote, a name with no mapping maps to the id derived from it when that id has a
/// latest revision, and the lookup caches the mapping.
#[tokio::test]
async fn load_name_to_id_answers_and_caches_the_derived_id() {
    Box::pin(with_execution(async {
        let repository = null_repository().await;
        store_derived_latest(&repository, CLAIMED_NAME, revision(1)).await;

        let id = load_name_to_id(repository.clone(), CLAIMED_NAME)
            .await
            .expect("the derived id has a latest revision");

        assert_eq!(id, fallback_id(CLAIMED_NAME));
        assert_eq!(
            mapped(&repository, CLAIMED_NAME).await,
            Some(fallback_id(CLAIMED_NAME)),
            "the lookup caches the mapping"
        );
    }))
    .await;
}

/// Without a remote, a name with no mapping whose derived id has no latest revision is not found,
/// and the lookup writes no mapping.
#[tokio::test]
async fn load_name_to_id_without_a_derived_latest_finds_no_branch() {
    Box::pin(with_execution(async {
        let repository = null_repository().await;

        let found = load_name_to_id(repository.clone(), CLAIMED_NAME).await;

        assert!(
            found.as_ref().is_err_and(|err| err.is_branch_not_found()),
            "got {found:?}"
        );
        assert_eq!(
            name_entries(&repository).await,
            Vec::<BranchId>::new(),
            "the lookup writes no mapping"
        );
    }))
    .await;
}

/// A repository holding a latest revision of the id derived from [`CLAIMED_NAME`], whose loads of
/// that id's `function` value fail with `Disconnected`, and no other loads.
async fn failing_derived_load(function: &'static str) -> Arc<RepositoryContext> {
    let failing = Arc::new(std::sync::OnceLock::new());
    let hooked = failing.clone();
    let repository = hooked_repository(move |call, key, _key_type| {
        if call == StoreCall::Load && hooked.get() == Some(&key) {
            return Err(StoreError::from(Disconnected));
        }
        Ok(())
    })
    .await;
    let (key, _) = mutable_key(
        repository.salt(),
        function,
        repository.id,
        fallback_id(CLAIMED_NAME),
    );
    failing.set(key).expect("the failing key is set once");
    store_derived_latest(&repository, CLAIMED_NAME, revision(1)).await;
    repository
}

/// A repository holding a latest revision of the id derived from [`CLAIMED_NAME`] and metadata
/// that says the branch is archived, whose immutable store fails each read of that metadata blob
/// with `Disconnected`.
async fn failing_derived_metadata_read() -> Arc<RepositoryContext> {
    let failing = Arc::new(std::sync::OnceLock::new());
    let hooked = failing.clone();
    let stores = null_repository().await;
    let repository = Arc::new(RepositoryContext::new_null_context(
        HookedImmutableStore::wrap(stores.immutable_store(), move |call, _, address| {
            if call == ImmutableCall::Get && hooked.get() == Some(&address.hash) {
                return Err(StoreError::from(Disconnected));
            }
            Ok(())
        }),
        stores
            .try_mutable_store_arc()
            .expect("a null context holds a write token"),
        allow_all_repositories(),
    ));
    let mut archived = derived_metadata(CLAIMED_NAME);
    archived
        .set_u64(ARCHIVED, 1)
        .expect("sets the archive time");
    let hash = archived
        .serialize(repository.clone())
        .await
        .expect("storing the branch's metadata");
    mutable_store_metadata(repository.clone(), fallback_id(CLAIMED_NAME), hash)
        .await
        .expect("storing the branch's metadata hash");
    failing.set(hash).expect("the failing blob is set once");
    store_derived_latest(&repository, CLAIMED_NAME, revision(1)).await;
    repository
}

/// Repositories where the id derived from [`CLAIMED_NAME`] has a latest revision, and a read of its
/// latest, its metadata key or its metadata blob fails, the blob as a failed read and as bytes that
/// are not metadata. Each with the shape's name and the test of the error the read fails with.
async fn unreadable_derived_branches() -> [(
    &'static str,
    Arc<RepositoryContext>,
    fn(&BranchError) -> bool,
); 4] {
    [
        (
            "a failed latest load",
            failing_derived_load(LATEST).await,
            BranchError::is_disconnected,
        ),
        (
            "a failed metadata key load",
            failing_derived_load(METADATA).await,
            BranchError::is_disconnected,
        ),
        (
            "a failed metadata blob read",
            failing_derived_metadata_read().await,
            BranchError::is_disconnected,
        ),
        (
            "corrupt metadata",
            corrupt_derived_metadata().await,
            BranchError::is_internal,
        ),
    ]
}

/// Without a remote, a name with no mapping whose derived id's latest or metadata can't be read
/// fails the name lookup with the read's error, and the lookup writes no mapping.
#[tokio::test]
async fn load_name_to_id_fails_on_an_unreadable_derived_branch() {
    Box::pin(with_execution(async {
        for (shape, repository, failed) in unreadable_derived_branches().await {
            let found = load_name_to_id(repository.clone(), CLAIMED_NAME).await;

            assert!(found.as_ref().is_err_and(failed), "{shape}: got {found:?}");
            assert_eq!(
                name_entries(&repository).await,
                Vec::<BranchId>::new(),
                "{shape}: the lookup writes no mapping"
            );
        }
    }))
    .await;
}

/// A create of a name with no mapping whose derived id's latest or metadata can't be read fails
/// with the read's error and takes no name: the derived id may name a live branch.
#[tokio::test]
async fn a_create_fails_on_an_unreadable_derived_branch() {
    Box::pin(with_execution(async {
        for (shape, repository, failed) in unreadable_derived_branches().await {
            let created = create_root(&repository, branch_id(2), CLAIMED_NAME).await;

            assert!(
                created.as_ref().is_err_and(failed),
                "{shape}: got {created:?}"
            );
            assert_eq!(
                name_entries(&repository).await,
                Vec::<BranchId>::new(),
                "{shape}: the create claims no name"
            );
        }
    }))
    .await;
}

/// A restore under another name of an archived branch whose old name has no mapping, where a read
/// of the id derived from the old name fails, fails with the read's error and claims no name.
#[tokio::test]
async fn a_restore_under_another_name_fails_on_an_unreadable_derived_branch() {
    Box::pin(with_execution(async {
        for (shape, repository, failed) in unreadable_derived_branches().await {
            write_record(
                &repository,
                branch_id(2),
                BranchLatestStatus::Divergent,
                BranchId::default(),
            )
            .await
            .expect("an unclaimed name is written");
            let hash = metadata_hash(repository.clone(), branch_id(2))
                .await
                .expect("the record holds metadata");
            let metadata = lore_revision::branch::metadata(repository.clone(), branch_id(2))
                .await
                .expect("the record holds metadata");
            archive_record(
                repository.clone(),
                branch_id(2),
                CLAIMED_NAME,
                hash,
                metadata,
            )
            .await
            .expect("the branch holds its name");

            let restored = create_root(&repository, branch_id(2), "renamed").await;

            assert!(
                restored.as_ref().is_err_and(failed),
                "{shape}: got {restored:?}"
            );
            assert_eq!(
                name_entries(&repository).await,
                Vec::<BranchId>::new(),
                "{shape}: the restore claims no name"
            );
        }
    }))
    .await;
}

/// An archive of a branch whose id derives from its name, which the local store doesn't map, where
/// the read of that id's latest revision fails, fails with the read's error and archives nothing.
/// The latest's read is the one that fails: a failed read of the metadata fails the archive before
/// its lookup of the name.
#[tokio::test]
async fn an_archive_fails_on_an_unreadable_derived_branch() {
    Box::pin(with_execution(async {
        let repository = failing_derived_load(LATEST).await;
        let (id, _) = branch_named_elsewhere(&repository, true).await;

        let archived = lore_revision::branch::delete(repository.clone(), id).await;

        assert!(
            archived.as_ref().is_err_and(|err| err.is_disconnected()),
            "got {archived:?}"
        );
        let metadata = lore_revision::branch::metadata(repository, id)
            .await
            .expect("the branch keeps its metadata");
        assert!(
            metadata.get_u64(ARCHIVED).is_err(),
            "the metadata records no archive"
        );
    }))
    .await;
}

/// A resolution of a name with no mapping, where a read of the id derived from the name fails,
/// fails with the read's error rather than asking the remote, as the commands that resolve a branch
/// by name do: a switch, a push, branch info and diff, and the lock commands.
#[tokio::test]
async fn resolve_fails_on_an_unreadable_derived_branch() {
    Box::pin(with_execution(async {
        for (shape, repository, failed) in unreadable_derived_branches().await {
            let resolved = lore_revision::branch::resolve(repository, CLAIMED_NAME).await;

            assert!(
                resolved.as_ref().is_err_and(failed),
                "{shape}: got {resolved:?}"
            );
        }
    }))
    .await;
}

/// Creates the root branch `id` named `name` with [`create_on`].
async fn create_root(
    repository: &Arc<RepositoryContext>,
    id: BranchId,
    name: &str,
) -> Result<BranchId, BranchError> {
    create_on(repository, id, name, Vec::new()).await
}

/// Writes the record of the root branch `id` named [`CLAIMED_NAME`] at a latest revision, claiming
/// the name from `name_expected`.
async fn write_record(
    repository: &Arc<RepositoryContext>,
    id: BranchId,
    status: BranchLatestStatus,
    name_expected: BranchId,
) -> Result<(), BranchError> {
    create_record(
        repository.clone(),
        id,
        CLAIMED_NAME,
        default_category(),
        "creator",
        1,
        Vec::new(),
        None,
        revision(1),
        status,
        name_expected,
    )
    .await
}

/// Two creates of one name with different ids, run at once, leave one branch: one succeeds, the
/// other fails with `BranchAlreadyExists`, and the name maps to the one that succeeded. The creates
/// meet between their reads and their claims only by chance, so
/// `a_lost_create_rolls_back_its_metadata` is what checks a lost claim.
#[tokio::test]
async fn concurrent_creates_of_one_name_leave_one_winner() {
    Box::pin(with_execution(async {
        let repository = null_repository().await;
        for round in 0..32u8 {
            let name = format!("concurrent-{round}");
            let mut creates = JoinSet::new();
            for id in [branch_id(2 * round + 1), branch_id(2 * round + 2)] {
                let repository = repository.clone();
                let name = name.clone();
                lore_spawn!(
                    creates,
                    async move { create_root(&repository, id, &name).await }
                );
            }
            let mut outcomes = Vec::new();
            while let Some(outcome) = creates.join_next().await {
                outcomes.push(outcome.expect("the create runs to its end"));
            }

            let won = outcomes.iter().filter(|outcome| outcome.is_ok()).count();
            let lost = outcomes
                .iter()
                .filter(|outcome| {
                    outcome
                        .as_ref()
                        .is_err_and(|err| err.is_branch_already_exists())
                })
                .count();
            assert_eq!((won, lost), (1, 1), "{name}: got {outcomes:?}");
            let winner = outcomes.iter().find_map(|outcome| outcome.as_ref().ok());
            assert_eq!(mapped(&repository, &name).await.as_ref(), winner, "{name}");
        }
    }))
    .await;
}

/// A record write that loses its claim, because another branch claimed the name after the value
/// it claims from was read, fails with `BranchAlreadyExists` and leaves no record: its metadata
/// reads as absent, it has no latest revision, and the mapping names the other branch.
#[tokio::test]
async fn a_lost_create_rolls_back_its_metadata() {
    Box::pin(with_execution(async {
        let repository = null_repository().await;
        claim_name(
            repository.clone(),
            CLAIMED_NAME,
            BranchId::default(),
            branch_id(1),
        )
        .await
        .expect("an absent mapping is claimed");

        let written = write_record(
            &repository,
            branch_id(2),
            BranchLatestStatus::Divergent,
            BranchId::default(),
        )
        .await;

        assert!(
            written
                .as_ref()
                .is_err_and(|err| err.is_branch_already_exists()),
            "got {written:?}"
        );
        assert_no_record(&repository, branch_id(2)).await;
        assert_eq!(mapped(&repository, CLAIMED_NAME).await, Some(branch_id(1)));
    }))
    .await;
}

/// A record write whose claim fails in the store fails with the store's error and leaves no
/// record.
#[tokio::test]
async fn a_record_write_whose_claim_fails_in_the_store_rolls_back_its_metadata() {
    Box::pin(with_execution(async {
        let repository = hooked_repository(|call, _key, key_type| match (call, key_type) {
            (StoreCall::CompareAndSwap, KeyType::BranchId) => Err(StoreError::from(Disconnected)),
            _ => Ok(()),
        })
        .await;

        let written = write_record(
            &repository,
            branch_id(2),
            BranchLatestStatus::Divergent,
            BranchId::default(),
        )
        .await;

        assert!(
            written.as_ref().is_err_and(|err| err.is_disconnected()),
            "got {written:?}"
        );
        assert_no_record(&repository, branch_id(2)).await;
    }))
    .await;
}

/// A record write whose claim fails leaves a metadata value another writer stored after the
/// record's metadata write.
#[tokio::test]
async fn a_failed_claim_leaves_metadata_stored_after_the_records() {
    Box::pin(with_execution(async {
        let armed = Arc::new(AtomicBool::new(true));
        let repository = answering_repository(
            |call, _key, key_type| match (call, key_type) {
                (StoreCall::CompareAndSwap, KeyType::BranchId) => {
                    Err(StoreError::from(Disconnected))
                }
                _ => Ok(()),
            },
            answered(
                move |inner: Arc<dyn MutableStore>, partition, call, key, key_type| {
                    let overwrite = call == StoreCall::CompareAndSwap
                        && key_type == KeyType::BranchMetadata
                        && armed.swap(false, Ordering::SeqCst);
                    async move {
                        if overwrite {
                            inner.store(partition, key, revision(9), key_type).await
                        } else {
                            Ok(())
                        }
                    }
                },
            ),
        )
        .await;

        let written = write_record(
            &repository,
            branch_id(2),
            BranchLatestStatus::Divergent,
            BranchId::default(),
        )
        .await;

        assert!(
            written.as_ref().is_err_and(|err| err.is_disconnected()),
            "got {written:?}"
        );
        assert_eq!(
            metadata_hash(repository.clone(), branch_id(2)).await.ok(),
            Some(revision(9))
        );
    }))
    .await;
}

/// A record write for branch zero fails `InvalidArguments` and writes nothing.
#[tokio::test]
async fn create_record_of_branch_zero_fails_and_writes_nothing() {
    Box::pin(with_execution(async {
        let (calls, hook) = recording_hook();
        let repository = hooked_repository(hook).await;

        let written = write_record(
            &repository,
            BranchId::default(),
            BranchLatestStatus::Divergent,
            BranchId::default(),
        )
        .await;

        assert!(
            written
                .as_ref()
                .is_err_and(|err| err.is_invalid_arguments()),
            "got {written:?}"
        );
        let calls = calls.lock().expect("the recorded calls");
        assert!(
            calls
                .iter()
                .all(|&(call, _)| !matches!(call, StoreCall::Store | StoreCall::CompareAndSwap)),
            "got {calls:?}"
        );
    }))
    .await;
}

/// A record write for an id whose metadata key holds a value, as another create of the id leaves
/// it, fails with `BranchAlreadyExists` and writes nothing: the value stays, the name has no
/// mapping, and the id has no latest revision.
#[tokio::test]
async fn a_record_write_for_an_id_with_metadata_writes_nothing() {
    Box::pin(with_execution(async {
        let repository = null_repository().await;
        mutable_store_metadata(repository.clone(), branch_id(2), revision(9))
            .await
            .expect("storing the other create's metadata");

        let written = write_record(
            &repository,
            branch_id(2),
            BranchLatestStatus::Divergent,
            BranchId::default(),
        )
        .await;

        assert!(
            written
                .as_ref()
                .is_err_and(|err| err.is_branch_already_exists()),
            "got {written:?}"
        );
        assert_eq!(
            metadata_hash(repository.clone(), branch_id(2)).await.ok(),
            Some(revision(9))
        );
        assert_eq!(mapped(&repository, CLAIMED_NAME).await, None);
        let latest = load_latest_local(repository.clone(), branch_id(2)).await;
        assert!(
            latest.as_ref().is_err_and(|err| err.is_branch_not_found()),
            "latest: got {latest:?}"
        );
    }))
    .await;
}

/// Asserts that branch `id` has no record: its metadata reads as absent, and it has no latest
/// revision.
async fn assert_no_record(repository: &Arc<RepositoryContext>, id: BranchId) {
    let metadata = metadata_hash(repository.clone(), id).await;
    assert!(
        metadata
            .as_ref()
            .is_err_and(|err| err.is_branch_not_found()),
        "metadata: got {metadata:?}"
    );
    let latest = load_latest_local(repository.clone(), id).await;
    assert!(
        latest.as_ref().is_err_and(|err| err.is_branch_not_found()),
        "latest: got {latest:?}"
    );
}

/// A create of a name whose mapping names a branch with no metadata claims the name from that
/// mapping.
#[tokio::test]
async fn create_over_a_stale_mapping_claims_the_name() {
    Box::pin(with_execution(async {
        let repository = null_repository().await;
        claim_name(
            repository.clone(),
            CLAIMED_NAME,
            BranchId::default(),
            branch_id(1),
        )
        .await
        .expect("an absent mapping is claimed");

        create_root(&repository, branch_id(2), CLAIMED_NAME)
            .await
            .expect("a mapping to a branch with no metadata leaves the name unclaimed");

        assert_eq!(mapped(&repository, CLAIMED_NAME).await, Some(branch_id(2)));
    }))
    .await;
}

/// A create given a name that isn't valid, or a parent that's zero, the branch itself or a
/// personal branch, fails with `InvalidArguments` and maps no name.
#[tokio::test]
async fn a_create_with_an_invalid_name_or_parent_fails_with_invalid_arguments() {
    Box::pin(with_execution(async {
        let repository = null_repository().await;
        create(
            repository.clone(),
            &in_memory::token(),
            branch_id(1),
            "personal",
            personal_category(),
            "creator",
            1,
            Vec::new(),
            false,
            false,
        )
        .await
        .expect("the personal branch is created");
        let parent = |branch| {
            vec![BranchPoint {
                branch,
                revision: revision(1),
            }]
        };

        for (name, stack) in [
            ("", Vec::new()),
            (CLAIMED_NAME, parent(BranchId::default())),
            (CLAIMED_NAME, parent(branch_id(2))),
            (CLAIMED_NAME, parent(branch_id(1))),
        ] {
            let before = name_entries(&repository).await;
            let created = create_on(&repository, branch_id(2), name, stack.clone()).await;
            assert!(
                created
                    .as_ref()
                    .is_err_and(|err| err.is_invalid_arguments()),
                "{name:?} off {stack:?}: got {created:?}"
            );
            assert_eq!(
                name_entries(&repository).await,
                before,
                "{name:?} off {stack:?}"
            );
        }
    }))
    .await;
}

/// A create on an instance given a name that isn't valid, or run on a personal branch, fails with
/// `InvalidArguments`.
#[tokio::test]
async fn an_instance_create_with_an_invalid_name_or_on_a_personal_branch_fails_with_invalid_arguments()
 {
    Box::pin(LORE_CONTEXT.scope(setup_test_execution(), async {
        let (repository, _tempdir) = committed_repository("", &[]).await;

        let invalid_name = create_branch_on_instance(&repository, "", None, "", false).await;
        create_branch_on_instance(&repository, "personal", None, personal_category(), false)
            .await
            .expect("the personal branch is created and becomes current");
        let on_personal =
            create_branch_on_instance(&repository, CLAIMED_NAME, None, "", false).await;

        let created = [
            ("an invalid name", invalid_name),
            ("on a personal branch", on_personal),
        ];
        assert!(
            created.iter().all(|(_, result)| {
                result.as_ref().is_err_and(|err| err.is_invalid_arguments())
            }),
            "{created:?}"
        );
    }))
    .await;
}

/// A create on an instance given a zero id fails with `InvalidArguments`: in a dry run too, and
/// over a branch an older version made with id zero, whose metadata it leaves as it is.
#[tokio::test]
async fn an_instance_create_with_a_zero_id_fails_with_invalid_arguments() {
    Box::pin(LORE_CONTEXT.scope(setup_test_execution(), async {
        let (repository, _tempdir) = committed_repository("", &[]).await;
        let zero = BranchId::default();

        let plain =
            create_branch_on_instance(&repository, CLAIMED_NAME, Some(zero), "", false).await;
        let dry_run = Box::pin(LORE_CONTEXT.scope(
            test_execution_with(LoreGlobalArgs {
                dry_run: 1,
                ..Default::default()
            }),
            create_branch_on_instance(&repository, CLAIMED_NAME, Some(zero), "", false),
        ))
        .await;
        let (restorable, _restorable_dir) = committed_repository("", &[]).await;
        let mut metadata = lore_revision::metadata::Metadata::new();
        metadata_populate(
            &mut metadata,
            zero,
            CLAIMED_NAME,
            default_category(),
            "creator",
            1,
            Vec::new(),
        )
        .expect("populating the metadata");
        let metadata = metadata
            .serialize(restorable.clone())
            .await
            .expect("storing the metadata");
        mutable_store_metadata(restorable.clone(), zero, metadata)
            .await
            .expect("storing the metadata hash");
        mutable_try_store(
            restorable.clone(),
            LATEST,
            zero,
            Hash::default(),
            revision(1),
        )
        .await
        .expect("storing the latest revision");
        let over_branch =
            create_branch_on_instance(&restorable, CLAIMED_NAME, Some(zero), "", false).await;

        let created = [
            ("a zero id", plain),
            ("a zero id in a dry run", dry_run),
            ("a zero id over a branch", over_branch),
        ];
        let kept = metadata_hash(restorable.clone(), zero).await.ok() == Some(metadata);
        assert!(
            kept && created.iter().all(|(_, result)| {
                result.as_ref().is_err_and(|err| err.is_invalid_arguments())
            }),
            "the branch with id zero keeps its metadata: {kept}, {created:?}"
        );
    }))
    .await;
}

/// A create of a name with no mapping, whose derived id has a latest revision and no metadata,
/// claims the name from the mapping its lookup caches for the derived id.
#[tokio::test]
async fn create_over_a_derived_id_with_a_latest_and_no_metadata_claims_the_name() {
    Box::pin(with_execution(async {
        let repository = null_repository().await;
        store_derived_latest(&repository, CLAIMED_NAME, revision(1)).await;

        create_root(&repository, branch_id(2), CLAIMED_NAME)
            .await
            .expect("a derived id with no metadata leaves the name unclaimed");

        assert_eq!(mapped(&repository, CLAIMED_NAME).await, Some(branch_id(2)));
    }))
    .await;
}

/// A create stores the branch's metadata before it claims the name.
#[tokio::test]
async fn a_mapping_is_never_written_before_its_metadata() {
    Box::pin(with_execution(async {
        let (calls, hook) = recording_hook();
        let repository = hooked_repository(hook).await;

        create_root(&repository, branch_id(1), CLAIMED_NAME)
            .await
            .expect("an unclaimed name is created");

        assert_metadata_stored_before_the_claim(&calls);
    }))
    .await;
}

/// A create whose lookup finds no mapping, and whose claim then meets one that names a branch with
/// metadata, as another create can write between the two, fails with `BranchAlreadyExists` and
/// leaves that mapping. The lookup's miss is a read of the mapping that answers not found.
#[tokio::test]
async fn a_create_refuses_a_name_claimed_after_its_lookup() {
    Box::pin(with_execution(async {
        let misses = Arc::new(AtomicUsize::new(0));
        let repository = hooked_repository(missing_loads(KeyType::BranchId, misses.clone())).await;
        create_root(&repository, branch_id(1), CLAIMED_NAME)
            .await
            .expect("an unclaimed name is created");
        misses.store(1, Ordering::SeqCst);

        let created = create_root(&repository, branch_id(2), CLAIMED_NAME).await;

        assert!(
            created
                .as_ref()
                .is_err_and(|err| err.is_branch_already_exists()),
            "got {created:?}"
        );
        assert_eq!(
            misses.load(Ordering::SeqCst),
            0,
            "the lookup read the mapping"
        );
        assert_eq!(mapped(&repository, CLAIMED_NAME).await, Some(branch_id(1)));
    }))
    .await;
}

/// Two creates of one id under two names, the second of which reads the id's metadata as absent
/// before the first stores it, leave the first: the second fails with `BranchAlreadyExists`, the
/// id keeps the first's metadata, and the second's name has no mapping. The second's miss is a
/// read of the metadata that answers not found.
#[tokio::test]
async fn a_create_refuses_an_id_created_after_its_metadata_read() {
    Box::pin(with_execution(async {
        let misses = Arc::new(AtomicUsize::new(0));
        let repository =
            hooked_repository(missing_loads(KeyType::BranchMetadata, misses.clone())).await;
        create_root(&repository, branch_id(2), "first")
            .await
            .expect("an unclaimed name is created");
        let first = metadata_hash(repository.clone(), branch_id(2))
            .await
            .expect("the create stores the id's metadata");
        misses.store(1, Ordering::SeqCst);

        let created = create_root(&repository, branch_id(2), CLAIMED_NAME).await;

        let Err(BranchError::BranchAlreadyExists(exists)) = &created else {
            panic!("got {created:?}");
        };
        assert_eq!(
            exists.branch,
            branch_id(2).to_string(),
            "the error names the id that exists, not the name it was to have"
        );
        assert_eq!(
            misses.load(Ordering::SeqCst),
            0,
            "the create read the id's metadata"
        );
        assert_eq!(
            metadata_hash(repository.clone(), branch_id(2)).await.ok(),
            Some(first)
        );
        assert_eq!(mapped(&repository, CLAIMED_NAME).await, None);
        assert_eq!(mapped(&repository, "first").await, Some(branch_id(2)));
    }))
    .await;
}

/// Creates the branch `id` named `name` at a latest revision, then archives it.
async fn archive_branch(repository: &Arc<RepositoryContext>, id: BranchId, name: &str) {
    create_on(repository, id, name, vec![branch_point(9, 9)])
        .await
        .expect("an unclaimed name is created");
    lore_revision::branch::delete(repository.clone(), id)
        .await
        .expect("the branch is archived");
}

/// A create that renames a branch archived before archives recorded their time, whose name was
/// released and whose metadata holds neither time, restores it: the metadata records an archive
/// time first, then the restore time, and the new name maps to the branch.
#[tokio::test]
async fn a_restore_of_a_branch_archived_without_a_time_records_both_times() {
    Box::pin(with_execution(async {
        let repository = null_repository().await;
        create_on(
            &repository,
            branch_id(2),
            "archived",
            vec![branch_point(9, 9)],
        )
        .await
        .expect("an unclaimed name is created");
        release_name(repository.clone(), "archived", branch_id(2))
            .await
            .expect("the branch releases its name");

        create_root(&repository, branch_id(2), CLAIMED_NAME)
            .await
            .expect("the archived branch is restored");

        let metadata = lore_revision::branch::metadata(repository.clone(), branch_id(2))
            .await
            .expect("the branch has metadata");
        assert!(metadata.get_u64(ARCHIVED).is_ok(), "an archive time");
        assert!(metadata.get_u64(RESTORED).is_ok(), "a restore time");
        assert_eq!(mapped(&repository, CLAIMED_NAME).await, Some(branch_id(2)));
    }))
    .await;
}

/// The time the metadata of branch `id` holds as its last restore.
async fn restored_at(repository: &Arc<RepositoryContext>, id: BranchId) -> u64 {
    lore_revision::branch::metadata(repository.clone(), id)
        .await
        .expect("the branch has metadata")
        .get_u64(RESTORED)
        .expect("the metadata holds a restore time")
}

/// A metadata set of any key no metadata write may add, or a clear of one by name, fails with
/// `InvalidArguments` before it reads anything.
#[tokio::test]
async fn a_metadata_write_refuses_the_never_added_keys() {
    Box::pin(with_execution(async {
        let repository = null_repository().await;
        for &key in lore_revision::metadata::branch::NEVER_ADDED_KEYS {
            let set = lore_revision::metadata::branch::set_boxed(
                repository.clone(),
                branch_id(1),
                &[key.as_bytes()],
                &[b"1"],
                &[lore_revision::metadata::MetadataType::String],
            )
            .await;
            assert!(
                matches!(
                    set,
                    Err(lore_revision::metadata::branch::BranchMetadataError::InvalidArguments(_))
                ),
                "{key}: got {set:?}"
            );
            let clear = lore_revision::metadata::branch::clear_boxed(
                repository.clone(),
                branch_id(1),
                &[key],
            )
            .await;
            assert!(
                matches!(
                    clear,
                    Err(lore_revision::metadata::branch::BranchMetadataError::InvalidArguments(_))
                ),
                "{key}: got {clear:?}"
            );
        }
    }))
    .await;
}

/// A create of an archived branch under its name records the time of the restore in the branch's
/// metadata, in milliseconds since the Unix epoch, and a restore after a later archive records a
/// time no earlier: the archive removes the first time, so two restores in one millisecond record
/// the same time.
#[tokio::test]
async fn a_restore_records_its_time_in_the_branch_metadata() {
    Box::pin(with_execution(async {
        let repository = null_repository().await;
        archive_branch(&repository, branch_id(2), CLAIMED_NAME).await;
        let before = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("the clock is past the epoch")
            .as_millis() as u64;

        create_root(&repository, branch_id(2), CLAIMED_NAME)
            .await
            .expect("an archived branch is restored");
        let first = restored_at(&repository, branch_id(2)).await;
        lore_revision::branch::delete(repository.clone(), branch_id(2))
            .await
            .expect("the branch is archived again");
        create_root(&repository, branch_id(2), CLAIMED_NAME)
            .await
            .expect("an archived branch is restored again");

        assert!(first >= before, "restored at {first}, before {before}");
        let second = restored_at(&repository, branch_id(2)).await;
        assert!(
            second >= first,
            "restored again at {second}, first at {first}"
        );
    }))
    .await;
}

/// An archive records its time in the branch's metadata and removes the restore time, a restore
/// keeps the archive time, and a later archive records a later time.
#[tokio::test]
async fn an_archive_records_its_time_and_a_restore_keeps_it() {
    Box::pin(with_execution(async {
        let repository = null_repository().await;
        create_on(
            &repository,
            branch_id(2),
            CLAIMED_NAME,
            vec![branch_point(9, 9)],
        )
        .await
        .expect("an unclaimed name is created");
        let read = async |repository: &Arc<RepositoryContext>| {
            let metadata = lore_revision::branch::metadata(repository.clone(), branch_id(2))
                .await
                .expect("the branch has metadata");
            (
                metadata.get_u64(ARCHIVED).ok(),
                metadata.get_u64(RESTORED).ok(),
            )
        };

        lore_revision::branch::delete(repository.clone(), branch_id(2))
            .await
            .expect("the branch is archived");
        let (Some(archived), None) = read(&repository).await else {
            panic!("got {:?}", read(&repository).await);
        };
        create_root(&repository, branch_id(2), CLAIMED_NAME)
            .await
            .expect("an archived branch is restored");
        let (kept, restored) = read(&repository).await;
        lore_revision::branch::delete(repository.clone(), branch_id(2))
            .await
            .expect("the branch is archived again");

        assert_eq!(kept, Some(archived));
        assert!(restored.is_some());
        let (rearchived, unrestored) = read(&repository).await;
        assert!(
            rearchived.is_some_and(|time| time > archived),
            "got {rearchived:?} after {archived}"
        );
        assert_eq!(unrestored, None);
    }))
    .await;
}

/// A create that renames an archived branch without a latest revision, as one made from an empty
/// default branch is, fails with `BranchAlreadyExists` naming the branch and writes nothing: the
/// branch keeps its metadata, and the name stays unclaimed. A create under the old name restores
/// it.
#[tokio::test]
async fn a_rename_of_an_archived_branch_without_a_latest_revision_fails() {
    Box::pin(with_execution(async {
        let repository = null_repository().await;
        create_root(&repository, branch_id(2), "archived")
            .await
            .expect("an unclaimed name is created");
        release_name(repository.clone(), "archived", branch_id(2))
            .await
            .expect("the branch releases its name");
        let archived = metadata_hash(repository.clone(), branch_id(2))
            .await
            .expect("an archived branch keeps its metadata");

        let renamed = create_root(&repository, branch_id(2), CLAIMED_NAME).await;

        let Err(BranchError::BranchAlreadyExists(exists)) = &renamed else {
            panic!("got {renamed:?}");
        };
        assert_eq!(exists.branch, branch_id(2).to_string());
        assert_eq!(
            metadata_hash(repository.clone(), branch_id(2)).await.ok(),
            Some(archived)
        );
        assert_eq!(mapped(&repository, CLAIMED_NAME).await, None);
        create_root(&repository, branch_id(2), "archived")
            .await
            .expect("a create under the old name restores the branch");
        assert_eq!(mapped(&repository, "archived").await, Some(branch_id(2)));
    }))
    .await;
}

/// A create that restores an archived branch without a latest revision, which its claim alone
/// restores, fails with `BranchAlreadyExists` naming the branch where it names another scope than
/// the branch's, and writes nothing. One that names the branch's scope restores it.
#[tokio::test]
async fn a_restore_of_a_branch_without_a_latest_revision_into_another_scope_fails() {
    Box::pin(with_execution(async {
        let repository = null_repository().await;
        create_root(&repository, branch_id(2), "archived")
            .await
            .expect("an unclaimed name is created");
        release_name(repository.clone(), "archived", branch_id(2))
            .await
            .expect("the branch releases its name");
        let archived = metadata_hash(repository.clone(), branch_id(2))
            .await
            .expect("an archived branch keeps its metadata");
        let token = in_memory::token();
        let restore = |scope| {
            create_at(
                repository.clone(),
                &token,
                branch_id(2),
                "archived",
                default_category(),
                "creator",
                1,
                Vec::new(),
                CreateScope::Named(Some(scope)),
                false,
                false,
            )
        };

        let moved = restore(lore_revision::scope::ScopeId::from([4; 16])).await;

        let Err(BranchError::BranchAlreadyExists(exists)) = &moved else {
            panic!("got {:?}", moved.as_ref().err());
        };
        assert_eq!(exists.branch, branch_id(2).to_string());
        assert_eq!(
            metadata_hash(repository.clone(), branch_id(2)).await.ok(),
            Some(archived)
        );
        assert_eq!(mapped(&repository, "archived").await, None);
        restore(lore_revision::scope::default_scope_id(repository.id))
            .await
            .expect("a restore that names the branch's scope restores it");
        assert_eq!(mapped(&repository, "archived").await, Some(branch_id(2)));
    }))
    .await;
}

/// A create that inherits its scope as the server gives it ([`CreateScope::InheritedUnpurged`])
/// fails with `NotFound`, and writes nothing, where the scope a restore keeps, or the scope a new
/// branch inherits from an archived branch, is purged, as a purge leaves it. A scope inherited
/// from a live branch isn't checked. The client's local create ([`CreateScope::Inherited`]) doesn't
/// check, so it restores a branch in a scope the instance doesn't hold.
#[tokio::test]
async fn only_a_create_as_the_server_gives_it_refuses_a_purged_scope() {
    Box::pin(with_execution(async {
        let repository = null_repository().await;
        let purged = lore_revision::scope::ScopeId::from([4; 16]);
        let token = in_memory::token();
        let create = |branch, name, scope| {
            create_at(
                repository.clone(),
                &token,
                branch,
                name,
                default_category(),
                "creator",
                1,
                vec![branch_point(9, 9)],
                scope,
                false,
                false,
            )
        };
        let server = |from_live_branch| {
            CreateScope::InheritedUnpurged(InheritedScope {
                scope: purged,
                from_live_branch,
            })
        };
        for (id, name) in [(branch_id(2), "kept"), (branch_id(3), "local")] {
            create(id, name, CreateScope::Named(Some(purged)))
                .await
                .expect("a create in a named scope");
            lore_revision::branch::delete(repository.clone(), id)
                .await
                .expect("the branch is archived");
        }
        let archived = metadata_hash(repository.clone(), branch_id(2)).await.ok();

        let restored = create(branch_id(2), "kept", server(true)).await;
        assert!(
            restored.as_ref().is_err_and(BranchError::is_not_found),
            "{:?}",
            restored.err()
        );
        assert_eq!(
            metadata_hash(repository.clone(), branch_id(2)).await.ok(),
            archived
        );
        assert_eq!(mapped(&repository, "kept").await, None);
        let inherited = create(branch_id(4), "inherited", server(false)).await;
        assert!(
            inherited.as_ref().is_err_and(BranchError::is_not_found),
            "{:?}",
            inherited.err()
        );
        assert!(
            metadata_hash(repository.clone(), branch_id(4))
                .await
                .is_err()
        );

        create(branch_id(5), "from-live", server(true))
            .await
            .expect("a scope inherited from a live branch isn't checked");
        create(branch_id(3), "local", CreateScope::Inherited)
            .await
            .expect("a local restore keeps its scope unchecked");
    }))
    .await;
}

/// A create that inherits its scope as the server gives it ([`CreateScope::InheritedUnpurged`])
/// fails with `NotFound`, and writes nothing, where the scope a restore keeps, or the scope a new
/// branch inherits from an archived branch, is marked by a purge that hasn't removed it, as a purge
/// running or stopped part way leaves it.
#[tokio::test]
async fn a_create_as_the_server_gives_it_refuses_a_scope_being_purged() {
    Box::pin(with_execution(async {
        let repository = null_repository().await;
        let marked = lore_revision::scope::ScopeId::from([4; 16]);
        lore_revision::scope::create(repository.clone(), marked, "release", "creator", 1)
            .await
            .expect("the scope is created")
            .expect("the scope is new");
        let token = in_memory::token();
        let create = |branch, name, scope| {
            create_at(
                repository.clone(),
                &token,
                branch,
                name,
                default_category(),
                "creator",
                1,
                vec![branch_point(9, 9)],
                scope,
                false,
                false,
            )
        };
        let server = CreateScope::InheritedUnpurged(InheritedScope {
            scope: marked,
            from_live_branch: false,
        });
        create(branch_id(2), "kept", CreateScope::Named(Some(marked)))
            .await
            .expect("a create in a named scope");
        lore_revision::branch::delete(repository.clone(), branch_id(2))
            .await
            .expect("the branch is archived");
        lore_revision::scope::archive(repository.clone(), marked)
            .await
            .expect("the scope is archived")
            .expect("the live scope is archived");
        lore_revision::scope::mark_purging(repository.clone(), marked)
            .await
            .expect("the mark reads the scope")
            .expect("the archived scope is marked");
        let archived = metadata_hash(repository.clone(), branch_id(2)).await.ok();

        let restored = create(branch_id(2), "kept", server).await;
        assert!(
            restored.as_ref().is_err_and(BranchError::is_not_found),
            "{:?}",
            restored.err()
        );
        assert_eq!(
            metadata_hash(repository.clone(), branch_id(2)).await.ok(),
            archived
        );
        assert_eq!(mapped(&repository, "kept").await, None);
        let inherited = create(branch_id(4), "inherited", server).await;
        assert!(
            inherited.as_ref().is_err_and(BranchError::is_not_found),
            "{:?}",
            inherited.err()
        );
        assert!(
            metadata_hash(repository.clone(), branch_id(4))
                .await
                .is_err()
        );
    }))
    .await;
}

/// A create of an archived branch under its name, whose mapping names a branch with no metadata,
/// claims the name from that mapping.
#[tokio::test]
async fn a_restore_claims_the_name_from_a_stale_mapping() {
    Box::pin(with_execution(async {
        let repository = null_repository().await;
        archive_branch(&repository, branch_id(2), CLAIMED_NAME).await;
        claim_name(
            repository.clone(),
            CLAIMED_NAME,
            BranchId::default(),
            branch_id(3),
        )
        .await
        .expect("an archived name is claimed");

        create_root(&repository, branch_id(2), CLAIMED_NAME)
            .await
            .expect("a mapping to a branch with no metadata leaves the name unclaimed");

        assert_eq!(mapped(&repository, CLAIMED_NAME).await, Some(branch_id(2)));
    }))
    .await;
}

/// A create of an archived branch under its name, whose lookup finds no mapping and whose claim
/// then meets one that names a live branch, as another create can write between the two, fails
/// with `BranchAlreadyExists` and leaves that mapping. The lookup's miss is a read of the mapping
/// that answers not found.
#[tokio::test]
async fn a_restore_fails_when_the_name_is_claimed_after_its_lookup() {
    Box::pin(with_execution(async {
        let misses = Arc::new(AtomicUsize::new(0));
        let repository = hooked_repository(missing_loads(KeyType::BranchId, misses.clone())).await;
        archive_branch(&repository, branch_id(2), CLAIMED_NAME).await;
        create_root(&repository, branch_id(1), CLAIMED_NAME)
            .await
            .expect("an archived name is claimed");
        misses.store(1, Ordering::SeqCst);

        let restored = create_root(&repository, branch_id(2), CLAIMED_NAME).await;

        assert!(
            restored
                .as_ref()
                .is_err_and(|err| err.is_branch_already_exists()),
            "got {restored:?}"
        );
        assert_eq!(
            misses.load(Ordering::SeqCst),
            0,
            "the lookup read the mapping"
        );
        assert_eq!(mapped(&repository, CLAIMED_NAME).await, Some(branch_id(1)));
    }))
    .await;
}

/// A create that restores an archived branch under another name, and loses the claim of that name
/// to a branch that claimed it after the create's lookup, sets the archived branch's metadata back
/// to the value it read.
#[tokio::test]
async fn a_restore_that_loses_its_claim_sets_its_metadata_back() {
    Box::pin(with_execution(async {
        let misses = Arc::new(AtomicUsize::new(0));
        let repository = hooked_repository(missing_loads(KeyType::BranchId, misses.clone())).await;
        archive_branch(&repository, branch_id(2), "archived").await;
        create_root(&repository, branch_id(1), CLAIMED_NAME)
            .await
            .expect("an unclaimed name is created");
        let archived = metadata_hash(repository.clone(), branch_id(2))
            .await
            .expect("an archived branch keeps its metadata");
        misses.store(1, Ordering::SeqCst);

        let restored = create_root(&repository, branch_id(2), CLAIMED_NAME).await;

        assert!(
            restored
                .as_ref()
                .is_err_and(|err| err.is_branch_already_exists()),
            "got {restored:?}"
        );
        assert_eq!(
            misses.load(Ordering::SeqCst),
            0,
            "the lookup read the mapping"
        );
        assert_eq!(
            metadata_hash(repository.clone(), branch_id(2)).await.ok(),
            Some(archived)
        );
        assert_eq!(mapped(&repository, CLAIMED_NAME).await, Some(branch_id(1)));
    }))
    .await;
}

/// A create that restores an archived branch under another name, and whose claim of that name
/// lands in the store before the claim fails, fails with the store's error and leaves the restore
/// recorded: the name maps to the branch, and its metadata names the old name, says it is archived
/// and records the restore. The next create of the branch settles it and restores the branch.
#[tokio::test]
async fn a_restore_whose_claim_lands_before_it_fails_is_settled_by_the_next_restore() {
    Box::pin(with_execution(async {
        let losing = Arc::new(AtomicBool::new(false));
        let lose = losing.clone();
        let repository = answering_repository(
            |_call, _key, _key_type| Ok(()),
            answered(move |_inner, _partition, call, _key, key_type| {
                let lost = lose.load(Ordering::SeqCst)
                    && call == StoreCall::CompareAndSwap
                    && key_type == KeyType::BranchId;
                std::future::ready(if lost {
                    Err(StoreError::from(Disconnected))
                } else {
                    Ok(())
                })
            }),
        )
        .await;
        archive_branch(&repository, branch_id(2), "archived").await;
        losing.store(true, Ordering::SeqCst);

        let restored = create_root(&repository, branch_id(2), CLAIMED_NAME).await;

        assert!(
            restored.as_ref().is_err_and(|err| err.is_disconnected()),
            "got {restored:?}"
        );
        assert_eq!(mapped(&repository, CLAIMED_NAME).await, Some(branch_id(2)));
        let metadata = lore_revision::branch::metadata(repository.clone(), branch_id(2))
            .await
            .expect("the archived branch keeps its metadata");
        assert_eq!(
            lore_revision::branch::name(&metadata).ok(),
            Some("archived")
        );
        assert!(
            metadata.get_u64(ARCHIVED).is_ok() && metadata.get_u64(RESTORED).is_err(),
            "the metadata says the branch is archived"
        );
        assert_eq!(metadata.get_string(RESTORING).ok(), Some(CLAIMED_NAME));

        losing.store(false, Ordering::SeqCst);
        create_root(&repository, branch_id(2), CLAIMED_NAME)
            .await
            .expect("the next restore settles the first and restores the branch");
        let metadata = lore_revision::branch::metadata(repository.clone(), branch_id(2))
            .await
            .expect("the restored branch has metadata");
        assert_eq!(
            lore_revision::branch::name(&metadata).ok(),
            Some(CLAIMED_NAME)
        );
        assert!(metadata.get_u64(RESTORED).is_ok(), "the branch is restored");
        assert!(
            metadata.get_string(RESTORING).is_err(),
            "no restore is recorded"
        );
        assert_eq!(mapped(&repository, CLAIMED_NAME).await, Some(branch_id(2)));
    }))
    .await;
}

/// A repository whose mutable store answers the `failing`th compare-and-swap of a branch metadata
/// key after `armed` is set with `Disconnected`, once the swap has landed.
async fn failing_metadata_swap(armed: Arc<AtomicBool>, failing: usize) -> Arc<RepositoryContext> {
    let seen = Arc::new(AtomicUsize::new(0));
    answering_repository(
        |_call, _key, _key_type| Ok(()),
        answered(move |_inner, _partition, call, _key, key_type| {
            let fails = armed.load(Ordering::SeqCst)
                && call == StoreCall::CompareAndSwap
                && key_type == KeyType::BranchMetadata
                && seen.fetch_add(1, Ordering::SeqCst) + 1 == failing;
            std::future::ready(if fails {
                Err(StoreError::from(Disconnected))
            } else {
                Ok(())
            })
        }),
    )
    .await
}

/// A restore whose first metadata swap, which records it, lands and then fails, fails with the
/// store's error and claims nothing. The next create of the branch settles it and restores the
/// branch. An archive of the branch settles it too, and fails with `BranchNotFound`, as the branch
/// stays archived.
#[tokio::test]
async fn a_restore_whose_record_lands_before_it_fails_is_settled_later() {
    Box::pin(with_execution(async {
        for settle_by_archive in [false, true] {
            let armed = Arc::new(AtomicBool::new(false));
            let repository = failing_metadata_swap(armed.clone(), 1).await;
            archive_branch(&repository, branch_id(2), "archived").await;
            armed.store(true, Ordering::SeqCst);

            let restored = create_root(&repository, branch_id(2), CLAIMED_NAME).await;

            assert!(
                restored.as_ref().is_err_and(|err| err.is_disconnected()),
                "got {restored:?}"
            );
            assert_eq!(mapped(&repository, CLAIMED_NAME).await, None);
            let settled = if settle_by_archive {
                lore_revision::branch::delete(repository.clone(), branch_id(2))
                    .await
                    .map(|_archived| ())
            } else {
                create_root(&repository, branch_id(2), CLAIMED_NAME)
                    .await
                    .map(|_| ())
            };
            if settle_by_archive {
                assert!(
                    settled.as_ref().is_err_and(|err| err.is_branch_not_found()),
                    "got {settled:?}"
                );
            } else {
                assert!(settled.is_ok(), "got {settled:?}");
            }
            let metadata = lore_revision::branch::metadata(repository.clone(), branch_id(2))
                .await
                .expect("the branch has metadata");
            assert!(
                metadata.get_string(RESTORING).is_err(),
                "no restore is recorded"
            );
            assert_eq!(
                mapped(&repository, CLAIMED_NAME).await,
                (!settle_by_archive).then(|| branch_id(2))
            );
        }
    }))
    .await;
}

/// A restore whose final swap lands and then fails reads the metadata again, finds the swap's value
/// there, and succeeds: the branch is restored under its name.
#[tokio::test]
async fn a_restore_whose_final_swap_lands_before_it_fails_succeeds() {
    Box::pin(with_execution(async {
        let armed = Arc::new(AtomicBool::new(false));
        let repository = failing_metadata_swap(armed.clone(), 2).await;
        archive_branch(&repository, branch_id(2), "archived").await;
        armed.store(true, Ordering::SeqCst);

        create_root(&repository, branch_id(2), CLAIMED_NAME)
            .await
            .expect("a final swap found in the store succeeds");

        assert_eq!(mapped(&repository, CLAIMED_NAME).await, Some(branch_id(2)));
        let metadata = lore_revision::branch::metadata(repository.clone(), branch_id(2))
            .await
            .expect("the restored branch has metadata");
        assert_eq!(
            lore_revision::branch::name(&metadata).ok(),
            Some(CLAIMED_NAME)
        );
        assert!(metadata.get_u64(RESTORED).is_ok(), "the branch is restored");
    }))
    .await;
}

/// A branch archived by this version whose name maps to it again, as an older version's restore
/// leaves it, reads as live: a create of it fails with `BranchAlreadyExists`, and an archive
/// archives it again and releases the name.
#[tokio::test]
async fn an_archived_branch_whose_name_maps_to_it_again_reads_as_live() {
    Box::pin(with_execution(async {
        let repository = null_repository().await;
        archive_branch(&repository, branch_id(2), CLAIMED_NAME).await;
        claim_name(
            repository.clone(),
            CLAIMED_NAME,
            BranchId::default(),
            branch_id(2),
        )
        .await
        .expect("the name maps to the branch again");

        let restored = create_root(&repository, branch_id(2), CLAIMED_NAME).await;
        assert!(
            restored
                .as_ref()
                .is_err_and(|err| err.is_branch_already_exists()),
            "got {restored:?}"
        );
        lore_revision::branch::delete(repository.clone(), branch_id(2))
            .await
            .expect("the branch is archived again");

        assert_eq!(mapped(&repository, CLAIMED_NAME).await, None);
    }))
    .await;
}

/// An archive of a live branch whose metadata still holds a restore's record, as an older
/// version's restore under another name leaves it, settles the record, then archives the branch:
/// its name maps to nothing afterwards, and no record stays.
#[tokio::test]
async fn an_archive_of_a_live_branch_with_a_stale_restore_record_archives_it() {
    Box::pin(with_execution(async {
        let repository = null_repository().await;
        archive_branch(&repository, branch_id(2), CLAIMED_NAME).await;
        create_root(&repository, branch_id(2), CLAIMED_NAME)
            .await
            .expect("the branch is restored");
        let mut metadata = lore_revision::branch::metadata(repository.clone(), branch_id(2))
            .await
            .expect("the restored branch has metadata");
        metadata
            .set_string(RESTORING, "elsewhere")
            .expect("recording a stale restore");
        let stale = metadata
            .serialize(repository.clone())
            .await
            .expect("storing the metadata");
        mutable_store_metadata(repository.clone(), branch_id(2), stale)
            .await
            .expect("storing the metadata hash");

        lore_revision::branch::delete(repository.clone(), branch_id(2))
            .await
            .expect("the branch is archived");

        assert_eq!(mapped(&repository, CLAIMED_NAME).await, None);
        let metadata = lore_revision::branch::metadata(repository.clone(), branch_id(2))
            .await
            .expect("the archived branch keeps its metadata");
        assert!(metadata.get_string(RESTORING).is_err(), "no record stays");
    }))
    .await;
}

/// A branch restored by this version whose name an older version's archive released, keeping the
/// metadata's restore time, is restored by a create: the metadata says it is live only while its
/// name maps to it.
#[tokio::test]
async fn a_restored_branch_whose_name_an_older_version_released_is_restored() {
    Box::pin(with_execution(async {
        let repository = null_repository().await;
        archive_branch(&repository, branch_id(2), CLAIMED_NAME).await;
        create_root(&repository, branch_id(2), CLAIMED_NAME)
            .await
            .expect("the branch is restored");
        release_name(repository.clone(), CLAIMED_NAME, branch_id(2))
            .await
            .expect("an older version's archive releases the name");

        create_root(&repository, branch_id(2), "renamed")
            .await
            .expect("the branch is restored again");

        assert_eq!(mapped(&repository, "renamed").await, Some(branch_id(2)));
        let metadata = lore_revision::branch::metadata(repository.clone(), branch_id(2))
            .await
            .expect("the restored branch has metadata");
        assert_eq!(lore_revision::branch::name(&metadata).ok(), Some("renamed"));
    }))
    .await;
}

/// A create that renames a branch whose metadata reads as live, as an older version's archive
/// leaves it, asks the remote for the old name once: the lookup that finds the name unmapped also
/// serves as the rename's check of it.
#[tokio::test]
async fn a_rename_of_a_branch_reading_as_live_looks_its_old_name_up_once() {
    Box::pin(with_execution(async {
        let stores = client_stores().await;
        archive_branch(&stores.writer, branch_id(2), CLAIMED_NAME).await;
        create_root(&stores.writer, branch_id(2), CLAIMED_NAME)
            .await
            .expect("the branch is restored");
        release_name(stores.writer.clone(), CLAIMED_NAME, branch_id(2))
            .await
            .expect("an older version's archive releases the name");
        let remote = Arc::new(PagedRemote::new(BranchId::default(), Hash::default()));
        let client = writing_client_on(&stores, Some(remote.clone()));

        create_root(&client, branch_id(2), "renamed")
            .await
            .expect("the branch is restored again");

        let queried = remote.queried_names();
        let old_name_lookups = queried
            .iter()
            .filter(|queried| queried.eq_ignore_ascii_case(CLAIMED_NAME))
            .count();
        assert_eq!(old_name_lookups, 1, "the remote was asked for {queried:?}");
        assert_eq!(mapped(&stores.writer, "renamed").await, Some(branch_id(2)));
    }))
    .await;
}

/// A create of an archived branch whose metadata read fails, other than as not found, fails with
/// that error and writes nothing: the branch keeps its metadata, and the name stays unclaimed.
#[tokio::test]
async fn a_restore_whose_metadata_read_fails_writes_nothing() {
    Box::pin(with_execution(async {
        let failing = Arc::new(AtomicBool::new(false));
        let repository =
            hooked_repository(failing_loads(KeyType::BranchMetadata, failing.clone())).await;
        archive_branch(&repository, branch_id(2), "archived").await;
        let archived = metadata_hash(repository.clone(), branch_id(2))
            .await
            .expect("an archived branch keeps its metadata");
        failing.store(true, Ordering::SeqCst);

        let restored = create_root(&repository, branch_id(2), CLAIMED_NAME).await;

        failing.store(false, Ordering::SeqCst);
        assert!(
            restored.as_ref().is_err_and(|err| err.is_disconnected()),
            "got {restored:?}"
        );
        assert_eq!(
            metadata_hash(repository.clone(), branch_id(2)).await.ok(),
            Some(archived)
        );
        assert_eq!(mapped(&repository, CLAIMED_NAME).await, None);
    }))
    .await;
}

/// A create of a branch whose metadata hash names bytes that are not metadata fails and writes
/// nothing: the hash stays, and the name stays unclaimed.
#[tokio::test]
async fn a_restore_over_unreadable_metadata_writes_nothing() {
    Box::pin(with_execution(async {
        let repository = null_repository().await;
        store_unreadable_metadata(&repository, branch_id(2)).await;
        let unreadable = metadata_hash(repository.clone(), branch_id(2))
            .await
            .expect("the metadata hash is stored");

        let restored = create_root(&repository, branch_id(2), CLAIMED_NAME).await;

        assert!(
            restored.as_ref().is_err_and(|err| err.is_internal()),
            "got {restored:?}"
        );
        assert_eq!(
            metadata_hash(repository.clone(), branch_id(2)).await.ok(),
            Some(unreadable)
        );
        assert_eq!(mapped(&repository, CLAIMED_NAME).await, None);
    }))
    .await;
}

/// A dry-run create of an archived branch under another name answers the branch and writes
/// nothing: the branch keeps its metadata, and the name stays unclaimed.
#[tokio::test]
async fn a_dry_run_restore_writes_nothing() {
    Box::pin(with_execution(async {
        let repository = null_repository().await;
        archive_branch(&repository, branch_id(2), "archived").await;
        let archived = metadata_hash(repository.clone(), branch_id(2))
            .await
            .expect("an archived branch keeps its metadata");

        let restored = create(
            repository.clone(),
            &in_memory::token(),
            branch_id(2),
            CLAIMED_NAME,
            default_category(),
            "creator",
            1,
            Vec::new(),
            true,
            false,
        )
        .await;

        assert_eq!(
            restored.as_ref().ok(),
            Some(&branch_id(2)),
            "got {restored:?}"
        );
        assert_eq!(
            metadata_hash(repository.clone(), branch_id(2)).await.ok(),
            Some(archived)
        );
        assert_eq!(mapped(&repository, CLAIMED_NAME).await, None);
    }))
    .await;
}

/// A create that restores an archived branch under another name, whose old name maps to another
/// branch since, restores it: the new name maps to it, and the old name keeps its mapping.
#[tokio::test]
async fn a_restore_whose_old_name_maps_to_another_branch_succeeds() {
    Box::pin(with_execution(async {
        let repository = null_repository().await;
        archive_branch(&repository, branch_id(2), "archived").await;
        claim_name(
            repository.clone(),
            "archived",
            BranchId::default(),
            branch_id(3),
        )
        .await
        .expect("an archived name is claimed");

        let restored = create_root(&repository, branch_id(2), CLAIMED_NAME).await;

        assert_eq!(
            restored.as_ref().ok(),
            Some(&branch_id(2)),
            "got {restored:?}"
        );
        assert_eq!(mapped(&repository, CLAIMED_NAME).await, Some(branch_id(2)));
        assert_eq!(mapped(&repository, "archived").await, Some(branch_id(3)));
    }))
    .await;
}

/// A create that restores an archived branch under another name, whose lookup of the old name the
/// remote refuses, fails with the refusal and writes nothing.
#[tokio::test]
async fn a_restore_reports_a_refused_lookup_of_its_old_name() {
    Box::pin(with_execution(async {
        let stores = client_stores().await;
        archive_branch(&stores.writer, branch_id(2), "archived").await;
        let archived = metadata_hash(stores.writer.clone(), branch_id(2))
            .await
            .expect("an archived branch keeps its metadata");
        let remote = PagedRemote::new(branch_id(7), Hash::default())
            .refusing(ProtocolError::from(NotAuthorized));
        let client = writing_client_on(&stores, Some(Arc::new(remote)));

        let restored = create_root(&client, branch_id(2), CLAIMED_NAME).await;

        assert!(
            restored.as_ref().is_err_and(|err| err.is_not_authorized()),
            "got {restored:?}"
        );
        assert_eq!(
            metadata_hash(stores.writer.clone(), branch_id(2))
                .await
                .ok(),
            Some(archived)
        );
        assert_eq!(mapped(&stores.writer, CLAIMED_NAME).await, None);
    }))
    .await;
}

/// A create that restores an archived branch under its own name, whose lookup of the name the
/// remote refuses, fails with the refusal and writes nothing.
#[tokio::test]
async fn a_restore_reports_a_refused_lookup_of_its_name() {
    Box::pin(with_execution(async {
        let stores = client_stores().await;
        archive_branch(&stores.writer, branch_id(2), "archived").await;
        let archived = metadata_hash(stores.writer.clone(), branch_id(2))
            .await
            .expect("an archived branch keeps its metadata");
        let remote = PagedRemote::new(branch_id(7), Hash::default())
            .refusing(ProtocolError::from(NotAuthorized));
        let client = writing_client_on(&stores, Some(Arc::new(remote)));

        let restored = create_root(&client, branch_id(2), "archived").await;

        assert!(
            restored.as_ref().is_err_and(|err| err.is_not_authorized()),
            "got {restored:?}"
        );
        assert_eq!(
            metadata_hash(stores.writer.clone(), branch_id(2))
                .await
                .ok(),
            Some(archived)
        );
        assert_eq!(mapped(&stores.writer, "archived").await, None);
    }))
    .await;
}

/// A create whose read of the metadata of the branch the name maps to fails, other than as not
/// found, fails with that error and leaves the mapping, whether the first read of the mapping found
/// it or the read again after the derived id answered the lookup.
#[tokio::test]
async fn a_create_fails_when_the_mapped_branchs_metadata_read_fails() {
    Box::pin(with_execution(async {
        for derived in [false, true] {
            let misses = Arc::new(AtomicUsize::new(0));
            let failing = Arc::new(Mutex::new(Hash::default()));
            let miss = missing_loads(KeyType::BranchId, misses.clone());
            let fail = failing.clone();
            let repository = hooked_repository(move |call, key, key_type| {
                if call == StoreCall::Load && key == *fail.lock().expect("the failing key") {
                    return Err(StoreError::from(Disconnected));
                }
                miss(call, key, key_type)
            })
            .await;
            create_root(&repository, branch_id(1), CLAIMED_NAME)
                .await
                .expect("an unclaimed name is created");
            if derived {
                store_derived_latest(&repository, CLAIMED_NAME, revision(1)).await;
                misses.store(1, Ordering::SeqCst);
            }
            *failing.lock().expect("the failing key") =
                mutable_key(repository.salt(), METADATA, repository.id, branch_id(1)).0;

            let created = create_root(&repository, branch_id(2), CLAIMED_NAME).await;

            assert!(
                created.as_ref().is_err_and(|err| err.is_disconnected()),
                "derived {derived}: got {created:?}"
            );
            assert_eq!(
                misses.load(Ordering::SeqCst),
                0,
                "derived {derived}: the lookup read the mapping"
            );
            assert_eq!(
                mapped(&repository, CLAIMED_NAME).await,
                Some(branch_id(1)),
                "derived {derived}"
            );
        }
    }))
    .await;
}

/// A create reads the name's local mapping once where the name maps to a branch without metadata
/// or to nothing anywhere, and again only after the remote or the derived id answers the lookup,
/// whose cache may have changed the mapping.
#[tokio::test]
async fn a_create_reads_the_name_mapping_again_only_after_a_lookup_answers() {
    Box::pin(with_execution(async {
        let mut reads = Vec::new();
        for shape in ["absent", "stale", "derived", "remote"] {
            let remote = (shape == "remote")
                .then(|| Arc::new(PagedRemote::new(branch_id(7), Hash::default())));
            let (calls, hook) = recording_hook();
            let (client, local) = hooked_client(remote, hook).await;
            match shape {
                "stale" => claim_name(
                    local.clone(),
                    CLAIMED_NAME,
                    BranchId::default(),
                    branch_id(1),
                )
                .await
                .expect("an absent mapping is claimed"),
                "derived" => store_derived_latest(&local, CLAIMED_NAME, revision(1)).await,
                _ => {}
            }
            calls.lock().expect("the recorded calls").clear();

            create_root(&client, branch_id(7), CLAIMED_NAME)
                .await
                .expect("a name without a live branch is created");

            let loads = calls
                .lock()
                .expect("the recorded calls")
                .iter()
                .filter(|&&made| made == (StoreCall::Load, KeyType::BranchId))
                .count();
            reads.push((shape, loads));
        }
        assert_eq!(
            reads,
            [("absent", 1), ("stale", 1), ("derived", 2), ("remote", 2)]
        );
    }))
    .await;
}

/// A create whose read of the name's local mapping fails, other than as not found, fails with that
/// error and claims nothing, whether the first read fails or the read again after the remote
/// answered the lookup.
#[tokio::test]
async fn a_create_fails_when_a_read_of_the_name_mapping_fails() {
    Box::pin(with_execution(async {
        let remote = Arc::new(PagedRemote::new(branch_id(7), Hash::default()));
        for (failing, remote, cached) in [(1, None, None), (2, Some(remote), Some(branch_id(7)))] {
            let armed = Arc::new(AtomicBool::new(true));
            let hook = failing_nth_load(KeyType::BranchId, armed, failing - 1);
            let (client, _) = hooked_client(remote, hook).await;

            let created = create_root(&client, branch_id(7), CLAIMED_NAME).await;

            assert!(
                created.as_ref().is_err_and(|err| err.is_disconnected()),
                "read {failing}: got {created:?}"
            );
            assert_eq!(
                mapped(&client, CLAIMED_NAME).await,
                cached,
                "read {failing}: the mapping the lookup cached"
            );
            assert_no_record(&client, branch_id(7)).await;
        }
    }))
    .await;
}

/// A lookup whose read misses the name's mapping, which another branch claimed after the read,
/// answers the remote's mapping or the derived id and leaves the claim in place.
#[tokio::test]
async fn a_lookup_cache_leaves_a_claim_made_after_its_read() {
    Box::pin(with_execution(async {
        let remote = PagedRemote::new(branch_id(7), Hash::default()).metadata(revision(7));
        for (shape, remote, answer) in [
            ("derived", None, fallback_id(CLAIMED_NAME)),
            ("remote", Some(Arc::new(remote)), branch_id(7)),
        ] {
            let misses = Arc::new(AtomicUsize::new(0));
            let (client, local) =
                hooked_client(remote, missing_loads(KeyType::BranchId, misses.clone())).await;
            create_root(&local, branch_id(1), CLAIMED_NAME)
                .await
                .expect("an unclaimed name is created");
            store_derived_latest(&local, CLAIMED_NAME, revision(1)).await;
            misses.store(1, Ordering::SeqCst);

            let found = load_name_to_id(client.clone(), CLAIMED_NAME).await;

            assert_eq!(found.as_ref().ok(), Some(&answer), "{shape}: got {found:?}");
            assert_eq!(misses.load(Ordering::SeqCst), 0, "{shape}: the lookup read");
            assert_eq!(
                mapped(&client, CLAIMED_NAME).await,
                Some(branch_id(1)),
                "{shape}"
            );
        }
    }))
    .await;
}

/// A lookup whose read of the name's local mapping fails, other than as not found, fails with that
/// error, with a remote that maps the name as without one, and neither asks the remote nor writes a
/// mapping.
#[tokio::test]
async fn a_lookup_fails_when_a_read_of_the_name_mapping_fails() {
    Box::pin(with_execution(async {
        let remote = Arc::new(PagedRemote::new(branch_id(7), Hash::default()));
        for (shape, connected) in [("offline", None), ("remote", Some(remote.clone()))] {
            let failing = Arc::new(AtomicBool::new(true));
            let (client, _) =
                hooked_client(connected, failing_loads(KeyType::BranchId, failing.clone())).await;

            let found = load_name_to_id(client.clone(), CLAIMED_NAME).await;
            let resolved = resolve(client.clone(), CLAIMED_NAME).await;

            assert!(
                found.as_ref().is_err_and(|err| err.is_disconnected()),
                "{shape}: got {found:?}"
            );
            assert!(
                resolved.as_ref().is_err_and(|err| err.is_disconnected()),
                "{shape}: got {resolved:?}"
            );
            failing.store(false, Ordering::SeqCst);
            assert_eq!(mapped(&client, CLAIMED_NAME).await, None, "{shape}");
        }
        assert_eq!(remote.queried_names(), Vec::<String>::new());
    }))
    .await;
}

/// The create of a branch in a linked repository whose read of the name's local mapping fails,
/// other than as not found, fails with that error and creates nothing on the remote, where the
/// name may be taken.
#[tokio::test]
async fn a_linked_branch_create_fails_when_a_read_of_the_name_mapping_fails() {
    Box::pin(with_execution(async {
        let remote = Arc::new(PagedRemote::new(branch_id(7), Hash::default()).deleted());
        let failing = Arc::new(AtomicBool::new(true));
        let (linked, _) = hooked_client(
            Some(remote.clone()),
            failing_loads(KeyType::BranchId, failing),
        )
        .await;
        let connection = linked.remote().await.expect("the remote is connected");

        let created = lore_revision::link::create_branch(
            linked,
            connection,
            branch_id(7),
            CLAIMED_NAME,
            default_category(),
            branch_id(1),
            revision(1),
        )
        .await
        .map(|created| created.revision);

        assert!(
            created.as_ref().is_err_and(|err| err.is_disconnected()),
            "got {created:?}"
        );
        assert_eq!(remote.created_scopes(), []);
    }))
    .await;
}

/// A lookup that finds the name's mapping at the remote stores the remote's metadata of its branch
/// before it claims the name.
#[tokio::test]
async fn a_lookup_stores_the_remote_metadata_before_the_mapping() {
    Box::pin(with_execution(async {
        let (calls, hook) = recording_hook();
        let remote = PagedRemote::new(branch_id(7), Hash::default()).metadata(revision(7));
        let (client, _) = hooked_client(Some(Arc::new(remote)), hook).await;

        let found = load_name_to_id(client.clone(), CLAIMED_NAME).await;

        assert_eq!(found.as_ref().ok(), Some(&branch_id(7)), "got {found:?}");
        assert_metadata_stored_before_the_claim(&calls);
        assert_eq!(mapped(&client, CLAIMED_NAME).await, Some(branch_id(7)));
    }))
    .await;
}

/// A lookup that finds the name's mapping at the remote, and fails to swap the remote's metadata of
/// its branch into the local store, answers the branch and claims no mapping.
#[tokio::test]
async fn a_lookup_whose_metadata_store_fails_claims_no_mapping() {
    Box::pin(with_execution(async {
        let (calls, record) = recording_hook();
        let remote = PagedRemote::new(branch_id(7), Hash::default()).metadata(revision(7));
        let (client, _) = hooked_client(Some(Arc::new(remote)), move |call, key, key_type| {
            record(call, key, key_type)?;
            if call == StoreCall::CompareAndSwap && key_type == KeyType::BranchMetadata {
                return Err(StoreError::from(Disconnected));
            }
            Ok(())
        })
        .await;

        let found = load_name_to_id(client.clone(), CLAIMED_NAME).await;

        assert_eq!(found.as_ref().ok(), Some(&branch_id(7)), "got {found:?}");
        let claims = calls
            .lock()
            .expect("the recorded calls")
            .iter()
            .filter(|&&made| made == (StoreCall::CompareAndSwap, KeyType::BranchId))
            .count();
        assert_eq!(claims, 0, "the lookup claimed the name");
        assert_eq!(mapped(&client, CLAIMED_NAME).await, None);
    }))
    .await;
}

/// A record write stores the latest status it is given.
#[tokio::test]
async fn create_record_records_the_given_latest_status() {
    Box::pin(with_execution(async {
        for (label, status, divergent) in [
            ("divergent", BranchLatestStatus::Divergent, true),
            ("convergent", BranchLatestStatus::Convergent, false),
        ] {
            let repository = null_repository().await;

            write_record(&repository, branch_id(1), status, BranchId::default())
                .await
                .expect("an unclaimed name is written");

            let stored = load_latest_divergent(repository, branch_id(1))
                .await
                .expect("the latest status reads");
            assert_eq!(stored, divergent, "{label}");
        }
    }))
    .await;
}

/// The kind of each event a [`recording_execution`] sent, in order.
type SentEvents = Arc<Mutex<Vec<std::mem::Discriminant<LoreEvent>>>>;

/// A client execution context on `globals` that records the kind of each event it sends, other
/// than `End` and `Log`, and the list it records them in. The list is complete once the context's
/// dispatcher is drained.
fn recording_execution(globals: LoreGlobalArgs) -> (SentEvents, Arc<ExecutionContext>) {
    let events = SentEvents::default();
    let sink = events.clone();
    let callback: LoreEventCallback = Some(Box::new(move |event: &LoreEvent| {
        if !matches!(event, LoreEvent::End(_) | LoreEvent::Log(_)) {
            sink.lock()
                .expect("the sent events")
                .push(std::mem::discriminant(event));
        }
    }));
    let execution = Arc::new(ExecutionContext::new_client(
        globals,
        EventDispatcher::new(callback),
    ));
    (events, execution)
}

/// How many of `events` are `BranchArchive` events.
fn archive_events(events: &SentEvents) -> usize {
    let archive = std::mem::discriminant(&LoreEvent::BranchArchive(LoreBranchArchiveEventData {
        name: String::new().into(),
        local: 0,
        remote: 0,
    }));
    events
        .lock()
        .expect("the sent events")
        .iter()
        .filter(|&&sent| sent == archive)
        .count()
}

/// A record write sends no event.
#[tokio::test]
async fn create_record_sends_no_event() {
    let (events, execution) = recording_execution(LoreGlobalArgs::default());

    Box::pin(LORE_CONTEXT.scope(execution.clone(), async {
        let repository = null_repository().await;
        write_record(
            &repository,
            branch_id(1),
            BranchLatestStatus::Divergent,
            BranchId::default(),
        )
        .await
        .expect("an unclaimed name is written");
    }))
    .await;
    execution.dispatcher.drain().await;

    let events = events.lock().expect("the sent events");
    assert!(events.is_empty(), "got {events:?}");
}

/// A delete whose read finds the name mapped to the branch, and whose release then meets a mapping
/// another writer changed, fails `BranchNotFound` and leaves that mapping: one moved to another
/// branch, or one a concurrent delete of the branch released.
#[tokio::test]
async fn a_delete_fails_when_the_mapping_changed_after_its_read() {
    Box::pin(with_execution(async {
        for (changed, held) in [
            ("released", None),
            ("moved to another branch", Some(branch_id(3))),
        ] {
            let armed = Arc::new(AtomicBool::new(false));
            let arm = armed.clone();
            let repository = answering_repository(
                |_call, _key, _key_type| Ok(()),
                answered(
                    move |inner: Arc<dyn MutableStore>, partition, call, key, key_type| {
                        let change = call == StoreCall::Load
                            && key_type == KeyType::BranchId
                            && armed.swap(false, Ordering::SeqCst);
                        async move {
                            if change {
                                let value = held.map_or_default(Hash::from_context);
                                inner.store(partition, key, value, key_type).await
                            } else {
                                Ok(())
                            }
                        }
                    },
                ),
            )
            .await;
            create_on(
                &repository,
                branch_id(2),
                CLAIMED_NAME,
                vec![branch_point(1, 1)],
            )
            .await
            .expect("an unclaimed name is created");
            arm.store(true, Ordering::SeqCst);

            let deleted = delete(repository.clone(), branch_id(2)).await;

            assert!(
                deleted.as_ref().is_err_and(|err| err.is_branch_not_found()),
                "{changed}: got {deleted:?}"
            );
            assert!(
                !arm.load(Ordering::SeqCst),
                "{changed}: the delete read the mapping"
            );
            assert_eq!(mapped(&repository, CLAIMED_NAME).await, held, "{changed}");
        }
    }))
    .await;
}

/// An archive or a delete of a live branch whose read of the name's mapping fails, other than as not
/// found, fails with that error, not as archived already or as a missing branch, and the branch
/// stays live.
#[tokio::test]
async fn an_archive_fails_when_a_read_of_the_name_mapping_fails() {
    Box::pin(with_execution(async {
        let failing = Arc::new(AtomicBool::new(false));
        let repository = hooked_repository(failing_loads(KeyType::BranchId, failing.clone())).await;
        create_on(
            &repository,
            branch_id(2),
            CLAIMED_NAME,
            vec![branch_point(1, 1)],
        )
        .await
        .expect("an unclaimed name is created");
        failing.store(true, Ordering::SeqCst);

        let archived = archive_local(repository.clone(), branch_id(2)).await;
        let deleted = delete(repository.clone(), branch_id(2)).await;

        assert!(
            archived.as_ref().is_err_and(|err| err.is_disconnected()),
            "got {archived:?}"
        );
        assert!(
            deleted.as_ref().is_err_and(|err| err.is_disconnected()),
            "got {deleted:?}"
        );
        failing.store(false, Ordering::SeqCst);
        assert_eq!(
            mapped(&repository, CLAIMED_NAME).await,
            Some(branch_id(2)),
            "the name still maps to the branch"
        );
        let metadata = lore_revision::branch::metadata(repository, branch_id(2))
            .await
            .expect("the branch keeps its metadata");
        assert!(
            metadata.get_u64(ARCHIVED).is_err(),
            "the metadata records no archive"
        );
    }))
    .await;
}

/// An archive or a delete of a live branch that fails to read the branch's metadata fails with that
/// read's error, not as a missing branch: where the metadata key fails to read, where the store
/// lacks the metadata the key names, and where that isn't metadata. A branch without a metadata key
/// is missing.
#[tokio::test]
async fn an_archive_fails_when_a_read_of_the_branchs_metadata_fails() {
    Box::pin(with_execution(async {
        let failing = Arc::new(AtomicBool::new(false));
        let repository =
            hooked_repository(failing_loads(KeyType::BranchMetadata, failing.clone())).await;
        for id in [2, 3, 4] {
            create_on(
                &repository,
                branch_id(id),
                &format!("branch-{id}"),
                vec![branch_point(1, 1)],
            )
            .await
            .expect("an unclaimed name is created");
        }
        mutable_store_metadata(repository.clone(), branch_id(3), revision(0x5A))
            .await
            .expect("storing the hash of metadata the store lacks");
        store_unreadable_metadata(&repository, branch_id(4)).await;

        for (id, expected) in [
            (2, Disconnected::FFI_CODE),
            (3, AddressNotFound::FFI_CODE),
            (4, Internal::FFI_CODE),
            (5, BranchNotFound::FFI_CODE),
        ] {
            failing.store(id == 2, Ordering::SeqCst);
            let archived = archive_local(repository.clone(), branch_id(id)).await;
            let deleted = delete(repository.clone(), branch_id(id)).await;
            failing.store(false, Ordering::SeqCst);

            assert_eq!(
                archived.err().map(|err| err.ffi_code()),
                Some(expected),
                "{id}"
            );
            assert_eq!(
                deleted.err().map(|err| err.ffi_code()),
                Some(expected),
                "{id}"
            );
        }
        assert_eq!(mapped(&repository, "branch-2").await, Some(branch_id(2)));
    }))
    .await;
}

/// An archive or a delete of a branch whose metadata says it is archived while its name still maps to
/// it, as an archive that stopped before its release leaves it, fails with the error of a failed
/// read of the mapping, not as archived already or as a missing branch.
#[tokio::test]
async fn an_archive_of_a_branch_still_mapped_fails_when_a_read_of_the_name_mapping_fails() {
    Box::pin(with_execution(async {
        let failing = Arc::new(AtomicBool::new(false));
        let repository = hooked_repository(failing_loads(KeyType::BranchId, failing.clone())).await;
        archive_branch(&repository, branch_id(2), CLAIMED_NAME).await;
        claim_name(
            repository.clone(),
            CLAIMED_NAME,
            BranchId::default(),
            branch_id(2),
        )
        .await
        .expect("an unclaimed name is claimed");
        failing.store(true, Ordering::SeqCst);

        let archived = archive_local(repository.clone(), branch_id(2)).await;
        let deleted = delete(repository.clone(), branch_id(2)).await;

        failing.store(false, Ordering::SeqCst);
        assert!(
            archived.as_ref().is_err_and(|err| err.is_disconnected()),
            "got {archived:?}"
        );
        assert!(
            deleted.as_ref().is_err_and(|err| err.is_disconnected()),
            "got {deleted:?}"
        );
        assert_eq!(mapped(&repository, CLAIMED_NAME).await, Some(branch_id(2)));
    }))
    .await;
}

/// An archive that has a stopped restore to settle, and whose read of the mapping of the branch's
/// own name fails, fails with that error before it settles, as its dry run does: the restore stays
/// recorded and its name claimed. A dry run whose read succeeds leaves them too, and answers that it
/// would archive the branch. The next archive settles the restore and answers that it archived the
/// branch.
#[tokio::test]
async fn an_archive_that_cannot_read_the_name_mapping_leaves_a_stopped_restore() {
    Box::pin(with_execution(async {
        let failing = Arc::new(AtomicBool::new(false));
        let repository = hooked_repository(failing_loads(KeyType::BranchId, failing.clone())).await;
        let raced = branch_id(RACED);
        Start::Stopped.prepare(&repository).await;
        let stopped = metadata_hash(repository.clone(), raced)
            .await
            .expect("the stopped restore recorded itself");
        let execution = |dry_run| {
            test_execution_with(LoreGlobalArgs {
                dry_run,
                ..Default::default()
            })
        };
        failing.store(true, Ordering::SeqCst);

        for dry_run in [1, 0] {
            let deleted = LORE_CONTEXT
                .scope(execution(dry_run), delete(repository.clone(), raced))
                .await;

            assert!(
                deleted.as_ref().is_err_and(|err| err.is_disconnected()),
                "dry run {dry_run}: got {deleted:?}"
            );
            assert_eq!(
                metadata_hash(repository.clone(), raced).await.ok(),
                Some(stopped),
                "dry run {dry_run}"
            );
        }
        failing.store(false, Ordering::SeqCst);
        let deleted = LORE_CONTEXT
            .scope(execution(1), delete(repository.clone(), raced))
            .await;
        assert_eq!(
            deleted.ok(),
            Some(ArchivedName {
                name: OLD.to_string(),
                local: true
            })
        );
        assert_eq!(
            metadata_hash(repository.clone(), raced).await.ok(),
            Some(stopped)
        );
        assert_eq!(mapped(&repository, BEE).await, Some(raced));
        let archived = archive_local(repository.clone(), raced).await;
        assert_eq!(archived.ok(), Some(Archived::Now));
        assert_eq!(mapped(&repository, BEE).await, None);
    }))
    .await;
}

/// An archive that settles a stopped restore, and whose lookup of the branch's own name fails after
/// the settle, answers that it archived the branch where the name didn't map to it before, or mapped
/// to it only by the restore's claim. Where the name maps to the branch otherwise, which then stays
/// live, the archive fails with the error, and the next one archives the branch.
#[tokio::test]
async fn an_archive_whose_lookup_fails_after_its_settle_still_answers_what_it_archived() {
    Box::pin(with_execution(async {
        let raced = branch_id(RACED);
        for (start, own_name_held) in [
            (Start::Stopped, false),
            (Start::StoppedUnderOld, false),
            (Start::Stopped, true),
        ] {
            let case = format!("{start:?}, own name held: {own_name_held}");
            let armed = Arc::new(AtomicBool::new(false));
            let repository =
                hooked_repository(failing_nth_load(KeyType::BranchId, armed.clone(), 1)).await;
            start.prepare(&repository).await;
            if own_name_held {
                claim_name(repository.clone(), OLD, BranchId::default(), raced)
                    .await
                    .expect("an unclaimed name is claimed");
            }
            armed.store(true, Ordering::SeqCst);

            let first = archive_local(repository.clone(), raced).await;

            if own_name_held {
                assert!(
                    first.as_ref().is_err_and(|err| err.is_disconnected()),
                    "{case}: got {first:?}"
                );
                let next = archive_local(repository.clone(), raced).await;
                assert_eq!(next.ok(), Some(Archived::Now), "{case}");
            } else {
                assert_eq!(first.ok(), Some(Archived::Now), "{case}");
            }
            for name in [BEE, OLD] {
                assert_eq!(mapped(&repository, name).await, None, "{case}: {name}");
            }
        }
    }))
    .await;
}

/// An archive that settled a stopped restore isn't to be retried: the restore's claim can be the last
/// name of the branch, and an archive sent again then answers that the branch is archived already.
/// So a call the store throttles after the settle's swap, in the settle's own release or after it,
/// fails the archive as internal. The check for the default branch, made before the settle, isn't
/// made again.
#[tokio::test]
async fn an_archive_throttled_after_its_settle_is_not_to_be_retried() {
    Box::pin(with_execution(async {
        for (call, key_type, number, own_name_held, archives) in [
            (StoreCall::Load, KeyType::BranchMetadata, 1, false, false),
            (
                StoreCall::CompareAndSwap,
                KeyType::BranchId,
                0,
                false,
                false,
            ),
            (StoreCall::Load, KeyType::BranchMetadata, 2, false, false),
            (StoreCall::Load, KeyType::BranchId, 1, true, false),
            (
                StoreCall::CompareAndSwap,
                KeyType::BranchMetadata,
                1,
                true,
                false,
            ),
            (StoreCall::Load, KeyType::RepositoryMetadata, 1, false, true),
        ] {
            let case = format!("{call:?} {number} of {key_type:?}");
            let armed = Arc::new(AtomicBool::new(false));
            let calls = AtomicUsize::new(0);
            let throttles = armed.clone();
            let repository = hooked_repository(move |made, _key, of| {
                if (made, of) == (call, key_type)
                    && throttles.load(Ordering::SeqCst)
                    && calls.fetch_add(1, Ordering::SeqCst) == number
                {
                    return Err(StoreError::from(SlowDown));
                }
                Ok(())
            })
            .await;
            Start::Stopped.prepare(&repository).await;
            if own_name_held {
                claim_name(
                    repository.clone(),
                    OLD,
                    BranchId::default(),
                    branch_id(RACED),
                )
                .await
                .expect("an unclaimed name is claimed");
            }
            armed.store(true, Ordering::SeqCst);

            let archived = archive_local(repository.clone(), branch_id(RACED)).await;

            if archives {
                assert_eq!(archived.ok(), Some(Archived::Now), "{case}");
            } else {
                assert!(
                    archived.as_ref().is_err_and(BranchError::is_internal),
                    "{case}: got {archived:?}"
                );
            }
        }
    }))
    .await;
}

/// An archive the store throttles before its settle's swap changed nothing, and is to be retried.
#[tokio::test]
async fn an_archive_throttled_before_its_settle_is_to_be_retried() {
    Box::pin(with_execution(async {
        for key_type in [KeyType::BranchMetadata, KeyType::RepositoryMetadata] {
            let armed = Arc::new(AtomicBool::new(false));
            let slow_down = || StoreError::from(SlowDown);
            let first_load = failing_numbered_loads(key_type, armed.clone(), 0..1, slow_down);
            let repository = hooked_repository(first_load).await;
            Start::Stopped.prepare(&repository).await;
            armed.store(true, Ordering::SeqCst);

            let archived = archive_local(repository.clone(), branch_id(RACED)).await;
            let retried = archive_local(repository.clone(), branch_id(RACED)).await;

            assert!(
                archived.as_ref().is_err_and(BranchError::is_slow_down),
                "{key_type:?}: got {archived:?}"
            );
            assert_eq!(retried.ok(), Some(Archived::Now), "{key_type:?}");
        }
    }))
    .await;
}

/// The writes another writer makes after a call of the archive: the call and the type of its key,
/// then each key with its value and type, or with `None` for the value it held before the last one.
type LaterWrites = (StoreCall, KeyType, Vec<(Hash, Option<Hash>, KeyType)>);

/// Archives the raced branch, archived already, over a restore under [`BEE`] that stopped at
/// `stopped`. Once the archive's settle released [`BEE`], where it was claimed, another writer
/// writes the metadata and the claim of the restore `later`, and where it's edited, changes the
/// metadata before the archive swaps it and changes it back after ([`LaterRestore::is_edited`]).
/// The reads of a name mapping that `later` names fail ([`LaterRestore::failing_reads`]). Answers
/// the repository beside the archive's answer.
async fn archive_beside_a_later_restore(
    stopped: BranchStep,
    later: LaterRestore,
) -> (Arc<RepositoryContext>, Result<Archived, BranchError>) {
    let armed = Arc::new(AtomicBool::new(false));
    let later_writes = Arc::new(Mutex::new(VecDeque::<LaterWrites>::new()));
    let pending = later_writes.clone();
    let replaced = Arc::new(Mutex::new(Hash::default()));
    let repository = answering_repository(
        failing_numbered_loads(
            KeyType::BranchId,
            armed.clone(),
            later.failing_reads(),
            move || match later {
                LaterRestore::StoppedCancelled => StoreError::from(Cancelled),
                _ => StoreError::from(Disconnected),
            },
        ),
        answered(
            move |inner: Arc<dyn MutableStore>, partition, call, _key, key_type| {
                let writes = pending
                    .lock()
                    .expect("the later writes")
                    .pop_front_if(|(after, of, _writes)| (*after, *of) == (call, key_type))
                    .map(|(_after, _of, writes)| writes);
                let replaced = replaced.clone();
                async move {
                    for (key, value, key_type) in writes.into_iter().flatten() {
                        let held = inner.clone().load(partition, key, key_type).await;
                        let before = std::mem::replace(
                            &mut *replaced.lock().expect("the replaced value"),
                            held.unwrap_or_default(),
                        );
                        let value = value.unwrap_or(before);
                        inner.clone().store(partition, key, value, key_type).await?;
                    }
                    Ok(())
                }
            },
        ),
    )
    .await;
    let raced = branch_id(RACED);
    Start::Archived.prepare(&repository).await;
    crate::branch_races::stop_at(
        &repository,
        crate::branch_races::create(RACED, BEE),
        stopped,
    )
    .await;
    let (metadata_key, metadata_type) = mutable_key(SALT_LORE, METADATA, repository.id, raced);
    let restored = write_restore_metadata(&repository, later).await;
    let restored = restored.map(|metadata| (metadata_key, Some(metadata), metadata_type));
    let claims = later.claims().iter().map(|name| {
        (
            hash_function_arg(SALT_LORE, ID, name),
            Some(Hash::from_context(raced)),
            KeyType::BranchId,
        )
    });
    let mut writes = VecDeque::from([(
        StoreCall::CompareAndSwap,
        KeyType::BranchId,
        restored.into_iter().chain(claims).collect(),
    )]);
    if later.is_edited() {
        let edit = write_branch_metadata(&repository, raced, OLD, &[("edited", "yes")]).await;
        writes.extend([
            (
                StoreCall::Load,
                KeyType::BranchId,
                vec![(metadata_key, Some(edit), metadata_type)],
            ),
            (
                StoreCall::CompareAndSwap,
                metadata_type,
                vec![(metadata_key, None, metadata_type)],
            ),
        ]);
    }
    *later_writes.lock().expect("the later writes") = writes;
    armed.store(true, Ordering::SeqCst);

    let archived = archive_local(repository.clone(), raced).await;

    assert!(
        later_writes.lock().expect("the later writes").is_empty(),
        "the other writer wrote"
    );
    (repository, archived)
}

/// An archive whose first settle releases a claim, and that then finds a second stopped restore,
/// settles that one too where its read of the branch's own name before it fails, and answers that it
/// archived the branch, unless its lookup of the name then fails as well: nothing tells it that the
/// name maps to nothing.
#[tokio::test]
async fn an_archive_that_settles_two_restores_answers_what_the_first_settle_archived() {
    Box::pin(with_execution(async {
        for (later, answers) in [
            (LaterRestore::Stopped, true),
            (LaterRestore::StoppedUnclaimed, true),
            (LaterRestore::StoppedUnreadable, false),
        ] {
            let (repository, archived) =
                archive_beside_a_later_restore(BranchStep::RestoreNameClaimed, later).await;

            if answers {
                assert_eq!(
                    archived.as_ref().ok(),
                    Some(&Archived::Now),
                    "{later:?}: got {archived:?}"
                );
            } else {
                assert!(
                    archived.as_ref().is_err_and(|err| err.is_disconnected()),
                    "{later:?}: got {archived:?}"
                );
            }
            for name in [BEE, SEA] {
                assert_eq!(mapped(&repository, name).await, None, "{later:?}: {name}");
            }
        }
    }))
    .await;
}

/// An archive whose first settle released nothing, as the restore it settled hadn't claimed its name,
/// and whose read of the branch's own name before the second settle fails, fails with that error and
/// leaves the second stopped restore as it is. The next one settles it and answers that it archived
/// the branch.
#[tokio::test]
async fn an_archive_that_released_nothing_fails_when_its_next_read_of_the_name_fails() {
    Box::pin(with_execution(async {
        let (repository, archived) =
            archive_beside_a_later_restore(BranchStep::RestoreRecorded, LaterRestore::Stopped)
                .await;

        assert!(
            archived.as_ref().is_err_and(|err| err.is_disconnected()),
            "got {archived:?}"
        );
        assert_eq!(mapped(&repository, SEA).await, Some(branch_id(RACED)));
        let next = archive_local(repository.clone(), branch_id(RACED)).await;
        assert_eq!(next.ok(), Some(Archived::Now));
        assert_eq!(mapped(&repository, SEA).await, None);
    }))
    .await;
}

/// An archive cancelled between its settles leaves the second stopped restore as it is, and the next
/// one settles it.
#[tokio::test]
async fn an_archive_cancelled_after_its_first_settle_leaves_the_second_restore() {
    Box::pin(with_execution(async {
        let (repository, archived) = archive_beside_a_later_restore(
            BranchStep::RestoreNameClaimed,
            LaterRestore::StoppedCancelled,
        )
        .await;

        assert!(
            archived.as_ref().is_err_and(|err| err.is_cancelled()),
            "got {archived:?}"
        );
        assert_eq!(mapped(&repository, SEA).await, Some(branch_id(RACED)));
        let next = archive_local(repository.clone(), branch_id(RACED)).await;
        assert_eq!(next.ok(), Some(Archived::Now));
        assert_eq!(mapped(&repository, SEA).await, None);
    }))
    .await;
}

/// An archive whose lookup of the branch's name fails, after its settle released a claim and
/// another restore then claimed the name, fails with that error and leaves the name mapped. So it
/// does where the restore finished, and where an edit of the metadata failed the archive's swap and
/// was undone before the archive read it again, though the metadata is then what the restore, or
/// the archive's own settle, wrote. The next one archives the branch.
#[tokio::test]
async fn an_archive_whose_lookup_fails_after_another_restore_claimed_the_name_fails() {
    Box::pin(with_execution(async {
        for later in [
            LaterRestore::Finished,
            LaterRestore::Edited,
            LaterRestore::LateClaim,
        ] {
            let (repository, archived) =
                archive_beside_a_later_restore(BranchStep::RestoreNameClaimed, later).await;

            assert!(
                archived.as_ref().is_err_and(|err| err.is_disconnected()),
                "{later:?}: got {archived:?}"
            );
            assert_eq!(
                mapped(&repository, OLD).await,
                Some(branch_id(RACED)),
                "{later:?}"
            );
            let next = archive_local(repository.clone(), branch_id(RACED)).await;
            assert_eq!(next.ok(), Some(Archived::Now), "{later:?}");
            assert_eq!(mapped(&repository, OLD).await, None, "{later:?}");
        }
    }))
    .await;
}

/// An archive whose lookup of the branch's name fails, after its settle released a claim, fails with
/// that error where another writer has named the branch otherwise since, and that name still maps to
/// the branch: a restore that finished, whose archive stopped before it released the name, or
/// metadata that also records a stopped restore, which the archive settles. The next archive
/// releases the name.
#[tokio::test]
async fn an_archive_whose_lookup_of_a_later_name_fails_fails() {
    Box::pin(with_execution(async {
        for later in [LaterRestore::ArchiveStopped, LaterRestore::StoppedUnderOld] {
            let (repository, archived) =
                archive_beside_a_later_restore(BranchStep::RestoreNameClaimed, later).await;

            assert!(
                archived.as_ref().is_err_and(|err| err.is_disconnected()),
                "{later:?}: got {archived:?}"
            );
            assert_eq!(
                mapped(&repository, SEA).await,
                Some(branch_id(RACED)),
                "{later:?}"
            );
            let next = archive_local(repository.clone(), branch_id(RACED)).await;
            assert_eq!(next.ok(), Some(Archived::Now), "{later:?}");
            assert_eq!(mapped(&repository, SEA).await, None, "{later:?}");
        }
    }))
    .await;
}

/// An archive that settles a stopped restore, and whose lookup of the branch's name the remote then
/// refuses, or answers as cancelled, fails with that error.
#[tokio::test]
async fn an_archive_whose_lookup_is_refused_after_its_settle_reports_the_refusal() {
    Box::pin(with_execution(async {
        for refusal in [
            ProtocolError::from(NotAuthorized),
            ProtocolError::from(Cancelled),
        ] {
            let stores = client_stores().await;
            // Stores the repository's metadata too, so that the default-branch check asks no remote.
            branch_named_elsewhere(&stores.writer, false).await;
            Start::Stopped.prepare(&stores.writer).await;
            let raced = branch_id(RACED);
            let cancelled = refusal.is_cancelled();
            let remote = PagedRemote::new(raced, revision(1)).refusing(refusal);
            let client = writing_client_on(&stores, Some(Arc::new(remote)));

            let archived = archive_local(client, raced).await;

            assert!(
                archived.as_ref().is_err_and(|err| if cancelled {
                    err.is_cancelled()
                } else {
                    err.is_not_authorized()
                }),
                "cancelled {cancelled}: got {archived:?}"
            );
            assert_eq!(mapped(&stores.writer, BEE).await, None);
        }
    }))
    .await;
}

/// A create that names a live branch by its id under another name, and whose lookup of the branch's
/// own name fails, fails with that error and renames nothing. The create reads the mapping of the
/// name it is given first, and that of the branch's own name second.
#[tokio::test]
async fn a_create_under_another_name_fails_when_a_read_of_the_old_name_fails() {
    Box::pin(with_execution(async {
        let armed = Arc::new(AtomicBool::new(false));
        let repository =
            hooked_repository(failing_nth_load(KeyType::BranchId, armed.clone(), 1)).await;
        create_on(
            &repository,
            branch_id(2),
            CLAIMED_NAME,
            vec![branch_point(1, 1)],
        )
        .await
        .expect("an unclaimed name is created");
        armed.store(true, Ordering::SeqCst);

        let created = create_root(&repository, branch_id(2), "renamed").await;

        armed.store(false, Ordering::SeqCst);
        assert!(
            created.as_ref().is_err_and(|err| err.is_disconnected()),
            "got {created:?}"
        );
        assert_eq!(mapped(&repository, CLAIMED_NAME).await, Some(branch_id(2)));
        assert_eq!(mapped(&repository, "renamed").await, None);
    }))
    .await;
}

/// A delete answers the name it archived and that the local store named the branch, and a delete
/// of a branch archived already fails `BranchNotFound`. Neither sends a `BranchArchive` event.
#[tokio::test]
async fn deleting_an_archived_branch_again_fails_branch_not_found() {
    let (events, execution) = recording_execution(LoreGlobalArgs::default());

    let again = Box::pin(LORE_CONTEXT.scope(execution.clone(), async {
        let repository = null_repository().await;
        create_on(
            &repository,
            branch_id(2),
            CLAIMED_NAME,
            vec![branch_point(1, 1)],
        )
        .await
        .expect("an unclaimed name is created");
        let archived = delete(repository.clone(), branch_id(2))
            .await
            .expect("a live branch is archived");
        assert_eq!(
            archived,
            ArchivedName {
                name: CLAIMED_NAME.to_owned(),
                local: true,
            }
        );
        delete(repository, branch_id(2)).await
    }))
    .await;
    execution.dispatcher.drain().await;

    assert!(
        again.as_ref().is_err_and(|err| err.is_branch_not_found()),
        "got {again:?}"
    );
    assert_eq!(
        archive_events(&events),
        0,
        "a delete sent the archive event"
    );
}

/// An archive releases the name, keeps the branch's latest revision, and keeps its metadata with
/// an archive time added. One whose expected metadata hash isn't the one the key holds fails with
/// `BranchAlreadyExists` and writes nothing.
#[tokio::test]
async fn archive_keeps_metadata_and_latest() {
    Box::pin(with_execution(async {
        let repository = null_repository().await;
        write_record(
            &repository,
            branch_id(1),
            BranchLatestStatus::Divergent,
            BranchId::default(),
        )
        .await
        .expect("an unclaimed name is written");
        let hash = metadata_hash(repository.clone(), branch_id(1))
            .await
            .expect("the record holds metadata");
        let metadata = lore_revision::branch::metadata(repository.clone(), branch_id(1))
            .await
            .expect("the record holds metadata");

        let stale = archive_record(
            repository.clone(),
            branch_id(1),
            CLAIMED_NAME,
            Hash::default(),
            metadata.clone(),
        )
        .await;
        assert!(
            stale
                .as_ref()
                .is_err_and(|err| err.is_branch_already_exists()),
            "got {stale:?}"
        );
        assert_eq!(mapped(&repository, CLAIMED_NAME).await, Some(branch_id(1)));

        archive_record(
            repository.clone(),
            branch_id(1),
            CLAIMED_NAME,
            hash,
            metadata,
        )
        .await
        .expect("the branch holds its name");

        assert_eq!(mapped(&repository, CLAIMED_NAME).await, None);
        let archived = lore_revision::branch::metadata(repository.clone(), branch_id(1))
            .await
            .expect("the archived branch keeps its metadata");
        assert_eq!(
            lore_revision::branch::name(&archived).ok(),
            Some(CLAIMED_NAME)
        );
        assert!(archived.get_u64(ARCHIVED).is_ok(), "an archive time");
        assert_eq!(
            load_latest_local(repository, branch_id(1)).await.ok(),
            Some(revision(1))
        );
    }))
    .await;
}

/// Stores in `writer`'s stores a branch named [`CLAIMED_NAME`] that [`delete`] archives, and
/// whose name the local store doesn't map. With `derived`, the branch's id is the one derived from
/// its name, and the local store holds its metadata and a latest revision. Otherwise only the
/// remote it answers maps the name and holds the branch, and the local store holds only the blob of
/// the branch's metadata. Answers the branch's id and the remote, if any.
async fn branch_named_elsewhere(
    writer: &Arc<RepositoryContext>,
    derived: bool,
) -> (BranchId, Option<Arc<PagedRemote>>) {
    let id = if derived {
        fallback_id(CLAIMED_NAME)
    } else {
        branch_id(7)
    };
    let mut metadata = lore_revision::metadata::Metadata::new();
    metadata_populate(
        &mut metadata,
        id,
        CLAIMED_NAME,
        default_category(),
        "creator",
        1,
        vec![branch_point(1, 1)],
    )
    .expect("populating the branch's metadata");
    let metadata = metadata
        .serialize(writer.clone())
        .await
        .expect("storing the branch's metadata");
    // Without the repository's metadata stored locally, the default-branch check asks the remote's
    // repository service, which a detached connection never answers.
    let repository_metadata = lore_revision::repository::metadata_store(
        writer.clone(),
        lore_revision::repository::RepositoryMetadata::default(),
    )
    .await
    .expect("storing the repository's metadata");
    lore_revision::repository::metadata_store_hash(writer.clone(), repository_metadata)
        .await
        .expect("storing the repository's metadata hash");
    if !derived {
        let remote = PagedRemote::new(id, revision(1)).metadata(metadata);
        return (id, Some(Arc::new(remote)));
    }
    mutable_store_metadata(writer.clone(), id, metadata)
        .await
        .expect("storing the branch's metadata hash");
    store_derived_latest(writer, CLAIMED_NAME, revision(1)).await;
    (id, None)
}

/// A delete of a branch whose name the local store doesn't map, and only the remote's mapping or
/// the id derived from the name names, succeeds and answers the name, and that the archive changes
/// the local store's names only for the derived id. A delete releases the mapping its lookup
/// caches, which leaves no entry for the name, and a dry run writes none. No delete sends a
/// `BranchArchive` event.
#[tokio::test]
async fn a_delete_of_a_name_the_local_store_does_not_map_succeeds() {
    Box::pin(with_execution(async {
        for derived in [true, false] {
            for dry_run in [1, 0] {
                let case = format!("derived {derived}, dry run {dry_run}");
                let stores = client_stores().await;
                let (id, remote) = branch_named_elsewhere(&stores.writer, derived).await;

                let (events, execution) = recording_execution(LoreGlobalArgs {
                    dry_run,
                    ..Default::default()
                });
                let deleted = Box::pin(LORE_CONTEXT.scope(execution.clone(), async {
                    delete(writing_client_on(&stores, remote), id).await
                }))
                .await;
                execution.dispatcher.drain().await;

                assert!(
                    deleted.as_ref().is_ok_and(
                        |archived| archived.name == CLAIMED_NAME && archived.local == derived
                    ),
                    "{case}: got {deleted:?}"
                );
                assert_eq!(
                    archive_events(&events),
                    0,
                    "{case}: a delete sent the archive event"
                );
                assert_eq!(
                    name_entries(&stores.writer).await,
                    Vec::<BranchId>::new(),
                    "{case}: no mapping of the name is left, cached or released"
                );
            }
        }
    }))
    .await;
}

/// A delete of a branch whose id is the one derived from its name, and whose name the remote's
/// mapping names too, answers that the archive changes the local store's names, on a dry run and
/// on a real one: the archive swaps the metadata the local store holds for the derived id.
#[tokio::test]
async fn a_delete_of_a_derived_branch_the_remote_maps_reaches_the_local_store() {
    Box::pin(with_execution(async {
        for dry_run in [1, 0] {
            let stores = client_stores().await;
            let (id, _) = branch_named_elsewhere(&stores.writer, true).await;
            let metadata = mutable_load(stores.writer.clone(), METADATA, id)
                .await
                .expect("loads the metadata key");
            let remote = Arc::new(PagedRemote::new(id, revision(1)).metadata(metadata));

            let (_events, execution) = recording_execution(LoreGlobalArgs {
                dry_run,
                ..Default::default()
            });
            let deleted = Box::pin(LORE_CONTEXT.scope(execution.clone(), async {
                delete(writing_client_on(&stores, Some(remote)), id).await
            }))
            .await;
            execution.dispatcher.drain().await;

            assert!(
                deleted.as_ref().is_ok_and(|archived| archived.local),
                "dry run {dry_run}: got {deleted:?}"
            );
        }
    }))
    .await;
}

/// A delete of a branch archived in the local store and live at the remote, as `lore branch archive
/// --local` leaves it, archives it locally again: the lookup caches the remote's mapping and
/// metadata, the archive reads the metadata again, and it ends archived with no mapping left.
#[tokio::test]
async fn a_delete_of_a_branch_archived_only_locally_archives_it_again() {
    Box::pin(with_execution(async {
        let stores = client_stores().await;
        let (id, remote) = branch_named_elsewhere(&stores.writer, false).await;
        let mut archived = lore_revision::metadata::Metadata::new();
        metadata_populate(
            &mut archived,
            id,
            CLAIMED_NAME,
            default_category(),
            "creator",
            1,
            vec![branch_point(1, 1)],
        )
        .expect("populating the branch's metadata");
        archived
            .set_u64(ARCHIVED, 1)
            .expect("recording the local archive");
        let archived = archived
            .serialize(stores.writer.clone())
            .await
            .expect("storing the branch's metadata");
        mutable_store_metadata(stores.writer.clone(), id, archived)
            .await
            .expect("storing the branch's local metadata hash");

        delete(writing_client_on(&stores, remote), id)
            .await
            .expect("the branch is archived again");

        assert_eq!(name_entries(&stores.writer).await, Vec::<BranchId>::new());
        let metadata = lore_revision::branch::metadata(stores.writer.clone(), id)
            .await
            .expect("the branch keeps its metadata");
        assert!(
            metadata.get_u64(ARCHIVED).is_ok_and(|time| time > 1),
            "the archive records its time"
        );
    }))
    .await;
}

/// A lookup that caches the remote's metadata of a branch whose local metadata records a stopped
/// restore settles that restore first: the name the restore claimed maps to nothing afterwards,
/// and the branch's own name maps to it as the remote says.
#[tokio::test]
async fn a_lookup_that_caches_remote_metadata_settles_a_stopped_local_restore() {
    Box::pin(with_execution(async {
        let stores = client_stores().await;
        let (id, remote) = branch_named_elsewhere(&stores.writer, false).await;
        let mut stopped = lore_revision::metadata::Metadata::new();
        metadata_populate(
            &mut stopped,
            id,
            CLAIMED_NAME,
            default_category(),
            "creator",
            1,
            vec![branch_point(1, 1)],
        )
        .expect("populating the branch's metadata");
        stopped.set_u64(ARCHIVED, 1).expect("recording the archive");
        stopped
            .set_string(RESTORING, "bee")
            .expect("recording the stopped restore");
        let stopped = stopped
            .serialize(stores.writer.clone())
            .await
            .expect("storing the branch's metadata");
        mutable_store_metadata(stores.writer.clone(), id, stopped)
            .await
            .expect("storing the branch's local metadata hash");
        claim_name(stores.writer.clone(), "bee", BranchId::default(), id)
            .await
            .expect("the stopped restore claimed its name");

        let found = load_name_to_id(writing_client_on(&stores, remote), CLAIMED_NAME)
            .await
            .expect("the remote maps the name");

        assert_eq!(found, id);
        assert_eq!(mapped(&stores.writer, "bee").await, None);
        assert_eq!(mapped(&stores.writer, CLAIMED_NAME).await, Some(id));
    }))
    .await;
}

/// A lookup that caches the remote's metadata of a branch swaps it into the local metadata key
/// from the value it read there, so a local write another writer makes after that read, as a
/// settle's is, stays, and the lookup still answers the branch.
#[tokio::test]
async fn a_lookup_cache_keeps_local_metadata_written_after_its_read() {
    Box::pin(with_execution(async {
        let armed = ArmedWrite::default();
        let stores = crate::paged_remote::answering_client_stores(
            |_call, _key, _key_type| Ok(()),
            writing_after_its_load(armed.clone()),
        )
        .await;
        let (id, remote) = branch_named_elsewhere(&stores.writer, false).await;
        let mut local = lore_revision::metadata::Metadata::new();
        metadata_populate(
            &mut local,
            id,
            CLAIMED_NAME,
            default_category(),
            "creator",
            1,
            vec![branch_point(1, 1)],
        )
        .expect("populating the branch's metadata");
        local.set_u64(ARCHIVED, 1).expect("recording an archive");
        let read = local
            .serialize(stores.writer.clone())
            .await
            .expect("storing the branch's local metadata");
        mutable_store_metadata(stores.writer.clone(), id, read)
            .await
            .expect("storing the branch's local metadata hash");
        local
            .set_string(RELEASED, "bee")
            .expect("marking a released name");
        let written = local
            .serialize(stores.writer.clone())
            .await
            .expect("storing the later local metadata");
        let client = writing_client_on(&stores, remote);
        let (key, _key_type) = mutable_key(client.salt(), METADATA, client.id, id);
        *armed.lock().expect("the arming lock") = Some((key, written));

        let found = load_name_to_id(client, CLAIMED_NAME)
            .await
            .expect("the remote maps the name");

        assert_eq!(found, id);
        assert_eq!(
            metadata_hash(stores.writer.clone(), id).await.ok(),
            Some(written)
        );
    }))
    .await;
}

/// A key and the value a [`writing_after_its_load`] hook stores under it after the next load of it.
type ArmedWrite = Arc<Mutex<Option<(Hash, Hash)>>>;

/// An `answered` hook that stores the value `armed` holds under its key once a load of that key is
/// answered, as another writer does right after the read, and then disarms.
fn writing_after_its_load(armed: ArmedWrite) -> Option<Answered> {
    answered(move |inner, partition, call, key, key_type| {
        let write = match (call, *armed.lock().expect("the arming lock")) {
            (StoreCall::Load, Some((armed_key, value))) if armed_key == key => Some(value),
            _ => None,
        };
        if write.is_some() {
            *armed.lock().expect("the arming lock") = None;
        }
        async move {
            if let Some(value) = write {
                inner.store(partition, key, value, key_type).await?;
            }
            Ok(())
        }
    })
}

/// A metadata read whose local metadata can't be read caches the remote's metadata hash with a
/// compare-and-swap from the hash it read, so metadata another writer stores locally after that
/// read stays.
#[tokio::test]
async fn a_metadata_read_keeps_local_metadata_written_after_its_read() {
    Box::pin(with_execution(async {
        let id = branch_id(7);
        let armed = ArmedWrite::default();
        let stores = crate::paged_remote::answering_client_stores(
            |_call, _key, _key_type| Ok(()),
            writing_after_its_load(armed.clone()),
        )
        .await;
        store_unreadable_metadata(&stores.writer, id).await;
        let remote = Arc::new(PagedRemote::new(id, Hash::default()).metadata(revision(9)));
        let client = writing_client_on(&stores, Some(remote));
        let (key, _key_type) = mutable_key(client.salt(), METADATA, client.id, id);
        let written = revision(8);
        *armed.lock().expect("the arming lock") = Some((key, written));

        let _ = lore_revision::branch::metadata(client, id).await;

        assert_eq!(
            metadata_hash(stores.writer.clone(), id).await.ok(),
            Some(written)
        );
    }))
    .await;
}

/// The name of the branch the reset and switch tests restore.
const TARGET_NAME: &str = "target";

/// [`lore_revision::repository::branch_switch`] of `repository` onto `branch`, with the local
/// latest revision, answering the FFI code of a failure.
async fn switch_to(repository: &Arc<RepositoryContext>, branch: BranchId) -> Result<(), i32> {
    let token = repository
        .try_write_token()
        .expect("The repository was opened for writing");
    Box::pin(lore_revision::repository::branch_switch(
        repository.clone(),
        token,
        branch.to_string(),
        BranchSwitchOptions {
            local: true,
            ..Default::default()
        },
    ))
    .await
    .map(|_| ())
    .map_err(|err| err.ffi_code())
}

/// A [`committed_repository`] on its default branch, holding the branch `target`, named
/// [`TARGET_NAME`], whose latest revision changes the file `seed.txt` and whose name maps to
/// another live branch. Answers the repository, its directory, the default branch, its latest
/// revision, and the target's latest revision.
async fn instance_whose_target_name_another_branch_holds(
    target: BranchId,
) -> (
    Arc<RepositoryContext>,
    lore_base::test_util::TempDir,
    BranchId,
    Hash,
    Hash,
) {
    let (repository, tempdir) = committed_repository("", &[]).await;
    let (latest, main) = lore_revision::instance::load_current_anchor_boxed(&repository)
        .await
        .expect("the committed revision is current");
    create_on(
        &repository,
        target,
        TARGET_NAME,
        vec![BranchPoint {
            branch: main,
            revision: latest,
        }],
    )
    .await
    .expect("an unclaimed name is created");
    switch_to(&repository, target)
        .await
        .expect("the instance switches onto the target");
    test_file_write(&tempdir.path().join("seed.txt"), b"target");
    stage_paths(&repository, tempdir.path(), &["."], true, false).await;
    lore_revision::commit::commit_boxed(
        repository.clone(),
        repository
            .try_write_token()
            .expect("The repository was opened for writing"),
        lore_revision::commit::CommitOptions::new("Target".to_string()),
    )
    .await
    .expect("the target's change commits");
    let (target_latest, _) = lore_revision::instance::load_current_anchor_boxed(&repository)
        .await
        .expect("the target's revision is current");
    switch_to(&repository, main)
        .await
        .expect("the instance switches back onto the default branch");
    create_root(&repository, branch_id(9), "elsewhere")
        .await
        .expect("an unclaimed name is created");
    claim_name(repository.clone(), TARGET_NAME, target, branch_id(9))
        .await
        .expect("the target branch holds its name");
    (repository, tempdir, main, latest, target_latest)
}

/// A branch reset or switch onto another branch, whose name maps to a third, live branch, succeeds
/// and leaves the mapping with the third branch, forced or not: neither maps a branch's name to it.
/// The switch moves the instance onto the branch's latest revision, and the reset leaves the
/// instance where it was: its anchors and its working tree.
#[tokio::test]
async fn reset_and_switch_onto_a_branch_whose_name_another_branch_holds_leave_the_name() {
    let target = branch_id(8);
    for command in ["reset", "switch"] {
        for force in [false, true] {
            let case = format!("{command}, force {force}");
            Box::pin(LORE_CONTEXT.scope(setup_test_execution(), async {
                let (repository, tempdir, main, latest, target_latest) =
                    instance_whose_target_name_another_branch_holds(target).await;
                let staged = lore_revision::instance::load_staged_revision(&repository)
                    .await
                    .expect("the staged anchor reads");
                let execution = if force {
                    forced_execution()
                } else {
                    setup_test_execution()
                };

                let outcome = LORE_CONTEXT
                    .scope(execution, async {
                        if command == "reset" {
                            reset::reset(
                                repository.clone(),
                                repository
                                    .try_write_token()
                                    .expect("The repository was opened for writing"),
                                target.to_string(),
                                target_latest.to_string(),
                            )
                            .await
                            .map_err(|err| err.ffi_code())
                        } else {
                            switch_to(&repository, target).await
                        }
                    })
                    .await;

                assert_eq!(outcome, Ok(()), "{case}");
                assert_eq!(
                    mapped(&repository, TARGET_NAME).await,
                    Some(branch_id(9)),
                    "{case}"
                );
                let switched = command == "switch";
                let (anchor, seed) = if switched {
                    ((target_latest, target), b"target".as_slice())
                } else {
                    ((latest, main), b"seed".as_slice())
                };
                assert_eq!(
                    lore_revision::instance::load_current_anchor_boxed(&repository)
                        .await
                        .ok(),
                    Some(anchor),
                    "{case}"
                );
                assert_eq!(
                    std::fs::read(tempdir.path().join("seed.txt"))
                        .ok()
                        .as_deref(),
                    Some(seed),
                    "{case}"
                );
                if !switched {
                    assert_eq!(
                        lore_revision::instance::load_staged_revision(&repository)
                            .await
                            .ok(),
                        Some(staged),
                        "{case}"
                    );
                }
            }))
            .await;
        }
    }
}

/// What happens to a branch reset's swap of the latest.
#[derive(Clone, Copy, Debug, PartialEq)]
enum ResetSwap {
    /// Another instance over the same store advances the branch after each read of the latest, so
    /// the swap fails with `BranchAdvanced`.
    Advanced,
    /// Another instance over the same store resets the branch to the same revision once the reset
    /// clears the last sync, so the swap fails with `BranchAdvanced`.
    ResetAlongside,
    /// [`ResetSwap::Advanced`], and another instance stores the revision reset to as the latest
    /// once the reset puts the last sync back.
    PutBackOvertaken,
    /// The store fails the reset's clear of the last sync before its swap of the latest.
    ClearFailed,
    /// Another instance stores a last sync at another revision once the reset reads it.
    ClearLost,
    /// The store fails the swap before it lands.
    Failed,
    /// The swap succeeds.
    Stored,
}

/// What [`reset_with_last_sync`] answers.
struct ResetOutcome {
    reset: Result<(), reset::ResetError>,
    /// The stored last sync before the reset.
    before: Hash,
    /// The stored last sync after the reset.
    after: Hash,
    /// The latest before the reset.
    latest_before: Hash,
    /// The latest after the reset.
    latest_after: Hash,
    /// Whether the reset wrote the last sync before it swapped the latest.
    cleared_before_swap: bool,
}

/// A write another instance makes from a [`reset_with_last_sync`] hook.
enum PeerWrite {
    /// The latest, and whether the last sync is then cleared, as a reset clears it.
    Latest(Hash, bool),
    LastSync(Hash),
}

/// A branch reset of the target of [`instance_whose_target_name_another_branch_holds`] to its
/// branch point, the default branch's latest, which the instance is on, so the reset runs no sync.
/// The stored last sync is at the branch point where `at_reset_revision`, and at the target's
/// latest otherwise, and the reset goes as `swap` says.
async fn reset_with_last_sync(at_reset_revision: bool, swap: ResetSwap) -> ResetOutcome {
    let target = branch_id(8);
    let (instance, _tempdir, _main, latest, target_latest) =
        instance_whose_target_name_another_branch_holds(target).await;
    let before = if at_reset_revision {
        latest
    } else {
        target_latest
    };
    lore_revision::branch::store_last_sync(instance.clone(), target, before).await;
    let token = instance
        .try_write_token()
        .expect("The repository was opened for writing");
    let shared = instance
        .try_mutable_store_arc()
        .expect("the instance holds a write token");
    let other = Arc::new(
        RepositoryContext::new_with_state(
            None,
            instance.immutable_store(),
            shared.clone(),
            instance.id,
            lore_revision::instance::InstanceId::generate(),
            lore_revision::repository::RemoteState::Offline,
            Arc::default(),
            None,
        )
        .with_write_token(token.share()),
    );
    let (latest_key, _key_type) = mutable_key(instance.salt(), LATEST, instance.id, target);
    let (last_sync_key, _key_type) = mutable_key(instance.salt(), LAST_SYNC, instance.id, target);
    let last_sync_written = Arc::new(AtomicBool::new(false));
    let cleared_before_swap = Arc::new(AtomicBool::new(false));
    let seen_cleared = cleared_before_swap.clone();
    let last_sync_swaps = Arc::new(AtomicUsize::new(0));
    let last_sync_loads = Arc::new(AtomicUsize::new(0));
    let clear_failures = Arc::new(AtomicUsize::new(0));
    let advances = Arc::new(AtomicUsize::new(0));
    let resetting = Arc::new(
        RepositoryContext::new_with_state(
            instance.paths.clone(),
            instance.immutable_store(),
            HookedStore::wrap(
                shared,
                move |call, key, _key_type| {
                    let write = matches!(call, StoreCall::Store | StoreCall::CompareAndSwap);
                    if write && key == last_sync_key {
                        if swap == ResetSwap::ClearFailed
                            && clear_failures.fetch_add(1, Ordering::SeqCst) == 0
                        {
                            return Err(StoreError::from(Disconnected));
                        }
                        last_sync_written.store(true, Ordering::SeqCst);
                    }
                    if call == StoreCall::CompareAndSwap && key == latest_key {
                        seen_cleared
                            .fetch_or(last_sync_written.load(Ordering::SeqCst), Ordering::SeqCst);
                        if swap == ResetSwap::Failed {
                            return Err(StoreError::from(Disconnected));
                        }
                    }
                    Ok(())
                },
                answered(move |_inner, _partition, call, key, _key_type| {
                    let other = other.clone();
                    let advancing =
                        matches!(swap, ResetSwap::Advanced | ResetSwap::PutBackOvertaken);
                    let write = if advancing && call == StoreCall::Load && key == latest_key {
                        let advance = advances.fetch_add(1, Ordering::SeqCst) as u8;
                        Some(PeerWrite::Latest(revision(0x40 + advance), false))
                    } else if call == StoreCall::CompareAndSwap && key == last_sync_key {
                        match (swap, last_sync_swaps.fetch_add(1, Ordering::SeqCst)) {
                            (ResetSwap::ResetAlongside, 0) => Some(PeerWrite::Latest(latest, true)),
                            (ResetSwap::PutBackOvertaken, 1) => {
                                Some(PeerWrite::Latest(latest, false))
                            }
                            _ => None,
                        }
                    } else if swap == ResetSwap::ClearLost
                        && call == StoreCall::Load
                        && key == last_sync_key
                        && last_sync_loads.fetch_add(1, Ordering::SeqCst) == 0
                    {
                        Some(PeerWrite::LastSync(target_latest))
                    } else {
                        None
                    };
                    async move {
                        match write {
                            Some(PeerWrite::Latest(advance, clear)) => {
                                let held = load_latest(other.clone(), target)
                                    .await
                                    .expect("the other instance reads the latest");
                                store_latest(
                                    other.clone(),
                                    target,
                                    held,
                                    advance,
                                    BranchLatestStatus::Divergent,
                                )
                                .await
                                .expect("the other instance advances the branch");
                                if clear {
                                    store_last_sync(other, target, Hash::default()).await;
                                }
                            }
                            Some(PeerWrite::LastSync(last_sync)) => {
                                store_last_sync(other, target, last_sync).await;
                            }
                            None => {}
                        }
                        Ok(())
                    }
                }),
            ),
            instance.id,
            instance.instance_id,
            lore_revision::repository::RemoteState::Offline,
            instance.filter.clone(),
            Some(instance.file_system()),
        )
        .with_write_token(token.share()),
    );

    let reset = reset::reset(resetting, token, target.to_string(), latest.to_string()).await;

    ResetOutcome {
        reset,
        before,
        after: load_stored_last_sync(instance.clone(), target).await,
        latest_before: target_latest,
        latest_after: load_latest(instance.clone(), target)
            .await
            .expect("the latest reads"),
        cleared_before_swap: cleared_before_swap.load(Ordering::SeqCst),
    }
}

/// A branch reset whose swap of the latest another instance over the same store wins fails with
/// `BranchAdvanced` and leaves the stored last sync as it was: one at another revision, and one at
/// the revision reset to, which the reset clears before the swap.
#[tokio::test]
async fn a_reset_that_another_instance_advances_the_branch_under_keeps_the_last_sync() {
    for at_reset_revision in [false, true] {
        Box::pin(LORE_CONTEXT.scope(setup_test_execution(), async {
            let outcome = reset_with_last_sync(at_reset_revision, ResetSwap::Advanced).await;

            let case = format!("last sync at the reset revision {at_reset_revision}");
            assert!(
                outcome
                    .reset
                    .as_ref()
                    .is_err_and(|err| err.is_branch_advanced()),
                "{case}: got {:?}",
                outcome.reset
            );
            assert_eq!(outcome.after, outcome.before, "{case}");
        }))
        .await;
    }
}

/// A branch reset whose swap of the latest loses to another instance's reset to the same revision,
/// before the reset puts the last sync back or after, fails with `BranchAdvanced` and leaves no
/// stored last sync, so the latest the other instance stored does not read as a push the peer
/// accepted and never recorded.
#[tokio::test]
async fn a_reset_that_loses_to_a_reset_to_the_same_revision_leaves_no_last_sync() {
    for swap in [ResetSwap::ResetAlongside, ResetSwap::PutBackOvertaken] {
        Box::pin(LORE_CONTEXT.scope(setup_test_execution(), async {
            let outcome = reset_with_last_sync(true, swap).await;

            assert!(
                outcome
                    .reset
                    .as_ref()
                    .is_err_and(|err| err.is_branch_advanced()),
                "{swap:?}: got {:?}",
                outcome.reset
            );
            assert_eq!(outcome.after, Hash::default(), "{swap:?}");
        }))
        .await;
    }
}

/// A branch reset whose clear of a last sync at the revision reset to fails fails before it stores
/// the latest, and leaves both records as they were.
#[tokio::test]
async fn a_reset_whose_clear_of_the_last_sync_fails_stores_no_latest() {
    Box::pin(LORE_CONTEXT.scope(setup_test_execution(), async {
        let outcome = reset_with_last_sync(true, ResetSwap::ClearFailed).await;

        assert!(
            outcome
                .reset
                .as_ref()
                .is_err_and(|err| err.is_disconnected()),
            "got {:?}",
            outcome.reset
        );
        assert_eq!(
            (outcome.latest_after, outcome.after),
            (outcome.latest_before, outcome.before)
        );
    }))
    .await;
}

/// A branch reset whose swap of the latest succeeds, or fails other than as `BranchAdvanced`,
/// leaves no stored last sync, whether it was at the revision reset to or at another. One at the
/// revision reset to is cleared before the swap, so a reset stopped at the swap leaves none. One
/// another instance moves off the revision reset to before the clear is cleared after the swap.
#[tokio::test]
async fn a_reset_that_stores_or_fails_to_store_the_latest_clears_the_last_sync() {
    for (swap, at_reset_revision) in [
        (ResetSwap::Stored, false),
        (ResetSwap::Stored, true),
        (ResetSwap::Failed, false),
        (ResetSwap::Failed, true),
        (ResetSwap::ClearLost, true),
    ] {
        Box::pin(LORE_CONTEXT.scope(setup_test_execution(), async {
            let outcome = reset_with_last_sync(at_reset_revision, swap).await;

            let case = format!("{swap:?}, last sync at the reset revision {at_reset_revision}");
            assert_eq!(
                outcome.reset.is_ok(),
                swap != ResetSwap::Failed,
                "{case}: got {:?}",
                outcome.reset
            );
            assert_eq!(outcome.after, Hash::default(), "{case}");
            if swap != ResetSwap::ClearLost {
                assert_eq!(outcome.cleared_before_swap, at_reset_revision, "{case}");
            }
        }))
        .await;
    }
}

/// A claim unless another branch holds the name, whose read of the mapping fails other than as not
/// found, fails with that error and claims nothing.
#[tokio::test]
async fn claim_name_unless_held_fails_when_its_read_of_the_mapping_fails() {
    Box::pin(with_execution(async {
        let failing = Arc::new(AtomicBool::new(true));
        let repository = hooked_repository(failing_loads(KeyType::BranchId, failing.clone())).await;

        let claimed = claim_name_unless_held(repository.clone(), CLAIMED_NAME, branch_id(2)).await;

        failing.store(false, Ordering::SeqCst);
        assert!(
            claimed.as_ref().is_err_and(|err| err.is_disconnected()),
            "got {claimed:?}"
        );
        assert_eq!(mapped(&repository, CLAIMED_NAME).await, None);
    }))
    .await;
}

/// A claim unless held of a name another branch claimed, before its read or between its read and
/// its claim, answers `false` and leaves the mapping naming that branch. A claim between the two
/// is a read of the mapping that answers not found.
#[tokio::test]
async fn claim_name_unless_held_skips_a_name_another_writer_claimed() {
    Box::pin(with_execution(async {
        for missed in [0, 1] {
            let misses = Arc::new(AtomicUsize::new(0));
            let repository =
                hooked_repository(missing_loads(KeyType::BranchId, misses.clone())).await;
            create_root(&repository, branch_id(1), CLAIMED_NAME)
                .await
                .expect("an unclaimed name is created");
            misses.store(missed, Ordering::SeqCst);

            let claimed =
                claim_name_unless_held(repository.clone(), CLAIMED_NAME, branch_id(2)).await;

            assert_eq!(
                claimed.as_ref().ok(),
                Some(&false),
                "missed {missed}: got {claimed:?}"
            );
            assert_eq!(misses.load(Ordering::SeqCst), 0, "missed {missed}");
            assert_eq!(
                mapped(&repository, CLAIMED_NAME).await,
                Some(branch_id(1)),
                "missed {missed}"
            );
        }
    }))
    .await;
}

/// A claim unless held of a name whose mapping names an id without metadata, or the claiming branch
/// itself, which has metadata, answers `true` and leaves the name mapped to the claiming branch.
#[tokio::test]
async fn claim_name_unless_held_replaces_a_stale_mapping() {
    Box::pin(with_execution(async {
        for (held, label) in [
            (branch_id(1), "an id without metadata"),
            (branch_id(2), "the claiming branch"),
        ] {
            let repository = null_repository().await;
            mutable_store_metadata(repository.clone(), branch_id(2), revision(2))
                .await
                .expect("storing the claiming branch's metadata");
            claim_name(repository.clone(), CLAIMED_NAME, BranchId::default(), held)
                .await
                .expect("an absent mapping is claimed");

            let claimed =
                claim_name_unless_held(repository.clone(), CLAIMED_NAME, branch_id(2)).await;

            assert_eq!(
                claimed.as_ref().ok(),
                Some(&true),
                "{label}: got {claimed:?}"
            );
            assert_eq!(
                mapped(&repository, CLAIMED_NAME).await,
                Some(branch_id(2)),
                "{label}"
            );
        }
    }))
    .await;
}

/// A dry-run claim unless held succeeds and writes nothing: over an archived name, and over a
/// mapping to an id without metadata. The dry run's store discards the claim and answers it with
/// the value the store holds.
#[tokio::test]
async fn a_dry_run_claim_unless_held_succeeds_and_writes_nothing() {
    for (case, archived) in [
        ("an archived name", true),
        ("a mapping to an id without metadata", false),
    ] {
        let (stores, before) = Box::pin(with_execution(async {
            let stores = client_stores().await;
            claim_name(
                stores.writer.clone(),
                CLAIMED_NAME,
                BranchId::default(),
                branch_id(1),
            )
            .await
            .expect("an absent mapping is claimed");
            if archived {
                release_name(stores.writer.clone(), CLAIMED_NAME, branch_id(1))
                    .await
                    .expect("the holder releases its name");
            }
            let before = name_entries(&stores.writer).await;
            (stores, before)
        }))
        .await;

        let execution = Arc::new(ExecutionContext::new_client(
            LoreGlobalArgs {
                dry_run: 1,
                ..Default::default()
            },
            EventDispatcher::no_dispatch(),
        ));
        let claimed = Box::pin(LORE_CONTEXT.scope(execution, async {
            let client = writing_client_on(&stores, None);
            claim_name_unless_held(client, CLAIMED_NAME, branch_id(2)).await
        }))
        .await;

        assert_eq!(
            claimed.as_ref().ok(),
            Some(&true),
            "{case}: got {claimed:?}"
        );
        let after = Box::pin(with_execution(name_entries(&stores.writer))).await;
        assert_eq!(after, before, "{case}");
    }
}

/// Resolving a branch through the remote, where the instance does not hold it.
mod resolve_through_the_remote {
    use std::fmt::Debug;
    use std::path::PathBuf;

    use lore_base::error::BranchNotFound;
    use lore_base::error::Disconnected;
    use lore_base::error::NotAuthenticated;
    use lore_base::error::NotAuthorized;
    use lore_base::test_util::TempDir;
    use lore_error_set::FfiError;
    use lore_revision::file::history::HistoryOptions;
    use lore_revision::file::reset::ResetMergeSide;
    use lore_revision::file::reset::ResetOptions;
    use lore_revision::instance::InstanceId;
    use lore_revision::interface::LoreArray;
    use lore_revision::interface::LoreGlobalArgs;
    use lore_revision::interface::LoreString;
    use lore_revision::metadata::Metadata;
    use lore_revision::repository::RemoteState;
    use lore_revision::repository::RepositoryPaths;
    use lore_revision::test_util::context_with_state;
    use lore_transport::Connection;
    use lore_transport::ProtocolError;

    use super::*;
    use crate::helper::in_memory;
    use crate::immutable::serving::Serving;
    use crate::immutable::serving::serving_remote;
    use crate::immutable::session_tests::under_globals;
    use crate::paged_remote::PagedRemote;
    use crate::paged_remote::client_and_writer;

    /// Globals for a lookup that consults only the remote where `remote_only`, and prefers what
    /// the instance holds otherwise.
    fn globals(remote_only: bool) -> LoreGlobalArgs {
        LoreGlobalArgs {
            remote: remote_only as u8,
            ..LoreGlobalArgs::default()
        }
    }

    /// A lookup that reaches the remote fails with the remote's refusal of the credentials,
    /// whether the remote refuses the connect or the query, by name or by id, with `--remote` or
    /// without.
    #[tokio::test]
    async fn a_lookup_the_remote_refuses_fails_with_the_refusal() {
        let id = branch_id(7).to_string();
        let mut unrefused = Vec::new();
        for remote_only in [false, true] {
            for branch in ["refused", id.as_str()] {
                let refused_connect =
                    context_with_state(RemoteState::Failed(ProtocolError::from(NotAuthorized)))
                        .await;
                let (refused_query, _) = client_and_writer(Arc::new(
                    PagedRemote::new(branch_id(7), Hash::default())
                        .refusing(ProtocolError::from(NotAuthorized)),
                ))
                .await;
                for (refused, repository) in
                    [("connect", refused_connect), ("query", refused_query)]
                {
                    let resolved =
                        under_globals(globals(remote_only), || resolve(repository, branch)).await;
                    if !resolved.as_ref().is_err_and(|err| err.is_not_authorized()) {
                        unrefused.push(format!(
                            "{branch} with its {refused} refused, remote only {remote_only}: \
                             got {resolved:?}"
                        ));
                    }
                }
            }
        }
        assert!(unrefused.is_empty(), "{unrefused:#?}");
    }

    /// A lookup whose connect fails for any reason but a refusal finds no branch: by name, or by
    /// id with `--remote`, it fails as `BranchNotFound`, and by id otherwise it answers the id
    /// alone.
    #[tokio::test]
    async fn a_lookup_without_a_reachable_remote_finds_no_branch() {
        let id = branch_id(7);
        let id_text = id.to_string();
        for (remote_only, branch, answered) in [
            (false, "unreachable", None),
            (true, "unreachable", None),
            (true, id_text.as_str(), None),
            (false, id_text.as_str(), Some(id)),
        ] {
            let repository =
                context_with_state(RemoteState::Failed(ProtocolError::from(Disconnected))).await;
            let resolved =
                under_globals(globals(remote_only), || resolve(repository, branch)).await;
            match answered {
                Some(id) => assert!(
                    resolved
                        .as_ref()
                        .is_ok_and(|status| status.id == id && status.latest.is_zero()),
                    "{branch}, remote only {remote_only}: got {resolved:?}"
                ),
                None => assert!(
                    resolved
                        .as_ref()
                        .is_err_and(|err| err.is_branch_not_found()),
                    "{branch}, remote only {remote_only}: got {resolved:?}"
                ),
            }
        }
    }

    /// A context that cannot write, whose local copy of a branch's metadata is unreadable, reads the
    /// remote's metadata and keeps it in its local store.
    #[tokio::test]
    async fn a_read_only_metadata_read_keeps_the_remote_metadata_locally() {
        let branch = branch_id(7);
        let source = context_with_state(RemoteState::Offline).await;
        let mut served = Metadata::new();
        served
            .set_branch(branch)
            .expect("the metadata holds the branch");
        let hash = under_globals(globals(false), || served.serialize_local(source.clone()))
            .await
            .expect("the remote's metadata is stored");
        let (immutable, mutable) = lore_revision::repository::create_client_memory_stores()
            .await
            .expect("in-memory stores should be creatable");
        let writer = Arc::new(
            RepositoryContext::new_with_state(
                None,
                immutable,
                mutable,
                source.id,
                InstanceId::default(),
                RemoteState::Connected(Connection::detached_revision(
                    vec![serving_remote(&source, Serving::default())],
                    Ok(()),
                    source.id,
                    Arc::new(PagedRemote::new(branch, Hash::default()).metadata(hash)),
                )),
                Arc::default(),
                None,
            )
            .with_write_token(in_memory::token()),
        );
        store_unreadable_metadata(&writer, branch).await;
        let repository = Arc::new(writer.without_command_locks());

        let read = under_globals(globals(false), || {
            lore_revision::branch::metadata(repository.clone(), branch)
        })
        .await
        .expect("the remote's metadata is read");

        assert_eq!(read.get_branch().ok(), Some(branch));
        assert!(
            lore_revision::immutable::is_stored_local(repository, Address::zero_context_hash(hash))
                .await,
            "the remote's metadata is kept locally"
        );
    }

    /// An instance on in-memory stores, rooted at the directory returned with it, whose current
    /// branch is set and whose connect to the remote fails with `failure`.
    async fn instance_whose_connect_fails(
        failure: ProtocolError,
    ) -> (TempDir, Arc<RepositoryContext>) {
        let root = TempDir::new("refused-lookup-");
        let (immutable, mutable) = lore_revision::repository::create_client_memory_stores()
            .await
            .expect("in-memory stores should be creatable");
        let repository = Arc::new(
            RepositoryContext::new_with_state(
                Some(RepositoryPaths::new(
                    root.path().to_path_buf(),
                    root.child(".lore"),
                )),
                immutable,
                mutable,
                lore_revision::lore::RepositoryId::default(),
                InstanceId::default(),
                RemoteState::Failed(failure),
                Arc::default(),
                None,
            )
            .with_write_token(in_memory::token()),
        );
        lore_revision::instance::store_current_anchor_branch(&repository, branch_id(1))
            .await
            .expect("the current branch should be storable");
        (root, repository)
    }

    /// The FFI code of `BranchNotFound`.
    fn branch_not_found() -> i32 {
        BranchNotFound {
            branch: String::new(),
        }
        .ffi_code()
    }

    /// The connect failures for which `command`, run on an instance whose connect to the remote
    /// fails that way, does not fail with the code expected of it: the refusal's own for a
    /// refusal, and `not_found` for a remote it cannot reach.
    async fn codes_that_differ<T, E, F>(
        not_found: i32,
        command: impl Fn(Arc<RepositoryContext>, PathBuf) -> F,
    ) -> Vec<String>
    where
        T: Debug,
        E: FfiError + Debug,
        F: Future<Output = Result<T, E>>,
    {
        let command = &command;
        let mut differing = Vec::new();
        for (failure, expected) in [
            (
                ProtocolError::from(NotAuthenticated),
                NotAuthenticated.ffi_code(),
            ),
            (ProtocolError::from(NotAuthorized), NotAuthorized.ffi_code()),
            (ProtocolError::from(Disconnected), not_found),
        ] {
            let described = format!("{failure:?}");
            let result = under_globals(globals(false), || async move {
                let (root, repository) = instance_whose_connect_fails(failure).await;
                command(repository, root.path().to_path_buf()).await
            })
            .await;
            if result.as_ref().err().map(FfiError::ffi_code) != Some(expected) {
                differing.push(format!("{described}: got {result:?}"));
            }
        }
        differing
    }

    /// `lore file history --branch` fails with the remote's refusal of the branch lookup, and
    /// with `BranchNotFound` where the remote cannot be reached.
    #[tokio::test]
    async fn file_history_fails_with_a_refused_branch_lookup() {
        let differing = codes_that_differ(branch_not_found(), |repository, root| {
            lore_revision::file::history::history(
                repository,
                root.join("file").to_string_lossy().into_owned(),
                HistoryOptions {
                    revision: None,
                    branch: Some("refused".to_string()),
                    length: 0,
                    depth: 0,
                },
            )
        })
        .await;
        assert!(differing.is_empty(), "{differing:#?}");
    }

    /// `lore branch reset` fails with the remote's refusal of the branch lookup, and with
    /// `BranchNotFound` where the remote cannot be reached.
    #[tokio::test]
    async fn branch_reset_fails_with_a_refused_branch_lookup() {
        let differing = codes_that_differ(branch_not_found(), |repository, _| async move {
            lore_revision::branch::reset::reset(
                repository,
                &in_memory::token(),
                "refused".to_string(),
                String::new(),
            )
            .await
        })
        .await;
        assert!(differing.is_empty(), "{differing:#?}");
    }

    /// `lore file reset` to the last merge of a branch fails with the remote's refusal of the
    /// branch lookup, and with `BranchNotFound` where the remote cannot be reached.
    #[tokio::test]
    async fn file_reset_to_last_merged_fails_with_a_refused_branch_lookup() {
        let differing = codes_that_differ(branch_not_found(), |repository, _| async move {
            lore_revision::file::reset::reset_to_last_merged(
                repository,
                &in_memory::token(),
                LoreArray::default(),
                LoreString::from("refused"),
                ResetMergeSide::default(),
                ResetOptions::default(),
            )
            .await
        })
        .await;
        assert!(differing.is_empty(), "{differing:#?}");
    }

    /// `lore file reset` to the last merge of a branch fails as cancelled where the lookup of the
    /// branch on the remote ends cancelled, as a cancel ends the wait for the connect.
    #[tokio::test]
    async fn file_reset_to_last_merged_fails_as_cancelled_where_the_branch_lookup_ends_cancelled() {
        let result = under_globals(globals(false), || async move {
            let (_root, repository) =
                instance_whose_connect_fails(ProtocolError::from(Cancelled)).await;
            lore_revision::file::reset::reset_to_last_merged(
                repository,
                &in_memory::token(),
                LoreArray::default(),
                LoreString::from("refused"),
                ResetMergeSide::default(),
                ResetOptions::default(),
            )
            .await
        })
        .await;
        assert!(
            matches!(
                result,
                Err(lore_revision::file::reset::ResetError::Cancelled(_))
            ),
            "{result:?}"
        );
    }
}

/// Repinning a cascade's links keeps the write of the repinned state in a box of its own, so a
/// branch create over links that repins nothing holds no state write.
#[tokio::test]
async fn repinning_links_keeps_the_state_write_out_of_its_future() {
    let (immutable, mutable, _execution) = crate::helper::test_store_create()
        .await
        .expect("creating the stores");
    let repository = in_memory::repository(immutable, mutable);
    let token = in_memory::token();
    let state = State::new();

    let repin =
        lore_revision::branch::test_util::repin_links_future_size(&repository, &token, &state);
    let write = state.serialize(repository.clone(), &token);

    assert!(
        repin < size_of_val(&write),
        "repinning links holds {repin} bytes, a state write {}",
        size_of_val(&write)
    );
}

/// Commits `count` revisions on a line from `parent` in `repository`, each adding a file named
/// after `line`, returning the hash and number of each.
async fn commit_line(
    repository: &Arc<RepositoryContext>,
    line_name: &str,
    parent: Hash,
    count: usize,
) -> Vec<(Hash, u64)> {
    let branch = in_memory::branch_id();
    let mut line = Vec::with_capacity(count);
    let mut current = parent;
    for _ in 0..count {
        let state = if current.is_zero() {
            State::new()
        } else {
            in_memory::revision_state(repository, current).await
        };
        in_memory::add(
            &state,
            repository.clone(),
            lore_revision::node::ROOT_NODE,
            in_memory::file(&format!("{line_name}{}.txt", line.len())),
            &format!("{line_name}{}.txt", line.len()),
        )
        .await;
        current = in_memory::commit(repository, &state, current, branch).await;
        let number = in_memory::revision_state(repository, current)
            .await
            .revision_number();
        line.push((current, number));
    }
    line
}

/// The repository `repository` reached through a link at each of `pins`, as (pin, number, leads).
fn reached_at(
    repository: &Arc<RepositoryContext>,
    pins: &[(Hash, u64, bool)],
) -> lore_revision::link::ReachedRepository {
    lore_revision::link::ReachedRepository {
        repository: repository.id,
        context: repository.clone(),
        reaches: pins
            .iter()
            .enumerate()
            .map(
                |(position, &(pin, _number, leads))| lore_revision::link::LinkReach {
                    repository: repository.id,
                    pin,
                    branch: in_memory::branch_id(),
                    names_branch: false,
                    source: lore_revision::link::LinkSource {
                        revision: pin,
                        node: lore_revision::node::ROOT_NODE,
                    },
                    place: lore_revision::link::LinkPlace::Mounted(
                        format!("mount{position}").parse().expect("a path"),
                    ),
                    holder: (RepositoryId::default(), Hash::default()),
                    depth: 1,
                    merged_onto: None,
                    kept: leads,
                    leads,
                    undone: false,
                },
            )
            .collect(),
        pins: pins
            .iter()
            .map(|&(pin, number, _leads)| lore_revision::link::WalkedPin {
                pin,
                number,
                metadata: Hash::default(),
                base: pin,
                reconciles: false,
                linked: Vec::new(),
                followed: true,
                pushed: false,
            })
            .collect(),
    }
}

/// A linked repository several links reach starts its branch at the newest of their pins when
/// they are on one line, and where the walk spends its budget first, at the higher numbered one.
/// Pins on lines that diverged refuse the create, unless the diverged link is one the staged state
/// replaces.
#[tokio::test]
async fn a_cascade_starts_at_the_newest_pin_on_one_line() {
    let (immutable, mutable, execution) = crate::helper::test_store_create()
        .await
        .expect("creating the stores");
    in_place(LORE_CONTEXT.scope(execution, async move {
        let repository = in_memory::repository(immutable, mutable);
        let base = commit_line(&repository, "base", Hash::default(), 1).await[0];
        let line = commit_line(&repository, "line", base.0, 2).await;
        let other = commit_line(&repository, "other", base.0, 1).await[0];
        let start = |pins: &[(Hash, u64, bool)]| {
            lore_revision::branch::test_util::cascade_start(reached_at(&repository, pins))
        };

        let newer = start(&[(base.0, base.1, true), (line[1].0, line[1].1, true)])
            .await
            .expect("pins on one line");
        assert_eq!(newer.start().pin, line[1].0);

        let pins = [base, line[1], line[0]];
        for [first, second, third] in [
            [0, 1, 2],
            [0, 2, 1],
            [1, 0, 2],
            [1, 2, 0],
            [2, 0, 1],
            [2, 1, 0],
        ] {
            let ordered = [pins[first], pins[second], pins[third]];
            let newest = start(&ordered.map(|(pin, number)| (pin, number, true)))
                .await
                .expect("three pins on one line");
            assert_eq!(newest.start().pin, line[1].0, "{first} {second} {third}");
        }

        let refused = start(&[(line[1].0, line[1].1, true), (other.0, other.1, true)])
            .await
            .err()
            .expect("pins on diverged lines");
        assert!(refused.is_invalid_arguments(), "{refused}");

        let staged = start(&[(line[1].0, line[1].1, true), (other.0, other.1, false)])
            .await
            .expect("a replaced link doesn't choose the pin");
        assert_eq!(staged.start().pin, line[1].0);

        let long = commit_line(
            &repository,
            "long",
            base.0,
            lore_revision::branch::MAX_DIVERGENT_HISTORY_LENGTH + lore_revision::find::BATCH_COUNT,
        )
        .await;
        let tip = long[long.len() - 1];
        let exhausted = start(&[(other.0, other.1, true), (tip.0, tip.1, true)])
            .await
            .expect("a spent budget proves neither");
        assert_eq!(exhausted.start().pin, tip.0);
    }))
    .await;
}

/// A pin holding uncommitted changes starts the branch at the committed revision it builds on,
/// which is also what the pins of the other links are compared with.
#[tokio::test]
async fn a_cascade_starts_an_uncommitted_pin_at_the_revision_it_builds_on() {
    in_memory::run(async |repository| {
        let base = commit_line(&repository, "base", Hash::default(), 1).await[0];
        let line = commit_line(&repository, "line", base.0, 1).await[0];
        let other = commit_line(&repository, "other", base.0, 1).await[0];
        let uncommitted = Hash::from_u64(7);
        // The first link holds changes to `built_on`, and each other link pins one of `pins`.
        let start = async |built_on: (Hash, u64), pins: &[((Hash, u64), bool)]| {
            let mut links = vec![(uncommitted, 0, true)];
            links.extend(
                pins.iter()
                    .map(|&((pin, number), leads)| (pin, number, leads)),
            );
            let mut reached = reached_at(&repository, &links);
            reached.pins[0].base = built_on.0;
            lore_revision::branch::test_util::cascade_start(reached)
                .await
                .map(|linked| (linked.start().pin, linked.revision))
        };

        let alone = start(line, &[(line, false)]).await;
        assert_eq!(alone.expect("one link"), (uncommitted, line.0));
        let shared = start(line, &[(line, true)]).await;
        assert_eq!(shared.expect("one revision"), (uncommitted, line.0));
        let older = start(base, &[(line, true)]).await;
        assert_eq!(older.expect("one line"), (line.0, line.0));
        let unpinned = start(line, &[(base, true)]).await;
        assert_eq!(
            unpinned.expect("a revision no link pins"),
            (uncommitted, line.0)
        );
        let diverged = start(line, &[(other, true)])
            .await
            .expect_err("changes on diverged lines");
        assert!(diverged.is_invalid_arguments(), "{diverged}");
    })
    .await;
}

/// Links with uncommitted changes to one older revision, which no link pins, are compared with the
/// start once: another such link reads nothing more from the store.
#[tokio::test]
async fn a_cascade_reads_a_revision_several_links_build_on_once() {
    with_execution(async {
        let (stores, counting) = crate::paged_remote::counted_client_stores().await;
        let line = write_line(&stores.writer, Hash::default(), 1, 3).await;
        let reads = async |edited_links: u64| {
            let mut links = vec![(line[2], 3, true)];
            links.extend((0..edited_links).map(|link| (Hash::from_u64(7 + link), 0, true)));
            let mut reached = reached_at(&stores.writer, &links);
            for walked in &mut reached.pins[1..] {
                walked.base = line[0];
            }
            counting.take_reads();
            let linked = lore_revision::branch::test_util::cascade_start(reached)
                .await
                .expect("one line");
            assert_eq!(linked.revision, line[2]);
            counting.take_reads()
        };

        assert_eq!(reads(3).await, reads(1).await);
    })
    .await;
}

/// A repository is repinned after every repository it links, and a link cycle is cut.
#[test]
fn repin_levels_order_each_repository_after_those_it_links() {
    // 0 links 1 and 2, 2 links 1, and 3 and 4 link each other.
    let levels = repin_levels(&[vec![1, 2], vec![], vec![1], vec![4], vec![3]]);
    assert_eq!(levels, [vec![1, 4], vec![2, 3], vec![0]]);
}

/// `archive_local` archives a live branch and answers `Now`; an archive of the branch after
/// answers `Already` and writes nothing: the metadata key stays as the first archive left it.
#[tokio::test]
async fn archive_local_answers_already_for_an_archived_branch() {
    Box::pin(with_execution(async {
        let repository = null_repository().await;
        create_on(
            &repository,
            branch_id(2),
            "feature",
            vec![branch_point(9, 9)],
        )
        .await
        .expect("the branch is created");

        let first = archive_local(repository.clone(), branch_id(2)).await;
        let archived_key = mutable_value(repository.clone(), METADATA, branch_id(2)).await;
        let second = archive_local(repository.clone(), branch_id(2)).await;

        assert_eq!(first.ok(), Some(Archived::Now));
        assert_eq!(second.ok(), Some(Archived::Already));
        assert_eq!(
            mutable_value(repository.clone(), METADATA, branch_id(2))
                .await
                .ok(),
            archived_key.ok()
        );
        assert_eq!(mapped(&repository, "feature").await, None);
    }))
    .await;
}

/// `archive_local` archives the branch an instance's current anchor names, which `delete` refuses
/// with `DeleteCurrent`.
#[tokio::test]
async fn archive_local_skips_the_current_anchor_check() {
    Box::pin(with_execution(async {
        let repository = null_repository().await;
        create_on(
            &repository,
            branch_id(2),
            "feature",
            vec![branch_point(9, 9)],
        )
        .await
        .expect("the branch is created");
        lore_revision::instance::store_current_anchor_branch(&repository, branch_id(2))
            .await
            .expect("the current branch is stored");

        let deleted = delete(repository.clone(), branch_id(2)).await;
        let archived = archive_local(repository.clone(), branch_id(2)).await;

        assert!(
            deleted.as_ref().is_err_and(|err| err.is_delete_current()),
            "got {deleted:?}"
        );
        assert_eq!(archived.ok(), Some(Archived::Now));
        assert_eq!(mapped(&repository, "feature").await, None);
    }))
    .await;
}

/// `archives_locally` answers whether the branch's name names it in the local store, by its
/// mapping or by the id derived from it with no mapping, and writes nothing: false for a branch
/// the store lacks and for one archived already.
#[tokio::test]
async fn archives_locally_follows_the_name_its_mapping_or_derived_id_gives() {
    Box::pin(with_execution(async {
        let repository = null_repository().await;
        let derived = fallback_id("legacy");
        create_on(
            &repository,
            branch_id(2),
            "feature",
            vec![branch_point(9, 9)],
        )
        .await
        .expect("the branch is created");
        create_on(&repository, derived, "legacy", vec![branch_point(9, 9)])
            .await
            .expect("the derived branch is created");
        release_name(repository.clone(), "legacy", derived)
            .await
            .expect("the derived branch's mapping is released");

        let live = archives_locally(repository.clone(), branch_id(2)).await;
        let unmapped_derived = archives_locally(repository.clone(), derived).await;
        let absent = archives_locally(repository.clone(), branch_id(3)).await;
        archive_local(repository.clone(), branch_id(2))
            .await
            .expect("the branch is archived");
        let archived = archives_locally(repository.clone(), branch_id(2)).await;

        assert_eq!(
            [live, unmapped_derived, absent, archived].map(Result::ok),
            [Some(true), Some(true), Some(false), Some(false)]
        );
        assert_eq!(
            mapped(&repository, "legacy").await,
            None,
            "no mapping is written"
        );
    }))
    .await;
}

/// `archives_locally` answers false for a branch whose id derives from its name once it is
/// archived: the derived id no longer names the branch, whose metadata says it left the name.
#[tokio::test]
async fn archives_locally_answers_false_for_an_archived_derived_branch() {
    Box::pin(with_execution(async {
        let repository = null_repository().await;
        let derived = fallback_id("legacy");
        create_on(&repository, derived, "legacy", vec![branch_point(9, 9)])
            .await
            .expect("the derived branch is created");
        archive_local(repository.clone(), derived)
            .await
            .expect("the derived branch is archived");

        let gated = archives_locally(repository.clone(), derived).await;

        assert_eq!(gated.ok(), Some(false));
    }))
    .await;
}

/// A latest stored convergent clears the latest status with a compare-and-swap from the latest it
/// replaces, so a status another writer stores between the latest's swap and that clear, as a
/// commit landing right after the swap stores it for its own revision, stays.
#[tokio::test]
async fn store_latest_keeps_a_status_stored_after_its_swap() {
    with_execution(async {
        let branch = branch_id(3);
        let (previous, latest, committed) = (revision(4), revision(5), revision(6));
        let armed = Arc::new(Mutex::new(None::<(Hash, Hash, KeyType)>));
        let stores = crate::paged_remote::answering_client_stores(
            |_call, _key, _key_type| Ok(()),
            answered({
                let armed = armed.clone();
                move |inner, partition, call, key, _key_type| {
                    let write = match (call, *armed.lock().expect("the arming lock")) {
                        (
                            StoreCall::CompareAndSwap,
                            Some((latest_key, status_key, status_type)),
                        ) if latest_key == key => Some((status_key, status_type)),
                        _ => None,
                    };
                    if write.is_some() {
                        *armed.lock().expect("the arming lock") = None;
                    }
                    async move {
                        if let Some((status_key, status_type)) = write {
                            inner
                                .store(partition, status_key, committed, status_type)
                                .await?;
                        }
                        Ok(())
                    }
                }
            }),
        )
        .await;
        let writer = stores.writer.clone();
        store_latest(
            writer.clone(),
            branch,
            Hash::default(),
            previous,
            BranchLatestStatus::Divergent,
        )
        .await
        .expect("stores the previous latest");
        let (latest_key, _) = mutable_key(writer.salt(), LATEST, writer.id, branch);
        let (status_key, status_type) =
            mutable_key(writer.salt(), LATEST_STATUS, writer.id, branch);
        *armed.lock().expect("the arming lock") = Some((latest_key, status_key, status_type));

        store_latest(
            writer.clone(),
            branch,
            previous,
            latest,
            BranchLatestStatus::Convergent,
        )
        .await
        .expect("stores the latest");

        assert_eq!(
            mutable_value(writer, LATEST_STATUS, branch)
                .await
                .expect("loads the status"),
            Some(committed)
        );
    })
    .await;
}

/// A latest whose swap succeeds is stored when the write of the latest history after it fails.
#[tokio::test]
async fn store_latest_succeeds_when_the_latest_history_write_fails() {
    with_execution(async {
        let branch = branch_id(3);
        let refused = Arc::new(Mutex::new(None::<Hash>));
        let stores = crate::paged_remote::hooked_client_stores({
            let refused = refused.clone();
            move |call, key, _key_type| {
                if call == StoreCall::Store
                    && *refused.lock().expect("the refused key") == Some(key)
                {
                    return Err(StoreError::from(Disconnected));
                }
                Ok(())
            }
        })
        .await;
        let writer = stores.writer.clone();
        *refused.lock().expect("the refused key") =
            Some(mutable_key(writer.salt(), LATEST_HISTORY, writer.id, branch).0);

        let stored = store_latest(
            writer.clone(),
            branch,
            Hash::default(),
            revision(4),
            BranchLatestStatus::Divergent,
        )
        .await;

        assert!(stored.is_ok(), "got {stored:?}");
        assert_eq!(
            mutable_value(writer.clone(), LATEST_HISTORY, branch)
                .await
                .expect("loads the history"),
            None
        );
        assert_eq!(load_latest(writer, branch).await.ok(), Some(revision(4)));
    })
    .await;
}

/// Metadata of the branch `id` named `name`, with a branch point.
fn named_metadata(id: BranchId, name: &str) -> lore_revision::metadata::Metadata {
    let mut metadata = lore_revision::metadata::Metadata::new();
    metadata_populate(
        &mut metadata,
        id,
        name,
        default_category(),
        "creator",
        1,
        vec![branch_point(1, 1)],
    )
    .expect("populating the branch's metadata");
    metadata
}

/// A restore of the archived raced branch by another writer.
#[derive(Clone, Copy, Debug)]
enum LaterRestore {
    /// Stopped after its claim of [`SEA`].
    Stopped,
    /// Stopped before its claim of [`SEA`].
    StoppedUnclaimed,
    /// [`LaterRestore::Stopped`], where every later read of a name mapping fails.
    StoppedUnreadable,
    /// [`LaterRestore::Stopped`], where the next read of a name mapping is cancelled.
    StoppedCancelled,
    /// Stopped after its claim of [`OLD`], of the branch named [`SEA`], which maps to it too.
    StoppedUnderOld,
    /// Finished as [`OLD`].
    Finished,
    /// [`LaterRestore::Finished`], then its metadata changed and changed back.
    Edited,
    /// Settled before the archive and claiming [`OLD`] after it, which changes no metadata, then the
    /// metadata changed and changed back.
    LateClaim,
    /// Finished as [`SEA`], and archived by an archive that stopped before it released the name.
    ArchiveStopped,
}

impl LaterRestore {
    /// The names that map to the branch.
    fn claims(self) -> &'static [&'static str] {
        match self {
            Self::StoppedUnclaimed => &[],
            Self::Stopped
            | Self::StoppedUnreadable
            | Self::StoppedCancelled
            | Self::ArchiveStopped => &[SEA],
            Self::StoppedUnderOld => &[OLD, SEA],
            Self::Finished | Self::Edited | Self::LateClaim => &[OLD],
        }
    }

    /// Whether an edit changes the metadata before the archive swaps it, and is undone after.
    fn is_edited(self) -> bool {
        matches!(self, Self::Edited | Self::LateClaim)
    }

    /// The archive's reads of a name mapping that fail, numbered from zero, the one before its first
    /// settle.
    fn failing_reads(self) -> std::ops::Range<usize> {
        match self {
            Self::StoppedUnderOld | Self::Edited | Self::LateClaim => 2..3,
            Self::StoppedUnreadable => 1..3,
            _ => 1..2,
        }
    }
}

/// Writes, through `writer`, the metadata of the raced branch that `later` leaves, and returns its
/// hash, `None` where it changes none.
async fn write_restore_metadata(
    writer: &Arc<RepositoryContext>,
    later: LaterRestore,
) -> Option<Hash> {
    let (named, archived, (entry, value)) = match later {
        LaterRestore::Stopped
        | LaterRestore::StoppedUnclaimed
        | LaterRestore::StoppedCancelled
        | LaterRestore::StoppedUnreadable => (OLD, 1, (RESTORING, Some(SEA))),
        LaterRestore::StoppedUnderOld => (SEA, 1, (RESTORING, Some(OLD))),
        LaterRestore::Finished | LaterRestore::Edited => (OLD, 1, (RESTORED, None)),
        LaterRestore::ArchiveStopped => (SEA, 3, (ARCHIVED, None)),
        LaterRestore::LateClaim => return None,
    };
    let mut metadata = named_metadata(branch_id(RACED), named);
    metadata
        .set_u64(ARCHIVED, archived)
        .expect("sets the archive time");
    match value {
        Some(name) => metadata.set_string(entry, name),
        None => metadata.set_u64(entry, archived.max(2)),
    }
    .expect("sets the restore's entry");
    let stored = metadata.serialize(writer.clone()).await;
    Some(stored.expect("storing the branch's metadata"))
}

/// Writes, through `writer`, branch metadata of `id` named `name` that `entries` extends, each a
/// key and its String value, and returns its hash.
async fn write_branch_metadata(
    writer: &Arc<RepositoryContext>,
    id: BranchId,
    name: &str,
    entries: &[(&str, &str)],
) -> Hash {
    let mut metadata = named_metadata(id, name);
    for (key, value) in entries {
        metadata.set_string(key, value).expect("setting an entry");
    }
    metadata
        .serialize(writer.clone())
        .await
        .expect("storing the branch's metadata")
}

/// Bringing in a branch whose local metadata records a stopped restore settles it: the name the
/// restore claimed maps to nothing, the metadata key holds the remote's hash, and the branch's own
/// name maps to it.
#[tokio::test]
async fn bring_in_record_settles_a_stopped_local_restore() {
    with_execution(async {
        let stores = client_stores().await;
        let id = branch_id(7);
        let stopped =
            write_branch_metadata(&stores.writer, id, CLAIMED_NAME, &[(RESTORING, "bee")]).await;
        mutable_store_metadata(stores.writer.clone(), id, stopped)
            .await
            .expect("storing the branch's local metadata hash");
        claim_name(stores.writer.clone(), "bee", BranchId::default(), id)
            .await
            .expect("the stopped restore claimed its name");
        let remote = write_branch_metadata(&stores.writer, id, CLAIMED_NAME, &[]).await;

        bring_in_record(stores.writer.clone(), id, CLAIMED_NAME, remote, true)
            .await
            .expect("brings the branch in");

        assert_eq!(mapped(&stores.writer, "bee").await, None);
        assert_eq!(mapped(&stores.writer, CLAIMED_NAME).await, Some(id));
        assert_eq!(
            mutable_value(stores.writer.clone(), METADATA, id)
                .await
                .expect("loads the metadata key"),
            Some(remote)
        );
    })
    .await;
}

/// Bringing in a branch whose name another branch with metadata holds fails with
/// `BranchAlreadyExists`, and sets the metadata key back to the value it held.
#[tokio::test]
async fn bring_in_record_sets_its_metadata_back_after_a_lost_claim() {
    with_execution(async {
        let stores = client_stores().await;
        let (id, holder) = (branch_id(7), branch_id(8));
        create_record(
            stores.writer.clone(),
            holder,
            CLAIMED_NAME,
            default_category(),
            "creator",
            1,
            Vec::new(),
            None,
            revision(1),
            BranchLatestStatus::Divergent,
            BranchId::default(),
        )
        .await
        .expect("another branch holds the name");
        let before = write_branch_metadata(&stores.writer, id, "elsewhere", &[]).await;
        mutable_store_metadata(stores.writer.clone(), id, before)
            .await
            .expect("storing the branch's local metadata hash");
        let remote = write_branch_metadata(&stores.writer, id, CLAIMED_NAME, &[]).await;

        let brought = bring_in_record(stores.writer.clone(), id, CLAIMED_NAME, remote, true).await;

        assert!(brought.is_err_and(|err| err.is_branch_already_exists()));
        assert_eq!(mapped(&stores.writer, CLAIMED_NAME).await, Some(holder));
        assert_eq!(
            mutable_value(stores.writer.clone(), METADATA, id)
                .await
                .expect("loads the metadata key"),
            Some(before)
        );
    })
    .await;
}

/// Bringing in a branch without a claim, as of a branch the remote has archived, caches its
/// metadata and maps no name to it.
#[tokio::test]
async fn bring_in_record_without_a_claim_writes_no_name() {
    with_execution(async {
        let stores = client_stores().await;
        let id = branch_id(7);
        let remote = write_branch_metadata(&stores.writer, id, CLAIMED_NAME, &[]).await;

        bring_in_record(stores.writer.clone(), id, CLAIMED_NAME, remote, false)
            .await
            .expect("brings the branch in");

        assert_eq!(mapped(&stores.writer, CLAIMED_NAME).await, None);
        assert_eq!(
            mutable_value(stores.writer.clone(), METADATA, id)
                .await
                .expect("loads the metadata key"),
            Some(remote)
        );
    })
    .await;
}

/// Bringing in a branch whose local metadata key another writer changes after the cache read it
/// fails with `BranchAlreadyExists`, leaves that writer's value, and claims no name.
#[tokio::test]
async fn bring_in_record_keeps_metadata_another_writer_stored_after_its_read() {
    Box::pin(with_execution(async {
        let armed = ArmedWrite::default();
        let stores = crate::paged_remote::answering_client_stores(
            |_call, _key, _key_type| Ok(()),
            writing_after_its_load(armed.clone()),
        )
        .await;
        let id = branch_id(7);
        let before = write_branch_metadata(&stores.writer, id, "elsewhere", &[]).await;
        mutable_store_metadata(stores.writer.clone(), id, before)
            .await
            .expect("storing the branch's local metadata hash");
        let other = write_branch_metadata(&stores.writer, id, "other", &[]).await;
        let remote = write_branch_metadata(&stores.writer, id, CLAIMED_NAME, &[]).await;
        let (key, _key_type) = mutable_key(stores.writer.salt(), METADATA, stores.writer.id, id);
        *armed.lock().expect("the arming lock") = Some((key, other));

        let brought = bring_in_record(stores.writer.clone(), id, CLAIMED_NAME, remote, true).await;

        assert!(brought.is_err_and(|err| err.is_branch_already_exists()));
        assert_eq!(
            mutable_value(stores.writer.clone(), METADATA, id)
                .await
                .expect("loads the metadata key"),
            Some(other)
        );
        assert_eq!(mapped(&stores.writer, CLAIMED_NAME).await, None);
    }))
    .await;
}

/// A branch's metadata names its scope by an id under `scope`, and the default scope of its
/// repository by holding none. `recorded_scope`, `scope` and the branch's descriptive fields read
/// the value as a branch name mapping's value is read: its first 16 bytes, whatever its type, are
/// the id, and a shorter value, or 16 zero bytes, records none.
#[tokio::test]
async fn the_scope_reads_from_the_metadata_or_is_the_default() {
    use lore_revision::branch::recorded_scope;
    use lore_revision::metadata::Metadata;
    use lore_revision::metadata::MetadataType;
    use lore_revision::scope::ScopeId;

    with_execution(async {
        let stores = client_stores().await;
        let writer = &stores.writer;
        let id = branch_id(1);
        store_scoped_metadata(writer, id, None).await;
        let default = lore_revision::scope::default_scope_id(writer.id);
        let binary = MetadataType::Binary;
        let cases = [
            ("no value", None, None),
            (
                "an id",
                Some((&[5u8; 16][..], binary)),
                Some(ScopeId::from([5u8; 16])),
            ),
            (
                "a longer value",
                Some((&[6u8; 20][..], binary)),
                Some(ScopeId::from([6u8; 16])),
            ),
            ("a shorter value", Some((&[5u8; 15][..], binary)), None),
            ("zero", Some((&[0u8; 16][..], binary)), None),
            (
                "a string",
                Some((&b"sixteen-byte-str"[..], MetadataType::String)),
                Some(ScopeId::from(*b"sixteen-byte-str")),
            ),
        ];
        for (name, value, expected) in cases {
            let mut metadata = Metadata::new();
            if let Some((value, value_type)) = value {
                metadata
                    .set_typed(SCOPE, value, value_type)
                    .expect("set scope");
            }
            let fields = lore_revision::branch::branch_metadata(writer.clone(), id, &metadata)
                .await
                .expect("reading the descriptive fields");

            assert_eq!(
                (
                    recorded_scope(&metadata).ok(),
                    scope(&metadata, writer.id).ok(),
                    fields.scope
                ),
                (Some(expected), Some(expected.unwrap_or(default)), expected),
                "{name}"
            );
        }
    })
    .await;
}

/// Stores local metadata of branch `id` of `writer`, recording `scope` where it is set.
async fn store_scoped_metadata(
    writer: &Arc<RepositoryContext>,
    id: BranchId,
    scope: Option<lore_revision::scope::ScopeId>,
) {
    store_local_metadata(writer, id, Vec::new(), scope).await;
}

/// The stack of `branches`, parent first.
fn stack_of(branches: &[BranchId]) -> Vec<BranchPoint> {
    branches
        .iter()
        .map(|&branch| BranchPoint {
            branch,
            revision: revision(1),
        })
        .collect()
}

/// The scope a branch inherits as the local store knows it is that of the nearest branch of its
/// stack whose local metadata records one, a branch the instance has synchronized with the remote
/// included. A synchronized branch whose metadata records none answers the default scope and ends
/// the walk, and a branch the remote doesn't hold yet is passed over. Where no branch answers, the
/// scope is the default.
#[tokio::test]
async fn the_local_inherited_scope_is_the_nearest_the_local_store_knows() {
    with_execution(async {
        let stores = client_stores().await;
        let writer = &stores.writer;
        let scoped = lore_revision::scope::ScopeId::from([9u8; 16]);
        let default = lore_revision::scope::default_scope_id(writer.id);
        let (recorded, synced, unpushed, grandparent, recorded_synced) = (
            branch_id(1),
            branch_id(2),
            branch_id(3),
            branch_id(4),
            branch_id(6),
        );
        store_scoped_metadata(writer, recorded, Some(scoped)).await;
        store_scoped_metadata(writer, synced, None).await;
        store_last_sync(writer.clone(), synced, revision(1)).await;
        store_scoped_metadata(writer, unpushed, None).await;
        store_scoped_metadata(writer, grandparent, Some(scoped)).await;
        store_scoped_metadata(writer, recorded_synced, Some(scoped)).await;
        store_last_sync(writer.clone(), recorded_synced, revision(1)).await;

        let cases = [
            (
                "a parent that records a scope",
                vec![recorded, synced],
                scoped,
            ),
            (
                "a parent on the remote that records a scope",
                vec![recorded_synced, synced],
                scoped,
            ),
            ("a parent on the remote", vec![synced, grandparent], default),
            (
                "a parent not on the remote",
                vec![unpushed, grandparent],
                scoped,
            ),
            (
                "a parent without metadata",
                vec![branch_id(5), grandparent],
                scoped,
            ),
            ("no branch that answers", vec![unpushed], default),
            ("an empty stack", vec![], default),
        ];
        for (name, stack, expected) in cases {
            let inherited = local_inherited_scope(writer.clone(), &stack_of(&stack)).await;
            assert_eq!(inherited.ok(), Some(expected), "{name}");
        }
    })
    .await;
}

/// The walk reads no further than [`INHERITED_SCOPE_PROBES`] branches: a scope recorded past them
/// leaves the default scope, and one recorded at the last of them answers.
#[tokio::test]
async fn the_local_inherited_scope_reads_no_more_than_the_probe_bound() {
    with_execution(async {
        let stores = client_stores().await;
        let writer = &stores.writer;
        let scoped = lore_revision::scope::ScopeId::from([9u8; 16]);
        let last = branch_id(200);
        store_scoped_metadata(writer, last, Some(scoped)).await;
        let unknown: Vec<BranchId> = (0..INHERITED_SCOPE_PROBES)
            .map(|index| BranchId::from([index as u8 + 1; 16]))
            .collect();

        let past = [unknown.as_slice(), &[last]].concat();
        let within = [&unknown[1..], &[last]].concat();

        assert_eq!(
            local_inherited_scope(writer.clone(), &stack_of(&past))
                .await
                .ok(),
            Some(lore_revision::scope::default_scope_id(writer.id))
        );
        assert_eq!(
            local_inherited_scope(writer.clone(), &stack_of(&within))
                .await
                .ok(),
            Some(scoped)
        );
    })
    .await;
}

/// A branch's own scope, as the local store knows it, comes before the one it inherits: its
/// recorded scope, whether or not the remote holds it, or the default scope once the remote holds
/// it, and otherwise the scope of its stack, marked inherited.
#[tokio::test]
async fn the_local_scope_of_a_branch_is_its_own_before_the_inherited_one() {
    with_execution(async {
        let stores = client_stores().await;
        let writer = &stores.writer;
        let scoped = lore_revision::scope::ScopeId::from([9u8; 16]);
        let default = lore_revision::scope::default_scope_id(writer.id);
        let (named, pushed, unpushed, parent, named_pushed) = (
            branch_id(1),
            branch_id(2),
            branch_id(3),
            branch_id(4),
            branch_id(5),
        );
        store_scoped_metadata(writer, named, Some(default)).await;
        store_scoped_metadata(writer, pushed, None).await;
        store_last_sync(writer.clone(), pushed, revision(1)).await;
        store_scoped_metadata(writer, unpushed, None).await;
        store_scoped_metadata(writer, parent, Some(scoped)).await;
        store_scoped_metadata(writer, named_pushed, Some(scoped)).await;
        store_last_sync(writer.clone(), named_pushed, revision(1)).await;
        let stack = stack_of(&[parent]);

        for (branch, expected) in [
            (named, (default, false)),
            (pushed, (default, false)),
            (unpushed, (scoped, true)),
            (named_pushed, (scoped, false)),
        ] {
            assert_eq!(
                scope_report::local_scope(writer.clone(), branch, &stack)
                    .await
                    .ok(),
                Some(expected),
                "{branch}"
            );
        }
    })
    .await;
}

/// A create off a branch whose stack holds a branch with metadata the local store fails to read
/// creates the branch, and a branch info answers it, and neither sends `BranchScope`: the scope the
/// branch inherits is unknown.
#[tokio::test]
async fn a_scope_the_local_store_fails_to_read_fails_neither_create_nor_info() {
    let ((created, info, child), events) = recorded(
        LoreGlobalArgs::default(),
        Box::pin(async {
            let (repository, _tempdir) = committed_repository("", &[]).await;
            let main = load_name_to_id(repository.clone(), "main")
                .await
                .expect("the default branch's name maps to it");
            create_branch_on_instance(&repository, "parent", None, "", false)
                .await
                .expect("the parent is created");
            store_unreadable_metadata(&repository, main).await;

            let created = create_branch_on_instance(&repository, "child", None, "", false).await;
            let info =
                lore_revision::branch::info::info_boxed(repository.clone(), "child".to_string())
                    .await;
            let child = load_name_to_id(repository.clone(), "child").await.ok();
            (created.is_ok(), info.is_ok(), child)
        }),
    )
    .await;

    let child = child.expect("the child's name maps to it");
    let sent =
        |of_child: &dyn Fn(&LoreEvent) -> bool| events.iter().filter(|e| of_child(e)).count();
    assert_eq!(
        (
            created,
            info,
            sent(
                &|event| matches!(event, LoreEvent::BranchCreate(data) if data.name.as_str() == "child")
            ),
            sent(&|event| matches!(event, LoreEvent::BranchInfo(data) if data.id == child)),
            sent(&|event| matches!(event, LoreEvent::BranchScope(data) if data.branch == child)),
        ),
        (true, true, 1, 1, 0)
    );
}

/// A new branch's record holds the scope it is created in, the default scope included, and no
/// scope where the create names none.
#[tokio::test]
async fn a_created_record_holds_the_scope_it_names_the_default_included() {
    with_execution(async {
        let stores = client_stores().await;
        let default = lore_revision::scope::default_scope_id(stores.writer.id);
        for (byte, scope) in [(1u8, Some(default)), (2, None)] {
            let id = branch_id(byte);
            create_record(
                stores.writer.clone(),
                id,
                &format!("scoped-{byte}"),
                default_category(),
                "creator",
                1,
                Vec::new(),
                scope,
                revision(1),
                BranchLatestStatus::Divergent,
                BranchId::default(),
            )
            .await
            .expect("creating the branch");
            let (_, metadata) = local_metadata(stores.writer.clone(), id)
                .await
                .expect("reading the branch's metadata")
                .expect("the branch has metadata");
            assert_eq!(recorded_scope(&metadata).ok(), Some(scope), "{scope:?}");
        }
    })
    .await;
}

/// With `--offline`, `protect` and `unprotect` fail with `NoRemote` and leave the branch metadata
/// unchanged.
#[tokio::test]
async fn offline_protect_and_unprotect_fail_with_no_remote() {
    let repository = Box::pin(with_execution(async {
        let repository = null_repository().await;
        let branch = branch_id(1);
        create_root(&repository, branch, CLAIMED_NAME)
            .await
            .expect("creating the branch");
        repository
    }))
    .await;
    let branch = branch_id(1);

    let globals = LoreGlobalArgs::default().set_offline();
    Box::pin(LORE_CONTEXT.scope(test_execution_with(globals), async {
        let protect_err = protect(repository.clone(), branch)
            .await
            .expect_err("offline protect must fail");
        assert!(
            protect_err.is_no_remote(),
            "offline protect must fail with NoRemote, got {protect_err:?}"
        );
        let metadata = lore_revision::branch::metadata(repository.clone(), branch)
            .await
            .expect("reading branch metadata");
        assert!(
            !protected(&metadata),
            "offline protect must not mark the branch protected"
        );
    }))
    .await;

    Box::pin(with_execution(async {
        protect(repository.clone(), branch)
            .await
            .expect("protecting the branch");
    }))
    .await;

    Box::pin(LORE_CONTEXT.scope(
        test_execution_with(LoreGlobalArgs::default().set_offline()),
        async {
            let unprotect_err = unprotect(repository.clone(), branch)
                .await
                .expect_err("offline unprotect must fail");
            assert!(
                unprotect_err.is_no_remote(),
                "offline unprotect must fail with NoRemote, got {unprotect_err:?}"
            );
            let metadata = lore_revision::branch::metadata(repository.clone(), branch)
                .await
                .expect("reading branch metadata");
            assert!(
                protected(&metadata),
                "offline unprotect must leave the branch protected"
            );
        },
    ))
    .await;
}

/// A remote connect failure fails `protect` and `unprotect` with that error instead of falling
/// back to a local-only metadata write.
#[tokio::test]
async fn protect_and_unprotect_propagate_remote_connect_failure() {
    Box::pin(with_execution(async {
        let stores = client_stores().await;
        let branch = branch_id(1);
        create_root(&stores.writer, branch, CLAIMED_NAME)
            .await
            .expect("creating the branch");
        let repository = Arc::new(
            RepositoryContext::new(
                crate::helper::RepositoryContextCreationArgsExt::with_remote(
                    crate::helper::RepositoryContextCreationArgsExt::with_id(
                        crate::helper::default_repository_creation_args(
                            stores.immutable.clone(),
                            stores.mutable.clone(),
                        ),
                        stores.writer.id,
                    ),
                    Err(ProtocolError::from(Disconnected)),
                ),
            )
            .with_write_token(in_memory::token()),
        );

        let protect_err = protect(repository.clone(), branch)
            .await
            .expect_err("failed remote connect must fail protect");
        assert!(
            protect_err.is_disconnected(),
            "expected Disconnected, got {protect_err:?}"
        );
        let metadata = lore_revision::branch::metadata(stores.writer.clone(), branch)
            .await
            .expect("reading branch metadata");
        assert!(
            !protected(&metadata),
            "failed remote protect must not mark the branch protected"
        );

        protect(stores.writer.clone(), branch)
            .await
            .expect("protecting the branch directly in local store");

        let unprotect_err = unprotect(repository, branch)
            .await
            .expect_err("failed remote connect must fail unprotect");
        assert!(
            unprotect_err.is_disconnected(),
            "expected Disconnected, got {unprotect_err:?}"
        );
        let metadata = lore_revision::branch::metadata(stores.writer.clone(), branch)
            .await
            .expect("reading branch metadata");
        assert!(
            protected(&metadata),
            "failed remote unprotect must leave the branch protected"
        );
    }))
    .await;
}

/// `merge into` refuses as `BranchAdvanced` a target whose latest revision the current branch's
/// history holds neither as a merged parent nor as the parent it was made on, whether the walk
/// stops at the branch point or at the first revision, and accepts a target that history holds.
#[tokio::test]
async fn a_merge_into_refuses_a_target_this_branch_has_not_merged() {
    let (immutable, mutable, execution) = crate::helper::test_store_create()
        .await
        .expect("creating the stores");
    LORE_CONTEXT
        .scope(execution, async move {
            let repository = in_memory::repository(immutable, mutable);
            let line = commit_line(&repository, "line", Hash::default(), 3).await;
            let (first, second, last) = (line[0].0, line[1].0, line[2].0);
            let unmerged = commit_line(&repository, "target", first, 1).await[0].0;
            let refuse = async |target, branch_point| {
                lore_revision::branch::merge::refuse_unmerged_target(
                    &repository,
                    in_memory::branch_id(),
                    last,
                    target,
                    branch_point,
                )
                .await
            };

            let held = refuse(second, first).await;
            assert!(held.is_ok(), "{held:?}");
            for branch_point in [second, unmerged] {
                let refused = refuse(unmerged, branch_point).await;
                assert!(
                    refused.as_ref().is_err_and(|err| err.is_branch_advanced()),
                    "{refused:?}"
                );
            }
        })
        .await;
}

/// A context over the stores of `repository`, with no remote, whose local reads are `local_reads`
/// and whose reads of the blob `hash` names answer as `fault` says.
async fn with_blob_fault(
    repository: &Arc<RepositoryContext>,
    hash: Hash,
    fault: ReadFault,
    local_reads: LocalReads,
) -> Arc<RepositoryContext> {
    let immutable = fault
        .apply(
            repository.immutable_store(),
            repository.id,
            Address::zero_context_hash(hash),
        )
        .await;
    let mut context = RepositoryContext::new_null_context(
        immutable,
        repository
            .try_mutable_store_arc()
            .expect("a null context holds a write token"),
        allow_all_repositories(),
    );
    context.local_reads = local_reads;
    Arc::new(context)
}

/// A client's context over the stores of `repository`, whose local store lacks the blob `hash` names
/// and whose remote can't be reached.
async fn with_blob_at_an_unreachable_remote(
    repository: &Arc<RepositoryContext>,
    hash: Hash,
) -> Arc<RepositoryContext> {
    let immutable = ReadFault::Absent
        .apply(
            repository.immutable_store(),
            repository.id,
            Address::zero_context_hash(hash),
        )
        .await;
    Arc::new(
        RepositoryContext::new_with_state(
            None,
            immutable,
            repository
                .try_mutable_store_arc()
                .expect("a null context holds a write token"),
            repository.id,
            lore_revision::instance::InstanceId::default(),
            lore_revision::repository::RemoteState::Failed(ProtocolError::from(Disconnected)),
            Arc::default(),
            None,
        )
        .with_write_token(in_memory::token()),
    )
}

/// Each of `cases` with the local reads of a server's context, then with those of a client's.
fn with_each_local_reads<T: Copy>(
    cases: impl IntoIterator<Item = T>,
) -> impl Iterator<Item = (T, LocalReads)> {
    cases
        .into_iter()
        .flat_map(|case| [(case, LocalReads::Strict), (case, LocalReads::Probe)])
}

/// A context over the stores of `repository`, whose loads of the keys `fails` takes fail with an
/// internal error.
fn with_failing_loads(
    repository: &Arc<RepositoryContext>,
    fails: impl Fn(Hash, KeyType) -> bool + Send + Sync + 'static,
) -> Arc<RepositoryContext> {
    Arc::new(RepositoryContext::new_null_context(
        repository.immutable_store(),
        HookedStore::wrap(
            repository
                .try_mutable_store_arc()
                .expect("a null context holds a write token"),
            move |call, key, key_type| {
                if call == StoreCall::Load && fails(key, key_type) {
                    return Err(StoreError::internal("a load the test fails"));
                }
                Ok(())
            },
            None,
        ),
        allow_all_repositories(),
    ))
}

/// An archive of a live branch whose metadata key or blob fails to read, or whose blob is damaged,
/// fails with that error rather than as a branch that doesn't exist, and the branch stays live. One
/// whose blob the store lacks fails as `AddressNotFound`.
#[tokio::test]
async fn an_archive_whose_branch_metadata_fails_to_read_fails_with_the_reads_error() {
    Box::pin(with_execution(async {
        for (fault, local_reads) in with_each_local_reads([
            None,
            Some(ReadFault::Failed),
            Some(ReadFault::Damaged),
            Some(ReadFault::Absent),
        ]) {
            let repository = null_repository().await;
            create_on(
                &repository,
                branch_id(2),
                "feature",
                vec![branch_point(9, 9)],
            )
            .await
            .expect("the branch is created");
            let metadata = metadata_hash(repository.clone(), branch_id(2))
                .await
                .expect("the branch has metadata");
            let reader = match fault {
                None => with_failing_loads(&repository, |_, key_type| {
                    key_type == KeyType::BranchMetadata
                }),
                Some(fault) => with_blob_fault(&repository, metadata, fault, local_reads).await,
            };

            let archived = archive_local(reader, branch_id(2)).await;

            let absent = fault == Some(ReadFault::Absent);
            assert!(
                archived.as_ref().is_err_and(|err| if absent {
                    err.is_address_not_found()
                } else {
                    err.is_internal()
                }),
                "{fault:?}, {local_reads:?}: got {archived:?}"
            );
            assert_eq!(
                mapped(&repository, "feature").await,
                Some(branch_id(2)),
                "{fault:?}"
            );
        }
    }))
    .await;
}

/// An archive of the default branch, one with a branch point, is refused as `DeleteDefault`. Where
/// the repository's metadata key or blob fails to read, or its blob is damaged, the archive fails
/// with that error, and the branch stays live. Where the store lacks the blob, the repository names
/// no default branch, and the branch archives.
#[tokio::test]
async fn an_archive_whose_default_branch_read_fails_archives_nothing() {
    use lore_revision::repository;

    Box::pin(with_execution(async {
        for ((shape, fault), local_reads) in with_each_local_reads([
            ("a failing key", None),
            ("a failing blob", Some(ReadFault::Failed)),
            ("a damaged blob", Some(ReadFault::Damaged)),
            ("a missing blob", Some(ReadFault::Absent)),
        ]) {
            let repository = null_repository().await;
            create_on(&repository, branch_id(2), "trunk", vec![branch_point(9, 9)])
                .await
                .expect("the branch is created");
            let metadata = repository::metadata_store(
                repository.clone(),
                repository::RepositoryMetadata {
                    default_branch: branch_id(2),
                    ..Default::default()
                },
            )
            .await
            .expect("the repository metadata is written");
            repository::metadata_store_hash(repository.clone(), metadata)
                .await
                .expect("the repository metadata key is written");
            let reader = match fault {
                None => with_failing_loads(&repository, |_, key_type| {
                    key_type == KeyType::RepositoryMetadata
                }),
                Some(fault) => with_blob_fault(&repository, metadata, fault, local_reads).await,
            };

            if fault != Some(ReadFault::Damaged) {
                let refused = archive_local(repository.clone(), branch_id(2)).await;
                assert!(
                    refused.as_ref().is_err_and(BranchError::is_delete_default),
                    "{shape}: got {refused:?}"
                );
            }
            let archived = archive_local(reader, branch_id(2)).await;

            if fault == Some(ReadFault::Absent) {
                assert_eq!(archived.ok(), Some(Archived::Now), "{shape}");
                assert_eq!(mapped(&repository, "trunk").await, None, "{shape}");
            } else {
                assert!(
                    archived.as_ref().is_err_and(BranchError::is_internal),
                    "{shape}, {local_reads:?}: got {archived:?}"
                );
                assert_eq!(
                    mapped(&repository, "trunk").await,
                    Some(branch_id(2)),
                    "{shape}"
                );
            }
        }
    }))
    .await;
}

/// What the repository's metadata says of its default branch decides whether a branch with a branch
/// point archives: metadata that names it refuses the archive, whatever else it lacks, metadata
/// that names none refuses nothing, and a value that isn't a branch fails the archive.
#[tokio::test]
async fn an_archive_reads_only_the_default_branch_of_the_repository_metadata() {
    use lore_revision::repository;

    Box::pin(with_execution(async {
        for (default_branch, archives) in [
            (Some(&branch_id(2).data()[..]), false),
            (Some(&b"not a branch"[..]), false),
            (None, true),
        ] {
            let repository = null_repository().await;
            create_on(&repository, branch_id(2), "trunk", vec![branch_point(9, 9)])
                .await
                .expect("the branch is created");
            let mut metadata = lore_revision::metadata::Metadata::new();
            metadata
                .set_string(repository::DESCRIPTION, "no name")
                .expect("setting the description");
            if let Some(value) = default_branch {
                metadata
                    .set_binary(repository::DEFAULT_BRANCH, value)
                    .expect("setting the default branch");
            }
            let metadata = metadata
                .serialize(repository.clone())
                .await
                .expect("the repository metadata is written");
            repository::metadata_store_hash(repository.clone(), metadata)
                .await
                .expect("the repository metadata key is written");

            let archived = archive_local(repository.clone(), branch_id(2)).await;

            assert_eq!(
                archived.is_ok(),
                archives,
                "{default_branch:?}: {archived:?}"
            );
            if let Err(refused) = archived {
                let named = default_branch == Some(branch_id(2).data());
                assert_eq!(refused.is_delete_default(), named, "{refused:?}");
            }
            assert_eq!(mapped(&repository, "trunk").await.is_none(), archives);
        }
    }))
    .await;
}

/// A create off a personal branch whose metadata key or blob fails to read, or whose blob is
/// damaged, fails with that error and creates nothing, as whether the parent is personal isn't
/// known. A parent whose blob the store lacks is taken as it is.
#[tokio::test]
async fn a_create_whose_parent_metadata_fails_to_read_creates_nothing() {
    Box::pin(with_execution(async {
        for (fault, local_reads) in with_each_local_reads([
            None,
            Some(ReadFault::Failed),
            Some(ReadFault::Damaged),
            Some(ReadFault::Absent),
        ]) {
            let repository = null_repository().await;
            create(
                repository.clone(),
                &in_memory::token(),
                branch_id(1),
                "personal",
                personal_category(),
                "creator",
                1,
                Vec::new(),
                false,
                false,
            )
            .await
            .expect("the personal branch is created");
            let metadata = metadata_hash(repository.clone(), branch_id(1))
                .await
                .expect("the parent has metadata");
            let reader = match fault {
                None => {
                    let parent_key =
                        mutable_key(SALT_LORE, METADATA, repository.id, branch_id(1)).0;
                    with_failing_loads(&repository, move |key, _| key == parent_key)
                }
                Some(fault) => with_blob_fault(&repository, metadata, fault, local_reads).await,
            };

            let stack = vec![branch_point(1, 1)];
            let created = create_on(&reader, branch_id(2), CLAIMED_NAME, stack).await;

            if fault == Some(ReadFault::Absent) {
                assert_eq!(created.ok(), Some(branch_id(2)));
                continue;
            }
            assert!(
                created.as_ref().is_err_and(BranchError::is_internal),
                "{fault:?}, {local_reads:?}: got {created:?}"
            );
            assert_eq!(mapped(&repository, CLAIMED_NAME).await, None, "{fault:?}");
            assert_eq!(
                mutable_value(repository.clone(), METADATA, branch_id(2))
                    .await
                    .ok(),
                Some(None),
                "{fault:?}"
            );
        }
    }))
    .await;
}

/// An archive and a create whose check needs metadata the local store lacks fail as the remote
/// does where it can't be reached, and change nothing.
#[tokio::test]
async fn a_check_whose_metadata_an_unreachable_remote_holds_fails() {
    use lore_revision::repository;

    Box::pin(with_execution(async {
        let repository = null_repository().await;
        create_on(&repository, branch_id(2), "trunk", vec![branch_point(9, 9)])
            .await
            .expect("the branch is created");
        let of_repository = repository::metadata_store(
            repository.clone(),
            repository::RepositoryMetadata {
                default_branch: branch_id(2),
                ..Default::default()
            },
        )
        .await
        .expect("the repository metadata is written");
        repository::metadata_store_hash(repository.clone(), of_repository)
            .await
            .expect("the repository metadata key is written");
        let of_branch = metadata_hash(repository.clone(), branch_id(2))
            .await
            .expect("the branch has metadata");

        for lacking in [of_repository, of_branch] {
            let reader = with_blob_at_an_unreachable_remote(&repository, lacking).await;
            let archived = archive_local(reader, branch_id(2)).await;
            assert!(
                archived.as_ref().is_err_and(|err| err.is_disconnected()),
                "{archived:?}"
            );
            assert_eq!(mapped(&repository, "trunk").await, Some(branch_id(2)));
        }

        let reader = with_blob_at_an_unreachable_remote(&repository, of_branch).await;
        let stack = vec![branch_point(2, 1)];
        let created = create_on(&reader, branch_id(3), CLAIMED_NAME, stack).await;
        assert!(
            created.as_ref().is_err_and(|err| err.is_disconnected()),
            "{created:?}"
        );
        assert_eq!(mapped(&repository, CLAIMED_NAME).await, None);
    }))
    .await;
}

/// The latest revision of a branch that has none is zero where the branch has metadata, and fails
/// where the read that tells whether it does fails, rather than as a branch that doesn't exist.
#[tokio::test]
async fn a_missing_latest_whose_metadata_key_fails_to_read_fails() {
    Box::pin(with_execution(async {
        let repository = null_repository().await;
        create_on(&repository, branch_id(2), "empty", Vec::new())
            .await
            .expect("the branch is created");

        let latest = load_latest(repository.clone(), branch_id(2)).await;
        let failing = with_failing_loads(&repository, |_, key_type| {
            key_type == KeyType::BranchMetadata
        });
        let failed = load_latest(failing, branch_id(2)).await;

        assert_eq!(latest.ok(), Some(Hash::default()));
        assert!(
            failed.as_ref().is_err_and(BranchError::is_internal),
            "got {failed:?}"
        );
    }))
    .await;
}
