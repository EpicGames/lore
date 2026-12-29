// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
//! The `DynamoDB` causal lock store against the facade's mock.
//!
//! A mock answers only the calls a test expects, and fails the test on any other: a test that
//! expects only conditional `UpdateItem` and `DeleteItem` calls shows that no batch or transaction
//! write is made.

use std::sync::Arc;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;

use futures::StreamExt;
use futures::TryStreamExt;
use futures::stream;
use lore_aws::aws::dynamodb::DeleteItemOutput;
use lore_aws::aws::dynamodb::GetItemOutput;
use lore_aws::aws::dynamodb::Projection;
use lore_aws::aws::dynamodb::QueryOutput;
use lore_aws::aws::dynamodb::TableDescription;
use lore_aws::aws::dynamodb::Update;
use lore_aws::aws::dynamodb::UpdateItemOutput;
use lore_aws::aws::dynamodb::UpdateItemSeed;
use lore_aws::aws::dynamodb::parse;
use lore_aws::aws::error::AwsCallError;
use lore_aws::aws::error::DynamoErrorCode;
use lore_aws::aws::error::ErrorPayload;
use lore_aws::aws::error::RefusedItem;
use lore_aws::aws::error::ServiceError;
use lore_aws::aws::error::TransportError;
use lore_aws::aws::item::AttributeValue;
use lore_aws::aws::item::ByteStr;
use lore_aws::aws::item::Item;
use lore_aws::aws::json::BodyWriter;
use lore_aws::aws_error::AwsError;
use lore_aws::dynamodb::DynamoError;
use lore_aws::dynamodb::MockDynamoDb;
use lore_aws::dynamodb::ReturnValue;
use lore_aws::store::causal_lock_store::COUNT_REFRESH_MS;
use lore_aws::store::causal_lock_store::DynamoDbCausalLockStore;
use lore_aws::store::causal_lock_store::HELD_PK;
use lore_aws::store::causal_lock_store::HELD_SK;
use lore_aws::store::causal_lock_store::HeldQuery;
use lore_aws::store::causal_lock_store::READ_WINDOW;
use lore_aws::store::causal_lock_store::SCOPE_PK;
use lore_aws::store::causal_lock_store::SCOPE_SK;
use lore_aws::store::causal_lock_store::SHARDS;
use lore_aws::store::causal_lock_store::ScopeQuery;
use lore_aws::store::causal_lock_store::each_bounded;
use lore_aws::store::causal_lock_store::each_bounded_listed;
use lore_aws::store::causal_lock_store::every_shard;
use lore_base::types::Context;
use lore_base::types::Hash;
use lore_revision::lock::LockError;
use lore_revision::lock::causal::CausalLockStore;
use lore_revision::lock::causal::Chain;
use lore_revision::lock::causal::Clock;
use lore_revision::lock::causal::Conclusion;
use lore_revision::lock::causal::FileKey;
use lore_revision::lock::causal::HeldFilter;
use lore_revision::lock::causal::HeldLock;
use lore_revision::lock::causal::HeldRange;
use lore_revision::lock::causal::IN_FLIGHT;
use lore_revision::lock::causal::Kept;
use lore_revision::lock::causal::Latest;
use lore_revision::lock::causal::Lease;
use lore_revision::lock::causal::LockHolder;
use lore_revision::lock::causal::Move;
use lore_revision::lock::causal::REAP_BATCH;
use lore_revision::lock::causal::Reaped;
use lore_revision::lock::causal::Released;
use lore_revision::lock::causal::ReleasedLock;
use lore_revision::lock::causal::Reservation;
use lore_revision::lock::causal::ReservationFailure;
use lore_revision::lock::causal::Seed;
use lore_revision::lock::causal::TransactionId;
use lore_revision::lock::causal::metrics::CausalLockInstrumentProvider;
use lore_revision::lock::causal::metrics::CausalLockMetrics;
use lore_revision::lock::causal::suite::Batches;
use lore_revision::lore::BranchId;
use lore_revision::lore::RepositoryId;
use lore_telemetry::InstrumentProvider;
use opentelemetry::metrics::Meter;
use opentelemetry::metrics::MeterProvider;
use opentelemetry_sdk::metrics::InMemoryMetricExporter;
use opentelemetry_sdk::metrics::PeriodicReader;
use opentelemetry_sdk::metrics::SdkMeterProvider;
use opentelemetry_sdk::metrics::data::AggregatedMetrics;
use opentelemetry_sdk::metrics::data::MetricData;
use serde::de::DeserializeSeed;

const TABLE: &str = "causal-locks-test";
const NOW: u64 = 1_700_000_000_000;
const LEASE: Lease = Lease {
    reservation_ms: 30_000,
    lock_ms: 600_000,
};

fn store(dynamodb: MockDynamoDb) -> DynamoDbCausalLockStore {
    store_recording_into(
        dynamodb,
        CausalLockMetrics::new(&CausalLockInstrumentProvider),
    )
}

fn store_recording_into(
    dynamodb: MockDynamoDb,
    metrics: CausalLockMetrics,
) -> DynamoDbCausalLockStore {
    DynamoDbCausalLockStore::new(dynamodb.into(), TABLE, LEASE, Clock::manual(NOW), metrics)
}

/// An instrument provider whose instruments a test reads back.
struct Recorder {
    provider: SdkMeterProvider,
    exporter: InMemoryMetricExporter,
}

impl InstrumentProvider for Recorder {
    fn namespace(&self) -> &'static str {
        "test"
    }

    fn meter(&self) -> Meter {
        self.provider.meter("causal_lock_store_test")
    }
}

impl Recorder {
    fn new() -> Self {
        let exporter = InMemoryMetricExporter::default();
        let provider = SdkMeterProvider::builder()
            .with_reader(PeriodicReader::builder(exporter.clone()).build())
            .build();
        Self { provider, exporter }
    }

    /// How many `store.latency` samples were recorded for `operation` with `outcome`.
    fn latency_samples(&self, operation: &str, outcome: &str) -> u64 {
        self.provider.force_flush().expect("the metrics flush");
        let snapshots = self
            .exporter
            .get_finished_metrics()
            .expect("the metrics export");
        let has = |point: &opentelemetry_sdk::metrics::data::HistogramDataPoint<f64>,
                   key: &str,
                   value: &str| {
            point
                .attributes()
                .any(|attribute| attribute.key.as_str() == key && attribute.value.as_str() == value)
        };
        snapshots
            .last()
            .into_iter()
            .flat_map(|metrics| metrics.scope_metrics())
            .flat_map(|scope| scope.metrics())
            .filter(|metric| metric.name() == "test.store.latency")
            .filter_map(|metric| match metric.data() {
                AggregatedMetrics::F64(MetricData::Histogram(histogram)) => Some(histogram),
                _ => None,
            })
            .flat_map(|histogram| histogram.data_points())
            .filter(|point| has(point, "operation", operation) && has(point, "outcome", outcome))
            .map(|point| point.count())
            .sum()
    }
}

fn service_failure(code: DynamoErrorCode, payload: ErrorPayload) -> DynamoError {
    AwsError::Aws(AwsCallError::service(ServiceError {
        resent: false,
        status: http::StatusCode::BAD_REQUEST,
        code,
        message: None,
        request_id: None,
        payload,
    }))
}

/// A refused condition, returning `item` as it found it where given.
fn refused(item: Option<Item>) -> DynamoError {
    service_failure(
        DynamoErrorCode::ConditionalCheckFailedException,
        item.map_or(ErrorPayload::None, |item| {
            ErrorPayload::Item(RefusedItem::of(&item))
        }),
    )
}

fn attribute(item: &mut Item, name: &'static str, value: AttributeValue) {
    item.insert(ByteStr::from_static(name), value);
}

fn entry_item(key: Hash) -> Item {
    let mut item = Item::new();
    attribute(&mut item, "k", AttributeValue::blob(key.data()));
    item
}

fn with_chain(mut item: Item, latest: &Latest) -> Item {
    attribute(
        &mut item,
        "revision",
        AttributeValue::blob(latest.revision.data()),
    );
    attribute(
        &mut item,
        "content",
        AttributeValue::blob(latest.content.data()),
    );
    item
}

fn with_lock(mut item: Item, lock: &LockHolder) -> Item {
    attribute(
        &mut item,
        "holder",
        AttributeValue::blob(lock.branch.data()),
    );
    attribute(&mut item, "owner_id", AttributeValue::string(&*lock.owner));
    attribute(
        &mut item,
        "transaction",
        AttributeValue::blob(lock.transaction.as_bytes()),
    );
    attribute(&mut item, "confirmed", AttributeValue::Bool(lock.confirmed));
    attribute(
        &mut item,
        "expires_at",
        AttributeValue::number(lock.expires_at),
    );
    attribute(&mut item, "node_id", AttributeValue::number(lock.node_id));
    attribute(
        &mut item,
        "resolved_revision",
        AttributeValue::blob(lock.resolved_revision.data()),
    );
    if let Some(granted) = &lock.granted_content {
        attribute(
            &mut item,
            "granted_content",
            AttributeValue::blob(granted.data()),
        );
    }
    item
}

fn latest() -> Latest {
    Latest {
        revision: Hash::from([1; 32]),
        content: Hash::from([2; 32]),
        deleted: None,
        off_protocol: None,
        kept: Kept::No,
    }
}

fn lock(transaction: TransactionId, confirmed: bool) -> LockHolder {
    LockHolder {
        branch: BranchId::from([3; 16]),
        owner: "alice".into(),
        transaction,
        confirmed,
        expires_at: NOW + 1_000,
        observed_latest: None,
        granted_content: Some(Hash::from([4; 32])),
        node_id: 7,
        resolved_revision: Hash::from([5; 32]),
    }
}

fn keys(count: usize) -> Vec<Hash> {
    (0..count).map(|_| rand::random()).collect()
}

fn reservation(key: Hash) -> Reservation {
    Reservation {
        key,
        file: rand::random(),
        granted_content: Some(Hash::from([4; 32])),
        node_id: 7,
        resolved_revision: Hash::from([5; 32]),
    }
}

/// Whether `update` is conditional and hands back the item both when it applies and when its
/// condition refuses it.
fn returns_the_item_both_ways(update: &Update) -> bool {
    update.condition.is_some()
        && update.return_values == ReturnValue::AllOld
        && update.return_values_on_failure
}

async fn reserve(
    store: &DynamoDbCausalLockStore,
    transaction: TransactionId,
    key: Hash,
) -> Result<Chain, ReservationFailure> {
    store
        .reserve_one(
            transaction,
            BranchId::from([3; 16]),
            &"alice".into(),
            RepositoryId::default(),
            Context::default(),
            &reservation(key),
        )
        .await
}

/// One conditional update per key takes the lock and returns the chain the key held before it.
#[tokio::test]
async fn a_reservation_takes_the_key_and_reads_its_chain_in_one_conditional_update() {
    let key: Hash = rand::random();
    let mut dynamodb = MockDynamoDb::default();
    dynamodb
        .expect_update_item()
        .times(1)
        .withf(|_, _, update| returns_the_item_both_ways(update))
        .returning(move |_, _, _| {
            Ok(UpdateItemOutput {
                resent: false,
                attributes: Some(with_chain(entry_item(key), &latest())),
                request_id: None,
            })
        });

    let chain = reserve(&store(dynamodb), TransactionId::now(), key)
        .await
        .expect("the key is reserved");

    assert_eq!(chain, Chain::Latest(latest()));
}

/// A reservation that takes over an expired lock on a key with a chain decodes only the chain of
/// the item it hands back, which stays in the item's inline storage.
#[tokio::test]
async fn a_reservation_decodes_only_the_chain_of_the_item_it_replaces() {
    let key: Hash = rand::random();
    let expired = LockHolder {
        expires_at: NOW - 1,
        ..lock(TransactionId::now(), true)
    };
    let mut old = with_lock(with_chain(entry_item(key), &latest()), &expired);
    attribute(&mut old, SCOPE_PK, AttributeValue::blob([4; 17]));
    attribute(&mut old, SCOPE_SK, AttributeValue::blob([5; 16]));
    let mut body = BodyWriter::new();
    body.raw("{");
    body.key("Attributes");
    body.item(&old);
    body.raw("}");
    let body = body.split();
    let allocations = Arc::new(AtomicU64::new(u64::MAX));
    let counted = allocations.clone();
    let mut dynamodb = MockDynamoDb::default();
    dynamodb
        .expect_update_item()
        .times(1)
        .returning(move |_, _, update| {
            let mut output = None;
            let decoding = crate::aws::dynamodb::allocations_of(|| {
                output = Some(parse(body.clone(), |deserializer, arena| {
                    UpdateItemSeed {
                        arena,
                        keep: update.returned_attributes,
                    }
                    .deserialize(deserializer)
                }));
            });
            counted.store(decoding, Ordering::Relaxed);
            Ok(output
                .expect("the body was decoded")
                .expect("the body decodes"))
        });

    let chain = reserve(&store(dynamodb), TransactionId::now(), key)
        .await
        .expect("the key is reserved");

    assert_eq!(chain, Chain::Latest(latest()));
    assert_eq!(allocations.load(Ordering::Relaxed), 0);
}

/// A refused reservation reports the lock and the chain of the item its condition found.
#[tokio::test]
async fn a_refused_reservation_reports_the_holder_and_the_chain() {
    let key: Hash = rand::random();
    let holder = lock(TransactionId::now(), true);
    let found = with_lock(with_chain(entry_item(key), &latest()), &holder);
    let mut dynamodb = MockDynamoDb::default();
    dynamodb
        .expect_update_item()
        .times(1)
        .returning(move |_, _, _| Err(refused(Some(found.clone()))));

    let outcome = reserve(&store(dynamodb), TransactionId::now(), key).await;

    let Err(ReservationFailure::Conflict(conflict)) = outcome else {
        panic!("expected a conflict, found {outcome:?}");
    };
    assert_eq!(conflict.holder, holder);
    assert_eq!(conflict.chain, Chain::Latest(latest()));
}

/// A throttled reservation is waited out on the store's ladder, and once that is spent reports
/// `SlowDown`. Paused time, so the ladder isn't slept through.
#[tokio::test(start_paused = true)]
async fn a_throttled_reservation_is_slow_down() {
    let mut dynamodb = MockDynamoDb::default();
    dynamodb.expect_update_item().returning(|_, _, _| {
        Err(service_failure(
            DynamoErrorCode::ProvisionedThroughputExceededException,
            ErrorPayload::None,
        ))
    });

    let outcome = reserve(&store(dynamodb), TransactionId::now(), rand::random()).await;

    assert!(
        matches!(
            outcome,
            Err(ReservationFailure::Store(LockError::SlowDown(_)))
        ),
        "found {outcome:?}"
    );
}

/// A reservation the table sheds is sent again on the store's back-off ladder, and takes the key
/// once the table applies it. Paused time, so the ladder isn't slept through.
#[tokio::test(start_paused = true)]
async fn a_shed_reservation_is_retried_on_the_ladder_until_the_table_applies_it() {
    const SHED: usize = 2;
    let key: Hash = rand::random();
    let calls = Arc::new(AtomicUsize::new(0));
    let counted = calls.clone();
    let mut dynamodb = MockDynamoDb::default();
    dynamodb.expect_update_item().returning(move |_, _, _| {
        if counted.fetch_add(1, Ordering::Relaxed) < SHED {
            return Err(service_failure(
                DynamoErrorCode::ProvisionedThroughputExceededException,
                ErrorPayload::None,
            ));
        }
        Ok(UpdateItemOutput {
            resent: false,
            attributes: Some(with_chain(entry_item(key), &latest())),
            request_id: None,
        })
    });

    let chain = reserve(&store(dynamodb), TransactionId::now(), key)
        .await
        .expect("the key is reserved");

    assert_eq!(chain, Chain::Latest(latest()));
    assert_eq!(calls.load(Ordering::Relaxed), SHED + 1);
}

/// A reservation the table can't serve, by a 5xx answer, a failed connection or a spent budget, is
/// `Unavailable` once the ladder runs out; a refused request stays internal. Paused time, so the
/// ladder isn't slept through.
#[tokio::test(start_paused = true)]
async fn an_unreachable_table_makes_a_reservation_unavailable() {
    let failures: [fn() -> DynamoError; 3] = [
        || {
            AwsError::Aws(AwsCallError::service(ServiceError {
                resent: false,
                status: http::StatusCode::SERVICE_UNAVAILABLE,
                code: DynamoErrorCode::ServiceUnavailable,
                message: None,
                request_id: None,
                payload: ErrorPayload::None,
            }))
        },
        || {
            AwsError::Aws(AwsCallError::Transport(TransportError::Io(
                "connection reset".to_string(),
            )))
        },
        || AwsError::Aws(AwsCallError::Timeout),
    ];
    for failure in failures {
        let attempts = Arc::new(AtomicUsize::new(0));
        let counted = attempts.clone();
        let mut dynamodb = MockDynamoDb::default();
        dynamodb.expect_update_item().returning(move |_, _, _| {
            counted.fetch_add(1, Ordering::Relaxed);
            Err(failure())
        });

        let outcome = reserve(&store(dynamodb), TransactionId::now(), rand::random()).await;

        assert!(
            matches!(
                outcome,
                Err(ReservationFailure::Store(LockError::Unavailable(_)))
            ),
            "found {outcome:?}"
        );
        assert!(
            attempts.load(Ordering::Relaxed) > 1,
            "the ladder sends the reservation again"
        );
    }

    let mut dynamodb = MockDynamoDb::default();
    dynamodb.expect_update_item().times(1).returning(|_, _, _| {
        Err(service_failure(
            DynamoErrorCode::ValidationException,
            ErrorPayload::None,
        ))
    });
    let outcome = reserve(&store(dynamodb), TransactionId::now(), rand::random()).await;
    assert!(
        matches!(
            outcome,
            Err(ReservationFailure::Store(LockError::Internal(_)))
        ),
        "found {outcome:?}"
    );
}

/// The bytes `update` sets `placeholder` to, where it sets it to a binary value.
fn blob_value<'a>(update: &'a Update, placeholder: &str) -> Option<&'a [u8]> {
    update
        .values
        .iter()
        .find(|(name, _)| *name == placeholder)
        .and_then(|(_, value)| value.as_blob())
}

/// An index partition key as the layout names it: `id`'s bytes, then `shard`.
fn partition(id: &[u8; 16], shard: u8) -> Vec<u8> {
    [id.as_slice(), &[shard]].concat()
}

/// What a `scope` index partition key starts with, as the layout names it: the first 16 bytes of
/// the hash of the repository and the scope under `causal-scope-index`.
fn scope_prefix(repository: RepositoryId, scope: Context) -> [u8; 16] {
    let hash = lore_storage::hash::hash_function_args_slice(
        lore_revision::repository::SALT_LORE,
        "causal-scope-index",
        repository.data(),
        scope.data(),
    );
    let mut prefix = [0u8; 16];
    prefix.copy_from_slice(&hash.data()[..16]);
    prefix
}

/// A reservation writes the `held` keys and a pending mark the `scope` keys as the layout names
/// them: binary, the ids' bytes in order, the `held` sort key the scope, the branch and the file,
/// a `scope` partition key's prefix hashed from the repository and the scope, and a partition
/// key's shard, the entry key's last byte modulo 64, as one more byte.
#[tokio::test]
async fn the_index_keys_are_written_as_the_layout_names_them() {
    let repository = RepositoryId::from([0xab; 16]);
    let branch = BranchId::from([0xcd; 16]);
    let scope = Context::from([0xef; 16]);
    let file = Context::from([0x1a; 16]);
    let mut key = [0u8; 32];
    key[31] = 64 + 7;
    let key = Hash::from(key);
    let mut dynamodb = MockDynamoDb::default();
    let mut writes = mockall::Sequence::new();
    dynamodb
        .expect_update_item()
        .times(1)
        .in_sequence(&mut writes)
        .withf(|_, _, update| {
            blob_value(update, ":held_pk") == Some(&partition(&[0xab; 16], 7)[..])
                && blob_value(update, ":held_sk")
                    == Some(&[[0xef; 16], [0xcd; 16], [0x1a; 16]].concat()[..])
        })
        .returning(|_, _, _| Ok(UpdateItemOutput::default()));
    dynamodb
        .expect_update_item()
        .times(1)
        .in_sequence(&mut writes)
        .withf(move |_, _, update| {
            blob_value(update, ":scope_pk")
                == Some(&partition(&scope_prefix(repository, scope), 7)[..])
                && blob_value(update, ":scope_sk") == Some(&[0x1a; 16][..])
        })
        .returning(|_, _, _| Ok(UpdateItemOutput::default()));
    let store = store(dynamodb);

    let reserved = store
        .reserve_one(
            TransactionId::now(),
            branch,
            &"alice".into(),
            repository,
            scope,
            &Reservation {
                file,
                ..reservation(key)
            },
        )
        .await;
    assert!(reserved.is_ok(), "found {reserved:?}");
    store
        .mark_pending(repository, scope, &[FileKey { key, file }])
        .await
        .expect("marking succeeds");
}

/// A branch's listing queries each `held` shard with the scope's and the branch's bytes as the
/// sort key prefix, and takes each lock's file from the last third of its binary sort key.
#[tokio::test]
async fn a_branch_listing_reads_the_file_from_the_binary_sort_key() {
    let branch = BranchId::from([0x5b; 16]);

    let (listed, key, file) = list_branch_whose_item_names(branch, branch).await;

    assert_eq!(listed.len(), 1);
    assert_eq!((listed[0].key, listed[0].file), (key, file));
}

/// A branch's listing leaves out a lock the index listed under the branch whose item, read after,
/// names another branch in its sort key, as a lock moved since the index listed it does.
#[tokio::test]
async fn a_branch_listing_leaves_out_a_lock_moved_since_the_index_listed_it() {
    let (listed, _, _) =
        list_branch_whose_item_names(BranchId::from([0x5b; 16]), BranchId::from([0x6c; 16])).await;

    assert!(listed.is_empty(), "listed {listed:?}");
}

/// Lists `branch`'s locks where the index lists one key under it and the item read for that key
/// is held by `holder`, with `holder` in its sort key. The listed locks, the key and the file.
async fn list_branch_whose_item_names(
    branch: BranchId,
    holder: BranchId,
) -> (Vec<HeldLock>, Hash, Context) {
    let repository = RepositoryId::from([0xab; 16]);
    let scope = Context::from([0xef; 16]);
    let file = Context::from([0x1a; 16]);
    let held = LockHolder {
        branch: holder,
        ..lock(TransactionId::now(), true)
    };
    let mut key = [0u8; 32];
    key[31] = 3;
    let key = Hash::from(key);
    let mut row = entry_item(key);
    attribute(
        &mut row,
        HELD_PK,
        AttributeValue::blob(partition(repository.data(), 3)),
    );
    let mut read = with_lock(entry_item(key), &held);
    attribute(
        &mut read,
        HELD_SK,
        AttributeValue::blob([scope.data().as_slice(), holder.data(), file.data()].concat()),
    );
    let listed_shard = partition(repository.data(), 3);
    let prefix = [scope.data().as_slice(), branch.data()].concat();
    let mut dynamodb = MockDynamoDb::default();
    dynamodb
        .expect_query_page::<HeldQuery>()
        .times(64)
        .withf(move |_, query, _| query.prefix.as_deref() == Some(&prefix[..]))
        .returning(move |_, query, _| {
            Ok(if query.partition.as_slice() == listed_shard {
                QueryOutput {
                    items: Some(vec![row.clone()]),
                    ..QueryOutput::default()
                }
            } else {
                QueryOutput::default()
            })
        });
    dynamodb
        .expect_batch_get_item()
        .times(1)
        .returning(move |_, _, _, _| Ok(vec![read.clone()]));
    let listed = store(dynamodb)
        .held(
            repository,
            HeldFilter::of(HeldRange::Branch { scope, branch }),
        )
        .await
        .expect("listing starts")
        .try_collect()
        .await
        .expect("every shard is read");
    (listed, key, file)
}

/// The attributes a projection names, sorted, absent without a projection.
fn projected(projection: Option<&Projection>) -> Option<Vec<&'static str>> {
    let projection = projection?;
    let mut attributes: Vec<&str> = projection
        .expression
        .split(", ")
        .map(|name| {
            projection
                .names
                .iter()
                .find(|(placeholder, _)| *placeholder == name)
                .map_or(name, |(_, attribute)| *attribute)
        })
        .collect();
    attributes.sort_unstable();
    Some(attributes)
}

/// `latest` reads the key and the chain attributes of each item, and nothing of its lock.
#[tokio::test]
async fn latest_reads_only_the_key_and_the_chain() {
    let key: Hash = rand::random();
    let read = with_chain(entry_item(key), &latest());
    let mut dynamodb = MockDynamoDb::default();
    dynamodb
        .expect_batch_get_item()
        .times(1)
        .withf(|_, _, _, projection| {
            projected(*projection).is_some_and(|names| {
                names
                    == [
                        "content",
                        "deleted",
                        "k",
                        "kept",
                        "off_protocol",
                        "pending",
                        "revision",
                    ]
            })
        })
        .returning(move |_, _, _, _| Ok(vec![read.clone()]));

    let chains = store(dynamodb)
        .latest(RepositoryId::default(), &[key])
        .await
        .expect("reading the chains succeeds");

    assert_eq!(chains, [Chain::Latest(latest())]);
}

/// The `kept` attribute holds the entry's kept state: 1 reads as kept with the holder's edit at
/// `K_c`, 2 as renamed since that edit, and any other value, such as 3 or 4, fails the read.
#[tokio::test]
async fn latest_reads_the_mark_the_kept_attribute_holds() {
    let read = async |mark: u64| {
        let key: Hash = rand::random();
        let mut item = with_chain(entry_item(key), &latest());
        attribute(&mut item, "kept", AttributeValue::number(mark));
        let mut dynamodb = MockDynamoDb::default();
        dynamodb
            .expect_batch_get_item()
            .times(1)
            .returning(move |_, _, _, _| Ok(vec![item.clone()]));
        store(dynamodb)
            .latest(RepositoryId::default(), &[key])
            .await
    };
    for (mark, kept) in [(1, Kept::Yes), (2, Kept::RenamedSinceEdit)] {
        assert_eq!(
            read(mark).await.expect("reading the chain succeeds"),
            [Chain::Latest(Latest { kept, ..latest() })]
        );
    }
    assert!(read(3).await.is_err());
    assert!(read(4).await.is_err());
}

/// A key listed twice is read once, since `BatchGetItem` refuses a request that names a key
/// twice, and answered at each place it is listed.
#[tokio::test]
async fn a_key_listed_twice_is_read_once() {
    let key: Hash = rand::random();
    let held = lock(TransactionId::now(), true);
    let read = with_lock(entry_item(key), &held);
    let mut dynamodb = MockDynamoDb::default();
    dynamodb
        .expect_batch_get_item()
        .times(1)
        .withf(|_, keys, _, _| keys.len() == 1)
        .returning(move |_, _, _, _| Ok(vec![read.clone()]));

    let holders = store(dynamodb)
        .holders(&[key, key])
        .await
        .expect("reading the holders succeeds");

    assert_eq!(holders, [Some(held.clone()), Some(held)]);
}

/// A read of more keys than [`READ_WINDOW`] passes the facade's `batch_get_item` at most a window
/// of them at a time, which bounds how many `BatchGetItem` requests it starts at once.
#[tokio::test]
async fn a_read_past_one_window_reads_a_window_at_a_time() {
    let keys = keys(READ_WINDOW + 100);
    let mut dynamodb = MockDynamoDb::default();
    let mut reads = mockall::Sequence::new();
    for window in [READ_WINDOW, 100] {
        dynamodb
            .expect_batch_get_item()
            .times(1)
            .in_sequence(&mut reads)
            .withf(move |_, keys, _, _| keys.len() == window)
            .returning(|_, _, _, _| Ok(Vec::new()));
    }

    store(dynamodb)
        .holders(&keys)
        .await
        .expect("reading the holders succeeds");
}

/// A read converts each window's items before it reads the next window, so it holds no more than
/// one window of them: an item the first window can't convert ends the read there.
#[tokio::test]
async fn a_read_converts_each_window_before_reading_the_next() {
    let keys = keys(READ_WINDOW + 100);
    let mut dynamodb = MockDynamoDb::default();
    dynamodb
        .expect_batch_get_item()
        .times(1)
        .withf(|_, keys, _, _| keys.len() == READ_WINDOW)
        .returning(|_, _, _, _| Ok(vec![Item::new()]));

    let error = store(dynamodb)
        .holders(&keys)
        .await
        .expect_err("an item with no key fails its window");

    assert!(matches!(error, LockError::Internal(_)));
}

/// A key an index page lists twice is read once, since `BatchGetItem` refuses a request that
/// names a key twice, and listed once.
#[tokio::test]
async fn a_key_an_index_page_lists_twice_is_read_once() {
    let repository = RepositoryId::from([0xab; 16]);
    let mut key = [0u8; 32];
    key[31] = 3;
    let key = Hash::from(key);
    let mut row = entry_item(key);
    attribute(
        &mut row,
        HELD_PK,
        AttributeValue::blob(partition(repository.data(), 3)),
    );
    let held = lock(TransactionId::now(), true);
    let mut read = with_lock(entry_item(key), &held);
    attribute(
        &mut read,
        HELD_SK,
        AttributeValue::blob([&[0xef; 16], held.branch.data().as_slice(), &[0x1a; 16]].concat()),
    );
    let listed_shard = partition(repository.data(), 3);
    let mut dynamodb = MockDynamoDb::default();
    dynamodb
        .expect_query_page::<HeldQuery>()
        .returning(move |_, query, _| {
            Ok(if query.partition.as_slice() == listed_shard {
                QueryOutput {
                    items: Some(vec![row.clone(), row.clone()]),
                    ..QueryOutput::default()
                }
            } else {
                QueryOutput::default()
            })
        });
    dynamodb
        .expect_batch_get_item()
        .times(1)
        .withf(|_, keys, _, _| keys.len() == 1)
        .returning(move |_, _, _, _| Ok(vec![read.clone()]));

    let listed: Vec<HeldLock> = store(dynamodb)
        .held(repository, HeldFilter::of(HeldRange::Repository))
        .await
        .expect("listing starts")
        .try_collect()
        .await
        .expect("every shard is read");

    assert_eq!(listed.len(), 1);
}

/// Each call records one `store.latency` sample for its operation, failed only where the store
/// failed: a refused reservation is a conflict, which is an answer.
#[tokio::test]
async fn each_call_records_one_latency_sample_with_its_outcome() {
    let key: Hash = rand::random();
    let found = with_lock(entry_item(key), &lock(TransactionId::now(), true));
    let mut dynamodb = MockDynamoDb::default();
    let mut writes = mockall::Sequence::new();
    dynamodb
        .expect_update_item()
        .times(1)
        .in_sequence(&mut writes)
        .returning(|_, _, _| Ok(UpdateItemOutput::default()));
    dynamodb
        .expect_update_item()
        .times(1)
        .in_sequence(&mut writes)
        .returning(move |_, _, _| Err(refused(Some(found.clone()))));
    dynamodb
        .expect_update_item()
        .times(2)
        .in_sequence(&mut writes)
        .returning(|_, _, _| {
            Err(service_failure(
                DynamoErrorCode::ValidationException,
                ErrorPayload::None,
            ))
        });
    dynamodb
        .expect_describe_table()
        .times(1)
        .returning(|_| Ok(Some(TableDescription { item_count: 1 })));
    let recorder = Recorder::new();
    let store = store_recording_into(dynamodb, CausalLockMetrics::new(&recorder));
    let transaction = TransactionId::now();

    assert!(reserve(&store, transaction, key).await.is_ok());
    assert!(matches!(
        reserve(&store, transaction, key).await,
        Err(ReservationFailure::Conflict(_))
    ));
    assert!(matches!(
        reserve(&store, transaction, key).await,
        Err(ReservationFailure::Store(_))
    ));
    assert!(store.confirm(transaction, &[(key, None)]).await.is_err());
    assert!(store.count().await.is_ok());

    assert_eq!(recorder.latency_samples("reserve", "ok"), 2);
    assert_eq!(recorder.latency_samples("reserve", "error"), 1);
    assert_eq!(recorder.latency_samples("confirm", "error"), 1);
    assert_eq!(recorder.latency_samples("confirm", "ok"), 0);
    assert_eq!(recorder.latency_samples("count", "ok"), 1);
}

/// Confirm writes each key with its own conditional update, more keys than run at once included.
#[tokio::test]
async fn confirm_writes_each_key_with_its_own_conditional_update() {
    let entries: Vec<(Hash, Option<Hash>)> = keys(120).into_iter().map(|key| (key, None)).collect();
    let mut dynamodb = MockDynamoDb::default();
    dynamodb
        .expect_update_item()
        .times(entries.len())
        .withf(|_, _, update| update.condition.is_some() && update.return_values_on_failure)
        .returning(|_, _, _| Ok(UpdateItemOutput::default()));

    let not_confirmed = store(dynamodb)
        .confirm(TransactionId::now(), &entries)
        .await
        .expect("confirming succeeds");

    assert_eq!(not_confirmed, []);
}

/// A refused confirm still counts a key its transaction already holds confirmed and unexpired as
/// confirmed, and returns one another transaction holds.
#[tokio::test]
async fn a_refused_confirm_counts_a_key_its_transaction_confirmed() {
    let transaction = TransactionId::now();
    let [mine, theirs] = [rand::random::<Hash>(), rand::random()];
    let confirmed = with_lock(entry_item(mine), &lock(transaction, true));
    let other = with_lock(entry_item(theirs), &lock(TransactionId::now(), true));
    let mut dynamodb = MockDynamoDb::default();
    dynamodb
        .expect_update_item()
        .times(2)
        .returning(move |_, key, _| {
            let found = if key.get("k") == confirmed.get("k") {
                confirmed.clone()
            } else {
                other.clone()
            };
            Err(refused(Some(found)))
        });

    let not_confirmed = store(dynamodb)
        .confirm(transaction, &[(mine, None), (theirs, None)])
        .await
        .expect("confirming succeeds");

    assert_eq!(not_confirmed, [theirs]);
}

/// Cancel deletes each reservation that found no chain with one delete, conditional on the
/// reservation and on the item holding no chain and no pending mark, and makes no other write.
#[tokio::test]
async fn cancel_deletes_each_reservation_that_found_nothing_with_one_conditional_delete() {
    let cancelled: Vec<(Hash, bool)> = keys(40).into_iter().map(|key| (key, false)).collect();
    let mut dynamodb = MockDynamoDb::default();
    dynamodb
        .expect_delete_item_conditional()
        .times(cancelled.len())
        .withf(|_, _, guard, _| {
            guard
                .condition_expression
                .contains("#transaction = :transaction")
                && guard
                    .condition_expression
                    .contains("attribute_not_exists(revision)")
                && guard
                    .condition_expression
                    .contains("attribute_not_exists(pending)")
        })
        .returning(|_, _, _, _| Ok(DeleteItemOutput::default()));

    store(dynamodb)
        .cancel(TransactionId::now(), &cancelled)
        .await
        .expect("cancelling succeeds");
}

/// Cancel removes the lock of each reservation that found a chain or a pending mark with one
/// update conditional on the reservation, and makes no delete.
#[tokio::test]
async fn cancel_removes_the_lock_of_each_reservation_that_found_a_chain_with_one_update() {
    let cancelled: Vec<(Hash, bool)> = keys(40).into_iter().map(|key| (key, true)).collect();
    let mut dynamodb = MockDynamoDb::default();
    dynamodb
        .expect_update_item()
        .times(cancelled.len())
        .withf(|_, _, update| {
            update.expression.starts_with("REMOVE holder")
                && update.condition == Some("#transaction = :transaction AND confirmed = :false")
        })
        .returning(|_, key, _| {
            let key = key.clone();
            Ok(UpdateItemOutput {
                resent: false,
                attributes: Some(with_chain(key, &latest())),
                request_id: None,
            })
        });

    store(dynamodb)
        .cancel(TransactionId::now(), &cancelled)
        .await
        .expect("cancelling succeeds");
}

/// A cancel of a reservation that found a chain, cleared since, removes the lock and deletes the
/// item its removal left bare, with a delete conditional on its being bare.
#[tokio::test]
async fn cancel_deletes_the_item_its_removal_left_bare() {
    let key: Hash = rand::random();
    let mut writes = mockall::Sequence::new();
    let mut dynamodb = MockDynamoDb::default();
    dynamodb
        .expect_update_item()
        .times(1)
        .in_sequence(&mut writes)
        .returning(|_, key, _| {
            Ok(UpdateItemOutput {
                resent: false,
                attributes: Some(key.clone()),
                request_id: None,
            })
        });
    dynamodb
        .expect_delete_item_conditional()
        .times(1)
        .in_sequence(&mut writes)
        .withf(|_, _, guard, _| {
            guard
                .condition_expression
                .starts_with("attribute_not_exists(holder)")
        })
        .returning(|_, _, _, _| Ok(DeleteItemOutput::default()));

    store(dynamodb)
        .cancel(TransactionId::now(), &[(key, true)])
        .await
        .expect("cancelling succeeds");
}

/// A cancel of a reservation that found no chain, whose delete is refused because a chain was
/// written under its reservation since, removes only the lock with a second write; one refused by
/// another transaction's reservation writes nothing more.
#[tokio::test]
async fn cancel_on_a_chain_written_since_removes_only_the_lock_and_leaves_another_transactions() {
    let transaction = TransactionId::now();
    let [mine, theirs] = [rand::random::<Hash>(), rand::random()];
    let mine_found = with_lock(
        with_chain(entry_item(mine), &latest()),
        &lock(transaction, false),
    );
    let theirs_found = with_lock(entry_item(theirs), &lock(TransactionId::now(), false));
    let mut dynamodb = MockDynamoDb::default();
    let mine_key = entry_item(mine);
    dynamodb
        .expect_delete_item_conditional()
        .times(2)
        .returning(move |_, key, _, _| {
            Err(refused(Some(if *key == mine_key {
                mine_found.clone()
            } else {
                theirs_found.clone()
            })))
        });
    let mine_key = entry_item(mine);
    dynamodb
        .expect_update_item()
        .times(1)
        .withf(move |_, key, update| {
            *key == mine_key && update.expression.starts_with("REMOVE holder")
        })
        .returning(move |_, _, _| {
            Ok(UpdateItemOutput {
                resent: false,
                attributes: Some(with_chain(entry_item(mine), &latest())),
                request_id: None,
            })
        });

    store(dynamodb)
        .cancel(transaction, &[(mine, false), (theirs, false)])
        .await
        .expect("cancelling succeeds");
}

/// A release that removes the lock and finds the item left with neither half deletes the item,
/// and reports the lock as the removal handed it back.
#[tokio::test]
async fn a_release_that_leaves_an_item_bare_deletes_it() {
    let (store, key, holder, lock) = leaving_a_bare_item(Ok(DeleteItemOutput::default()));
    let mut released = Released::default();
    store
        .release(
            Some("alice"),
            &held_keys(holder, &[key], lock.file),
            &mut released,
        )
        .await
        .expect("releasing succeeds");
    assert_eq!(
        released,
        Released {
            refused: Vec::new(),
            released: vec![lock],
        }
    );
}

/// A release whose update removes the lock, and whose delete of the item the update left bare
/// fails, reports the lock released.
#[tokio::test]
async fn a_release_whose_bare_item_delete_fails_reports_the_lock_released() {
    let (store, key, holder, lock) = leaving_a_bare_item(Err(bare_delete_failure()));
    let mut released = Released::default();
    store
        .release(
            Some("alice"),
            &held_keys(holder, &[key], lock.file),
            &mut released,
        )
        .await
        .expect("releasing succeeds");
    assert_eq!(
        released,
        Released {
            refused: Vec::new(),
            released: vec![lock],
        }
    );
}

/// A force-release whose update removes the lock, and whose delete of the item the update left
/// bare fails, reports the lock released and fails.
#[tokio::test]
async fn a_force_release_whose_bare_item_delete_fails_reports_the_lock_and_fails() {
    let (store, key, _, lock) = leaving_a_bare_item(Err(bare_delete_failure()));
    let mut released = Vec::new();
    store
        .force_release(&file_keys(&[key], lock.file), None, &mut released)
        .await
        .expect_err("the failed delete fails the force-release");
    assert_eq!(released, [lock]);
}

/// A force-release of more keys than run at once, whose first key's delete of the item its release
/// left bare fails, reports that key's lock released, starts no write after the failure is seen,
/// and fails with it.
#[tokio::test]
async fn a_force_release_whose_cleanup_fails_starts_no_further_write() {
    let holder = lock(TransactionId::now(), true);
    let keys = keys(IN_FLIGHT * 3);
    let repository = RepositoryId::from([3; 16]);
    let file = Context::from([0x1a; 16]);
    let found = with_lock(with_chain(entry_item(Hash::default()), &latest()), &holder);
    let removed = released_item(
        entry_item(Hash::default()),
        &holder,
        repository,
        Context::from([0xef; 16]),
        file,
    );
    let started = Arc::new(AtomicUsize::new(0));
    let counted = started.clone();
    let cleanups = AtomicUsize::new(0);
    let mut dynamodb = MockDynamoDb::default();
    dynamodb
        .expect_delete_item_conditional()
        .returning(move |_, _, guard, _| {
            if guard
                .condition_expression
                .starts_with("attribute_not_exists(holder)")
            {
                if cleanups.fetch_add(1, Ordering::Relaxed) == 0 {
                    return Err(bare_delete_failure());
                }
                return Ok(DeleteItemOutput::default());
            }
            counted.fetch_add(1, Ordering::Relaxed);
            Err(refused(Some(found.clone())))
        });
    dynamodb.expect_update_item().returning(move |_, _, _| {
        Ok(UpdateItemOutput {
            resent: false,
            attributes: Some(removed.clone()),
            request_id: None,
        })
    });
    let mut released = Vec::new();
    store(dynamodb)
        .force_release(&file_keys(&keys, file), None, &mut released)
        .await
        .expect_err("the failed cleanup fails the force-release");
    let started = started.load(Ordering::Relaxed);
    assert!(started <= IN_FLIGHT + 1, "{started} writes started");
    assert_eq!(
        released,
        vec![released_lock(repository, &holder, file); started]
    );
}

/// A failure of the delete of an item a removal left bare that no retry clears.
fn bare_delete_failure() -> DynamoError {
    service_failure(DynamoErrorCode::ValidationException, ErrorPayload::None)
}

/// Each of `keys`, with `file` as the file it derives from.
fn file_keys(keys: &[Hash], file: Context) -> Vec<FileKey> {
    keys.iter().map(|key| FileKey { key: *key, file }).collect()
}

/// Each of `keys` with `file`, beside `holder`, as a release takes them.
fn held_keys(holder: BranchId, keys: &[Hash], file: Context) -> Vec<(BranchId, FileKey)> {
    keys.iter()
        .map(|key| (holder, FileKey { key: *key, file }))
        .collect()
}

/// A store over a key whose delete a chain refuses and whose update leaves the item bare, the
/// delete of the bare item answering `deleted`: the store, the key, the lock's holder branch, and
/// the lock the update releases.
fn leaving_a_bare_item(
    deleted: Result<DeleteItemOutput, DynamoError>,
) -> (DynamoDbCausalLockStore, Hash, BranchId, ReleasedLock) {
    let key: Hash = rand::random();
    let holder = lock(TransactionId::now(), true);
    let found = with_lock(with_chain(entry_item(key), &latest()), &holder);
    let repository = RepositoryId::from([3; 16]);
    let file = Context::from([0x1a; 16]);
    let removed = released_item(
        entry_item(key),
        &holder,
        repository,
        Context::from([0xef; 16]),
        file,
    );
    let mut dynamodb = MockDynamoDb::default();
    let mut deletes = mockall::Sequence::new();
    dynamodb
        .expect_delete_item_conditional()
        .times(1)
        .in_sequence(&mut deletes)
        .returning(move |_, _, _, _| Err(refused(Some(found.clone()))));
    dynamodb
        .expect_update_item()
        .times(1)
        .in_sequence(&mut deletes)
        .withf(|_, _, update| update.return_values == ReturnValue::AllOld)
        .returning(move |_, _, _| {
            Ok(UpdateItemOutput {
                resent: false,
                attributes: Some(removed.clone()),
                request_id: None,
            })
        });
    let mut deleted = Some(deleted);
    dynamodb
        .expect_delete_item_conditional()
        .times(1)
        .in_sequence(&mut deletes)
        .withf(|_, _, guard, _| {
            guard
                .condition_expression
                .starts_with("attribute_not_exists(holder)")
        })
        .returning(move |_, _, _, _| deleted.take().expect("the bare item is deleted once"));
    (
        store(dynamodb),
        key,
        holder.branch,
        released_lock(repository, &holder, file),
    )
}

/// How a conditional delete of [`answering_deletes`] answers.
#[derive(Clone, Copy)]
enum Answer {
    /// The delete applies, releasing the lock.
    Applied,
    /// A failure the write's back-off doesn't send again ([`bare_delete_failure`]).
    Failed,
    /// A credential failure with no earlier attempt sent, which a release reports as internal.
    Internal,
    /// A credential failure after an attempt that got no answer, which may have applied.
    Uncertain,
}

/// A store whose conditional delete numbered `call`, counted from 1, answers as `answer(call)`
/// says, handing back the item a release of `holder`'s lock finds where an applied delete asks for
/// it: the store, the count of deletes that applied, and the lock each releases. Each delete
/// answers at its first poll, so a batch receives the answers in the order it sends the deletes.
fn answering_deletes(
    answer: impl Fn(usize) -> Answer + Send + Sync + 'static,
    holder: &LockHolder,
) -> (DynamoDbCausalLockStore, Arc<AtomicUsize>, ReleasedLock) {
    let repository = RepositoryId::from([3; 16]);
    let file = Context::from([0x1a; 16]);
    let removed = released_item(
        entry_item(Hash::default()),
        holder,
        repository,
        Context::from([0xef; 16]),
        file,
    );
    let calls = AtomicUsize::new(0);
    let applied = Arc::new(AtomicUsize::new(0));
    let counted = applied.clone();
    let mut dynamodb = MockDynamoDb::default();
    dynamodb
        .expect_delete_item_conditional()
        .returning(move |_, _, _, returned| {
            match answer(calls.fetch_add(1, Ordering::Relaxed) + 1) {
                Answer::Applied => {
                    counted.fetch_add(1, Ordering::Relaxed);
                    Ok(DeleteItemOutput {
                        attributes: returned.is_some().then(|| removed.clone()),
                        ..Default::default()
                    })
                }
                Answer::Failed => Err(bare_delete_failure()),
                answer @ (Answer::Internal | Answer::Uncertain) => {
                    Err(AwsError::Aws(AwsCallError::Credentials {
                        detail: "no provider".to_owned(),
                        transient: false,
                        resent: matches!(answer, Answer::Uncertain),
                    }))
                }
            }
        });
    (
        store(dynamodb),
        applied,
        released_lock(repository, holder, file),
    )
}

/// [`answering_deletes`], where the delete numbered `failing` fails and every other applies.
fn failing_the_delete(
    failing: usize,
    holder: &LockHolder,
) -> (DynamoDbCausalLockStore, Arc<AtomicUsize>, ReleasedLock) {
    answering_deletes(
        move |call| {
            if call == failing {
                Answer::Failed
            } else {
                Answer::Applied
            }
        },
        holder,
    )
}

/// [`answering_deletes`], answering `answers` in turn, for a batch of as many keys.
fn answering_in_turn(
    answers: [Answer; 3],
    holder: &LockHolder,
) -> (DynamoDbCausalLockStore, Vec<Hash>, ReleasedLock) {
    let (store, _, lock) = answering_deletes(move |call| answers[call - 1], holder);
    (store, keys(answers.len()), lock)
}

/// A release whose batch fails first with an internal failure, then with a write that may have
/// applied, beside one that applies, fails as unavailable, so that the caller sends it again, and
/// reports the lock the applied write released.
#[tokio::test]
async fn a_release_whose_batch_meets_an_uncertain_write_after_a_failure_is_unavailable() {
    let holder = lock(TransactionId::now(), true);
    let (store, keys, lock) = answering_in_turn(
        [Answer::Internal, Answer::Uncertain, Answer::Applied],
        &holder,
    );
    let mut released = Released::default();
    let error = store
        .release(
            Some("alice"),
            &held_keys(holder.branch, &keys, lock.file),
            &mut released,
        )
        .await
        .expect_err("the failed writes fail the release");
    assert!(error.is_unavailable(), "{error:?}");
    assert_eq!(
        released,
        Released {
            refused: Vec::new(),
            released: vec![lock],
        }
    );
}

/// A force-release whose batch fails first with an internal failure, then with a write that may
/// have applied, beside one that applies, fails as unavailable and reports the lock the applied
/// write released.
#[tokio::test]
async fn a_force_release_whose_batch_meets_an_uncertain_write_after_a_failure_is_unavailable() {
    let holder = lock(TransactionId::now(), true);
    let (store, keys, lock) = answering_in_turn(
        [Answer::Internal, Answer::Uncertain, Answer::Applied],
        &holder,
    );
    let mut released = Vec::new();
    let error = store
        .force_release(&file_keys(&keys, lock.file), None, &mut released)
        .await
        .expect_err("the failed writes fail the force-release");
    assert!(error.is_unavailable(), "{error:?}");
    assert_eq!(released, vec![lock]);
}

/// A release whose batch fails with an internal failure after a write that may have applied stays
/// unavailable.
#[tokio::test]
async fn a_release_whose_batch_fails_after_an_uncertain_write_stays_unavailable() {
    let holder = lock(TransactionId::now(), true);
    let (store, keys, lock) = answering_in_turn(
        [Answer::Uncertain, Answer::Internal, Answer::Applied],
        &holder,
    );
    let mut released = Released::default();
    let error = store
        .release(
            Some("alice"),
            &held_keys(holder.branch, &keys, lock.file),
            &mut released,
        )
        .await
        .expect_err("the failed writes fail the release");
    assert!(error.is_unavailable(), "{error:?}");
    assert_eq!(released.released, vec![lock]);
}

/// A release whose write of a later key fails reports, beside the failure, each lock its earlier
/// writes released, and starts no write after the failure.
#[tokio::test]
async fn a_release_failing_on_a_later_key_reports_what_it_released_before() {
    let holder = lock(TransactionId::now(), true);
    let keys = keys(IN_FLIGHT * 3);
    let (store, applied, lock) = failing_the_delete(IN_FLIGHT + 3, &holder);
    let mut released = Released::default();
    store
        .release(
            Some("alice"),
            &held_keys(holder.branch, &keys, lock.file),
            &mut released,
        )
        .await
        .expect_err("the failed write fails the release");
    let applied = applied.load(Ordering::Relaxed);
    assert!(
        (IN_FLIGHT + 2..keys.len() - 1).contains(&applied),
        "{applied} deletes applied"
    );
    assert_eq!(
        released,
        Released {
            refused: Vec::new(),
            released: vec![lock; applied],
        }
    );
}

/// A force-release whose write of a later key fails reports, beside the failure, each lock its
/// earlier writes released, and starts no write after the failure.
#[tokio::test]
async fn a_force_release_failing_on_a_later_key_reports_what_it_released_before() {
    let holder = lock(TransactionId::now(), true);
    let keys = keys(IN_FLIGHT * 3);
    let (store, applied, lock) = failing_the_delete(IN_FLIGHT + 3, &holder);
    let mut released = Vec::new();
    store
        .force_release(&file_keys(&keys, lock.file), None, &mut released)
        .await
        .expect_err("the failed write fails the force-release");
    let applied = applied.load(Ordering::Relaxed);
    assert!(
        (IN_FLIGHT + 2..keys.len() - 1).contains(&applied),
        "{applied} deletes applied"
    );
    assert_eq!(released, vec![lock; applied]);
}

/// A force-release whose delete applies to an item a release left bare, as a release whose own
/// delete of it failed leaves it, deletes the item and reports no lock.
#[tokio::test]
async fn a_force_release_of_a_bare_item_deletes_it_and_reports_no_lock() {
    let key: Hash = rand::random();
    let bare = entry_item(key);
    let mut dynamodb = MockDynamoDb::default();
    dynamodb
        .expect_delete_item_conditional()
        .times(1)
        .returning(move |_, _, _, _| {
            Ok(DeleteItemOutput {
                attributes: Some(bare.clone()),
                ..Default::default()
            })
        });
    let mut released = Vec::new();
    store(dynamodb)
        .force_release(&file_keys(&[key], Context::default()), None, &mut released)
        .await
        .expect("force-releasing succeeds");
    assert_eq!(released, []);
}

/// A release refused for another holder writes nothing more, and returns the key.
#[tokio::test]
async fn a_release_refused_for_another_holder_writes_nothing_more() {
    let key: Hash = rand::random();
    let found = with_lock(
        with_chain(entry_item(key), &latest()),
        &lock(TransactionId::now(), true),
    );
    let mut dynamodb = MockDynamoDb::default();
    dynamodb
        .expect_delete_item_conditional()
        .times(1)
        .returning(move |_, _, _, _| Err(refused(Some(found.clone()))));

    let mut released = Released::default();
    store(dynamodb)
        .release(
            None,
            &held_keys(BranchId::from([9; 16]), &[key], Context::default()),
            &mut released,
        )
        .await
        .expect("releasing succeeds");
    assert_eq!(
        released,
        Released {
            refused: vec![key],
            released: Vec::new(),
        }
    );
}

/// `failure`, a service error, as the answer to a request the client sent again after an attempt
/// that got no answer.
fn resent(mut failure: DynamoError) -> DynamoError {
    if let AwsError::Aws(AwsCallError::Service(error)) = &mut failure {
        error.resent = true;
    }
    failure
}

/// A release whose delete may have applied in an attempt it doesn't see the answer to, one the
/// client sent again after it got no answer or one that failed as unavailable and that the store's
/// back-off sends again, fails as unavailable with the key neither released nor refused where its
/// last attempt finds no lock, and reports the lock where that attempt releases it. Paused time,
/// so the ladder isn't slept through.
#[tokio::test(start_paused = true)]
async fn a_release_that_may_have_applied_unseen_reports_only_a_lock_it_finds() {
    let holder = lock(TransactionId::now(), true);
    let repository = RepositoryId::from([3; 16]);
    let file = Context::from([0x1a; 16]);
    let removed = released_item(
        entry_item(Hash::default()),
        &holder,
        repository,
        Context::from([0xef; 16]),
        file,
    );
    let unavailable = || Err(AwsError::Aws(AwsCallError::Timeout));
    let cases: [(Vec<Result<DeleteItemOutput, DynamoError>>, bool); 3] = [
        (vec![Err(resent(refused(None)))], false),
        (vec![unavailable(), Err(refused(None))], false),
        (
            vec![
                unavailable(),
                Ok(DeleteItemOutput {
                    attributes: Some(removed),
                    ..Default::default()
                }),
            ],
            true,
        ),
    ];
    for (answers, releases) in cases {
        let attempts = answers.len();
        let mut answers = answers.into_iter();
        let mut dynamodb = MockDynamoDb::default();
        dynamodb
            .expect_delete_item_conditional()
            .times(attempts)
            .returning(move |_, _, _, _| answers.next().expect("each attempt is answered"));
        let mut released = Released::default();
        let outcome = store(dynamodb)
            .release(
                Some("alice"),
                &held_keys(holder.branch, &[rand::random()], file),
                &mut released,
            )
            .await;
        if releases {
            outcome.expect("the release that finds the lock succeeds");
            assert_eq!(
                released.released,
                [released_lock(repository, &holder, file)]
            );
        } else {
            assert!(
                outcome.as_ref().is_err_and(LockError::is_unavailable),
                "{outcome:?}"
            );
            assert_eq!(released, Released::default());
        }
        assert!(released.refused.is_empty());
    }
}

/// A release whose delete was sent again after an attempt that got no answer, and whose resend
/// then failed to refresh its credentials, may have applied: it fails as unavailable with the key
/// neither released nor refused. A credential failure with no earlier attempt sent stays the
/// failure it is.
#[tokio::test]
async fn a_release_whose_resend_cant_refresh_its_credentials_is_unavailable() {
    let holder = lock(TransactionId::now(), true);
    for resent in [true, false] {
        let mut dynamodb = MockDynamoDb::default();
        dynamodb
            .expect_delete_item_conditional()
            .times(1)
            .returning(move |_, _, _, _| {
                Err(AwsError::Aws(AwsCallError::Credentials {
                    detail: "no provider".to_owned(),
                    transient: false,
                    resent,
                }))
            });
        let mut released = Released::default();
        let outcome = store(dynamodb)
            .release(
                Some("alice"),
                &held_keys(holder.branch, &[rand::random()], Context::from([0x1a; 16])),
                &mut released,
            )
            .await;
        let error = outcome.expect_err("a release that can't sign fails");
        assert_eq!(error.is_unavailable(), resent, "resent {resent}: {error:?}");
        assert_eq!(error.is_internal(), !resent, "resent {resent}: {error:?}");
        assert_eq!(released, Released::default(), "resent {resent}");
    }
}

/// A release whose delete or removal may have applied in an attempt it doesn't see the answer to,
/// and whose later attempts are only throttled until the store's ladder runs out, fails as
/// unavailable with the key neither released nor refused; a release that was never unsure keeps
/// its throttling as `SlowDown`. Paused time, so the ladder isn't slept through.
#[tokio::test(start_paused = true)]
async fn a_release_that_may_have_applied_then_is_only_throttled_is_unavailable() {
    #[derive(Clone, Copy, Debug)]
    enum Unsure {
        Delete,
        DeleteBeforeRemoval,
        Removal,
        Never,
    }
    let throttled = || {
        service_failure(
            DynamoErrorCode::ProvisionedThroughputExceededException,
            ErrorPayload::None,
        )
    };
    let timeout = || AwsError::Aws(AwsCallError::Timeout);
    let holder = lock(TransactionId::now(), true);
    let key: Hash = rand::random();
    let found = with_lock(with_chain(entry_item(key), &latest()), &holder);
    for unsure in [
        Unsure::Delete,
        Unsure::DeleteBeforeRemoval,
        Unsure::Removal,
        Unsure::Never,
    ] {
        let found = found.clone();
        let deletes = AtomicUsize::new(0);
        let updates = AtomicUsize::new(0);
        let mut dynamodb = MockDynamoDb::default();
        dynamodb
            .expect_delete_item_conditional()
            .returning(move |_, _, _, _| {
                if deletes.fetch_add(1, Ordering::Relaxed) > 0 {
                    return Err(throttled());
                }
                match unsure {
                    Unsure::Delete => Err(timeout()),
                    Unsure::DeleteBeforeRemoval => Err(resent(refused(Some(found.clone())))),
                    Unsure::Removal => Err(refused(Some(found.clone()))),
                    Unsure::Never => Err(throttled()),
                }
            });
        dynamodb.expect_update_item().returning(move |_, _, _| {
            if matches!(unsure, Unsure::Removal) && updates.fetch_add(1, Ordering::Relaxed) == 0 {
                return Err(timeout());
            }
            Err(throttled())
        });
        let mut released = Released::default();
        let outcome = store(dynamodb)
            .release(
                Some("alice"),
                &held_keys(holder.branch, &[key], Context::from([0x1a; 16])),
                &mut released,
            )
            .await;
        if matches!(unsure, Unsure::Never) {
            assert!(
                matches!(outcome, Err(LockError::SlowDown(_))),
                "{unsure:?}: {outcome:?}"
            );
        } else {
            assert!(
                outcome.as_ref().is_err_and(LockError::is_unavailable),
                "{unsure:?}: {outcome:?}"
            );
        }
        assert_eq!(released, Released::default(), "{unsure:?}");
    }
}

/// A release whose write the table answered with a reply that can't be decoded may have applied:
/// the direct delete, and the removal of the lock from an item that keeps its chain, each fail as
/// unavailable with the key neither released nor refused.
#[tokio::test]
async fn a_release_whose_write_reply_cant_be_decoded_is_unavailable() {
    let undecodable = || {
        AwsError::Aws(AwsCallError::Transport(TransportError::Protocol(
            "a truncated reply".to_string(),
        )))
    };
    let holder = lock(TransactionId::now(), true);
    let key: Hash = rand::random();
    let found = with_lock(with_chain(entry_item(key), &latest()), &holder);
    for removes in [false, true] {
        let found = found.clone();
        let mut dynamodb = MockDynamoDb::default();
        dynamodb
            .expect_delete_item_conditional()
            .times(1)
            .returning(move |_, _, _, _| {
                if removes {
                    Err(refused(Some(found.clone())))
                } else {
                    Err(undecodable())
                }
            });
        dynamodb
            .expect_update_item()
            .times(usize::from(removes))
            .returning(move |_, _, _| Err(undecodable()));
        let mut released = Released::default();
        let outcome = store(dynamodb)
            .release(
                Some("alice"),
                &held_keys(holder.branch, &[key], Context::from([0x1a; 16])),
                &mut released,
            )
            .await;
        assert!(
            outcome.as_ref().is_err_and(LockError::is_unavailable),
            "removes {removes}: {outcome:?}"
        );
        assert_eq!(released, Released::default(), "removes {removes}");
    }
}

/// A release whose delete may have applied in an attempt it doesn't see the answer to, sent again
/// and refused on an item that carries a chain and a lock its guard accepts, then whose removal of
/// that lock is refused, fails as unavailable with the key neither released nor refused: the
/// delete may have released the caller's lock before another took the item, so the removal's
/// refusal says nothing of it.
#[tokio::test]
async fn a_release_resent_onto_a_chain_item_whose_removal_is_refused_stays_undecided() {
    let key: Hash = rand::random();
    let holder = lock(TransactionId::now(), true);
    let found = with_lock(with_chain(entry_item(key), &latest()), &holder);
    let mut dynamodb = MockDynamoDb::default();
    dynamodb
        .expect_delete_item_conditional()
        .times(1)
        .returning(move |_, _, _, _| Err(resent(refused(Some(found.clone())))));
    dynamodb
        .expect_update_item()
        .times(1)
        .returning(|_, _, _| Err(refused(None)));
    let mut released = Released::default();
    let outcome = store(dynamodb)
        .release(
            Some("alice"),
            &held_keys(holder.branch, &[key], Context::from([0x1a; 16])),
            &mut released,
        )
        .await;
    assert!(
        outcome.as_ref().is_err_and(LockError::is_unavailable),
        "{outcome:?}"
    );
    assert_eq!(released, Released::default());
}

/// A force-release whose delete may have applied in an attempt it doesn't see the answer to, sent
/// again and refused on an item that carries a chain and a lock, then whose removal of that lock is
/// refused, fails as unavailable with no lock reported.
#[tokio::test]
async fn a_force_release_resent_onto_a_chain_item_whose_removal_is_refused_stays_undecided() {
    let key: Hash = rand::random();
    let holder = lock(TransactionId::now(), true);
    let found = with_lock(with_chain(entry_item(key), &latest()), &holder);
    let mut dynamodb = MockDynamoDb::default();
    dynamodb
        .expect_delete_item_conditional()
        .times(1)
        .returning(move |_, _, _, _| Err(resent(refused(Some(found.clone())))));
    dynamodb
        .expect_update_item()
        .times(1)
        .returning(|_, _, _| Err(refused(None)));
    let mut released = Vec::new();
    let outcome = store(dynamodb)
        .force_release(
            &file_keys(&[key], Context::from([0x1a; 16])),
            None,
            &mut released,
        )
        .await;
    assert!(
        outcome.as_ref().is_err_and(LockError::is_unavailable),
        "{outcome:?}"
    );
    assert!(released.is_empty());
}

/// A force-release naming an owner, of a lock on an item that also carries a chain, removes the
/// lock with an update conditioned on that user after the delete conditioned on that user is
/// refused, and leaves a lock held for another user alone, with no write after that delete.
#[tokio::test]
async fn a_force_release_naming_an_owner_removes_only_that_user_s_lock_from_a_chain_item() {
    let key: Hash = rand::random();
    let holder = lock(TransactionId::now(), true);
    let found = with_lock(with_chain(entry_item(key), &latest()), &holder);
    let repository = RepositoryId::from([3; 16]);
    let file = Context::from([0x1a; 16]);
    let removed = with_chain(
        released_item(
            entry_item(key),
            &holder,
            repository,
            Context::from([0xef; 16]),
            file,
        ),
        &latest(),
    );
    for (owner, releases) in [("alice", true), ("bob", false)] {
        let found = found.clone();
        let removed = removed.clone();
        let mut dynamodb = MockDynamoDb::default();
        dynamodb
            .expect_delete_item_conditional()
            .times(1)
            .withf(|_, _, guard, _| guard.condition_expression.starts_with("owner_id = :owner"))
            .returning(move |_, _, _, _| Err(refused(Some(found.clone()))));
        dynamodb
            .expect_update_item()
            .times(usize::from(releases))
            .withf(|_, _, update| update.condition == Some("owner_id = :owner"))
            .returning(move |_, _, _| {
                Ok(UpdateItemOutput {
                    attributes: Some(removed.clone()),
                    ..Default::default()
                })
            });
        let mut released = Vec::new();
        store(dynamodb)
            .force_release(&file_keys(&[key], file), Some(owner), &mut released)
            .await
            .expect("force-releasing succeeds");
        let expected = match releases {
            true => vec![released_lock(repository, &holder, file)],
            false => Vec::new(),
        };
        assert_eq!(released, expected, "{owner}");
    }
}

/// A move writes each key with its own conditional update, and returns the keys whose update was
/// refused.
#[tokio::test]
async fn confirm_moves_writes_each_key_with_its_own_conditional_update() {
    let from_transaction = TransactionId::now();
    let moves: Vec<Move> = keys(50)
        .into_iter()
        .map(|key| Move {
            key,
            file: rand::random(),
            from: BranchId::from([3; 16]),
            from_transaction,
            granted_content: None,
            node_id: 2,
            resolved_revision: Hash::from([6; 32]),
        })
        .collect();
    let refusing = moves[0].key;
    let mut dynamodb = MockDynamoDb::default();
    dynamodb
        .expect_update_item()
        .times(moves.len())
        .withf(|_, _, update| update.condition.is_some())
        .returning(move |_, key, _| {
            if *key == entry_item(refusing) {
                Err(refused(None))
            } else {
                Ok(UpdateItemOutput::default())
            }
        });

    let not_moved = store(dynamodb)
        .confirm_moves(
            TransactionId::now(),
            Context::from([8; 16]),
            "alice",
            Context::from([9; 16]),
            &moves,
        )
        .await
        .expect("moving succeeds");

    assert_eq!(not_moved, [refusing]);
}

/// A table that doesn't exist has no count.
#[tokio::test]
async fn a_missing_table_has_no_count() {
    let mut dynamodb = MockDynamoDb::default();
    dynamodb
        .expect_describe_table()
        .times(1)
        .returning(|_| Ok(None));

    let error = store(dynamodb)
        .count()
        .await
        .expect_err("there is no table");

    assert!(matches!(error, LockError::Internal(_)));
}

/// A count read before the clock went back is read again: its age can't be told, so it is stale.
#[tokio::test]
async fn a_count_read_before_the_clock_went_back_is_read_again() {
    let mut dynamodb = MockDynamoDb::default();
    let mut reads = mockall::Sequence::new();
    for item_count in [5, 7] {
        dynamodb
            .expect_describe_table()
            .times(1)
            .in_sequence(&mut reads)
            .returning(move |_| Ok(Some(TableDescription { item_count })));
    }
    let clock = Clock::manual(NOW);
    let store = counting_store(dynamodb, &clock);

    assert_eq!(store.count().await.expect("the count is read"), 5);
    clock.rewind(1);
    assert_eq!(store.count().await.expect("the count is read again"), 7);
}

/// A failed read of the count leaves the count read before it, and when it was read, in place: it
/// is returned within its refresh window, and once past it every call reads the count again.
#[tokio::test]
async fn a_failed_count_leaves_the_last_count_in_place() {
    let mut dynamodb = MockDynamoDb::default();
    let mut reads = mockall::Sequence::new();
    dynamodb
        .expect_describe_table()
        .times(1)
        .in_sequence(&mut reads)
        .returning(|_| Ok(Some(TableDescription { item_count: 5 })));
    dynamodb
        .expect_describe_table()
        .times(1)
        .in_sequence(&mut reads)
        .returning(|_| {
            Err(service_failure(
                DynamoErrorCode::ValidationException,
                ErrorPayload::None,
            ))
        });
    dynamodb
        .expect_describe_table()
        .times(1)
        .in_sequence(&mut reads)
        .returning(|_| Ok(Some(TableDescription { item_count: 9 })));
    let clock = Clock::manual(NOW);
    let store = counting_store(dynamodb, &clock);

    assert_eq!(store.count().await.expect("the count is read"), 5);
    clock.advance(COUNT_REFRESH_MS);
    assert!(store.count().await.is_err());
    clock.rewind(1);
    assert_eq!(store.count().await.expect("the last count is answered"), 5);
    clock.advance(1);
    assert_eq!(store.count().await.expect("the count is read again"), 9);
}

/// A store over `dynamodb` that judges time by `clock`.
fn counting_store(dynamodb: MockDynamoDb, clock: &Clock) -> DynamoDbCausalLockStore {
    DynamoDbCausalLockStore::new(
        dynamodb.into(),
        TABLE,
        LEASE,
        clock.clone(),
        CausalLockMetrics::new(&CausalLockInstrumentProvider),
    )
}

/// Renewal writes each key with its own conditional update, and reports the new expiry only
/// where the condition held.
#[tokio::test]
async fn renew_writes_each_key_with_its_own_conditional_update() {
    let renewed = keys(40);
    let refusing = renewed[3];
    let mut dynamodb = MockDynamoDb::default();
    dynamodb
        .expect_update_item()
        .times(renewed.len())
        .withf(|_, _, update| update.condition.is_some())
        .returning(move |_, key, _| {
            if *key == entry_item(refusing) {
                Err(refused(None))
            } else {
                Ok(UpdateItemOutput::default())
            }
        });

    let expiries = store(dynamodb)
        .renew(BranchId::from([3; 16]), Some("alice"), &renewed)
        .await
        .expect("renewing succeeds");

    let expected: Vec<Option<u64>> = (0..renewed.len())
        .map(|index| (index != 3).then_some(NOW + LEASE.lock_ms))
        .collect();
    assert_eq!(expiries, expected);
}

fn conclusion(key: Hash, latest: Latest) -> Conclusion {
    Conclusion {
        key,
        file: rand::random(),
        transaction: TransactionId::from_bytes([1; 16]),
        latest,
    }
}

/// A conclusion writes each key with its own conditional update and returns the keys it refused;
/// a refusal that finds the entry written and the lock gone, as a conclusion resent after a lost
/// response finds it, concluded.
#[tokio::test]
async fn conclude_writes_each_key_and_counts_a_resent_conclusion_as_concluded() {
    let [concluded, resent, retaken] = [rand::random::<Hash>(), rand::random(), rand::random()];
    let written = with_chain(entry_item(resent), &latest());
    let taken = with_lock(
        with_chain(entry_item(retaken), &latest()),
        &lock(TransactionId::now(), true),
    );
    let mut dynamodb = MockDynamoDb::default();
    dynamodb
        .expect_update_item()
        .times(3)
        .withf(|_, _, update| update.condition.is_some() && update.return_values_on_failure)
        .returning(move |_, key, _| {
            if *key == entry_item(concluded) {
                Ok(UpdateItemOutput::default())
            } else if *key == entry_item(resent) {
                Err(refused(Some(written.clone())))
            } else {
                Err(refused(Some(taken.clone())))
            }
        });

    let refusals = store(dynamodb)
        .conclude(
            RepositoryId::default(),
            Context::from([2; 16]),
            BranchId::from([3; 16]),
            "alice",
            &[
                conclusion(concluded, latest()),
                conclusion(resent, latest()),
                conclusion(retaken, latest()),
            ],
        )
        .await
        .expect("concluding succeeds");

    assert_eq!(refusals, [retaken]);
}

/// A move whose refusal finds the lock already moved to its branch under its transaction, as a
/// move resent after a lost response finds it, counts as moved.
#[tokio::test]
async fn a_resent_move_counts_as_moved() {
    let transaction = TransactionId::now();
    let holder = BranchId::from([8; 16]);
    let key: Hash = rand::random();
    let moved_lock = LockHolder {
        branch: holder,
        ..lock(transaction, true)
    };
    let found = with_lock(entry_item(key), &moved_lock);
    let mut dynamodb = MockDynamoDb::default();
    dynamodb
        .expect_update_item()
        .times(1)
        .returning(move |_, _, _| Err(refused(Some(found.clone()))));

    let not_moved = store(dynamodb)
        .confirm_moves(
            transaction,
            holder,
            "alice",
            Context::from([9; 16]),
            &[Move {
                key,
                file: rand::random(),
                from: BranchId::from([3; 16]),
                from_transaction: TransactionId::now(),
                granted_content: None,
                node_id: 2,
                resolved_revision: Hash::from([6; 32]),
            }],
        )
        .await
        .expect("moving succeeds");

    assert_eq!(not_moved, []);
}

/// A forced release and a clear each delete every item with one conditional delete, and the
/// forced release reports each lock as its delete handed it back.
#[tokio::test]
async fn force_release_and_clear_delete_each_item_with_its_own_conditional_delete() {
    let released = keys(40);
    let holder = lock(TransactionId::now(), true);
    let repository = RepositoryId::from([3; 16]);
    let file = Context::from([0x1a; 16]);
    let removed = released_item(
        entry_item(Hash::default()),
        &holder,
        repository,
        Context::from([0xef; 16]),
        file,
    );
    let mut dynamodb = MockDynamoDb::default();
    dynamodb
        .expect_delete_item_conditional()
        .times(released.len() * 2)
        .returning(move |_, _, _, returned| {
            Ok(DeleteItemOutput {
                attributes: returned.is_some().then(|| removed.clone()),
                ..Default::default()
            })
        });
    let store = store(dynamodb);

    let mut reported = Vec::new();
    store
        .force_release(&file_keys(&released, file), None, &mut reported)
        .await
        .expect("force-releasing succeeds");
    assert_eq!(
        reported,
        vec![released_lock(repository, &holder, file); released.len()]
    );
    assert!(
        reported
            .iter()
            .all(|lock| Arc::ptr_eq(&lock.owner, &reported[0].owner)),
        "the locks of one owner share its name"
    );
    store
        .clear_latest(RepositoryId::default(), Context::from([2; 16]), &released)
        .await
        .expect("clearing succeeds");
}

/// Seeding and marking write each key with its own conditional update.
#[tokio::test]
async fn seeding_and_marking_write_each_key_with_its_own_conditional_update() {
    let written = keys(40);
    let mut dynamodb = MockDynamoDb::default();
    dynamodb
        .expect_update_item()
        .times(written.len() * 2)
        .withf(|_, _, update| update.condition.is_some())
        .returning(|_, _, _| Ok(UpdateItemOutput::default()));
    let store = store(dynamodb);
    let scope = Context::from([2; 16]);
    let seeds: Vec<Seed> = written
        .iter()
        .map(|key| Seed {
            key: *key,
            file: rand::random(),
            latest: latest(),
        })
        .collect();
    let marks: Vec<FileKey> = written
        .iter()
        .map(|key| FileKey {
            key: *key,
            file: rand::random(),
        })
        .collect();

    store
        .set_if_absent(RepositoryId::default(), scope, &seeds)
        .await
        .expect("seeding succeeds");
    store
        .mark_pending(RepositoryId::default(), scope, &marks)
        .await
        .expect("marking succeeds");
}

/// `item` as a release hands it back: carrying `lock` on `file` of `scope` in `repository`, with
/// its `held` keys.
fn released_item(
    item: Item,
    lock: &LockHolder,
    repository: RepositoryId,
    scope: Context,
    file: Context,
) -> Item {
    let mut item = with_lock(item, lock);
    attribute(
        &mut item,
        HELD_PK,
        AttributeValue::blob(partition(repository.data(), 0)),
    );
    attribute(
        &mut item,
        HELD_SK,
        AttributeValue::blob([scope.data().as_slice(), lock.branch.data(), file.data()].concat()),
    );
    item
}

/// What a release reports of `lock`, released in `repository` on `file`.
fn released_lock(repository: RepositoryId, lock: &LockHolder, file: Context) -> ReleasedLock {
    ReleasedLock {
        repository,
        branch: lock.branch,
        owner: lock.owner.clone(),
        transaction: lock.transaction,
        file,
        node_id: lock.node_id,
        confirmed: lock.confirmed,
        resolved_revision: lock.resolved_revision,
    }
}

/// A reap skips a repository whose listing fails, counting it as failed, and reaps the next one,
/// releasing each expired lock with its own conditional delete. The call is one `store.latency`
/// sample, failed since a repository failed.
#[tokio::test]
async fn a_reap_skips_a_repository_that_fails_and_reaps_the_next() {
    let failing = RepositoryId::from([1; 16]);
    let reaped = RepositoryId::from([2; 16]);
    let mut key = [9u8; 32];
    key[31] = 5;
    let key = Hash::from(key);
    let held_shard = partition(reaped.data(), 5);
    let expired = LockHolder {
        expires_at: NOW - 1,
        ..lock(TransactionId::now(), true)
    };
    let mut row = entry_item(key);
    attribute(&mut row, HELD_PK, AttributeValue::blob(&held_shard));
    let read = with_lock(entry_item(key), &expired);
    let file = Context::from([0x1a; 16]);
    let released = released_item(
        entry_item(key),
        &expired,
        reaped,
        Context::from([0xef; 16]),
        file,
    );
    let mut dynamodb = MockDynamoDb::default();
    let failing_prefix = *failing.data();
    dynamodb
        .expect_query_page::<HeldQuery>()
        .returning(move |_, query, _| {
            if query.partition.as_slice().starts_with(&failing_prefix) {
                Err(service_failure(
                    DynamoErrorCode::ValidationException,
                    ErrorPayload::None,
                ))
            } else if query.partition.as_slice() == held_shard {
                Ok(QueryOutput {
                    items: Some(vec![row.clone()]),
                    ..QueryOutput::default()
                })
            } else {
                Ok(QueryOutput::default())
            }
        });
    dynamodb
        .expect_batch_get_item()
        .times(1)
        .returning(move |_, _, _, _| Ok(vec![read.clone()]));
    dynamodb
        .expect_delete_item_conditional()
        .times(1)
        .withf(|_, _, _, returned| returned.is_some())
        .returning(move |_, _, _, _| {
            Ok(DeleteItemOutput {
                resent: false,
                attributes: Some(released.clone()),
                request_id: None,
            })
        });

    let recorder = Recorder::new();
    let metrics = CausalLockMetrics::new(&recorder);

    let outcome = store_recording_into(dynamodb, metrics)
        .reap(&[failing, reaped])
        .await;

    assert_eq!(
        outcome,
        Reaped {
            abandoned: 0,
            expired: 1,
            failed: 1,
            released: vec![released_lock(reaped, &expired, file)],
        }
    );
    assert_eq!(recorder.latency_samples("reap", "error"), 1);
    assert_eq!(recorder.latency_samples("reap", "ok"), 0);
}

/// A mock whose `held` index lists `rows` of `repository` on one shard, in two pages split at
/// `split`, and whose consistent read gives back each listed key as `with_lock` of `expired`.
fn reaping(
    repository: RepositoryId,
    keys: &[Hash],
    split: usize,
    expired: &LockHolder,
) -> MockDynamoDb {
    let shard = partition(repository.data(), 5);
    let rows: Vec<Item> = keys
        .iter()
        .map(|key| {
            let mut row = entry_item(*key);
            attribute(&mut row, HELD_PK, AttributeValue::blob(&shard));
            row
        })
        .collect();
    let cursor = rows[split - 1].clone();
    let mut dynamodb = MockDynamoDb::default();
    dynamodb
        .expect_query_page::<HeldQuery>()
        .returning(move |_, query, start| {
            if query.partition.as_slice() != shard {
                return Ok(QueryOutput::default());
            }
            Ok(match start {
                None => QueryOutput {
                    items: Some(rows[..split].to_vec()),
                    last_evaluated_key: Some(cursor.clone()),
                    ..QueryOutput::default()
                },
                Some(_) => QueryOutput {
                    items: Some(rows[split..].to_vec()),
                    ..QueryOutput::default()
                },
            })
        });
    let expired = expired.clone();
    dynamodb
        .expect_batch_get_item()
        .returning(move |_, keys, _, _| {
            Ok(keys
                .into_iter()
                .map(|key| with_lock(key, &expired))
                .collect())
        });
    dynamodb
}

/// A reap of more expired locks than one consistent read takes, listed across two pages,
/// releases and reports every one, each with its own conditional delete.
#[tokio::test]
async fn a_reap_releases_every_expired_lock_past_one_read_across_pages() {
    let repository = RepositoryId::from([2; 16]);
    let count = 3 * IN_FLIGHT + 50;
    let keys = keys(count);
    let expired = LockHolder {
        expires_at: NOW - 1,
        ..lock(TransactionId::now(), false)
    };
    let mut dynamodb = reaping(repository, &keys, count - 40, &expired);
    let file = Context::from([0x1a; 16]);
    let released = released_item(
        entry_item(keys[0]),
        &expired,
        repository,
        Context::from([0xef; 16]),
        file,
    );
    let deleted = Arc::new(AtomicUsize::new(0));
    let counted = Arc::clone(&deleted);
    dynamodb
        .expect_delete_item_conditional()
        .returning(move |_, _, _, _| {
            counted.fetch_add(1, Ordering::SeqCst);
            Ok(DeleteItemOutput {
                resent: false,
                attributes: Some(released.clone()),
                request_id: None,
            })
        });

    let reaped = store(dynamodb).reap(&[repository]).await;

    assert_eq!(deleted.load(Ordering::SeqCst), count);
    assert_eq!(
        (reaped.abandoned, reaped.expired, reaped.failed),
        (count as u64, 0, 0)
    );
    assert_eq!(reaped.released.len(), count);
}

/// A reap of more expired locks than one batch holds hands the locks released to its sink a
/// batch of at most [`REAP_BATCH`] at a time, and where a release of a later batch fails, still
/// hands over what that batch released before the failure, and keeps none of them.
#[tokio::test]
async fn a_reap_hands_its_released_locks_over_a_batch_at_a_time() {
    let repository = RepositoryId::from([2; 16]);
    let count = 2 * REAP_BATCH + 100;
    let failing = 2 * REAP_BATCH + 10;
    let keys = keys(count);
    let expired = LockHolder {
        expires_at: NOW - 1,
        ..lock(TransactionId::now(), true)
    };
    let mut dynamodb = reaping(repository, &keys, 300, &expired);
    let released = released_item(
        entry_item(keys[0]),
        &expired,
        repository,
        Context::from([0xef; 16]),
        Context::from([0x1a; 16]),
    );
    let deletes = AtomicUsize::new(0);
    dynamodb
        .expect_delete_item_conditional()
        .returning(move |_, _, _, _| {
            if deletes.fetch_add(1, Ordering::SeqCst) + 1 == failing {
                return Err(service_failure(
                    DynamoErrorCode::ValidationException,
                    ErrorPayload::None,
                ));
            }
            Ok(DeleteItemOutput {
                resent: false,
                attributes: Some(released.clone()),
                request_id: None,
            })
        });
    let mut reaped = Reaped::default();
    let mut batches = Batches::default();

    store(dynamodb)
        .reap_into(&[repository], &mut reaped, &mut batches)
        .await;

    assert_eq!(&batches.0[..2], [REAP_BATCH, REAP_BATCH]);
    assert_eq!(batches.0.len(), 3, "{:?}", batches.0);
    assert!(batches.0[2] >= failing - 2 * REAP_BATCH - 1);
    assert_eq!(reaped.expired, batches.0.iter().sum::<usize>() as u64);
    assert_eq!(reaped.failed, 1);
    assert!(reaped.released.is_empty());
}

/// A reap starts at most [`IN_FLIGHT`] releases before one finishes, and none after a release
/// fails: it waits for those in flight and counts the repository as failed.
#[tokio::test]
async fn a_reap_starts_no_release_after_one_fails() {
    let repository = RepositoryId::from([2; 16]);
    let count = 3 * IN_FLIGHT + 50;
    let keys = keys(count);
    let expired = LockHolder {
        expires_at: NOW - 1,
        ..lock(TransactionId::now(), true)
    };
    let mut dynamodb = reaping(repository, &keys, count - 40, &expired);
    let deleted = Arc::new(AtomicUsize::new(0));
    let counted = Arc::clone(&deleted);
    dynamodb
        .expect_delete_item_conditional()
        .returning(move |_, _, _, _| {
            counted.fetch_add(1, Ordering::SeqCst);
            Err(service_failure(
                DynamoErrorCode::ValidationException,
                ErrorPayload::None,
            ))
        });

    let reaped = store(dynamodb).reap(&[repository]).await;

    assert_eq!(deleted.load(Ordering::SeqCst), IN_FLIGHT);
    assert_eq!(
        reaped,
        Reaped {
            failed: 1,
            ..Reaped::default()
        }
    );
}

/// A reap whose delete applies but hands back no item, which no item the reaper's condition holds
/// for answers, reports no lock and counts the repository failed.
#[tokio::test]
async fn a_reap_whose_release_hands_back_no_item_fails_the_repository() {
    let repository = RepositoryId::from([2; 16]);
    let mut key = [9u8; 32];
    key[31] = 5;
    let key = Hash::from(key);
    let held_shard = partition(repository.data(), 5);
    let expired = LockHolder {
        expires_at: NOW - 1,
        ..lock(TransactionId::now(), true)
    };
    let mut row = entry_item(key);
    attribute(&mut row, HELD_PK, AttributeValue::blob(&held_shard));
    let read = with_lock(entry_item(key), &expired);
    let mut dynamodb = MockDynamoDb::default();
    dynamodb
        .expect_query_page::<HeldQuery>()
        .returning(move |_, query, _| {
            Ok(if query.partition.as_slice() == held_shard {
                QueryOutput {
                    items: Some(vec![row.clone()]),
                    ..QueryOutput::default()
                }
            } else {
                QueryOutput::default()
            })
        });
    dynamodb
        .expect_batch_get_item()
        .times(1)
        .returning(move |_, _, _, _| Ok(vec![read.clone()]));
    dynamodb
        .expect_delete_item_conditional()
        .times(1)
        .returning(|_, _, _, _| Ok(DeleteItemOutput::default()));

    assert_eq!(
        store(dynamodb).reap(&[repository]).await,
        Reaped {
            abandoned: 0,
            expired: 0,
            failed: 1,
            released: Vec::new(),
        }
    );
}

/// The reaper reads only the key, the expiry and the transaction of each lock the `held` index
/// lists, and reaps an expired lock from those alone, reporting it from the item its delete hands
/// back as it was.
#[tokio::test]
async fn the_reaper_reads_three_attributes_of_each_listed_lock() {
    let repository = RepositoryId::from([2; 16]);
    let mut key = [9u8; 32];
    key[31] = 5;
    let key = Hash::from(key);
    let held_shard = partition(repository.data(), 5);
    let mut row = entry_item(key);
    attribute(&mut row, HELD_PK, AttributeValue::blob(&held_shard));
    let abandoned = LockHolder {
        expires_at: NOW - 1,
        ..lock(TransactionId::now(), false)
    };
    let mut read = entry_item(key);
    attribute(&mut read, "expires_at", AttributeValue::number(NOW - 1));
    attribute(
        &mut read,
        "transaction",
        AttributeValue::blob(abandoned.transaction.as_bytes()),
    );
    let file = Context::from([0x1a; 16]);
    let released = released_item(
        entry_item(key),
        &abandoned,
        repository,
        Context::from([0xef; 16]),
        file,
    );
    let mut dynamodb = MockDynamoDb::default();
    dynamodb
        .expect_query_page::<HeldQuery>()
        .returning(move |_, query, _| {
            Ok(QueryOutput {
                items: (query.partition.as_slice() == held_shard).then(|| vec![row.clone()]),
                ..QueryOutput::default()
            })
        });
    dynamodb
        .expect_batch_get_item()
        .times(1)
        .withf(|_, _, _, projection| {
            projected(*projection).is_some_and(|names| names == ["expires_at", "k", "transaction"])
        })
        .returning(move |_, _, _, _| Ok(vec![read.clone()]));
    dynamodb
        .expect_delete_item_conditional()
        .times(1)
        .returning(move |_, _, _, _| {
            Ok(DeleteItemOutput {
                resent: false,
                attributes: Some(released.clone()),
                request_id: None,
            })
        });

    let reaped = store(dynamodb).reap(&[repository]).await;

    assert_eq!(
        reaped,
        Reaped {
            abandoned: 1,
            expired: 0,
            failed: 0,
            released: vec![released_lock(repository, &abandoned, file)],
        }
    );
}

/// A reap of expired locks of one owner, listed on two pages, reports them sharing the owner's
/// name.
#[tokio::test]
async fn a_reap_reports_the_locks_of_one_owner_sharing_its_name() {
    let repository = RepositoryId::from([2; 16]);
    let abandoned = LockHolder {
        expires_at: NOW - 1,
        ..lock(TransactionId::now(), false)
    };
    let released = released_item(
        entry_item(Hash::default()),
        &abandoned,
        repository,
        Context::from([0xef; 16]),
        Context::from([0x1a; 16]),
    );
    let mut dynamodb = reaping(repository, &keys(2), 1, &abandoned);
    dynamodb
        .expect_delete_item_conditional()
        .times(2)
        .returning(move |_, _, _, _| {
            Ok(DeleteItemOutput {
                resent: false,
                attributes: Some(released.clone()),
                request_id: None,
            })
        });

    let reaped = store(dynamodb).reap(&[repository]).await;

    assert_eq!(reaped.released.len(), 2, "{reaped:?}");
    assert!(Arc::ptr_eq(
        &reaped.released[0].owner,
        &reaped.released[1].owner
    ));
}

/// A reap of an expired lock on an item with a chain, whose delete the chain refuses, removes the
/// lock with an update that hands back the item as it was, reports the lock from it, and deletes
/// nothing more.
#[tokio::test]
async fn a_reap_that_keeps_a_chain_reports_the_lock_its_removal_handed_back() {
    let mut reap = reap_refused_by_a_chain();
    let found = reap.refusal.clone();
    reap.expect_lock_removal(found);

    reap.assert_reports_the_lock(0).await;
}

/// A reap whose delete a chain refuses, and whose update finds the chain cleared since, deletes the
/// item the update left bare, with a delete conditional on its being bare, and reports the lock.
#[tokio::test]
async fn a_reap_whose_removal_finds_the_chain_cleared_deletes_the_bare_item() {
    let mut reap = reap_refused_by_a_chain();
    let found = reap.released.clone();
    reap.expect_lock_removal(found);
    reap.dynamodb
        .expect_delete_item_conditional()
        .times(1)
        .in_sequence(&mut reap.writes)
        .withf(|_, _, guard, _| {
            guard
                .condition_expression
                .starts_with("attribute_not_exists(holder)")
        })
        .returning(|_, _, _, _| Ok(DeleteItemOutput::default()));

    reap.assert_reports_the_lock(0).await;
}

/// A reap whose update releases the lock, and whose delete of the item the update left bare
/// fails, reports the lock the update released and counts the repository as failed.
#[tokio::test]
async fn a_reap_whose_bare_item_delete_fails_reports_the_lock_and_the_failure() {
    let mut reap = reap_refused_by_a_chain();
    let found = reap.released.clone();
    reap.expect_lock_removal(found);
    reap.dynamodb
        .expect_delete_item_conditional()
        .times(1)
        .in_sequence(&mut reap.writes)
        .withf(|_, _, guard, _| {
            guard
                .condition_expression
                .starts_with("attribute_not_exists(holder)")
        })
        .returning(|_, _, _, _| {
            Err(service_failure(
                DynamoErrorCode::ValidationException,
                ErrorPayload::None,
            ))
        });

    reap.assert_reports_the_lock(1).await;
}

/// A reap of an expired lock whose delete a chain refuses, with the listing, the read and the
/// refused delete expected, and the later writes left to each test, in `writes`' order.
struct RefusedReap {
    dynamodb: MockDynamoDb,
    writes: mockall::Sequence,
    repository: RepositoryId,
    expired: LockHolder,
    file: Context,
    /// The item as the reaper's writes find it once the chain is gone.
    released: Item,
    /// The item as the refused delete finds it, with its chain.
    refusal: Item,
}

fn reap_refused_by_a_chain() -> RefusedReap {
    let repository = RepositoryId::from([2; 16]);
    let mut key = [9u8; 32];
    key[31] = 5;
    let key = Hash::from(key);
    let held_shard = partition(repository.data(), 5);
    let mut row = entry_item(key);
    attribute(&mut row, HELD_PK, AttributeValue::blob(&held_shard));
    let expired = LockHolder {
        expires_at: NOW - 1,
        ..lock(TransactionId::now(), true)
    };
    let file = Context::from([0x1a; 16]);
    let released = released_item(
        entry_item(key),
        &expired,
        repository,
        Context::from([0xef; 16]),
        file,
    );
    let refusal = with_chain(released.clone(), &latest());
    let read = with_lock(entry_item(key), &expired);
    let mut writes = mockall::Sequence::new();
    let mut dynamodb = MockDynamoDb::default();
    dynamodb
        .expect_query_page::<HeldQuery>()
        .returning(move |_, query, _| {
            Ok(QueryOutput {
                items: (query.partition.as_slice() == held_shard).then(|| vec![row.clone()]),
                ..QueryOutput::default()
            })
        });
    dynamodb
        .expect_batch_get_item()
        .times(1)
        .returning(move |_, _, _, _| Ok(vec![read.clone()]));
    let refused_item = refusal.clone();
    dynamodb
        .expect_delete_item_conditional()
        .times(1)
        .in_sequence(&mut writes)
        .returning(move |_, _, _, _| Err(refused(Some(refused_item.clone()))));
    RefusedReap {
        dynamodb,
        writes,
        repository,
        expired,
        file,
        released,
        refusal,
    }
}

impl RefusedReap {
    /// Expects the update that removes the lock, handing back `found` as the item was.
    fn expect_lock_removal(&mut self, found: Item) {
        self.dynamodb
            .expect_update_item()
            .times(1)
            .in_sequence(&mut self.writes)
            .withf(|_, _, update| {
                update.expression.starts_with("REMOVE holder")
                    && update.return_values == ReturnValue::AllOld
            })
            .returning(move |_, _, _| {
                Ok(UpdateItemOutput {
                    resent: false,
                    attributes: Some(found.clone()),
                    request_id: None,
                })
            });
    }

    /// Reaps the repository and checks that it reports the expired lock released, and `failed`
    /// repositories failed.
    async fn assert_reports_the_lock(self, failed: u64) {
        let reaped = store(self.dynamodb).reap(&[self.repository]).await;

        assert_eq!(
            reaped,
            Reaped {
                abandoned: 0,
                expired: 1,
                failed,
                released: vec![released_lock(self.repository, &self.expired, self.file)],
            }
        );
    }
}

/// A cancel of a reservation that found no chain, whose removal is refused on a bare item, as a
/// removal resent after a lost response finds it, deletes the item.
#[tokio::test]
async fn a_removal_refused_on_a_bare_item_deletes_it() {
    let transaction = TransactionId::now();
    let key: Hash = rand::random();
    let found = with_lock(
        with_chain(entry_item(key), &latest()),
        &lock(transaction, false),
    );
    let mut dynamodb = MockDynamoDb::default();
    let mut writes = mockall::Sequence::new();
    dynamodb
        .expect_delete_item_conditional()
        .times(1)
        .in_sequence(&mut writes)
        .returning(move |_, _, _, _| Err(refused(Some(found.clone()))));
    dynamodb
        .expect_update_item()
        .times(1)
        .in_sequence(&mut writes)
        .returning(move |_, _, _| Err(refused(Some(entry_item(key)))));
    dynamodb
        .expect_delete_item_conditional()
        .times(1)
        .in_sequence(&mut writes)
        .returning(|_, _, _, _| Ok(DeleteItemOutput::default()));

    store(dynamodb)
        .cancel(transaction, &[(key, false)])
        .await
        .expect("cancelling succeeds");
}

fn marker(extensions: &[&str]) -> Item {
    let mut item = entry_item(rand::random());
    attribute(
        &mut item,
        "pending_extensions",
        AttributeValue::L(extensions.iter().map(AttributeValue::string).collect()),
    );
    item
}

fn listed(value: &AttributeValue) -> Vec<String> {
    let AttributeValue::L(list) = value else {
        panic!("the extensions are a list");
    };
    list.iter()
        .map(|extension| extension.as_str().expect("text").to_owned())
        .collect()
}

/// An edit of the pending extensions refused by a concurrent change is made again from the list
/// the refusal returned, so the change is kept.
#[tokio::test]
async fn an_extensions_edit_refused_by_a_concurrent_change_keeps_it() {
    let mut dynamodb = MockDynamoDb::default();
    dynamodb.expect_get_item().times(1).returning(|_, _, _| {
        Ok(GetItemOutput {
            item: Some(marker(&[])),
            request_id: None,
        })
    });
    let mut writes = mockall::Sequence::new();
    dynamodb
        .expect_update_item()
        .times(1)
        .in_sequence(&mut writes)
        .returning(|_, _, _| Err(refused(Some(marker(&["umap"])))));
    dynamodb
        .expect_update_item()
        .times(1)
        .in_sequence(&mut writes)
        .withf(|_, _, update| {
            let value = |name| {
                &update
                    .values
                    .iter()
                    .find(|(key, _)| *key == name)
                    .expect(name)
                    .1
            };
            listed(value(":extensions")) == ["umap", "uasset"]
                && listed(value(":previous")) == ["umap"]
        })
        .returning(|_, _, _| Ok(UpdateItemOutput::default()));

    store(dynamodb)
        .set_pending_extensions(RepositoryId::default(), &["uasset".to_string()], &[])
        .await
        .expect("editing succeeds");
}

/// An edit of the pending extensions refused on every attempt fails rather than retry forever.
#[tokio::test]
async fn an_extensions_edit_refused_on_every_attempt_fails() {
    let mut dynamodb = MockDynamoDb::default();
    dynamodb.expect_get_item().times(1).returning(|_, _, _| {
        Ok(GetItemOutput {
            item: Some(marker(&[])),
            request_id: None,
        })
    });
    dynamodb
        .expect_update_item()
        .times(16)
        .returning(|_, _, _| Err(refused(Some(marker(&[])))));

    let error = store(dynamodb)
        .set_pending_extensions(RepositoryId::default(), &["uasset".to_string()], &[])
        .await
        .expect_err("the list kept changing");

    assert!(matches!(error, LockError::Internal(_)));
}

/// The writes of a multi-key operation run at most `IN_FLIGHT` at once.
#[tokio::test]
async fn each_bounded_runs_at_most_in_flight_writes_at_once() {
    let running = std::cell::Cell::new(0usize);
    let most = std::cell::Cell::new(0usize);
    let mut finished = 0;

    each_bounded(
        0..IN_FLIGHT * 3,
        |_| async {
            running.set(running.get() + 1);
            most.set(most.get().max(running.get()));
            for _ in 0..3 {
                tokio::task::yield_now().await;
            }
            running.set(running.get() - 1);
            Ok(())
        },
        |()| finished += 1,
    )
    .await
    .expect("every write succeeds");

    assert_eq!(most.get(), IN_FLIGHT);
    assert_eq!(finished, IN_FLIGHT * 3);
}

/// `every_shard` runs [`IN_FLIGHT`] of the [`SHARDS`] shards at once, no more, and lists each shard
/// once.
#[tokio::test]
async fn every_shard_polls_at_most_in_flight_shards_at_once() {
    let running = Arc::new(AtomicUsize::new(0));
    let most = Arc::new(AtomicUsize::new(0));

    let mut listed: Vec<u8> = every_shard(|shard| {
        let running = Arc::clone(&running);
        let most = Arc::clone(&most);
        stream::once(async move {
            let now = running.fetch_add(1, Ordering::SeqCst) + 1;
            most.fetch_max(now, Ordering::SeqCst);
            for _ in 0..3 {
                tokio::task::yield_now().await;
            }
            running.fetch_sub(1, Ordering::SeqCst);
            shard
        })
    })
    .collect()
    .await;

    listed.sort_unstable();
    assert_eq!(most.load(Ordering::SeqCst), IN_FLIGHT);
    assert_eq!(listed, (0..SHARDS).collect::<Vec<_>>());
}

/// After a write fails, no more start, the writes in flight finish, and the failure is returned.
#[tokio::test]
async fn each_bounded_starts_no_write_after_a_failure() {
    let started = std::cell::Cell::new(0usize);
    let mut finished = 0;

    let outcome = each_bounded(
        0..IN_FLIGHT * 3,
        |index| {
            started.set(started.get() + 1);
            async move {
                if index == 5 {
                    return Err(LockError::internal("the write failed"));
                }
                for _ in 0..3 {
                    tokio::task::yield_now().await;
                }
                Ok(())
            }
        },
        |()| finished += 1,
    )
    .await;

    assert!(matches!(outcome, Err(LockError::Internal(_))));
    assert_eq!(started.get(), IN_FLIGHT);
    assert_eq!(finished, IN_FLIGHT - 1);
}

/// After the listing fails, no more items are taken and no more writes start, the writes in flight
/// finish, and the listing's failure is returned.
#[tokio::test]
async fn each_bounded_listed_takes_no_item_after_the_listing_fails() {
    const FAILS_AT: usize = 5;
    let taken = std::cell::Cell::new(0usize);
    let started = std::cell::Cell::new(0usize);
    let mut finished = 0;
    let listing = stream::iter((0..FAILS_AT * 3).map(|index| {
        if index == FAILS_AT {
            Err(LockError::internal("the listing failed"))
        } else {
            Ok(index)
        }
    }))
    .inspect(|_| taken.set(taken.get() + 1));

    let outcome = each_bounded_listed(
        listing,
        |_| {
            started.set(started.get() + 1);
            async {
                for _ in 0..3 {
                    tokio::task::yield_now().await;
                }
                Ok(())
            }
        },
        |()| {
            finished += 1;
            Ok(())
        },
    )
    .await;

    assert!(matches!(outcome, Err(LockError::Internal(_))));
    assert_eq!(taken.get(), FAILS_AT + 1);
    assert_eq!(started.get(), FAILS_AT);
    assert_eq!(finished, FAILS_AT);
}

/// A batch whose write found unavailable fails after another's was throttled answers
/// `Unavailable`, which leaves the release's outcome for its key unknown, not the earlier
/// `SlowDown`, and still hands every acknowledged write to its caller.
#[tokio::test]
async fn each_bounded_answers_unavailable_over_an_earlier_slow_down() {
    let mut acknowledged = Vec::new();

    let outcome = each_bounded(
        0..3,
        |index| async move {
            match index {
                0 => Err(lore_base::error::SlowDown.into()),
                1 => {
                    tokio::task::yield_now().await;
                    Err(lore_base::error::Unavailable.into())
                }
                _ => Ok(index),
            }
        },
        |index| acknowledged.push(index),
    )
    .await;

    assert!(
        outcome.as_ref().is_err_and(LockError::is_unavailable),
        "{outcome:?}"
    );
    assert_eq!(acknowledged, [2]);
}

/// A shard listed across several index pages lists every page, each request resuming from the
/// cursor the page before returned, and a cursor that doesn't advance fails the listing.
#[tokio::test]
async fn a_listing_follows_every_page_and_refuses_a_stalled_cursor() {
    let scope = Context::from([2; 16]);
    let paged = partition(&scope_prefix(RepositoryId::default(), scope), 7);
    let [first, second] = [rand::random::<Hash>(), rand::random()];
    let cursor = entry_item(first);
    let mut dynamodb = MockDynamoDb::default();
    let shard = paged.clone();
    let resume = cursor.clone();
    dynamodb
        .expect_query_page::<ScopeQuery>()
        .returning(move |_, query, start| {
            if query.partition.as_slice() != shard {
                return Ok(QueryOutput::default());
            }
            Ok(match start {
                None => QueryOutput {
                    items: Some(vec![entry_item(first)]),
                    last_evaluated_key: Some(resume.clone()),
                    ..QueryOutput::default()
                },
                Some(from) if *from == resume => QueryOutput {
                    items: Some(vec![entry_item(second)]),
                    ..QueryOutput::default()
                },
                Some(_) => panic!("a page resumed from a cursor no page returned"),
            })
        });
    let mut listed: Vec<Hash> = store(dynamodb)
        .scope_entries(RepositoryId::default(), scope)
        .await
        .expect("listing starts")
        .try_collect()
        .await
        .expect("every page is read");
    listed.sort();
    let mut expected = vec![first, second];
    expected.sort();
    assert_eq!(listed, expected);

    let mut stalled = MockDynamoDb::default();
    stalled
        .expect_query_page::<ScopeQuery>()
        .returning(move |_, query, _| {
            Ok(if query.partition.as_slice() == paged {
                QueryOutput {
                    items: Some(vec![entry_item(first)]),
                    last_evaluated_key: Some(cursor.clone()),
                    ..QueryOutput::default()
                }
            } else {
                QueryOutput::default()
            })
        });
    let outcome: Result<Vec<Hash>, LockError> = store(stalled)
        .scope_entries(RepositoryId::default(), scope)
        .await
        .expect("listing starts")
        .try_collect()
        .await;
    assert!(
        matches!(outcome, Err(LockError::Internal(_))),
        "found {outcome:?}"
    );
}
