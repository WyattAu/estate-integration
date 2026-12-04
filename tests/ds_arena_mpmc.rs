//! Direct composition for the ds-kit storage crates that previously
//! composed only transitively through ds-ring: ds-arena (hard-budget
//! region arena) and ds-mpmc (Vyukov sequence queue), exact-pinned and
//! exercised as a real user would combine them.

#![forbid(unsafe_code)]
#![allow(clippy::expect_used)]
#![allow(clippy::unwrap_used)]

use ds_arena::Arena;
use ds_mpmc::MpmcQueue;

/// ds-arena: carve within a hard budget, watch `committed` track the
/// carve total exactly, refuse over-commits, and reclaim via reset.
/// (`alloc` ties its slice to the arena borrow, so carves are
/// exercised sequentially - the accounting invariant is the load-
/// bearing part here, and it is kani-verified as AR2 in ds-kit.)
#[test]
fn arena_carves_within_budget_and_reset_reclaims() {
    let mut arena = Arena::new(1024);
    {
        let a = arena.alloc(64, 8).expect("64B fits in 1024B");
        a.fill(0xAA);
        assert_eq!(a[0], 0xAA);
    }
    {
        let b = arena.alloc(256, 8).expect("256B still fits");
        b.fill(0xBB);
        assert_eq!(b[0], 0xBB);
    }
    assert_eq!(arena.live(), 64 + 256, "live tracks carves exactly");
    assert!(
        arena.committed() <= 1024,
        "committed never exceeds the hard budget (chunk-granular, \
         kani AR2: the budget is a wall, not a target)"
    );

    // Budget is a hard wall: a carve larger than the remainder is
    // refused, never over-committed.
    assert!(arena.alloc(1024, 8).is_none());
    assert_eq!(
        arena.live(),
        64 + 256,
        "a refused carve does not move live"
    );

    // Reset: chunks drop except the first (warm start), the cursor
    // rewinds, and live returns to zero.
    arena.reset();
    assert_eq!(arena.live(), 0, "reset reclaims everything live");
    let mut c = arena.alloc(1024, 8).expect("budget available again");
    c.fill(0xCC);
    assert_eq!(c[0], 0xCC, "post-reset carve is usable");
}

/// ds-mpmc: the single-threaded protocol shape on an owned queue -
/// accept-when-space (try_push returns None), reject-with-value-returned
/// when full (backpressure never drops), FIFO drain to empty. The
/// concurrent wakeup contract stays with ds-kit's loom model; this
/// pins the ownership and accounting behavior consumers build on.
#[test]
fn mpmc_roundtrip_backpressure_and_fifo_drain() {
    let queue: MpmcQueue<u64, 4> = MpmcQueue::new();
    assert!(queue.is_empty());

    for v in 1..=4_u64 {
        assert_eq!(queue.try_push(v), None, "accepted while space remains");
    }
    assert_eq!(queue.len(), 4);
    assert_eq!(
        queue.try_push(5),
        Some(5),
        "full queue hands the value back - backpressure never drops"
    );

    for v in 1..=4_u64 {
        assert_eq!(queue.try_pop(), Some(v), "FIFO order preserved");
    }
    assert!(queue.is_empty(), "drained to empty");
    assert_eq!(queue.try_pop(), None, "empty pop is None, not a panic");
}
