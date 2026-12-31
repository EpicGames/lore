// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
//! [`DynamoDbCausalLockStore`], the causal lock store in one `DynamoDB` table.
//!
//! # Items
//!
//! The table's only key is the partition key [`KEY`], `k`, 32 bytes of binary. An entry item
//! lives under its [`entry_key`](lore_revision::lock::causal::entry_key), a BLAKE3 hash of the
//! salt, `unmergeable-entry`, the repository, the scope and the file, and carries both halves of
//! the file's state in the scope. An item left with neither half is deleted, unless that delete
//! fails after the write that emptied the item applied: the item then stays, in neither index,
//! until the file's next lock reuses it.
//!
//! The chain, which persists:
//!
//! - `revision`, binary, 32 bytes, on a latest entry: the revision that produced the content.
//! - `content`, binary, 32 bytes, with `revision`: the file's content hash.
//! - `deleted`, binary, 32 bytes, on a tombstone: the revision that concluded the delete.
//! - `off_protocol`, a map, after an off-protocol edit: its `revision` (binary, 32 bytes), its
//!   `branch` (binary, 16 bytes) and when it landed, `at` (a number, in Unix milliseconds).
//! - `kept`, a number, with `revision`, written only where `revision` kept the file's content from
//!   its first parent ([`Latest::kept`]): 1 where the first slot of the file's history there is the
//!   holder's edit, 2 where that slot only carried the content.
//! - `pending`, a Boolean, without `revision`: the file waits for its own backfill.
//! - `sp` and `ss`, binary, 17 and 16 bytes, with `revision` or `pending`: the `scope` index's
//!   keys.
//!
//! The lock, present only while a lock is held:
//!
//! - `holder`, binary, 16 bytes: the holder branch.
//! - `owner_id`, a string: the user who acquired the lock.
//! - `transaction`, binary, 16 bytes: the acquisition that took the lock or moved it.
//! - `confirmed`, a Boolean: whether the reservation is confirmed.
//! - `expires_at`, a number: the expiry, in Unix milliseconds.
//! - `observed_latest`, binary, 32 bytes, from the confirm of a lock granted against a chain
//!   revision: that revision.
//! - `granted_content`, binary, 32 bytes, absent on a deleted file: the file's content at the
//!   holder branch.
//! - `node_id`, a number: the file's node at the holder branch.
//! - `resolved_revision`, binary, 32 bytes: the revision `node_id` was resolved against.
//! - `legacy_path`: written by no operation of this store, and removed by a reservation, a move
//!   and every write that removes the lock.
//! - `hp` and `hs`, binary, 17 and 48 bytes: the `held` index's keys.
//!
//! A repository's backfill item lives under its [`backfill_key`], a BLAKE3 hash of the salt,
//! `unmergeable-backfill` and the repository, and carries `k` and `pending_extensions`, a list of
//! strings: the extensions waiting for their own backfill. Neither index lists it.
//!
//! # Indexes
//!
//! Two sparse `KEYS_ONLY` global secondary indexes serve the listings. A row holds the table key
//! and the index's keys, with their names, which is what `DynamoDB` charges a listing for.
//!
//! - [`HELD_INDEX`] lists an item while it carries a lock. Its partition key [`HELD_PK`] is the
//!   repository and a shard, 17 bytes, and its sort key [`HELD_SK`] the scope, the holder branch
//!   and the file, 48 bytes. A row is about 102 bytes.
//! - [`SCOPE_INDEX`] lists an item while it carries a latest entry or a pending mark. Its
//!   partition key [`SCOPE_PK`] is the first 16 bytes of a BLAKE3 hash of the salt,
//!   `causal-scope-index`, the repository and the scope, and a shard, 17 bytes, and its sort key
//!   [`SCOPE_SK`] the file, 16 bytes. A row is about 70 bytes.
//!
//! An item's shard is its entry key's last byte modulo [`SHARDS`]. The ids, the prefix and the
//! shard are written as raw bytes in the order named.
//!
//! # Design
//!
//! - One item per `(repository, scope, file)` holds both halves, so an acquisition is one
//!   conditional `UpdateItem` that takes the lock and returns the chain state it found.
//! - Every write of an entry is one conditional `UpdateItem` or `DeleteItem` on one item:
//!   `BatchWriteItem` ignores conditions and writes whole items, and `TransactWriteItems` caps its
//!   width.
//! - The table's key is a uniform hash and needs no shard. An index partition keyed by the
//!   repository or the scope alone would put every lock or chain write of a repository or a scope
//!   on one key range, which throttles: writing 100,000 rows to one such partition was measured
//!   to throttle 2,680 calls with `IndexWriteKeyRangeThroughputExceeded`, against none across 64
//!   shards. 64 shards keep a 100,000-lock repository under about 2,000 rows per index partition.
//!   A listing queries every shard, at most [`IN_FLIGHT`] at once.
//! - An index partition key carries the repository, or the hash of the repository and the scope,
//!   because the hashed `k` can't be listed by prefix. The scope is hashed together with the
//!   repository because clients choose scope ids, so one id in two repositories names separate
//!   partitions.
//! - The `held` sort key leads with the scope, then the branch, so a scope and a branch each list
//!   by the sort key's prefix, and a repository by its partitions alone.
//! - The index key attributes have two-letter names, since `DynamoDB` stores each attribute's
//!   name in every index row.
//! - No index lists the transaction: a transaction's reservations would share one partition key.
//!   None lists the owner: it would add an index write to every reservation, and a listing of a
//!   user's locks reads the `held` index over a repository, a scope or a branch and keeps the
//!   user's.

use std::collections::HashMap;
use std::collections::HashSet;
use std::future::Future;
use std::pin::pin;
use std::sync::Arc;
use std::sync::LazyLock;
use std::sync::atomic::AtomicBool;
use std::time::Duration;
use std::time::Instant;

use async_trait::async_trait;
use futures::FutureExt;
use futures::Stream;
use futures::StreamExt;
use futures::TryStreamExt;
use futures::future::Either;
use futures::stream;
use futures::stream::FuturesUnordered;
use lore_base::error::Unavailable;
use lore_base::types::Context;
use lore_base::types::Hash;
use lore_error_set::prelude::*;
use lore_revision::lock::LockError;
use lore_revision::lock::causal::BackfillState;
use lore_revision::lock::causal::CausalLockStore;
use lore_revision::lock::causal::Chain;
use lore_revision::lock::causal::Clock;
use lore_revision::lock::causal::Conclusion;
use lore_revision::lock::causal::FileKey;
use lore_revision::lock::causal::HeldFilter;
use lore_revision::lock::causal::HeldLock;
use lore_revision::lock::causal::HeldRange;
use lore_revision::lock::causal::HeldStream;
use lore_revision::lock::causal::IN_FLIGHT;
use lore_revision::lock::causal::Kept;
use lore_revision::lock::causal::KeyStream;
use lore_revision::lock::causal::Latest;
use lore_revision::lock::causal::Lease;
use lore_revision::lock::causal::LockHolder;
use lore_revision::lock::causal::Move;
use lore_revision::lock::causal::OffProtocol;
use lore_revision::lock::causal::REAP_BATCH;
use lore_revision::lock::causal::ReapSink;
use lore_revision::lock::causal::Reaped;
use lore_revision::lock::causal::Released;
use lore_revision::lock::causal::ReleasedLock;
use lore_revision::lock::causal::Reservation;
use lore_revision::lock::causal::ReservationConflict;
use lore_revision::lock::causal::ReservationFailure;
use lore_revision::lock::causal::Seed;
use lore_revision::lock::causal::TransactionId;
use lore_revision::lock::causal::backfill_key;
use lore_revision::lock::causal::hand_reaped;
use lore_revision::lock::causal::metrics::CausalLockMetrics;
use lore_revision::lock::causal::metrics::Operation;
use lore_revision::lore::BranchId;
use lore_revision::lore::RepositoryId;
use parking_lot::Mutex;
use tracing::warn;

use crate::aws::dynamodb::QueryOutput;
use crate::aws::dynamodb::UpdateItemOutput;
use crate::aws::error::AwsCallError;
use crate::aws::error::ErrorPayload;
use crate::aws::item::AttributeValue;
use crate::aws::item::Blob;
use crate::aws::item::ByteStr;
use crate::aws::item::Item;
use crate::aws_error::AwsError;
use crate::dynamodb::BATCH_GET_ITEM_MAX_COUNT;
use crate::dynamodb::ConditionParts;
use crate::dynamodb::DynamoDb;
use crate::dynamodb::DynamoDbQuery;
use crate::dynamodb::DynamoError;
use crate::dynamodb::ExprNames;
use crate::dynamodb::ExprValues;
use crate::dynamodb::ItemAttributes;
use crate::dynamodb::Projection;
use crate::dynamodb::ReturnValue;
use crate::dynamodb::Update;
use crate::dynamodb::UpdateValues;
use crate::dynamodb::ensure_cursor_advanced;
use crate::store::lock_store::is_retried;
use crate::store::lock_store::lock_failure;
use crate::store::maybe_applied;
use crate::store::with_backoff;

/// The table's partition key: the entry key, or a repository's backfill key.
pub const KEY: &str = "k";
/// The `held` index's partition key: the repository and a shard, 17 bytes.
pub const HELD_PK: &str = "hp";
/// The `held` index's sort key: the scope, the holder branch and the file, 48 bytes.
pub const HELD_SK: &str = "hs";
/// The `scope` index's partition key: the first 16 bytes of a hash of the repository and the
/// scope, and a shard, 17 bytes.
pub const SCOPE_PK: &str = "sp";
/// The `scope` index's sort key: the file, 16 bytes.
pub const SCOPE_SK: &str = "ss";
/// The index of the items that carry a lock.
pub const HELD_INDEX: &str = "held";
/// The index of the items that carry a latest entry or a pending mark.
pub const SCOPE_INDEX: &str = "scope";
/// How long a write usually takes to show in the `scope` index, which
/// [`CausalLockStore::scope_index_lag`] answers. `DynamoDB` propagates a write to a global
/// secondary index asynchronously, with no bound on the delay: a single write shows within a
/// fraction of a second, and after a bulk write of 100,000 rows the sharded index listed every row
/// 5 to 7.5 seconds after the last write. Eight seconds cover that measurement, so a listing after
/// them is best effort.
const SCOPE_INDEX_LAG: Duration = Duration::from_secs(8);
/// How long [`CausalLockStore::count`] answers the item count it last read, in milliseconds, before
/// it calls `DescribeTable` again: an hour. `DynamoDB` refreshes a table's `ItemCount` about every
/// six hours, so a read more often than that mostly repeats the last one. A store then calls
/// `DescribeTable` at most once an hour while its reads succeed, however often the count is
/// sampled.
pub const COUNT_REFRESH_MS: u64 = 60 * 60 * 1_000;
/// How many shards each index partition key spreads over.
#[lore_macro::test_pub]
const SHARDS: u8 = 64;

/// How many keys one batch read asks for at most, in requests of [`BATCH_GET_ITEM_MAX_COUNT`]
/// that run together.
#[lore_macro::test_pub]
const READ_WINDOW: usize = BATCH_GET_ITEM_MAX_COUNT * 16;

/// How many times [`CausalLockStore::set_pending_extensions`] writes the list again after a
/// concurrent change refused its write.
const PENDING_EXTENSIONS_ATTEMPTS: usize = 16;

const HOLDER: &str = "holder";
const OWNER: &str = "owner_id";
const TRANSACTION: &str = "transaction";
const CONFIRMED: &str = "confirmed";
const OBSERVED_LATEST: &str = "observed_latest";
const GRANTED_CONTENT: &str = "granted_content";
const EXPIRES_AT: &str = "expires_at";
const NODE_ID: &str = "node_id";
const RESOLVED_REVISION: &str = "resolved_revision";
const REVISION: &str = "revision";
const CONTENT: &str = "content";
const DELETED: &str = "deleted";
const OFF_PROTOCOL: &str = "off_protocol";
const KEPT: &str = "kept";
const PENDING: &str = "pending";
const PENDING_EXTENSIONS: &str = "pending_extensions";
const OFF_PROTOCOL_REVISION: &str = "revision";
const OFF_PROTOCOL_BRANCH: &str = "branch";
const OFF_PROTOCOL_AT: &str = "at";

/// `transaction` is a reserved word in expressions, so they name it through this placeholder.
const TRANSACTION_NAME: (&str, &str) = ("#transaction", TRANSACTION);

/// What the reaper reads of each listed item, no more than an [`Item`] holds inline.
const REAP_PROJECTION: Projection = Projection {
    expression: "k, expires_at, #transaction",
    names: &[TRANSACTION_NAME],
};

/// What [`CausalLockStore::latest`] reads of each item: its key and what [`read_chain`] reads.
const LATEST_PROJECTION: Projection = Projection {
    expression: "k, revision, content, deleted, off_protocol, kept, pending",
    names: &[],
};

/// The attributes [`is_bare`] reads.
const BARE_ATTRIBUTES: ItemAttributes = ItemAttributes::Only(&[HOLDER, REVISION, PENDING]);
/// The attributes [`lock_session`] reads.
const SESSION_ATTRIBUTES: ItemAttributes = ItemAttributes::Only(&[HOLDER, TRANSACTION, CONFIRMED]);
/// The attributes [`held_by`] reads.
const HOLDER_ATTRIBUTES: ItemAttributes = ItemAttributes::Only(&[HOLDER, OWNER]);
/// The attributes of a released lock that [`released_lock`] reads where its caller names the
/// lock's file, and those that tell whether the item carries a chain or a pending mark, which an
/// update that removes the lock hands back as the item was, so that the item left bare is deleted.
/// The `held` sort key, which would name the file, is left out: at 48 bytes it spills out of a
/// blob's inline bytes, so decoding it would allocate per lock.
const RELEASED_ATTRIBUTES: ItemAttributes = ItemAttributes::Only(&[
    HELD_PK,
    HOLDER,
    OWNER,
    TRANSACTION,
    CONFIRMED,
    NODE_ID,
    RESOLVED_REVISION,
    REVISION,
    PENDING,
]);
/// [`RELEASED_ATTRIBUTES`] and the `held` sort key, from which [`released_lock`] reads the file of
/// a lock the reaper released, whose caller names no file.
const REAPED_ATTRIBUTES: ItemAttributes = ItemAttributes::Only(&[
    HELD_PK,
    HOLDER,
    OWNER,
    TRANSACTION,
    CONFIRMED,
    NODE_ID,
    RESOLVED_REVISION,
    HELD_SK,
    REVISION,
    PENDING,
]);
/// What a listing reads of an index row: the entry key alone. The `held` row's 48-byte sort key
/// would spill out of a blob's inline bytes, so decoding it would allocate per row.
const INDEX_ROW_ATTRIBUTES: ItemAttributes = ItemAttributes::Only(&[KEY]);
/// The attributes [`lock_session`] and [`lock_expiry`] read, and with them [`already_moved`].
const EXPIRY_ATTRIBUTES: ItemAttributes =
    ItemAttributes::Only(&[HOLDER, TRANSACTION, CONFIRMED, EXPIRES_AT]);
/// The attribute that tells whether an item carries a lock.
const LOCK_ATTRIBUTES: ItemAttributes = ItemAttributes::Only(&[HOLDER]);
/// The attributes that tell whether an item carries a chain or a pending mark.
const CHAIN_PRESENCE_ATTRIBUTES: ItemAttributes = ItemAttributes::Only(&[REVISION, PENDING]);
/// The attributes [`read_chain`] reads.
const CHAIN_ATTRIBUTES: ItemAttributes =
    ItemAttributes::Only(&[REVISION, CONTENT, DELETED, OFF_PROTOCOL, KEPT, PENDING]);
/// The attributes [`already_concluded`] reads.
const CONCLUDED_ATTRIBUTES: ItemAttributes = ItemAttributes::Only(&[
    HOLDER,
    REVISION,
    CONTENT,
    DELETED,
    OFF_PROTOCOL,
    KEPT,
    PENDING,
]);

/// Every lock attribute, as an expression lists them. No operation of this store writes
/// `legacy_path`; a reservation, a move and every write that removes the lock remove it.
macro_rules! lock_attributes {
    () => {
        "holder, owner_id, #transaction, confirmed, observed_latest, granted_content, expires_at, \
         node_id, resolved_revision, legacy_path, hp, hs"
    };
}

/// The attributes of a reservation's grant, set by every reservation.
macro_rules! reservation_set {
    () => {
        "SET holder = :holder, owner_id = :owner, #transaction = :transaction, \
         confirmed = :false, expires_at = :expires_at, node_id = :node_id, \
         resolved_revision = :resolved_revision, hp = :held_pk, hs = :held_sk"
    };
}

/// The attributes of a latest entry, set by every conclusion and seed.
macro_rules! latest_set {
    () => {
        "SET revision = :revision, content = :content, sp = :scope_pk, ss = :scope_sk"
    };
}

const REMOVE_LOCK: &str = concat!("REMOVE ", lock_attributes!());
const REMOVE_CHAIN: &str = "REMOVE revision, content, deleted, off_protocol, kept, pending, sp, ss";

const RESERVE_CONDITION: &str = "attribute_not_exists(holder) OR expires_at < :now OR \
                                 (#transaction = :transaction AND confirmed = :false)";
const RESERVE_GRANTED: &str = concat!(
    reservation_set!(),
    ", granted_content = :granted_content REMOVE observed_latest, legacy_path"
);
const RESERVE_DELETED: &str = concat!(
    reservation_set!(),
    " REMOVE observed_latest, legacy_path, granted_content"
);

const CONFIRM_CONDITION: &str =
    "#transaction = :transaction AND confirmed = :false AND expires_at >= :now";
const CONFIRM_OBSERVED: &str =
    "SET confirmed = :true, expires_at = :expires_at, observed_latest = :observed_latest";
const CONFIRM_UNOBSERVED: &str =
    "SET confirmed = :true, expires_at = :expires_at REMOVE observed_latest";

const UNRESERVE_CONDITION: &str = "#transaction = :transaction AND confirmed = :false";
const CANCEL_DELETE: &str = "#transaction = :transaction AND confirmed = :false AND \
                             attribute_not_exists(revision) AND attribute_not_exists(pending)";

const MOVE_CONDITION: &str = "holder = :from AND owner_id = :owner AND \
                              #transaction = :from_transaction AND confirmed = :true AND \
                              expires_at >= :now";
const MOVE_GRANTED: &str = "SET holder = :holder, #transaction = :transaction, \
                            expires_at = :expires_at, granted_content = :granted_content, \
                            node_id = :node_id, resolved_revision = :resolved_revision, \
                            hs = :held_sk REMOVE legacy_path";
const MOVE_DELETED: &str = "SET holder = :holder, #transaction = :transaction, \
                            expires_at = :expires_at, node_id = :node_id, \
                            resolved_revision = :resolved_revision, hs = :held_sk \
                            REMOVE legacy_path, granted_content";

const RENEW_CONDITION: &str = "holder = :holder AND confirmed = :true AND expires_at >= :now";
const RENEW_OWNER_CONDITION: &str =
    "holder = :holder AND owner_id = :owner AND confirmed = :true AND expires_at >= :now";
const RENEW: &str = "SET expires_at = :expires_at";

const HELD_BY: &str = "holder = :holder";
const HELD_BY_OWNER: &str = "holder = :holder AND owner_id = :owner";
const RELEASE_DELETE: &str =
    "holder = :holder AND attribute_not_exists(revision) AND attribute_not_exists(pending)";
const RELEASE_OWNER_DELETE: &str = "holder = :holder AND owner_id = :owner AND \
                                    attribute_not_exists(revision) AND \
                                    attribute_not_exists(pending)";

const TAKEN: &str = "#transaction = :transaction";
const RELEASE_TAKEN_DELETE: &str = "#transaction = :transaction AND \
                                    attribute_not_exists(revision) AND \
                                    attribute_not_exists(pending)";

const CONCLUDE_CONDITION: &str = "holder = :holder AND owner_id = :owner AND \
                                  #transaction = :transaction AND confirmed = :true";

const NO_CHAIN: &str = "attribute_not_exists(revision) AND attribute_not_exists(pending)";
const OWNED_NO_CHAIN: &str =
    "owner_id = :owner AND attribute_not_exists(revision) AND attribute_not_exists(pending)";
const OWNED: &str = "owner_id = :owner";
const HAS_ITEM: &str = "attribute_exists(k)";
const HAS_LOCK: &str = "attribute_exists(holder)";
const NO_LOCK: &str = "attribute_not_exists(holder)";
const BARE: &str = "attribute_not_exists(holder) AND attribute_not_exists(revision) AND \
                    attribute_not_exists(pending)";

const SEED_CONDITION: &str = "attribute_not_exists(revision)";
const MARK_PENDING: &str = "SET pending = :true, sp = :scope_pk, ss = :scope_sk";

const REAP_DELETE: &str = "#transaction = :transaction AND expires_at < :now AND \
                           attribute_not_exists(revision) AND attribute_not_exists(pending)";
const REAP_REMOVE: &str = "#transaction = :transaction AND expires_at < :now";

const BACKFILL_COMPLETE: &str =
    "SET pending_extensions = if_not_exists(pending_extensions, :empty)";
const SET_PENDING_EXTENSIONS: &str = "SET pending_extensions = :extensions";
const PENDING_EXTENSIONS_UNCHANGED: &str = "pending_extensions = :previous";

/// An update that writes a latest entry and its scope keys, setting the optional chain attributes
/// `$set` names and removing a pending mark and the attributes `$remove` names.
macro_rules! latest_update {
    ([$($set:literal),*], [$($remove:literal),*]) => {
        concat!(latest_set!(), $(", ", $set,)* " REMOVE pending" $(, ", ", $remove)*)
    };
}

/// [`latest_update!`] that also removes every lock attribute, as a conclusion does.
macro_rules! conclude_update {
    ($set:tt, $remove:tt) => {
        concat!(latest_update!($set, $remove), ", ", lock_attributes!())
    };
}

/// The update that writes `latest` as a conclusion does: the latest entry and its scope keys,
/// clearing a pending mark, every lock attribute, and whichever optional chain attribute `latest`
/// lacks.
fn conclude_expression(latest: &Latest) -> &'static str {
    match (
        latest.deleted.is_some(),
        latest.off_protocol.is_some(),
        mark_value(latest).is_some(),
    ) {
        (false, false, false) => conclude_update!([], ["deleted", "off_protocol", "kept"]),
        (true, false, false) => conclude_update!(["deleted = :deleted"], ["off_protocol", "kept"]),
        (false, true, false) => {
            conclude_update!(["off_protocol = :off_protocol"], ["deleted", "kept"])
        }
        (true, true, false) => conclude_update!(
            ["deleted = :deleted", "off_protocol = :off_protocol"],
            ["kept"]
        ),
        (false, false, true) => conclude_update!(["kept = :kept"], ["deleted", "off_protocol"]),
        (true, false, true) => {
            conclude_update!(["deleted = :deleted", "kept = :kept"], ["off_protocol"])
        }
        (false, true, true) => conclude_update!(
            ["off_protocol = :off_protocol", "kept = :kept"],
            ["deleted"]
        ),
        (true, true, true) => conclude_update!(
            [
                "deleted = :deleted",
                "off_protocol = :off_protocol",
                "kept = :kept"
            ],
            []
        ),
    }
}

/// The update that seeds `latest` where no chain is: the latest entry and its scope keys, clearing
/// a pending mark. An item without a latest entry holds no optional chain attribute to remove.
fn seed_expression(latest: &Latest) -> &'static str {
    match (
        latest.deleted.is_some(),
        latest.off_protocol.is_some(),
        mark_value(latest).is_some(),
    ) {
        (false, false, false) => latest_update!([], []),
        (true, false, false) => latest_update!(["deleted = :deleted"], []),
        (false, true, false) => latest_update!(["off_protocol = :off_protocol"], []),
        (true, true, false) => {
            latest_update!(["deleted = :deleted", "off_protocol = :off_protocol"], [])
        }
        (false, false, true) => latest_update!(["kept = :kept"], []),
        (true, false, true) => latest_update!(["deleted = :deleted", "kept = :kept"], []),
        (false, true, true) => latest_update!(["off_protocol = :off_protocol", "kept = :kept"], []),
        (true, true, true) => latest_update!(
            [
                "deleted = :deleted",
                "off_protocol = :off_protocol",
                "kept = :kept"
            ],
            []
        ),
    }
}

/// A causal lock store in one `DynamoDB` table, laid out as the [module](self) describes.
///
/// A multi-key operation writes each key with its own conditional write, at most [`IN_FLIGHT`]
/// at a time. Every call `DynamoDB` sheds, or that finds the table unavailable, is retried on the
/// store's back-off ladder, and one still failing once the ladder runs out fails with `SlowDown`
/// or `Unavailable`. Each call records one `store.latency` sample in its [`CausalLockMetrics`],
/// except a [`CausalLockStore::count`] answered from the count it read before.
pub struct DynamoDbCausalLockStore {
    table: Table,
    lease: Lease,
    clock: Clock,
    metrics: CausalLockMetrics,
    counted: Mutex<Option<Counted>>,
}

/// An item count [`CausalLockStore::count`] read, and when, by the store's clock.
#[derive(Clone, Copy)]
struct Counted {
    count: u64,
    at: u64,
}

impl DynamoDbCausalLockStore {
    /// A store over `table_name`, granting locks for `lease`, judging expiry by `clock`, and
    /// recording its calls in `metrics`.
    pub fn new(
        dynamodb: DynamoDb,
        table_name: impl Into<Arc<str>>,
        lease: Lease,
        clock: Clock,
        metrics: CausalLockMetrics,
    ) -> Self {
        Self {
            table: Table {
                dynamodb: Arc::new(dynamodb),
                name: table_name.into(),
            },
            lease,
            clock,
            metrics,
            counted: Mutex::new(None),
        }
    }

    /// The count read last, where it was read less than [`COUNT_REFRESH_MS`] before `now`. A
    /// clock that went back since reads it as stale.
    fn recent_count(&self, now: u64) -> Option<u64> {
        let counted = *self.counted.lock();
        counted
            .filter(|counted| {
                now.checked_sub(counted.at)
                    .is_some_and(|age| age < COUNT_REFRESH_MS)
            })
            .map(|counted| counted.count)
    }
}

/// The table and the client that reaches it, shared with the listings' streams.
#[derive(Clone)]
struct Table {
    dynamodb: Arc<DynamoDb>,
    name: Arc<str>,
}

/// How a conditional write ended: applied, with the item it handed back, or refused, with the item
/// as the condition found it.
enum Written {
    Applied(Option<Item>),
    Refused(Option<Item>),
}

impl Written {
    fn applied(&self) -> bool {
        matches!(self, Self::Applied(_))
    }
}

/// A `DeleteItem`'s condition: `expression`, with the names and values it refers to.
fn guard(expression: &'static str, names: ExprNames, values: ExprValues) -> ConditionParts {
    ConditionParts {
        condition_expression: expression,
        expression_names: names,
        expression_values: values,
    }
}

/// What a removal that came out `removed` reports once the delete of the item it left or found
/// bare came out `deleted`: `removed` with the delete's outcome where `removed` applied, whose
/// failure leaves it applied; where `removed` was refused, a failed delete is the failure.
fn after_bare_delete(
    removed: Written,
    deleted: Result<(), LockError>,
) -> Result<(Written, Result<(), LockError>), LockError> {
    match removed {
        Written::Applied(_) => Ok((removed, deleted)),
        Written::Refused(_) => deleted.map(|()| (removed, Ok(()))),
    }
}

/// The condition of a delete of an item that carries neither half.
static BARE_GUARD: LazyLock<ConditionParts> =
    LazyLock::new(|| guard(BARE, ExprNames::new(), ExprValues::new()));

/// The write's outcome from what `DynamoDB` answered: a refused condition is an outcome, carrying
/// the attributes `refused` names of the item it refused, and a failure is the lock error
/// [`lock_failure`] reports.
fn written(
    answer: Result<Option<Item>, DynamoError>,
    refused: ItemAttributes,
    context: &'static str,
) -> Result<Written, LockError> {
    match answer {
        Ok(item) => Ok(Written::Applied(item)),
        Err(AwsError::Aws(AwsCallError::Service(error)))
            if error.code.is_conditional_check_failed_exception() =>
        {
            let ErrorPayload::Item(item) = &error.payload else {
                return Ok(Written::Refused(None));
            };
            let item = item
                .decode(refused)
                .map_err(|error| lock_failure(context)(AwsError::Aws(error)))?;
            Ok(Written::Refused(Some(item)))
        }
        Err(error) => Err(lock_failure(context)(error)),
    }
}

/// Sets `unsure`, where given, where an attempt of the write may have applied unseen: where
/// `answer` answers a resend after an attempt that got no answer, or is a failure that says so
/// ([`maybe_applied`]). A reply that couldn't be decoded stays an internal failure for the write's
/// back-off, which doesn't send it again.
fn note_maybe_applied(answer: &Result<UpdateItemOutput, DynamoError>, unsure: Option<&AtomicBool>) {
    let maybe_applied = match answer {
        Ok(output) => output.resent,
        Err(error) => maybe_applied(error),
    };
    if maybe_applied && let Some(unsure) = unsure {
        unsure.store(true, std::sync::atomic::Ordering::Relaxed);
    }
}

async fn update_once(
    table: &Table,
    key: &Item,
    update: &Update,
    refused: ItemAttributes,
    context: &'static str,
) -> Result<Written, LockError> {
    let answer = table.dynamodb.update_item(&table.name, key, update).await;
    written(answer.map(|output| output.attributes), refused, context)
}

async fn delete_once(
    table: &Table,
    key: &Item,
    guard: &ConditionParts,
    returned: Option<ItemAttributes>,
    refused: ItemAttributes,
    context: &'static str,
) -> Result<Written, LockError> {
    let answer = table
        .dynamodb
        .delete_item_conditional(&table.name, key, guard, returned)
        .await;
    written(answer.map(|output| output.attributes), refused, context)
}

impl Table {
    /// Updates `key`'s item as `update` says, decoding the attributes `refused` names of an item
    /// its condition refuses.
    fn update<'a>(
        &'a self,
        key: &'a Item,
        update: &'a Update,
        refused: ItemAttributes,
        context: &'static str,
    ) -> impl Future<Output = Result<Written, LockError>> + 'a {
        with_backoff(is_retried, move || {
            update_once(self, key, update, refused, context)
        })
    }

    /// Deletes `key`'s item under `guard`, handing back the attributes `returned` names of the
    /// item as it was where `returned` is given, and decoding the attributes `refused` names of an
    /// item the guard refuses.
    fn delete<'a>(
        &'a self,
        key: &'a Item,
        guard: &'a ConditionParts,
        returned: Option<ItemAttributes>,
        refused: ItemAttributes,
        context: &'static str,
    ) -> impl Future<Output = Result<Written, LockError>> + 'a {
        with_backoff(is_retried, move || {
            delete_once(self, key, guard, returned, refused, context)
        })
    }

    /// Updates `key`'s item as `update` says, decoding [`BARE_ATTRIBUTES`] of an item its condition
    /// refuses, and setting `unsure`, where given, where an attempt of the write may have applied
    /// before the one that answers ([`note_maybe_applied`]). A function of its own rather than a
    /// parameter of [`Self::update`], so that the writes other than a removal
    /// ([`Self::remove_half`]) don't hold it.
    fn update_noting<'a>(
        &'a self,
        key: &'a Item,
        update: &'a Update,
        context: &'static str,
        unsure: Option<&'a AtomicBool>,
    ) -> impl Future<Output = Result<Written, LockError>> + 'a {
        with_backoff(is_retried, move || async move {
            let answer = self.dynamodb.update_item(&self.name, key, update).await;
            note_maybe_applied(&answer, unsure);
            written(
                answer.map(|output| output.attributes),
                BARE_ATTRIBUTES,
                context,
            )
        })
    }

    /// Deletes `key`'s item under `guard`, handing back what [`RELEASED_ATTRIBUTES`] names of the
    /// item as it was, decoding the attributes `refused` names of an item the guard refuses, and
    /// setting `unsure` where an attempt of the write may have applied before the one that
    /// answers, as [`Self::update_noting`] does.
    fn delete_noting<'a>(
        &'a self,
        key: &'a Item,
        guard: &'a ConditionParts,
        refused: ItemAttributes,
        context: &'static str,
        unsure: &'a AtomicBool,
    ) -> impl Future<Output = Result<Written, LockError>> + 'a {
        with_backoff(is_retried, move || async move {
            let answer = self
                .dynamodb
                .delete_item_conditional(&self.name, key, guard, Some(RELEASED_ATTRIBUTES))
                .await;
            note_maybe_applied(&answer, Some(unsure));
            written(answer.map(|output| output.attributes), refused, context)
        })
    }

    /// Deletes `key`'s item where it carries neither half, as [`BARE_GUARD`] conditions it.
    fn delete_bare<'a>(
        &'a self,
        key: &'a Item,
        context: &'static str,
    ) -> impl Future<Output = Result<(), LockError>> + 'a {
        self.delete(key, &BARE_GUARD, None, ItemAttributes::Only(&[]), context)
            .map(|deleted| deleted.map(drop))
    }

    /// Removes one half of `key`'s item with `remove`, and deletes the item where neither half
    /// remains: where `leaves_bare` holds of the item the applied removal handed back, or where
    /// the condition refused a bare item, as it refuses a removal resent after a lost response.
    /// `remove` hands back what `leaves_bare` reads of the item, and [`BARE_ATTRIBUTES`] of one its
    /// condition refused. The applied removal or the refused one, with the outcome of the delete
    /// that follows an applied removal, whose failure leaves the removal applied. Sets `unsure`,
    /// where given, where an attempt of the removal may have applied before the one that answers
    /// ([`Self::update_noting`]).
    async fn remove_half(
        &self,
        key: &Item,
        remove: &Update,
        leaves_bare: impl Fn(&Item) -> bool,
        context: &'static str,
        unsure: Option<&AtomicBool>,
    ) -> Result<(Written, Result<(), LockError>), LockError> {
        let removed = self.update_noting(key, remove, context, unsure).await?;
        let left_bare = match &removed {
            Written::Applied(handed_back) => handed_back.as_ref().is_some_and(&leaves_bare),
            Written::Refused(found) => found.as_ref().is_some_and(is_bare),
        };
        if !left_bare {
            return Ok((removed, Ok(())));
        }
        let deleted = self.delete_bare(key, context).await;
        after_bare_delete(removed, deleted)
    }

    /// Releases one half of `key`'s item: deletes the item where `guard` holds, which it does only
    /// where the item carries no other half, and otherwise, where the item `guard` refused is one
    /// `accepts`, removes the half as [`Self::remove_half`] does, with the update `remove` builds
    /// from `guard`'s values. The write that applied or the refusal, with the outcome of the delete
    /// that follows an applied removal. `accepts` sees only the attributes of the refused item that
    /// `refused` names.
    async fn delete_or_remove(
        &self,
        key: &Item,
        guard: ConditionParts,
        remove: impl FnOnce(ExprValues) -> Update,
        refused: ItemAttributes,
        accepts: impl FnOnce(&Item) -> Result<bool, LockError>,
        context: &'static str,
    ) -> Result<(Written, Result<(), LockError>), LockError> {
        match self.delete(key, &guard, None, refused, context).await? {
            Written::Refused(Some(found)) if accepts(&found)? => {
                let remove = remove(guard.expression_values);
                self.remove_half(key, &remove, is_bare, context, None).await
            }
            written => Ok((written, Ok(()))),
        }
    }

    /// Releases `key`'s lock: deletes the item where `guard` holds, which needs the item to carry
    /// no chain and no pending mark; a guard that doesn't require a lock also holds for an absent
    /// or a bare item. Otherwise, where the item `guard` refused is one `accepts`, removes the lock
    /// with [`Self::remove_half`], with the update `remove` builds from `guard`'s values. The
    /// delete and the removal hand back what [`RELEASED_ATTRIBUTES`] names of the item as it was;
    /// the delete of an item the removal leaves bare hands back nothing. Returns the write that
    /// applied, with the item it handed back, or the refusal; and beside it the outcome of the
    /// delete that follows an applied removal, which is `Ok` where no such delete ran. `accepts`
    /// sees only the attributes of the refused item that `refused` names. Where an attempt of the
    /// delete or of the removal was sent again after a failure that may have applied it, and the
    /// write that ends the release found no lock to release, or failed, fails with `Unavailable`
    /// ([`known_release`], [`undecided_release`]): a delete that applied unseen may have released
    /// the lock before another lock took the item, whatever the removal then finds.
    async fn delete_or_release(
        &self,
        key: &Item,
        guard: ConditionParts,
        remove: impl FnOnce(ExprValues) -> Update,
        refused: ItemAttributes,
        accepts: impl FnOnce(&Item) -> Result<bool, LockError>,
        context: &'static str,
    ) -> Result<(Written, Result<(), LockError>), LockError> {
        let unsure = AtomicBool::new(false);
        match self
            .delete_noting(key, &guard, refused, context, &unsure)
            .await
            .map_err(|error| undecided_release(error, &unsure, context))?
        {
            Written::Refused(Some(found)) if accepts(&found)? => {
                let remove =
                    handing_back_released(remove(guard.expression_values), RELEASED_ATTRIBUTES);
                let (removed, deleted) = self
                    .remove_half(key, &remove, only_lock, context, Some(&unsure))
                    .await
                    .map_err(|error| undecided_release(error, &unsure, context))?;
                Ok((known_release(removed, unsure.into_inner())?, deleted))
            }
            written => Ok((known_release(written, unsure.into_inner())?, Ok(()))),
        }
    }

    /// What `convert` makes of each of `keys` that exists, by its entry key, read with a consistent
    /// `BatchGetItem`, whole or with only the attributes `projection` names. Each window's items
    /// are converted as they arrive, so no more than one window of them is held.
    async fn read<T>(
        &self,
        keys: &[Hash],
        projection: Option<&'static Projection>,
        convert: impl Fn(&Item) -> Result<T, LockError> + Send + Sync,
    ) -> Result<HashMap<Hash, T>, LockError>
    where
        T: Send,
    {
        let mut unique = HashSet::with_capacity(keys.len());
        let mut found = HashMap::with_capacity(keys.len());
        let mut window = Vec::with_capacity(keys.len().min(READ_WINDOW));
        for key in keys {
            if !unique.insert(*key) {
                continue;
            }
            window.push(*key);
            if window.len() == READ_WINDOW {
                self.read_window(&mut window, projection, &mut found, &convert)
                    .await?;
            }
        }
        if !window.is_empty() {
            self.read_window(&mut window, projection, &mut found, &convert)
                .await?;
        }
        Ok(found)
    }

    /// Reads the keys `window` names, whole or under `projection`, into `found` through `convert`,
    /// and empties `window`.
    async fn read_window<T>(
        &self,
        window: &mut Vec<Hash>,
        projection: Option<&'static Projection>,
        found: &mut HashMap<Hash, T>,
        convert: &(impl Fn(&Item) -> Result<T, LockError> + Send + Sync),
    ) -> Result<(), LockError> {
        for item in self.read_items(window, READ_WINDOW, projection).await? {
            found.insert(entry_key_of(&item)?, convert(&item)?);
        }
        window.clear();
        Ok(())
    }

    /// The items `keys` name, whole or with only the attributes `projection` names, read with
    /// consistent `BatchGetItem` requests of at most [`BATCH_GET_ITEM_MAX_COUNT`] keys, `window`
    /// keys' worth at a time. The client takes each request's table keys by value, so every attempt
    /// builds them from `keys`.
    async fn read_items(
        &self,
        keys: &[Hash],
        window: usize,
        projection: Option<&'static Projection>,
    ) -> Result<Vec<Item>, LockError> {
        let mut items = Vec::with_capacity(keys.len());
        for window in keys.chunks(window) {
            let read = with_backoff(is_retried, || async {
                self.dynamodb
                    .batch_get_item(
                        &self.name,
                        window.iter().map(key_item).collect(),
                        true,
                        projection,
                    )
                    .await
                    .map_err(lock_failure("reading causal lock items"))
            })
            .await?;
            items.extend(read);
        }
        Ok(items)
    }

    fn query_page<'a, Q: DynamoDbQuery + Clone + 'static>(
        &'a self,
        query: &'a Q,
        cursor: &'a Option<Item>,
    ) -> impl Future<Output = Result<QueryOutput, LockError>> + 'a {
        with_backoff(is_retried, move || async move {
            self.dynamodb
                .query_page(&self.name, query.clone(), cursor)
                .await
                .map_err(lock_failure("querying a causal lock index"))
        })
    }
}

/// Runs `write` for each of `items`, at most [`IN_FLIGHT`] at once, handing each outcome to `done`.
/// After a failure it starts no more, and once the writes in flight have finished it returns the
/// failure [`keep_failure`] keeps. [`each_bounded_checked`] with a `done` that can't fail.
#[lore_macro::test_pub]
fn each_bounded<T, R, Fut>(
    items: impl IntoIterator<Item = T>,
    write: impl FnMut(T) -> Fut,
    mut done: impl FnMut(R),
) -> impl Future<Output = Result<(), LockError>>
where
    Fut: Future<Output = Result<R, LockError>>,
{
    each_bounded_checked(items, write, move |outcome| {
        done(outcome);
        Ok(())
    })
}

/// [`each_bounded`], where `done` can fail on an outcome, as on a write that applied but whose
/// cleanup failed: its failure counts as a write's does, so no more writes start, those in flight
/// finish and are handed to `done`, and the failure [`keep_failure`] keeps is returned.
/// [`each_bounded_listed`] with every item ready.
fn each_bounded_checked<T, R, Fut>(
    items: impl IntoIterator<Item = T>,
    write: impl FnMut(T) -> Fut,
    done: impl FnMut(R) -> Result<(), LockError>,
) -> impl Future<Output = Result<(), LockError>>
where
    Fut: Future<Output = Result<R, LockError>>,
{
    each_bounded_listed(stream::iter(items.into_iter().map(Ok)), write, done)
}

/// Runs `write` for each item `items` lists, at most [`IN_FLIGHT`] at once, handing each outcome
/// to `done`. The caller pins `items`, so the future holds it once. It takes the next item only
/// while fewer than [`IN_FLIGHT`] writes run, so a listing read as items are taken overlaps the
/// writes in flight and holds no item beyond what it buffers itself. After a failure of a write or
/// of the listing, or of `done` on an outcome, it starts no more writes and takes no more items,
/// and once the writes in flight have finished it returns the failure [`keep_failure`] keeps.
#[lore_macro::test_pub]
async fn each_bounded_listed<T, R, Fut>(
    mut items: impl Stream<Item = Result<T, LockError>> + Unpin,
    mut write: impl FnMut(T) -> Fut,
    mut done: impl FnMut(R) -> Result<(), LockError>,
) -> Result<(), LockError>
where
    Fut: Future<Output = Result<R, LockError>>,
{
    let mut in_flight = FuturesUnordered::new();
    let mut failure = None;
    let mut listed = false;
    loop {
        let take = !listed && failure.is_none() && in_flight.len() < IN_FLIGHT;
        if !take && in_flight.is_empty() {
            return failure.map_or(Ok(()), Err);
        }
        tokio::select! {
            biased;
            item = items.next(), if take => match item {
                Some(Ok(item)) => in_flight.push(write(item)),
                Some(Err(error)) => keep_failure(&mut failure, error),
                None => listed = true,
            },
            Some(outcome) = in_flight.next(), if !in_flight.is_empty() => {
                if let Err(error) = outcome.and_then(&mut done) {
                    keep_failure(&mut failure, error);
                }
            },
        }
    }
}

/// Keeps in `failure` the first failure of a batch's writes, unless `error` is the batch's first
/// `Unavailable`: an unavailable write, such as a release that may have applied unseen, leaves its
/// key's outcome unknown, which the batch's answer must carry over any other failure, so that the
/// caller sends the write again. A failure it replaces is logged at WARN, unless it is `SlowDown`,
/// which only asks to retry. One comparison per failure, a second where `error` is `Unavailable`,
/// and a third where it replaces one.
fn keep_failure(failure: &mut Option<LockError>, error: LockError) {
    match failure {
        None => *failure = Some(error),
        Some(kept) if error.is_unavailable() && !kept.is_unavailable() => {
            let replaced = std::mem::replace(kept, error);
            if !replaced.is_slow_down() {
                warn!(
                    error = ?replaced,
                    "A causal lock write failed in a batch where another's outcome is unknown; \
                     the batch fails as unavailable"
                );
            }
        }
        Some(_) => {}
    }
}

/// The table key of the item under `key`.
fn key_item(key: &Hash) -> Item {
    Item::from([(ByteStr::from_static(KEY), AttributeValue::blob(key.data()))])
}

/// The shard of the index partitions an item under `key` lands in.
fn shard(key: &Hash) -> u8 {
    key.data()[31] % SHARDS
}

/// An index partition key: `id` and then `shard`.
fn partition_key(id: &[u8; 16], shard: u8) -> Blob {
    let mut key = [0u8; 17];
    key[..16].copy_from_slice(id);
    key[16] = shard;
    Blob::from_slice(&key)
}

fn held_partition(repository: RepositoryId, shard: u8) -> Blob {
    partition_key(repository.data(), shard)
}

/// The `held` sort key of `holder`'s lock on `file` in `scope`: 48 bytes, more than a blob holds
/// inline, so building one allocates, once per reservation or move written.
fn held_sort(scope: Context, holder: BranchId, file: Context) -> AttributeValue {
    let mut key = [0u8; 48];
    key[..16].copy_from_slice(scope.data());
    key[16..32].copy_from_slice(holder.data());
    key[32..].copy_from_slice(file.data());
    AttributeValue::blob(key)
}

/// The prefix of the `held` sort keys of the locks in `range`: a scope's id, and then a branch's
/// for a branch, and none for a whole repository.
fn held_prefix(range: HeldRange) -> Option<Blob> {
    match range {
        HeldRange::Repository => None,
        HeldRange::Scope(scope) => Some(Blob::from_slice(scope.data())),
        HeldRange::Branch { scope, branch } => {
            let mut prefix = [0u8; 32];
            prefix[..16].copy_from_slice(scope.data());
            prefix[16..].copy_from_slice(branch.data());
            Some(Blob::from_slice(&prefix))
        }
    }
}

/// What a `scope` index partition key starts with: the first 16 bytes of a hash of the repository
/// and the scope, so that one scope id in two repositories names two sets of partitions.
#[derive(Clone, Copy)]
struct ScopePrefix([u8; 16]);

impl ScopePrefix {
    fn of(repository: RepositoryId, scope: Context) -> Self {
        let hash = lore_storage::hash::hash_function_args_slice(
            lore_revision::repository::SALT_LORE,
            "causal-scope-index",
            repository.data(),
            scope.data(),
        );
        let mut prefix = [0u8; 16];
        prefix.copy_from_slice(&hash.data()[..16]);
        Self(prefix)
    }

    fn partition(self, shard: u8) -> Blob {
        partition_key(&self.0, shard)
    }
}

fn scope_sort(file: Context) -> AttributeValue {
    AttributeValue::blob(file.data())
}

fn transaction_value(transaction: TransactionId) -> AttributeValue {
    AttributeValue::blob(transaction.as_bytes())
}

fn names() -> ExprNames {
    ExprNames::from_slice(&[TRANSACTION_NAME])
}

/// The values [`UNRESERVE_CONDITION`] and [`CANCEL_DELETE`] refer to, for `transaction`.
fn unreserve_values(transaction: TransactionId) -> ExprValues {
    ExprValues::from_iter([
        (":transaction", transaction_value(transaction)),
        (":false", AttributeValue::Bool(false)),
    ])
}

/// Whether an item carries neither half.
fn is_bare(item: &Item) -> bool {
    item.get(HOLDER).is_none() && only_lock(item)
}

/// Whether an item carries no chain and no pending mark, so that it is bare once its lock is
/// removed.
fn only_lock(item: &Item) -> bool {
    item.get(REVISION).is_none() && item.get(PENDING).is_none()
}

fn required<'a>(item: &'a Item, name: &'static str) -> Result<&'a AttributeValue, LockError> {
    item.get(name).ok_or_else(|| {
        warn!(
            attribute = name,
            "A causal lock item lacks an attribute it needs"
        );
        LockError::internal("a causal lock item lacks an attribute it needs")
    })
}

fn bytes_of<const N: usize>(value: &AttributeValue) -> Result<[u8; N], LockError> {
    let blob = value
        .as_blob()
        .ok_or_else(|| LockError::internal("a causal lock attribute is not binary"))?;
    Ok(<[u8; N]>::try_from(blob).internal("a causal lock attribute has the wrong length")?)
}

fn hash_of(value: &AttributeValue) -> Result<Hash, LockError> {
    bytes_of::<32>(value).map(Hash::from)
}

fn context_of(value: &AttributeValue) -> Result<Context, LockError> {
    bytes_of::<16>(value).map(Context::from)
}

fn number_of<T: std::str::FromStr<Err = std::num::ParseIntError>>(
    value: &AttributeValue,
) -> Result<T, LockError> {
    let AttributeValue::N(number) = value else {
        return Err(LockError::internal(
            "a causal lock attribute is not a number",
        ));
    };
    Ok(number
        .parse::<T>()
        .internal("a causal lock attribute is not a whole number")?)
}

fn entry_key_of(item: &Item) -> Result<Hash, LockError> {
    hash_of(required(item, KEY)?)
}

/// The item's chain state.
fn read_chain(item: &Item) -> Result<Chain, LockError> {
    let Some(revision) = item.get(REVISION) else {
        return Ok(if item.get(PENDING).is_some() {
            Chain::Pending
        } else {
            Chain::None
        });
    };
    let kept = read_mark(item.get(KEPT))?;
    Ok(Chain::Latest(Latest {
        revision: hash_of(revision)?,
        content: hash_of(required(item, CONTENT)?)?,
        deleted: item.get(DELETED).map(hash_of).transpose()?,
        off_protocol: item.get(OFF_PROTOCOL).map(read_off_protocol).transpose()?,
        kept,
    }))
}

/// The `kept` attribute's bits for [`Kept::Yes`].
const KEPT_YES: u64 = 1;
/// The `kept` attribute's bits for [`Kept::RenamedSinceEdit`].
const KEPT_RENAMED: u64 = 2;

/// The `kept` attribute's value for `latest`'s [`Kept`] state, or `None` where it is
/// [`Kept::No`].
fn mark_value(latest: &Latest) -> Option<u64> {
    match latest.kept {
        Kept::No => None,
        Kept::Yes => Some(KEPT_YES),
        Kept::RenamedSinceEdit => Some(KEPT_RENAMED),
    }
}

/// The [`Kept`] state a `kept` attribute records, [`Kept::No`] where the item carries none.
fn read_mark(value: Option<&AttributeValue>) -> Result<Kept, LockError> {
    match value.map(number_of::<u64>).transpose()? {
        None => Ok(Kept::No),
        Some(KEPT_YES) => Ok(Kept::Yes),
        Some(KEPT_RENAMED) => Ok(Kept::RenamedSinceEdit),
        Some(_) => Err(LockError::internal("a kept mark holds an unknown state")),
    }
}

fn read_off_protocol(value: &AttributeValue) -> Result<OffProtocol, LockError> {
    let AttributeValue::M(marker) = value else {
        return Err(LockError::internal("an off-protocol marker is not a map"));
    };
    Ok(OffProtocol {
        revision: hash_of(required(marker, OFF_PROTOCOL_REVISION)?)?,
        branch: context_of(required(marker, OFF_PROTOCOL_BRANCH)?)?,
        at: number_of(required(marker, OFF_PROTOCOL_AT)?)?,
    })
}

fn off_protocol_value(marker: &OffProtocol) -> AttributeValue {
    AttributeValue::M(Box::new(Item::from([
        (
            ByteStr::from_static(OFF_PROTOCOL_REVISION),
            AttributeValue::blob(marker.revision.data()),
        ),
        (
            ByteStr::from_static(OFF_PROTOCOL_BRANCH),
            AttributeValue::blob(marker.branch.data()),
        ),
        (
            ByteStr::from_static(OFF_PROTOCOL_AT),
            AttributeValue::number(marker.at),
        ),
    ])))
}

/// Whether the lock an item carries is confirmed.
fn confirmed_of(item: &Item) -> Result<bool, LockError> {
    let AttributeValue::Bool(confirmed) = required(item, CONFIRMED)? else {
        return Err(LockError::internal(
            "a lock's confirmation is not a Boolean",
        ));
    };
    Ok(*confirmed)
}

/// The item's lock, expired or not, absent where it carries none.
fn read_lock(item: &Item) -> Result<Option<LockHolder>, LockError> {
    let Some(branch) = item.get(HOLDER) else {
        return Ok(None);
    };
    let owner = required(item, OWNER)?
        .as_str()
        .ok_or_else(|| LockError::internal("a lock's owner is not text"))?;
    Ok(Some(LockHolder {
        branch: context_of(branch)?,
        owner: Arc::from(owner),
        transaction: TransactionId::from_bytes(bytes_of(required(item, TRANSACTION)?)?),
        confirmed: confirmed_of(item)?,
        expires_at: number_of(required(item, EXPIRES_AT)?)?,
        observed_latest: item.get(OBSERVED_LATEST).map(hash_of).transpose()?,
        granted_content: item.get(GRANTED_CONTENT).map(hash_of).transpose()?,
        node_id: number_of(required(item, NODE_ID)?)?,
        resolved_revision: hash_of(required(item, RESOLVED_REVISION)?)?,
    }))
}

/// The item's lock where it hasn't expired at `now`.
fn read_live_lock(item: &Item, now: u64) -> Result<Option<LockHolder>, LockError> {
    if lock_expiry(item)?.is_none_or(|expires_at| expires_at < now) {
        return Ok(None);
    }
    read_lock(item)
}

/// When the lock the item carries expires, absent where it carries none.
fn lock_expiry(item: &Item) -> Result<Option<u64>, LockError> {
    if item.get(HOLDER).is_none() {
        return Ok(None);
    }
    number_of(required(item, EXPIRES_AT)?).map(Some)
}

/// The scope and the file a held item's `held` sort key names. The 48-byte key spills out of a
/// blob's inline bytes, so each held item decoded with it allocates once for it.
fn held_ids(item: &Item) -> Result<(Context, Context), LockError> {
    let sort = bytes_of::<48>(required(item, HELD_SK)?)?;
    Ok((Context::from(&sort[..16]), Context::from(&sort[32..])))
}

fn read_extensions(item: &Item) -> Result<Vec<String>, LockError> {
    let AttributeValue::L(list) = required(item, PENDING_EXTENSIONS)? else {
        return Err(LockError::internal("pending extensions are not a list"));
    };
    list.iter()
        .map(|extension| {
            extension
                .as_str()
                .map(str::to_owned)
                .ok_or_else(|| LockError::internal("a pending extension is not text"))
        })
        .collect()
}

fn extensions_value(extensions: &[String]) -> AttributeValue {
    AttributeValue::L(extensions.iter().map(AttributeValue::string).collect())
}

/// `current` with each of `add` it lacks appended, and then each of `remove` taken out.
fn edited_extensions(current: &[String], add: &[String], remove: &[String]) -> Vec<String> {
    let mut edited = current.to_vec();
    for extension in add {
        if !edited.contains(extension) {
            edited.push(extension.clone());
        }
    }
    edited.retain(|extension| !remove.contains(extension));
    edited
}

/// The values a latest entry's update sets: the entry, its scope keys, and whichever optional
/// attribute it carries, `kept` only where the entry carries a mark.
fn latest_values(
    values: &mut UpdateValues,
    scope: ScopePrefix,
    key: &Hash,
    file: Context,
    latest: &Latest,
) {
    values.push((":revision", AttributeValue::blob(latest.revision.data())));
    values.push((":content", AttributeValue::blob(latest.content.data())));
    values.push((":scope_pk", AttributeValue::B(scope.partition(shard(key)))));
    values.push((":scope_sk", scope_sort(file)));
    if let Some(deleted) = &latest.deleted {
        values.push((":deleted", AttributeValue::blob(deleted.data())));
    }
    if let Some(marker) = &latest.off_protocol {
        values.push((":off_protocol", off_protocol_value(marker)));
    }
    if let Some(mark) = mark_value(latest) {
        values.push((":kept", AttributeValue::number(mark)));
    }
}

/// The update that removes a lock under `condition`, handing back what [`is_bare`] reads of the
/// item as it left it.
fn remove_lock(condition: &'static str, values: ExprValues) -> Update {
    Update {
        expression: REMOVE_LOCK,
        condition: Some(condition),
        names: names(),
        values: UpdateValues::from_iter(values),
        return_values: ReturnValue::AllNew,
        return_values_on_failure: true,
        returned_attributes: BARE_ATTRIBUTES,
    }
}

/// The holder and, where given, the owner, as a release's or a renewal's condition names them.
/// The owner is cloned, which shares its bytes.
fn holder_values<V>(holder: BranchId, owner: Option<&AttributeValue>) -> V
where
    V: Default + Extend<(&'static str, AttributeValue)>,
{
    let mut values = V::default();
    values.extend([(":holder", AttributeValue::blob(holder.data()))]);
    if let Some(owner) = owner {
        values.extend([(":owner", owner.clone())]);
    }
    values
}

/// Whether the item's lock is held by `holder`, and by `owner` where one is given, read from
/// its holder and owner attributes alone.
fn held_by(item: &Item, holder: BranchId, owner: Option<&str>) -> bool {
    holder_is(item, holder) && owner.is_none_or(|owner| owner_is(item, owner))
}

fn holder_is(item: &Item, holder: BranchId) -> bool {
    item.get(HOLDER).and_then(AttributeValue::as_blob) == Some(holder.data().as_slice())
}

fn owner_is(item: &Item, owner: &str) -> bool {
    item.get(OWNER).and_then(AttributeValue::as_str) == Some(owner)
}

/// The transaction of the lock the item carries, and whether it is confirmed, absent where it
/// carries none.
fn lock_session(item: &Item) -> Result<Option<(TransactionId, bool)>, LockError> {
    if item.get(HOLDER).is_none() {
        return Ok(None);
    }
    Ok(Some((
        TransactionId::from_bytes(bytes_of(required(item, TRANSACTION)?)?),
        confirmed_of(item)?,
    )))
}

/// One shard of the `held` index, for a repository and, where given, a prefix of the sort key: a
/// scope's id, or a scope's and a branch's.
#[lore_macro::test_pub]
#[derive(Clone)]
struct HeldQuery {
    partition: Blob,
    prefix: Option<Blob>,
}

impl DynamoDbQuery for HeldQuery {
    fn index_name(&self) -> Option<&'static str> {
        Some(HELD_INDEX)
    }

    fn key_condition_expression(&self) -> &str {
        if self.prefix.is_some() {
            "hp = :partition AND begins_with(hs, :prefix)"
        } else {
            "hp = :partition"
        }
    }

    fn expression_attribute_names(&self) -> ExprNames {
        ExprNames::new()
    }

    fn expression_attribute_values(&self) -> ExprValues {
        let mut values = ExprValues::new();
        values.push((":partition", AttributeValue::B(self.partition.clone())));
        if let Some(prefix) = &self.prefix {
            values.push((":prefix", AttributeValue::B(prefix.clone())));
        }
        values
    }
    fn kept_attributes(&self) -> ItemAttributes {
        INDEX_ROW_ATTRIBUTES
    }
}

/// One shard of the `scope` index.
#[lore_macro::test_pub]
#[derive(Clone)]
struct ScopeQuery {
    partition: Blob,
}

impl DynamoDbQuery for ScopeQuery {
    fn index_name(&self) -> Option<&'static str> {
        Some(SCOPE_INDEX)
    }

    fn key_condition_expression(&self) -> &str {
        "sp = :partition"
    }

    fn expression_attribute_names(&self) -> ExprNames {
        ExprNames::new()
    }

    fn expression_attribute_values(&self) -> ExprValues {
        let mut values = ExprValues::new();
        values.push((":partition", AttributeValue::B(self.partition.clone())));
        values
    }
    fn kept_attributes(&self) -> ItemAttributes {
        INDEX_ROW_ATTRIBUTES
    }
}

/// What `shard` streams for each of the [`SHARDS`] shards, merged as it arrives, at most
/// [`IN_FLIGHT`] shards at once. A listing so holds at most that many index pages, of up to a
/// megabyte each, and the items read for them.
#[lore_macro::test_pub]
fn every_shard<S>(mut shard: impl FnMut(u8) -> S + Send) -> impl Stream<Item = S::Item> + Send
where
    S: Stream + Send + 'static,
{
    stream::iter(0..SHARDS)
        .map(move |index| shard(index).boxed())
        .flatten_unordered(IN_FLIGHT)
}

/// Every page of `query`, in order, with no `Limit`, each one's index rows.
fn index_pages<Q>(table: Table, query: Q) -> impl Stream<Item = Result<Vec<Item>, LockError>> + Send
where
    Q: DynamoDbQuery + Clone + Send + Sync + 'static,
{
    stream::try_unfold(Some((None, 0u64)), move |state| {
        let table = table.clone();
        let query = query.clone();
        async move {
            let Some((cursor, pages)) = state else {
                return Ok(None);
            };
            let page = table.query_page(&query, &cursor).await?;
            let next = match page.last_evaluated_key.filter(|key| !key.is_empty()) {
                Some(next) => {
                    ensure_cursor_advanced(&table.name, pages + 1, cursor.as_ref(), &next)
                        .map_err(lock_failure("querying a causal lock index"))?;
                    Some((Some(next), pages + 1))
                }
                None => None,
            };
            Ok(Some((page.items.unwrap_or_default(), next)))
        }
    })
}

/// The items the `held` index lists for `repository`, and for the sort key's `prefix` where given,
/// whole or with only the attributes `projection` names, read with consistent
/// `BatchGetItem` requests one index page at a time, at most [`IN_FLIGHT`] shards at once, each
/// with one request in flight.
///
/// The index is eventually consistent both ways: an item may have changed since the index listed
/// it, so a caller checks what it reads, and a lock written just before the query may not be
/// listed yet. A lock moved to another branch while a shard is paged through can be listed under
/// both.
fn held_items(
    table: Table,
    repository: RepositoryId,
    prefix: Option<Blob>,
    projection: Option<&'static Projection>,
) -> impl Stream<Item = Result<Vec<Item>, LockError>> + Send {
    every_shard(move |shard| {
        let query = HeldQuery {
            partition: held_partition(repository, shard),
            prefix: prefix.clone(),
        };
        let reader = table.clone();
        index_pages(table.clone(), query).and_then(move |rows| {
            let reader = reader.clone();
            let keys = page_keys(&rows);
            async move {
                reader
                    .read_items(&keys?, BATCH_GET_ITEM_MAX_COUNT, projection)
                    .await
            }
        })
    })
}

/// The entry keys an index page lists, each once: `BatchGetItem` refuses a request that names a
/// key twice.
fn page_keys(rows: &[Item]) -> Result<Vec<Hash>, LockError> {
    let mut keys = rows
        .iter()
        .map(entry_key_of)
        .collect::<Result<Vec<Hash>, _>>()?;
    keys.sort_unstable();
    keys.dedup();
    Ok(keys)
}

/// The held lock an item read for [`CausalLockStore::held`] carries, where it is unexpired at
/// `now`, its sort key still starts with `prefix`, and the owner `filter` names, if any, acquired
/// it.
fn held_lock(
    item: &Item,
    now: u64,
    prefix: Option<&[u8]>,
    filter: &HeldFilter,
) -> Result<Option<HeldLock>, LockError> {
    if !selects(item, prefix, filter) {
        return Ok(None);
    }
    let Some(holder) = read_live_lock(item, now)? else {
        return Ok(None);
    };
    let (scope, file) = held_ids(item)?;
    Ok(Some(HeldLock {
        key: entry_key_of(item)?,
        scope,
        file,
        holder,
    }))
}

/// Whether a listing selects the lock an item carries, read from its sort key and its owner
/// attribute alone: the item may have changed since the index listed it, as a lock moved to
/// another branch has.
fn selects(item: &Item, prefix: Option<&[u8]>, filter: &HeldFilter) -> bool {
    prefix.is_none_or(|prefix| {
        item.get(HELD_SK)
            .and_then(AttributeValue::as_blob)
            .is_some_and(|sort| sort.starts_with(prefix))
    }) && filter
        .owner
        .as_deref()
        .is_none_or(|owner| owner_is(item, owner))
}

/// Whether a move's refused condition found the lock already moved to `holder` under
/// `transaction` and unexpired at `now`, as a move resent after a lost response finds it, read
/// from the attributes [`EXPIRY_ATTRIBUTES`] names.
fn already_moved(
    found: Option<&Item>,
    holder: BranchId,
    transaction: TransactionId,
    now: u64,
) -> Result<bool, LockError> {
    let Some(found) = found else {
        return Ok(false);
    };
    Ok(holder_is(found, holder)
        && lock_expiry(found)?.is_some_and(|expires_at| expires_at >= now)
        && lock_session(found)?.is_some_and(|(found, confirmed)| confirmed && found == transaction))
}

/// Whether a conclusion's refused condition found its latest entry already written and the lock
/// gone, as a conclusion resent after a lost response finds it.
fn already_concluded(found: Option<&Item>, latest: &Latest) -> Result<bool, LockError> {
    let Some(found) = found else {
        return Ok(false);
    };
    Ok(found.get(HOLDER).is_none() && read_chain(found)? == Chain::Latest(*latest))
}

/// `written`, the outcome of the write that ends a release, unless `unsure` says an attempt of the
/// release's delete or removal was sent again after a failure that may have applied it, and
/// `written` found no lock: a refusal, or a write that applied to an item without one. A lost
/// attempt that released the lock leaves the writes after it finding none, as they find none where
/// nothing was released, so that outcome fails with `Unavailable`, the key left for the caller to
/// release again. A write that finds a lock releases it, as the request asks, and `written` stands:
/// that lock is the one the lost attempt found, or one taken since that meets the same condition,
/// held by the branch and for the user the write names, where it names them.
fn known_release(written: Written, unsure: bool) -> Result<Written, LockError> {
    let released = matches!(&written, Written::Applied(Some(item)) if item.get(HOLDER).is_some());
    if unsure && !released {
        return Err(Unavailable.into());
    }
    Ok(written)
}

/// `error`, the failure of a write of a release, unless `unsure` says an attempt of the release's
/// delete or removal was sent again after a failure that may have applied it: then `Unavailable`,
/// the key left for the caller to release again, as [`known_release`] decides of a write that
/// found no lock, and `error` is logged, with `context`, where it isn't `Unavailable` itself.
fn undecided_release(error: LockError, unsure: &AtomicBool, context: &'static str) -> LockError {
    if !unsure.load(std::sync::atomic::Ordering::Relaxed) || error.is_unavailable() {
        return error;
    }
    warn!(
        context,
        ?error,
        "A release whose earlier attempt may have applied failed; answering unavailable"
    );
    Unavailable.into()
}

/// `update`, handing back what `attributes` names of the item as it was.
fn handing_back_released(update: Update, attributes: ItemAttributes) -> Update {
    Update {
        return_values: ReturnValue::AllOld,
        returned_attributes: attributes,
        ..update
    }
}

/// The lock a write that hands back the item as it was released, as `decode` reads it from that
/// item: none where its condition refused it, or where the item it applied to carried no lock, as
/// an item left bare by a release whose delete of it failed carries none. Every write that reaches
/// here asks for the item as it was, so an applied write that hands back no item is an error.
fn released_by(
    written: Written,
    decode: impl FnOnce(&Item) -> Result<ReleasedLock, LockError>,
) -> Result<Option<ReleasedLock>, LockError> {
    match written {
        Written::Applied(Some(item)) if item.get(HOLDER).is_none() => Ok(None),
        Written::Applied(Some(item)) => decode(&item).map(Some),
        Written::Applied(None) => Err(LockError::internal(
            "a release that applied handed back no item",
        )),
        Written::Refused(_) => Ok(None),
    }
}

/// The lock of `file`, held for `owner`, that a write released, from the attributes the write
/// handed back of the item as it was: the repository is the first 16 bytes of its `held`
/// partition key.
fn released_lock(item: &Item, owner: Arc<str>, file: Context) -> Result<ReleasedLock, LockError> {
    let partition = bytes_of::<17>(required(item, HELD_PK)?)?;
    Ok(ReleasedLock {
        repository: Context::from(&partition[..16]).into(),
        branch: context_of(required(item, HOLDER)?)?,
        owner,
        transaction: TransactionId::from_bytes(bytes_of(required(item, TRANSACTION)?)?),
        file,
        node_id: number_of(required(item, NODE_ID)?)?,
        confirmed: confirmed_of(item)?,
        resolved_revision: hash_of(required(item, RESOLVED_REVISION)?)?,
    })
}

/// The user of the lock an item carries, read from the item, for a write not conditional on it.
fn lock_owner(item: &Item) -> Result<&str, LockError> {
    required(item, OWNER)?
        .as_str()
        .ok_or_else(|| LockError::internal("a lock's owner is not text"))
}

/// The user of the lock a call released last, which the next lock of the same user shares.
#[derive(Default)]
struct SharedOwner(Mutex<Option<Arc<str>>>);

impl SharedOwner {
    /// `name`, shared with the lock released before where its user is `name`, and otherwise
    /// allocated and kept for the next. Costs a comparison of `name` per lock, and an allocation
    /// per change of user.
    fn of(&self, name: &str) -> Arc<str> {
        let mut last = self.0.lock();
        match &*last {
            Some(owner) if **owner == *name => owner.clone(),
            _ => last.insert(Arc::from(name)).clone(),
        }
    }
}

/// Whether the lock an item carries, read from the attributes [`EXPIRY_ATTRIBUTES`] names, still
/// carries `transaction` and expired before `now`.
fn expired_under(item: &Item, transaction: TransactionId, now: u64) -> Result<bool, LockError> {
    Ok(
        lock_session(item)?.is_some_and(|(found, _)| found == transaction)
            && lock_expiry(item)?.is_some_and(|expires_at| expires_at < now),
    )
}

/// What an item read under [`REAP_PROJECTION`] tells the reaper: its key and the transaction its
/// lock carries, where the lock expired before `now`. Every lock carries an expiry, written with
/// its holder and removed with it, so an item without one carries no lock.
fn expired_lock(item: &Item, now: u64) -> Result<Option<(Hash, TransactionId)>, LockError> {
    let Some(expires_at) = item.get(EXPIRES_AT) else {
        return Ok(None);
    };
    if number_of::<u64>(expires_at)? >= now {
        return Ok(None);
    }
    Ok(Some((
        entry_key_of(item)?,
        TransactionId::from_bytes(bytes_of(required(item, TRANSACTION)?)?),
    )))
}

impl DynamoDbCausalLockStore {
    async fn confirm_one(
        &self,
        transaction: TransactionId,
        key: &Hash,
        observed_latest: Option<&Hash>,
        now: u64,
    ) -> Result<bool, LockError> {
        let mut values = UpdateValues::new();
        values.push((":transaction", transaction_value(transaction)));
        values.push((":false", AttributeValue::Bool(false)));
        values.push((":true", AttributeValue::Bool(true)));
        values.push((":now", AttributeValue::number(now)));
        values.push((
            ":expires_at",
            AttributeValue::number(now.saturating_add(self.lease.lock_ms)),
        ));
        if let Some(observed) = observed_latest {
            values.push((":observed_latest", AttributeValue::blob(observed.data())));
        }
        let update = Update {
            expression: if observed_latest.is_some() {
                CONFIRM_OBSERVED
            } else {
                CONFIRM_UNOBSERVED
            },
            condition: Some(CONFIRM_CONDITION),
            names: names(),
            values,
            return_values: ReturnValue::None,
            return_values_on_failure: true,
            returned_attributes: ItemAttributes::All,
        };
        match self
            .table
            .update(
                &key_item(key),
                &update,
                EXPIRY_ATTRIBUTES,
                "confirming a reservation",
            )
            .await?
        {
            Written::Applied(_) => Ok(true),
            Written::Refused(Some(found)) => Ok(lock_expiry(&found)?
                .is_some_and(|expires_at| expires_at >= now)
                && lock_session(&found)?
                    .is_some_and(|(found, confirmed)| confirmed && found == transaction)),
            Written::Refused(None) => Ok(false),
        }
    }

    /// Drops `key`'s reservation under `transaction`, where the reservation found a chain or a
    /// pending mark, with one update that removes the lock.
    async fn unreserve_one(&self, transaction: TransactionId, key: &Hash) -> Result<(), LockError> {
        let remove = remove_lock(UNRESERVE_CONDITION, unreserve_values(transaction));
        self.table
            .remove_half(
                &key_item(key),
                &remove,
                is_bare,
                "cancelling a reservation",
                None,
            )
            .await?
            .1
    }

    /// Drops `key`'s reservation under `transaction`, where the reservation found neither a chain
    /// nor a pending mark, with a delete conditional also on the item holding neither, followed by
    /// the update [`Self::unreserve_one`] makes only where one was written since.
    async fn cancel_one(&self, transaction: TransactionId, key: &Hash) -> Result<(), LockError> {
        self.table
            .delete_or_remove(
                &key_item(key),
                guard(CANCEL_DELETE, names(), unreserve_values(transaction)),
                |values| remove_lock(UNRESERVE_CONDITION, values),
                SESSION_ATTRIBUTES,
                |found| {
                    Ok(lock_session(found)?
                        .is_some_and(|(found, confirmed)| !confirmed && found == transaction))
                },
                "cancelling a reservation",
            )
            .await?
            .1
    }

    async fn move_one(
        &self,
        transaction: TransactionId,
        holder: BranchId,
        owner: &AttributeValue,
        scope: Context,
        entry: &Move,
        now: u64,
    ) -> Result<bool, LockError> {
        let mut values = UpdateValues::new();
        values.push((":from", AttributeValue::blob(entry.from.data())));
        values.push((":owner", owner.clone()));
        values.push((
            ":from_transaction",
            transaction_value(entry.from_transaction),
        ));
        values.push((":true", AttributeValue::Bool(true)));
        values.push((":now", AttributeValue::number(now)));
        values.push((":holder", AttributeValue::blob(holder.data())));
        values.push((":transaction", transaction_value(transaction)));
        values.push((
            ":expires_at",
            AttributeValue::number(now.saturating_add(self.lease.lock_ms)),
        ));
        values.push((":node_id", AttributeValue::number(entry.node_id)));
        values.push((
            ":resolved_revision",
            AttributeValue::blob(entry.resolved_revision.data()),
        ));
        values.push((":held_sk", held_sort(scope, holder, entry.file)));
        if let Some(granted) = &entry.granted_content {
            values.push((":granted_content", AttributeValue::blob(granted.data())));
        }
        let update = Update {
            expression: if entry.granted_content.is_some() {
                MOVE_GRANTED
            } else {
                MOVE_DELETED
            },
            condition: Some(MOVE_CONDITION),
            names: names(),
            values,
            return_values: ReturnValue::None,
            return_values_on_failure: true,
            returned_attributes: ItemAttributes::All,
        };
        match self
            .table
            .update(
                &key_item(&entry.key),
                &update,
                EXPIRY_ATTRIBUTES,
                "moving a lock",
            )
            .await?
        {
            Written::Applied(_) => Ok(true),
            Written::Refused(found) => already_moved(found.as_ref(), holder, transaction, now),
        }
    }

    async fn renew_one(
        &self,
        holder: BranchId,
        owner: Option<&AttributeValue>,
        key: &Hash,
        now: u64,
    ) -> Result<Option<u64>, LockError> {
        let expires_at = now.saturating_add(self.lease.lock_ms);
        let mut values: UpdateValues = holder_values(holder, owner);
        values.push((":true", AttributeValue::Bool(true)));
        values.push((":now", AttributeValue::number(now)));
        values.push((":expires_at", AttributeValue::number(expires_at)));
        let update = Update {
            expression: RENEW,
            condition: Some(if owner.is_some() {
                RENEW_OWNER_CONDITION
            } else {
                RENEW_CONDITION
            }),
            names: ExprNames::new(),
            values,
            return_values: ReturnValue::None,
            return_values_on_failure: false,
            returned_attributes: ItemAttributes::All,
        };
        let renewed = self
            .table
            .update(
                &key_item(key),
                &update,
                ItemAttributes::All,
                "renewing a lock",
            )
            .await?
            .applied();
        Ok(renewed.then_some(expires_at))
    }

    /// Releases `entry`'s lock where `holder`, and `owner` where given, holds it. The lock released,
    /// as the write that released it found it, where it released one. A failed delete of the item
    /// the release left bare is logged rather than returned: the lock is released, and a release
    /// resent after the failure finds no lock and reports the key refused. The lock reported carries
    /// `owner` as its user where given, and otherwise the user the released item records, shared
    /// through `shared` with the lock released before where it's the same user.
    async fn release_one(
        &self,
        holder: BranchId,
        owner: Option<&AttributeValue>,
        shared: &SharedOwner,
        entry: &FileKey,
    ) -> Result<Option<ReleasedLock>, LockError> {
        let (delete, remove) = if owner.is_some() {
            (RELEASE_OWNER_DELETE, HELD_BY_OWNER)
        } else {
            (RELEASE_DELETE, HELD_BY)
        };
        let (released, deleted) = self
            .table
            .delete_or_release(
                &key_item(&entry.key),
                guard(delete, ExprNames::new(), holder_values(holder, owner)),
                |values| remove_lock(remove, values),
                HOLDER_ATTRIBUTES,
                |found| {
                    Ok(held_by(
                        found,
                        holder,
                        owner.and_then(AttributeValue::as_str),
                    ))
                },
                "releasing a lock",
            )
            .await?;
        if let Err(error) = deleted {
            warn!(
                ?error,
                "Deleting the item a released causal lock left bare failed"
            );
        }
        let named = owner.and_then(AttributeValue::as_str);
        released_by(released, |item| {
            let owner = match named {
                Some(name) => name,
                None => lock_owner(item)?,
            };
            released_lock(item, shared.of(owner), entry.file)
        })
    }

    /// Releases `key`'s lock where `transaction` took it, confirmed or not.
    async fn release_taken_one(
        &self,
        transaction: TransactionId,
        key: &Hash,
    ) -> Result<(), LockError> {
        let values = ExprValues::from_iter([(":transaction", transaction_value(transaction))]);
        self.table
            .delete_or_remove(
                &key_item(key),
                guard(RELEASE_TAKEN_DELETE, names(), values),
                |values| remove_lock(TAKEN, values),
                SESSION_ATTRIBUTES,
                |found| Ok(lock_session(found)?.is_some_and(|(found, _)| found == transaction)),
                "releasing the locks a transaction took",
            )
            .await?
            .1
    }

    async fn conclude_one(
        &self,
        scope: ScopePrefix,
        holder: BranchId,
        owner: &AttributeValue,
        entry: &Conclusion,
    ) -> Result<Option<Hash>, LockError> {
        let mut values = UpdateValues::new();
        values.push((":holder", AttributeValue::blob(holder.data())));
        values.push((":owner", owner.clone()));
        values.push((":transaction", transaction_value(entry.transaction)));
        values.push((":true", AttributeValue::Bool(true)));
        latest_values(&mut values, scope, &entry.key, entry.file, &entry.latest);
        let update = Update {
            expression: conclude_expression(&entry.latest),
            condition: Some(CONCLUDE_CONDITION),
            names: names(),
            values,
            return_values: ReturnValue::None,
            return_values_on_failure: true,
            returned_attributes: ItemAttributes::All,
        };
        let concluded = match self
            .table
            .update(
                &key_item(&entry.key),
                &update,
                CONCLUDED_ATTRIBUTES,
                "concluding a session",
            )
            .await?
        {
            Written::Applied(_) => true,
            Written::Refused(found) => already_concluded(found.as_ref(), &entry.latest)?,
        };
        Ok((!concluded).then_some(entry.key))
    }

    /// Releases `key`'s lock, whoever holds it. The lock released, as the write that released it
    /// found it, where it released one, with the outcome of the delete of the item the release
    /// left bare, whose failure leaves the lock released. The delete's condition also holds for an
    /// absent item, which hands back nothing, and for an item left bare, which carries no lock.
    /// Where `owner` is given, both writes are also conditioned on the lock's being held for that
    /// user, so a lock held for another user is refused and left held, and an absent or bare item
    /// is refused too.
    async fn force_release_one(
        &self,
        entry: &FileKey,
        owner: Option<&AttributeValue>,
        shared: &SharedOwner,
    ) -> Result<(Option<ReleasedLock>, Result<(), LockError>), LockError> {
        let (delete, remove, values, refused) = match owner {
            Some(owner) => (
                OWNED_NO_CHAIN,
                OWNED,
                ExprValues::from_iter([(":owner", owner.clone())]),
                HOLDER_ATTRIBUTES,
            ),
            None => (NO_CHAIN, HAS_LOCK, ExprValues::new(), LOCK_ATTRIBUTES),
        };
        let named = owner.and_then(AttributeValue::as_str);
        let (written, deleted) = self
            .table
            .delete_or_release(
                &key_item(&entry.key),
                guard(delete, ExprNames::new(), values),
                |values| remove_lock(remove, values),
                refused,
                |found| {
                    Ok(found.get(HOLDER).is_some()
                        && named.is_none_or(|owner| owner_is(found, owner)))
                },
                "force-releasing a lock",
            )
            .await?;
        let released = match written {
            Written::Applied(None) => None,
            written => released_by(written, |item| {
                released_lock(item, shared.of(lock_owner(item)?), entry.file)
            })?,
        };
        Ok((released, deleted))
    }

    async fn clear_one(&self, key: &Hash) -> Result<(), LockError> {
        self.table
            .delete_or_remove(
                &key_item(key),
                guard(NO_LOCK, ExprNames::new(), ExprValues::new()),
                |values| Update {
                    expression: REMOVE_CHAIN,
                    condition: Some(HAS_ITEM),
                    names: ExprNames::new(),
                    values: UpdateValues::from_iter(values),
                    return_values: ReturnValue::AllNew,
                    return_values_on_failure: true,
                    returned_attributes: BARE_ATTRIBUTES,
                },
                CHAIN_PRESENCE_ATTRIBUTES,
                |found| Ok(found.get(REVISION).is_some() || found.get(PENDING).is_some()),
                "clearing a latest entry",
            )
            .await?
            .1
    }

    async fn seed_one(&self, scope: ScopePrefix, seed: &Seed) -> Result<(), LockError> {
        let mut values = UpdateValues::new();
        latest_values(&mut values, scope, &seed.key, seed.file, &seed.latest);
        let update = Update {
            expression: seed_expression(&seed.latest),
            condition: Some(SEED_CONDITION),
            names: ExprNames::new(),
            values,
            return_values: ReturnValue::None,
            return_values_on_failure: false,
            returned_attributes: ItemAttributes::All,
        };
        self.table
            .update(
                &key_item(&seed.key),
                &update,
                ItemAttributes::All,
                "seeding a latest entry",
            )
            .await?;
        Ok(())
    }

    async fn mark_pending_one(&self, scope: ScopePrefix, entry: &FileKey) -> Result<(), LockError> {
        let mut values = UpdateValues::new();
        values.push((":true", AttributeValue::Bool(true)));
        values.push((
            ":scope_pk",
            AttributeValue::B(scope.partition(shard(&entry.key))),
        ));
        values.push((":scope_sk", scope_sort(entry.file)));
        let update = Update {
            expression: MARK_PENDING,
            condition: Some(NO_CHAIN),
            names: ExprNames::new(),
            values,
            return_values: ReturnValue::None,
            return_values_on_failure: false,
            returned_attributes: ItemAttributes::All,
        };
        self.table
            .update(
                &key_item(&entry.key),
                &update,
                ItemAttributes::All,
                "marking a file pending",
            )
            .await?;
        Ok(())
    }

    /// Releases the lock under `key` where it still carries `transaction` and has expired at `now`,
    /// with the delete and, where that is refused, the removal [`Table::delete_or_release`] makes,
    /// without its check of a resent write ([`known_release`]): a reap whose delete applied in an
    /// attempt it saw no answer to reports no lock, and sends no `resource_unlocked` for it. The
    /// lock released, as the item handed back carried it, where it released one, with the outcome
    /// of the delete of the item it left bare, whose failure leaves the lock released.
    ///
    /// Makes the two writes itself rather than through [`Table::delete_or_release`], which hands
    /// back [`RELEASED_ATTRIBUTES`]: the reap reads the released lock's file from the `held` sort
    /// key, which only [`REAPED_ATTRIBUTES`] names. Given the attributes to hand back, and its
    /// closures, `delete_or_release` would make this future 528 bytes larger, for each of the
    /// [`IN_FLIGHT`] reaps a sweep runs at once, and each release's 32 bytes larger.
    async fn reap_one(
        &self,
        key: Hash,
        transaction: TransactionId,
        now: u64,
        shared: &SharedOwner,
    ) -> Result<(Option<ReleasedLock>, Result<(), LockError>), LockError> {
        let values = ExprValues::from_iter([
            (":transaction", transaction_value(transaction)),
            (":now", AttributeValue::number(now)),
        ]);
        let key = key_item(&key);
        let guard = guard(REAP_DELETE, names(), values);
        let context = "reaping an expired lock";
        let (written, deleted) = match self
            .table
            .delete(
                &key,
                &guard,
                Some(REAPED_ATTRIBUTES),
                EXPIRY_ATTRIBUTES,
                context,
            )
            .await?
        {
            Written::Refused(Some(found)) if expired_under(&found, transaction, now)? => {
                let remove = handing_back_released(
                    remove_lock(REAP_REMOVE, guard.expression_values),
                    REAPED_ATTRIBUTES,
                );
                self.table
                    .remove_half(&key, &remove, only_lock, context, None)
                    .await?
            }
            written => (written, Ok(())),
        };
        let released = released_by(written, |item| {
            released_lock(item, shared.of(lock_owner(item)?), held_ids(item)?.1)
        })?;
        Ok((released, deleted))
    }

    /// Reaps `repository`'s expired locks into `reaped`, releasing them as the `held` index is
    /// listed, through [`each_bounded_listed`]: the listing reads on while fewer than
    /// [`IN_FLIGHT`] releases run, and holds one page of locks it read. It takes the expired locks
    /// [`REAP_BATCH`] at a time, and once a batch's releases have finished hands the locks they
    /// released to `sink` before it takes the next, so it holds at most one batch of records.
    /// After a failed release, listing or delete of an item a release left bare, no more releases
    /// start, and once those in flight have finished the locks released are handed to `sink` and
    /// the call returns the first failure.
    async fn reap_repository(
        &self,
        repository: RepositoryId,
        reaped: &mut Reaped,
        sink: &mut dyn ReapSink,
        in_sink: &mut Duration,
    ) -> Result<(), LockError> {
        let now = self.clock.now();
        let mut expired = pin!(
            held_items(self.table.clone(), repository, None, Some(&REAP_PROJECTION))
                .map_ok(|page| stream::iter(page.into_iter().map(Ok)))
                .try_flatten()
                .try_filter_map(move |item| std::future::ready(expired_lock(&item, now)))
        );
        let shared = SharedOwner::default();
        loop {
            let mut taken = 0usize;
            let batch = expired.as_mut().inspect(|_| taken += 1).take(REAP_BATCH);
            let written = each_bounded_listed(
                batch,
                |(key, transaction)| self.reap_one(key, transaction, now, &shared),
                |(released, deleted): (Option<ReleasedLock>, Result<(), LockError>)| {
                    if let Some(lock) = released {
                        if lock.confirmed {
                            reaped.expired += 1;
                        } else {
                            reaped.abandoned += 1;
                        }
                        reaped.released.push(lock);
                    }
                    deleted
                },
            )
            .await;
            *in_sink += hand_reaped(&self.metrics, &mut reaped.released, sink, now).await;
            written?;
            if taken < REAP_BATCH {
                return Ok(());
            }
        }
    }

    async fn reserve_entry(
        &self,
        transaction: TransactionId,
        holder: BranchId,
        owner: &str,
        repository: RepositoryId,
        scope: Context,
        entry: &Reservation,
    ) -> Result<Chain, ReservationFailure> {
        let now = self.clock.now();
        let mut values = UpdateValues::new();
        values.push((":now", AttributeValue::number(now)));
        values.push((":transaction", transaction_value(transaction)));
        values.push((":false", AttributeValue::Bool(false)));
        values.push((":holder", AttributeValue::blob(holder.data())));
        values.push((":owner", AttributeValue::string(owner)));
        values.push((
            ":expires_at",
            AttributeValue::number(now.saturating_add(self.lease.reservation_ms)),
        ));
        values.push((":node_id", AttributeValue::number(entry.node_id)));
        values.push((
            ":resolved_revision",
            AttributeValue::blob(entry.resolved_revision.data()),
        ));
        values.push((
            ":held_pk",
            AttributeValue::B(held_partition(repository, shard(&entry.key))),
        ));
        values.push((":held_sk", held_sort(scope, holder, entry.file)));
        if let Some(granted) = &entry.granted_content {
            values.push((":granted_content", AttributeValue::blob(granted.data())));
        }
        let update = Update {
            expression: if entry.granted_content.is_some() {
                RESERVE_GRANTED
            } else {
                RESERVE_DELETED
            },
            condition: Some(RESERVE_CONDITION),
            names: names(),
            values,
            return_values: ReturnValue::AllOld,
            return_values_on_failure: true,
            returned_attributes: CHAIN_ATTRIBUTES,
        };
        let written = self
            .table
            .update(
                &key_item(&entry.key),
                &update,
                ItemAttributes::All,
                "reserving a key",
            )
            .await
            .map_err(ReservationFailure::Store)?;
        match written {
            Written::Applied(previous) => previous
                .as_ref()
                .map_or(Ok(Chain::None), read_chain)
                .map_err(ReservationFailure::Store),
            Written::Refused(found) => Err(conflict(found.as_ref())),
        }
    }

    async fn edit_pending_extensions(
        &self,
        repository: RepositoryId,
        add: &[String],
        remove: &[String],
    ) -> Result<(), LockError> {
        let key = key_item(&backfill_key(repository));
        let Some(item) = self.backfill_item(&key).await? else {
            return Ok(());
        };
        let mut current = read_extensions(&item)?;
        for _ in 0..PENDING_EXTENSIONS_ATTEMPTS {
            let edited = edited_extensions(&current, add, remove);
            if edited == current {
                return Ok(());
            }
            let update = Update {
                expression: SET_PENDING_EXTENSIONS,
                condition: Some(PENDING_EXTENSIONS_UNCHANGED),
                names: ExprNames::new(),
                values: UpdateValues::from_iter([
                    (":extensions", extensions_value(&edited)),
                    (":previous", extensions_value(&current)),
                ]),
                return_values: ReturnValue::None,
                return_values_on_failure: true,
                returned_attributes: ItemAttributes::All,
            };
            match self
                .table
                .update(
                    &key,
                    &update,
                    ItemAttributes::All,
                    "listing pending extensions",
                )
                .await?
            {
                Written::Applied(_) | Written::Refused(None) => return Ok(()),
                Written::Refused(Some(found)) => current = read_extensions(&found)?,
            }
        }
        Err(LockError::internal(
            "the pending extensions kept changing while being edited",
        ))
    }

    /// The backfill marker under `key`, read with a strongly consistent read.
    fn backfill_item<'a>(
        &'a self,
        key: &'a Item,
    ) -> impl Future<Output = Result<Option<Item>, LockError>> + 'a {
        with_backoff(is_retried, move || async move {
            self.table
                .dynamodb
                .get_item(&self.table.name, key.clone(), true)
                .await
                .map(|output| output.item)
                .map_err(lock_failure("reading a backfill marker"))
        })
    }
}

#[async_trait]
impl CausalLockStore for DynamoDbCausalLockStore {
    async fn reserve_one(
        &self,
        transaction: TransactionId,
        holder: BranchId,
        owner: &Arc<str>,
        repository: RepositoryId,
        scope: Context,
        entry: &Reservation,
    ) -> Result<Chain, ReservationFailure> {
        let started = Instant::now();
        let outcome = self
            .reserve_entry(transaction, holder, owner, repository, scope, entry)
            .await;
        self.metrics.record_reserve(started, &outcome);
        outcome
    }

    async fn confirm(
        &self,
        transaction: TransactionId,
        entries: &[(Hash, Option<Hash>)],
    ) -> Result<Vec<Hash>, LockError> {
        self.metrics
            .timed(Operation::Confirm, async {
                let now = self.clock.now();
                let mut not_confirmed = Vec::new();
                each_bounded(
                    entries,
                    |(key, observed)| async move {
                        let held = self
                            .confirm_one(transaction, key, observed.as_ref(), now)
                            .await?;
                        Ok((!held).then_some(*key))
                    },
                    |key| not_confirmed.extend(key),
                )
                .await?;
                Ok(not_confirmed)
            })
            .await
    }

    async fn cancel(
        &self,
        transaction: TransactionId,
        entries: &[(Hash, bool)],
    ) -> Result<(), LockError> {
        self.metrics
            .timed(
                Operation::Cancel,
                each_bounded(
                    entries,
                    |(key, found_chain)| {
                        if *found_chain {
                            Either::Left(self.unreserve_one(transaction, key))
                        } else {
                            Either::Right(self.cancel_one(transaction, key))
                        }
                    },
                    |()| {},
                ),
            )
            .await
    }

    async fn confirm_moves(
        &self,
        transaction: TransactionId,
        holder: BranchId,
        owner: &str,
        scope: Context,
        moves: &[Move],
    ) -> Result<Vec<Hash>, LockError> {
        self.metrics
            .timed(Operation::ConfirmMoves, async {
                let now = self.clock.now();
                let owner = AttributeValue::string(owner);
                let owner = &owner;
                let mut not_moved = Vec::new();
                each_bounded(
                    moves,
                    |entry| async move {
                        let moved = self
                            .move_one(transaction, holder, owner, scope, entry, now)
                            .await?;
                        Ok((!moved).then_some(entry.key))
                    },
                    |key| not_moved.extend(key),
                )
                .await?;
                Ok(not_moved)
            })
            .await
    }

    async fn renew(
        &self,
        holder: BranchId,
        owner: Option<&str>,
        keys: &[Hash],
    ) -> Result<Vec<Option<u64>>, LockError> {
        self.metrics
            .timed(Operation::Renew, async {
                let now = self.clock.now();
                let owner = owner.map(AttributeValue::string);
                let owner = owner.as_ref();
                let mut renewed = vec![None; keys.len()];
                each_bounded(
                    keys.iter().enumerate(),
                    |(index, key)| async move {
                        Ok((index, self.renew_one(holder, owner, key, now).await?))
                    },
                    |(index, expiry)| renewed[index] = expiry,
                )
                .await?;
                Ok(renewed)
            })
            .await
    }

    async fn release(
        &self,
        owner: Option<&str>,
        keys: &[(BranchId, FileKey)],
        released: &mut Released,
    ) -> Result<(), LockError> {
        self.metrics
            .timed(Operation::Release, async {
                let owner = owner.map(AttributeValue::string);
                let owner = owner.as_ref();
                let shared = SharedOwner::default();
                let shared = &shared;
                each_bounded(
                    keys,
                    |(holder, entry)| async move {
                        let lock = self.release_one(*holder, owner, shared, entry).await?;
                        Ok(lock.ok_or(entry.key))
                    },
                    |lock| match lock {
                        Ok(lock) => released.released.push(lock),
                        Err(key) => released.refused.push(key),
                    },
                )
                .await
            })
            .await
    }

    async fn release_taken(
        &self,
        transaction: TransactionId,
        keys: &[FileKey],
    ) -> Result<(), LockError> {
        self.metrics
            .timed(
                Operation::ReleaseTaken,
                each_bounded(
                    keys,
                    |file| self.release_taken_one(transaction, &file.key),
                    |()| {},
                ),
            )
            .await
    }

    async fn conclude(
        &self,
        repository: RepositoryId,
        scope: Context,
        holder: BranchId,
        owner: &str,
        entries: &[Conclusion],
    ) -> Result<Vec<Hash>, LockError> {
        self.metrics
            .timed(Operation::Conclude, async {
                let scope = ScopePrefix::of(repository, scope);
                let owner = AttributeValue::string(owner);
                let mut refused = Vec::new();
                each_bounded(
                    entries,
                    |entry| self.conclude_one(scope, holder, &owner, entry),
                    |key| refused.extend(key),
                )
                .await?;
                Ok(refused)
            })
            .await
    }

    async fn force_release(
        &self,
        keys: &[FileKey],
        owner: Option<&str>,
        released: &mut Vec<ReleasedLock>,
    ) -> Result<(), LockError> {
        self.metrics
            .timed(Operation::ForceRelease, async {
                let shared = SharedOwner::default();
                let owner = owner.map(AttributeValue::string);
                let owner = owner.as_ref();
                each_bounded_checked(
                    keys,
                    |entry| self.force_release_one(entry, owner, &shared),
                    |(lock, deleted)| {
                        released.extend(lock);
                        deleted
                    },
                )
                .await
            })
            .await
    }

    async fn holders(&self, keys: &[Hash]) -> Result<Vec<Option<LockHolder>>, LockError> {
        self.metrics
            .timed(Operation::Holders, async {
                let now = self.clock.now();
                let locks = self
                    .table
                    .read(keys, None, |item| read_live_lock(item, now))
                    .await?;
                Ok(keys
                    .iter()
                    .map(|key| locks.get(key).cloned().flatten())
                    .collect())
            })
            .await
    }

    /// Queries the `held` index's shards, by the sort key's prefix for a scope or a branch, and
    /// reads each listed item, keeping those whose sort key still starts with the prefix and,
    /// where the filter names one, whose owner is the user. The index is eventually
    /// consistent, so a lock taken just before the call may be missing from the listing, and one
    /// moved to another branch during the listing may be listed twice. The `store.latency`
    /// sample times building the stream, not reading it.
    async fn held(
        &self,
        repository: RepositoryId,
        filter: HeldFilter,
    ) -> Result<HeldStream, LockError> {
        self.metrics
            .timed(Operation::Held, async {
                let now = self.clock.now();
                let prefix = held_prefix(filter.range);
                let selected = Arc::new((prefix.clone(), filter));
                let locks = held_items(self.table.clone(), repository, prefix, None)
                    .map_ok(move |items| {
                        let selected = selected.clone();
                        stream::iter(items.into_iter().filter_map(move |item| {
                            let (prefix, filter) = &*selected;
                            held_lock(&item, now, prefix.as_deref(), filter).transpose()
                        }))
                    })
                    .try_flatten();
                Ok(locks.boxed())
            })
            .await
    }

    async fn latest(
        &self,
        _repository: RepositoryId,
        keys: &[Hash],
    ) -> Result<Vec<Chain>, LockError> {
        self.metrics
            .timed(Operation::Latest, async {
                let chains = self
                    .table
                    .read(keys, Some(&LATEST_PROJECTION), read_chain)
                    .await?;
                Ok(keys
                    .iter()
                    .map(|key| chains.get(key).copied().unwrap_or(Chain::None))
                    .collect())
            })
            .await
    }

    async fn clear_latest(
        &self,
        _repository: RepositoryId,
        _scope: Context,
        keys: &[Hash],
    ) -> Result<(), LockError> {
        self.metrics
            .timed(
                Operation::ClearLatest,
                each_bounded(keys, |key| self.clear_one(key), |()| {}),
            )
            .await
    }

    async fn set_if_absent(
        &self,
        repository: RepositoryId,
        scope: Context,
        entries: &[Seed],
    ) -> Result<(), LockError> {
        self.metrics
            .timed(Operation::SetIfAbsent, async {
                let scope = ScopePrefix::of(repository, scope);
                each_bounded(entries, |seed| self.seed_one(scope, seed), |()| {}).await
            })
            .await
    }

    async fn mark_pending(
        &self,
        repository: RepositoryId,
        scope: Context,
        entries: &[FileKey],
    ) -> Result<(), LockError> {
        self.metrics
            .timed(Operation::MarkPending, async {
                let scope = ScopePrefix::of(repository, scope);
                each_bounded(
                    entries,
                    |entry| self.mark_pending_one(scope, entry),
                    |()| {},
                )
                .await
            })
            .await
    }

    /// Reads the marker with a strongly consistent read, so each call builds the state it returns.
    async fn backfill_state(
        &self,
        repository: RepositoryId,
    ) -> Result<Option<Arc<BackfillState>>, LockError> {
        self.metrics
            .timed(Operation::BackfillState, async {
                self.backfill_item(&key_item(&backfill_key(repository)))
                    .await?
                    .map(|item| {
                        Ok(Arc::new(BackfillState {
                            pending_extensions: read_extensions(&item)?,
                        }))
                    })
                    .transpose()
            })
            .await
    }

    async fn mark_backfill_complete(&self, repository: RepositoryId) -> Result<(), LockError> {
        self.metrics
            .timed(Operation::MarkBackfillComplete, async {
                let update = Update {
                    expression: BACKFILL_COMPLETE,
                    condition: None,
                    names: ExprNames::new(),
                    values: UpdateValues::from_iter([(":empty", AttributeValue::L(Vec::new()))]),
                    return_values: ReturnValue::None,
                    return_values_on_failure: false,
                    returned_attributes: ItemAttributes::All,
                };
                self.table
                    .update(
                        &key_item(&backfill_key(repository)),
                        &update,
                        ItemAttributes::All,
                        "recording backfill completion",
                    )
                    .await?;
                Ok(())
            })
            .await
    }

    /// An edit of the list read before it, written under the condition that the list is still the
    /// one read, and made again from the list a refused write returns.
    async fn set_pending_extensions(
        &self,
        repository: RepositoryId,
        add: &[String],
        remove: &[String],
    ) -> Result<(), LockError> {
        self.metrics
            .timed(
                Operation::SetPendingExtensions,
                self.edit_pending_extensions(repository, add, remove),
            )
            .await
    }

    /// Queries the `scope` index's shards. The index is eventually consistent, so an entry written
    /// just before the call may be missing from the listing, and one cleared just before may
    /// still be in it. The `store.latency` sample times building the stream, not reading it.
    async fn scope_entries(
        &self,
        repository: RepositoryId,
        scope: Context,
    ) -> Result<KeyStream, LockError> {
        self.metrics
            .timed(Operation::ScopeEntries, async {
                let scope = ScopePrefix::of(repository, scope);
                let table = self.table.clone();
                let keys = every_shard(move |shard| {
                    let query = ScopeQuery {
                        partition: scope.partition(shard),
                    };
                    index_pages(table.clone(), query)
                })
                .map_ok(|rows| stream::iter(rows.into_iter().map(|row| entry_key_of(&row))))
                .try_flatten();
                Ok(keys.boxed())
            })
            .await
    }

    /// [`SCOPE_INDEX_LAG`]: the `scope` index is eventually consistent.
    fn scope_index_lag(&self) -> Duration {
        SCOPE_INDEX_LAG
    }

    /// The table's `ItemCount` from `DescribeTable`. It counts every item, rows that carry only a
    /// lock and backfill markers included, and is approximate: `DynamoDB` refreshes it about every
    /// six hours. A count read less than [`COUNT_REFRESH_MS`] before is answered again without a
    /// call, and without a `store.latency` sample; a failed read leaves the last count as it was.
    async fn count(&self) -> Result<u64, LockError> {
        let now = self.clock.now();
        if let Some(count) = self.recent_count(now) {
            return Ok(count);
        }
        let count = self
            .metrics
            .timed(Operation::Count, async {
                let description = with_backoff(is_retried, || async {
                    self.table
                        .dynamodb
                        .describe_table(&self.table.name)
                        .await
                        .map_err(lock_failure("describing the causal lock table"))
                })
                .await?;
                description
                    .map(|description| description.item_count)
                    .ok_or_else(|| LockError::internal("the causal lock table doesn't exist"))
            })
            .await?;
        *self.counted.lock() = Some(Counted { count, at: now });
        Ok(count)
    }

    /// For each repository, queries the `held` index's shards, reads each listed lock's expiry
    /// with a consistent `BatchGetItem`, and releases each expired lock with its own conditional
    /// write, which hands back the item as it was, so the lock released is reported from it. Once
    /// a repository's read or write fails, no more of its writes start, and the next repository
    /// is reaped; the locks it released before the failure are handed to `sink`.
    async fn reap_into(
        &self,
        repositories: &[RepositoryId],
        reaped: &mut Reaped,
        sink: &mut dyn ReapSink,
    ) {
        let started = Instant::now();
        let mut in_sink = Duration::ZERO;
        for repository in repositories {
            if let Err(error) = self
                .reap_repository(*repository, reaped, sink, &mut in_sink)
                .await
            {
                warn!(%repository, ?error, "Reaping a repository's expired causal locks failed");
                reaped.failed += 1;
            }
        }
        self.metrics.record_reap(started, in_sink, reaped);
    }
}

/// The failure of a reservation the condition refused: the lock and the chain of the item it
/// found.
fn conflict(found: Option<&Item>) -> ReservationFailure {
    let read = found
        .ok_or_else(|| LockError::internal("a refused reservation returned no item"))
        .and_then(|item| {
            let holder = read_lock(item)?
                .ok_or_else(|| LockError::internal("a refused reservation found no lock"))?;
            Ok(ReservationConflict {
                holder,
                chain: read_chain(item)?,
            })
        });
    match read {
        Ok(conflict) => ReservationFailure::Conflict(Box::new(conflict)),
        Err(error) => ReservationFailure::Store(error),
    }
}
