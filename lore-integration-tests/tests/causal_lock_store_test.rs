// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
//! The `DynamoDB` causal lock store against `DynamoDB` Local: the shared causal lock store suite
//! and the store's own cases.
//!
//! `an_unreachable_table_is_unavailable` runs in a process of its own (`lore_base::own_process!`),
//! which lowers the process-wide store back-off ladder to one wait, so the test reaches the end of
//! the ladder in seconds; the other tests keep the default ladder.
#[cfg(all(test, feature = "integration_tests"))]
mod causal_lock_store_tests {
    use std::error::Error;
    use std::sync::Arc;
    use std::time::Duration;

    use async_trait::async_trait;
    use futures::StreamExt;
    use lore_aws::aws::item::AttributeValue;
    use lore_aws::aws::item::ByteStr;
    use lore_aws::aws::item::Item;
    use lore_aws::dynamodb::DynamoDb;
    use lore_aws::store::causal_lock_store::COUNT_REFRESH_MS;
    use lore_aws::store::causal_lock_store::DynamoDbCausalLockStore;
    use lore_aws::store::causal_lock_store::HELD_SK;
    use lore_aws::store::causal_lock_store::KEY;
    use lore_base::runtime::LORE_CONTEXT;
    use lore_base::types::Context;
    use lore_base::types::Hash;
    use lore_proto::lore::lock::v1::QueryRequest;
    use lore_proto::lore::lock::v1::causal_lock_service_server::CausalLockService;
    use lore_revision::lock::causal::CausalLockStore;
    use lore_revision::lock::causal::Chain;
    use lore_revision::lock::causal::Clock;
    use lore_revision::lock::causal::Conclusion;
    use lore_revision::lock::causal::FileKey;
    use lore_revision::lock::causal::Kept;
    use lore_revision::lock::causal::Latest;
    use lore_revision::lock::causal::Lease;
    use lore_revision::lock::causal::Move;
    use lore_revision::lock::causal::OffProtocol;
    use lore_revision::lock::causal::Reaped;
    use lore_revision::lock::causal::Released;
    use lore_revision::lock::causal::Reservation;
    use lore_revision::lock::causal::Seed;
    use lore_revision::lock::causal::TransactionId;
    use lore_revision::lock::causal::entry_key;
    use lore_revision::lock::causal::metrics::CausalLockInstrumentProvider;
    use lore_revision::lock::causal::metrics::CausalLockMetrics;
    use lore_revision::lock::causal::suite::Harness;
    use lore_revision::lock::causal::suite::SlowSink;
    use lore_revision::lore::RepositoryId;
    use lore_revision::node::NodeID;
    use lore_revision::repository::RepositoryContext;
    use lore_revision::scope;
    use lore_revision::state::allow_all_repositories;
    use lore_server::authnz::repository_authorizer::AllowAllRepositoryAuthorizer;
    use lore_server::grpc::causal_lock::AcquireLimits;
    use lore_server::grpc::causal_lock::CausalLockServiceParts;
    use lore_server::grpc::causal_lock::DEFAULT_MAX_ACQUIRE_STREAMS;
    use lore_server::grpc::causal_lock::LoreCausalLockService;
    use lore_server::grpc::causal_lock::acquire::call::BranchFiles;
    use lore_server::grpc::causal_lock::acquire::call::NotLocked;
    use lore_server::grpc::repository::v1::scope_purge::clear_entries;
    use lore_server::lock::causal::CausalStore;
    use lore_server::plugins::LockStorePluginFactory;
    use lore_server::plugins::aws::AwsLockStorePluginFactory;
    use lore_storage::test_util::retry_store_calls_once;
    use tokio_util::task::AbortOnDropHandle;

    use crate::common::aws_common::CAUSAL_LOCKS_TABLE_NAME;
    use crate::common::aws_common::DYNAMODB_ENDPOINT;
    use crate::common::aws_common::LOCKS_TABLE_NAME;
    use crate::common::aws_common::client_core;
    use crate::common::aws_common::create_causal_locks_table;
    use crate::common::aws_common::dynamodb_client;
    use crate::common::aws_common::dynamodb_client_with_unprocessed_keys_retry;
    use crate::common::aws_common::dynamodb_setup;

    /// How long the suite's clients wait for one `DynamoDB` Local operation. `DynamoDB` Local can
    /// stall for several seconds while the suite's tests run at once, past the client's default.
    /// A write the client gives up on and sends again may have applied, which a release then
    /// reports refused and a force-release leaves out, so the suite waits a stall out instead.
    const OPERATION_TIMEOUT: Duration = Duration::from_secs(60);

    /// A client of `DynamoDB` Local that waits [`OPERATION_TIMEOUT`] for each operation.
    async fn client() -> Result<DynamoDb, Box<dyn Error>> {
        dynamodb_client_with_unprocessed_keys_retry(
            DYNAMODB_ENDPOINT.to_string(),
            Vec::new(),
            None,
            Some(OPERATION_TIMEOUT),
        )
        .await
    }

    const LEASE: Lease = Lease {
        reservation_ms: 30_000,
        lock_ms: 600_000,
    };

    /// A store over the suite's table, on a manual clock of its own. The suite's scenes use fresh
    /// ids, so harnesses sharing the table don't meet.
    struct DynamoDbHarness {
        store: DynamoDbCausalLockStore,
        dynamodb: DynamoDb,
        clock: Clock,
    }

    #[async_trait]
    impl Harness for DynamoDbHarness {
        fn store(&self) -> &dyn CausalLockStore {
            &self.store
        }

        fn clock(&self) -> &Clock {
            &self.clock
        }

        fn lease(&self) -> Lease {
            LEASE
        }

        async fn has_item(&self, key: Hash) -> bool {
            let key = Item::from([(ByteStr::from_static(KEY), AttributeValue::blob(key.data()))]);
            self.dynamodb
                .get_item(&Arc::from(CAUSAL_LOCKS_TABLE_NAME), key, true)
                .await
                .expect("reading the item succeeds")
                .item
                .is_some()
        }
    }

    /// The suite's table, created once for all harnesses: `DynamoDB` Local answers
    /// `DescribeTable` slowly on a table holding many items.
    static TABLE: tokio::sync::OnceCell<()> = tokio::sync::OnceCell::const_new();

    async fn harness() -> DynamoDbHarness {
        let clock = Clock::manual(1_700_000_000_000);
        TABLE
            .get_or_init(|| async {
                dynamodb_setup(vec![CAUSAL_LOCKS_TABLE_NAME])
                    .await
                    .expect("DynamoDB Local is reachable");
            })
            .await;
        let client = || async { client().await.expect("DynamoDB Local is reachable") };
        DynamoDbHarness {
            store: DynamoDbCausalLockStore::new(
                client().await,
                CAUSAL_LOCKS_TABLE_NAME,
                LEASE,
                clock.clone(),
                CausalLockMetrics::new(&CausalLockInstrumentProvider),
            ),
            dynamodb: client().await,
            clock,
        }
    }

    lore_revision::causal_lock_store_suite!(harness());

    fn random_context() -> Context {
        Context::from(uuid::Uuid::new_v4())
    }

    /// Every optional chain attribute and an absent grant reach `DynamoDB` and read back: a seed
    /// and a conclusion carrying a tombstone and an off-protocol marker, and a reservation and a
    /// move of a deleted file, which grant no content.
    #[tokio::test]
    async fn optional_attributes_are_written_and_read_back() -> Result<(), Box<dyn Error>> {
        let harness = harness().await;
        let store = harness.store();
        let repository = RepositoryId::from(uuid::Uuid::new_v4());
        let scope = random_context();
        let [branch, moved_to] = [random_context(), random_context()];
        let [seeded, concluded] = [random_context(), random_context()];
        let marked = Latest {
            revision: Hash::from([1; 32]),
            content: Hash::from([2; 32]),
            deleted: Some(Hash::from([3; 32])),
            off_protocol: Some(OffProtocol {
                revision: Hash::from([4; 32]),
                branch,
                at: 1_700_000_000_123,
            }),
            kept: Kept::No,
        };
        let unmarked = Latest {
            off_protocol: None,
            ..marked
        };
        let owner: Arc<str> = "alice".into();
        let [seeded_key, concluded_key] = [
            entry_key(repository, scope, seeded),
            entry_key(repository, scope, concluded),
        ];

        store
            .set_if_absent(
                repository,
                scope,
                &[Seed {
                    key: seeded_key,
                    file: seeded,
                    latest: marked,
                }],
            )
            .await?;
        let transaction = TransactionId::now();
        let reserved = store
            .reserve_one(
                transaction,
                branch,
                &owner,
                repository,
                scope,
                &Reservation {
                    key: concluded_key,
                    file: concluded,
                    granted_content: None,
                    node_id: 4,
                    resolved_revision: Hash::from([5; 32]),
                },
            )
            .await;
        assert!(matches!(reserved, Ok(Chain::None)), "found {reserved:?}");
        assert_eq!(
            store.confirm(transaction, &[(concluded_key, None)]).await?,
            []
        );
        let mover = TransactionId::now();
        let moved = store
            .confirm_moves(
                mover,
                moved_to,
                &owner,
                scope,
                &[Move {
                    key: concluded_key,
                    file: concluded,
                    from: branch,
                    from_transaction: transaction,
                    granted_content: None,
                    node_id: 6,
                    resolved_revision: Hash::from([7; 32]),
                }],
            )
            .await?;
        assert_eq!(moved, []);
        let holder = store
            .holders(&[concluded_key])
            .await?
            .pop()
            .flatten()
            .expect("the moved lock is held");
        assert_eq!(
            (holder.branch, holder.granted_content, holder.node_id),
            (moved_to, None, 6)
        );
        let refused = store
            .conclude(
                repository,
                scope,
                moved_to,
                &owner,
                &[Conclusion {
                    key: concluded_key,
                    file: concluded,
                    transaction: mover,
                    latest: marked,
                }],
            )
            .await?;
        assert!(refused.is_empty());

        assert_eq!(
            store
                .latest(repository, &[seeded_key, concluded_key])
                .await?,
            [Chain::Latest(marked), Chain::Latest(marked)]
        );
        store
            .clear_latest(repository, scope, &[concluded_key])
            .await?;
        store
            .set_if_absent(
                repository,
                scope,
                &[Seed {
                    key: concluded_key,
                    file: concluded,
                    latest: unmarked,
                }],
            )
            .await?;
        assert_eq!(
            store.latest(repository, &[concluded_key]).await?,
            [Chain::Latest(unmarked)]
        );
        Ok(())
    }

    /// A table of its own, named for the test, so what it counts is only what the test wrote.
    async fn fresh_table(prefix: &str) -> Result<String, Box<dyn Error>> {
        let name = format!("{prefix}-{}", uuid::Uuid::new_v4().simple());
        let core = client_core(DYNAMODB_ENDPOINT, false)?;
        create_causal_locks_table(&core, &name).await?;
        Ok(name)
    }

    /// The plugin's configuration naming `table` as the causal table, on `DynamoDB` Local, with the
    /// suite's [`OPERATION_TIMEOUT`]. The plugin takes its credentials from the environment, which
    /// the suite's CI job sets.
    fn plugin_config(table: &str) -> toml::Value {
        toml::from_str(&format!(
            "dynamodb_table = \"{LOCKS_TABLE_NAME}\"\n\
             causal_dynamodb_table = \"{table}\"\n\
             dynamodb_endpoint_url = \"{DYNAMODB_ENDPOINT}\"\n\
             timeout_millis = {}\n\
             dynamodb_region = \"us-east-1\"",
            OPERATION_TIMEOUT.as_millis()
        ))
        .expect("the configuration is TOML")
    }

    /// The plugin builds a causal store over the configured table that writes and reads it, and
    /// counts the table's items: `DynamoDB` Local counts them as written.
    #[tokio::test(flavor = "multi_thread")]
    async fn the_plugin_builds_a_causal_store_over_its_table() -> Result<(), Box<dyn Error>> {
        dynamodb_setup(Vec::new()).await?;
        let table = fresh_table("causal-plugin").await?;
        let store = AwsLockStorePluginFactory
            .create_causal(&plugin_config(&table))?
            .expect("a causal table builds a causal store");
        let repository = RepositoryId::from(uuid::Uuid::new_v4());
        let scope = Context::from(uuid::Uuid::new_v4());
        let file = Context::from(uuid::Uuid::new_v4());
        let key = entry_key(repository, scope, file);
        let latest = Latest {
            revision: Hash::from([1; 32]),
            content: Hash::from([2; 32]),
            deleted: None,
            off_protocol: None,
            kept: Kept::No,
        };

        store
            .set_if_absent(repository, scope, &[Seed { key, file, latest }])
            .await?;
        store.mark_backfill_complete(repository).await?;

        assert_eq!(
            store.latest(repository, &[key]).await?,
            [Chain::Latest(latest)]
        );
        assert_eq!(store.count().await?, 2);
        Ok(())
    }

    /// A count read within the refresh window answers the count read before it, with no call to
    /// `DynamoDB`, and one read once the window has passed calls again and sees what was written
    /// meanwhile: `DynamoDB` Local counts items as they are written.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_count_within_the_refresh_window_reads_the_table_once() -> Result<(), Box<dyn Error>>
    {
        let table = fresh_table("causal-count").await?;
        let clock = Clock::manual(1_700_000_000_000);
        let store = DynamoDbCausalLockStore::new(
            dynamodb_setup(Vec::new()).await?,
            table.as_str(),
            LEASE,
            clock.clone(),
            CausalLockMetrics::new(&CausalLockInstrumentProvider),
        );
        let repository = RepositoryId::from(uuid::Uuid::new_v4());

        assert_eq!(store.count().await?, 0);
        store.mark_backfill_complete(repository).await?;
        clock.advance(COUNT_REFRESH_MS - 1);
        assert_eq!(store.count().await?, 0);
        clock.advance(1);
        assert_eq!(store.count().await?, 1);
        Ok(())
    }

    /// How long one reaper sweep takes over `LORE_REAP_SCALE_COUNT` abandoned reservations, 100,000
    /// unless set, in one repository of a table of its own, measured on `DynamoDB` Local and
    /// printed with what the sweep released. Ignored by default for its time: seeding takes the
    /// most. `contrib/lock-model/scale.py`'s `reap` section reports the capacity units of the same
    /// sweep.
    #[tokio::test(flavor = "multi_thread")]
    #[ignore = "a measurement, run by hand"]
    async fn a_reaper_sweep_over_many_abandoned_reservations() -> Result<(), Box<dyn Error>> {
        let count = std::env::var("LORE_REAP_SCALE_COUNT")
            .ok()
            .and_then(|count| count.parse().ok())
            .unwrap_or(100_000usize);
        let table = fresh_table("causal-reap-scale").await?;
        let clock = Clock::manual(1_700_000_000_000);
        let store = DynamoDbCausalLockStore::new(
            dynamodb_setup(Vec::new()).await?,
            table.as_str(),
            LEASE,
            clock.clone(),
            CausalLockMetrics::new(&CausalLockInstrumentProvider),
        );
        let repository = RepositoryId::from(uuid::Uuid::new_v4());
        let [scope, branch] = [random_context(), random_context()];
        let owner: Arc<str> = "alice".into();
        let seeding = std::time::Instant::now();
        futures::stream::iter(0..count)
            .for_each_concurrent(64, |_| {
                let owner = &owner;
                let store = &store;
                async move {
                    let file = random_context();
                    let reservation = Reservation {
                        key: entry_key(repository, scope, file),
                        file,
                        granted_content: None,
                        node_id: 1,
                        resolved_revision: Hash::from([3; 32]),
                    };
                    let reserved = store
                        .reserve_one(
                            TransactionId::now(),
                            branch,
                            owner,
                            repository,
                            scope,
                            &reservation,
                        )
                        .await;
                    assert!(reserved.is_ok(), "seeding a reservation");
                }
            })
            .await;
        println!("seeded {count} reservations in {:?}", seeding.elapsed());
        clock.advance(LEASE.reservation_ms + 1);

        let sweeping = std::time::Instant::now();
        let reaped = store.reap(&[repository]).await;
        let elapsed = sweeping.elapsed();

        println!(
            "reaped {} abandoned of {count} in {elapsed:?}, {:.0} a second",
            reaped.abandoned,
            reaped.abandoned as f64 / elapsed.as_secs_f64()
        );
        assert_eq!(
            (reaped.abandoned, reaped.expired, reaped.failed),
            (count as u64, 0, 0)
        );
        Ok(())
    }

    /// An instrument provider whose `store.latency` samples a test reads back.
    struct Recorder {
        provider: opentelemetry_sdk::metrics::SdkMeterProvider,
        exporter: opentelemetry_sdk::metrics::InMemoryMetricExporter,
    }

    impl lore_telemetry::InstrumentProvider for Recorder {
        fn namespace(&self) -> &'static str {
            "test"
        }

        fn meter(&self) -> opentelemetry::metrics::Meter {
            use opentelemetry::metrics::MeterProvider;
            self.provider.meter("causal_lock_store_test")
        }
    }

    impl Recorder {
        fn new() -> Self {
            let exporter = opentelemetry_sdk::metrics::InMemoryMetricExporter::default();
            let provider = opentelemetry_sdk::metrics::SdkMeterProvider::builder()
                .with_reader(
                    opentelemetry_sdk::metrics::PeriodicReader::builder(exporter.clone()).build(),
                )
                .build();
            Self { provider, exporter }
        }

        /// How many `store.latency` samples `operation` recorded, and their sum in milliseconds.
        fn latency(&self, operation: &str) -> (u64, f64) {
            use opentelemetry_sdk::metrics::data::AggregatedMetrics;
            use opentelemetry_sdk::metrics::data::MetricData;
            self.provider.force_flush().expect("the metrics flush");
            let snapshots = self
                .exporter
                .get_finished_metrics()
                .expect("the metrics export");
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
                .filter(|point| {
                    point.attributes().any(|attribute| {
                        attribute.key.as_str() == "operation"
                            && attribute.value.as_str() == operation
                    })
                })
                .fold((0, 0.0), |(count, sum), point| {
                    (count + point.count(), sum + point.sum())
                })
        }
    }

    /// How long [`SlowSink`] holds each hand-over: far longer than a reap of one lock on
    /// `DynamoDB` Local takes.
    const SINK_HOLD: Duration = Duration::from_secs(2);

    /// A reap's one `store.latency` sample leaves out the time its sink takes: with a sink that
    /// holds the hand-over of the lock it released for [`SINK_HOLD`], the `reap` sample is below it.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_reap_s_store_latency_leaves_out_the_time_its_sink_takes()
    -> Result<(), Box<dyn Error>> {
        drop(harness().await);
        let recorder = Recorder::new();
        let clock = Clock::manual(1_700_000_000_000);
        let store = DynamoDbCausalLockStore::new(
            client().await?,
            CAUSAL_LOCKS_TABLE_NAME,
            LEASE,
            clock.clone(),
            CausalLockMetrics::new(&recorder),
        );
        let repository = RepositoryId::from(uuid::Uuid::new_v4());
        let file = random_context();
        let scope = random_context();
        let reservation = Reservation {
            key: entry_key(repository, scope, file),
            file,
            granted_content: None,
            node_id: 1,
            resolved_revision: Hash::from([3; 32]),
        };
        let reserved = store
            .reserve_one(
                TransactionId::now(),
                random_context(),
                &Arc::from("alice"),
                repository,
                scope,
                &reservation,
            )
            .await;
        assert!(reserved.is_ok(), "reserving the file");
        clock.advance(LEASE.reservation_ms + 1);
        let mut reaped = Reaped::default();

        store
            .reap_into(&[repository], &mut reaped, &mut SlowSink(SINK_HOLD))
            .await;

        assert_eq!((reaped.abandoned, reaped.failed), (1, 0));
        let (samples, reap_ms) = recorder.latency("reap");
        assert_eq!(samples, 1);
        assert!(
            reap_ms < SINK_HOLD.as_secs_f64() * 1_000.0,
            "the reap recorded {reap_ms} ms"
        );
        Ok(())
    }

    /// The plugin refuses a causal table that doesn't exist.
    #[tokio::test(flavor = "multi_thread")]
    async fn the_plugin_refuses_a_missing_causal_table() -> Result<(), Box<dyn Error>> {
        dynamodb_setup(Vec::new()).await?;
        let missing = format!("causal-missing-{}", uuid::Uuid::new_v4().simple());

        let error = AwsLockStorePluginFactory
            .create_causal(&plugin_config(&missing))
            .err()
            .expect("a missing table builds no store");

        assert!(error.is_plugin_init_error(), "found {error:?}");
        Ok(())
    }

    /// A server context of a repository of its own over in-memory stores.
    async fn server_repository() -> Arc<RepositoryContext> {
        let (immutable, mutable) = in_memory_stores().await;
        Arc::new(RepositoryContext::new_server_context(
            immutable,
            mutable,
            RepositoryId::from(uuid::Uuid::new_v4()),
            allow_all_repositories(),
        ))
    }

    /// An in-memory immutable store, and an in-memory mutable store over it.
    async fn in_memory_stores() -> (
        Arc<dyn lore_storage::ImmutableStore>,
        Arc<dyn lore_storage::MutableStore>,
    ) {
        let immutable = lore_storage::local::immutable_store::create(
            None::<&str>,
            lore_storage::local::immutable_store::ImmutableStoreCreateOptions::none(),
            false,
            lore_storage::ImmutableStoreSettings::default(),
        )
        .await
        .expect("an in-memory immutable store");
        let mutable = lore_storage::local::mutable_store::create(
            None::<&str>,
            lore_storage::MutableStoreSettings::default(),
            immutable.clone(),
        )
        .await
        .expect("an in-memory mutable store");
        (immutable, mutable)
    }

    /// A purge's clear of a scope on `DynamoDB`, whose `scope` index is eventually consistent,
    /// waits out the index's lag once it has cleared what its first listing found, then lists the
    /// scope again and clears what that listing finds: an entry written after the first listing,
    /// while the clear waits, is cleared before the clear ends. The test waits for the index to
    /// list the seeded entry before the clear starts, so the first listing finds it.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_purge_clears_what_its_scope_listing_finds_again_after_the_index_lag()
    -> Result<(), Box<dyn Error>> {
        let table = fresh_table("causal-purge").await?;
        let store = CausalStore::Plugin(Arc::new(DynamoDbCausalLockStore::new(
            client().await?,
            table.as_str(),
            LEASE,
            Clock::system(),
            CausalLockMetrics::new(&CausalLockInstrumentProvider),
        )));
        let execution = lore_server::util::setup_execution("test", String::new(), String::new());
        LORE_CONTEXT
            .scope(execution, async {
                let repository = server_repository().await;
                let id = random_context();
                scope::create(repository.clone(), id, "release", "creator", 1)
                    .await?
                    .expect("the scope is new");
                scope::archive(repository.clone(), id)
                    .await?
                    .expect("the live scope is archived");
                let marked = scope::mark_purging(repository.clone(), id)
                    .await?
                    .expect("the archived scope is marked");
                let seed = |file: Context| Seed {
                    key: entry_key(repository.id, id, file),
                    file,
                    latest: Latest {
                        revision: Hash::from([1; 32]),
                        content: Hash::from([2; 32]),
                        deleted: None,
                        off_protocol: None,
                        kept: Kept::No,
                    },
                };
                let (first, late) = (seed(random_context()), seed(random_context()));
                store.set_if_absent(repository.id, id, &[first]).await?;
                tokio::time::timeout(Duration::from_secs(30), async {
                    loop {
                        let listed: Vec<Hash> = futures::TryStreamExt::try_collect(
                            store.scope_entries(repository.id, id).await?,
                        )
                        .await?;
                        if listed.contains(&first.key) {
                            return Ok::<_, Box<dyn Error>>(());
                        }
                        tokio::time::sleep(Duration::from_millis(50)).await;
                    }
                })
                .await
                .expect("the scope index lists the seeded entry")?;

                let clear = clear_entries(&store, repository.clone(), id, marked);
                let write_late = async {
                    tokio::time::timeout(Duration::from_secs(30), async {
                        while store.latest(repository.id, &[first.key]).await? != [Chain::None] {
                            tokio::time::sleep(Duration::from_millis(10)).await;
                        }
                        store.set_if_absent(repository.id, id, &[late]).await
                    })
                    .await
                    .expect("the first listing's clear ends")
                };
                let (cleared, written) = tokio::join!(clear, write_late);
                written?;
                cleared?;

                assert_eq!(
                    store.latest(repository.id, &[late.key]).await?,
                    [Chain::None]
                );
                Ok::<_, Box<dyn Error>>(())
            })
            .await
    }

    /// The `held` sort key a reservation writes, and a move rewrites, as the item carries it.
    async fn held_sort_key(harness: &DynamoDbHarness, key: Hash) -> Vec<u8> {
        let key = Item::from([(ByteStr::from_static(KEY), AttributeValue::blob(key.data()))]);
        harness
            .dynamodb
            .get_item(&Arc::from(CAUSAL_LOCKS_TABLE_NAME), key, true)
            .await
            .expect("reading the item succeeds")
            .item
            .and_then(|item| {
                item.get(HELD_SK)
                    .and_then(AttributeValue::as_blob)
                    .map(<[u8]>::to_vec)
            })
            .expect("the item carries a held sort key")
    }

    /// A reservation writes the `held` sort key as the scope, the holder branch and the file, 48
    /// bytes, and a move rewrites the branch in it and keeps the scope.
    #[tokio::test]
    async fn the_held_sort_key_is_the_scope_the_branch_and_the_file() -> Result<(), Box<dyn Error>>
    {
        let harness = harness().await;
        let store = harness.store();
        let repository = RepositoryId::from(uuid::Uuid::new_v4());
        let [scope, branch, moved_to, file] = std::array::from_fn(|_| random_context());
        let key = entry_key(repository, scope, file);
        let owner: Arc<str> = "alice".into();
        let transaction = TransactionId::now();
        let reserved = store
            .reserve_one(
                transaction,
                branch,
                &owner,
                repository,
                scope,
                &Reservation {
                    key,
                    file,
                    granted_content: None,
                    node_id: 4,
                    resolved_revision: Hash::from([5; 32]),
                },
            )
            .await;
        assert!(reserved.is_ok(), "found {reserved:?}");
        assert_eq!(
            held_sort_key(&harness, key).await,
            [scope.data().as_slice(), branch.data(), file.data()].concat()
        );

        assert_eq!(store.confirm(transaction, &[(key, None)]).await?, []);
        let not_moved = store
            .confirm_moves(
                TransactionId::now(),
                moved_to,
                &owner,
                scope,
                &[Move {
                    key,
                    file,
                    from: branch,
                    from_transaction: transaction,
                    granted_content: None,
                    node_id: 6,
                    resolved_revision: Hash::from([7; 32]),
                }],
            )
            .await?;
        assert_eq!(not_moved, []);
        assert_eq!(
            held_sort_key(&harness, key).await,
            [scope.data().as_slice(), moved_to.data(), file.data()].concat()
        );
        Ok(())
    }

    /// A store whose table can't be reached reports each call as unavailable once its back-off
    /// ladder runs out: nothing listens on the endpoint, so every connection is refused.
    #[tokio::test(flavor = "multi_thread")]
    async fn an_unreachable_table_is_unavailable() -> Result<(), Box<dyn Error>> {
        lore_base::own_process!(Ok(()));
        retry_store_calls_once();
        let unreachable = dynamodb_client("http://127.0.0.1:1".to_string(), Vec::new()).await?;
        let store = DynamoDbCausalLockStore::new(
            unreachable,
            CAUSAL_LOCKS_TABLE_NAME,
            LEASE,
            Clock::system(),
            CausalLockMetrics::new(&CausalLockInstrumentProvider),
        );

        let error = store
            .latest(
                RepositoryId::from(uuid::Uuid::new_v4()),
                &[Hash::from([1; 32])],
            )
            .await
            .expect_err("an unreachable table answers nothing");

        assert!(error.is_unavailable(), "found {error:?}");
        Ok(())
    }

    /// A proxy in front of `DynamoDB` Local that loses the response to the first request whose
    /// target is `target`: it forwards the request, which the table applies, and then nothing
    /// more back on that connection, so the client's attempt times out and the store sends it
    /// again. The proxy's endpoint, and the handle of the task that serves it, which stops the
    /// proxy and every connection it relays when dropped.
    async fn losing_proxy(target: &'static str) -> (String, AbortOnDropHandle<()>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let armed = Arc::new(std::sync::atomic::AtomicBool::new(true));
        let serving = lore_base::lore_spawn!(async move {
            let mut relays = tokio::task::JoinSet::new();
            while let Ok((client, _)) = listener.accept().await {
                while relays.try_join_next().is_some() {}
                lore_base::lore_spawn!(relays, relay(client, armed.clone(), target));
            }
        });
        (format!("http://{address}"), AbortOnDropHandle::new(serving))
    }

    /// Relays `client`'s connection to `DynamoDB` Local, and stops relaying the table's answers
    /// once it forwards a request naming `target` while `armed`, which it then disarms.
    async fn relay(
        client: tokio::net::TcpStream,
        armed: Arc<std::sync::atomic::AtomicBool>,
        target: &'static str,
    ) {
        use std::sync::atomic::Ordering;

        use tokio::io::AsyncReadExt;
        use tokio::io::AsyncWriteExt;

        let Ok(table) =
            tokio::net::TcpStream::connect(DYNAMODB_ENDPOINT.trim_start_matches("http://")).await
        else {
            return;
        };
        let (mut from_client, mut to_client) = client.into_split();
        let (mut from_table, mut to_table) = table.into_split();
        let lost = std::sync::atomic::AtomicBool::new(false);
        let requests = async {
            let mut buffer = vec![0u8; 64 * 1024];
            while let Ok(read) = from_client.read(&mut buffer).await {
                if read == 0 {
                    break;
                }
                let request = &buffer[..read];
                if request
                    .windows(target.len())
                    .any(|window| window == target.as_bytes())
                    && armed.swap(false, Ordering::SeqCst)
                {
                    lost.store(true, Ordering::SeqCst);
                }
                if to_table.write_all(request).await.is_err() {
                    return;
                }
            }
            let _ = to_table.shutdown().await;
        };
        let answers = async {
            let mut buffer = vec![0u8; 64 * 1024];
            while let Ok(read) = from_table.read(&mut buffer).await {
                if read == 0 {
                    return;
                }
                if !lost.load(Ordering::SeqCst)
                    && to_client.write_all(&buffer[..read]).await.is_err()
                {
                    return;
                }
            }
        };
        tokio::join!(requests, answers);
    }

    /// The table, a store over it, and a store over it whose client goes through a proxy that
    /// loses the response to the first request naming `target` ([`losing_proxy`]), each attempt
    /// timing out after a second, with the handle that keeps the proxy serving.
    async fn losing_stores(
        prefix: &str,
        target: &'static str,
    ) -> Result<
        (
            DynamoDbCausalLockStore,
            DynamoDbCausalLockStore,
            AbortOnDropHandle<()>,
        ),
        Box<dyn Error>,
    > {
        let table = fresh_table(prefix).await?;
        let store = |dynamodb| {
            DynamoDbCausalLockStore::new(
                dynamodb,
                table.as_str(),
                LEASE,
                Clock::system(),
                CausalLockMetrics::new(&CausalLockInstrumentProvider),
            )
        };
        let (endpoint, proxy) = losing_proxy(target).await;
        let losing = dynamodb_client_with_unprocessed_keys_retry(
            endpoint,
            Vec::new(),
            None,
            Some(Duration::from_secs(1)),
        )
        .await?;
        Ok((store(client().await?), store(losing), proxy))
    }

    /// A lock of `branch` for `owner` on a fresh file of a fresh repository and scope in `store`,
    /// on an item that also carries a chain where `chain` is set.
    async fn held_file(
        store: &DynamoDbCausalLockStore,
        branch: Context,
        owner: &str,
        chain: bool,
    ) -> Result<FileKey, Box<dyn Error>> {
        let (repository, scope, file) = (
            RepositoryId::from(uuid::Uuid::new_v4()),
            random_context(),
            random_context(),
        );
        if chain {
            let latest = Latest {
                revision: Hash::from([1; 32]),
                content: Hash::from([2; 32]),
                deleted: None,
                off_protocol: None,
                kept: Kept::No,
            };
            let key = entry_key(repository, scope, file);
            store
                .set_if_absent(repository, scope, &[Seed { key, file, latest }])
                .await?;
        }
        let (transaction, key) = reserve_file(store, repository, scope, branch, owner, file).await;
        confirm_file(store, transaction, key).await;
        Ok(FileKey { key, file })
    }

    /// A release whose write the table applies but whose response is lost, so that the store's
    /// resend finds no lock, leaves the key neither released nor refused and fails as
    /// unavailable, for the delete of an item that carries only the lock and for the removal of
    /// the lock from an item that also carries a chain; the lock is gone.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_release_whose_response_is_lost_leaves_its_key_undecided()
    -> Result<(), Box<dyn Error>> {
        for (target, chain) in [("DeleteItem", false), ("UpdateItem", true)] {
            let (store, losing, _proxy) = losing_stores("causal-lost-release", target).await?;
            let branch = random_context();
            let entry = held_file(&store, branch, "alice", chain).await?;
            let mut released = Released::default();

            let error = losing
                .release(Some("alice"), &[(branch, entry)], &mut released)
                .await
                .expect_err("the release's outcome is unknown");

            assert!(error.is_unavailable(), "{target}: {error:?}");
            assert!(released.released.is_empty(), "{target}");
            assert!(released.refused.is_empty(), "{target}");
            assert_eq!(store.holders(&[entry.key]).await?, [None], "{target}");
        }
        Ok(())
    }

    /// A force-release whose delete the table applies but whose response is lost, which the
    /// store's resend applies again to the absent item, fails as unavailable rather than ending
    /// without the lock it released.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_force_release_whose_response_is_lost_fails_as_unavailable()
    -> Result<(), Box<dyn Error>> {
        let (store, losing, _proxy) = losing_stores("causal-lost-force", "DeleteItem").await?;
        let entry = held_file(&store, random_context(), "alice", false).await?;
        let mut released = Vec::new();

        let error = losing
            .force_release(&[entry], None, &mut released)
            .await
            .expect_err("the force-release's outcome is unknown");

        assert!(error.is_unavailable(), "{error:?}");
        assert!(released.is_empty());
        assert_eq!(store.holders(&[entry.key]).await?, [None]);
        Ok(())
    }

    /// Three acquisitions through the causal lock service's `Acquire` stream, over a store on its own
    /// table: the first locks every file for its branch, the second moves each lock to another
    /// branch, and the third, which takes no new lock, moves them back once one of them ended. In each
    /// every entry is granted, and the confirm leaves each file locked, confirmed, by the stream's
    /// branch under the stream's transaction, but the one whose lock ended, which it names not moved.
    #[tokio::test(flavor = "multi_thread")]
    async fn acquisitions_through_the_service_confirm_and_move_locks_on_the_table()
    -> Result<(), Box<dyn Error>> {
        use futures::StreamExt;
        use lore_proto::lore::lock::v1 as lock_v1;
        use lore_proto::lore::lock::v1::acquire_request::Msg;
        use lore_proto::lore::lock::v1::acquire_response::Msg as Answer;
        use lore_revision::branch;
        use lore_server::grpc::causal_lock::AcquireLimits;
        use lore_server::grpc::causal_lock::CausalLockServiceParts;
        use lore_server::grpc::causal_lock::LoreCausalLockService;

        dynamodb_setup(Vec::new()).await?;
        let table = fresh_table("causal-acquire").await?;
        let store = AwsLockStorePluginFactory
            .create_causal(&plugin_config(&table))?
            .expect("a causal table builds a causal store");
        let execution =
            lore_server::util::setup_execution("test", String::default(), String::default());
        LORE_CONTEXT
            .scope(execution, async move {
                let immutable = lore_storage::local::immutable_store::create(
                    None::<&str>,
                    lore_storage::local::immutable_store::ImmutableStoreCreateOptions::none(),
                    false,
                    lore_storage::local::immutable_store::ImmutableStoreSettings::default(),
                )
                .await?;
                let mutable: Arc<dyn lore_storage::MutableStore> =
                    lore_storage::local::mutable_store::create(
                        None::<&str>,
                        lore_storage::MutableStoreSettings::default(),
                        immutable.clone(),
                    )
                    .await?;
                let repository = RepositoryId::from(uuid::Uuid::now_v7());
                let context = Arc::new(RepositoryContext::new_server_context(
                    immutable.clone(),
                    mutable.clone(),
                    repository,
                    allow_all_repositories(),
                ));
                let mut metadata = lore_revision::metadata::Metadata::new();
                metadata
                    .set_string(lore_revision::metadata::repository::UNMERGEABLE, "bin")
                    .expect("the extension list sets");
                let metadata = metadata.serialize(context.clone()).await?;
                lore_revision::repository::metadata_store_hash(context.clone(), metadata).await?;
                let holder = Context::from(uuid::Uuid::now_v7());
                let mover = Context::from(uuid::Uuid::now_v7());
                for (branch, name) in [(holder, "main"), (mover, "feature")] {
                    branch::create(
                        context.clone(),
                        &lore_server::grpc::get_write_token(),
                        branch,
                        name,
                        branch::default_category(),
                        "creator",
                        1,
                        vec![],
                        false,
                        false,
                    )
                    .await?;
                }
                let (nodes, revision) = commit_files(&context, holder, 3).await;
                branch::store_latest(
                    context.clone(),
                    mover,
                    Hash::default(),
                    revision,
                    branch::BranchLatestStatus::Convergent,
                )
                .await?;
                let scope = scope::default_scope_id(repository);

                let service = LoreCausalLockService::new(
                    CausalLockServiceParts {
                        immutable_store: immutable,
                        mutable_store: mutable,
                        causal: CausalStore::Plugin(store.clone()),
                        legacy: None,
                        notification: Arc::new(
                            lore_server::notification::local::NotificationSender::default(),
                        ),
                        hook_dispatcher: Default::default(),
                        authorizer: Arc::new(
                            lore_server::authnz::repository_authorizer::AllowAllRepositoryAuthorizer,
                        ),
                        shutdown: Default::default(),
                    },
                    std::num::NonZeroUsize::new(4).expect("nonzero"),
                    AcquireLimits::default(),
                );
                for (branch, from, ended) in [
                    (holder, None, 0),
                    (mover, Some(holder), 0),
                    (holder, Some(mover), 1),
                ] {
                    let file_key = |file| FileKey {
                        key: entry_key(repository, scope, file),
                        file,
                    };
                    let ending: Vec<_> = from
                        .iter()
                        .flat_map(|from| nodes[..ended].iter().map(|(file, _)| (*from, file_key(*file))))
                        .collect();
                    store.release(None, &ending, &mut Released::default()).await?;
                    let send = |msg| Ok(lock_v1::AcquireRequest { msg: Some(msg) });
                    let mut requests = vec![send(Msg::Open(lock_v1::Open {
                        branch: bytes::Bytes::copy_from_slice(branch.data()),
                        branch_from: from.map_or_default(bytes::Bytes::from),
                        moves_only: ended > 0,
                        revision: bytes::Bytes::copy_from_slice(revision.data()),
                        ..Default::default()
                    }))];
                    requests.extend(nodes.iter().map(|(file, node)| {
                        send(Msg::Entry(lock_v1::Entry {
                            file_id: bytes::Bytes::copy_from_slice(file.data()),
                            node_id: *node,
                        }))
                    }));
                    requests.push(send(Msg::Confirm(lock_v1::Confirm {})));
                    let mut request = tonic::Request::new(futures::stream::iter(requests));
                    request.metadata_mut().insert_bin(
                        lore_transport::grpc::REPOSITORY_ID_KEY,
                        tonic::metadata::BinaryMetadataValue::from_bytes(repository.data()),
                    );
                    let mut responses = service.acquire_from(request).await?.into_inner();
                    let mut transaction = Vec::new();
                    let mut granted = 0;
                    let mut not_taken = Vec::new();
                    let confirmed = loop {
                        match responses.next().await.expect("the stream answers")?.msg {
                            Some(Answer::Opened(opened)) => transaction = opened.transaction_id.to_vec(),
                            Some(Answer::Result(result)) => {
                                assert!(not_taken.is_empty(), "no result follows a NotTaken batch");
                                assert_eq!(result.outcome(), lock_v1::Outcome::Granted);
                                assert_eq!(result.moved, from.is_some());
                                granted += 1;
                            }
                            Some(Answer::NotTaken(batch)) => not_taken.push(batch),
                            Some(Answer::Confirmed(confirmed)) => break confirmed,
                            None => panic!("an answer names a message"),
                        }
                    };
                    assert_eq!(granted, 3);
                    assert_eq!(confirmed.granted as usize, nodes.len() - ended);
                    assert_eq!(confirmed.not_confirmed_count, 0);
                    assert_eq!(confirmed.not_moved_count as usize, ended);
                    assert_eq!(not_taken.len(), ended, "no empty batch is sent");
                    let keys: Vec<Hash> = nodes
                        .iter()
                        .map(|(file, _)| entry_key(repository, scope, *file))
                        .collect();
                    let locks = store.holders(&keys).await?;
                    assert_eq!(locks[..ended], vec![None; ended], "no new lock is taken");
                    for lock in locks.into_iter().skip(ended) {
                        let lock = lock.expect("each file is locked");
                        assert!(lock.confirmed);
                        assert_eq!(lock.branch, branch);
                        assert_eq!(lock.transaction.as_bytes()[..], transaction[..]);
                    }
                }
                Ok(())
            })
            .await
    }

    /// The held files `query` selects, listed through the causal lock service over `service`'s
    /// store, sorted, with the scope each answer names.
    async fn query_files(
        service: &LoreCausalLockService,
        repository: RepositoryId,
        query: QueryRequest,
    ) -> Result<Vec<(Context, Context)>, Box<dyn Error>> {
        use futures::StreamExt;

        let mut request = tonic::Request::new(query);
        request.metadata_mut().insert_bin(
            lore_transport::grpc::REPOSITORY_ID_KEY,
            tonic::metadata::BinaryMetadataValue::from_bytes(repository.data()),
        );
        let mut answers = service.query(request).await?.into_inner();
        let mut files = Vec::new();
        while let Some(answer) = answers.next().await {
            let answer = answer?;
            files.push((
                Context::from(&answer.file_id[..]),
                Context::from(&answer.scope_id[..]),
            ));
        }
        files.sort();
        Ok(files)
    }

    /// A `DynamoDB` causal lock store over a fresh table named after `prefix`.
    async fn fresh_store(prefix: &str) -> Result<Arc<DynamoDbCausalLockStore>, Box<dyn Error>> {
        let table = fresh_table(prefix).await?;
        Ok(Arc::new(DynamoDbCausalLockStore::new(
            client().await?,
            table.as_str(),
            LEASE,
            Clock::system(),
            CausalLockMetrics::new(&CausalLockInstrumentProvider),
        )))
    }

    /// Reserves `file` of `scope` in `repository` in `store`, for `branch` and `owner`. The
    /// reservation's transaction and the file's entry key.
    async fn reserve_file(
        store: &DynamoDbCausalLockStore,
        repository: RepositoryId,
        scope: Context,
        branch: Context,
        owner: &str,
        file: Context,
    ) -> (TransactionId, Hash) {
        let key = entry_key(repository, scope, file);
        let transaction = TransactionId::now();
        store
            .reserve_one(
                transaction,
                branch,
                &Arc::from(owner),
                repository,
                scope,
                &Reservation {
                    key,
                    file,
                    granted_content: None,
                    node_id: 4,
                    resolved_revision: Hash::from([5; 32]),
                },
            )
            .await
            .expect("the file reserves");
        (transaction, key)
    }

    /// Confirms the reservation of `key` under `transaction` in `store`.
    async fn confirm_file(store: &DynamoDbCausalLockStore, transaction: TransactionId, key: Hash) {
        assert_eq!(
            store
                .confirm(transaction, &[(key, None)])
                .await
                .expect("the confirm runs"),
            []
        );
    }

    /// The causal lock service over `store`, in-memory immutable and mutable stores, and
    /// `authorizer`.
    async fn service_over(
        store: &Arc<DynamoDbCausalLockStore>,
        authorizer: Arc<dyn lore_server::authnz::repository_authorizer::RepositoryAuthorizer>,
    ) -> LoreCausalLockService {
        let (immutable_store, mutable_store) = in_memory_stores().await;
        LoreCausalLockService::new(
            CausalLockServiceParts {
                immutable_store,
                mutable_store,
                causal: CausalStore::Plugin(store.clone()),
                legacy: None,
                notification: Arc::new(
                    lore_server::notification::local::NotificationSender::default(),
                ),
                hook_dispatcher: Default::default(),
                authorizer,
                shutdown: Default::default(),
            },
            DEFAULT_MAX_ACQUIRE_STREAMS,
            AcquireLimits::default(),
        )
    }

    /// A call inside the server that stops at its reservations reads them back from `DynamoDB`, and
    /// takes again, under another transaction, what was released or ran out: until it cancels them,
    /// each file is reserved for it. A call that confirms then takes their locks, and one for another
    /// user is refused.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_call_inside_the_server_takes_again_the_reservations_it_lost()
    -> Result<(), Box<dyn Error>> {
        let execution =
            lore_server::util::setup_execution("test", String::default(), String::default());
        LORE_CONTEXT
            .scope(execution, async move {
                let clock = Clock::manual(1_700_000_000_000);
                let store = Arc::new(DynamoDbCausalLockStore::new(
                    client().await?,
                    fresh_table("causal-call").await?.as_str(),
                    LEASE,
                    clock.clone(),
                    CausalLockMetrics::new(&CausalLockInstrumentProvider),
                ));
                let service = service_over(&store, Arc::new(AllowAllRepositoryAuthorizer)).await;
                let named = files_on_a_branch(3).await;
                let keys = named.files.iter();
                let keys: Vec<FileKey> = keys
                    .map(|&(file, _)| FileKey {
                        key: entry_key(named.repository.id, named.scope, file),
                        file,
                    })
                    .collect();
                let holders = async || {
                    let keys: Vec<Hash> = keys.iter().map(|file| file.key).collect();
                    let holders = store.holders(&keys).await.expect("the holders read");
                    let holders = holders.into_iter().flatten();
                    holders.map(|lock| lock.transaction).collect::<Vec<_>>()
                };

                let place = service.lock_place(1).await?;
                let reserved = service.reserve_files(place, "alice", vec![named.clone()]);
                let mut reserved = reserved.await.expect("the call reserves");
                let first = holders().await;
                let mut released = Vec::new();
                store
                    .force_release(&keys[1..2], None, &mut released)
                    .await?;
                assert_eq!(holders().await.len(), 2);
                reserved.keep().await.expect("the file is reserved again");
                let second = holders().await;
                assert_eq!((second[0], second[2]), (first[0], first[2]));
                assert_ne!(second[1], first[1]);

                clock.advance(LEASE.reservation_ms + 1);
                assert_eq!(holders().await, []);
                reserved.keep().await.expect("the files are reserved again");
                let third = holders().await;
                assert_eq!(third.len(), 3);
                assert!(third.iter().all(|taken| *taken > second[1]));
                reserved.cancel().await;
                assert_eq!(holders().await, []);

                let place = service.lock_place(1).await?;
                let locked = service.lock_files(&place, "alice", vec![named.clone()], None);
                let taken = locked.await.expect("the call locks")[0].transaction;
                assert_eq!(holders().await, [taken; 3]);
                let refused = service.lock_files(&place, "bob", vec![named], None).await;
                assert!(
                    matches!(refused, Err(NotLocked::Refused { files, .. }) if files.len() == 3)
                );
                assert_eq!(holders().await, [taken; 3]);
                Ok(())
            })
            .await
    }

    /// A branch of a new repository in memory whose latest revision holds `count` files, named as a
    /// call that locks them all names it.
    async fn files_on_a_branch(count: usize) -> BranchFiles {
        use lore_revision::branch;
        use lore_revision::test_util::in_memory;

        let context = server_repository().await;
        let branch = in_memory::branch_id();
        branch::create_record(
            context.clone(),
            branch,
            "main",
            branch::default_category(),
            "creator",
            1,
            vec![],
            None,
            Hash::default(),
            branch::BranchLatestStatus::Convergent,
            Context::default(),
        )
        .await
        .expect("the branch is created");
        let (files, revision) = commit_files(&context, branch, count).await;
        BranchFiles {
            scope: scope::default_scope_id(context.id),
            named: (context.id, branch),
            latest: in_memory::revision_state(&context, revision).await,
            repository: context,
            branch,
            files,
        }
    }

    /// Commits `count` files with the extension `bin` as the first revision of `branch` of
    /// `repository`: each file's id and node, in ascending order of id, and the revision.
    async fn commit_files(
        repository: &RepositoryContext,
        branch: Context,
        count: usize,
    ) -> (Vec<(Context, NodeID)>, Hash) {
        use lore_revision::node::ROOT_NODE;
        use lore_revision::state::State;
        use lore_revision::test_util::in_memory;

        let (immutable, mutable) = (
            repository.immutable_store(),
            repository.mutable_store.clone(),
        );
        let writer = in_memory::repository_in(immutable, mutable, repository.id);
        let state = State::new();
        let mut files = Vec::with_capacity(count);
        for index in 0..count {
            let name = format!("f{index}.bin");
            let file = in_memory::file(&name);
            let node = in_memory::add(&state, writer.clone(), ROOT_NODE, file, &name).await;
            files.push((file.address.context, node));
        }
        files.sort_unstable();
        let revision = in_memory::commit(&writer, &state, Hash::default(), branch).await;
        (files, revision)
    }

    /// A `Query` naming a scope lists, through the `held` index on `DynamoDB`, the held locks of
    /// that scope in the request's repository, each naming the scope: not another scope's, not a
    /// reservation, and not a lock of the same scope id in another repository. A `Query` naming
    /// nothing lists the repository's held locks.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_query_lists_one_scope_s_held_locks_through_the_held_index()
    -> Result<(), Box<dyn Error>> {
        let store = fresh_store("causal-query").await?;
        let repository = RepositoryId::from(uuid::Uuid::new_v4());
        let elsewhere = RepositoryId::from(uuid::Uuid::new_v4());
        let [listed_scope, other_scope, branch] = std::array::from_fn(|_| random_context());
        let lock = async |repository: RepositoryId, scope: Context, confirm: bool| {
            let file = random_context();
            let (transaction, key) =
                reserve_file(&store, repository, scope, branch, "alice", file).await;
            if confirm {
                confirm_file(&store, transaction, key).await;
            }
            file
        };
        let mut in_scope = Vec::new();
        for _ in 0..3 {
            in_scope.push((lock(repository, listed_scope, true).await, listed_scope));
        }
        let in_other = (lock(repository, other_scope, true).await, other_scope);
        lock(repository, listed_scope, false).await;
        lock(elsewhere, listed_scope, true).await;
        in_scope.sort();

        let service = service_over(&store, Arc::new(AllowAllRepositoryAuthorizer)).await;
        let by_scope = QueryRequest {
            scope_id: listed_scope.data().to_vec().into(),
            ..Default::default()
        };
        assert_eq!(query_files(&service, repository, by_scope).await?, in_scope);
        let mut everything = in_scope.clone();
        everything.push(in_other);
        everything.sort();
        assert_eq!(
            query_files(&service, repository, QueryRequest::default()).await?,
            everything
        );
        Ok(())
    }

    /// A `Status` over `DynamoDB` answers when a held lock expires and when a reservation lapses,
    /// each as the store records it, and no expiry for a file without a lock.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_status_answers_when_a_held_lock_and_a_reservation_expire()
    -> Result<(), Box<dyn Error>> {
        use futures::TryStreamExt;
        use lore_proto::lore::lock::v1::StatusRequest;

        let store = fresh_store("causal-status").await?;
        let repository = RepositoryId::from(uuid::Uuid::new_v4());
        let [scope, branch, held, reserved, free] = std::array::from_fn(|_| random_context());
        let (transaction, held_key) =
            reserve_file(&store, repository, scope, branch, "alice", held).await;
        confirm_file(&store, transaction, held_key).await;
        let (_, reserved_key) =
            reserve_file(&store, repository, scope, branch, "alice", reserved).await;
        let recorded: Vec<u64> = store
            .holders(&[held_key, reserved_key])
            .await?
            .into_iter()
            .map(|holder| holder.expect("each file is locked").expires_at)
            .collect();
        assert!(recorded[1] < recorded[0]);

        let service = service_over(&store, Arc::new(AllowAllRepositoryAuthorizer)).await;
        let mut request = tonic::Request::new(futures::stream::iter([Ok(StatusRequest {
            scope_id: scope.data().to_vec().into(),
            file_ids: [held, reserved, free]
                .map(|file| file.data().to_vec().into())
                .into(),
        })]));
        request.metadata_mut().insert_bin(
            lore_transport::grpc::REPOSITORY_ID_KEY,
            tonic::metadata::BinaryMetadataValue::from_bytes(repository.data()),
        );
        let answered: Vec<(bool, u64)> = service
            .status_from(request)
            .await?
            .into_inner()
            .map_ok(|answer| (answer.confirmed, answer.expires_at))
            .try_collect()
            .await?;
        assert_eq!(
            answered,
            [(true, recorded[0]), (false, recorded[1]), (false, 0)]
        );
        Ok(())
    }

    /// The files a force-release through `service` of `request`, in `repository`, answers
    /// released, sorted.
    async fn force_released_files(
        service: &lore_server::grpc::causal_lock::LoreCausalLockService,
        repository: RepositoryId,
        request: lore_proto::lore::lock::v1::ForceReleaseRequest,
    ) -> Result<Vec<Context>, Box<dyn Error>> {
        use futures::StreamExt;
        use lore_server::auth::jwt::AuthorizationToken;
        use lore_server::authnz::repository_authorizer::RawToken;

        let mut request = tonic::Request::new(request);
        request.metadata_mut().insert_bin(
            lore_transport::grpc::REPOSITORY_ID_KEY,
            tonic::metadata::BinaryMetadataValue::from_bytes(repository.data()),
        );
        request.extensions_mut().insert(AuthorizationToken {
            user_id: "admin".into(),
            ..Default::default()
        });
        request
            .extensions_mut()
            .insert(RawToken("raw.jwt".to_string()));
        let mut answers = service.force_release(request).await?.into_inner();
        let mut released = Vec::new();
        while let Some(answer) = answers.next().await {
            released.extend(answer?.file_ids.iter().map(|file| Context::from(&file[..])));
        }
        released.sort();
        Ok(released)
    }

    /// A force-release of file ids on `DynamoDB` that names a branch releases a file's lock only
    /// while that branch holds it, one that names an owner only while it is held for that user,
    /// and one that names both only while both hold: each lock that fails its condition stays held
    /// and is in no answer.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_force_release_of_file_ids_releases_only_what_its_branch_and_owner_hold()
    -> Result<(), Box<dyn Error>> {
        use lore_proto::lore::lock::v1::ForceReleaseRequest;
        use lore_server::authnz::global_grants_authorizer::GlobalGrantsAuthorizer;
        use lore_server::authnz::repository_authorizer::Action;

        let store = fresh_store("causal-force-files").await?;
        let repository = RepositoryId::from(uuid::Uuid::new_v4());
        let [scope, branch, other] = std::array::from_fn(|_| random_context());
        let lock = async |branch: Context, owner: &str| {
            let file = random_context();
            let (transaction, key) =
                reserve_file(&store, repository, scope, branch, owner, file).await;
            confirm_file(&store, transaction, key).await;
            (file, key)
        };
        let service = service_over(
            &store,
            Arc::new(GlobalGrantsAuthorizer::new(None, vec![Action::Admin])),
        )
        .await;
        let request =
            |files: &[Context], owner: &str, branch: Option<Context>| ForceReleaseRequest {
                scope_id: bytes::Bytes::copy_from_slice(scope.data()),
                file_ids: files
                    .iter()
                    .map(|file| bytes::Bytes::copy_from_slice(file.data()))
                    .collect(),
                owner: owner.into(),
                branch: branch
                    .map_or_default(|branch| bytes::Bytes::copy_from_slice(branch.data())),
            };

        let (mine, _) = lock(branch, "alice").await;
        let (moved, moved_key) = lock(other, "alice").await;
        let released = force_released_files(
            &service,
            repository,
            request(&[mine, moved], "", Some(branch)),
        )
        .await?;
        assert_eq!(released, [mine]);
        assert_eq!(
            store.holders(&[moved_key]).await?[0]
                .as_ref()
                .map(|holder| holder.branch),
            Some(other)
        );

        for branch in [None, Some(branch)] {
            let (alice, _) = lock(branch.unwrap_or(other), "alice").await;
            let (bob, bob_key) = lock(branch.unwrap_or(other), "bob").await;
            let released = force_released_files(
                &service,
                repository,
                request(&[alice, bob], "alice", branch),
            )
            .await?;
            assert_eq!(released, [alice], "{branch:?}");
            assert_eq!(
                store.holders(&[bob_key]).await?[0]
                    .as_ref()
                    .map(|holder| holder.owner.to_string())
                    .as_deref(),
                Some("bob"),
                "{branch:?}"
            );
        }
        Ok(())
    }

    /// An owner-wide `ForceRelease` on `DynamoDB`, whose `held` listing comes in no set order of
    /// scope, releases every lock the user holds and none of another user's, and answers one
    /// scope a message: the user's locks in two scopes come back as two answers, each naming its
    /// scope, the file held in both scopes once in each.
    #[tokio::test(flavor = "multi_thread")]
    async fn an_owner_wide_force_release_answers_one_scope_a_message() -> Result<(), Box<dyn Error>>
    {
        use futures::StreamExt;
        use lore_proto::lore::lock::v1::ForceReleaseRequest;
        use lore_server::auth::jwt::AuthorizationToken;
        use lore_server::authnz::global_grants_authorizer::GlobalGrantsAuthorizer;
        use lore_server::authnz::repository_authorizer::Action;
        use lore_server::authnz::repository_authorizer::RawToken;

        let store = fresh_store("causal-force").await?;
        let repository = RepositoryId::from(uuid::Uuid::new_v4());
        let [first, second, branch] = std::array::from_fn(|_| random_context());
        let lock = async |scope: Context, owner: &str, file: Context| {
            let (transaction, key) =
                reserve_file(&store, repository, scope, branch, owner, file).await;
            confirm_file(&store, transaction, key).await;
            key
        };
        let shared_file = random_context();
        let mut expected = Vec::new();
        for scope in [first, second] {
            let mut files = vec![shared_file];
            files.extend((0..20).map(|_| random_context()));
            for file in &files {
                lock(scope, "alice", *file).await;
            }
            files.sort();
            expected.push((scope, files));
        }
        expected.sort();
        let kept = lock(first, "bob", random_context()).await;

        let service = service_over(
            &store,
            Arc::new(GlobalGrantsAuthorizer::new(None, vec![Action::Admin])),
        )
        .await;
        let mut request = tonic::Request::new(ForceReleaseRequest {
            owner: "alice".into(),
            ..Default::default()
        });
        request.metadata_mut().insert_bin(
            lore_transport::grpc::REPOSITORY_ID_KEY,
            tonic::metadata::BinaryMetadataValue::from_bytes(repository.data()),
        );
        request.extensions_mut().insert(AuthorizationToken {
            user_id: "admin".into(),
            ..Default::default()
        });
        request
            .extensions_mut()
            .insert(RawToken("raw.jwt".to_string()));
        let mut answers = service.force_release(request).await?.into_inner();
        let mut released = Vec::new();
        while let Some(answer) = answers.next().await {
            let answer = answer?;
            let mut files: Vec<Context> = answer
                .file_ids
                .iter()
                .map(|file| Context::from(&file[..]))
                .collect();
            files.sort();
            released.push((Context::from(&answer.scope_id[..]), files));
        }
        released.sort();
        assert_eq!(released, expected);
        assert!(
            store.holders(&[kept]).await?[0].is_some(),
            "another user's lock stays"
        );
        Ok(())
    }
}
