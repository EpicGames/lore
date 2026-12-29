// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
//! The instrument recorder of `shared_read`'s tests, which the tests of other modules use too, in a
//! module of its own so a unit test binary that doesn't hold `util`'s tests declares it alone.

#![allow(dead_code)]

use lore_telemetry::InstrumentProvider;
use opentelemetry::metrics::Meter;
use opentelemetry::metrics::MeterProvider;
use opentelemetry_sdk::metrics::InMemoryMetricExporter;
use opentelemetry_sdk::metrics::PeriodicReader;
use opentelemetry_sdk::metrics::SdkMeterProvider;
use opentelemetry_sdk::metrics::data::AggregatedMetrics;
use opentelemetry_sdk::metrics::data::MetricData;

/// An instrument provider whose instruments a test collects. A clone records into the same
/// instruments.
#[derive(Clone)]
pub(crate) struct Recorder {
    provider: SdkMeterProvider,
    exporter: InMemoryMetricExporter,
}

impl InstrumentProvider for Recorder {
    fn namespace(&self) -> &'static str {
        "test"
    }

    fn meter(&self) -> Meter {
        self.provider.meter("shared_read_test")
    }
}

impl Recorder {
    pub(crate) fn new() -> Self {
        let exporter = InMemoryMetricExporter::default();
        let provider = SdkMeterProvider::builder()
            .with_reader(PeriodicReader::builder(exporter.clone()).build())
            .build();
        Self { provider, exporter }
    }

    /// The value of each data point of the counter `name`, by its `key` label, sorted, and none
    /// where nothing was counted.
    pub(crate) fn counter_by(&self, name: &str, key: &str) -> Vec<(String, u64)> {
        let mut points = self
            .collected(name, |data| match data {
                AggregatedMetrics::U64(MetricData::Sum(sum)) => sum
                    .data_points()
                    .map(|point| (label(point.attributes(), key), point.value()))
                    .collect::<Vec<_>>(),
                other => panic!("{name} is not a u64 sum: {other:?}"),
            })
            .unwrap_or_default();
        points.sort();
        points
    }

    /// The value of the unlabelled counter `name`.
    pub(crate) fn counter(&self, name: &str) -> u64 {
        self.collect(name, |data| match data {
            AggregatedMetrics::U64(MetricData::Sum(sum)) => {
                sum.data_points().map(|point| point.value()).sum()
            }
            other => panic!("{name} is not a u64 sum: {other:?}"),
        })
    }

    /// The number of values the f64 histogram `name` recorded.
    pub(crate) fn histogram_count(&self, name: &str) -> u64 {
        self.collect(name, |data| match data {
            AggregatedMetrics::F64(MetricData::Histogram(histogram)) => {
                histogram.data_points().map(|point| point.count()).sum()
            }
            other => panic!("{name} is not an f64 histogram: {other:?}"),
        })
    }

    /// The value of the unlabelled u64 gauge `name`.
    pub(crate) fn gauge(&self, name: &str) -> u64 {
        self.collect(name, |data| match data {
            AggregatedMetrics::U64(MetricData::Gauge(gauge)) => gauge
                .data_points()
                .map(|point| point.value())
                .next()
                .unwrap_or_else(|| panic!("{name} has no data point")),
            other => panic!("{name} is not a u64 gauge: {other:?}"),
        })
    }

    /// The number of values the f64 histogram `name` recorded with the attribute `key` set to
    /// `value`.
    pub(crate) fn histogram_count_where(&self, name: &str, key: &str, value: &str) -> u64 {
        self.collect(name, |data| match data {
            AggregatedMetrics::F64(MetricData::Histogram(histogram)) => histogram
                .data_points()
                .filter(|point| {
                    point.attributes().any(|attribute| {
                        attribute.key.as_str() == key && attribute.value.as_str() == value
                    })
                })
                .map(|point| point.count())
                .sum(),
            other => panic!("{name} is not an f64 histogram: {other:?}"),
        })
    }

    /// The sum of the values the f64 histogram `name` recorded with the attribute `key` set to
    /// `value`.
    pub(crate) fn histogram_sum_where(&self, name: &str, key: &str, value: &str) -> f64 {
        self.collect(name, |data| match data {
            AggregatedMetrics::F64(MetricData::Histogram(histogram)) => histogram
                .data_points()
                .filter(|point| {
                    point.attributes().any(|attribute| {
                        attribute.key.as_str() == key && attribute.value.as_str() == value
                    })
                })
                .map(|point| point.sum())
                .sum(),
            other => panic!("{name} is not an f64 histogram: {other:?}"),
        })
    }

    /// The number of values the u64 histogram `name` recorded, by its `key` label, sorted, and
    /// none where nothing was recorded.
    pub(crate) fn length_count_by(&self, name: &str, key: &str) -> Vec<(String, u64)> {
        let mut points = self
            .collected(name, |data| match data {
                AggregatedMetrics::U64(MetricData::Histogram(histogram)) => histogram
                    .data_points()
                    .map(|point| (label(point.attributes(), key), point.count()))
                    .collect::<Vec<_>>(),
                other => panic!("{name} is not a u64 histogram: {other:?}"),
            })
            .unwrap_or_default();
        points.sort();
        points
    }

    fn collect<T>(&self, name: &str, read: impl FnOnce(&AggregatedMetrics) -> T) -> T {
        self.collected(name, read)
            .unwrap_or_else(|| panic!("no {name} metric was exported"))
    }

    /// What `read` reads of the metric `name`, `None` where no such metric was exported.
    fn collected<T>(&self, name: &str, read: impl FnOnce(&AggregatedMetrics) -> T) -> Option<T> {
        self.provider.force_flush().expect("flush metrics");
        let snapshots = self
            .exporter
            .get_finished_metrics()
            .expect("exported metrics");
        let metric = snapshots
            .last()?
            .scope_metrics()
            .flat_map(|scope| scope.metrics())
            .find(|metric| metric.name() == name)?;
        Some(read(metric.data()))
    }
}

/// The value of the attribute `key` among `attributes`, empty where none is `key`.
fn label<'a>(
    mut attributes: impl Iterator<Item = &'a opentelemetry::KeyValue>,
    key: &str,
) -> String {
    attributes
        .find(|attribute| attribute.key.as_str() == key)
        .map_or_else(String::new, |attribute| attribute.value.to_string())
}
