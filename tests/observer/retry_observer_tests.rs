// =============================================================================
//    Copyright (c) 2025 - 2026 Haixing Hu.
//
//    SPDX-License-Identifier: Apache-2.0
//
//    Licensed under the Apache License, Version 2.0.
// =============================================================================

use std::sync::Arc;

use qubit_atomic::Atomic;

use qubit_retry::AttemptFailure;
use qubit_retry::RetryContext;
use qubit_retry::RetryObserver;

#[test]
fn test_observer_trait_accepts_function_callbacks() {
    let calls = Arc::new(Atomic::<usize>::new(0));
    let captured = Arc::clone(&calls);
    let callback = move |failure: &AttemptFailure<()>, context: &RetryContext| {
        assert_eq!(failure, &AttemptFailure::Error(()));
        assert_eq!(context.attempts(), 0);
        captured.fetch_inc();
    };
    let observer: Box<dyn RetryObserver<()>> = Box::new(callback);
    observer.on_attempt_failed(&AttemptFailure::Error(()), &RetryContext::new(0, 1));
    assert_eq!(calls.load(), 1);
}
