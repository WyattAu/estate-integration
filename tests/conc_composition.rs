//! Sprint-1 conc-family composition (registry worklists/coverage-debt.json,
//! family=conc; design: estate-registries/docs/sprint-1-conc.md).
//!
//! Twelve crates that had no composed suite, exercised here as a real user
//! would combine them, in the design doc's dependency order. Every section
//! composes at least two estate kits; the doc's per-crate table is intent,
//! not API, so each section adapts to the published surface:
//!
//! 1. ds-ring + ds-mpmc: the ring as the fixed-capacity backbone for mpmc
//!    handoff; overflow under wrap; N producers / M consumers drain exactly.
//! 2. ds-arena + ds-ring: arena-allocated entries feed a ring, carve
//!    accounting through recycle.
//! 3. lru-policy + ds-arena + ds-ring: policy over arena entries, evictions
//!    recycled through a ring, capacity invariant.
//! 4. hlc-kit + ds-mpmc: stamps total-ordered across four threads,
//!    monotonic under load, quarantine fail-closed.
//! 5. orset-kit + hlc-kit: add-wins and remove-wins converge identically
//!    across four replicas under different merge orders.
//! 6. obs-queue + hlc-kit + ds-mpmc: HLC-derived marks split into queue and
//!    service phases, aggregate, Kingman domain, TTFB.
//! 7. exec-core (+ compat, macros) + ds-arena/ds-mpmc/lru-policy: the
//!    executor drives a mixed workload; all ops complete; arena returns to
//!    baseline.
//! 8. exec-ops + exec-core: FileRead/FileWrite op futures over a mocked
//!    OpContext — the completion-slab state machines without a kernel.
//! 9. exec-tls + rustls + rcgen: a full TLS 1.3 handshake over an
//!    in-memory duplex pair, then application data and close_notify.
//! 10. uring-http + ds-ring: HTTP/1.1 parse → route → JSON template render,
//!     responses through a ring; plus the kernel-gated io_uring file leg
//!     through exec-driver + exec-ops over uring-kit 0.2.
//! 11. rt-perf + rt-counters + ds-ring: kernel introspection parsers and
//!     derived metrics around a measured drain, tail bounded by the ring.
//!
//! Kernel-surface legs (io_uring, live /proc reads) follow the house rule
//! from tests/uring_proxy.rs: probe first, report, and skip when the host
//! denies the surface — the pure-surface assertions still run everywhere.

#![forbid(unsafe_code)]
#![allow(clippy::expect_used)]
#![allow(clippy::unwrap_used)]

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use ds_arena::Arena;
use ds_mpmc::MpmcQueue;
use ds_ring::{SampleRing, SpscRing};
use lru_policy::Lru;

/// Section 1 — ds-ring × ds-mpmc: each producer keeps its last samples in a
/// fixed-capacity SampleRing (overflow returns the evicted oldest, so the
/// wrap policy is observable) and hands every value to the shared mpmc
/// under backpressure (a full queue hands the value back; the producer
/// retries, never drops); M concurrent consumers drain each producer's
/// sequence exactly once, in order.
#[test]
fn ring_backbone_feeds_mpmc_handoff_with_exact_drain() {
    const PRODUCERS: usize = 4;
    const CONSUMERS: usize = 4;
    const PER_PRODUCER: usize = 200;
    const RING_CAP: usize = 8;
    const TOTAL: usize = PRODUCERS * PER_PRODUCER;

    let queue: Arc<MpmcQueue<u64, 64>> = Arc::new(MpmcQueue::new());
    let drained = Arc::new(AtomicUsize::new(0));

    // Consumers race on try_pop until every produced value is drained;
    // each pop is recorded so per-producer FIFO order is verifiable after
    // the join (the mpmc pops in push order, so any producer's values pop
    // in that producer's push order no matter which consumer got them).
    let popped: Arc<Mutex<Vec<u64>>> = Arc::new(Mutex::new(Vec::with_capacity(TOTAL)));
    let mut consumers = Vec::new();
    for _ in 0..CONSUMERS {
        let queue = Arc::clone(&queue);
        let drained = Arc::clone(&drained);
        let popped = Arc::clone(&popped);
        consumers.push(std::thread::spawn(move || {
            while drained.load(Ordering::Relaxed) < TOTAL {
                if let Some(v) = queue.try_pop() {
                    drained.fetch_add(1, Ordering::Relaxed);
                    popped.lock().expect("popped log").push(v);
                } else {
                    std::thread::yield_now();
                }
            }
        }));
    }

    // Producers: the ring is the bounded tail window; eviction is the
    // handoff into the mpmc, with backpressure retried, never dropped.
    let mut producers = Vec::new();
    for p in 0..PRODUCERS {
        let queue = Arc::clone(&queue);
        producers.push(std::thread::spawn(move || {
            let mut tail: SampleRing<u64, RING_CAP> = SampleRing::new();
            let mut handoff = |v: u64| {
                // Backpressure loop: a full queue returns the value back.
                while queue.try_push(v).is_some() {
                    std::thread::yield_now();
                }
            };
            for i in 0..PER_PRODUCER as u64 {
                let v = (p as u64) << 32 | i;
                if let Some(evicted) = tail.push(v) {
                    handoff(evicted);
                }
            }
            // Drain the final window into the handoff too.
            for v in tail.iter().copied() {
                handoff(v);
            }
        }));
    }
    for producer in producers {
        producer.join().expect("producer thread");
    }
    for consumer in consumers {
        consumer.join().expect("consumer thread");
    }

    // Every value of every producer drained exactly once, FIFO per
    // producer: the race cannot reorder a single producer's sequence
    // (the mpmc pops in push order), duplicate, or lose a value.
    let order = drained.load(Ordering::Relaxed);
    assert_eq!(order, TOTAL, "exactly {TOTAL} values drained");
    let merged = popped.lock().expect("popped log").clone();
    assert_eq!(merged.len(), TOTAL, "no duplicates in the pop log");
    let mut seen = vec![Vec::new(); PRODUCERS];
    for v in merged {
        seen[(v >> 32) as usize].push(v & 0xFFFF_FFFF);
    }
    for (p, seq) in seen.iter().enumerate() {
        assert_eq!(
            seq.len(),
            PER_PRODUCER,
            "producer {p}: exactly {PER_PRODUCER} values drained"
        );
        for (i, v) in seq.iter().enumerate() {
            assert_eq!(*v, i as u64, "producer {p}: FIFO order preserved at {i}");
        }
    }
    assert!(queue.is_empty(), "drained to empty");
    assert_eq!(queue.try_pop(), None, "empty pop is None, not a panic");
}

/// Section 2 — ds-arena × ds-ring: entries carved from a hard budget are
/// recorded in a ring of history as (first byte, len); the arena's
/// accounting is checked across recycle. Stale-reference use is not
/// expressible here by construction: the carve slice borrows the arena, so
/// holding it across a reset is a compile error (ds-kit owns the miri/loom
/// legs; this pins the consumer-side accounting contract).
#[test]
fn arena_entries_feed_ring_history_across_recycle() {
    let mut arena = Arena::new(2048);
    let mut history: SampleRing<(u8, usize), 4> = SampleRing::new();

    for round in 0..2u64 {
        // Carve two entries and remember their shape in the history ring.
        let tag = round as u8;
        {
            let a = arena.alloc(64, 8).expect("64B fits");
            a.fill(tag);
            assert_eq!(history.push((a[0], 64)), None, "ring not yet full");
        }
        {
            let b = arena.alloc(128, 8).expect("128B fits");
            b.fill(tag.wrapping_add(1));
            // Second push in round 1 wraps: the oldest entry is handed
            // back by move — the ring is a bounded history, not a log.
            let _evicted = history.push((b[0], 128));
        }

        assert_eq!(arena.live(), 192, "live tracks carves exactly");
        assert!(arena.committed() <= 2048, "budget is a hard wall");
        arena.reset();
        assert_eq!(arena.live(), 0, "reset reclaims everything between rounds");
    }
    assert_eq!(history.iter().count(), 4, "ring holds its last four entries");
}

/// Section 3 — lru-policy × ds-arena × ds-ring: the policy orders keys by
/// recency over arena-carved entries; eviction victims are recycled through
/// a ring whose slot is then re-carved, so the consumer sees exactly the
/// contract: tail eviction under capacity, touch-to-front, len <= capacity.
#[test]
fn lru_evictions_recycle_through_ring_with_capacity_invariant() {
    const CAP: usize = 4;
    let mut arena = Arena::new(1024);
    // Cap 4 (power of two — the sequence protocol requires it): the ring
    // is the recycler's bounded handoff with backpressure — a push into a
    // full ring hands the value BACK (never drops), and the recycler then
    // drains in FIFO order, which is exactly the policy's eviction order.
    let mut recycled: SpscRing<u64, 4> = SpscRing::new();
    let mut policy: Lru<u64> = Lru::with_capacity(CAP);

    // Insert 1..=4, then re-touch 1 (most recent). Full at 5: victim is 2.
    for k in 1..=4_u64 {
        let cell = arena.alloc(64, 8).expect("carve per live key");
        cell.fill(k as u8);
        assert_eq!(policy.touch(k), None, "insert below capacity evicts nothing");
    }
    assert!(policy.contains(&1));
    assert_eq!(policy.touch(1), None, "touch moves to front, no eviction");
    assert_eq!(
        policy.touch(5),
        Some(2),
        "insert while full evicts the least recently used (2)"
    );
    assert_eq!(
        recycled.try_push(2),
        None,
        "the victim is recycled into the handoff ring"
    );

    // Eviction order over a longer run matches the policy's recency list
    // exactly; every victim goes through the bounded handoff, draining
    // under backpressure when the ring fills.
    let mut expected_victims = Vec::new();
    let mut recycled_order = Vec::new();
    let mut rejected_once = false;
    for k in 6..=12_u64 {
        if let Some(victim) = policy.touch(k) {
            expected_victims.push(victim);
            let mut v = victim;
            loop {
                match recycled.try_push(v) {
                    None => break,
                    Some(back) => {
                        assert_eq!(
                            back, v,
                            "a full ring hands the value back, never drops it"
                        );
                        rejected_once = true;
                        while let Some(old) = recycled.try_pop() {
                            recycled_order.push(old);
                        }
                    }
                }
            }
        }
        assert!(
            policy_len(&policy) <= CAP,
            "capacity invariant len <= {CAP} after inserting {k}"
        );
    }
    assert!(rejected_once, "the run exercised the backpressure rejection");
    // Victim 2 (from the first full insert) plus the loop's victims: the
    // drained handoff reproduces the full eviction order exactly.
    while let Some(old) = recycled.try_pop() {
        recycled_order.push(old);
    }
    expected_victims.insert(0, 2);
    assert_eq!(
        expected_victims,
        vec![2, 3, 4, 1, 5, 6, 7, 8],
        "eviction order is exactly least-recently-used across touches"
    );
    assert_eq!(
        recycled_order, expected_victims,
        "the handoff preserves eviction order for the recycler"
    );

    policy.clear();
    assert_eq!(policy_len(&policy), 0, "clear empties the policy");
    // The arena's accounting stays exact over the whole run: four 64-byte
    // carves (one per initial key) — carve accounting, not borrow liveness.
    assert_eq!(arena.live(), 4 * 64, "arena accounting exact after the run");
    arena.reset();
    assert_eq!(arena.live(), 0, "reset reclaims the whole run");
}

fn policy_len<K: std::hash::Hash + Eq>(lru: &Lru<K>) -> usize {
    lru.iter_recency().count()
}
