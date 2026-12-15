// =============================================================================
//    Copyright (c) 2025 - 2026 Haixing Hu.
//
//    SPDX-License-Identifier: Apache-2.0
//
//    Licensed under the Apache License, Version 2.0.
// =============================================================================

#[cfg(feature = "tokio")]
use std::future;
use std::sync::Arc;
use std::time::Duration;

use qubit_atomic::Atomic;
use qubit_clock::ManualMonotonicClock;
use qubit_clock::MonotonicClock;
use qubit_retry::AsyncRetry;
use qubit_retry::AttemptFailure;
use qubit_retry::BackoffPolicy;
use qubit_retry::RetryConfig;
use qubit_retry::RetryContext;
use qubit_retry::RetryDecision;
use qubit_retry::RetryErrorReason;
use qubit_retry::RetryFallback;
use qubit_retry::RetryPolicy;
use qubit_retry::RetryTimeoutScope;
use qubit_retry::TokioRetry;

use crate::support::UnitTestError;

#[cfg(feature = "tokio")]
#[tokio::test]
async fn test_async_facade_retries_and_preserves_success() {
    let policy = RetryPolicy::builder().max_attempts(2).build().unwrap();
    let retry = RetryConfig::<UnitTestError>::builder()
        .policy(policy)
        .fallback(RetryFallback::Retry)
        .build()
        .expect("valid config");
    let attempts = Arc::new(Atomic::<u32>::new(0));
    let result = TokioRetry::new(&retry)
        .run({
            let attempts = Arc::clone(&attempts);
            move || {
                let attempts = Arc::clone(&attempts);
                async move {
                    if attempts.fetch_inc() == 0 {
                        Err(UnitTestError)
                    } else {
                        Ok(7_u32)
                    }
                }
            }
        })
        .await
        .expect("second attempt succeeds");
    assert_eq!(*result.value(), 7);
}

#[cfg(feature = "tokio")]
#[tokio::test(start_paused = true)]
async fn test_async_attempt_timeout_has_a_distinct_terminal_reason() {
    let policy = RetryPolicy::builder().max_attempts(1).build().unwrap();
    let retry = RetryConfig::<UnitTestError>::builder()
        .policy(policy)
        .fallback(RetryFallback::Retry)
        .build()
        .expect("valid config");
    let error = TokioRetry::new(&retry)
        .hard_attempt_timeout(Duration::from_millis(1))
        .run(|| async {
            tokio::time::sleep(Duration::from_millis(20)).await;
            Err::<(), _>(UnitTestError)
        })
        .await
        .unwrap_err();

    assert!(matches!(
        error.reason(),
        RetryErrorReason::TimedOut {
            scope: RetryTimeoutScope::Attempt,
        }
    ));
}

#[cfg(feature = "tokio")]
#[tokio::test]
async fn test_async_shorter_flow_timeout_reports_flow_source() {
    let policy = RetryPolicy::builder().max_attempts(1).build().unwrap();
    let retry = RetryConfig::<UnitTestError>::builder()
        .policy(policy)
        .fallback(RetryFallback::Retry)
        .build()
        .expect("valid config");
    let clock = ManualMonotonicClock::new_shared();
    let executor = TokioRetry::new(&retry)
        .hard_attempt_timeout(Duration::from_secs(30))
        .hard_flow_timeout(Duration::from_secs(1))
        .timer(clock.new_timer());
    let future = executor.run(future::pending::<Result<(), UnitTestError>>);
    tokio::pin!(future);

    let reached = tokio::select! {
        result = &mut future => {
            panic!("retry completed before manual time advanced: {result:?}");
        }
        reached = clock.advance_to_next_deadline_async() => reached,
    };
    assert_eq!(reached.elapsed_since_origin(), Duration::from_secs(1));

    let error = future.await.expect_err("flow timeout should terminate retry");
    assert!(matches!(
        error.reason(),
        RetryErrorReason::TimedOut {
            scope: RetryTimeoutScope::Flow,
        }
    ));
}

#[cfg(feature = "tokio")]
#[tokio::test]
async fn test_async_flow_timeout_preempts_every_rule_decision() {
    for case in 0..5 {
        let rule_calls = Arc::new(Atomic::<u32>::new(0));
        let retry = RetryConfig::<UnitTestError>::builder()
            .max_attempts(2)
            .rule({
                let rule_calls = Arc::clone(&rule_calls);
                move |_: &AttemptFailure<UnitTestError>, _: &RetryContext| {
                    rule_calls.fetch_inc();
                    if case == 4 {
                        panic!("flow timeout must preempt this rule");
                    }
                    match case {
                        0 => RetryDecision::Abort,
                        1 => RetryDecision::Retry,
                        2 => RetryDecision::RetryWithHint(Duration::from_millis(5)),
                        _ => RetryDecision::Abort,
                    }
                }
            })
            .build()
            .expect("valid config");
        let clock = ManualMonotonicClock::new_shared();
        let executor = TokioRetry::new(&retry)
            .timer(clock.new_timer())
            .hard_flow_timeout(Duration::from_millis(10));
        let future = executor.run(future::pending::<Result<(), UnitTestError>>);
        tokio::pin!(future);
        let reached = tokio::select! {
            result = &mut future => panic!("retry completed before manual time advanced: {result:?}"),
            reached = clock.advance_to_next_deadline_async() => reached,
        };
        assert_eq!(reached.elapsed_since_origin(), Duration::from_millis(10));
        let error = future.await.expect_err("active attempt flow timeout is terminal");

        assert_eq!(rule_calls.load(), 0);
        assert!(matches!(
            error.reason(),
            RetryErrorReason::TimedOut {
                scope: RetryTimeoutScope::Flow,
            }
        ));
        assert!(matches!(
            error.last_failure(),
            Some(AttemptFailure::TimedOut {
                scope: RetryTimeoutScope::Flow,
            })
        ));
        assert_eq!(error.context().current_attempt(), None);
        assert_eq!(error.context().next_delay(), None);
        assert_eq!(error.context().retry_after_hint(), None);
    }
}

#[cfg(feature = "tokio")]
#[tokio::test]
async fn test_runtime_independent_async_flow_timeout_preempts_retry_hint_rule() {
    let rule_calls = Arc::new(Atomic::<u32>::new(0));
    let retry = RetryConfig::<UnitTestError>::builder()
        .max_attempts(2)
        .rule({
            let rule_calls = Arc::clone(&rule_calls);
            move |_: &AttemptFailure<UnitTestError>, _: &RetryContext| {
                rule_calls.fetch_inc();
                RetryDecision::RetryWithHint(Duration::from_millis(5))
            }
        })
        .build()
        .expect("valid config");
    let clock = ManualMonotonicClock::new_shared();
    let executor = AsyncRetry::new(&retry)
        .timer(clock.new_timer())
        .hard_flow_timeout(Duration::from_millis(10));
    let future = executor.run(future::pending::<Result<(), UnitTestError>>);
    tokio::pin!(future);
    let reached = tokio::select! {
        result = &mut future => panic!("retry completed before manual time advanced: {result:?}"),
        reached = clock.advance_to_next_deadline_async() => reached,
    };
    assert_eq!(reached.elapsed_since_origin(), Duration::from_millis(10));
    let error = future.await.expect_err("active attempt flow timeout is terminal");

    assert_eq!(rule_calls.load(), 0);
    assert!(matches!(
        error.reason(),
        RetryErrorReason::TimedOut {
            scope: RetryTimeoutScope::Flow,
        }
    ));
    assert!(matches!(
        error.last_failure(),
        Some(AttemptFailure::TimedOut {
            scope: RetryTimeoutScope::Flow,
        })
    ));
    assert_eq!(error.context().current_attempt(), None);
    assert_eq!(error.context().next_delay(), None);
    assert_eq!(error.context().retry_after_hint(), None);
}

#[cfg(feature = "tokio")]
#[tokio::test]
async fn test_async_flow_timeout_caps_retry_sleep() {
    let policy = RetryPolicy::builder()
        .max_attempts(2)
        .backoff(BackoffPolicy::fixed(Duration::from_secs(30)))
        .build()
        .unwrap();
    let retry = RetryConfig::<UnitTestError>::builder()
        .policy(policy)
        .fallback(RetryFallback::Retry)
        .build()
        .expect("valid config");
    let clock = ManualMonotonicClock::new_shared();
    let attempts = Arc::new(Atomic::<u32>::new(0));
    let executor = TokioRetry::new(&retry)
        .hard_flow_timeout(Duration::from_secs(1))
        .timer(clock.new_timer());
    let future = executor.run({
        let attempts = Arc::clone(&attempts);
        move || {
            attempts.fetch_inc();
            future::ready(Err::<(), _>(UnitTestError))
        }
    });
    tokio::pin!(future);

    let reached = tokio::select! {
        result = &mut future => {
            panic!("retry completed before manual time advanced: {result:?}");
        }
        reached = clock.advance_to_next_deadline_async() => reached,
    };
    assert_eq!(
        reached.elapsed_since_origin(),
        Duration::from_secs(1),
        "the flow deadline, not the full backoff, must drive the timer"
    );

    let error = future.await.expect_err("flow timeout should terminate retry");
    assert!(matches!(
        error.reason(),
        RetryErrorReason::TimedOut {
            scope: RetryTimeoutScope::Flow,
            ..
        }
    ));
    assert_eq!(attempts.load(), 1);
}

#[cfg(feature = "tokio")]
#[tokio::test]
async fn test_async_overflowing_backoff_is_capped_by_flow_timeout() {
    let policy = RetryPolicy::builder()
        .max_attempts(2)
        .backoff(BackoffPolicy::fixed(Duration::MAX))
        .build()
        .expect("valid policy");
    let config = RetryConfig::<UnitTestError>::builder()
        .policy(policy)
        .fallback(RetryFallback::Retry)
        .build()
        .expect("valid config");
    let clock = ManualMonotonicClock::new_shared();
    let attempts = Arc::new(Atomic::<u32>::new(0));
    let executor = TokioRetry::new(&config)
        .hard_flow_timeout(Duration::from_secs(1))
        .timer(clock.new_timer());
    let operation_clock = Arc::clone(&clock);
    let operation_attempts = Arc::clone(&attempts);
    let future = executor.run(move || {
        operation_attempts.fetch_inc();
        operation_clock
            .advance(Duration::from_nanos(1))
            .expect("advance inside the first admitted attempt");
        future::ready(Err::<(), _>(UnitTestError))
    });
    tokio::pin!(future);

    let reached = tokio::select! {
        result = &mut future => panic!("flow ended before its deadline: {result:?}"),
        reached = clock.advance_to_next_deadline_async() => reached,
    };
    assert_eq!(reached.elapsed_since_origin(), Duration::from_secs(1));

    let error = future.await.expect_err("flow deadline stops the retry");
    assert!(matches!(
        error.reason(),
        RetryErrorReason::TimedOut {
            scope: RetryTimeoutScope::Flow,
            ..
        }
    ));
    assert_eq!(error.context().attempts(), 1);
    assert_eq!(error.context().next_delay(), Some(Duration::MAX));
    assert_eq!(attempts.load(), 1);
}
