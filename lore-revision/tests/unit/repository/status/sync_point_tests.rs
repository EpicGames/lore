// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
//! The answers of the sync-point search of status over a line only the remote holds, and the
//! requests it makes.

use std::sync::Arc;

use lore_base::runtime::LORE_CONTEXT;
use lore_base::types::Address;
use lore_base::types::BranchId;
use lore_base::types::Hash;
use lore_revision::find::PAGES_AHEAD;
use lore_revision::repository::RepositoryContext;
use lore_revision::repository::status::MERGED_BATCH_LIMIT;
use lore_revision::repository::status::StatusError;
use lore_revision::repository::status::last_merged_from_parent;
use tokio::sync::Notify;

use crate::helper::cancellable_test_execution;
use crate::helper::setup_test_execution;
use crate::helper::test_execution_with;
use crate::immutable::serving::Serving;
use crate::immutable::serving::ServingStorage;
use crate::immutable::serving::serving_remote;
use crate::immutable::serving::until;
use crate::paged_remote::Anchor;
use crate::paged_remote::ClientStores;
use crate::paged_remote::PagedRemote;
use crate::paged_remote::RemoteRevision;
use crate::paged_remote::Request;
use crate::paged_remote::Requests;
use crate::paged_remote::client_on_storage;
use crate::paged_remote::client_stores;
use crate::paged_remote::next_line;
use crate::paged_remote::numbered_metadata;
use crate::paged_remote::remote_merge_in;
use crate::paged_remote::span;

/// The branch of the line the search walks.
fn branch() -> BranchId {
    BranchId::from([7; 16])
}
/// The branch [`branch`] was created from.
fn parent() -> BranchId {
    BranchId::from([8; 16])
}
/// Another branch merged into [`branch`].
fn other() -> BranchId {
    BranchId::from([9; 16])
}

/// How many revisions a [`MergingLine::new`] holds.
const COUNT: u64 = 1000;

/// A line of revisions of [`branch`] numbered from 1, oldest first, and the revisions merged into
/// it, which only the remote holds. Revision 1 is the branch point.
struct MergingLine {
    line: Vec<RemoteRevision>,
    /// The other parent of each merge, by the number of the merge.
    merged: Vec<(u64, Hash)>,
    /// The metadata hash of each revision merged in.
    merged_metadata: Vec<Hash>,
    /// The metadata hash of every revision of the line.
    line_metadata: Hash,
    remote: Arc<PagedRemote>,
    requests: Arc<Requests>,
    storage: Arc<ServingStorage>,
    client: Arc<RepositoryContext>,
    _stores: ClientStores,
}

/// The hash of [`numbered_metadata`] of `branch`, `line` and `number`, written to the local store
/// of `writer`.
async fn metadata_of(
    writer: &Arc<RepositoryContext>,
    branch: BranchId,
    line: u64,
    number: u64,
) -> Hash {
    numbered_metadata(branch, line, number)
        .serialize_local(writer.clone())
        .await
        .expect("writing the metadata")
}

/// What a remote of a [`MergingLine`] lacks of a revision numbered `n`: the state of the line's
/// revision, or the state or the metadata of the revision its merge merged in.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Missing {
    Line,
    State,
    Metadata,
}

impl MergingLine {
    /// A line of [`COUNT`] revisions whose revision numbered `n`, the branch point included,
    /// merges in the revision numbered `n - 1` of the branch `merge_from(n)` answers, if any. The
    /// remote lists the line from any revision by hash signature, a hundred revisions a page, and
    /// by revision number the page of a hundred revisions that holds it, and serves the states and
    /// metadata of the line and of the revisions merged in. Every request is recorded.
    async fn new(merge_from: impl Fn(u64) -> Option<BranchId>) -> Self {
        Self::missing(merge_from, &[]).await
    }

    /// [`Self::new`] with a line of `count` revisions.
    async fn of(count: u64, merge_from: impl Fn(u64) -> Option<BranchId>) -> Self {
        Self::serving(count, merge_from, &[], None, None).await
    }

    /// A line where every revision is a merge, from the parent branch at revision 900 and below
    /// and from another branch above, whose remote cancels `call` where asked for the page of
    /// revision 900 by hash signature.
    async fn cancelling(call: lore_revision::runtime::Cancellation) -> Self {
        let merge_from = |number| Some(if number <= 900 { parent() } else { other() });
        Self::serving(COUNT, merge_from, &[], Some(call), None).await
    }

    /// [`Self::new`], whose remote lacks what `missing` names of the revisions it numbers.
    async fn missing(
        merge_from: impl Fn(u64) -> Option<BranchId>,
        missing: &[(u64, Missing)],
    ) -> Self {
        Self::serving(COUNT, merge_from, missing, None, None).await
    }

    /// [`Self::missing`], whose remote holds the first get of the metadata of the revision the
    /// merge numbered `number` merged in until `released` is notified.
    async fn holding(
        merge_from: impl Fn(u64) -> Option<BranchId>,
        missing: &[(u64, Missing)],
        number: u64,
        released: Arc<Notify>,
    ) -> Self {
        Self::serving(COUNT, merge_from, missing, None, Some((number, released))).await
    }

    /// [`Self::missing`] with a line of `count` revisions, whose remote cancels `cancelling`, if
    /// any, where asked for the page of revision 900 by hash signature, and holds the first get of
    /// the metadata of the revision merged in at the merge `held` numbers, if any, until its notify
    /// is notified.
    async fn serving(
        count: u64,
        merge_from: impl Fn(u64) -> Option<BranchId>,
        missing: &[(u64, Missing)],
        cancelling: Option<lore_revision::runtime::Cancellation>,
        held: Option<(u64, Arc<Notify>)>,
    ) -> Self {
        let line_id = next_line();
        let source = client_stores().await;
        let line_metadata = metadata_of(&source.writer, branch(), line_id, 0).await;
        let scratch = crate::branch::null_repository().await;
        let written = |number: u64, part: Missing| {
            if missing.contains(&(number, part)) {
                &scratch
            } else {
                &source.writer
            }
        };
        let mut line: Vec<RemoteRevision> = Vec::with_capacity(count as usize);
        let mut merged = Vec::new();
        let mut merged_metadata = Vec::new();
        for number in 1..=count {
            let parent = line.last().map_or(Hash::default(), |below| below.signature);
            let mut other = Hash::default();
            if let Some(from) = merge_from(number) {
                let metadata =
                    metadata_of(written(number, Missing::Metadata), from, line_id, number).await;
                other = remote_merge_in(
                    written(number, Missing::State),
                    number - 1,
                    [Hash::default(); 2],
                    metadata,
                )
                .await
                .signature;
                merged.push((number, other));
                merged_metadata.push(metadata);
            }
            line.push(
                remote_merge_in(
                    written(number, Missing::Line),
                    number,
                    [parent, other],
                    line_metadata,
                )
                .await,
            );
        }

        let requests = Arc::new(Requests::default());
        let mut remote = PagedRemote::new(branch(), line[line.len() - 1].signature)
            .holding(
                line.iter()
                    .zip(1..)
                    .filter(|&(_, number)| !missing.contains(&(number, Missing::Line)))
                    .map(|(revision, _)| revision),
            )
            .recording(requests.clone());
        for number in 1..=count {
            let top = number.div_ceil(100) * 100;
            remote = remote
                .page(
                    Anchor::Signature(line[number as usize - 1].signature),
                    span(&line, number, number.saturating_sub(99).max(1)),
                    Hash::default(),
                )
                .page(
                    Anchor::Number(number),
                    span(&line, top, top - 99),
                    Hash::default(),
                );
        }
        if let Some(call) = cancelling {
            remote = remote.cancelling(Anchor::Signature(line[899].signature), call);
        }
        let remote = Arc::new(remote);
        let mut serving = Serving::recording(requests.clone());
        if let Some((number, released)) = held {
            let hash = merged
                .iter()
                .position(|(merge, _)| *merge == number)
                .map(|index| merged_metadata[index])
                .expect("a merge of the line");
            serving = serving.held(hash, released);
        }
        let storage = serving_remote(&source.writer, serving);
        let stores = client_stores().await;
        let client = client_on_storage(&stores, remote.clone(), vec![storage.clone()]);
        Self {
            line,
            merged,
            merged_metadata,
            line_metadata,
            remote,
            requests,
            storage,
            client,
            _stores: stores,
        }
    }

    /// The search from the line's newest revision.
    async fn search(&self) -> Hash {
        self.try_search().await.expect("the search reads the line")
    }

    /// [`Self::search`], answering its failure.
    async fn try_search(&self) -> Result<Hash, StatusError> {
        last_merged_from_parent(
            &self.client,
            self.line[self.line.len() - 1].signature,
            self.line[0].signature,
            parent(),
        )
        .await
    }

    /// The other parent of the merge numbered `number`.
    fn merged_at(&self, number: u64) -> Hash {
        self.merged
            .iter()
            .find(|(merge, _)| *merge == number)
            .map(|(_, other)| *other)
            .expect("a merge of the line")
    }

    /// The requests the search made, by kind.
    fn counted(&self) -> Counted {
        let mut counted = Counted::default();
        for (request, depth) in self.requests.recorded() {
            *match request {
                Request::List(Anchor::Signature(_)) => &mut counted.pages_by_signature,
                Request::List(Anchor::Number(_)) => &mut counted.pages_by_number,
                Request::Get(address) if self.is_merged_metadata(address) => &mut counted.metadata,
                Request::Get(address)
                    if address == Address::zero_context_hash(self.line_metadata) =>
                {
                    &mut counted.line_metadata
                }
                Request::Get(_) => &mut counted.states,
            } += 1;
            counted.rounds = counted.rounds.max(depth);
        }
        assert_eq!(
            counted.pages_by_signature + counted.pages_by_number,
            self.remote.lists()
        );
        counted
    }

    fn is_merged_metadata(&self, address: Address) -> bool {
        self.merged_metadata
            .iter()
            .any(|metadata| Address::zero_context_hash(*metadata) == address)
    }
}

/// The requests of a search by kind: pages of the line by hash signature and by revision number,
/// single reads of the states of revisions merged in, of their metadata, and of the line's
/// metadata. `rounds` counts the round trips the search waited for one after another: the longest
/// chain of requests each started after the one before it ended.
#[derive(Debug, Default, PartialEq)]
struct Counted {
    pages_by_signature: usize,
    pages_by_number: usize,
    states: usize,
    metadata: usize,
    line_metadata: usize,
    rounds: usize,
}

/// `counted` without its rounds.
fn without_rounds(counted: &Counted) -> [usize; 5] {
    [
        counted.pages_by_signature,
        counted.pages_by_number,
        counted.states,
        counted.metadata,
        counted.line_metadata,
    ]
}

/// A line with a merge from another branch every 250 revisions, at revisions 750, 500 and 250:
/// the search walks the whole line down to the branch point with one pager, which reads two pages
/// of its own and requests every page below ahead of the walk, past each merge, while the
/// revisions merged in are read.
/// Rounds: at most the 15 of a search that walks again from each merge after reading it.
#[tokio::test]
async fn a_merge_every_250_revisions() {
    LORE_CONTEXT
        .scope(setup_test_execution(), async {
            let line =
                MergingLine::new(|number| (number % 250 == 0 && number < COUNT).then_some(other()))
                    .await;

            let found = line.search().await;

            assert_eq!(found, line.line[0].signature);
            let counted = line.counted();
            assert_eq!(without_rounds(&counted), [2, 8, 3, 3, 1], "{counted:?}");
            assert!(counted.rounds <= 15, "{counted:?}");
        })
        .await;
}

/// A line where every revision merges in a revision of another branch: the search reads the
/// revisions merged in by batches while the walk goes on, each batch in two rounds, one for the
/// states and one for the metadata, and holds no more reads in flight than a batch beside the
/// walk's one read of the line's metadata.
/// Rounds: under 500, a quarter of the 2,008 of reading the revisions merged in one after another.
#[tokio::test]
async fn every_revision_a_merge() {
    LORE_CONTEXT
        .scope(setup_test_execution(), async {
            let line = MergingLine::new(|_| Some(other())).await;

            let found = line.search().await;

            assert_eq!(found, line.line[0].signature);
            let counted = line.counted();
            assert_eq!(without_rounds(&counted), [2, 8, 999, 999, 1], "{counted:?}");
            assert!(counted.rounds < 500, "{counted:?}");
            assert!(
                line.storage.peak() <= MERGED_BATCH_LIMIT + 1,
                "{}",
                line.storage.peak()
            );
        })
        .await;
}

/// A line whose newest merge, at revision 750, is from the parent branch: the search answers the
/// revision it merged in, read alone, and requests no more than [`PAGES_AHEAD`] pages more than a
/// walk that ends at the merge.
/// Rounds: at most the 6 of a walk ending at the merge, plus one for each page requested past it.
#[tokio::test]
async fn a_first_merge_from_the_parent_branch() {
    LORE_CONTEXT
        .scope(setup_test_execution(), async {
            let line = MergingLine::new(|number| match number {
                750 => Some(parent()),
                250 | 500 => Some(other()),
                _ => None,
            })
            .await;

            let found = line.search().await;

            assert_eq!(found, line.merged_at(750));
            let counted = line.counted();
            assert_eq!(
                [counted.states, counted.metadata, counted.line_metadata],
                [1, 1, 1],
                "{counted:?}"
            );
            assert!(
                counted.pages_by_signature + counted.pages_by_number <= 6 + PAGES_AHEAD,
                "{counted:?}"
            );
            assert!(counted.rounds <= 6 + PAGES_AHEAD, "{counted:?}");
        })
        .await;
}

/// A line where every revision merges in a revision of the parent branch: the search answers the
/// revision the newest merge merged in, read alone.
/// Rounds: at most the 3 of the newest page, then the state and the metadata of the revision merged
/// in, plus one for each page requested past the newest.
#[tokio::test]
async fn every_revision_a_merge_from_the_parent_branch() {
    LORE_CONTEXT
        .scope(setup_test_execution(), async {
            let line = MergingLine::new(|_| Some(parent())).await;

            let found = line.search().await;

            assert_eq!(found, line.merged_at(COUNT));
            let counted = line.counted();
            assert_eq!([counted.states, counted.metadata], [1, 1], "{counted:?}");
            assert!(
                counted.pages_by_signature + counted.pages_by_number <= 1 + PAGES_AHEAD,
                "{counted:?}"
            );
            assert!(counted.rounds <= 3 + PAGES_AHEAD, "{counted:?}");
        })
        .await;
}

/// A line of 6,000 revisions with two merges, at revision 5,990 from another branch and at 5,980
/// from the parent branch, and none below them: the search answers the revision merged in at
/// 5,980 once its read and the read before it complete, and stops the walk once that read
/// answers, having read a few of the line's 60 pages.
/// Rounds: at most the 5 of the newest page and the two merges read one after another, plus one for
/// each page requested past the newest.
#[tokio::test]
async fn a_second_merge_from_the_parent_branch_above_a_long_line_without_merges() {
    LORE_CONTEXT
        .scope(setup_test_execution(), async {
            let line = MergingLine::of(6000, |number| match number {
                5990 => Some(other()),
                5980 => Some(parent()),
                _ => None,
            })
            .await;

            let found = line.search().await;

            assert_eq!(found, line.merged_at(5980));
            let counted = line.counted();
            assert_eq!([counted.states, counted.metadata], [2, 2], "{counted:?}");
            assert!(
                counted.pages_by_signature + counted.pages_by_number <= 2 + 2 * PAGES_AHEAD,
                "{counted:?}"
            );
            assert!(counted.rounds <= 6 + 2 * PAGES_AHEAD, "{counted:?}");
        })
        .await;
}

/// A line where every revision merges in a revision of another branch, but for the merge at
/// revision 985, from the parent branch, and whose remote lacks the state or the metadata of the
/// revision merged in at 975, which a batch reads with it where the walk has passed both: the newer
/// merge answers the search, as where the merged-in revisions are read one at a time.
#[tokio::test]
async fn a_merge_from_the_parent_branch_above_an_unreadable_merge_answers() {
    LORE_CONTEXT
        .scope(setup_test_execution(), async {
            for part in [Missing::State, Missing::Metadata] {
                let line = MergingLine::missing(
                    |number| Some(if number == 985 { parent() } else { other() }),
                    &[(975, part)],
                )
                .await;

                let found = line.try_search().await;

                assert_eq!(found.ok(), Some(line.merged_at(985)), "{part:?}");
            }
        })
        .await;
}

/// A line where every second revision merges in a revision of the parent branch, but for the
/// newest, a merge from another branch, and whose remote holds the read of the metadata merged in
/// at revision 1000 until the walk asks for the page of revision 900: the merges the walk passed
/// meanwhile are read as one batch, and the newest of them, at 998, answers the search.
#[tokio::test]
async fn the_newest_merge_from_the_parent_branch_in_a_batch_answers() {
    LORE_CONTEXT
        .scope(setup_test_execution(), async {
            let released = Arc::new(Notify::new());
            let line = MergingLine::holding(
                |number| match number {
                    COUNT => Some(other()),
                    _ => (number % 2 == 0).then_some(parent()),
                },
                &[],
                COUNT,
                released.clone(),
            )
            .await;
            let page = Request::List(Anchor::Signature(line.line[899].signature));

            let (found, ()) = tokio::join!(line.try_search(), async {
                tokio::time::timeout(
                    std::time::Duration::from_secs(10),
                    until(|| line.requests.ended(page)),
                )
                .await
                .expect("the walk asks for the page of revision 900");
                released.notify_one();
            });

            assert_eq!(found.ok(), Some(line.merged_at(998)));
        })
        .await;
}

/// A line where every revision merges in a revision of another branch, whose remote lacks the
/// state or the metadata of the revision merged in at 975: the search fails.
#[tokio::test]
async fn an_unreadable_merge_fails_the_search() {
    LORE_CONTEXT
        .scope(setup_test_execution(), async {
            for part in [Missing::State, Missing::Metadata] {
                let line = MergingLine::missing(|_| Some(other()), &[(975, part)]).await;

                let found = line.try_search().await;

                assert!(
                    match part {
                        Missing::Metadata => matches!(found, Err(StatusError::AddressNotFound(_))),
                        _ => matches!(found, Err(StatusError::NotFound(_))),
                    },
                    "{part:?}: {found:?}"
                );
            }
        })
        .await;
}

/// A line where every revision merges in a revision of another branch, but for the merge at
/// revision 960, from the parent branch, whose remote lacks the state of revision 940, and holds
/// the read of the metadata merged in at 1000 until the walk has failed to read revision 940: the
/// walk ends there, and the merges gathered meanwhile, 960 among them, are read after it and answer
/// the search.
#[tokio::test]
async fn an_unreadable_line_revision_ends_the_walk_with_the_merges_gathered_read() {
    LORE_CONTEXT
        .scope(setup_test_execution(), async {
            let released = Arc::new(Notify::new());
            let line = MergingLine::holding(
                |number| Some(if number == 960 { parent() } else { other() }),
                &[(940, Missing::Line)],
                COUNT,
                released.clone(),
            )
            .await;
            let unreadable = Request::Get(Address::zero_context_hash(line.line[939].signature));

            let (found, ()) = tokio::join!(line.try_search(), async {
                tokio::time::timeout(
                    std::time::Duration::from_secs(10),
                    until(|| line.requests.ended(unreadable)),
                )
                .await
                .expect("the walk reads revision 940");
                released.notify_one();
            });

            assert_eq!(found.ok(), Some(line.merged_at(960)));
        })
        .await;
}

/// A line where every revision merges in a revision of another branch, and whose remote lacks the
/// state of revision 940: the walk ends there, and the search answers zero.
#[tokio::test]
async fn an_unreadable_line_revision_below_no_merge_from_the_parent_branch_answers_zero() {
    LORE_CONTEXT
        .scope(setup_test_execution(), async {
            let line = MergingLine::missing(|_| Some(other()), &[(940, Missing::Line)]).await;

            let found = line.try_search().await;

            assert_eq!(found.ok(), Some(Hash::default()));
        })
        .await;
}

/// A line whose branch point merges in a revision of the parent branch, and whose other merges are
/// from another branch: the search answers the branch point.
#[tokio::test]
async fn a_branch_point_that_is_a_merge_answers_itself() {
    LORE_CONTEXT
        .scope(setup_test_execution(), async {
            let line =
                MergingLine::new(|number| Some(if number == 1 { parent() } else { other() })).await;

            let found = line.search().await;

            assert_eq!(found, line.line[0].signature);
        })
        .await;
}

/// A search cancelled while the remote lists the page of revision 900 answers zero, and reads none
/// of the revisions of the parent branch merged in below it.
#[tokio::test]
async fn a_cancelled_search_answers_zero() {
    let call = lore_revision::runtime::Cancellation::new();
    let line = MergingLine::cancelling(call.clone()).await;

    let found = LORE_CONTEXT
        .scope(cancellable_test_execution(call), line.try_search())
        .await;

    assert_eq!(found.ok(), Some(Hash::default()));
    let read_below = line.requests.recorded().into_iter().any(|(request, _)| {
        line.merged
            .iter()
            .filter(|(number, _)| *number <= 900)
            .any(|(_, merged)| request == Request::Get(Address::zero_context_hash(*merged)))
    });
    assert!(!read_below);
}

/// A search whose walk sees a cancel while the read of the metadata merged in at the newest
/// revision, a merge from the parent branch, is held answers what that read answers once it is
/// released after the walk's check: the revision merged in, or the failure to read its metadata.
#[tokio::test]
async fn a_cancel_the_walk_sees_answers_what_the_read_in_flight_answers() {
    use lore_base::cancellation::test_util;

    for missing in [&[][..], &[(COUNT, Missing::Metadata)][..]] {
        let released = Arc::new(Notify::new());
        let line = MergingLine::holding(
            |number| (number == COUNT).then_some(parent()),
            missing,
            COUNT,
            released.clone(),
        )
        .await;
        let metadata = Address::zero_context_hash(line.merged_metadata[0]);
        let call = lore_revision::runtime::Cancellation::new();
        let counting = test_util::start_sweep(&call, 0);
        let walk_checks = |walk: &std::panic::Location<'static>| {
            counting
                .sites()
                .into_iter()
                .filter(|site| *site == walk)
                .count()
        };

        let (found, ()) = tokio::join!(
            LORE_CONTEXT.scope(cancellable_test_execution(call.clone()), line.try_search()),
            async {
                tokio::time::timeout(std::time::Duration::from_secs(10), async {
                    until(|| line.storage.asked().contains(&metadata)).await;
                    let walk = counting
                        .sites()
                        .into_iter()
                        .find(|site| {
                            std::path::Path::new(site.file())
                                .ends_with(std::path::Path::new("repository").join("status.rs"))
                        })
                        .expect("the walk checks for a cancel");
                    call.cancel();
                    let seen = walk_checks(walk);
                    until(|| walk_checks(walk) > seen).await;
                })
                .await
                .expect("the walk checks for a cancel after it");
                released.notify_one();
            }
        );
        test_util::end_sweep(&counting);

        if missing.is_empty() {
            assert_eq!(found.ok(), Some(line.merged_at(COUNT)));
            assert!(line.storage.bytes_of(metadata) > 0);
        } else {
            assert!(
                matches!(found, Err(StatusError::AddressNotFound(_))),
                "{found:?}"
            );
        }
    }
}

/// A search from a zero revision, or to a zero branch point, answers zero and asks nothing of the
/// remote.
#[tokio::test]
async fn a_search_from_or_to_a_zero_revision_answers_zero_without_walking() {
    LORE_CONTEXT
        .scope(setup_test_execution(), async {
            let line = MergingLine::new(|_| Some(parent())).await;
            let newest = line.line[line.line.len() - 1].signature;
            let branch_point = line.line[0].signature;

            for (start, to) in [(Hash::default(), branch_point), (newest, Hash::default())] {
                let found = last_merged_from_parent(&line.client, start, to, parent()).await;

                assert_eq!(found.ok(), Some(Hash::default()));
            }
            assert!(line.requests.recorded().is_empty());
        })
        .await;
}

/// A search whose branch point is not on the line walks the line to its end, and answers zero.
#[tokio::test]
async fn a_search_off_the_branch_point_answers_zero_at_the_end_of_the_line() {
    LORE_CONTEXT
        .scope(setup_test_execution(), async {
            let line = MergingLine::new(|number| (number % 250 == 0).then_some(other())).await;

            let found = last_merged_from_parent(
                &line.client,
                line.line[line.line.len() - 1].signature,
                Hash::from([1; 32]),
                parent(),
            )
            .await;

            assert_eq!(found.ok(), Some(Hash::default()));
        })
        .await;
}

/// A search checks for a cancel before each revision of the line, and before it reads the states
/// and the metadata of each batch, and a cancel at either check of a batch answers zero, reading
/// nothing more of the batch.
#[tokio::test]
async fn a_search_checks_for_a_cancel_before_each_read() {
    use lore_base::cancellation::test_util;

    let line = MergingLine::new(|_| Some(other())).await;
    let in_the_search = |site: &&'static std::panic::Location<'static>| {
        std::path::Path::new(site.file())
            .ends_with(std::path::Path::new("repository").join("status.rs"))
    };
    let call = lore_revision::runtime::Cancellation::new();
    let counting = test_util::start_sweep(&call, 0);
    let found = LORE_CONTEXT
        .scope(cancellable_test_execution(call), line.try_search())
        .await;
    test_util::end_sweep(&counting);
    let mut sites = Vec::new();
    for site in counting.sites().into_iter().filter(in_the_search) {
        if !sites.contains(&site) {
            sites.push(site);
        }
    }
    assert_eq!(found.ok(), Some(line.line[0].signature));
    assert_eq!(sites.len(), 3, "{:?}", counting.sites());

    for (site, states, metadata) in [(sites[1], 0, 0), (sites[2], 1, 0)] {
        let line = MergingLine::new(|_| Some(other())).await;
        let call = lore_revision::runtime::Cancellation::new();
        let stopping = test_util::start_sweep_at(&call, site);
        let found = LORE_CONTEXT
            .scope(cancellable_test_execution(call), line.try_search())
            .await;
        test_util::end_sweep(&stopping);

        assert_eq!(found.ok(), Some(Hash::default()), "{site}");
        let counted = line.counted();
        assert_eq!(
            (counted.states, counted.metadata),
            (states, metadata),
            "{site}"
        );
    }
}

/// A local-only search reads each revision merged in on its own, one read at a time beside the
/// walk's read, and caches no batch.
#[tokio::test]
async fn a_local_only_search_caches_no_batch() {
    let line = MergingLine::new(|_| Some(other())).await;
    let local = lore_revision::interface::LoreGlobalArgs {
        local: 1,
        ..Default::default()
    };

    let found = LORE_CONTEXT
        .scope(test_execution_with(local), line.try_search())
        .await;

    assert_eq!(found.ok(), Some(line.line[0].signature));
    assert!(line.storage.peak() <= 2, "{}", line.storage.peak());
}

/// A search repeated over a line where every revision is a merge requests none of the states or
/// the metadata of the revisions merged in, which the first search stored locally.
#[tokio::test]
async fn a_repeated_search_requests_no_revision_the_local_store_holds() {
    LORE_CONTEXT
        .scope(setup_test_execution(), async {
            let line = MergingLine::new(|_| Some(other())).await;
            line.search().await;
            let first = line.requests.recorded().len();

            let found = line.search().await;

            assert_eq!(found, line.line[0].signature);
            let requested: Vec<Address> = line.requests.recorded()[first..]
                .iter()
                .filter_map(|(request, _)| match request {
                    Request::Get(address)
                        if line.is_merged_metadata(*address)
                            || line.merged.iter().any(|(_, state)| {
                                Address::zero_context_hash(*state) == *address
                            }) =>
                    {
                        Some(*address)
                    }
                    _ => None,
                })
                .collect();
            assert!(requested.is_empty(), "{requested:?}");
        })
        .await;
}
