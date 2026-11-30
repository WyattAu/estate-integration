//! algo-kit composition suite (A2 opener): the three seed crates compose
//! against each other and against std, via their exact published pins.
//! These tests verify RELEASED artifacts (see Cargo.toml pin policy).

#![forbid(unsafe_code)]
#![allow(clippy::expect_used)]
#![allow(clippy::unwrap_used)]

use algo_accum::{neumaier_sum, oracle, Welford};
use algo_rng::{Pcg32, SplitMix64, Xorshift128Plus};

/// Published SplitMix64 literature vector: seed 0 first output.
#[test]
fn splitmix_known_vector() {
    let mut rng = SplitMix64::new(0);
    assert_eq!(rng.next_u64(), 0xE220_A839_7B1D_CDAF);
}

/// Seeding determinism: same seed, identical sequence, two instances.
#[test]
fn seeding_is_deterministic() {
    let seed = 0x9E37_79B9_7F4A_7C15_u64;
    let mut a = Xorshift128Plus::new([seed, seed ^ 0x1234]).expect("non-zero state");
    let mut b = Xorshift128Plus::new([seed, seed ^ 0x1234]).expect("non-zero state");
    for _ in 0..64 {
        assert_eq!(a.next_u64(), b.next_u64());
    }
    let mut p1 = Pcg32::new(seed, 0);
    let mut p2 = Pcg32::new(seed, 0);
    for _ in 0..64 {
        assert_eq!(p1.next_u32(), p2.next_u32());
    }
}

/// Xorshift128+ rejects the forbidden all-zero state by returning None.
#[test]
fn xorshift_rejects_zero_state() {
    assert!(Xorshift128Plus::new([0, 0]).is_none());
}

/// Accumulator dominates the naive fold on adversarial magnitudes
/// (huge + tiny alternating), the exact pattern the estate survey flagged
/// in naive GARCH/Pearson folds.
#[test]
fn neumaier_dominates_naive_on_mixed_magnitudes() {
    let xs: Vec<f64> = (0..1024)
        .map(|i| {
            if i % 2 == 0 {
                1e12 + f64::from(i as u16)
            } else {
                1e-3 * f64::from((i % 7) as u16 + 1)
            }
        })
        .collect();
    let naive = oracle::naive_sum(xs.iter().copied());
    let neumaier = neumaier_sum(xs.iter().copied());
    // Exact reference in scaled integers: every term is either an integer
    // (1e12 + i) or an integer multiple of 1e-3, so multiplying by 1000 makes
    // the whole sum exact in i128 (no floating point anywhere in the reference).
    let exact_scaled: i128 = (0..1024_i64)
        .map(|i| {
            if i % 2 == 0 {
                (1_000_000_000_000_i128 + i as i128) * 1000
            } else {
                (i % 7) as i128 + 1
            }
        })
        .sum();
    // One rounding at the end, <= 0.5 ulp.
    let exact = exact_scaled as f64 / 1000.0;
    assert!(
        (neumaier - exact).abs() <= (naive - exact).abs(),
        "neumaier {neumaier} vs naive {naive} vs exact {exact}"
    );
}

/// Welford matches the two-pass oracle; branchless lower_bound agrees with
/// std::slice::partition_point (the omni-tick rewrite's job).
#[test]
fn welford_and_lower_bound_match_references() {
    let xs: Vec<f64> = (0..200).map(|i| (i as f64) * 0.5).collect();
    let mut w = Welford::new();
    for x in &xs {
        w.push(*x);
    }
    let (mean, var) = oracle::naive_moments(&xs).expect("non-empty");
    assert!((w.mean() - mean).abs() <= 1e-9);
    assert!((w.sample_variance().expect("n>=2") - var).abs() <= 1e-6);

    let sorted: Vec<f64> = (0..500).step_by(3).map(|x| x as f64).collect();
    for target in [-5.0, 0.0, 1.0, 4.0, 5.0, 499.0, 500.0, 1000.0] {
        let got = algo_search::lower_bound(&sorted, target);
        let std_ref = sorted.partition_point(|x| *x < target);
        assert_eq!(got, std_ref, "target {target}");
    }
}

/// algo-stream: the nearest-rank contracts (integer-exact and float-q)
/// on released artifacts, against the sorted samples the gate shapes use.
#[test]
fn algo_stream_rank_contracts() {
    let mut samples: Vec<f64> = (0..1000).map(|i| (i * i) as f64 * 0.5).collect();
    samples.sort_by(f64::total_cmp);
    // integer-exact p99: rank ceil(1000 * 99/100) = 990 -> index 989
    assert_eq!(
        algo_stream::nearest_rank_index(1000, 99, 100),
        Some(989),
        "definition"
    );
    assert_eq!(
        algo_stream::nearest_rank(&samples, 99, 100),
        samples.get(989),
        "integer-exact selection"
    );
    // float-q contract on the same slice
    // p99.9 at 1000 samples: both contracts give rank 999 -> index 998
    // (the float path: ceil(0.999*1000) = ceil(998.999...) = 999; the
    // integer path: ceil(999) = 999).
    let p999_float = algo_stream::nearest_rank_fraction(&samples, 0.999).expect("in range");
    assert_eq!(Some(p999_float), samples.get(998), "float q at p99.9");
    let p999_exact = algo_stream::nearest_rank(&samples, 999, 1_000).expect("in range");
    assert_eq!(Some(p999_exact), samples.get(998), "integer-exact at p99.9");

    // The two contracts agree on this slice across the whole percentile
    // range (probed exhaustively at n=1000: every q from i/1000 selects
    // the same sample both ways; the crate documents that float
    // representability CAN diverge from the integer fraction - e.g. a q
    // literal rounded one ulp low - which is why they are separate
    // functions rather than one doing both).
    for (num, den) in [
        (1, 1000),
        (100, 1000),
        (500, 1000),
        (990, 1000),
        (999, 1000),
    ] {
        let exact = algo_stream::nearest_rank(&samples, num, den).expect("non-empty");
        let as_q = f64::from(num as u16) / f64::from(den as u16);
        let float = algo_stream::nearest_rank_fraction(&samples, as_q).expect("in range");
        assert_eq!(exact, float, "contracts agree at {num}/{den}");
    }
    // and the refusal edges
    assert_eq!(algo_stream::nearest_rank_index(0, 99, 100), None);
    assert_eq!(algo_stream::nearest_rank::<f64>(&[], 99, 100), None);
}
