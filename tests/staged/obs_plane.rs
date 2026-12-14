//! STAGED: the observability plane (obs-sample, obs-window, obs-slo,
//! obs-journey) is unpublished, so this file is not a cargo test target.
//!
//! TODO(publish): when obs-kit's crates are on crates.io, move this file to
//! `tests/obs_plane.rs`, add exact pins to Cargo.toml, and drop this header.
//! The publish plan is in `tests/staged/README.md`.
//!
//! Composed flow: recorded samples -> time buckets -> threshold violations ->
//! SLO budget ledger -> multi-window burn policy, plus the journey phase
//! split merged across shards.

use obs_journey::{journey_read, Span};
use obs_sample::{Sample, SampleRing};
use obs_slo::{
    budget_read, multi_window_read, BudgetLedger, BurnCondition, MultiWindowPolicy, Slo, WindowRead,
};
use obs_window::{bucket_reads, violation_reads, BucketSpan};

const SECOND_NS: u64 = 1_000_000_000;

#[test]
fn samples_bucket_into_slo_budget_and_multiwindow_burn() {
    // Three one-second buckets, twelve samples each; the last bucket holds
    // three samples over the 100 ns threshold.
    let mut ring = SampleRing::<36>::new();
    for bucket in 0..3u64 {
        for i in 0..12u64 {
            let ns = bucket * SECOND_NS + i * SECOND_NS / 12;
            let value = if bucket == 2 && i < 3 {
                250.0
            } else {
                40.0 + i as f64
            };
            ring.push(Sample::new(ns, value));
        }
    }
    assert_eq!(ring.len(), 36);

    let span = BucketSpan::new(SECOND_NS);
    let buckets = bucket_reads(&ring, span);
    assert_eq!(buckets.len(), 3);
    assert_eq!(buckets.iter().map(|bucket| bucket.count).sum::<usize>(), 36);
    assert_eq!(buckets.first().map(|bucket| bucket.start_ns), Some(0));

    let violations = violation_reads(&ring, span, 100.0);
    assert_eq!(violations.len(), 3);
    assert_eq!(
        violations
            .iter()
            .map(|bucket| bucket.violations)
            .sum::<usize>(),
        3
    );
    assert_eq!(
        violations.get(2).and_then(|bucket| bucket.rate()),
        Some(0.25)
    );

    // Each violation bucket becomes one SLO window; the ledger replays them.
    let slo = Slo::new(0.9);
    let windows: Vec<WindowRead> = violations
        .iter()
        .map(|bucket| WindowRead::from_violation(bucket, span))
        .collect();
    assert_eq!(windows.iter().map(|window| window.total).sum::<usize>(), 36);

    let mut ledger = BudgetLedger::new(slo);
    for window in &windows {
        ledger.record(*window);
    }
    assert_eq!(ledger.windows(), 3);
    let budget = ledger.read();
    assert_eq!((budget.total, budget.consumed_bad), (36, 3));
    assert!(!budget.exhausted, "3 bad of 36 is inside a 10% budget");
    let fraction = budget.consumed_fraction.expect("budget fraction");
    assert!((fraction - 3.0 / 3.6).abs() < 1e-9);

    // The per-window read agrees with what the ledger accumulated for it.
    let last = budget_read(windows[2], slo);
    assert_eq!((last.total, last.consumed_bad), (12, 3));
    assert!(last.exhausted, "3 bad of 12 overspends a 10% budget");

    // Paired fast/slow policy over the same windows: both legs fire.
    let policy = MultiWindowPolicy::new(
        BurnCondition::new(2 * SECOND_NS, 1.0),
        BurnCondition::new(4 * SECOND_NS, 0.8),
    );
    let read = multi_window_read(&windows, slo, policy);
    assert_eq!(read.anchor_ns, 3 * SECOND_NS);
    assert_eq!((read.fast_total, read.fast_bad), (24, 3));
    assert_eq!((read.slow_total, read.slow_bad), (36, 3));
    let fast = read.fast_burn.expect("fast burn");
    assert!((fast - 1.25).abs() < 1e-9);
    let slow = read.slow_burn.expect("slow burn");
    assert!((slow - 3.0 / 3.6).abs() < 1e-9);
    assert!(read.firing);
}

#[test]
fn ring_window_selects_the_replayed_samples() {
    let mut ring = SampleRing::<6>::new();
    for (ns, value) in [
        (0, 10.0),
        (1, 20.0),
        (2, 500.0),
        (3, 30.0),
        (4, 600.0),
        (5, 40.0),
    ] {
        ring.push(Sample::new(ns, value));
    }
    let tail: Vec<Sample> = ring.window(2..=4).copied().collect();
    assert_eq!(tail.len(), 3);

    let span = BucketSpan::new(1);
    let violations = violation_reads(&tail, span, 100.0);
    assert_eq!(violations.len(), 3);
    assert_eq!(
        violations
            .iter()
            .filter(|bucket| bucket.violations == 1)
            .count(),
        2
    );
}

#[test]
fn journey_phase_split_merges_commutatively() {
    let spans = [
        Span::complete(1, 0, 200, 500),
        Span::complete(1, 1_000, 1_400, 2_000),
        Span::new(2, Some(10), None, Some(30)),
    ];
    let read = journey_read(&spans);
    assert_eq!(read.spans, 3);
    assert_eq!(read.splittable, 2);
    assert_eq!(read.unsplittable, 1);
    assert_eq!(read.regressed, 0);
    assert_eq!(read.queue_ns, Some(600));
    assert_eq!(read.service_ns, Some(900));
    assert_eq!(read.total_ns, Some(1_520));
    assert_eq!(read.mean_queue_ns(), Some(300.0));
    assert_eq!(read.mean_service_ns(), Some(450.0));

    let (head, tail) = spans.split_at(2);
    assert_eq!(journey_read(head).merge(journey_read(tail)), read);
}
