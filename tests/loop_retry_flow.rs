#![forbid(unsafe_code)]
#![allow(clippy::expect_used)]
#![allow(clippy::unwrap_used)]
//! Coverage suite — `loop_retry_flow`: loop-retry 0.2.0.
//!
//! The retry workflow at the seams the estate actually retries:
//!
//! 1. **Flaky dependency** — a canned-result closure that fails twice
//!    with a retryable transport error, then succeeds; `with_backoff`
//!    drives it to `Ok` and the attempt counter proves the retry
//!    schedule;
//! 2. **Permanent failure** — a non-retryable classification short-
//!    circuits to `RetryError::FinalError` after a single attempt;
//! 3. **Exhaustion** — always-retryable errors exhaust `max_retries`
//!    with deterministic jitter (`JitterMode::Deterministic`), and the
//!    final error carries the attempt count.

use loop_retry::{with_backoff, IsRetryable, JitterMode, RetryConfig, RetryError};
use std::future::ready;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// The error taxonomy of a flaky upstream: transport failures retry,
/// rejections do not.
#[derive(Debug, Clone, PartialEq, thiserror::Error)]
enum UpstreamError {
    #[error("transport unavailable")]
    Transport,
    #[error("request rejected")]
    Rejected,
}

impl IsRetryable for UpstreamError {
    fn is_retryable(&self) -> bool {
        matches!(self, UpstreamError::Transport)
    }
}

fn patient_config() -> RetryConfig {
    RetryConfig {
        max_retries: 4,
        initial_delay: Duration::from_millis(1),
        max_delay: Duration::from_millis(8),
        backoff_multiplier: 2.0,
        jitter: true,
        jitter_mode: JitterMode::Deterministic { seed: 0xDA7A },
    }
}

#[tokio::test]
async fn succeeds_after_retryable_failures() {
    let script: Arc<[Result<String, UpstreamError>]> = vec![
        Err(UpstreamError::Transport),
        Err(UpstreamError::Transport),
        Ok(String::from("payload-3rd-try")),
    ]
    .into();
    let calls = Arc::new(AtomicU32::new(0));

    let result = with_backoff(&patient_config(), || {
        let attempt = calls.fetch_add(1, Ordering::SeqCst);
        let outcome = script
            .get(attempt as usize)
            .cloned()
            .unwrap_or_else(|| Ok(String::from("payload-3rd-try")));
        ready(outcome)
    })
    .await;

    assert_eq!(calls.load(Ordering::SeqCst), 3, "two retries then success");
    assert_eq!(
        result.expect("third attempt succeeds"),
        "payload-3rd-try",
        "the payload from the scripted success arrives"
    );
}

#[tokio::test]
async fn permanent_failure_short_circuits() {
    let calls = Arc::new(AtomicU32::new(0));
    let config = patient_config();

    let started = Instant::now();
    let result: Result<String, RetryError<UpstreamError>> = with_backoff(&config, || {
        calls.fetch_add(1, Ordering::SeqCst);
        ready(Err(UpstreamError::Rejected))
    })
    .await;

    let err = result.expect_err("rejections never retry");
    assert_eq!(
        calls.load(Ordering::SeqCst),
        1,
        "a non-retryable classification is a single attempt"
    );
    assert!(
        started.elapsed() < Duration::from_millis(500),
        "no backoff sleeps fire on a permanent rejection"
    );
    match err {
        RetryError::FinalError(inner, attempts) => {
            assert_eq!(inner, UpstreamError::Rejected);
            assert_eq!(attempts, 0, "zero retries were spent");
        }
    }
}

#[tokio::test]
async fn exhaustion_reports_attempt_count() {
    let calls = Arc::new(AtomicU32::new(0));
    let config = RetryConfig {
        max_retries: 3,
        initial_delay: Duration::from_millis(1),
        max_delay: Duration::from_millis(4),
        backoff_multiplier: 2.0,
        jitter: true,
        jitter_mode: JitterMode::Deterministic { seed: 7 },
    };

    let result: Result<String, RetryError<UpstreamError>> = with_backoff(&config, || {
        calls.fetch_add(1, Ordering::SeqCst);
        ready(Err(UpstreamError::Transport))
    })
    .await;

    let err = result.expect_err("every attempt fails");
    assert_eq!(
        calls.load(Ordering::SeqCst),
        4,
        "initial attempt + 3 retries"
    );
    match err {
        RetryError::FinalError(inner, attempts) => {
            assert_eq!(inner, UpstreamError::Transport);
            assert_eq!(attempts, 3, "the error carries the retry count");
        }
    }
}

#[tokio::test]
async fn deterministic_jitter_reproduces_delays() {
    // Same seed, same attempt sequence: the total wall clock of two
    // identical exhaustion runs matches within a small tolerance — the
    // reproducibility contract the config doc claims.
    let run = || async {
        let config = RetryConfig {
            max_retries: 3,
            initial_delay: Duration::from_millis(2),
            max_delay: Duration::from_millis(8),
            backoff_multiplier: 2.0,
            jitter: true,
            jitter_mode: JitterMode::Deterministic { seed: 0xBEAD },
        };
        let started = Instant::now();
        let _: Result<String, RetryError<UpstreamError>> =
            with_backoff(&config, || ready(Err(UpstreamError::Transport))).await;
        started.elapsed()
    };

    let a = run().await;
    let b = run().await;
    let diff = a.abs_diff(b);
    assert!(
        diff < Duration::from_millis(20),
        "deterministic jitter: runs differ by {diff:?}, expected near-identical schedules"
    );
}
