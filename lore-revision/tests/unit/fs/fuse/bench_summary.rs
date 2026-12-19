// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
//! Tests of the latency summaries and verdicts in `bench_stats`.
use std::time::Duration;

use crate::fs::fuse::bench_stats::Row;
use crate::fs::fuse::bench_stats::Summary;
use crate::fs::fuse::bench_stats::gb_per_s;
use crate::fs::fuse::bench_stats::percentile;
use crate::fs::fuse::bench_stats::render;
use crate::fs::fuse::bench_stats::within_factor;

#[test]
fn percentile_uses_nearest_rank() {
    let sorted: Vec<u64> = (1..=100).collect();
    assert_eq!(percentile(&sorted, 50.0), 50);
    assert_eq!(percentile(&sorted, 99.0), 99);
    assert_eq!(percentile(&sorted, 100.0), 100);
    assert_eq!(percentile(&[7], 99.0), 7);
    assert_eq!(percentile(&[], 50.0), 0);
}

#[test]
fn summary_sorts_and_reports_mean_and_max() {
    let mut samples = vec![30, 10, 20, 40];
    let summary = Summary::of(&mut samples);
    assert_eq!(samples, vec![10, 20, 30, 40]);
    assert_eq!(
        summary,
        Summary {
            count: 4,
            p50: 20,
            p99: 40,
            max: 40,
            mean: 25,
        }
    );
}

#[test]
fn gb_per_s_is_decimal() {
    let rate = gb_per_s(2_000_000_000, Duration::from_millis(500));
    assert!((rate - 4.0).abs() < 1e-9, "{rate}");
    assert_eq!(gb_per_s(1, Duration::ZERO), f64::INFINITY);
}

#[test]
fn render_marks_each_row_met_or_missed() {
    let table = render(&[
        Row {
            measure: "lookup p50".into(),
            value: "3 us".into(),
            target: "< 20 us".into(),
            met: true,
        },
        Row {
            measure: "read".into(),
            value: "1.0 GB/s".into(),
            target: ">= 2 GB/s".into(),
            met: false,
        },
    ]);
    let lines: Vec<&str> = table.lines().collect();
    assert_eq!(lines.len(), 4, "header, rule, two rows:\n{table}");
    assert!(lines[2].contains("lookup p50") && lines[2].ends_with("met"));
    assert!(lines[3].contains("read") && lines[3].ends_with("MISSED"));
    assert!(table.ends_with('\n'));
}

#[test]
fn within_factor_compares_ratio() {
    let base = Duration::from_micros(100);
    assert!(within_factor(base, Duration::from_micros(200), 2.0));
    assert!(!within_factor(base, Duration::from_micros(201), 2.0));
    assert!(within_factor(Duration::ZERO, Duration::ZERO, 2.0));
}
