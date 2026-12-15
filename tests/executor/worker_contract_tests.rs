// =============================================================================
//    Copyright (c) 2025 - 2026 Haixing Hu.
//
//    SPDX-License-Identifier: Apache-2.0
//
//    Licensed under the Apache License, Version 2.0.
// =============================================================================

use std::sync::Arc;
use std::sync::mpsc;
use std::thread;
use std::time::Duration;

use qubit_atomic::Atomic;
use qubit_clock::ManualMonotonicClock;
use qubit_clock::MonotonicClock;
use qubit_clock::MonotonicInstant;
use qubit_clock::TimeError;
use qubit_clock::Timer;
use qubit_clock::TimerFuture;
use qubit_retry::AttemptFailure;
use qubit_retry::BackoffPolicy;
use qubit_retry::RetryCancellationToken;
use qubit_retry::RetryConfig;
use qubit_retry::RetryContext;
use qubit_retry::RetryDecision;
use qubit_retry::RetryErrorReason;
use qubit_retry::RetryFallback;
use qubit_retry::RetryPolicy;
use qubit_retry::RetryTimeoutScope;
use qubit_retry::WorkerRetry;

use crate::support::UnitTestError;
use crate::support::run_worker_test;
use crate::support::wait_for_cancellation;

/// Timer that advances time only when a caller incorrectly registers a
/// relative delay, making deadline drift externally observable.
struct RegistrationAdvancingTimer {
    clock: Arc<ManualMonotonicClock>,
    timer: Arc<dyn Timer>,
    registered_deadline: mpsc::Sender<MonotonicInstant>,
    registrations: Atomic<u32>,
}

impl Timer for RegistrationAdvancingTimer {
    fn clock(&self) -> &dyn MonotonicClock {
        self.clock.as_ref()
    }

    fn at(&self, deadline: MonotonicInstant) -> Result<TimerFuture, TimeError> {
        if self.registrations.fetch_inc() == 1 {
            self.registered_deadline
                .send(deadline)
                .expect("test receiver remains available");
        }
        self.timer.at(deadline)
    }

    fn after(&self, duration: Duration) -> Result<TimerFuture, TimeError> {
        self.clock
            .advance(Duration::from_secs(6))
            .expect("advance registration clock");
        let deadline = self.clock.now().checked_add(duration)?;
        self.at(deadline)
    }
}

#[test]
fn test_worker_facade_retries_with_cooperative_token() {
    let policy = RetryPolicy::builder().max_attempts(2).build().unwrap();
    let retry = RetryConfig::<UnitTestError>::builder()
        .policy(policy)
        .fallback(RetryFallback::Retry)
        .build()
        .expect("valid config");
    let attempts = Arc::new(Atomic::<u32>::new(0));
    let result = WorkerRetry::new(&retry)
        .run({
            let attempts = Arc::clone(&attempts);
            move |_| {
                if attempts.fetch_inc() == 0 {
                    Err(UnitTestError)
                } else {
                    Ok(9_u32)
                }
            }
        })
        .expect("second worker attempt succeeds");
    assert_eq!(*result.value(), 9);
}

#[test]
fn test_worker_attempt_timeout_has_a_distinct_terminal_reason() {
    run_worker_test(|| {
        let policy = RetryPolicy::builder().max_attempts(1).build().unwrap();
        let retry = RetryConfig::<UnitTestError>::builder()
            .policy(policy)
            .fallback(RetryFallback::Retry)
            .build()
            .expect("valid config");
        let clock = ManualMonotonicClock::new_shared();
        let operation_clock = Arc::clone(&clock);
        let watchdog_fired = Arc::new(Atomic::<bool>::new(false));
        let operation_watchdog = Arc::clone(&watchdog_fired);
        let error = WorkerRetry::new(&retry)
            .timer(clock.new_timer())
            .hard_attempt_timeout(Duration::from_millis(1))
            .cancellation_grace(Duration::from_millis(50))
            .run(move |token| {
                operation_clock
                    .advance(Duration::from_millis(1))
                    .expect("expire admitted attempt");
                wait_for_cancellation(&token, &operation_watchdog);
                Err::<(), _>(UnitTestError)
            })
            .unwrap_err();

        assert!(matches!(
            error.reason(),
            RetryErrorReason::TimedOut {
                scope: RetryTimeoutScope::Attempt,
            }
        ));
        assert!(!watchdog_fired.load(), "worker cancellation watchdog fired");
    });
}

#[test]
fn test_worker_shorter_flow_timeout_reports_flow_source() {
    run_worker_test(|| {
        let policy = RetryPolicy::builder().max_attempts(1).build().unwrap();
        let retry = RetryConfig::<UnitTestError>::builder()
            .policy(policy)
            .build()
            .expect("valid config");
        let clock = ManualMonotonicClock::new_shared();
        let operation_clock = Arc::clone(&clock);
        let watchdog_fired = Arc::new(Atomic::<bool>::new(false));
        let operation_watchdog = Arc::clone(&watchdog_fired);
        let error = WorkerRetry::new(&retry)
            .timer(clock.new_timer())
            .hard_attempt_timeout(Duration::from_secs(1))
            .hard_flow_timeout(Duration::from_millis(10))
            .cancellation_grace(Duration::from_millis(50))
            .run(move |token| {
                operation_clock
                    .advance(Duration::from_millis(10))
                    .expect("expire admitted attempt");
                wait_for_cancellation(&token, &operation_watchdog);
                Err::<(), _>(UnitTestError)
            })
            .expect_err("flow timeout should terminate retry");

        assert!(matches!(
            error.reason(),
            RetryErrorReason::TimedOut {
                scope: RetryTimeoutScope::Flow,
            }
        ));
        assert!(!watchdog_fired.load(), "worker cancellation watchdog fired");
    });
}

#[test]
fn test_worker_flow_timeout_preempts_every_rule_decision() {
    run_worker_test(|| {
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
            let operation_clock = Arc::clone(&clock);
            let watchdog_fired = Arc::new(Atomic::<bool>::new(false));
            let operation_watchdog = Arc::clone(&watchdog_fired);
            let error = WorkerRetry::new(&retry)
                .timer(clock.new_timer())
                .hard_flow_timeout(Duration::from_millis(10))
                .cancellation_grace(Duration::from_millis(50))
                .run(move |token| {
                    operation_clock
                        .advance(Duration::from_millis(10))
                        .expect("expire flow deadline");
                    wait_for_cancellation(&token, &operation_watchdog);
                    Err::<(), _>(UnitTestError)
                })
                .expect_err("active attempt flow timeout is terminal");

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
            assert!(!watchdog_fired.load(), "worker cancellation watchdog fired");
        }
    });
}

#[test]
fn test_worker_flow_timeout_caps_retry_sleep() {
    let clock = ManualMonotonicClock::new_shared();
    let worker_clock = Arc::clone(&clock);
    let attempts = Arc::new(Atomic::<u32>::new(0));
    let operation_attempts = Arc::clone(&attempts);
    let cancellation = RetryCancellationToken::new();
    let worker_cancellation = cancellation.clone();
    let (failed_sender, failed_receiver) = mpsc::channel();
    let handle = thread::spawn(move || {
        let policy = RetryPolicy::builder()
            .max_attempts(2)
            .backoff(BackoffPolicy::fixed(Duration::from_millis(500)))
            .build()
            .unwrap();
        let config = RetryConfig::<UnitTestError>::builder()
            .policy(policy)
            .observer(move |_: &AttemptFailure<UnitTestError>, _: &RetryContext| {
                failed_sender.send(()).expect("test controller alive");
            })
            .fallback(RetryFallback::Retry)
            .build()
            .expect("valid config");
        WorkerRetry::new(&config)
            .timer(worker_clock.new_timer())
            .hard_flow_timeout(Duration::from_millis(10))
            .cancellation_token(worker_cancellation)
            .run(move |_| {
                operation_attempts.fetch_inc();
                Err::<(), _>(UnitTestError)
            })
            .map_err(Box::new)
            .map_err(Box::new)
    });
    let failed = failed_receiver.recv_timeout(Duration::from_secs(1)).is_ok();
    let deadline = if failed {
        clock.wait_for_next_deadline(Duration::from_secs(1))
    } else {
        None
    };
    if deadline.is_some() {
        clock.advance(Duration::from_millis(10)).expect("expire capped backoff");
    } else {
        cancellation.cancel();
    }
    let error = handle
        .join()
        .expect("worker controller completed")
        .expect_err("flow timeout");
    assert!(
        failed && deadline.is_some(),
        "backoff must register its capped deadline"
    );
    assert!(matches!(
        error.reason(),
        RetryErrorReason::TimedOut {
            scope: RetryTimeoutScope::Flow,
            ..
        }
    ));
    assert_eq!(attempts.load(), 1);
    assert_eq!(error.context().total_elapsed(), Duration::from_millis(10));
}

/// Flow timeout remains anchored at flow start when registering a backoff
/// timer.
#[test]
#[allow(clippy::result_large_err)]
fn test_worker_backoff_registration_does_not_move_flow_deadline() {
    let clock = ManualMonotonicClock::new_shared();
    let (deadline_sender, deadline_receiver) = mpsc::channel();
    let timer: Arc<dyn Timer> = Arc::new(RegistrationAdvancingTimer {
        timer: clock.new_timer(),
        clock: Arc::clone(&clock),
        registered_deadline: deadline_sender,
        registrations: Atomic::<u32>::new(0),
    });
    let attempts = Arc::new(Atomic::<u32>::new(0));
    let operation_attempts = Arc::clone(&attempts);
    let handle = thread::spawn(move || {
        let policy = RetryPolicy::builder()
            .max_attempts(2)
            .backoff(BackoffPolicy::fixed(Duration::from_secs(20)))
            .build()
            .expect("valid retry policy");
        let config = RetryConfig::<UnitTestError>::builder()
            .policy(policy)
            .fallback(RetryFallback::Retry)
            .build()
            .expect("valid config");
        WorkerRetry::new(&config)
            .timer(timer)
            .hard_flow_timeout(Duration::from_secs(10))
            .run(move |_| {
                operation_attempts.fetch_inc();
                Err::<(), _>(UnitTestError)
            })
    });

    let deadline = deadline_receiver
        .recv_timeout(Duration::from_secs(1))
        .expect("backoff timer registration");
    assert_eq!(deadline.elapsed_since_origin(), Duration::from_secs(10));
    clock.advance(Duration::from_secs(20)).expect("reach flow deadline");
    let error = handle
        .join()
        .expect("worker runner joins")
        .expect_err("flow deadline expires during backoff");
    assert!(matches!(
        error.reason(),
        RetryErrorReason::TimedOut {
            scope: RetryTimeoutScope::Flow,
            ..
        }
    ));
    assert_eq!(attempts.load(), 1);
}
