// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
//! [`DynamoDbCausalLockStore`], the causal lock store in one `DynamoDB` table.
//!
//! One item per entry key carries both halves of a `(repository, scope, file)`: the chain
//! attributes, which persist, and the lock attributes, present only while a lock is held. One
//! more item per repository, under its backfill key, records the repository's backfill state and
//! carries neither half.
//!
//! Two sparse `KEYS_ONLY` indexes serve the listings. `held` holds an item while it carries a
//! lock, keyed by [`HELD_PK`], the repository and a shard, and [`HELD_SK`], the holder branch and
//! the file. `scope` holds an item while it carries a latest entry or a pending mark, keyed by
//! [`SCOPE_PK`], a prefix hashed from the repository and the scope, and a shard, and
//! [`SCOPE_SK`], the file. Each index partition key carries one of [`SHARDS`] shards from the
//! entry key's last byte, so a listing queries every shard. Every index key is binary: the 16-byte
//! ids and prefix in the order named, and a partition key's shard as one more byte. The index key
//! attributes have two-letter names, since `DynamoDB` stores each attribute's name in every index
//! row and charges a listing by the bytes of the rows it reads.
//!
//! Every write of an entry is one conditional `UpdateItem` or `DeleteItem` on one item.
//! `BatchWriteItem` ignores conditions and writes whole items, and `TransactWriteItems` caps its
//! width, so neither is used.

use std::collections::HashMap;
use std::collections::HashSet;
use std::future::Future;
use std::pin::pin;
use std::sync::Arc;
use std::time::Instant;

use async_trait::async_trait;
use futures::Stream;
use futures::StreamExt;
use futures::TryStreamExt;
use futures::stream;
use futures::stream::FuturesUnordered;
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
use lore_revision::lock::causal::HeldStream;
use lore_revision::lock::causal::KeyStream;
use lore_revision::lock::causal::Latest;
use lore_revision::lock::causal::Lease;
use lore_revision::lock::causal::LockHolder;
use lore_revision::lock::causal::Move;
use lore_revision::lock::causal::OffProtocol;
use lore_revision::lock::causal::Reaped;
use lore_revision::lock::causal::Reservation;
use lore_revision::lock::causal::ReservationConflict;
use lore_revision::lock::causal::ReservationFailure;
use lore_revision::lock::causal::Seed;
use lore_revision::lock::causal::TransactionId;
use lore_revision::lock::causal::backfill_key;
use lore_revision::lock::causal::metrics::CausalLockMetrics;
use lore_revision::lock::causal::metrics::Operation;
use lore_revision::lore::BranchId;
use lore_revision::lore::RepositoryId;
use tracing::warn;

use crate::aws::dynamodb::QueryOutput;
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
use crate::store::lock_store::shedding_or_internal;
use crate::store::with_backoff;

/// The table's partition key: the entry key, or a repository's backfill key.
pub const KEY: &str = "k";
/// The `held` index's partition key: the repository and a shard, 17 bytes.
pub const HELD_PK: &str = "hp";
/// The `held` index's sort key: the holder branch and the file, 32 bytes.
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
/// How many shards each index partition key spreads over.
#[lore_macro::test_pub]
const SHARDS: u8 = 64;

/// How many writes or shard listings one operation keeps in flight at most.
///
/// It bounds what a listing holds: at most this many index pages, of up to a megabyte each, and
/// the items read for them.
#[lore_macro::test_pub]
const IN_FLIGHT: usize = 32;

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
const PENDING: &str = "pending";
const PENDING_EXTENSIONS: &str = "pending_extensions";
const OFF_PROTOCOL_REVISION: &str = "revision";
const OFF_PROTOCOL_BRANCH: &str = "branch";
const OFF_PROTOCOL_AT: &str = "at";

/// `transaction` is a reserved word in expressions, so they name it through this placeholder.
const TRANSACTION_NAME: (&str, &str) = ("#transaction", TRANSACTION);

/// What the reaper reads of each listed item: as many attributes as an [`Item`] holds inline.
const REAP_PROJECTION: Projection = Projection {
    expression: "k, expires_at, #transaction, confirmed",
    names: &[TRANSACTION_NAME],
};

/// What [`CausalLockStore::latest`] reads of each item: its key and what [`read_chain`] reads.
const LATEST_PROJECTION: Projection = Projection {
    expression: "k, revision, content, deleted, off_protocol, pending",
    names: &[],
};

/// The attributes [`is_bare`] reads.
const BARE_ATTRIBUTES: ItemAttributes = ItemAttributes::Only(&[HOLDER, REVISION, PENDING]);
/// The attributes [`lock_session`] reads.
const SESSION_ATTRIBUTES: ItemAttributes = ItemAttributes::Only(&[HOLDER, TRANSACTION, CONFIRMED]);
/// The attributes [`held_by`] reads.
const HOLDER_ATTRIBUTES: ItemAttributes = ItemAttributes::Only(&[HOLDER, OWNER]);
/// The attributes [`lock_session`] and [`lock_expiry`] read.
const EXPIRY_ATTRIBUTES: ItemAttributes =
    ItemAttributes::Only(&[HOLDER, TRANSACTION, CONFIRMED, EXPIRES_AT]);
/// The attribute that tells whether an item carries a lock.
const LOCK_ATTRIBUTES: ItemAttributes = ItemAttributes::Only(&[HOLDER]);
/// The attributes that tell whether an item carries a chain or a pending mark.
const CHAIN_PRESENCE_ATTRIBUTES: ItemAttributes = ItemAttributes::Only(&[REVISION, PENDING]);
/// The attributes [`read_chain`] reads.
const CHAIN_ATTRIBUTES: ItemAttributes =
    ItemAttributes::Only(&[REVISION, CONTENT, DELETED, OFF_PROTOCOL, PENDING]);
/// The attributes [`already_concluded`] reads.
const CONCLUDED_ATTRIBUTES: ItemAttributes =
    ItemAttributes::Only(&[HOLDER, REVISION, CONTENT, DELETED, OFF_PROTOCOL, PENDING]);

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
const REMOVE_CHAIN: &str = "REMOVE revision, content, deleted, off_protocol, pending, sp, ss";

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

const CONCLUDE_CONDITION: &str = "holder = :holder AND owner_id = :owner AND \
                                  #transaction = :transaction AND confirmed = :true";

const NO_CHAIN: &str = "attribute_not_exists(revision) AND attribute_not_exists(pending)";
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

/// The update that writes `latest` as a conclusion does: the latest entry and its scope keys,
/// clearing a pending mark, every lock attribute, and whichever optional chain attribute `latest`
/// lacks.
fn conclude_expression(latest: &Latest) -> &'static str {
    match (latest.deleted.is_some(), latest.off_protocol.is_some()) {
        (false, false) => concat!(
            latest_set!(),
            " REMOVE pending, deleted, off_protocol, ",
            lock_attributes!()
        ),
        (true, false) => concat!(
            latest_set!(),
            ", deleted = :deleted REMOVE pending, off_protocol, ",
            lock_attributes!()
        ),
        (false, true) => concat!(
            latest_set!(),
            ", off_protocol = :off_protocol REMOVE pending, deleted, ",
            lock_attributes!()
        ),
        (true, true) => concat!(
            latest_set!(),
            ", deleted = :deleted, off_protocol = :off_protocol REMOVE pending, ",
            lock_attributes!()
        ),
    }
}

/// The update that seeds `latest` where no chain is: the latest entry and its scope keys, clearing
/// a pending mark. An item without a latest entry holds no optional chain attribute to remove.
fn seed_expression(latest: &Latest) -> &'static str {
    match (latest.deleted.is_some(), latest.off_protocol.is_some()) {
        (false, false) => concat!(latest_set!(), " REMOVE pending"),
        (true, false) => concat!(latest_set!(), ", deleted = :deleted REMOVE pending"),
        (false, true) => concat!(
            latest_set!(),
            ", off_protocol = :off_protocol REMOVE pending"
        ),
        (true, true) => concat!(
            latest_set!(),
            ", deleted = :deleted, off_protocol = :off_protocol REMOVE pending"
        ),
    }
}

/// A causal lock store in one `DynamoDB` table, laid out as the [module](self) describes.
///
/// A multi-key operation writes each key with its own conditional write, at most [`IN_FLIGHT`]
/// at a time. Every call `DynamoDB` sheds is retried on the store's back-off ladder, and one still
/// shed once the ladder runs out fails with `SlowDown`. Each call records one `store.latency`
/// sample in its [`CausalLockMetrics`].
pub struct DynamoDbCausalLockStore {
    table: Table,
    lease: Lease,
    clock: Clock,
    metrics: CausalLockMetrics,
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
        }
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

/// The write's outcome from what `DynamoDB` answered: a refused condition is an outcome, carrying
/// the attributes `refused` names of the item it refused, a shed call is `SlowDown`, and any other
/// failure is internal.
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
                .map_err(|error| shedding_or_internal(context)(AwsError::Aws(error)))?;
            Ok(Written::Refused(Some(item)))
        }
        Err(error) => Err(shedding_or_internal(context)(error)),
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
    refused: ItemAttributes,
    context: &'static str,
) -> Result<Written, LockError> {
    let answer = table
        .dynamodb
        .delete_item_conditional(&table.name, key, guard)
        .await;
    written(answer.map(|_| None), refused, context)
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
        with_backoff(LockError::is_slow_down, move || {
            update_once(self, key, update, refused, context)
        })
    }

    /// Deletes `key`'s item under `guard`, decoding the attributes `refused` names of an item the
    /// guard refuses.
    fn delete<'a>(
        &'a self,
        key: &'a Item,
        guard: &'a ConditionParts,
        refused: ItemAttributes,
        context: &'static str,
    ) -> impl Future<Output = Result<Written, LockError>> + 'a {
        with_backoff(LockError::is_slow_down, move || {
            delete_once(self, key, guard, refused, context)
        })
    }

    /// Removes one half of `key`'s item with `remove`, which hands back what [`is_bare`] reads of
    /// the item as it left it and as its condition refused it, and deletes the item where neither
    /// half remains: after the removal, or where the condition refused a bare item, as it refuses
    /// a removal resent after a lost response. Whether `remove`'s condition held.
    async fn remove_half(
        &self,
        key: &Item,
        remove: &Update,
        context: &'static str,
    ) -> Result<bool, LockError> {
        let (removed, left) = match self.update(key, remove, BARE_ATTRIBUTES, context).await? {
            Written::Applied(left) => (true, left),
            Written::Refused(found) => (false, found),
        };
        if left.as_ref().is_some_and(is_bare) {
            let bare = guard(BARE, ExprNames::new(), ExprValues::new());
            self.delete(key, &bare, ItemAttributes::Only(&[]), context)
                .await?;
        }
        Ok(removed)
    }

    /// Releases one half of `key`'s item: deletes the item where `guard` holds, which it does only
    /// where the item carries no other half, and otherwise, where the item `guard` refused is one
    /// `accepts`, removes the half with the update `remove` builds from `guard`'s values. Whether
    /// either write applied. `accepts` sees only the attributes of the refused item that
    /// `refused` names.
    async fn delete_or_remove(
        &self,
        key: &Item,
        guard: ConditionParts,
        remove: impl FnOnce(ExprValues) -> Update,
        refused: ItemAttributes,
        accepts: impl FnOnce(&Item) -> Result<bool, LockError>,
        context: &'static str,
    ) -> Result<bool, LockError> {
        match self.delete(key, &guard, refused, context).await? {
            Written::Applied(_) => Ok(true),
            Written::Refused(Some(found)) if accepts(&found)? => {
                let remove = remove(guard.expression_values);
                self.remove_half(key, &remove, context).await
            }
            Written::Refused(_) => Ok(false),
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
            let read = with_backoff(LockError::is_slow_down, || async {
                self.dynamodb
                    .batch_get_item(
                        &self.name,
                        window.iter().map(key_item).collect(),
                        true,
                        projection,
                    )
                    .await
                    .map_err(shedding_or_internal("reading causal lock items"))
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
        with_backoff(LockError::is_slow_down, move || async move {
            self.dynamodb
                .query_page(&self.name, query.clone(), cursor)
                .await
                .map_err(shedding_or_internal("querying a causal lock index"))
        })
    }
}

/// Runs `write` for each of `items`, at most [`IN_FLIGHT`] at once, handing each outcome to `done`.
/// After a failure it starts no more, and once the writes in flight have finished it returns the
/// first failure.
#[lore_macro::test_pub]
async fn each_bounded<T, R, Fut>(
    items: impl IntoIterator<Item = T>,
    mut write: impl FnMut(T) -> Fut,
    mut done: impl FnMut(R),
) -> Result<(), LockError>
where
    Fut: Future<Output = Result<R, LockError>>,
{
    let mut items = items.into_iter();
    let mut in_flight = FuturesUnordered::new();
    let mut failure = None;
    loop {
        while failure.is_none() && in_flight.len() < IN_FLIGHT {
            let Some(item) = items.next() else {
                break;
            };
            in_flight.push(write(item));
        }
        match in_flight.next().await {
            Some(Ok(outcome)) => done(outcome),
            Some(Err(error)) => {
                failure.get_or_insert(error);
            }
            None => return failure.map_or(Ok(()), Err),
        }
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

fn held_sort(holder: BranchId, file: Context) -> AttributeValue {
    let mut key = [0u8; 32];
    key[..16].copy_from_slice(holder.data());
    key[16..].copy_from_slice(file.data());
    AttributeValue::blob(key)
}

/// The prefix of the `held` sort keys of the locks `branch` holds.
fn held_branch_prefix(branch: BranchId) -> Blob {
    Blob::from_slice(branch.data())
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

/// Whether an item carries neither half.
fn is_bare(item: &Item) -> bool {
    item.get(HOLDER).is_none() && item.get(REVISION).is_none() && item.get(PENDING).is_none()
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
    Ok(Chain::Latest(Latest {
        revision: hash_of(revision)?,
        content: hash_of(required(item, CONTENT)?)?,
        deleted: item.get(DELETED).map(hash_of).transpose()?,
        off_protocol: item.get(OFF_PROTOCOL).map(read_off_protocol).transpose()?,
    }))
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

/// The file a held item's `held` sort key names.
fn held_file(item: &Item) -> Result<Context, LockError> {
    let sort = bytes_of::<32>(required(item, HELD_SK)?)?;
    let mut file = [0u8; 16];
    file.copy_from_slice(&sort[16..]);
    Ok(Context::from(file))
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
/// attribute it carries.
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

/// One shard of the `held` index, for a repository and, where given, a branch prefix.
#[lore_macro::test_pub]
#[derive(Clone)]
struct HeldQuery {
    partition: Blob,
    branch: Option<Blob>,
}

impl DynamoDbQuery for HeldQuery {
    fn index_name(&self) -> Option<&'static str> {
        Some(HELD_INDEX)
    }

    fn key_condition_expression(&self) -> &str {
        if self.branch.is_some() {
            "hp = :partition AND begins_with(hs, :branch)"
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
        if let Some(branch) = &self.branch {
            values.push((":branch", AttributeValue::B(branch.clone())));
        }
        values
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
}

/// What `shard` streams for each of the [`SHARDS`] shards, merged as it arrives, at most
/// [`IN_FLIGHT`] shards at once.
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
                        .map_err(shedding_or_internal("querying a causal lock index"))?;
                    Some((Some(next), pages + 1))
                }
                None => None,
            };
            Ok(Some((page.items.unwrap_or_default(), next)))
        }
    })
}

/// The items the `held` index lists for `repository`, and for the branch `branch` prefixes where
/// given, whole or with only the attributes `projection` names, read with consistent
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
    branch: Option<Blob>,
    projection: Option<&'static Projection>,
) -> impl Stream<Item = Result<Vec<Item>, LockError>> + Send {
    every_shard(move |shard| {
        let query = HeldQuery {
            partition: held_partition(repository, shard),
            branch: branch.clone(),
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
/// `now` and `filter` selects it.
fn held_lock(item: &Item, now: u64, filter: &HeldFilter) -> Result<Option<HeldLock>, LockError> {
    if !selects(item, filter) {
        return Ok(None);
    }
    let Some(holder) = read_live_lock(item, now)? else {
        return Ok(None);
    };
    Ok(Some(HeldLock {
        key: entry_key_of(item)?,
        file: held_file(item)?,
        holder,
    }))
}

/// Whether `filter` selects the lock an item carries, read from its holder or owner attribute
/// alone.
fn selects(item: &Item, filter: &HeldFilter) -> bool {
    match filter {
        HeldFilter::All => true,
        HeldFilter::Branch(branch) => holder_is(item, *branch),
        HeldFilter::Owner(owner) => owner_is(item, owner),
    }
}

/// Whether a move's refused condition found the lock already moved to `holder` under
/// `transaction`, as a move resent after a lost response finds it.
fn already_moved(
    found: Option<&Item>,
    holder: BranchId,
    transaction: TransactionId,
) -> Result<bool, LockError> {
    let Some(found) = found else {
        return Ok(false);
    };
    Ok(holder_is(found, holder)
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

/// What an item read under [`REAP_PROJECTION`] tells the reaper: its key, the transaction its lock
/// carries, and whether the lock was confirmed, where the lock expired before `now`. Every lock
/// carries an expiry, written with its holder and removed with it, so an item without one carries
/// no lock.
fn expired_lock(item: &Item, now: u64) -> Result<Option<(Hash, TransactionId, bool)>, LockError> {
    let Some(expires_at) = item.get(EXPIRES_AT) else {
        return Ok(None);
    };
    if number_of::<u64>(expires_at)? >= now {
        return Ok(None);
    }
    Ok(Some((
        entry_key_of(item)?,
        TransactionId::from_bytes(bytes_of(required(item, TRANSACTION)?)?),
        confirmed_of(item)?,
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

    async fn cancel_one(&self, transaction: TransactionId, key: &Hash) -> Result<(), LockError> {
        let values = ExprValues::from_iter([
            (":transaction", transaction_value(transaction)),
            (":false", AttributeValue::Bool(false)),
        ]);
        self.table
            .delete_or_remove(
                &key_item(key),
                guard(CANCEL_DELETE, names(), values),
                |values| remove_lock(UNRESERVE_CONDITION, values),
                SESSION_ATTRIBUTES,
                |found| {
                    Ok(lock_session(found)?
                        .is_some_and(|(found, confirmed)| !confirmed && found == transaction))
                },
                "cancelling a reservation",
            )
            .await?;
        Ok(())
    }

    async fn move_one(
        &self,
        transaction: TransactionId,
        holder: BranchId,
        owner: &AttributeValue,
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
        values.push((":held_sk", held_sort(holder, entry.file)));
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
                SESSION_ATTRIBUTES,
                "moving a lock",
            )
            .await?
        {
            Written::Applied(_) => Ok(true),
            Written::Refused(found) => already_moved(found.as_ref(), holder, transaction),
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

    async fn release_one(
        &self,
        holder: BranchId,
        owner: Option<&AttributeValue>,
        key: &Hash,
    ) -> Result<(), LockError> {
        let (delete, remove) = if owner.is_some() {
            (RELEASE_OWNER_DELETE, HELD_BY_OWNER)
        } else {
            (RELEASE_DELETE, HELD_BY)
        };
        self.table
            .delete_or_remove(
                &key_item(key),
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
        Ok(())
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

    async fn force_release_one(&self, key: &Hash) -> Result<(), LockError> {
        self.table
            .delete_or_remove(
                &key_item(key),
                guard(NO_CHAIN, ExprNames::new(), ExprValues::new()),
                |values| remove_lock(HAS_LOCK, values),
                LOCK_ATTRIBUTES,
                |found| Ok(found.get(HOLDER).is_some()),
                "force-releasing a lock",
            )
            .await?;
        Ok(())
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
            .await?;
        Ok(())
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

    /// Releases the lock under `key` where it still carries `transaction` and has expired at
    /// `now`. Whether it released.
    async fn reap_one(
        &self,
        key: Hash,
        transaction: TransactionId,
        now: u64,
    ) -> Result<bool, LockError> {
        let values = ExprValues::from_iter([
            (":transaction", transaction_value(transaction)),
            (":now", AttributeValue::number(now)),
        ]);
        self.table
            .delete_or_remove(
                &key_item(&key),
                guard(REAP_DELETE, names(), values),
                |values| remove_lock(REAP_REMOVE, values),
                EXPIRY_ATTRIBUTES,
                |found| {
                    Ok(
                        lock_session(found)?.is_some_and(|(found, _)| found == transaction)
                            && lock_expiry(found)?.is_some_and(|expires_at| expires_at < now),
                    )
                },
                "reaping an expired lock",
            )
            .await
    }

    /// Reaps `repository`'s expired locks into `reaped`, one page of the `held` index at a time.
    async fn reap_repository(
        &self,
        repository: RepositoryId,
        reaped: &mut Reaped,
    ) -> Result<(), LockError> {
        let now = self.clock.now();
        let mut pages = pin!(held_items(
            self.table.clone(),
            repository,
            None,
            Some(&REAP_PROJECTION),
        ));
        let mut expired = Vec::new();
        loop {
            let Some(page) = pages.next().await else {
                return Ok(());
            };
            for item in &page? {
                expired.extend(expired_lock(item, now)?);
            }
            each_bounded(
                expired.drain(..),
                |(key, transaction, confirmed)| async move {
                    let released = self.reap_one(key, transaction, now).await?;
                    Ok((released, confirmed))
                },
                |(released, confirmed)| match (released, confirmed) {
                    (false, _) => {}
                    (true, true) => reaped.expired += 1,
                    (true, false) => reaped.abandoned += 1,
                },
            )
            .await?;
        }
    }

    async fn reserve_entry(
        &self,
        transaction: TransactionId,
        holder: BranchId,
        owner: &str,
        repository: RepositoryId,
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
        values.push((":held_sk", held_sort(holder, entry.file)));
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
        with_backoff(LockError::is_slow_down, move || async move {
            self.table
                .dynamodb
                .get_item(&self.table.name, key.clone(), true)
                .await
                .map(|output| output.item)
                .map_err(shedding_or_internal("reading a backfill marker"))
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
        entry: &Reservation,
    ) -> Result<Chain, ReservationFailure> {
        let started = Instant::now();
        let outcome = self
            .reserve_entry(transaction, holder, owner, repository, entry)
            .await;
        self.metrics.record_reserve(started, &outcome);
        outcome
    }

    async fn confirm(
        &self,
        transaction: TransactionId,
        entries: &[(Hash, Option<Hash>)],
    ) -> Result<u32, LockError> {
        self.metrics
            .timed(Operation::Confirm, async {
                let now = self.clock.now();
                let mut confirmed = 0;
                each_bounded(
                    entries,
                    |(key, observed)| self.confirm_one(transaction, key, observed.as_ref(), now),
                    |held| confirmed += u32::from(held),
                )
                .await?;
                Ok(confirmed)
            })
            .await
    }

    async fn cancel(&self, transaction: TransactionId, keys: &[Hash]) -> Result<(), LockError> {
        self.metrics
            .timed(
                Operation::Cancel,
                each_bounded(keys, |key| self.cancel_one(transaction, key), |()| {}),
            )
            .await
    }

    async fn confirm_moves(
        &self,
        transaction: TransactionId,
        holder: BranchId,
        owner: &str,
        moves: &[Move],
    ) -> Result<u32, LockError> {
        self.metrics
            .timed(Operation::ConfirmMoves, async {
                let now = self.clock.now();
                let owner = AttributeValue::string(owner);
                let mut moved = 0;
                each_bounded(
                    moves,
                    |entry| self.move_one(transaction, holder, &owner, entry, now),
                    |applied| moved += u32::from(applied),
                )
                .await?;
                Ok(moved)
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
        holder: BranchId,
        owner: Option<&str>,
        keys: &[Hash],
    ) -> Result<(), LockError> {
        self.metrics
            .timed(Operation::Release, async {
                let owner = owner.map(AttributeValue::string);
                each_bounded(
                    keys,
                    |key| self.release_one(holder, owner.as_ref(), key),
                    |()| {},
                )
                .await
            })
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

    async fn force_release(&self, keys: &[Hash]) -> Result<(), LockError> {
        self.metrics
            .timed(
                Operation::ForceRelease,
                each_bounded(keys, |key| self.force_release_one(key), |()| {}),
            )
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

    /// Queries the `held` index's shards and reads each listed item. The index is eventually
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
                let branch = match &filter {
                    HeldFilter::Branch(branch) => Some(held_branch_prefix(*branch)),
                    HeldFilter::All | HeldFilter::Owner(_) => None,
                };
                let filter = Arc::new(filter);
                let locks = held_items(self.table.clone(), repository, branch, None)
                    .map_ok(move |items| {
                        let filter = filter.clone();
                        stream::iter(
                            items
                                .into_iter()
                                .filter_map(move |item| held_lock(&item, now, &filter).transpose()),
                        )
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

    /// The table's `ItemCount` from `DescribeTable`. It counts every item, rows that carry only a
    /// lock and backfill markers included, and is approximate: `DynamoDB` refreshes it about every
    /// six hours.
    async fn count(&self) -> Result<u64, LockError> {
        self.metrics
            .timed(Operation::Count, async {
                let description = with_backoff(LockError::is_slow_down, || async {
                    self.table
                        .dynamodb
                        .describe_table(&self.table.name)
                        .await
                        .map_err(shedding_or_internal("describing the causal lock table"))
                })
                .await?;
                description
                    .map(|description| description.item_count)
                    .ok_or_else(|| LockError::internal("the causal lock table doesn't exist"))
            })
            .await
    }

    /// For each repository, queries the `held` index's shards, reads each listed lock's expiry
    /// with a consistent `BatchGetItem`, and releases each expired lock with its own conditional
    /// write. Once a repository's read or write fails, no more of its writes start, and the next
    /// repository is reaped.
    async fn reap(&self, repositories: &[RepositoryId]) -> Reaped {
        let started = Instant::now();
        let mut reaped = Reaped::default();
        for repository in repositories {
            if let Err(error) = self.reap_repository(*repository, &mut reaped).await {
                warn!(%repository, ?error, "Reaping a repository's expired causal locks failed");
                reaped.failed += 1;
            }
        }
        self.metrics.record_reap(started, reaped);
        reaped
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
