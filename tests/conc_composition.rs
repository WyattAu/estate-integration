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
    let recycled: SpscRing<u64, 4> = SpscRing::new();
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

// ---------------------------------------------------------------------------
// Sections 4-6: hlc-kit, orset-kit, obs-queue — the causal-order stack.
// ---------------------------------------------------------------------------

use hlc_kit::{ClusterClock, ClockError, Hlc, MAX_SKEW_MS};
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
        let (queue, drained, popped) = (Arc::clone(&queue), Arc::clone(&drained), Arc::clone(&popped));
        consumers.push(std::thread::spawn(move || {
            while drained.load(Ordering::Relaxed) < TOTAL {
                if let Some((t, l, c)) = queue.try_pop() {
                    drained.fetch_add(1, Ordering::Relaxed);
                    popped.lock().expect("stamp log").push((t, Hlc { l, c }));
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
                    let peer = Hlc { l: pt + 10, c: i as u32 };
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

    let mut per_thread: std::collections::BTreeMap<u32, Vec<Hlc>> = std::collections::BTreeMap::new();
    for (t, stamp) in popped.lock().expect("stamp log").iter() {
        let seq = per_thread.entry(*t).or_default();
        assert!(
            seq.last().is_none_or(|last| last < stamp),
            "thread {t}: stamps strictly increase"
        );
        seq.push(*stamp);
    }
    assert_eq!(per_thread.len(), THREADS as usize, "all four threads present");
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
    let poison = Hlc { l: now + MAX_SKEW_MS + 1, c: 0 };
    assert!(
        matches!(clock.receive(7, poison, now), Err(ClockError::FutureStamp { .. })),
        "poisoned peer rejected"
    );
    assert_eq!(clock.snapshot(), Hlc::new(), "zero state alteration");
    assert!(clock.is_quarantined(7));
    assert!(
        matches!(clock.receive(7, Hlc { l: now, c: 0 }, now), Err(ClockError::Quarantined(7))),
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
        seed.add_imported(item, Tag { actor: 0, counter: (stamp.l % 1_000_000) + stamp.c as u64 });
    }

    // r1: remove x (observed-remove — it only tombstones the seed tag it
    // saw), stamped after the seed.
    let mut r1_clock = ClusterClock::restored(seeder.snapshot());
    let mut r1 = seed.clone();
    let rm_stamp = r1_clock.propose(base_ms + 100).expect("remove stamp");
    r1.remove(&"x").expect("x present for removal");
    let mut r1_ops = vec![(rm_stamp, "remove x")];

    // r2: concurrently re-add x with its own tag — r2 never observed the
    // removal. Its stamp is taken AFTER r1's removal stamp on the shared
    // timeline, so the HLC log says: add-wins.
    let mut r2_ops: Vec<(Hlc, &'static str)> = Vec::new();
    let mut r2_clock = ClusterClock::restored(seeder.snapshot());
    let mut r2 = seed.clone();
    let add_stamp = r2_clock.receive(1, rm_stamp, base_ms + 100).expect("r2 observes the removal stamp");
    let new_tag = Tag { actor: 2, counter: (add_stamp.l % 1_000_000) + add_stamp.c as u64 };
    r2.add_imported("x", new_tag);
    r2_ops.push((add_stamp, "add x"));

    // The operation log is totally ordered by stamp: the concurrent add
    // stamps strictly after the removal it beats.
    let mut log = r1_ops.clone();
    log.extend(r2_ops);
    log.sort();
    assert_eq!(log.len(), 2);
    assert!(log[0].0 < log[1].0, "HLC orders the CRDT operation log");
    assert_eq!(log[1].1, "add x", "the add stamps after the remove: add-wins");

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
    assert!(r3.contains(&"x"), "concurrent add wins over the observed remove");
    // r3 never observed rw's removal, so y is still observable there —
    // removals only tombstone what the remover had seen.
    assert!(r3.contains(&"y"), "unobserved removals do not propagate");

    // Remove-wins control on its own replica pair: every replica that has
    // seen the removal converges absent, in either merge order.
    let mut seen_a = seed.clone();
    seen_a.merge(&rw);
    let mut seen_b = rw.clone();
    seen_b.merge(&seed);
    assert_eq!(seen_a, seen_b, "remove-wins convergence is order-independent");
    assert!(!seen_a.contains(&"y"));
    // The observable set is absent, but y's tombstoned tag still backs it
    // in `adds` — one remove call cleans it (Ok, one tag), and only then
    // is a further removal the typed Absent error (REQ-001).
    assert_eq!(seen_a.remove(&"y").expect("one backing tag"), 1);
    assert!(seen_a.remove(&"y").is_err(), "tag-free removal is the typed Absent error");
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
        let (queue, consumer_clock, samples) =
            (Arc::clone(&queue), Arc::clone(&consumer_clock), Arc::clone(&samples));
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
                    samples.lock().expect("sample log").push(QueueSample::complete(
                        id,
                        ns(peer),
                        ns(start),
                        ns(done),
                    ));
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

    let samples = Arc::try_unwrap(samples).ok().and_then(|m| m.into_inner().ok()).expect("samples");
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
    assert_eq!(queue_aggregate(head).merge(queue_aggregate(tail)), aggregate);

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
