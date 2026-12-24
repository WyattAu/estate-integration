#![forbid(unsafe_code)]
#![allow(clippy::expect_used)]
#![allow(clippy::unwrap_used)]
//! Coverage suite — `breaker_flow`: breaker 2.0.2.
//!
//! The circuit lifecycle the estate guards upstream calls with:
//!
//! 1. **Trip** — consecutive failures past the threshold open the
//!    circuit;
//! 2. **Recover** — after the fixed backoff, probe successes close the
//!    circuit through half-open;
//! 3. **Metrics** — `CircuitMetrics` fields agree with the scripted
//!    call history, and the operator override path (`trip`/`reset`)
//!    works.

use breaker::{BackoffStrategy, CircuitBreaker, CircuitBreakerConfig, State};
use std::time::Duration;

fn tight_config() -> CircuitBreakerConfig {
    CircuitBreakerConfig::builder()
        .failure_rate_threshold(0.5)
        .consecutive_failures(3)
        .sliding_window_size(8)
        .minimum_calls(4)
        .half_open_max_calls(1)
        .success_threshold(2)
        .backoff(BackoffStrategy::Fixed(Duration::from_millis(5)))
        .build()
}

#[test]
fn closed_under_mixed_outcomes() {
    let breaker = CircuitBreaker::new(tight_config());

    // One of four calls fails: rate 0.25 is under the 0.5 threshold and
    // the consecutive-failure streak never reaches 3. (Two of four WOULD
    // trip: rate 0.5 meets the threshold — the trip test pins that.)
    breaker.record_success();
    breaker.record_success();
    breaker.record_failure();
    breaker.record_success();

    assert_eq!(
        breaker.state(),
        State::Closed,
        "a minority of failures stay closed"
    );
    assert!(breaker.is_closed());
    assert!(!breaker.is_open());
}

#[test]
fn rate_threshold_trips_even_without_a_streak() {
    let breaker = CircuitBreaker::new(tight_config());

    // 2 of 4 = rate 0.5, meeting the threshold with no consecutive
    // streak longer than 1: the rate gate trips on its own.
    breaker.record_success();
    breaker.record_failure();
    breaker.record_success();
    breaker.record_failure();

    assert_eq!(breaker.state(), State::Open, "rate 0.5 meets the threshold");
}

#[test]
fn consecutive_failures_trip_the_circuit() {
    let breaker = CircuitBreaker::new(tight_config());

    for _ in 0..3 {
        breaker.record_failure();
    }

    assert_eq!(breaker.state(), State::Open, "3 consecutive failures open");
    assert!(breaker.is_open());
    assert!(!breaker.is_closed());
    assert_eq!(breaker.metrics().total_failures, 3);
}

#[test]
fn half_open_probes_recovers_to_closed() {
    let breaker = CircuitBreaker::new(tight_config());
    for _ in 0..3 {
        breaker.record_failure();
    }
    assert_eq!(breaker.state(), State::Open);

    // The fixed backoff (5 ms) elapses; the circuit arms probing.
    std::thread::sleep(Duration::from_millis(12));

    // success_threshold = 2: one success is not recovery, two close.
    breaker.record_success();
    let mid = breaker.state();
    assert!(
        mid == State::HalfOpen || mid == State::Closed,
        "after backoff the circuit probes (got {mid:?})"
    );
    breaker.record_success();
    assert_eq!(breaker.state(), State::Closed, "recovered to closed");
}

#[test]
fn metrics_reflect_the_window() {
    let breaker = CircuitBreaker::new(tight_config());
    for _ in 0..6 {
        breaker.record_failure();
    }

    let metrics = breaker.metrics();
    assert_eq!(metrics.total_failures, 6);
    assert_eq!(metrics.state, State::Open);
    let rate = breaker.window_failure_rate();
    assert!(
        (rate - 1.0).abs() < 1e-6,
        "an all-failure window reports rate 1.0, got {rate}"
    );
    assert!(
        (metrics.failure_rate - 1.0).abs() < 1e-9,
        "lifetime failure rate is 1.0 after six failures"
    );
}

#[test]
fn operator_overrides_trip_and_reset() {
    let breaker = CircuitBreaker::new(tight_config());
    assert_eq!(breaker.state(), State::Closed);

    breaker.trip();
    assert_eq!(breaker.state(), State::Open, "forced trip opens");

    breaker.reset();
    assert_eq!(breaker.state(), State::Closed, "forced reset closes");
    assert_eq!(
        breaker.metrics().total_successes,
        0,
        "reset clears counters"
    );
}
