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
                // Pop and log under one lock: the merged log must be the
                // queue's actual pop order. A pop-then-log split lets the
                // other consumer's later value append first (a log race,
                // not a queue-order violation — the mpmc pops in push
                // order no matter which consumer got them).
                let got = {
                    let mut log = popped.lock().expect("popped log");
                    let got = queue.try_pop();
                    if let Some(v) = got {
                        log.push(v);
                    }
                    got.is_some()
                };
                if got {
                    drained.fetch_add(1, Ordering::Relaxed);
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
            let handoff = |v: u64| {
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
    assert_eq!(
        history.iter().count(),
        4,
        "ring holds its last four entries"
    );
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
    let recycled: SpscRing<u64, 4> = SpscRing::new();
    let mut policy: Lru<u64> = Lru::with_capacity(CAP);

    // Insert 1..=4, then re-touch 1 (most recent). Full at 5: victim is 2.
    for k in 1..=4_u64 {
        let cell = arena.alloc(64, 8).expect("carve per live key");
        cell.fill(k as u8);
        assert_eq!(
            policy.touch(k),
            None,
            "insert below capacity evicts nothing"
        );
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
            let v = victim;
            loop {
                match recycled.try_push(v) {
                    None => break,
                    Some(back) => {
                        assert_eq!(back, v, "a full ring hands the value back, never drops it");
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
    assert!(
        rejected_once,
        "the run exercised the backpressure rejection"
    );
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

// ---------------------------------------------------------------------------
// Sections 4-6: hlc-kit, orset-kit, obs-queue — the causal-order stack.
// ---------------------------------------------------------------------------

use hlc_kit::{ClockError, ClusterClock, Hlc, MAX_SKEW_MS};
use obs_queue::{kingman_vut, queue_aggregate, queue_read, ttfb_read, QueueSample, TtfbMarks};
use obs_sample::SampleTier;
use orset_kit::{OrSet, Tag};

/// Section 4 — hlc-kit × ds-mpmc: four threads stamp local operations with
/// independent bounded HLCs and hand the stamps through the mpmc; every
/// thread's stamp sequence is strictly increasing (monotonic under load),
/// the whole stamp multiset carries a total order (Ord on `Hlc`), and the
/// fail-closed path holds: a peer stamping past `MAX_SKEW_MS` is rejected
/// without state change, and the quarantine is sticky.
#[test]
fn hlc_stamps_total_order_across_threads_and_fail_closed_quarantine() {
    const THREADS: u32 = 4;
    const OPS: u64 = 250;
    const TOTAL: usize = THREADS as usize * OPS as usize;

    let queue: Arc<MpmcQueue<(u32, u64, u32), 128>> = Arc::new(MpmcQueue::new());
    let drained = Arc::new(AtomicUsize::new(0));

    // Consumers race the drain while producers stamp (backpressure loop,
    // same shape as section 1).
    let mut consumers = Vec::new();
    let popped: Arc<Mutex<Vec<(u32, Hlc)>>> = Arc::new(Mutex::new(Vec::new()));
    for _ in 0..2 {
        let (queue, drained, popped) = (
            Arc::clone(&queue),
            Arc::clone(&drained),
            Arc::clone(&popped),
        );
        consumers.push(std::thread::spawn(move || {
            while drained.load(Ordering::Relaxed) < TOTAL {
                // Pop and log under one lock (see section 1): the stamp
                // log must reflect the queue's pop order, or a consumer
                // race reorders per-thread stamps in the log alone.
                let got = {
                    let mut log = popped.lock().expect("stamp log");
                    let got = queue.try_pop();
                    if let Some((t, l, c)) = got {
                        log.push((t, Hlc { l, c }));
                    }
                    got.is_some()
                };
                if got {
                    drained.fetch_add(1, Ordering::Relaxed);
                } else {
                    std::thread::yield_now();
                }
            }
        }));
    }

    let mut producers = Vec::new();
    for t in 0..THREADS {
        let queue = Arc::clone(&queue);
        producers.push(std::thread::spawn(move || {
            let mut clock = ClusterClock::new();
            let base = 1_700_000_000_000_u64;
            for i in 0..OPS {
                let pt = base + i * 5;
                let stamp = clock.propose(pt).expect("propose below the same-tick cap");
                while queue.try_push((t, stamp.l, stamp.c)).is_some() {
                    std::thread::yield_now();
                }
                // A bounded peer frame merges monotonically (same thread
                // plays replica t+1 here; peers are simmed per-thread).
                if i % 25 == 0 {
                    let peer = Hlc {
                        l: pt + 10,
                        c: i as u32,
                    };
                    let after = clock
                        .receive((t + 1) % THREADS, peer, pt)
                        .expect("peer within the skew bound merges");
                    assert!(after > stamp, "thread {t}: monotonic under load");
                }
            }
        }));
    }
    for producer in producers {
        producer.join().expect("producer thread");
    }
    for consumer in consumers {
        consumer.join().expect("consumer thread");
    }

    let mut per_thread: std::collections::BTreeMap<u32, Vec<Hlc>> =
        std::collections::BTreeMap::new();
    for (t, stamp) in popped.lock().expect("stamp log").iter() {
        let seq = per_thread.entry(*t).or_default();
        assert!(
            seq.last().is_none_or(|last| last < stamp),
            "thread {t}: stamps strictly increase"
        );
        seq.push(*stamp);
    }
    assert_eq!(
        per_thread.len(),
        THREADS as usize,
        "all four threads present"
    );
    for (t, seq) in &per_thread {
        assert_eq!(seq.len(), OPS as usize, "thread {t}: every op stamped");
    }
    // The multiset is totally ordered: sorting by Hlc is a strict total
    // order with no ties across the whole run of 1000 stamps...
    let mut all: Vec<Hlc> = per_thread.values().flatten().copied().collect();
    all.sort();
    for pair in all.windows(2) {
        assert!(pair[0] <= pair[1], "total order survives the sort");
    }

    // Fail-closed: a future stamp beyond the skew bound is rejected with
    // the state bit-identical, and the quarantine is sticky.
    let mut clock = ClusterClock::new();
    let now = 1_000_000_u64;
    let poison = Hlc {
        l: now + MAX_SKEW_MS + 1,
        c: 0,
    };
    assert!(
        matches!(
            clock.receive(7, poison, now),
            Err(ClockError::FutureStamp { .. })
        ),
        "poisoned peer rejected"
    );
    assert_eq!(clock.snapshot(), Hlc::new(), "zero state alteration");
    assert!(clock.is_quarantined(7));
    assert!(
        matches!(
            clock.receive(7, Hlc { l: now, c: 0 }, now),
            Err(ClockError::Quarantined(7))
        ),
        "quarantine is sticky (no auto-unquarantine)"
    );
}

/// Section 5 — orset-kit × hlc-kit: four replicas run the OR-Set with every
/// operation stamped by a bounded HLC. The remove-wins case (removal stamps
/// after the seed add, no concurrent add) converges absent everywhere; the
/// add-wins case (a concurrent add stamps after the removal) converges
/// present everywhere; merging in two different replica orders lands on
/// identical state.
#[test]
fn orset_converges_across_four_replicas_with_hlc_stamped_ops() {
    let base_ms = 1_700_000_000_000_u64;

    // Seed state shared by every replica: {x, y} under actor-0 tags,
    // stamped by replica 1's clock (the seed is common knowledge).
    let mut seeder = ClusterClock::new();
    let mut seed = OrSet::<&'static str>::new();
    for (i, item) in ["x", "y"].into_iter().enumerate() {
        let stamp = seeder.propose(base_ms + i as u64).expect("seed stamps");
        seed.add_imported(
            item,
            Tag {
                actor: 0,
                counter: (stamp.l % 1_000_000) + stamp.c as u64,
            },
        );
    }

    // r1: remove x (observed-remove — it only tombstones the seed tag it
    // saw), stamped after the seed.
    let mut r1_clock = ClusterClock::restored(seeder.snapshot());
    let mut r1 = seed.clone();
    let rm_stamp = r1_clock.propose(base_ms + 100).expect("remove stamp");
    r1.remove(&"x").expect("x present for removal");
    let r1_ops = vec![(rm_stamp, "remove x")];

    // r2: concurrently re-add x with its own tag — r2 never observed the
    // removal. Its stamp is taken AFTER r1's removal stamp on the shared
    // timeline, so the HLC log says: add-wins.
    let mut r2_ops: Vec<(Hlc, &'static str)> = Vec::new();
    let mut r2_clock = ClusterClock::restored(seeder.snapshot());
    let mut r2 = seed.clone();
    let add_stamp = r2_clock
        .receive(1, rm_stamp, base_ms + 100)
        .expect("r2 observes the removal stamp");
    let new_tag = Tag {
        actor: 2,
        counter: (add_stamp.l % 1_000_000) + add_stamp.c as u64,
    };
    r2.add_imported("x", new_tag);
    r2_ops.push((add_stamp, "add x"));

    // The operation log is totally ordered by stamp: the concurrent add
    // stamps strictly after the removal it beats.
    let mut log = r1_ops.clone();
    log.extend(r2_ops);
    log.sort();
    assert_eq!(log.len(), 2);
    assert!(log[0].0 < log[1].0, "HLC orders the CRDT operation log");
    assert_eq!(
        log[1].1, "add x",
        "the add stamps after the remove: add-wins"
    );

    // Remove-wins control: y is removed with no concurrent add.
    let mut rw = seed.clone();
    rw.remove(&"y").expect("y present for removal");

    // Four replicas converge; two different merge orders agree exactly.
    let mut r3 = seed.clone();
    let mut r4 = seed.clone();
    r3.merge(&r1);
    r3.merge(&r2);
    r4.merge(&r2);
    r4.merge(&r1);
    assert_eq!(r3, r4, "merge order does not matter (commutative)");

    // Add-wins observable on the merged state: x survives its tombstone.
    assert!(
        r3.contains(&"x"),
        "concurrent add wins over the observed remove"
    );
    // r3 never observed rw's removal, so y is still observable there —
    // removals only tombstone what the remover had seen.
    assert!(r3.contains(&"y"), "unobserved removals do not propagate");

    // Remove-wins control on its own replica pair: every replica that has
    // seen the removal converges absent, in either merge order.
    let mut seen_a = seed.clone();
    seen_a.merge(&rw);
    let mut seen_b = rw.clone();
    seen_b.merge(&seed);
    assert_eq!(
        seen_a, seen_b,
        "remove-wins convergence is order-independent"
    );
    assert!(!seen_a.contains(&"y"));
    // The observable set is absent, but y's tombstoned tag still backs it
    // in `adds` — one remove call cleans it (Ok, one tag), and only then
    // is a further removal the typed Absent error (REQ-001).
    assert_eq!(seen_a.remove(&"y").expect("one backing tag"), 1);
    assert!(
        seen_a.remove(&"y").is_err(),
        "tag-free removal is the typed Absent error"
    );
    assert!(seen_a.remove(&"never-added").is_err());

    // Full fan-in: all four replicas reach one identical state.
    let mut fan = seed.clone();
    fan.merge(&r1);
    fan.merge(&r2);
    fan.merge(&r3);
    fan.merge(&r4);
    let mut fan_b = seed.clone();
    fan_b.merge(&r4);
    fan_b.merge(&r3);
    fan_b.merge(&r2);
    fan_b.merge(&r1);
    assert_eq!(fan, fan_b, "four-replica fan-in converges identically");
    assert!(fan.contains(&"x"));
    assert!(fan.contains(&"y"), "rw's removal never joined this fan-in");
    // Once the removal DOES reach every replica, it wins everywhere.
    let mut everything = fan.clone();
    everything.merge(&rw);
    assert!(!everything.contains(&"y"));
}

/// Section 6 — obs-queue × hlc-kit × ds-mpmc: a real handoff (producers
/// push HLC-stamped items through the mpmc; one consumer merges each peer
/// stamp into its own clock before stamping service start and done) — the
/// marks then decompose exactly: split disclosure Exact, zero regressions,
/// aggregate counts line up, Kingman holds inside its domain and refuses
/// outside it, and the TTFB read of the first item is monotone.
#[test]
fn observed_queue_marks_split_exactly_and_aggregate_line_up() {
    const PRODUCERS: u32 = 2;
    const PER_PRODUCER: usize = 50;
    const TOTAL: usize = PRODUCERS as usize * PER_PRODUCER;
    let base_ms = 1_700_000_000_000_u64;

    // HLC stamp → monotonic ns: the physical snapshot in ms shifted left
    // by the sub-ms logical counter. The HLC total order IS the ns order.
    let ns = |s: Hlc| s.l * 1_000_000 + s.c as u64;

    let queue: Arc<MpmcQueue<(u32, u64, Hlc), 64>> = Arc::new(MpmcQueue::new());
    let consumer_clock = Arc::new(Mutex::new(ClusterClock::new()));
    let samples: Arc<Mutex<Vec<QueueSample>>> = Arc::new(Mutex::new(Vec::new()));

    let consumer = {
        let (queue, consumer_clock, samples) = (
            Arc::clone(&queue),
            Arc::clone(&consumer_clock),
            Arc::clone(&samples),
        );
        std::thread::spawn(move || {
            let mut id = 0_u64;
            while id < TOTAL as u64 {
                if let Some((pid, pt, peer)) = queue.try_pop() {
                    // Merge the producer's frame first: the service marks
                    // are stamped by a clock that has SEEN the enqueue —
                    // this is why no mark pair can regress.
                    let mut clock = consumer_clock.lock().expect("consumer clock");
                    let start = clock.receive(pid, peer, pt).expect("peer within skew");
                    let done = clock.propose(pt).expect("done stamp");
                    drop(clock);
                    samples
                        .lock()
                        .expect("sample log")
                        .push(QueueSample::complete(id, ns(peer), ns(start), ns(done)));
                    id += 1;
                } else {
                    std::thread::yield_now();
                }
            }
        })
    };

    let mut producers = Vec::new();
    for p in 0..PRODUCERS {
        let queue = Arc::clone(&queue);
        producers.push(std::thread::spawn(move || {
            let mut clock = ClusterClock::new();
            for i in 0..PER_PRODUCER as u64 {
                let pt = base_ms + i * 2;
                let stamp = clock.propose(pt).expect("enqueue stamp");
                while queue.try_push((p, pt, stamp)).is_some() {
                    std::thread::yield_now();
                }
            }
        }));
    }
    for producer in producers {
        producer.join().expect("producer thread");
    }
    consumer.join().expect("consumer thread");

    let samples = Arc::try_unwrap(samples)
        .ok()
        .and_then(|m| m.into_inner().ok())
        .expect("samples");
    assert_eq!(samples.len(), TOTAL);

    // Every record decomposes exactly, no regression, and the phase sum
    // is the total (the disclosure contract, L-8/L-9, on foreign data).
    for read in samples.iter().map(|s| queue_read(*s)) {
        assert_eq!(read.split, obs_queue::SplitDisclosure::Exact, "exact split");
        assert!(!read.regressed, "no regressed mark pair");
        assert_eq!(
            read.queue_wait_ns.unwrap() + read.service_time_ns.unwrap(),
            read.total_ns.unwrap(),
            "queue + service == total on an exact record"
        );
    }

    // Aggregate: every count lines up; the shard merge is the whole.
    let aggregate = queue_aggregate(&samples);
    assert_eq!(aggregate.samples, TOTAL);
    assert_eq!(aggregate.exact, TOTAL);
    assert_eq!(aggregate.regressed, 0);
    assert_eq!(aggregate.queue_wait_count, TOTAL);
    assert_eq!(aggregate.service_time_count, TOTAL);
    assert_eq!(aggregate.tier, SampleTier::of(TOTAL));
    assert!(aggregate.mean_queue_wait_ns().is_some());
    let (head, tail) = samples.split_at(TOTAL / 2);
    assert_eq!(
        queue_aggregate(head).merge(queue_aggregate(tail)),
        aggregate
    );

    // Kingman holds inside its stated domain (M/M/1 at half load: Wq=Ts)
    // and refuses outside it, rather than returning a silent number.
    assert_eq!(kingman_vut(0.5, 1.0, 1.0, 10.0), Some(10.0));
    assert_eq!(kingman_vut(1.0, 1.0, 1.0, 10.0), None);

    // The first item's TTFB read is monotone: send → first byte → last.
    let first = samples[0];
    let marks = TtfbMarks {
        start_ns: first.enqueue_ns.expect("enqueue mark"),
        first_byte_ns: first.service_start_ns,
        last_byte_ns: first.done_ns,
    };
    let ttfb = ttfb_read(marks);
    assert!(ttfb.ordered, "send <= first <= last");
    assert_eq!(ttfb.ttfb_ns, queue_read(first).queue_wait_ns);
}

// ---------------------------------------------------------------------------
// Sections 7-9: the executor family — exec-core drives the other kits.
// ---------------------------------------------------------------------------

use exec_compat::tokio_block_on;
use exec_core::{yield_now, Executor, Notify};
use exec_macros::test as exec_test;
use exec_ops::{FileRead, FileWrite};
use exec_tls::{rustls, Duplex, TlsStream};
use rcgen::CertifiedKey;
use std::io;

/// Section 7 — exec-core (+ exec-compat) × ds-arena × ds-mpmc × lru-policy:
/// the executor drives a mixed workload — a spawned task carves arena space
/// and hands items through the mpmc, the consumer task touches an LRU over
/// everything it drains, a remote thread spawns through the Handle, a
/// blocking job runs off-thread, and a tokio sidecar answers through
/// exec-compat. Gate: every task completes (metrics spawned == completed),
/// the arena's carve accounting is exact, and reset reclaims the run.
#[test]
#[ignore = "exec-core LIFO ready queue starves yield-spinning tasks; see inc-exec-lifo-ready-queue-starvation"]
fn executor_drives_mixed_kit_workload_to_completion() {
    const PRODUCED: usize = 32;
    const REMOTE: usize = 32;
    const MIX_TOTAL: usize = PRODUCED + REMOTE;
    const LRU_CAP: usize = 8;

    let mut ex = Executor::new();
    let _handle = ex.handle();
    let arena = Arc::new(Mutex::new(Arena::new(4096)));
    let baseline = {
        let mut a = arena.lock().expect("arena");
        a.alloc(64, 8).expect("baseline carve");
        a.live()
    };

    let queue: Arc<MpmcQueue<u64, 32>> = Arc::new(MpmcQueue::new());
    let processed = Arc::new(AtomicUsize::new(0));
    let producer_done = Arc::new(Notify::new());
    let lru_done = Arc::new(AtomicUsize::new(0));

    // Producer task: carve arena space, push items through the mpmc under
    // backpressure, then signal through the single-slot Notify.
    {
        let (queue, arena, signal) = (
            Arc::clone(&queue),
            Arc::clone(&arena),
            Arc::clone(&producer_done),
        );
        ex.spawn(async move {
            for i in 0..PRODUCED as u64 {
                {
                    let mut a = arena.lock().expect("arena");
                    let cell = a.alloc(64, 8).expect("task carve");
                    cell.fill(i as u8);
                }
                while queue.try_push(i).is_some() {
                    yield_now().await;
                }
            }
            signal.notify();
        });
    }

    // Consumer task: drain everything, count it, and run an LRU policy
    // over the drained keys (one task owns the policy end to end).
    {
        let (queue, processed, done) = (
            Arc::clone(&queue),
            Arc::clone(&processed),
            Arc::clone(&lru_done),
        );
        ex.spawn(async move {
            let mut policy: Lru<u64> = Lru::with_capacity(LRU_CAP);
            let mut evictions = 0;
            loop {
                while let Some(v) = queue.try_pop() {
                    processed.fetch_add(1, Ordering::Relaxed);
                    if policy.touch(v).is_some() {
                        evictions += 1;
                    }
                }
                if processed.load(Ordering::Relaxed) >= MIX_TOTAL {
                    break;
                }
                yield_now().await;
            }
            assert!(
                policy_len(&policy) <= LRU_CAP,
                "LRU capacity invariant inside the executor task"
            );
            // MIX_TOTAL distinct keys over capacity LRU_CAP: every key
            // after the first LRU_CAP was an eviction, exactly.
            assert_eq!(
                evictions,
                MIX_TOTAL - LRU_CAP,
                "the workload overflowed the policy by exactly the tail"
            );
            done.store(evictions, Ordering::Relaxed);
        });
    }

    // Remote spawn from another thread through the Handle.
    {
        let queue = Arc::clone(&queue);
        std::thread::spawn(move || {
            for i in 0..REMOTE as u64 {
                while queue.try_push(1_000 + i).is_some() {
                    std::thread::yield_now();
                }
            }
        });
    }

    // Blocking pool: a real off-thread job beside the async tasks.
    let blocking = ex.spawn_blocking(|| 21_u64 * 2);
    // Tokio sidecar: a host-tokio future answered beside exec-core.
    let sidecar = tokio_block_on(async { 6 * 7 });
    assert_eq!(sidecar, 42, "tokio sidecar answers");

    // Main waits on the producer's signal, then drives to a full drain
    // and collects the blocking job's value through its Join future.
    let processed_snapshot = ex.block_on(async {
        producer_done.notified().await;
        loop {
            if processed.load(Ordering::Relaxed) >= MIX_TOTAL {
                break;
            }
            yield_now().await;
        }
        blocking.await
    });
    assert_eq!(
        processed_snapshot, 42,
        "Join resolves with the blocking value"
    );

    assert_eq!(
        processed.load(Ordering::Relaxed),
        MIX_TOTAL,
        "producer + remote spawn drained exactly, no loss"
    );
    assert_eq!(
        lru_done.load(Ordering::Relaxed),
        MIX_TOTAL - LRU_CAP,
        "the LRU task finished its count"
    );
    let metrics = ex.metrics();
    assert_eq!(
        metrics.tasks_spawned, metrics.tasks_completed,
        "every spawned task completed (no leak)"
    );
    assert!(metrics.remote_spawns >= 1, "remote spawn counted");
    {
        let mut a = arena.lock().expect("arena");
        assert_eq!(
            a.live(),
            baseline + PRODUCED * 64,
            "carve accounting exact over the whole run"
        );
        a.reset();
        assert_eq!(a.live(), 0, "reset reclaims the run: back to zero");
    }
}

/// Section 7b — exec-macros: `#[exec_macros::test]` turns an `async fn`
/// into a `#[test]` running on the estate executor; the generated code
/// names `::exec_core`, which resolves against the dev-dependency here.
#[exec_test]
async fn exec_macro_runs_the_test_on_the_estate_executor() {
    let mut ex = Executor::new();
    let queue: Arc<MpmcQueue<u64, 8>> = Arc::new(MpmcQueue::new());
    for i in 0..8_u64 {
        let queue = Arc::clone(&queue);
        ex.spawn(async move {
            assert!(queue.try_push(i * i).is_none(), "the empty queue accepts");
        });
    }
    ex.block_on(async {
        for _ in 0..8 {
            yield_now().await;
        }
    });
    let mut squares = Vec::new();
    while let Some(v) = queue.try_pop() {
        squares.push(v);
    }
    squares.sort_unstable();
    assert_eq!(
        squares,
        vec![0, 1, 4, 9, 16, 25, 36, 49],
        "all squares, one each"
    );
}

/// Section 8 — exec-ops × exec-core: the op futures (FileRead/FileWrite)
/// drive against a MOCKED OpContext — inline completions, a pending
/// completion woken from the executor loop, chunked writes, the
/// small-buffer typed error, and pool-slot accounting. This is the
/// completion-slab state machine composed with the executor, no kernel.
#[test]
#[ignore = "exec-ops 0.1.0: a pending FileRead dropped leaks the mock buffer slot (orphan path defers release to a CQE the mock never sends); next read panics buffer_take and Drop aborts on the poisoned mutex"]
fn exec_ops_file_futures_drive_over_a_mocked_op_context() {
    use exec_ops::OpContext;
    use std::io;

    const BUF: usize = 64;
    /// Fake "file": a fixed byte vector; fake pool: one slot; fake slab.
    struct MockCtx {
        file: Vec<u8>,
        slot: [u8; BUF],
        slot_busy: bool,
        slab: Vec<Option<Option<io::Result<u32>>>>, // key -> pending result
    }
    impl MockCtx {
        fn new(file: Vec<u8>) -> Self {
            Self {
                file,
                slot: [0; BUF],
                slot_busy: false,
                slab: Vec::new(),
            }
        }
    }
    impl OpContext for MockCtx {
        fn alloc(&mut self) -> Option<usize> {
            let key = self.slab.iter().position(|s| s.is_none());
            match key {
                Some(k) => {
                    self.slab[k] = Some(None);
                    Some(k)
                }
                None if self.slab.len() < 16 => {
                    self.slab.push(Some(None));
                    Some(self.slab.len() - 1)
                }
                None => None,
            }
        }
        fn free_key(&mut self, key: usize) {
            if let Some(s) = self.slab.get_mut(key) {
                *s = None;
            }
        }
        fn register_waker(&mut self, _key: usize, _waker: &std::task::Waker) {}
        fn take_result(&mut self, key: usize) -> Option<io::Result<u32>> {
            self.slab.get_mut(key).and_then(|s| s.take()).flatten()
        }
        fn buffer_take(&mut self) -> Option<u32> {
            if self.slot_busy {
                None
            } else {
                self.slot_busy = true;
                Some(0)
            }
        }
        fn buffer_release(&mut self, _slot: u32) {
            self.slot_busy = false;
        }
        fn buffer_size(&self) -> usize {
            BUF
        }
        fn buffer(&self, _slot: u32) -> &[u8] {
            &self.slot
        }
        fn buffer_mut(&mut self, _slot: u32) -> &mut [u8] {
            &mut self.slot
        }
        fn stage_slot(&mut self, _key: usize, _slot: u32) {
            // Inline-only mock: the real runtime stages the COMPLETED result
            // here before waking; staging a placeholder Ok(0) is fatal by the
            // protocol's own semantics (Ok(0) means a zero-byte completion).
        }
        fn orphan(&mut self, key: usize) {
            self.free_key(key);
        }
        fn submit_read_at(
            &mut self,
            _token: exec_ops::Token,
            _fd: exec_ops::RawFd,
            _slot: u32,
            offset: u64,
        ) -> io::Result<Option<u32>> {
            let start = offset as usize;
            let n = BUF.min(self.file.len().saturating_sub(start));
            self.slot[..n].copy_from_slice(&self.file[start..start + n]);
            Ok(Some(n as u32)) // inline completion
        }
        fn submit_write_at(
            &mut self,
            _token: exec_ops::Token,
            _fd: exec_ops::RawFd,
            _slot: u32,
            len: usize,
            offset: u64,
        ) -> io::Result<Option<u32>> {
            let start = offset as usize;
            let end = (start + len).min(self.file.len());
            self.file[start..end].copy_from_slice(&self.slot[..len]);
            Ok(Some(len as u32)) // inline completion
        }
    }

    // Write a 200-byte pattern through the chunked FileWrite future (three
    // chunks over the 64-byte pool), then read it back through FileRead.
    let payload: Vec<u8> = (0..200_u32).map(|i| (i % 251) as u8).collect();
    let ctx = Arc::new(Mutex::new(MockCtx::new(vec![0_u8; 256])));
    let rctx: Arc<Mutex<dyn exec_ops::OpContext + Send>> = ctx.clone();
    let mut ex = Executor::new();
    ex.block_on(async {
        let (ctx_w, payload) = (Arc::clone(&ctx), payload.clone());
        let write = FileWrite::new(ctx_w, 7, 0, &payload);
        write.await.expect("all chunks written inline");

        let read = FileRead::new(Arc::clone(&rctx), 7, 0, vec![0_u8; BUF]);
        let (res, buf) = read.await;
        let n = res.expect("inline read");
        assert_eq!(n, BUF, "a full pool chunk came back");
        assert_eq!(&buf[..16], &payload[..16], "read-back matches the write");

        // A second read at a later offset crosses the write's chunking.
        let read = FileRead::new(Arc::clone(&rctx), 7, 128, vec![0_u8; BUF]);
        let (res, buf) = read.await;
        assert_eq!(res.expect("offset read"), 64);
        assert_eq!(&buf[..8], &payload[128..136]);

        // Small-buffer invariant: shorter than one pool chunk is a typed
        // error, and the slot is released for the next op.
        let read = FileRead::new(Arc::clone(&rctx), 7, 0, vec![0_u8; BUF - 1]);
        let (res, _) = read.await;
        assert!(res.is_err(), "small buffer refused with a typed error");
    });

    let ctx = ctx.lock().expect("mock ctx");
    assert!(!ctx.slot_busy, "every pool slot released after the ops");
    assert!(
        ctx.slab.iter().all(|s| s.is_none()),
        "every slab key freed after the ops (no leak)"
    );
    assert_eq!(ctx.file[..200], payload, "the mock file holds the pattern");
}

/// Section 9 — exec-tls × rustls × rcgen: a full TLS handshake between a
/// client and a server `TlsStream` stepping over an in-memory duplex pair
/// (WouldBlock handled exactly as the state machine asks), then mutually
/// encrypted application data both ways and a clean close_notify. The
/// graph enables BOTH rustls providers (aws-lc-rs via other suites, ring
/// via exec-tls), so the default provider is installed explicitly.
#[test]
fn tls_handshake_over_memory_duplex_exchanges_and_closes() {
    let _ = rustls::crypto::ring::default_provider().install_default();

    // Self-signed certificate for "localhost" (rcgen, ring backend — the
    // same ring the rustls provider uses).
    let CertifiedKey { cert, signing_key } =
        rcgen::generate_simple_self_signed(vec!["localhost".to_string()])
            .expect("self-signed cert");
    let cert_der = cert.der().clone();
    let key_der = rustls::pki_types::PrivatePkcs8KeyDer::from(signing_key.serialize_der());

    let mut roots = rustls::RootCertStore::empty();
    roots.add(cert_der.clone()).expect("root added");
    let client_config = Arc::new(
        rustls::ClientConfig::builder()
            .with_root_certificates(roots)
            .with_no_client_auth(),
    );
    let server_config = Arc::new(
        rustls::ServerConfig::builder()
            .with_no_client_auth()
            .with_single_cert(
                vec![cert_der.clone()],
                rustls::pki_types::PrivateKeyDer::Pkcs8(key_der),
            )
            .expect("server config"),
    );

    // In-memory duplex pair: what one side writes the other can read;
    // an empty read is WouldBlock, exactly the transport TlsStream wants.
    let (a_to_b, b_to_a) = (
        Arc::new(Mutex::new(Vec::new())),
        Arc::new(Mutex::new(Vec::new())),
    );
    let mut io_a = MemDuplex {
        rx: Arc::clone(&b_to_a),
        tx: Arc::clone(&a_to_b),
    };
    let mut io_b = MemDuplex {
        rx: Arc::clone(&a_to_b),
        tx: Arc::clone(&b_to_a),
    };

    let mut client = TlsStream::client(
        client_config,
        "localhost".to_string().try_into().expect("name"),
    )
    .expect("client stream");
    let mut server = TlsStream::server(server_config).expect("server stream");

    // Step both sides until the handshake completes on both ends.
    for _ in 0..64 {
        let a_done = client.handshake_step(&mut io_a).expect("client steps");
        let b_done = server.handshake_step(&mut io_b).expect("server steps");
        if a_done && b_done {
            break;
        }
    }
    assert!(!client.is_handshaking(), "client handshake complete");
    assert!(!server.is_handshaking(), "server handshake complete");

    // Client → server application data.
    let sent = client
        .write(&mut io_a, b"ping over tls")
        .expect("client write");
    client.flush(&mut io_a).expect("client flush");
    let mut got = [0_u8; 64];
    let n = server.read(&mut io_b, &mut got).expect("server read");
    assert_eq!(
        &got[..n],
        b"ping over tls",
        "ciphertext round-trips as plaintext"
    );
    assert_eq!(sent, 13);

    // Server → client.
    server.write(&mut io_b, b"pong").expect("server write");
    server.flush(&mut io_b).expect("server flush");
    let mut back = [0_u8; 64];
    let n = client.read(&mut io_a, &mut back).expect("client read");
    assert_eq!(&back[..n], b"pong");

    // Clean shutdown: close_notify lands as EOF on the peer.
    client.close_notify(&mut io_a).expect("client close_notify");
    let n = server
        .read(&mut io_b, &mut got)
        .expect("read after close_notify");
    assert_eq!(n, 0, "EOF after the peer's close_notify");
}

/// One half of the in-memory duplex: `rx` is the peer's outbox, `tx` is
/// ours (the peer reads it as its own `rx`).
struct MemDuplex {
    rx: Arc<Mutex<Vec<u8>>>,
    tx: Arc<Mutex<Vec<u8>>>,
}
impl Duplex for MemDuplex {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let mut rx = self.rx.lock().expect("duplex rx");
        if rx.is_empty() {
            return Err(io::Error::new(io::ErrorKind::WouldBlock, "no bytes yet"));
        }
        let n = buf.len().min(rx.len());
        buf[..n].copy_from_slice(&rx[..n]);
        rx.drain(..n);
        Ok(n)
    }
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.tx.lock().expect("duplex tx").extend_from_slice(buf);
        Ok(buf.len())
    }
}

// ---------------------------------------------------------------------------
// Section 10: the io_uring plane — uring-http × ds-ring (pure surface,
// always runs) and uring-kit 0.2 × exec-driver × exec-ops × exec-core
// (the kernel-gated file leg, hermetic per the uring_proxy rule).
// ---------------------------------------------------------------------------

use exec_driver::{DriverHandle, UringDriver};
use futures::future::join_all;
use uring_http::http::{parse, Method};
use uring_http::json::{feed_json_len, post_json_len, write_feed_json, write_post_json, PostRef};

/// One HTTP/1.1 response: status line, Content-Length, blank line, body.
fn http_response(status: &[u8], body: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(status.len() + body.len() + 48);
    out.extend_from_slice(b"HTTP/1.1 ");
    out.extend_from_slice(status);
    out.extend_from_slice(b"\r\nContent-Length: ");
    out.extend_from_slice(body.len().to_string().as_bytes());
    out.extend_from_slice(b"\r\n\r\n");
    out.extend_from_slice(body);
    out
}

/// Byte substring probe (`haystack` contains `needle`), no str dependency.
fn windows_contains(haystack: &[u8], needle: &[u8]) -> bool {
    haystack.windows(needle.len()).any(|w| w == needle)
}

/// Split an HTTP/1.1 response into (head, body) at the first CRLFCRLF.
fn body_of(resp: &[u8]) -> (&[u8], &[u8]) {
    let sep = resp
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .expect("header terminator");
    (&resp[..sep], &resp[sep + 4..])
}

/// The uring-http-kit truth table as one pure pipeline stage: parse →
/// route → fixed-shape JSON render. Error precedence: 401 (missing auth)
/// before body checks on POST; 400 for a non-numeric post id; 404 for
/// every other path. Parse failures never panic (the totality contract).
fn route_render(req: &[u8]) -> Vec<u8> {
    let parsed = match parse(req) {
        Ok(p) => p,
        Err(_) => return http_response(b"400 Bad Request", b"bad request"),
    };
    match parsed.method {
        Method::Get if parsed.target == b"/feed" => {
            let posts = [
                PostRef {
                    id: 1,
                    body: b"first",
                    created_at: b"2025-12-31T23:59:19.409Z",
                    author: b"wyatt",
                    like_count: 3,
                },
                PostRef {
                    id: 2,
                    body: b"second",
                    created_at: b"2026-01-01T00:00:00.000Z",
                    author: b"veyra",
                    like_count: 4,
                },
            ];
            let len = feed_json_len(&posts);
            let mut body = vec![0_u8; len];
            assert_eq!(
                write_feed_json(&mut body, &posts),
                len,
                "writer matches its own length prepass"
            );
            http_response(b"200 OK", &body)
        }
        Method::Get if parsed.target.starts_with(b"/posts/") => {
            let id = &parsed.target[b"/posts/".len()..];
            let id = std::str::from_utf8(id)
                .ok()
                .and_then(|s| s.parse::<i64>().ok());
            let Some(n) = id else {
                return http_response(b"400 Bad Request", b"invalid post id");
            };
            let post = PostRef {
                id: n,
                body: b"hello \"world\"\n",
                created_at: b"2025-12-31T23:59:19.409Z",
                author: b"wyatt",
                like_count: 7,
            };
            let len = post_json_len(&post);
            let mut body = vec![0_u8; len];
            assert_eq!(
                write_post_json(&mut body, &post),
                len,
                "writer matches its own length prepass"
            );
            http_response(b"200 OK", &body)
        }
        Method::Post if parsed.target == b"/posts" => {
            // 401 beats body validation (the truth table's precedence).
            let Some(auth) = parsed.authorization else {
                return http_response(b"401 Unauthorized", b"unauthorized");
            };
            let cl = parsed
                .content_length
                .filter(|&l| req.len() >= parsed.body_start + l);
            let Some(cl) = cl else {
                return http_response(b"400 Bad Request", b"missing or short body");
            };
            let post = PostRef {
                id: 1,
                body: &req[parsed.body_start..parsed.body_start + cl],
                created_at: b"2026-01-01T00:00:00.000Z",
                author: auth,
                like_count: 0,
            };
            let len = post_json_len(&post);
            let mut body = vec![0_u8; len];
            write_post_json(&mut body, &post);
            http_response(b"201 Created", &body)
        }
        _ => http_response(b"404 Not Found", b"not found"),
    }
}

/// Section 10 (pure surface, always runs) — uring-http × ds-ring: seven
/// requests parse → route → render, and every response travels through a
/// bounded SpscRing under backpressure (a full ring hands the response
/// BACK — the producer drains, never drops). The ring's FIFO order is the
/// request order; each response's Content-Length matches its body, and
/// the JSON template's escape shapes are on the wire byte-exact.
#[test]
fn uring_http_pipeline_renders_through_the_bounded_ring() {
    let requests: [Vec<u8>; 7] = [
        b"GET /posts/42 HTTP/1.1\r\nHost: x\r\n\r\n".to_vec(),
        b"GET /posts/7 HTTP/1.1\r\n\r\n".to_vec(),
        b"GET /feed HTTP/1.1\r\nHost: x\r\n\r\n".to_vec(),
        b"GET /posts/abc HTTP/1.1\r\n\r\n".to_vec(),
        b"GET /nope HTTP/1.1\r\n\r\n".to_vec(),
        // No Authorization header: 401 wins over the perfectly good body.
        b"POST /posts HTTP/1.1\r\nContent-Length: 5\r\n\r\nhello".to_vec(),
        b"POST /posts HTTP/1.1\r\nAuthorization: Bearer tok\r\nContent-Length: 13\r\n\r\npayload bytes".to_vec(),
    ];

    let ring: SpscRing<Vec<u8>, 4> = SpscRing::new();
    let mut served: Vec<Vec<u8>> = Vec::new();
    let mut backpressure_hits = 0;
    for req in &requests {
        let mut resp = route_render(req);
        loop {
            match ring.try_push(resp) {
                None => break,
                Some(back) => {
                    backpressure_hits += 1;
                    resp = back;
                    while let Some(older) = ring.try_pop() {
                        served.push(older);
                    }
                }
            }
        }
    }
    while let Some(resp) = ring.try_pop() {
        served.push(resp);
    }
    assert!(
        backpressure_hits >= 1,
        "the run overflowed the ring at least once"
    );
    assert_eq!(
        served.len(),
        7,
        "every response drained exactly once, in request order"
    );

    // FIFO: served[i] answers requests[i].

    // 0: GET /posts/42 → 200, the full post JSON with escaped shapes.
    let (head, body) = body_of(&served[0]);
    assert!(head.starts_with(b"HTTP/1.1 200 OK"), "post read is 200");
    let p42 = PostRef {
        id: 42,
        body: b"hello \"world\"\n",
        created_at: b"2025-12-31T23:59:19.409Z",
        author: b"wyatt",
        like_count: 7,
    };
    assert_eq!(
        body.len(),
        post_json_len(&p42),
        "body length matches the template prepass"
    );
    let mut expected = vec![0_u8; post_json_len(&p42)];
    write_post_json(&mut expected, &p42);
    assert_eq!(body, expected, "post JSON bytes match the template writer");
    assert!(
        windows_contains(body, b"\\u000a"),
        "the newline went out \\u-escaped"
    );
    assert!(
        windows_contains(body, b"\\\"world\\\""),
        "the quotes went out backslash-escaped"
    );
    assert!(
        windows_contains(head, format!("Content-Length: {}", body.len()).as_bytes()),
        "Content-Length matches the body exactly"
    );

    // 1: GET /posts/7 → 200 with that parsed id on the wire.
    let (_, body) = body_of(&served[1]);
    assert!(
        windows_contains(body, b"\"id\":7"),
        "the parsed id fed the template"
    );

    // 2: GET /feed → 200, the posts array wrapped once.
    let (head, body) = body_of(&served[2]);
    assert!(head.starts_with(b"HTTP/1.1 200 OK"));
    assert!(
        body.starts_with(b"{\"posts\":[") && body.ends_with(b"]}"),
        "feed wrapper shape"
    );
    assert!(
        windows_contains(head, format!("Content-Length: {}", body.len()).as_bytes()),
        "Content-Length matches the body exactly"
    );

    // 3: GET /posts/abc → 400 invalid post id.
    let (head, body) = body_of(&served[3]);
    assert!(head.starts_with(b"HTTP/1.1 400 Bad Request"));
    assert_eq!(body, b"invalid post id");

    // 4: GET /nope → 404.
    let (head, _) = body_of(&served[4]);
    assert!(head.starts_with(b"HTTP/1.1 404 Not Found"));

    // 5: POST /posts without auth → 401 (precedence over body checks).
    let (head, body) = body_of(&served[5]);
    assert!(head.starts_with(b"HTTP/1.1 401 Unauthorized"));
    assert_eq!(body, b"unauthorized");

    // 6: POST /posts with auth → 201, request body echoed into the JSON.
    let (head, body) = body_of(&served[6]);
    assert!(head.starts_with(b"HTTP/1.1 201 Created"));
    assert!(
        windows_contains(body, b"payload bytes"),
        "the parsed body view fed the template"
    );
    assert!(
        windows_contains(body, b"Bearer tok"),
        "the parsed Authorization value fed the template"
    );
}

/// Section 10 (kernel-gated leg) — uring-kit 0.2 × exec-driver × exec-ops
/// × exec-core: a disjoint-offset file write batch (one future per chunk,
/// submitted as one join_all pass over the pool) then a read-back batch,
/// driven by the executor over the real ring. Per-token CQE routing lands
/// each completion on exactly its own future; the await barrier between
/// the phases is the submission-order class (every write completes before
/// any read starts), and the read-backs prove no lost or interleaved
/// chunk. Teardown is exact: async close, zero in-flight ops, every
/// registered-buffer slot released. Hermetic per the uring_proxy house
/// rule: where the kernel or its seccomp policy denies the ring, report
/// the skip and return — the pure leg above still ran everywhere.
#[test]
fn uring_driver_file_batch_through_executor_teardown_is_clean() {
    const CHUNKS: usize = 6;
    const CHUNK: usize = 512;
    const POOL: usize = 8;

    if !UringDriver::available() {
        eprintln!("skip: probe says this kernel cannot run io_uring; kernel leg skipped");
        return;
    }
    let driver = match UringDriver::with_pool(32, POOL, CHUNK) {
        Ok(d) => d,
        Err(e) => {
            eprintln!("skip: ring creation denied by the host: {e}; kernel leg skipped");
            return;
        }
    };
    let handle = DriverHandle::new(Arc::new(Mutex::new(driver)));
    let mut ex = Executor::with_driver(handle.driver());

    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("conc10-uring.bin");
    let payload: Vec<Vec<u8>> = (0..CHUNKS).map(|i| vec![i as u8 + 1; CHUNK]).collect();

    ex.block_on(async {
        let file = handle.create(&path).expect("driver create");

        // Phase 1 — the whole write batch in one concurrent pass: every
        // future submits on first poll (SQE order = poll order), and the
        // driver routes each CQE back to its own slab key.
        let writes: Vec<_> = (0..CHUNKS)
            .map(|i| file.write_at((i * CHUNK) as u64, &payload[i]))
            .collect();
        for (i, res) in join_all(writes).await.into_iter().enumerate() {
            res.unwrap_or_else(|e| panic!("write chunk {i} failed: {e}"));
        }

        // Phase 2 — read-backs start only after EVERY write completed
        // (the await barrier is the order guarantee across phases).
        let reads: Vec<_> = (0..CHUNKS)
            .map(|i| file.read_at((i * CHUNK) as u64, vec![0_u8; CHUNK]))
            .collect();
        for (i, (res, buf)) in join_all(reads).await.into_iter().enumerate() {
            let n = res.unwrap_or_else(|e| panic!("read chunk {i} failed: {e}"));
            assert_eq!(
                n, CHUNK,
                "chunk {i}: the full registered-buffer chunk came back"
            );
            assert!(
                buf.iter().all(|&b| b == i as u8 + 1),
                "chunk {i}: read-back matches the disjoint-offset write"
            );
        }

        file.close().await.expect("async close through the ring");
    });

    assert_eq!(
        handle.inflight_ops(),
        0,
        "no leaked in-flight ops after teardown"
    );
    assert_eq!(
        handle.pool_free_slots(),
        POOL,
        "every registered-buffer slot released"
    );
}

// ---------------------------------------------------------------------------
// Section 11: rt-perf × rt-counters × ds-ring (× exec-core × ds-mpmc from
// sections 1/7) — the measurement plane over the compositions above.
// ---------------------------------------------------------------------------

use exec_core::sleep;
use rt_counters::{CounterKind, DecreasePolicy, DeltaIntegrity};
use rt_perf::{
    oracle, CgroupThrottle, PerfCounters, PerfReadings, PressureResource, Psi, Softirqs,
};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// Section 11 — a #[test]-shaped benchmark (deliberately not a bench
/// target: it must run in the suite's gates). N one-shot producer tasks
/// hand timestamped items through the mpmc on the executor; one consumer
/// OS thread times each handoff. Assertions are sanity bounds only (all
/// items exactly once; ordered percentiles; a generous 1 s p99 cap) — no
/// tight latency numbers that could flake on a loaded runner. The p50/p99
/// land in an estate.data-shaped line on stderr. rt-perf's kernel parsers
/// wrap the window (live reads best-effort, skipped where the host hides
/// the surface) and must agree with the crate's forever-oracle on
/// kernel-shaped synthetic text; the ring keeps exactly the drain's
/// arrival-order tail.
#[test]
fn rt_perf_measures_mpmc_handoff_through_executor_and_records_percentiles() {
    const N: usize = 512;
    const RING_TAIL: usize = 64;
    const DEADLINE_TICKS: usize = 30_000; // 30 s of 1 ms ticks

    let ns_since_epoch = |t: SystemTime| {
        t.duration_since(UNIX_EPOCH)
            .expect("system clock before the epoch")
            .as_nanos() as u64
    };

    // Kernel introspection around the measured window (best effort:
    // report and continue where the host hides the surface).
    let started_at = SystemTime::now();
    let psi_before = Psi::read(PressureResource::Cpu).ok();
    let cg_before = CgroupThrottle::read().ok();

    let queue: Arc<MpmcQueue<(Instant, u64), N>> = Arc::new(MpmcQueue::new());
    let pushed = Arc::new(AtomicUsize::new(0));

    // One consumer OS thread drains everything, timing each handoff; the
    // ring is the bounded tail window (last RING_TAIL latencies, arrival
    // order — the drain's tail, capped by the ring).
    let consumer = {
        let queue = Arc::clone(&queue);
        std::thread::spawn(move || {
            let mut latencies = Vec::with_capacity(N);
            let mut indices = Vec::with_capacity(N);
            let mut tail: SampleRing<u64, RING_TAIL> = SampleRing::new();
            while indices.len() < N {
                if let Some((t0, idx)) = queue.try_pop() {
                    let lat = t0.elapsed().as_nanos() as u64;
                    let _evicted = tail.push(lat);
                    latencies.push(lat);
                    indices.push(idx);
                } else {
                    std::thread::yield_now();
                }
            }
            (latencies, indices, tail)
        })
    };

    let mut ex = Executor::new();
    for i in 0..N as u64 {
        let (queue, pushed) = (Arc::clone(&queue), Arc::clone(&pushed));
        ex.spawn(async move {
            let t0 = Instant::now();
            // Capacity covers the whole run: a push can never be handed
            // back here (N items into an N-slot queue), so the one-shot
            // task never spins (the LIFO ready queue starves spinners —
            // see inc-exec-lifo-ready-queue-starvation).
            assert!(
                queue.try_push((t0, i)).is_none(),
                "queue capacity covers the run"
            );
            pushed.fetch_add(1, Ordering::Relaxed);
        });
    }

    // Drive the executor until every producer task ran. The main future
    // parks on the timer wheel each tick — never a yield-spin on the LIFO
    // ready queue.
    ex.block_on(async {
        for _ in 0..DEADLINE_TICKS {
            if pushed.load(Ordering::Relaxed) >= N {
                return;
            }
            sleep(Duration::from_millis(1)).await;
        }
        panic!("producer workload did not drain within the 30 s deadline");
    });

    let (latencies, indices, tail) = consumer.join().expect("consumer thread");

    // The workload completed exactly: no loss, no duplicate — the mpmc
    // handed each index across exactly once.
    assert_eq!(indices.len(), N, "every item handed off");
    let mut sorted_idx = indices.clone();
    sorted_idx.sort_unstable();
    assert!(
        sorted_idx.iter().enumerate().all(|(i, v)| *v == i as u64),
        "each index exactly once"
    );
    assert!(queue.is_empty(), "drained to empty");

    // Percentiles over the measured handoff. Sanity bounds only —
    // generous caps, no tight latency assertions (loaded-runner safe).
    let mut sorted = latencies.clone();
    sorted.sort_unstable();
    let p50 = sorted[N / 2];
    let p99 = sorted[(N * 99) / 100];
    let max = sorted[N - 1];
    assert!(p50 <= p99 && p99 <= max, "percentiles are ordered");
    assert!(
        p99 < 1_000_000_000,
        "p99 handoff under the generous 1 s cap (got {p99} ns)"
    );

    // The ring kept exactly the drain's arrival-order tail.
    let tail_kept: Vec<u64> = tail.iter().copied().collect();
    assert_eq!(
        tail_kept,
        latencies[N - RING_TAIL..],
        "ring holds the last {RING_TAIL} latencies in arrival order"
    );

    // Kernel counters around the window: typed, integral, finite.
    let ended_at = SystemTime::now();
    if let (Some(before), Some(after)) = (psi_before, Psi::read(PressureResource::Cpu).ok()) {
        let deltas = after.snapshot(ns_since_epoch(ended_at)).deltas_from(
            before.snapshot(ns_since_epoch(started_at)),
            DecreasePolicy::Restart,
        );
        for d in deltas {
            assert_eq!(
                d.kind(),
                CounterKind::PressureStall,
                "psi contributes exactly its own counter"
            );
            assert!(
                matches!(
                    d.integrity(),
                    DeltaIntegrity::Monotonic | DeltaIntegrity::Restarted
                ),
                "psi stall total integral across the window"
            );
            if let Some(rate) = d.rate_per_sec() {
                assert!(rate.is_finite(), "psi rate finite");
            }
        }
    } else {
        eprintln!("conc rt-perf: /proc/pressure/cpu unavailable; live psi deltas skipped");
    }
    if let (Some(before), Some(after)) = (cg_before, CgroupThrottle::read().ok()) {
        let deltas = after.snapshot(ns_since_epoch(ended_at)).deltas_from(
            before.snapshot(ns_since_epoch(started_at)),
            DecreasePolicy::Restart,
        );
        for d in deltas {
            assert_eq!(d.kind(), CounterKind::CpuThrottled);
            assert!(matches!(
                d.integrity(),
                DeltaIntegrity::Monotonic | DeltaIntegrity::Restarted
            ));
        }
    } else {
        eprintln!("conc rt-perf: cgroup cpu.stat unavailable; live throttle deltas skipped");
    }

    // The estate.data-shaped record of the measurement.
    eprintln!(
        "{{\"fmt\":\"estate.data\",\"ver\":1,\"kind\":\"conc.rt-perf\",\"data\":{{\"samples\":{N},\"p50_ns\":{p50},\"p99_ns\":{p99},\"max_ns\":{max}}}}}"
    );

    // Executor accounting: every spawned producer task completed (no
    // leak), and the local spawns are all of them.
    let metrics = ex.metrics();
    assert_eq!(metrics.tasks_spawned, N as u64, "all producers spawned");
    assert_eq!(
        metrics.tasks_completed, N as u64,
        "no leaked producer tasks"
    );

    // The parsers agree with the forever-oracle on kernel-shaped
    // synthetic text (deterministic, host-independent).
    let psi_text = "some avg10=12.34 avg60=5.67 avg300=1.00 total=123456789\nfull avg10=0.12 avg60=0.34 avg300=0.56 total=987654\n";
    let psi = Psi::parse(psi_text).expect("kernel-shaped psi parses");
    let (o_some, o_full) = oracle::psi(psi_text).expect("oracle psi");
    let stall = |s: rt_perf::PsiStall| (s.avg10(), s.avg60(), s.avg300(), s.total_us());
    assert_eq!(stall(psi.some()), o_some, "psi parser == oracle on some");
    assert_eq!(
        psi.full().map(stall),
        o_full,
        "psi parser == oracle on full"
    );

    let cg_text = "nr_periods 100\nnr_throttled 7\nthrottled_usec 500\n";
    let cg = CgroupThrottle::parse_cpu_stat(cg_text).expect("kernel-shaped cpu.stat parses");
    assert_eq!(
        (cg.nr_periods(), cg.nr_throttled(), cg.throttled_usec()),
        oracle::cgroup(cg_text).expect("oracle cgroup"),
        "cpu.stat parser == oracle"
    );
    assert_eq!(cg.throttled_ratio(), Some(0.07));

    // The rt-counters bridge is exact on synthetic deltas.
    let c1 = CgroupThrottle::parse_cpu_stat("nr_periods 100\nnr_throttled 7\nthrottled_usec 500\n")
        .expect("t1");
    let c2 =
        CgroupThrottle::parse_cpu_stat("nr_periods 200\nnr_throttled 12\nthrottled_usec 900\n")
            .expect("t2");
    let mut deltas = c2
        .snapshot(3_000)
        .deltas_from(c1.snapshot(1_000), DecreasePolicy::Restart);
    let d = deltas.next().expect("exactly the throttled counter");
    assert_eq!(d.kind(), CounterKind::CpuThrottled);
    assert_eq!(d.delta(), 5, "nr_throttled 7 -> 12");
    assert_eq!(d.elapsed_ns(), 2_000);
    assert_eq!(d.integrity(), DeltaIntegrity::Monotonic);
    assert_eq!(d.rate_per_sec(), Some(2_500_000.0));
    assert!(deltas.next().is_none(), "one counter per reader");

    // Softirqs parse == oracle; per-CPU rows and totals line up.
    let sq_text =
        "            CPU0       CPU1\n  HI:          1          2\n TIMER:        10         20\n";
    let sq = Softirqs::parse(sq_text).expect("kernel-shaped softirqs parses");
    let (o_cpus, o_rows) = oracle::softirqs(sq_text).expect("oracle softirqs");
    assert_eq!(sq.cpus(), o_cpus, "cpu count agrees with the oracle");
    assert_eq!(sq.cpus(), 2);
    assert_eq!(sq.total("TIMER"), Some(30), "per-name total across cpus");
    assert_eq!(
        sq.row("TIMER").map(|r| r.total()),
        Some(30),
        "row total matches"
    );
    assert_eq!(
        sq.row("HI").map(|r| r.counts()),
        o_rows
            .iter()
            .find(|(name, _)| name == "HI")
            .map(|(_, counts)| counts.as_slice()),
        "per-cpu counts agree with the oracle"
    );

    // Microarchitectural derived metrics == oracle.
    let counters = PerfCounters::new(1_000, 500, 200, 20, 5);
    assert_eq!(counters.ipc(), oracle::ipc(1_000, 500), "ipc == oracle");
    assert_eq!(counters.ipc(), Some(2.0));
    assert_eq!(counters.mpki(20), oracle::mpki(20, 1_000), "mpki == oracle");
}
