// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
//! Measures the syscall pool under contention, on a pool of 16 threads built directly, one run per
//! process.
//!
//! `contention <short|blocking> [submitters] [seconds]`: many async submitters, each awaiting one
//! job at a time. A short job does nothing, and a blocking job sleeps 200 µs. Reports jobs per
//! second, the latency from submission to completion, and the process's CPU time per job.
//!
//! `priority [queued]`: fills the pool with `queued` blocking jobs of 1 ms, then submits one probe
//! job at top priority every 50 ms while the queue is deep, and reports how long each probe waited
//! before it started.
//!
//! `jobs [count] [submitters]`: submits `count` jobs that do nothing, split between `submitters`
//! async submitters that each await one job at a time, one by default, and reports the time per
//! job. Run under an allocation counter, the difference between two counts gives the allocations
//! per job.
//!
//! `cargo run --release -p lore-io --example pool-contention -- contention short 256`

#[allow(unused_extern_crates)]
extern crate lore_base;

#[path = "support/process_cpu.rs"]
mod process_cpu;

use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;
use std::time::Duration;
use std::time::Instant;

use lore_io::pool::SyscallPool;
use process_cpu::process_cpu;

const THREADS: usize = 16;

/// The CPU line of a run that started at `start`, or why there is none.
fn cpu_since(start: Option<(f64, f64)>, jobs: u64) -> String {
    match (start, process_cpu()) {
        (Some((user_start, system_start)), Some((user, system))) => format!(
            "cpu user {:.2} s sys {:.2} s = {:.2} us/job",
            user - user_start,
            system - system_start,
            (user - user_start + system - system_start) * 1e6 / jobs.max(1) as f64
        ),
        _ => "cpu n/a".to_string(),
    }
}

fn percentile(sorted: &[u64], fraction: f64) -> u64 {
    if sorted.is_empty() {
        return 0;
    }
    sorted[((sorted.len() - 1) as f64 * fraction).round() as usize]
}

/// Runs `submitters` tasks for `seconds`, each submitting a job that sleeps for `hold`, where it
/// is not zero, and awaiting it.
fn contention(hold: Duration, submitters: usize, seconds: u64) {
    let pool = Arc::new(SyscallPool::new(THREADS));
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(8)
        .enable_all()
        .build()
        .expect("a runtime");
    let stop = Arc::new(AtomicBool::new(false));
    let done = Arc::new(AtomicU64::new(0));
    let cpu_start = process_cpu();
    let began = Instant::now();
    let mut latencies: Vec<u64> = runtime.block_on(async {
        let tasks: Vec<_> = (0..submitters)
            .map(|_| {
                let pool = Arc::clone(&pool);
                let stop = Arc::clone(&stop);
                let done = Arc::clone(&done);
                lore_base::lore_spawn!(async move {
                    let mut latencies = Vec::with_capacity(1 << 16);
                    while !stop.load(Ordering::Relaxed) {
                        let submitted = Instant::now();
                        pool.submit_write(move || {
                            if !hold.is_zero() {
                                std::thread::sleep(hold);
                            }
                        })
                        .await;
                        latencies.push(submitted.elapsed().as_nanos() as u64);
                        done.fetch_add(1, Ordering::Relaxed);
                    }
                    latencies
                })
            })
            .collect();
        tokio::time::sleep(Duration::from_secs(seconds)).await;
        stop.store(true, Ordering::Relaxed);
        let mut all = Vec::new();
        for task in tasks {
            all.extend(task.await.expect("a submitter"));
        }
        all
    });
    let elapsed = began.elapsed();
    latencies.sort_unstable();
    let jobs = done.load(Ordering::Relaxed);
    let stats = pool.stats();
    println!(
        "jobs {jobs} in {:.2} s = {:.0} jobs/s; latency us p50 {:.1} p90 {:.1} p99 {:.1} p99.9 {:.1} max {:.1}; {}; pool threads hw {} queue hw {} saturated {}",
        elapsed.as_secs_f64(),
        jobs as f64 / elapsed.as_secs_f64(),
        percentile(&latencies, 0.5) as f64 / 1e3,
        percentile(&latencies, 0.9) as f64 / 1e3,
        percentile(&latencies, 0.99) as f64 / 1e3,
        percentile(&latencies, 0.999) as f64 / 1e3,
        latencies.last().copied().unwrap_or(0) as f64 / 1e3,
        cpu_since(cpu_start, jobs),
        stats.threads_high_water,
        stats.queue_high_water,
        stats.saturated,
    );
}

/// Fills the pool with `queued` jobs of 1 ms and probes it at top priority while the queue is
/// deep.
fn priority(queued: usize) {
    let pool = SyscallPool::new(THREADS);
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(4)
        .enable_all()
        .build()
        .expect("a runtime");
    runtime.block_on(async {
        let fill: Vec<_> = (0..queued)
            .map(|_| pool.submit_write(|| std::thread::sleep(Duration::from_millis(1))))
            .collect();
        let mut waits = Vec::new();
        loop {
            tokio::time::sleep(Duration::from_millis(50)).await;
            let depth = pool.stats().queued;
            if depth < THREADS * 4 {
                break;
            }
            let submitted = Instant::now();
            let started = lore_io::top_priority(async { pool.submit_write(Instant::now).await }).await;
            waits.push((depth, started.duration_since(submitted)));
        }
        for task in fill {
            task.await;
        }
        let mut micros: Vec<f64> = waits
            .iter()
            .map(|(_, wait)| wait.as_secs_f64() * 1e6)
            .collect();
        micros.sort_by(f64::total_cmp);
        println!(
            "probes {}; probe wait us min {:.0} median {:.0} max {:.0}; queue depth at the probes {}..{}",
            waits.len(),
            micros.first().copied().unwrap_or(0.0),
            micros.get(micros.len() / 2).copied().unwrap_or(0.0),
            micros.last().copied().unwrap_or(0.0),
            waits.iter().map(|(depth, _)| *depth).min().unwrap_or(0),
            waits.iter().map(|(depth, _)| *depth).max().unwrap_or(0),
        );
    });
}

/// Submits `count` jobs that do nothing from `submitters` tasks, each awaiting one job at a time:
/// on the thread that calls this where there is one submitter, else on a runtime of 8 workers.
fn jobs(count: u64, submitters: u64) {
    let pool = Arc::new(SyscallPool::new(THREADS));
    let runtime = if submitters == 1 {
        tokio::runtime::Builder::new_current_thread().build()
    } else {
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(8)
            .build()
    }
    .expect("a runtime");
    let began = Instant::now();
    runtime.block_on(async {
        let tasks: Vec<_> = (0..submitters)
            .map(|submitter| {
                let pool = Arc::clone(&pool);
                let share = count / submitters + u64::from(submitter < count % submitters);
                lore_base::lore_spawn!(async move {
                    for _ in 0..share {
                        pool.submit_write(|| ()).await;
                    }
                })
            })
            .collect();
        for task in tasks {
            task.await.expect("a submitter");
        }
    });
    let elapsed = began.elapsed();
    println!(
        "jobs {count} in {:.3} s = {:.2} us/job",
        elapsed.as_secs_f64(),
        elapsed.as_secs_f64() * 1e6 / count.max(1) as f64
    );
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let number = |index: usize, default: u64| {
        args.get(index)
            .map_or(default, |value| value.parse().expect("a whole number"))
    };
    match args.first().map(String::as_str) {
        Some("contention") => {
            let hold = match args.get(1).map(String::as_str) {
                Some("short") => Duration::ZERO,
                Some("blocking") => Duration::from_micros(200),
                other => panic!("unknown job {other:?}: short or blocking"),
            };
            contention(hold, number(2, 64) as usize, number(3, 5));
        }
        Some("priority") => priority(number(1, 20_000) as usize),
        Some("jobs") => jobs(number(1, 100_000), number(2, 1).max(1)),
        other => panic!("unknown mode {other:?}: contention, priority or jobs"),
    }
}
