//! The allocation-contract gate for the kit composition round.
//!
//! This binary installs `alloc_kit::Tracking` as its global allocator and
//! contains exactly ONE test: global counters are process-wide, so any
//! sibling test running in parallel would pollute the measurement (that
//! race is why this is a separate binary, not a test in
//! `primitive_kits.rs`). The budget file in this directory states each
//! workload's allocation contract; a regression that starts allocating
//! fails here with numbers, not a vibe.

#![forbid(unsafe_code)]
#![allow(clippy::expect_used)]
#![allow(clippy::unwrap_used)]
#![allow(clippy::panic)]

use alloc_kit::{load_budget_file, Tracking};
use ds_ring::{SampleRing, SpscRing};
use type_fixed::{Fixed, Round};

#[global_allocator]
static ALLOC: Tracking = Tracking;

#[test]
fn kit_workloads_respect_their_allocation_budgets() {
    let mut budgets = load_budget_file(
        std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/primitive_kits.budget")
            .as_path(),
    )
    .expect("suite budget file parses");
    let take_budget = |budgets: &mut Vec<(String, alloc_kit::Budget)>, name: &str| {
        let at = budgets
            .iter()
            .position(|(n, _)| n == name)
            .unwrap_or_else(|| panic!("budget '{name}' missing from the suite file"));
        budgets.remove(at).1
    };

    // Pre-build every value the workloads use, so the measured windows
    // themselves allocate nothing at all.
    let mut ring = SampleRing::<u64, 3>::new();
    let queue = SpscRing::<u64, 4>::new();
    let a = Fixed::<2>::from_parts(10, "05").expect("10.05");
    let b = Fixed::<2>::from_parts(3, "95").expect("3.95");
    let three = Fixed::<2>::from_parts(3, "00").expect("3.00");

    // sample-ring-fill: fill + inspect, zero allocations (element-wise
    // inspection, not a collect: a Vec would count against the budget,
    // which is exactly the kind of accident this gate exists to surface).
    let ring_budget = take_budget(&mut budgets, "sample-ring-fill");
    alloc_kit::reset();
    for v in 1..=4_u64 {
        ring.push(v);
    }
    let mut it = ring.iter();
    assert_eq!(it.next(), Some(&2));
    assert_eq!(it.next(), Some(&3));
    assert_eq!(it.next(), Some(&4));
    assert_eq!(it.next(), None);
    let snapshot = alloc_kit::snapshot();
    if let Err(v) = ring_budget.check("sample-ring-fill", snapshot) {
        panic!("allocation budget exceeded: {v}");
    }

    // spsc-drain: push 3, drain all.
    let spsc_budget = take_budget(&mut budgets, "spsc-drain");
    alloc_kit::reset();
    for v in 1..=3_u64 {
        assert_eq!(queue.try_push(v), None, "not full");
    }
    while queue.try_pop().is_some() {}
    let snapshot = alloc_kit::snapshot();
    if let Err(v) = spsc_budget.check("spsc-drain", snapshot) {
        panic!("allocation budget exceeded: {v}");
    }

    // fixed-penny-add: scale-2 arithmetic.
    let fixed_budget = take_budget(&mut budgets, "fixed-penny-add");
    alloc_kit::reset();
    let _sum = a.add(b);
    let _scaled = a.mul(three, Round::HalfEven);
    let snapshot = alloc_kit::snapshot();
    if let Err(v) = fixed_budget.check("fixed-penny-add", snapshot) {
        panic!("allocation budget exceeded: {v}");
    }
}
