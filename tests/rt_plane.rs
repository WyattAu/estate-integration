//! STAGED: the runtime introspection plane (rt-counters, rt-alloc, rt-proc)
//! is unpublished, so this file is not a cargo test target.
//!
//! TODO(publish): when rt-kit's crates are on crates.io, move this file to
//! `tests/rt_plane.rs`, add exact pins to Cargo.toml, and drop this header.
//! The publish plan is in `tests/staged/README.md`; note that the estate
//! rt-alloc cannot publish under its current name (taken by an unrelated
//! crate), so it needs a rename first.
//!
//! Composed flow: parsed procfs fixtures -> counter snapshots -> typed deltas
//! with restart/wrap integrity -> allocation rate and churn per work unit.

#![allow(clippy::expect_used, clippy::panic)]

use alloc_kit::Snapshot;
use rt_alloc_meter::{AllocRate, Churn, LiveSet, WorkUnit};
use rt_counters::{CounterDelta, CounterKind, CounterReading, DecreasePolicy, DeltaIntegrity};
use rt_proc::{PageFaults, ProcReadings, Rss};

#[test]
fn proc_snapshots_feed_counter_deltas_and_alloc_rates() {
    // Two /proc-shaped fixtures per source, two seconds apart.
    let rss0 = Rss::parse_status("VmHWM:\t 1200 kB\nVmRSS:\t 1000 kB\n").expect("rss t0");
    let rss1 = Rss::parse_status("VmHWM:\t 1600 kB\nVmRSS:\t 1500 kB\n").expect("rss t1");
    let faults0 =
        PageFaults::parse_stat("42 (worker) S 0 0 0 0 0 0 100 0 3 0 0 0 0 0 0").expect("faults t0");
    let faults1 =
        PageFaults::parse_stat("42 (worker) S 0 0 0 0 0 0 160 0 4 0 0 0 0 0 0").expect("faults t1");

    let t0 = 1_000_000_000u64;
    let t1 = 3_000_000_000u64;
    let snap0 = rss0
        .snapshot(t0)
        .merge(faults0.snapshot(t0))
        .expect("merge t0");
    let snap1 = rss1
        .snapshot(t1)
        .merge(faults1.snapshot(t1))
        .expect("merge t1");
    assert_eq!(snap0.readings(), 3, "rss + minor + major");
    assert_eq!(snap1.at_ns(), t1);

    let deltas: Vec<CounterDelta> = snap1.deltas_from(snap0, DecreasePolicy::Restart).collect();
    assert_eq!(deltas.len(), 3);
    let rss = deltas
        .iter()
        .find(|delta| delta.kind() == CounterKind::ResidentSet)
        .expect("rss delta");
    assert_eq!(rss.delta(), 500);
    assert_eq!(rss.elapsed_ns(), 2_000_000_000);
    assert_eq!(rss.rate_per_sec(), Some(250.0));
    assert_eq!(rss.integrity(), DeltaIntegrity::Monotonic);
    let faults = deltas
        .iter()
        .find(|delta| delta.kind() == CounterKind::MinorFaults)
        .expect("minor faults delta");
    assert_eq!(faults.delta(), 60);

    // A counter that goes backwards is a restart under one policy and a
    // u64 wrap under the other; the delta says which it assumed.
    let prev = CounterReading::new(CounterKind::SwapIn, 10, 0);
    let curr = CounterReading::new(CounterKind::SwapIn, 4, 5);
    let restarted = CounterDelta::between(prev, curr, DecreasePolicy::Restart).expect("restart");
    assert_eq!(
        (restarted.delta(), restarted.integrity()),
        (4, DeltaIntegrity::Restarted)
    );
    let wrapped = CounterDelta::between(prev, curr, DecreasePolicy::Wrap).expect("wrap");
    assert_eq!(
        (wrapped.delta(), wrapped.integrity()),
        (u64::MAX - 5, DeltaIntegrity::Wrapped)
    );

    // The same snapshot pair shape drives the allocation plane.
    let a0 = Snapshot {
        total_allocs: 10,
        live_allocs: 4,
        live_bytes: 100,
    };
    let a1 = Snapshot {
        total_allocs: 26,
        live_allocs: 6,
        live_bytes: 180,
    };
    let work = WorkUnit::new("request", 8);
    let rate = AllocRate::between(a0, a1, work);
    assert_eq!((rate.allocs(), rate.bytes()), (16, 80));
    assert_eq!(rate.allocs_per_unit(), Some(2.0));
    assert_eq!(rate.integrity(), DeltaIntegrity::Monotonic);

    let churn = Churn::between(a0, a1, work);
    assert_eq!(churn.frees(), 14, "16 allocations minus 2 net live");
    assert_eq!(churn.churn_per_unit(), Some(30.0 / 8.0));

    let live = LiveSet::from(a1).delta_from(LiveSet::from(a0));
    assert_eq!((live.allocs(), live.bytes()), (2, 80));

    // Zero-volume windows are marked, never divided by zero.
    let empty = AllocRate::between(a0, a0, WorkUnit::new("request", 0));
    assert_eq!(empty.rate_per_unit(), None);
}
