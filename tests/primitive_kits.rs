//! Kit composition round (A2): the Part 3 measurement/storage/arithmetic
//! kits, exact-pinned and exercised as a real user would combine them.
//!
//! The allocation-contract half of this round lives in
//! `tests/alloc_gate.rs`, which installs the tracking allocator as the
//! sole test in its own binary — global counters are process-wide, so
//! measurement and other tests must not share a process.

#![forbid(unsafe_code)]
#![allow(clippy::expect_used)]
#![allow(clippy::unwrap_used)]

use ds_ring::{SampleRing, SpscRing};
use type_fixed::{Fixed, Round};

/// ds-ring: the eviction-cursor pattern the A0 survey found duplicated 4x
/// across the estate, composed here through the released crate.
#[test]
fn sample_ring_eviction_and_spsc_drain() {
    let mut ring = SampleRing::<u64, 3>::new();
    for v in 1..=4_u64 {
        ring.push(v); // 4 evicts 1
    }
    let window: Vec<u64> = ring.iter().copied().collect();
    assert_eq!(window, vec![2, 3, 4]);
    assert_eq!(ring.last(), Some(&4));

    let queue = SpscRing::<u64, 4>::new();
    for v in 1..=3_u64 {
        assert_eq!(queue.try_push(v), None, "not full");
    }
    assert_eq!(queue.try_pop(), Some(1));
    assert_eq!(queue.try_pop(), Some(2));
    assert_eq!(queue.try_pop(), Some(3));
    assert_eq!(queue.try_pop(), None);
}

/// type-fixed: penny-exact arithmetic at scale 2, the format money uses.
#[test]
fn fixed_penny_arithmetic() {
    let a = Fixed::<2>::from_parts(10, "05").expect("10.05");
    let b = Fixed::<2>::from_parts(3, "95").expect("3.95");
    assert_eq!(
        a.add(b),
        Some(Fixed::<2>::from_parts(14, "00").expect("14.00"))
    );
    // 10.05 * 3 with half-even -> 30.15
    let three = Fixed::<2>::from_parts(3, "00").expect("3.00");
    assert_eq!(
        a.mul(three, Round::HalfEven),
        Some(Fixed::<2>::from_parts(30, "15").expect("30.15"))
    );
    // Display is exact decimal, not float-formatted.
    assert_eq!(a.to_string(), "10.05");
}

/// The `Budget::check` + `Snapshot` pairing, end to end: a violation
/// carries the numbers that broke it.
#[test]
fn budget_violation_carries_the_numbers() {
    let budget: alloc_kit::Budget =
        alloc_kit::parse_budget_file("greedy max_allocs=0 max_live_bytes=0\n")
            .expect("parses")
            .remove(0)
            .1;
    let inflated = alloc_kit::Snapshot {
        total_allocs: 3,
        live_allocs: 2,
        live_bytes: 16,
    };
    let err = budget.check("greedy", inflated).expect_err("over budget");
    let rendered = err.to_string();
    assert!(rendered.contains("greedy"), "{rendered}");
    assert!(rendered.contains("allocs 3"), "{rendered}");
    assert!(rendered.contains("live bytes 16"), "{rendered}");
}
