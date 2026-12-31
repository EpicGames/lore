// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
//! `reserve_all` against a store that records each reservation, delays it and can be changed
//! while the transaction runs.

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::Mutex;
use std::time::Duration;

use lore_base::cancellation::check_cancelled;
use lore_base::error::Unavailable;
use lore_base::retry::Retry;
use lore_base::runtime::LORE_CONTEXT;
use lore_base::types::Context;
use lore_base::types::Hash;
use lore_revision::interface::ExecutionContext;
use lore_revision::interface::LoreGlobalArgs;
use lore_revision::lock::LockError;
use lore_revision::lock::causal::Chain;
use lore_revision::lock::causal::IN_FLIGHT;
use lore_revision::lock::causal::Kept;
use lore_revision::lock::causal::Latest;
use lore_revision::lock::causal::Lease;
use lore_revision::lock::causal::LockHolder;
use lore_revision::lock::causal::Reservation;
use lore_revision::lock::causal::ReservationConflict;
use lore_revision::lock::causal::ReservationFailure;
use lore_revision::lock::causal::TransactionId;
use lore_revision::lock::causal::entry_key;
use lore_revision::lock::causal::suite::Delivered;
use lore_revision::lock::causal::suite::reserve_and_record;
use lore_revision::lock::causal::transaction::Bounds;
use lore_revision::lock::causal::transaction::CONFIRM_MARGIN_MS;
use lore_revision::lock::causal::transaction::DEADLINE_MARGIN_MS;
use lore_revision::lock::causal::transaction::GaveUp;
use lore_revision::lock::causal::transaction::Reserve;
use lore_revision::lock::causal::transaction::Reserved;
use lore_revision::lock::causal::transaction::Transaction;
use lore_revision::lock::causal::transaction::cancel;
use lore_revision::lock::causal::transaction::reserve_all;
use lore_revision::lore::BranchId;
use lore_revision::lore::RepositoryId;
use lore_revision::runtime::Cancellation;
use tokio::time::Instant;

/// How long the store takes over a reservation unless a test sets otherwise.
const DELAY: Duration = Duration::from_millis(17);

/// What the store holds and what it has seen.
#[derive(Default)]
struct State {
    locks: HashMap<Hash, LockHolder>,
    chains: HashMap<Hash, Chain>,
    delays: HashMap<Hash, Duration>,
    in_flight: usize,
    most_in_flight: usize,
    /// The key of each reservation, in the order they started.
    started: Vec<Hash>,
    /// The keys of each cancel call.
    cancels: Vec<Vec<(Hash, bool)>>,
    /// How many cancel calls fail, before any key is cancelled, before one succeeds.
    failing_cancels: usize,
    /// Whether each reservation wakes itself and hands the runtime back once before it starts.
    yields_first: bool,
    /// How many keys the next cancel call drops before it waits forever.
    stalling_cancel: Option<usize>,
    /// Whether each reservation fails as the store being unavailable, writing nothing.
    failing_reservations: bool,
}

/// A change a test makes to the store's state as a reservation of a key starts.
type StartHook = Box<dyn FnMut(&mut State, Hash) + Send>;

/// A change a test makes to the store's state at a cancel.
type CancelHook = Box<dyn FnMut(&mut State) + Send>;

/// A store whose reservation of a key takes the key's delay, completing at its first poll where the
/// delay is zero unless `yields_first` has it return Pending once first, and which a test can
/// change as each reservation starts and at each cancel. Its cancel stops at its caller's cancel,
/// before it drops any key, as a store that checks for cancellation does. A cancel that
/// `stalling_cancel` stalls drops its first keys, then waits forever.
struct Recording {
    state: Mutex<State>,
    on_start: Mutex<Option<StartHook>>,
    on_cancel: Mutex<Option<CancelHook>>,
}

impl Recording {
    fn new() -> Self {
        Self {
            state: Mutex::new(State::default()),
            on_start: Mutex::new(None),
            on_cancel: Mutex::new(None),
        }
    }

    fn on_start(self, hook: impl FnMut(&mut State, Hash) + Send + 'static) -> Self {
        *self.on_start.lock().unwrap() = Some(Box::new(hook));
        self
    }

    fn on_cancel(self, hook: impl FnMut(&mut State) + Send + 'static) -> Self {
        *self.on_cancel.lock().unwrap() = Some(Box::new(hook));
        self
    }

    fn state(&self) -> std::sync::MutexGuard<'_, State> {
        self.state.lock().unwrap()
    }

    /// The keys `transaction` holds.
    fn held_by(&self, transaction: TransactionId) -> usize {
        self.state()
            .locks
            .values()
            .filter(|lock| lock.transaction == transaction)
            .count()
    }
}

impl Reserve for Recording {
    async fn reserve_one<'a>(
        &'a self,
        transaction: TransactionId,
        holder: BranchId,
        owner: &'a Arc<str>,
        _repository: RepositoryId,
        _scope: Context,
        entry: &'a Reservation,
    ) -> Result<Chain, ReservationFailure> {
        let yields_first = self.state().yields_first;
        if yields_first {
            let mut yielded = false;
            std::future::poll_fn(|context| {
                if yielded {
                    return std::task::Poll::Ready(());
                }
                yielded = true;
                context.waker().wake_by_ref();
                std::task::Poll::Pending
            })
            .await;
        }
        let delay = {
            let mut state = self.state();
            state.in_flight += 1;
            state.most_in_flight = state.most_in_flight.max(state.in_flight);
            state.started.push(entry.key);
            if let Some(hook) = self.on_start.lock().unwrap().as_mut() {
                hook(&mut state, entry.key);
            }
            state.delays.get(&entry.key).copied().unwrap_or(DELAY)
        };
        if !delay.is_zero() {
            tokio::time::sleep(delay).await;
        }
        let mut state = self.state();
        state.in_flight -= 1;
        if state.failing_reservations {
            return Err(ReservationFailure::Store(Unavailable.into()));
        }
        let chain = state.chains.get(&entry.key).copied().unwrap_or(Chain::None);
        match state.locks.get(&entry.key) {
            Some(lock) if lock.transaction != transaction => Err(ReservationFailure::Conflict(
                Box::new(ReservationConflict {
                    holder: lock.clone(),
                    chain,
                }),
            )),
            _ => {
                state
                    .locks
                    .insert(entry.key, lock_of(transaction, holder, owner, false));
                Ok(chain)
            }
        }
    }

    async fn cancel<'a>(
        &'a self,
        transaction: TransactionId,
        entries: &'a [(Hash, bool)],
    ) -> Result<(), LockError> {
        check_cancelled()?;
        let stalling = self.state().stalling_cancel.take();
        if let Some(dropped) = stalling {
            {
                let mut state = self.state();
                for (key, _) in &entries[..dropped] {
                    state.locks.remove(key);
                }
            }
            std::future::pending::<()>().await;
        }
        let mut state = self.state();
        if state.failing_cancels > 0 {
            state.failing_cancels -= 1;
            return Err(Unavailable.into());
        }
        for (key, _) in entries {
            if state
                .locks
                .get(key)
                .is_some_and(|lock| lock.transaction == transaction && !lock.confirmed)
            {
                state.locks.remove(key);
            }
        }
        state.cancels.push(entries.to_vec());
        if let Some(hook) = self.on_cancel.lock().unwrap().as_mut() {
            hook(&mut state);
        }
        Ok(())
    }
}

fn lock_of(
    transaction: TransactionId,
    branch: BranchId,
    owner: &Arc<str>,
    confirmed: bool,
) -> LockHolder {
    LockHolder {
        branch,
        owner: owner.clone(),
        transaction,
        confirmed,
        expires_at: u64::MAX,
        observed_latest: None,
        granted_content: None,
        node_id: 1,
        resolved_revision: Hash::default(),
    }
}

fn random_context() -> Context {
    Context::from(uuid::Uuid::new_v4())
}

/// `count` reservations of fresh files of one scope, in file-id order, as an acquisition sends
/// them.
fn entries(count: usize) -> Vec<Reservation> {
    let repository = RepositoryId::from(uuid::Uuid::new_v4());
    let scope = random_context();
    let mut entries: Vec<Reservation> = (0..count)
        .map(|_| {
            let file = random_context();
            Reservation {
                key: entry_key(repository, scope, file),
                file,
                granted_content: Some(Hash::from([7; 32])),
                node_id: 3,
                resolved_revision: Hash::from([9; 32]),
            }
        })
        .collect();
    entries.sort_by_key(|entry| entry.file);
    entries
}

/// A transaction `id` for a fresh branch, under `backoff` and the default deadline.
fn transaction(id: TransactionId, backoff: Retry) -> Transaction {
    Transaction::new(
        id,
        random_context(),
        "alice".into(),
        RepositoryId::from(uuid::Uuid::new_v4()),
        random_context(),
        Bounds {
            backoff,
            ..Bounds::default()
        },
    )
}

/// A backoff with more waits than any test takes.
fn long_backoff() -> Retry {
    lore_base::retry::retry(10, 500, 1_000_000)
}

/// The index in `entries` of each key the store started a reservation of, in the order started.
fn started_indexes(store: &Recording, entries: &[Reservation]) -> Vec<usize> {
    let index: HashMap<Hash, usize> = entries
        .iter()
        .enumerate()
        .map(|(at, entry)| (entry.key, at))
        .collect();
    store.state().started.iter().map(|key| index[key]).collect()
}

/// Puts an unconfirmed reservation of `key` under `transaction`, for `branch` and the user `bob`.
fn reserved_by(store: &Recording, key: Hash, transaction: TransactionId, branch: BranchId) {
    store
        .state()
        .locks
        .insert(key, lock_of(transaction, branch, &"bob".into(), false));
}

/// The chain a conclusion leaves on a key.
fn concluded() -> Chain {
    Chain::Latest(Latest {
        revision: Hash::from([1; 32]),
        content: Hash::from([2; 32]),
        deleted: None,
        off_protocol: None,
        kept: Kept::No,
    })
}

/// Puts the [`concluded`] chain on `key`.
fn chained(store: &Recording, key: Hash) {
    store.state().chains.insert(key, concluded());
}

/// A transaction that reserved `entries`, the third of them on a chain, yielded on the fourth to an
/// older transaction, and failed with its rollback's cancel, so the store still holds some of its
/// keys.
async fn rolled_back_in_vain(store: &Recording, entries: &[Reservation]) -> Transaction {
    reserved_by(
        store,
        entries[3].key,
        TransactionId::now(),
        random_context(),
    );
    store.state().failing_cancels = 1;
    chained(store, entries[2].key);
    let mut transaction = transaction(TransactionId::now(), long_backoff());
    let (failed, _) = reserve_and_record(store, &mut transaction, entries).await;
    assert!(failed.unwrap_err().is_unavailable());
    assert!(store.held_by(transaction.id) > 0);
    transaction
}

/// A 5,000-entry transaction keeps [`IN_FLIGHT`] reservations in flight, never more, and so takes
/// the time of one reservation per [`IN_FLIGHT`] entries rather than one per entry.
#[tokio::test(start_paused = true)]
async fn reserve_all_overlaps_its_reservations_in_a_window_of_in_flight() {
    let store = Recording::new();
    let entries = entries(5_000);
    let mut transaction = transaction(TransactionId::now(), long_backoff());
    let started = Instant::now();

    let (reserved, delivered) = reserve_and_record(&store, &mut transaction, &entries).await;

    assert_eq!(reserved.unwrap(), Reserved::Settled);
    assert_eq!(delivered.len(), entries.len());
    assert_eq!(store.state().most_in_flight, IN_FLIGHT);
    assert_eq!(
        started.elapsed(),
        DELAY * entries.len().div_ceil(IN_FLIGHT) as u32
    );
    assert_eq!(transaction.held(&entries).count(), entries.len());
}

/// A transaction keeps no outcome once it has delivered it: each confirmed lock that denied an
/// entry is dropped as it is delivered, so the transaction holds none of them while it goes on or
/// once it settles.
#[tokio::test(start_paused = true)]
async fn reserve_all_keeps_no_outcome_once_it_is_delivered() {
    let entries = entries(3 * IN_FLIGHT);
    let owner: Arc<str> = "bob".into();
    let store = Recording::new();
    for entry in &entries {
        store.state().locks.insert(
            entry.key,
            lock_of(TransactionId::now(), random_context(), &owner, true),
        );
    }
    let stored = Arc::strong_count(&owner);
    let mut transaction = transaction(TransactionId::now(), long_backoff());
    let mut most_kept = 0;

    let reserved = reserve_all(&store, &mut transaction, &entries, |_, outcome| {
        assert!(matches!(outcome, Err(ReservationFailure::Conflict(_))));
        most_kept = most_kept.max(Arc::strong_count(&owner) - stored);
        std::future::ready(())
    })
    .await;

    assert_eq!(reserved.unwrap(), Reserved::Settled);
    assert_eq!(most_kept, 1, "outcomes kept at once");
    assert_eq!(Arc::strong_count(&owner), stored);
}

/// Reservations start in the order of the entries, the acquisition's file-id order.
#[tokio::test(start_paused = true)]
async fn reserve_all_starts_reservations_in_the_order_of_its_entries() {
    let store = Recording::new();
    let entries = entries(200);
    let mut transaction = transaction(TransactionId::now(), long_backoff());

    let (reserved, _) = reserve_and_record(&store, &mut transaction, &entries).await;

    assert_eq!(reserved.unwrap(), Reserved::Settled);
    assert_eq!(
        started_indexes(&store, &entries),
        (0..entries.len()).collect::<Vec<_>>()
    );
}

/// A transaction that yields reserves no more than `IN_FLIGHT - 1` keys past the key it yields on,
/// however long that key's reservation takes, and its cancel releases them all. With no backoff
/// left it gives up, reporting the key as held by the older transaction.
#[tokio::test(start_paused = true)]
async fn reserve_all_reserves_at_most_in_flight_less_one_past_a_yield_and_cancels_them() {
    const YIELDS_AT: usize = 10;
    let entries = entries(100);
    let older = TransactionId::now();
    let older_branch = random_context();
    let newer = TransactionId::now();
    let store = Recording::new();
    reserved_by(&store, entries[YIELDS_AT].key, older, older_branch);
    store
        .state()
        .delays
        .insert(entries[YIELDS_AT].key, Duration::from_secs(1));
    let mut transaction = transaction(newer, lore_base::retry::retry(1, 1, 0));

    let (reserved, delivered) = reserve_and_record(&store, &mut transaction, &entries).await;

    assert_eq!(reserved.unwrap(), Reserved::GaveUp(GaveUp::Backoff));
    let last = YIELDS_AT + IN_FLIGHT - 1;
    assert_eq!(started_indexes(&store, &entries).iter().max(), Some(&last));
    let cancelled: Vec<Hash> = store
        .state()
        .cancels
        .concat()
        .iter()
        .map(|(key, _)| *key)
        .collect();
    let expected: Vec<Hash> = (0..=last)
        .filter(|at| *at != YIELDS_AT)
        .map(|at| entries[at].key)
        .collect();
    assert_eq!(cancelled, expected);
    assert_eq!(store.held_by(newer), 0);
    assert_eq!(transaction.held(&entries).count(), 0);
    assert!(delivered.contains(&(
        YIELDS_AT,
        Delivered::Held {
            transaction: older,
            branch: older_branch,
            confirmed: false
        }
    )));
}

/// While a key waits on a newer transaction, the transaction reserves no more than
/// `IN_FLIGHT - 1` keys past it, and once the newer transaction lets the key go it takes it and
/// goes on to the end.
#[tokio::test(start_paused = true)]
async fn reserve_all_reserves_at_most_in_flight_less_one_past_a_wait() {
    const WAITS_AT: usize = 10;
    const ATTEMPTS: usize = 4;
    let entries = entries(100);
    let waiting_key = entries[WAITS_AT].key;
    let older = TransactionId::now();
    let newer = TransactionId::now();
    let mut attempts = 0;
    let store = Recording::new().on_start(move |state, key| {
        if key == waiting_key {
            attempts += 1;
            if attempts == ATTEMPTS {
                state.locks.remove(&key);
            }
        }
    });
    reserved_by(&store, waiting_key, newer, random_context());
    let mut transaction = transaction(older, long_backoff());

    let (reserved, _) = reserve_and_record(&store, &mut transaction, &entries).await;

    assert_eq!(reserved.unwrap(), Reserved::Settled);
    let started = started_indexes(&store, &entries);
    let taken = started
        .iter()
        .enumerate()
        .filter(|(_, at)| **at == WAITS_AT)
        .nth(ATTEMPTS - 1)
        .map(|(position, _)| position)
        .unwrap();
    assert_eq!(
        started[..taken].iter().max(),
        Some(&(WAITS_AT + IN_FLIGHT - 1))
    );
    assert_eq!(transaction.held(&entries).count(), entries.len());
}

/// A transaction cancelled part way starts no reservation past those already in its window,
/// cancels what it holds and fails as cancelled.
#[tokio::test(start_paused = true)]
async fn reserve_all_stops_at_a_cancel_holding_nothing() {
    const CANCELLED_AT: usize = 50;
    let entries = entries(1_000);
    let cancellation = Cancellation::new();
    let cancel = cancellation.clone();
    let mut starts = 0;
    let store = Recording::new().on_start(move |_, _| {
        starts += 1;
        if starts == CANCELLED_AT {
            cancel.cancel();
        }
    });
    let id = TransactionId::now();
    let mut transaction = transaction(id, long_backoff());

    let (reserved, _) = LORE_CONTEXT
        .scope(
            cancellable(cancellation),
            reserve_and_record(&store, &mut transaction, &entries),
        )
        .await;

    assert!(reserved.unwrap_err().is_cancelled());
    let started = store.state().started.len();
    assert!(
        started < CANCELLED_AT + IN_FLIGHT,
        "{started} reservations started"
    );
    assert_eq!(store.held_by(id), 0);
    assert_eq!(transaction.held(&entries).count(), 0);
}

/// A transaction still waiting when its deadline passes gives up then, holding nothing, and
/// reports the key it waited on as held by the newer transaction.
#[tokio::test(start_paused = true)]
async fn reserve_all_gives_up_at_its_deadline_holding_nothing() {
    const WAITS_AT: usize = 5;
    let entries = entries(40);
    let older = TransactionId::now();
    let newer = TransactionId::now();
    let newer_branch = random_context();
    let store = Recording::new();
    reserved_by(&store, entries[WAITS_AT].key, newer, newer_branch);
    let mut transaction = transaction(older, long_backoff());
    let started = Instant::now();

    let (reserved, delivered) = reserve_and_record(&store, &mut transaction, &entries).await;

    assert_eq!(reserved.unwrap(), Reserved::GaveUp(GaveUp::Deadline));
    let deadline = Bounds::default().deadline;
    assert!(
        started.elapsed() >= deadline && started.elapsed() <= deadline + DELAY,
        "gave up after {:?}",
        started.elapsed()
    );
    assert_eq!(store.held_by(older), 0);
    assert_eq!(
        delivered.last(),
        Some(&(
            WAITS_AT,
            Delivered::Held {
                transaction: newer,
                branch: newer_branch,
                confirmed: false
            }
        ))
    );
}

/// A transaction whose backoff runs out while several keys wait reports each of them as held by
/// the transaction it waited on.
#[tokio::test(start_paused = true)]
async fn reserve_all_reports_each_waiting_key_with_its_holder_when_it_gives_up() {
    let entries = entries(20);
    let older = TransactionId::now();
    let [first, second] = [TransactionId::now(), TransactionId::now()];
    let [first_branch, second_branch] = [random_context(), random_context()];
    let store = Recording::new();
    reserved_by(&store, entries[3].key, first, first_branch);
    reserved_by(&store, entries[7].key, second, second_branch);
    let mut transaction = transaction(older, lore_base::retry::retry(1, 1, 3));

    let (reserved, delivered) = reserve_and_record(&store, &mut transaction, &entries).await;

    assert_eq!(reserved.unwrap(), Reserved::GaveUp(GaveUp::Backoff));
    assert!(delivered.contains(&(
        3,
        Delivered::Held {
            transaction: first,
            branch: first_branch,
            confirmed: false
        }
    )));
    assert!(delivered.contains(&(
        7,
        Delivered::Held {
            transaction: second,
            branch: second_branch,
            confirmed: false
        }
    )));
    assert_eq!(store.held_by(older), 0);
}

/// A transaction whose conflicts are final takes another transaction's reservation, older or newer,
/// as its key's outcome: it reserves its other keys in one attempt, cancels none and takes no backoff.
#[tokio::test(start_paused = true)]
async fn reserve_all_takes_a_reservation_as_final_where_conflicts_are() {
    let entries = entries(5);
    let older = TransactionId::now();
    let id = TransactionId::now();
    let newer = TransactionId::now();
    let store = Recording::new();
    let branch = random_context();
    reserved_by(&store, entries[1].key, older, branch);
    reserved_by(&store, entries[3].key, newer, branch);
    let mut transaction = transaction(id, lore_base::retry::retry(1, 1, 0)).with_final_conflicts();

    let (reserved, mut delivered) = reserve_and_record(&store, &mut transaction, &entries).await;

    assert_eq!(reserved.unwrap(), Reserved::Settled);
    delivered.sort_by_key(|(index, _)| *index);
    let held = |transaction| Delivered::Held {
        transaction,
        branch,
        confirmed: false,
    };
    assert_eq!(
        delivered,
        [
            (0, Delivered::Reserved(Chain::None)),
            (1, held(older)),
            (2, Delivered::Reserved(Chain::None)),
            (3, held(newer)),
            (4, Delivered::Reserved(Chain::None)),
        ]
    );
    assert_eq!(store.held_by(id), 3);
    assert!(store.state().cancels.is_empty());
}

/// A yield's retry delivers again the outcomes it changes, and only those: the key whose chain a
/// conclusion moved in between, and the key it yielded on, delivered for the first time.
#[tokio::test(start_paused = true)]
async fn reserve_all_delivers_again_only_the_outcomes_a_retry_changes() {
    const YIELDS_AT: usize = 3;
    const CONCLUDED: usize = 1;
    let entries = entries(5);
    let (yield_key, concluded_key) = (entries[YIELDS_AT].key, entries[CONCLUDED].key);
    let store = Recording::new().on_cancel(move |state| {
        state.locks.remove(&yield_key);
        state.chains.insert(concluded_key, concluded());
    });
    let older = TransactionId::now();
    reserved_by(&store, yield_key, older, random_context());
    let mut transaction = transaction(TransactionId::now(), long_backoff());

    let (reserved, delivered) = reserve_and_record(&store, &mut transaction, &entries).await;

    assert_eq!(reserved.unwrap(), Reserved::Settled);
    let mut deliveries = [0; 5];
    for (index, _) in &delivered {
        deliveries[*index] += 1;
    }
    assert_eq!(deliveries, [1, 2, 1, 1, 1]);
    assert_eq!(
        delivered
            .iter()
            .rev()
            .find(|(index, _)| *index == CONCLUDED),
        Some(&(CONCLUDED, Delivered::Reserved(concluded())))
    );
    assert_eq!(transaction.held(&entries).count(), entries.len());
}

/// A transaction given more entries in a later call reserves only the new ones, and holds them
/// with those it reserved before.
#[tokio::test(start_paused = true)]
async fn reserve_all_goes_on_with_entries_that_arrive_later() {
    let entries = entries(6);
    let store = Recording::new();
    let mut transaction = transaction(TransactionId::now(), long_backoff());

    let (first, _) = reserve_and_record(&store, &mut transaction, &entries[..3]).await;
    let (second, delivered) = reserve_and_record(&store, &mut transaction, &entries).await;

    assert_eq!(first.unwrap(), Reserved::Settled);
    assert_eq!(second.unwrap(), Reserved::Settled);
    assert_eq!(
        delivered
            .iter()
            .map(|(index, _)| *index)
            .collect::<Vec<_>>(),
        [3, 4, 5]
    );
    assert_eq!(store.state().started.len(), entries.len());
    assert_eq!(transaction.held(&entries).count(), entries.len());
}

/// A yield whose cancel fails leaves the keys the store still holds to a later cancel, which drops
/// them, and the transaction holds none of them meanwhile.
#[tokio::test(start_paused = true)]
async fn reserve_all_leaves_its_keys_to_a_later_cancel_when_a_yields_cancel_fails() {
    const YIELDS_AT: usize = 3;
    let entries = entries(8);
    let store = Recording::new();
    reserved_by(
        &store,
        entries[YIELDS_AT].key,
        TransactionId::now(),
        random_context(),
    );
    store.state().failing_cancels = 1;
    chained(&store, entries[0].key);
    let newer = TransactionId::now();
    let mut transaction = transaction(newer, long_backoff());

    let (reserved, _) = reserve_and_record(&store, &mut transaction, &entries).await;

    assert!(reserved.unwrap_err().is_unavailable());
    assert!(store.held_by(newer) > 0);
    assert_eq!(transaction.held(&entries).count(), 0);
    let unheld: Vec<(Hash, bool)> = transaction.unheld(&entries).map(|(_, key)| key).collect();
    assert_eq!(unheld.len(), store.held_by(newer));
    assert!(unheld.contains(&(entries[0].key, true)));
    cancel(&store, &mut transaction, &entries).await.unwrap();
    assert!(
        store
            .state()
            .cancels
            .last()
            .unwrap()
            .contains(&(entries[0].key, true))
    );
    assert_eq!(store.held_by(newer), 0);
    assert_eq!(transaction.held(&entries).count(), 0);
}

/// A transaction that keeps yielding to an older one gives up at its deadline, holding nothing,
/// and reports the key it yielded on as held by the older transaction.
#[tokio::test(start_paused = true)]
async fn reserve_all_gives_up_at_its_deadline_while_it_yields() {
    const YIELDS_AT: usize = 2;
    let entries = entries(8);
    let older = TransactionId::now();
    let older_branch = random_context();
    let store = Recording::new();
    reserved_by(&store, entries[YIELDS_AT].key, older, older_branch);
    let newer = TransactionId::now();
    let mut transaction = transaction(newer, long_backoff());

    let (reserved, delivered) = reserve_and_record(&store, &mut transaction, &entries).await;

    assert_eq!(reserved.unwrap(), Reserved::GaveUp(GaveUp::Deadline));
    assert_eq!(store.held_by(newer), 0);
    assert_eq!(transaction.held(&entries).count(), 0);
    assert_eq!(
        delivered.last(),
        Some(&(
            YIELDS_AT,
            Delivered::Held {
                transaction: older,
                branch: older_branch,
                confirmed: false
            }
        ))
    );
}

/// A transaction whose last reservations complete past its deadline, one after the other, the
/// last of them just before its settle cutoff, with every other entry decided, settles holding
/// every key: the deadline stops only reservations it would start.
#[tokio::test(start_paused = true)]
async fn reserve_all_settles_when_its_last_outcomes_arrive_past_its_deadline() {
    let entries = entries(8);
    let store = Recording::new();
    let cutoff = Duration::from_millis(Lease::default().reservation_ms - CONFIRM_MARGIN_MS);
    for (late, entry) in entries.iter().rev().take(3).enumerate() {
        store
            .state()
            .delays
            .insert(entry.key, cutoff - Duration::from_millis(late as u64 + 1));
    }
    let id = TransactionId::now();
    let mut transaction = transaction(id, long_backoff());

    let (reserved, delivered) = reserve_and_record(&store, &mut transaction, &entries).await;

    assert_eq!(reserved.unwrap(), Reserved::Settled);
    assert_eq!(delivered.len(), entries.len());
    assert_eq!(store.held_by(id), entries.len());
    assert_eq!(transaction.held(&entries).count(), entries.len());
}

/// A call dropped while its reservations are in flight leaves the transaction marking them, so a
/// cancel drops the keys the store reserved for them.
#[tokio::test(start_paused = true)]
async fn a_cancel_after_a_dropped_call_drops_the_reservations_it_had_in_flight() {
    let entries = entries(2 * IN_FLIGHT);
    let id = TransactionId::now();
    let owner: Arc<str> = "alice".into();
    let store = Recording::new().on_start(move |state, key| {
        state
            .locks
            .insert(key, lock_of(id, random_context(), &owner, false));
    });
    let mut transaction = transaction(id, long_backoff());

    let dropped = tokio::time::timeout(
        DELAY / 2,
        reserve_and_record(&store, &mut transaction, &entries),
    )
    .await;

    assert!(dropped.is_err(), "the call ended before it was dropped");
    assert_eq!(store.held_by(id), IN_FLIGHT);
    cancel(&store, &mut transaction, &entries).await.unwrap();
    assert_eq!(store.held_by(id), 0);
    assert_eq!(transaction.held(&entries).count(), 0);
}

/// Entries that meet a newer transaction's reservations at the same time retry together, taking
/// one backoff between them rather than one each.
#[tokio::test(start_paused = true)]
async fn reserve_all_takes_one_backoff_for_entries_that_wait_together() {
    const WAITING: usize = 10;
    let entries = entries(WAITING);
    let older = TransactionId::now();
    let newer = TransactionId::now();
    let keys: Vec<Hash> = entries.iter().map(|entry| entry.key).collect();
    let mut attempts: HashMap<Hash, usize> = HashMap::new();
    let store = Recording::new().on_start(move |state, key| {
        let attempt = attempts.entry(key).or_default();
        *attempt += 1;
        if *attempt == 2 {
            state.locks.remove(&key);
        }
    });
    for key in &keys {
        reserved_by(&store, *key, newer, random_context());
    }
    let mut transaction = transaction(older, lore_base::retry::retry(1, 1, 2));

    let (reserved, _) = reserve_and_record(&store, &mut transaction, &entries).await;

    assert_eq!(reserved.unwrap(), Reserved::Settled);
    assert_eq!(transaction.held(&entries).count(), WAITING);
}

/// A call given fewer entries than the transaction's earlier call fails as invalid arguments and
/// reserves nothing.
#[tokio::test(start_paused = true)]
async fn reserve_all_refuses_fewer_entries_than_its_earlier_call() {
    let entries = entries(4);
    let store = Recording::new();
    let mut transaction = transaction(TransactionId::now(), long_backoff());
    let (first, _) = reserve_and_record(&store, &mut transaction, &entries).await;
    assert_eq!(first.unwrap(), Reserved::Settled);
    let started = store.state().started.len();

    let (second, delivered) = reserve_and_record(&store, &mut transaction, &entries[..2]).await;

    assert!(second.unwrap_err().is_invalid_arguments());
    assert!(delivered.is_empty());
    assert_eq!(store.state().started.len(), started);
}

/// A backoff of ten seconds.
fn ten_second_backoff() -> Retry {
    lore_base::retry::retry(10_000, 10_000, 10)
}

/// A server context that `cancellation` cancels.
fn cancellable(cancellation: Cancellation) -> Arc<ExecutionContext> {
    Arc::new(
        ExecutionContext::new_server(
            LoreGlobalArgs::default(),
            lore_revision::relay::EventDispatcher::no_dispatch(),
            String::default(),
        )
        .with_cancellation(cancellation),
    )
}

/// A transaction cancelled while it backs off after a yield stops at once rather than at the end
/// of the backoff, starts no other attempt and fails as cancelled, holding nothing.
#[tokio::test(start_paused = true)]
async fn reserve_all_stops_at_a_cancel_during_a_yields_backoff() {
    let entries = entries(8);
    let cancellation = Cancellation::new();
    let cancel = cancellation.clone();
    let store = Recording::new().on_cancel(move |_| cancel.cancel());
    reserved_by(
        &store,
        entries[2].key,
        TransactionId::now(),
        random_context(),
    );
    let newer = TransactionId::now();
    let mut transaction = transaction(newer, ten_second_backoff());
    let started = Instant::now();

    let (reserved, _) = LORE_CONTEXT
        .scope(
            cancellable(cancellation),
            reserve_and_record(&store, &mut transaction, &entries),
        )
        .await;

    assert!(reserved.unwrap_err().is_cancelled());
    assert!(
        started.elapsed() < Duration::from_secs(1),
        "stopped after {:?}",
        started.elapsed()
    );
    assert_eq!(store.state().cancels.len(), 1);
    assert_eq!(store.state().started.len(), entries.len());
    assert_eq!(store.held_by(newer), 0);
}

/// A transaction cancelled while a key waits out its backoff on a newer transaction stops at once
/// rather than at the end of the backoff, failing as cancelled and holding nothing.
#[tokio::test(start_paused = true)]
async fn reserve_all_stops_at_a_cancel_during_a_waits_backoff() {
    let entries = entries(8);
    let store = Recording::new();
    let older = TransactionId::now();
    reserved_by(
        &store,
        entries[3].key,
        TransactionId::now(),
        random_context(),
    );
    let cancellation = Cancellation::new();
    let cancel = cancellation.clone();
    let mut transaction = transaction(older, ten_second_backoff());
    let started = Instant::now();

    let ((reserved, _), ()) = futures::join!(
        LORE_CONTEXT.scope(
            cancellable(cancellation),
            reserve_and_record(&store, &mut transaction, &entries),
        ),
        async move {
            tokio::time::sleep(Duration::from_secs(1)).await;
            cancel.cancel();
        },
    );

    assert!(reserved.unwrap_err().is_cancelled());
    assert!(
        started.elapsed() < Duration::from_secs(2),
        "stopped after {:?}",
        started.elapsed()
    );
    assert_eq!(store.held_by(older), 0);
    assert_eq!(transaction.held(&entries).count(), 0);
}

/// A transaction id's time is the Unix milliseconds its first 6 bytes hold, big-endian: an id
/// made now reads as a time between the clock's readings before and after it.
#[test]
fn a_transaction_id_reads_as_the_milliseconds_it_was_made_at() {
    let millis = 0x0193_4f2a_b6c1_u64;
    let mut bytes = [0xff; 16];
    bytes[..6].copy_from_slice(&millis.to_be_bytes()[2..]);
    assert_eq!(TransactionId::from_bytes(bytes).millis(), millis);

    let since_epoch = || {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("the clock is past the epoch")
            .as_millis() as u64
    };
    let before = since_epoch();
    let made = TransactionId::now().millis();
    let after = since_epoch();
    assert!(
        (before..=after).contains(&made),
        "{made} lies outside {before}..={after}"
    );
}

/// A transaction cancelled while it delivers its last outcome cancels what it holds and fails as
/// cancelled, rather than settling.
#[tokio::test(start_paused = true)]
async fn reserve_all_stops_at_a_cancel_during_its_last_delivery() {
    let entries = entries(3);
    let cancellation = Cancellation::new();
    let cancel = cancellation.clone();
    let store = Recording::new();
    let id = TransactionId::now();
    let mut transaction = transaction(id, long_backoff());
    let mut deliveries = 0;

    let reserved = LORE_CONTEXT
        .scope(
            cancellable(cancellation),
            reserve_all(&store, &mut transaction, &entries, |_, _| {
                deliveries += 1;
                if deliveries == entries.len() {
                    cancel.cancel();
                }
                std::future::ready(())
            }),
        )
        .await;

    assert!(reserved.unwrap_err().is_cancelled());
    assert_eq!(store.held_by(id), 0);
    assert_eq!(transaction.held(&entries).count(), 0);
}

/// A transaction cancelled once its deadline has stopped it starting reservations, while ones it
/// started before the deadline are still in flight, cancels what it holds and fails as cancelled
/// once they end, rather than settling.
#[tokio::test(start_paused = true)]
async fn reserve_all_stops_at_a_cancel_past_its_deadline() {
    let entries = entries(4);
    let deadline = Bounds::default().deadline;
    let store = Recording::new();
    for (late, entry) in entries.iter().skip(1).enumerate() {
        store
            .state()
            .delays
            .insert(entry.key, deadline + Duration::from_secs(late as u64 + 1));
    }
    let cancellation = Cancellation::new();
    let cancel = cancellation.clone();
    let id = TransactionId::now();
    let mut transaction = transaction(id, long_backoff());
    let mut deliveries = 0;

    let reserved = LORE_CONTEXT
        .scope(
            cancellable(cancellation),
            reserve_all(&store, &mut transaction, &entries, |_, _| {
                deliveries += 1;
                if deliveries == 3 {
                    cancel.cancel();
                }
                std::future::ready(())
            }),
        )
        .await;

    assert!(reserved.unwrap_err().is_cancelled());
    assert_eq!(store.state().started.len(), entries.len());
    assert_eq!(store.held_by(id), 0);
    assert_eq!(transaction.held(&entries).count(), 0);
}

/// Against a store whose reservations complete at their first poll, a transaction cancelled while
/// it delivers its first outcome starts no reservation after it, although its window holds others
/// it hasn't polled, and fails as cancelled, holding nothing.
#[tokio::test(start_paused = true)]
async fn reserve_all_starts_no_queued_reservation_after_a_cancel() {
    let entries = entries(2 * IN_FLIGHT);
    let store = Recording::new();
    for entry in &entries {
        store.state().delays.insert(entry.key, Duration::ZERO);
    }
    let cancellation = Cancellation::new();
    let cancel = cancellation.clone();
    let id = TransactionId::now();
    let mut transaction = transaction(id, long_backoff());
    let mut started_at_cancel = None;

    let reserved = LORE_CONTEXT
        .scope(
            cancellable(cancellation),
            reserve_all(&store, &mut transaction, &entries, |_, _| {
                if started_at_cancel.is_none() {
                    started_at_cancel = Some(store.state().started.len());
                    cancel.cancel();
                }
                std::future::ready(())
            }),
        )
        .await;

    assert!(reserved.unwrap_err().is_cancelled());
    assert_eq!(Some(store.state().started.len()), started_at_cancel);
    assert_eq!(store.state().cancels, [vec![(entries[0].key, false)]]);
    assert_eq!(store.held_by(id), 0);
    assert_eq!(transaction.held(&entries).count(), 0);
}

/// Against a store whose reservations complete at their first poll, a transaction whose deadline
/// passes while it delivers its first outcome starts no reservation after it, although its window
/// holds others it hasn't polled, and gives up, holding nothing.
#[tokio::test(start_paused = true)]
async fn reserve_all_starts_no_queued_reservation_past_its_deadline() {
    let entries = entries(2 * IN_FLIGHT);
    let store = Recording::new();
    for entry in &entries {
        store.state().delays.insert(entry.key, Duration::ZERO);
    }
    let deadline = Bounds::default().deadline;
    let id = TransactionId::now();
    let mut transaction = transaction(id, long_backoff());
    let mut deliveries = 0;

    let reserved = reserve_all(&store, &mut transaction, &entries, |_, _| {
        deliveries += 1;
        tokio::time::sleep(if deliveries == 1 {
            deadline
        } else {
            Duration::ZERO
        })
    })
    .await;

    assert_eq!(reserved.unwrap(), Reserved::GaveUp(GaveUp::Deadline));
    assert_eq!(store.state().started.len(), 1);
    assert_eq!(store.held_by(id), 0);
    assert_eq!(transaction.held(&entries).count(), 0);
}

/// A transaction's deadline ends [`DEADLINE_MARGIN_MS`] inside the reservation lease it is given,
/// and at once where the lease is shorter than the margin.
#[test]
fn bounds_within_a_lease_end_the_deadline_its_margin_inside_the_reservation_lease() {
    let lease = Lease {
        reservation_ms: 45_000,
        lock_ms: 1,
    };
    let short = Lease {
        reservation_ms: DEADLINE_MARGIN_MS - 1,
        lock_ms: 1,
    };

    assert_eq!(
        Bounds::within(&lease).deadline,
        Duration::from_millis(45_000 - DEADLINE_MARGIN_MS)
    );
    assert_eq!(Bounds::within(&short).deadline, Duration::ZERO);
    assert_eq!(
        Bounds::default().deadline,
        Duration::from_millis(Lease::default().reservation_ms - DEADLINE_MARGIN_MS)
    );
}

/// A call dropped while it delivers an outcome leaves that outcome undelivered, so a later call
/// reserves the entry again and delivers it.
#[tokio::test(start_paused = true)]
async fn reserve_all_delivers_again_an_outcome_whose_delivery_was_dropped() {
    let entries = entries(3);
    let store = Recording::new();
    let mut transaction = transaction(TransactionId::now(), long_backoff());
    let mut dropped_at = None;

    let dropped = tokio::time::timeout(
        Duration::from_secs(1),
        reserve_all(&store, &mut transaction, &entries, |index, _| {
            let first = dropped_at.is_none();
            dropped_at.get_or_insert(index);
            async move {
                if first {
                    std::future::pending::<()>().await;
                }
            }
        }),
    )
    .await;
    let (reserved, delivered) = reserve_and_record(&store, &mut transaction, &entries).await;

    assert!(dropped.is_err(), "the call ended before it was dropped");
    assert_eq!(reserved.unwrap(), Reserved::Settled);
    let dropped_at = dropped_at.unwrap();
    assert!(
        delivered.iter().any(|(index, _)| *index == dropped_at),
        "the dropped outcome is delivered"
    );
    assert_eq!(transaction.held(&entries).count(), entries.len());
}

/// A call after one dropped while its first entry's reservation is in flight reserves only the
/// entries with no outcome, not those the dropped call decided past it.
#[tokio::test(start_paused = true)]
async fn reserve_all_reserves_no_decided_entry_again_after_a_dropped_call() {
    let entries = entries(4);
    let store = Recording::new();
    store
        .state()
        .delays
        .insert(entries[0].key, Duration::from_secs(1));
    let mut transaction = transaction(TransactionId::now(), long_backoff());

    let dropped = tokio::time::timeout(
        DELAY * 2,
        reserve_and_record(&store, &mut transaction, &entries),
    )
    .await;
    let (reserved, delivered) = reserve_and_record(&store, &mut transaction, &entries).await;

    assert!(dropped.is_err(), "the call ended before it was dropped");
    assert_eq!(reserved.unwrap(), Reserved::Settled);
    assert_eq!(started_indexes(&store, &entries), [0, 1, 2, 3, 0]);
    assert_eq!(
        delivered
            .iter()
            .map(|(index, _)| *index)
            .collect::<Vec<_>>(),
        [0]
    );
    assert_eq!(transaction.held(&entries).count(), entries.len());
}

/// An entry that meets a newer transaction's reservation once the waiting entries' retry is due
/// waits a backoff before it reserves again, with the entries that waited before it.
#[tokio::test(start_paused = true)]
async fn reserve_all_takes_a_backoff_for_an_entry_that_waits_once_the_retry_is_due() {
    const BACKOFF: Duration = Duration::from_millis(10);
    let entries = entries(2);
    let begun = Instant::now();
    let starts = Arc::new(Mutex::new(Vec::new()));
    let recorded = starts.clone();
    let mut attempts: HashMap<Hash, usize> = HashMap::new();
    let store = Recording::new().on_start(move |state, key| {
        recorded.lock().unwrap().push((key, begun.elapsed()));
        let attempt = attempts.entry(key).or_default();
        *attempt += 1;
        if *attempt == 2 {
            state.locks.remove(&key);
        }
    });
    let older = TransactionId::now();
    let newer = TransactionId::now();
    for entry in &entries {
        reserved_by(&store, entry.key, newer, random_context());
    }
    store.state().delays.insert(entries[1].key, DELAY + BACKOFF);
    let mut transaction = transaction(older, lore_base::retry::retry_with_jitter(10, 10, 100, 0.0));

    let (reserved, _) = reserve_and_record(&store, &mut transaction, &entries).await;

    assert_eq!(reserved.unwrap(), Reserved::Settled);
    let retried = starts
        .lock()
        .unwrap()
        .iter()
        .filter(|(key, _)| *key == entries[1].key)
        .map(|(_, at)| *at)
        .nth(1)
        .unwrap();
    assert!(
        retried >= DELAY + 2 * BACKOFF,
        "the entry reserved again after {retried:?}"
    );
}

/// A transaction that waits on a newer transaction's reservation, for `entries`, with the key of
/// entry `waits_at` held by that reservation.
fn waiting_on_a_newer_transaction(
    store: &Recording,
    entries: &[Reservation],
    waits_at: usize,
) -> Transaction {
    let older = TransactionId::now();
    reserved_by(
        store,
        entries[waits_at].key,
        TransactionId::now(),
        random_context(),
    );
    transaction(older, long_backoff())
}

/// A transaction that gives up at its deadline and is cancelled while it rolls back what it holds
/// fails as cancelled once the rollback ends, holding nothing.
#[tokio::test(start_paused = true)]
async fn reserve_all_stops_at_a_cancel_during_its_rollback_at_its_deadline() {
    let entries = entries(8);
    let cancellation = Cancellation::new();
    let cancel = cancellation.clone();
    let store = Recording::new().on_cancel(move |_| cancel.cancel());
    let mut transaction = waiting_on_a_newer_transaction(&store, &entries, 5);

    let (reserved, _) = LORE_CONTEXT
        .scope(
            cancellable(cancellation),
            reserve_and_record(&store, &mut transaction, &entries),
        )
        .await;

    assert!(reserved.unwrap_err().is_cancelled());
    assert_eq!(store.state().cancels.len(), 1);
    assert_eq!(store.held_by(transaction.id), 0);
    assert_eq!(transaction.held(&entries).count(), 0);
}

/// A transaction that gives up at its deadline and is cancelled while it delivers the conflict
/// it waited on fails as cancelled, holding nothing.
#[tokio::test(start_paused = true)]
async fn reserve_all_stops_at_a_cancel_during_its_conflict_delivery_at_its_deadline() {
    let entries = entries(8);
    let cancellation = Cancellation::new();
    let cancel = cancellation.clone();
    let store = Recording::new();
    let mut transaction = waiting_on_a_newer_transaction(&store, &entries, 5);

    let reserved = LORE_CONTEXT
        .scope(
            cancellable(cancellation),
            reserve_all(&store, &mut transaction, &entries, |_, outcome| {
                if matches!(outcome, Err(ReservationFailure::Conflict(_))) {
                    cancel.cancel();
                }
                std::future::ready(())
            }),
        )
        .await;

    assert!(reserved.unwrap_err().is_cancelled());
    assert_eq!(store.held_by(transaction.id), 0);
    assert_eq!(transaction.held(&entries).count(), 0);
}

/// A transaction cancelled while a yield rolls back what it holds, whose backoff has then run out,
/// fails as cancelled, holding nothing.
#[tokio::test(start_paused = true)]
async fn reserve_all_stops_at_a_cancel_during_a_yields_rollback_once_its_backoff_runs_out() {
    let entries = entries(8);
    let cancellation = Cancellation::new();
    let cancel = cancellation.clone();
    let store = Recording::new().on_cancel(move |_| cancel.cancel());
    reserved_by(
        &store,
        entries[2].key,
        TransactionId::now(),
        random_context(),
    );
    let newer = TransactionId::now();
    let mut transaction = transaction(newer, lore_base::retry::retry(1, 1, 0));

    let (reserved, _) = LORE_CONTEXT
        .scope(
            cancellable(cancellation),
            reserve_and_record(&store, &mut transaction, &entries),
        )
        .await;

    assert!(reserved.unwrap_err().is_cancelled());
    assert_eq!(store.state().cancels.len(), 1);
    assert_eq!(store.held_by(newer), 0);
    assert_eq!(transaction.held(&entries).count(), 0);
}

/// A transaction cancelled between two polls of its window, while the window holds reservations
/// it hasn't polled, starts none of them, and fails as cancelled holding nothing. Its first poll
/// starts fewer than the window holds: `FuturesUnordered` returns Pending once some of its futures
/// have woken themselves.
#[tokio::test(start_paused = true)]
async fn reserve_all_starts_no_queued_reservation_at_a_cancel_between_two_polls() {
    let entries = entries(IN_FLIGHT);
    let store = Recording::new();
    store.state().yields_first = true;
    let cancellation = Cancellation::new();
    let cancel = cancellation.clone();
    let id = TransactionId::now();
    let mut transaction = transaction(id, long_backoff());

    let ((reserved, _), ()) = futures::join!(
        LORE_CONTEXT.scope(
            cancellable(cancellation),
            reserve_and_record(&store, &mut transaction, &entries),
        ),
        async move { cancel.cancel() },
    );

    assert!(reserved.unwrap_err().is_cancelled());
    assert!(store.state().started.len() < IN_FLIGHT);
    assert_eq!(store.held_by(id), 0);
    assert_eq!(transaction.held(&entries).count(), 0);
}

/// A call dropped while a yield's rollback has dropped some of the transaction's keys leaves the
/// transaction holding none of them, so a later call reserves them again and holds only keys the
/// store holds for it.
#[tokio::test(start_paused = true)]
async fn reserve_all_holds_only_stored_keys_after_a_call_dropped_during_its_rollback() {
    const YIELDS_AT: usize = 3;
    let entries = entries(8);
    let store = Recording::new();
    reserved_by(
        &store,
        entries[YIELDS_AT].key,
        TransactionId::now(),
        random_context(),
    );
    store.state().stalling_cancel = Some(1);
    let id = TransactionId::now();
    let mut transaction = transaction(id, long_backoff());

    let dropped = tokio::time::timeout(
        Duration::from_secs(1),
        reserve_and_record(&store, &mut transaction, &entries),
    )
    .await;
    store.state().locks.remove(&entries[YIELDS_AT].key);
    let (reserved, _) = reserve_and_record(&store, &mut transaction, &entries).await;

    assert!(dropped.is_err(), "the call ended before it was dropped");
    assert_eq!(reserved.unwrap(), Reserved::Settled);
    let state = store.state();
    for (_, (key, _)) in transaction.held(&entries) {
        assert!(
            state
                .locks
                .get(&key)
                .is_some_and(|lock| lock.transaction == id),
            "the transaction holds a key the store doesn't hold for it"
        );
    }
    assert_eq!(transaction.held(&entries).count(), entries.len());
}

/// A transaction whose yield's cancel failed, cancelled again once it has started the retries of
/// some of the keys it was cancelling and before it polls the others, cancels every key it was
/// cancelling, with whether each reservation found a chain, and the store holds none of them.
#[tokio::test(start_paused = true)]
async fn reserve_all_cancels_the_keys_a_failed_cancel_left_when_cancelled_before_their_retries() {
    let entries = entries(8);
    let store = Recording::new();
    let mut transaction = rolled_back_in_vain(&store, &entries).await;
    let newer = transaction.id;
    store.state().yields_first = true;
    let cancellation = Cancellation::new();
    let cancel = cancellation.clone();

    let ((reserved, _), ()) = futures::join!(
        LORE_CONTEXT.scope(
            cancellable(cancellation),
            reserve_and_record(&store, &mut transaction, &entries),
        ),
        async move { cancel.cancel() },
    );

    assert!(reserved.unwrap_err().is_cancelled());
    assert_eq!(store.held_by(newer), 0);
    assert!(
        store
            .state()
            .cancels
            .last()
            .unwrap()
            .contains(&(entries[2].key, true))
    );
    assert_eq!(transaction.held(&entries).count(), 0);
}

/// A transaction whose yield's cancel failed, and whose retry of a key it was cancelling then fails
/// in the store, leaves that key to a later cancel, with whether its reservation found a chain.
#[tokio::test(start_paused = true)]
async fn reserve_all_leaves_a_key_to_a_later_cancel_when_its_retry_fails_in_the_store() {
    let entries = entries(8);
    let store = Recording::new();
    let mut transaction = rolled_back_in_vain(&store, &entries).await;
    let newer = transaction.id;
    store.state().failing_reservations = true;

    let (retried, _) = reserve_and_record(&store, &mut transaction, &entries).await;
    assert_eq!(transaction.held(&entries).count(), 0);
    cancel(&store, &mut transaction, &entries).await.unwrap();

    assert_eq!(retried.unwrap(), Reserved::Settled);
    assert!(
        store
            .state()
            .cancels
            .last()
            .unwrap()
            .contains(&(entries[2].key, true))
    );
    assert_eq!(store.held_by(newer), 0);
}

/// A transaction whose reservations the store applies and then fails, as a write whose answer
/// times out, holds none of their keys, and its cancel drops them all.
#[tokio::test(start_paused = true)]
async fn reserve_all_leaves_a_key_whose_reservation_failed_in_the_store_to_its_cancel() {
    let entries = entries(4);
    let id = TransactionId::now();
    let owner: Arc<str> = "alice".into();
    let store = Recording::new().on_start(move |state, key| {
        state
            .locks
            .insert(key, lock_of(id, random_context(), &owner, false));
    });
    store.state().failing_reservations = true;
    let mut transaction = transaction(id, long_backoff());

    let (reserved, delivered) = reserve_and_record(&store, &mut transaction, &entries).await;
    assert_eq!(transaction.held(&entries).count(), 0);
    cancel(&store, &mut transaction, &entries).await.unwrap();

    assert_eq!(reserved.unwrap(), Reserved::Settled);
    assert_eq!(delivered.len(), entries.len());
    assert_eq!(store.held_by(id), 0);
}

/// A call dropped while it delivers a later entry's outcome, with an earlier entry's reservation
/// still in flight, leaves the later key to the cancel of a resumed call cancelled before that
/// key's retry starts, and the store then holds no key for the transaction.
#[tokio::test(start_paused = true)]
async fn reserve_all_cancels_a_key_a_dropped_call_reserved_when_cancelled_before_its_retry() {
    let entries = entries(2);
    let store = Recording::new();
    store
        .state()
        .delays
        .insert(entries[0].key, Duration::from_secs(1));
    let id = TransactionId::now();
    let mut transaction = transaction(id, long_backoff());
    let dropped = tokio::time::timeout(
        DELAY * 4,
        reserve_all(&store, &mut transaction, &entries, |index, _| async move {
            if index == 1 {
                std::future::pending::<()>().await;
            }
        }),
    )
    .await;
    assert!(dropped.is_err(), "the call ended before it was dropped");
    assert_eq!(store.held_by(id), 1);
    for entry in &entries {
        store.state().delays.insert(entry.key, Duration::ZERO);
    }
    let cancellation = Cancellation::new();
    let cancel = cancellation.clone();

    let reserved = LORE_CONTEXT
        .scope(
            cancellable(cancellation),
            reserve_all(&store, &mut transaction, &entries, |_, _| {
                cancel.cancel();
                std::future::ready(())
            }),
        )
        .await;

    assert!(reserved.unwrap_err().is_cancelled());
    assert_eq!(started_indexes(&store, &entries), [0, 1, 0]);
    assert_eq!(store.held_by(id), 0);
    assert_eq!(transaction.held(&entries).count(), 0);
}

/// A transaction whose rollback's cancel failed, and whose retries then all fail in the store,
/// gives every entry an outcome, those past the window of the keys it was cancelling included,
/// and its cancel drops every key.
#[tokio::test(start_paused = true)]
async fn reserve_all_gives_every_entry_an_outcome_when_retries_of_unsettled_keys_fail() {
    let entries = entries(IN_FLIGHT + 8);
    let store = Recording::new();
    let mut transaction = rolled_back_in_vain(&store, &entries).await;
    store.state().failing_reservations = true;

    let (retried, delivered) = reserve_and_record(&store, &mut transaction, &entries).await;
    assert_eq!(transaction.held(&entries).count(), 0);
    cancel(&store, &mut transaction, &entries).await.unwrap();

    assert_eq!(retried.unwrap(), Reserved::Settled);
    let mut indexes: Vec<usize> = delivered.iter().map(|(index, _)| *index).collect();
    indexes.sort_unstable();
    indexes.dedup();
    assert_eq!(indexes, (0..entries.len()).collect::<Vec<_>>());
    assert_eq!(store.held_by(transaction.id), 0);
}

/// A transaction whose last reservation, started before its deadline, completes once its first
/// reservation's lease has lapsed gives up at its deadline rather than settling, and the store
/// holds none of its keys.
#[tokio::test(start_paused = true)]
async fn reserve_all_gives_up_when_its_last_outcome_arrives_after_its_first_reservation_lapses() {
    let entries = entries(2);
    let store = Recording::new();
    let lease = Duration::from_millis(Lease::default().reservation_ms);
    store
        .state()
        .delays
        .insert(entries[1].key, lease + 2 * DELAY);
    let id = TransactionId::now();
    let mut transaction = transaction(id, long_backoff());

    let (reserved, _) = reserve_and_record(&store, &mut transaction, &entries).await;

    assert_eq!(reserved.unwrap(), Reserved::GaveUp(GaveUp::Deadline));
    assert_eq!(store.held_by(id), 0);
    assert_eq!(transaction.held(&entries).count(), 0);
}

/// A transaction whose last reservation completes at its settle cutoff, [`CONFIRM_MARGIN_MS`]
/// inside the lease of its first reservation, which is still live, gives up at its deadline
/// rather than settling, and the store holds none of its keys.
#[tokio::test(start_paused = true)]
async fn reserve_all_gives_up_when_its_last_outcome_arrives_at_its_settle_cutoff() {
    let entries = entries(2);
    let store = Recording::new();
    let cutoff = Duration::from_millis(Lease::default().reservation_ms - CONFIRM_MARGIN_MS);
    store.state().delays.insert(entries[1].key, cutoff);
    let id = TransactionId::now();
    let mut transaction = transaction(id, long_backoff());

    let (reserved, _) = reserve_and_record(&store, &mut transaction, &entries).await;

    assert_eq!(reserved.unwrap(), Reserved::GaveUp(GaveUp::Deadline));
    assert_eq!(store.held_by(id), 0);
    assert_eq!(transaction.held(&entries).count(), 0);
}

/// A cancel given fewer entries than the transaction's last call fails as invalid arguments,
/// cancels nothing, and leaves the transaction holding every key it held.
#[tokio::test(start_paused = true)]
async fn cancel_refuses_fewer_entries_than_the_transactions_last_call() {
    let entries = entries(4);
    let store = Recording::new();
    let id = TransactionId::now();
    let mut transaction = transaction(id, long_backoff());
    let (reserved, _) = reserve_and_record(&store, &mut transaction, &entries).await;
    assert_eq!(reserved.unwrap(), Reserved::Settled);

    let cancelled = cancel(&store, &mut transaction, &entries[..2]).await;

    assert!(cancelled.unwrap_err().is_invalid_arguments());
    assert_eq!(store.held_by(id), entries.len());
    assert_eq!(transaction.held(&entries).count(), entries.len());
}
