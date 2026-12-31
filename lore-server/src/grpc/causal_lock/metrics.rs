// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
//! The instruments of the causal lock service's acquisitions, in the causal lock store's
//! namespace, `lore.causal_lock`.

use std::time::Duration;

use lore_proto::lore::lock::v1::Outcome;
use lore_revision::revision::caught_up::Relation;
use lore_telemetry::InstrumentProvider;
use opentelemetry::KeyValue;
use opentelemetry::metrics::Counter;
use opentelemetry::metrics::Histogram;
use opentelemetry::metrics::UpDownCounter;

/// The lock service that asked for an acquisition.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Surface {
    /// The causal lock service, through an `Acquire` stream.
    Causal,
    /// The original lock service, through a call inside the server.
    Original,
}

impl Surface {
    /// The `surface` attribute of the service's acquisitions.
    fn attribute(self) -> KeyValue {
        KeyValue::new(
            "surface",
            match self {
                Self::Causal => "lore.lock.v1",
                Self::Original => "urc.lock",
            },
        )
    }

    /// The attributes of a sample of an instrument that names the surface only of another service's
    /// acquisitions than the causal lock service's: `attributes`, whose last is
    /// [`Self::attribute`], or those before it.
    fn named(self, attributes: &[KeyValue]) -> &[KeyValue] {
        match self {
            Self::Causal => &attributes[..attributes.len() - 1],
            Self::Original => attributes,
        }
    }
}

/// How an acquisition transaction ended, the `outcome` of its `acquire.transaction` sample.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TransactionEnd {
    /// It confirmed.
    Confirmed,
    /// It reserved its entries and stopped there, as asked.
    Reserved,
    /// It ended without confirming: the client closed the stream, the stream failed, or the call that
    /// drove it was refused or failed.
    Cancelled,
    /// The server's shutdown ended the stream, recorded as `cancelled`.
    ShutDown,
    /// Neither side sent a message for the idle timeout, the transaction couldn't reserve its
    /// entries within its deadline and the store failed none of its last round's reservations, or a
    /// call's reservation ran out, was released, or was too close to its end to confirm.
    TimedOut,
    /// A file the transaction reserved or moves the lock of changed on the branch before the confirm.
    BranchMoved,
    /// An entry's file id didn't sort above the previous entry's.
    OrderRejected,
    /// The stream would pass the cap on the entries one stream takes.
    EntryCapRefused,
    /// The server ran as many streams as it takes at once when the stream opened.
    StreamCapRefused,
    /// The server ran as many calls as it takes at once until the call's deadline.
    NoPlace,
}

impl TransactionEnd {
    fn name(self) -> &'static str {
        match self {
            Self::Confirmed => "confirmed",
            Self::Reserved => "reserved",
            Self::Cancelled | Self::ShutDown => "cancelled",
            Self::TimedOut => "timed_out",
            Self::BranchMoved => "branch_moved",
            Self::OrderRejected => "order_rejected",
            Self::EntryCapRefused | Self::StreamCapRefused | Self::NoPlace => "cap_refused",
        }
    }

    /// The `transaction` sample's attributes: the surface and the outcome, and for a refusal at
    /// a cap, which cap refused it.
    fn attributes(self, surface: Surface) -> Vec<KeyValue> {
        let mut attributes = vec![surface.attribute(), KeyValue::new("outcome", self.name())];
        match self {
            Self::EntryCapRefused => attributes.push(KeyValue::new("cap", "entries")),
            Self::StreamCapRefused => attributes.push(KeyValue::new("cap", "streams")),
            Self::NoPlace => attributes.push(KeyValue::new("cap", "calls")),
            Self::Confirmed
            | Self::Reserved
            | Self::Cancelled
            | Self::ShutDown
            | Self::TimedOut
            | Self::BranchMoved
            | Self::OrderRejected => {}
        }
        attributes
    }
}

/// The name of an outcome, as the `outcome` attribute carries it.
fn outcome_name(outcome: Outcome) -> &'static str {
    match outcome {
        Outcome::Granted => "granted",
        Outcome::Contention => "contention",
        Outcome::ChainBehind => "chain_behind",
        Outcome::NotInBranch => "not_in_branch",
        Outcome::NotUnmergeable => "not_unmergeable",
        Outcome::Indeterminate => "indeterminate",
    }
}

/// The outcomes an acquisition counts, in the order of [`Tally::outcomes`].
const OUTCOMES: [Outcome; 6] = [
    Outcome::Granted,
    Outcome::Contention,
    Outcome::ChainBehind,
    Outcome::NotInBranch,
    Outcome::NotUnmergeable,
    Outcome::Indeterminate,
];

/// The bucket of an entry count, as the `entries` attribute of `acquire.latency` and
/// `acquire.stream_duration` carries it: the smallest power of ten at or above it, and 100,000
/// for any count above 10,000.
fn entries_bucket(entries: usize) -> &'static str {
    match entries {
        0..=1 => "1",
        2..=10 => "10",
        11..=100 => "100",
        101..=1_000 => "1000",
        1_001..=10_000 => "10000",
        _ => "100000",
    }
}

/// What one acquisition stream counts before it records it, so that the entries it decides
/// record nothing one by one in the instruments whose attributes name the stream's scope.
#[derive(Debug, Default)]
pub struct Tally {
    /// Each result sent, by outcome, in the order of [`OUTCOMES`].
    outcomes: [u64; OUTCOMES.len()],
    /// Entries granted under advisory chain enforcement that strict enforcement denies: behind,
    /// then indeterminate.
    advisory: [u64; 2],
    /// Entries granted past `INDETERMINATE` by the override: for the caller, then for a user
    /// `Open.owner` named.
    overrides: [u64; 2],
}

impl Tally {
    /// Counts one result sent with `outcome`.
    pub fn result(&mut self, outcome: Outcome) {
        if let Some(at) = OUTCOMES.iter().position(|counted| *counted == outcome) {
            self.outcomes[at] += 1;
        }
    }

    /// Counts one entry granted under advisory chain enforcement where strict enforcement
    /// answers `strict`, `CHAIN_BEHIND` or `INDETERMINATE`.
    pub fn advisory(&mut self, strict: Outcome) {
        self.advisory[usize::from(strict == Outcome::Indeterminate)] += 1;
    }

    /// Counts one entry granted past `INDETERMINATE` by the override, for a user `Open.owner`
    /// named where `named_owner`.
    pub fn override_indeterminate(&mut self, named_owner: bool) {
        self.overrides[usize::from(named_owner)] += 1;
    }
}

/// The instruments of the acquisitions, built once per service. Each sample names the [`Surface`]
/// that asked for the acquisition: in `acquire.outcome`, `acquire.latency`, `acquire.batch_size` and
/// `acquire.transaction` always, and in the others where it isn't the causal lock service.
#[derive(Clone)]
pub struct AcquireMetrics {
    outcome: Counter<u64>,
    latency: Histogram<f64>,
    batch_size: Histogram<u64>,
    relation: Histogram<u64>,
    transaction: Histogram<u64>,
    stream_duration: Histogram<f64>,
    entries_open: UpDownCounter<i64>,
    override_indeterminate: Counter<u64>,
    advisory_allowed: Counter<u64>,
    moved: Counter<u64>,
}

impl AcquireMetrics {
    /// The instruments `acquire.outcome`, `acquire.latency`, `acquire.batch_size`,
    /// `acquire.relation`, `acquire.transaction`, `acquire.stream_duration`,
    /// `acquire.entries_open`, `acquire.override_indeterminate`, `advisory.allowed` and `lock.moved`
    /// in the namespace of `provider`.
    pub fn new(provider: &impl InstrumentProvider) -> Self {
        let counts = vec![
            1., 10., 100., 1_000., 5_000., 10_000., 25_000., 50_000., 100_000.,
        ];
        Self {
            outcome: provider.counter("acquire.outcome"),
            latency: provider.latency_histogram_ms("acquire.latency"),
            batch_size: provider.length_histogram("acquire.batch_size", counts.clone()),
            relation: provider
                .length_histogram("acquire.relation", vec![0., 1., 2., 4., 8., 16., 32., 64.]),
            transaction: provider.length_histogram("acquire.transaction", counts),
            stream_duration: provider.latency_histogram_ms("acquire.stream_duration"),
            entries_open: provider
                .meter()
                .i64_up_down_counter(provider.scope_name("acquire.entries_open"))
                .build(),
            override_indeterminate: provider.counter("acquire.override_indeterminate"),
            advisory_allowed: provider.counter("advisory.allowed"),
            moved: provider.counter("lock.moved"),
        }
    }

    /// Records one reservation round: `entries` entries reserved and decided in `elapsed`.
    pub fn batch(&self, surface: Surface, entries: usize, elapsed: Duration) {
        self.batch_size
            .record(entries as u64, &[surface.attribute()]);
        self.latency.record(
            elapsed.as_secs_f64() * 1_000.0,
            &[
                surface.attribute(),
                KeyValue::new("entries", entries_bucket(entries)),
            ],
        );
    }

    /// Records the relation the caught-up check found for one entry, with its hops.
    pub fn relation(&self, surface: Surface, relation: Relation) {
        let (name, hops) = match relation {
            Relation::CaughtUp => ("caught_up", 0),
            Relation::CarriesDelete => ("carries_delete", 0),
            Relation::Ahead { hops } => ("ahead", hops),
            Relation::Behind { hops } => ("behind", hops),
            Relation::Indeterminate { hops } => ("indeterminate", hops),
            Relation::NotInBranch => ("not_in_branch", 0),
        };
        let attributes = [KeyValue::new("relation", name), surface.attribute()];
        self.relation
            .record(u64::from(hops), surface.named(&attributes));
    }

    /// Adds `change` to the unconfirmed reservations of the live acquisitions.
    pub fn entries_open(&self, surface: Surface, change: i64) {
        if change != 0 {
            self.entries_open
                .add(change, surface.named(&[surface.attribute()]));
        }
    }

    /// Records `locks` locks a confirm moved to another branch, of which `unconcluded` left an edit
    /// unconcluded on the branch they moved from.
    pub fn moved(&self, locks: usize, unconcluded: usize) {
        self.count_moves("moved", locks, unconcluded);
    }

    /// Records `locks` locks that didn't move, because the store didn't move them, the confirm of the
    /// reservations before them failed, or a stream that takes no new lock found the source branch
    /// not holding them, of which `unconcluded` have an edit left unconcluded there.
    pub fn not_moved(&self, locks: usize, unconcluded: usize) {
        self.count_moves("not_moved", locks, unconcluded);
    }

    /// Records `locks` locks under `outcome`, of which `unconcluded` have an unconcluded edit: one
    /// count for each value of `source_unconcluded` that has any.
    fn count_moves(&self, outcome: &'static str, locks: usize, unconcluded: usize) {
        for (source_unconcluded, count) in [(true, unconcluded), (false, locks - unconcluded)] {
            if count > 0 {
                self.moved.add(
                    count as u64,
                    &[
                        KeyValue::new("outcome", outcome),
                        KeyValue::new("source_unconcluded", source_unconcluded),
                    ],
                );
            }
        }
    }

    /// Records an acquisition refused before it began as `end`, a refusal at a cap, for `entries`
    /// entries: the count a stream's `Open` declared, and none for a call without a place, which has
    /// resolved none.
    pub fn refused(&self, surface: Surface, end: TransactionEnd, entries: usize) {
        self.transaction
            .record(entries as u64, &end.attributes(surface));
    }

    /// Records the end of one acquisition of `entries` entries in `scope`, open for `open`, and what
    /// it counted in `tally`. Takes `scope` as the value of the scope's attribute.
    pub fn acquisition(
        &self,
        surface: Surface,
        scope: String,
        end: TransactionEnd,
        entries: usize,
        open: Duration,
        tally: &Tally,
    ) {
        self.transaction
            .record(entries as u64, &end.attributes(surface));
        self.stream_duration.record(
            open.as_secs_f64() * 1_000.0,
            surface.named(&[
                KeyValue::new("entries", entries_bucket(entries)),
                surface.attribute(),
            ]),
        );
        if tally.outcomes.iter().any(|count| *count > 0) {
            let scope = KeyValue::new("scope", scope);
            for (outcome, count) in OUTCOMES.iter().zip(tally.outcomes) {
                if count > 0 {
                    self.outcome.add(
                        count,
                        &[
                            KeyValue::new("outcome", outcome_name(*outcome)),
                            surface.attribute(),
                            scope.clone(),
                        ],
                    );
                }
            }
        }
        for (strict, count) in [Outcome::ChainBehind, Outcome::Indeterminate]
            .into_iter()
            .zip(tally.advisory)
        {
            if count > 0 {
                self.advisory_allowed.add(
                    count,
                    surface.named(&[
                        KeyValue::new("axis", "chain"),
                        KeyValue::new("outcome", outcome_name(strict)),
                        surface.attribute(),
                    ]),
                );
            }
        }
        for (named_owner, count) in [false, true].into_iter().zip(tally.overrides) {
            if count > 0 {
                self.override_indeterminate.add(
                    count,
                    surface.named(&[
                        KeyValue::new("named_owner", named_owner),
                        surface.attribute(),
                    ]),
                );
            }
        }
    }
}
