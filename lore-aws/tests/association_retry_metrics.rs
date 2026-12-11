// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
//! Tests the count of association writes retried by the AWS immutable store in a separate test
//! binary.
//!
//! The count is process-wide. Other tests in the unit test binary throttle association writes, so
//! they could change the count while this test reads it.

#[path = "unit/store/fake.rs"]
#[allow(
    dead_code,
    reason = "the unit binary's fake services, of which this binary uses a part"
)]
mod fake;

mod store {
    /// Creates an execution context for `user_id` for use with the fake's stores. The context
    /// dispatches no events.
    pub fn setup_execution(
        user_id: String,
    ) -> std::sync::Arc<lore_revision::interface::ExecutionContext> {
        std::sync::Arc::new(lore_revision::interface::ExecutionContext::new_server(
            lore_revision::interface::LoreGlobalArgs::default(),
            lore_revision::relay::EventDispatcher::no_dispatch(),
            user_id,
        ))
    }
}

use std::sync::LazyLock;

use lore_aws::store::immutable_store::FragmentState;
use lore_base::types::Address;
use lore_base::types::FragmentFlags;
use lore_base::types::Partition;
use lore_storage::ImmutableStore as _;
use lore_storage::immutable_store::CopyBehavior;
use opentelemetry::KeyValue;
use opentelemetry_sdk::metrics::InMemoryMetricExporter;
use opentelemetry_sdk::metrics::PeriodicReader;
use opentelemetry_sdk::metrics::SdkMeterProvider;
use opentelemetry_sdk::metrics::data::AggregatedMetrics;
use opentelemetry_sdk::metrics::data::MetricData;
use rand::random;

use crate::fake::*;

/// A meter provider whose measurements are read back.
struct Metrics {
    provider: SdkMeterProvider,
    exporter: InMemoryMetricExporter,
}

/// The meter provider of this binary, installed when first forced.
///
/// A counter binds to the current provider when created. This must be forced before creating the
/// store whose count the test reads.
static METRICS: LazyLock<Metrics> = LazyLock::new(|| {
    let exporter = InMemoryMetricExporter::default();
    let provider = SdkMeterProvider::builder()
        .with_reader(PeriodicReader::builder(exporter.clone()).build())
        .build();
    lore_telemetry::set_meter_provider(provider.clone());
    Metrics { provider, exporter }
});

/// Returns the number of association writes the store has retried for the operation `context`.
fn retried(context: &'static str) -> u64 {
    METRICS.provider.force_flush().expect("the metrics flush");
    let snapshots = METRICS
        .exporter
        .get_finished_metrics()
        .expect("the metrics export");
    let label = KeyValue::new("context", context);

    snapshots
        .last()
        .into_iter()
        .flat_map(|metrics| metrics.scope_metrics())
        .flat_map(|scope| scope.metrics())
        .filter(|metric| metric.name() == "urc.store.immutable.aws.retried_association_writes")
        .filter_map(|metric| match metric.data() {
            AggregatedMetrics::U64(MetricData::Sum(sum)) => Some(sum),
            _ => None,
        })
        .flat_map(|sum| sum.data_points())
        .filter(|point| point.attributes().any(|attribute| *attribute == label))
        .map(|point| point.value())
        .sum()
}

/// The steps stay in one test so they read the count in order. A second test in this binary could
/// change the count between reads.
#[tokio::test(start_paused = true)]
async fn a_retried_association_write_is_counted_once_under_its_operation() {
    LazyLock::force(&METRICS);
    let fake = Fake::default();
    let store = store(&fake).await;
    let partition: Partition = random();
    let address = Address {
        hash: random(),
        context: random(),
    };
    let (fragment, payload) = representation(FragmentFlags::PayloadCompressedZstd, 64, 256);
    let copy = || {
        store.clone().copy(
            partition,
            address,
            random(),
            random(),
            CopyBehavior::default(),
        )
    };

    fake.fail_once(Fault::AssociationWriteKeyRange);
    store
        .clone()
        .put(partition, address, fragment, Some(payload), false)
        .await
        .expect("the retry is accepted");
    assert_eq!(retried("put"), 1);

    copy().await.expect("the first attempt is accepted");
    assert_eq!(
        retried("copy"),
        0,
        "a write accepted at once is not counted"
    );

    fake.fail_once(Fault::AssociationWriteKeyRange);
    copy().await.expect("the retry is accepted");
    assert_eq!(retried("copy"), 1);

    fake.fail(Fault::AssociationWriteKeyRange);
    copy().await.expect_err("every attempt is refused");
    assert_eq!(
        retried("copy"),
        2,
        "a write retried several times is counted once"
    );

    let unretrying = store_retrying_association_writes(&fake, 0).await;
    unretrying
        .copy(
            partition,
            address,
            random(),
            random(),
            CopyBehavior::default(),
        )
        .await
        .expect_err("the throttle is reported");
    assert_eq!(
        retried("copy"),
        2,
        "a store configured with no retries counts none"
    );

    fake.obliterate_during_association_throttle(address.hash, FragmentState::Obliterating);
    copy().await.expect_err("the content is being obliterated");
    assert_eq!(
        retried("copy"),
        2,
        "a write abandoned before its first retry is not counted"
    );
    assert_eq!(retried("put"), 1);
}
