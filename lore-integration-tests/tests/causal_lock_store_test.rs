// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
#[cfg(all(test, feature = "integration_tests"))]
mod causal_lock_store_tests {
    use std::error::Error;
    use std::sync::Arc;

    use async_trait::async_trait;
    use lore_aws::aws::item::AttributeValue;
    use lore_aws::aws::item::ByteStr;
    use lore_aws::aws::item::Item;
    use lore_aws::dynamodb::DynamoDb;
    use lore_aws::store::causal_lock_store::DynamoDbCausalLockStore;
    use lore_aws::store::causal_lock_store::KEY;
    use lore_base::types::Context;
    use lore_base::types::Hash;
    use lore_revision::lock::causal::CausalLockStore;
    use lore_revision::lock::causal::Chain;
    use lore_revision::lock::causal::Clock;
    use lore_revision::lock::causal::Conclusion;
    use lore_revision::lock::causal::Latest;
    use lore_revision::lock::causal::Lease;
    use lore_revision::lock::causal::Move;
    use lore_revision::lock::causal::OffProtocol;
    use lore_revision::lock::causal::Reservation;
    use lore_revision::lock::causal::Seed;
    use lore_revision::lock::causal::TransactionId;
    use lore_revision::lock::causal::entry_key;
    use lore_revision::lock::causal::metrics::CausalLockInstrumentProvider;
    use lore_revision::lock::causal::metrics::CausalLockMetrics;
    use lore_revision::lock::causal::suite::Harness;
    use lore_revision::lore::RepositoryId;
    use lore_server::plugins::LockStorePluginFactory;
    use lore_server::plugins::aws::AwsLockStorePluginFactory;

    use crate::common::aws_common::CAUSAL_LOCKS_TABLE_NAME;
    use crate::common::aws_common::DYNAMODB_ENDPOINT;
    use crate::common::aws_common::LOCKS_TABLE_NAME;
    use crate::common::aws_common::client_core;
    use crate::common::aws_common::create_causal_locks_table;
    use crate::common::aws_common::dynamodb_setup;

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
        let client = || async {
            dynamodb_setup(Vec::new())
                .await
                .expect("DynamoDB Local is reachable")
        };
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
            1
        );
        let mover = TransactionId::now();
        let moved = store
            .confirm_moves(
                mover,
                moved_to,
                &owner,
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
        assert_eq!(moved, 1);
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

    /// The plugin's configuration naming `table` as the causal table, on `DynamoDB` Local. The
    /// plugin takes its credentials from the environment, which the suite's CI job sets.
    fn plugin_config(table: &str) -> toml::Value {
        toml::from_str(&format!(
            "dynamodb_table = \"{LOCKS_TABLE_NAME}\"\n\
             causal_dynamodb_table = \"{table}\"\n\
             dynamodb_endpoint_url = \"{DYNAMODB_ENDPOINT}\"\n\
             dynamodb_region = \"us-east-1\""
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
        };

        assert_eq!(store.count().await?, 0);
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
}
