// =============================================================================
//    Copyright (c) 2025 - 2026 Haixing Hu.
//
//    SPDX-License-Identifier: Apache-2.0
//
//    Licensed under the Apache License, Version 2.0.
// =============================================================================
//! Tokio execution facade for the policy-based retry API.

use std::future::Future;
use std::num::NonZeroU32;
use std::sync::Arc;
use std::time::Duration;

use qubit_clock::Timer;
use qubit_clock::TokioTimer;

use super::async_retry::AsyncRetry;
use super::retry_config::RetryConfig;
use crate::RetryCancellationToken;
use crate::RetryError;
use crate::RetryRandomSource;
use crate::RetrySuccess;

/// Tokio retry execution with explicit attempt and flow timeout controls.
///
/// This facade preserves the Tokio-backed default timer while sharing the
/// runtime-independent retry implementation with [`AsyncRetry`].
///
/// # Type Parameters
/// - `'a`: Lifetime of the borrowed retry configuration.
/// - `E`: Application error produced by each attempt.
///
/// # Examples
///
/// ```
/// use qubit_retry::RetryConfig;
/// use qubit_retry::TokioRetry;
///
/// # fn main() -> Result<(), Box<dyn std::error::Error>> {
/// let runtime = tokio::runtime::Builder::new_current_thread()
///     .enable_time()
///     .build()?;
/// runtime.block_on(async {
///     let config = RetryConfig::<&str>::builder().max_attempts(1).build()?;
///     let success = TokioRetry::new(&config)
///         .run(|| async { Ok::<u64, &str>(7) })
///         .await.expect("one attempt succeeds");
///     assert_eq!(*success.value(), 7);
///     assert_eq!(success.context().attempts(), 1);
///     Ok::<(), Box<dyn std::error::Error>>(())
/// })?;
/// # Ok(())
/// # }
/// ```
#[must_use]
pub struct TokioRetry<'a, E> {
    /// Runtime-independent async facade configured for this execution.
    inner: AsyncRetry<'a, E>,
}

impl<'a, E: 'static> TokioRetry<'a, E> {
    /// Creates a Tokio retry executor from one immutable configuration.
    ///
    /// # Parameters
    /// - `config`: Configuration that must outlive this facade.
    ///
    /// # Returns
    /// A Tokio-backed async execution facade.
    #[inline]
    pub fn new(config: &'a RetryConfig<E>) -> Self {
        Self {
            inner: AsyncRetry::new(config),
        }
    }

    /// Sets the maximum duration of one admitted attempt.
    ///
    /// # Parameters
    /// - `timeout`: Hard duration for one attempt.
    ///
    /// # Returns
    /// This facade with the selected timeout.
    #[inline]
    pub fn hard_attempt_timeout(mut self, timeout: Duration) -> Self {
        self.inner = self.inner.hard_attempt_timeout(timeout);
        self
    }

    /// Sets the deadline for the entire flow using the configured monotonic
    /// clock.
    ///
    /// # Parameters
    /// - `timeout`: Duration measured by the configured timer's monotonic
    ///   clock.
    ///
    /// # Returns
    /// This facade with the selected timeout.
    #[inline]
    pub fn hard_flow_timeout(mut self, timeout: Duration) -> Self {
        self.inner = self.inner.hard_flow_timeout(timeout);
        self
    }

    /// Sets the cooperative cancellation token observed by this execution.
    ///
    /// # Parameters
    /// - `token`: Token shared with the caller.
    ///
    /// # Returns
    /// This facade observing the supplied token.
    #[inline]
    pub fn cancellation_token(mut self, token: RetryCancellationToken) -> Self {
        self.inner = self.inner.cancellation_token(token);
        self
    }

    /// Injects a timer and clock, primarily for deterministic tests.
    ///
    /// # Parameters
    /// - `timer`: Shared timer and monotonic clock.
    ///
    /// # Returns
    /// This facade using the supplied timer instead of its Tokio default.
    #[inline]
    pub fn timer(mut self, timer: Arc<dyn Timer>) -> Self {
        self.inner = self.inner.timer(timer);
        self
    }

    /// Injects the random source used by backoff jitter.
    ///
    /// # Parameters
    /// - `random_source`: Shared retry random source.
    ///
    /// # Returns
    /// This facade using the supplied random source.
    #[inline]
    pub fn random_source(mut self, random_source: Arc<dyn RetryRandomSource>) -> Self {
        self.inner = self.inner.random_source(random_source);
        self
    }

    /// Executes one future per attempt on the current Tokio runtime.
    ///
    /// The Tokio timer is selected when this future is polled. The operation
    /// factory runs once for each admitted attempt.
    ///
    /// # Type Parameters
    /// - `T`: Successful value returned to the caller.
    /// - `F`: Factory that creates one operation future per attempt.
    /// - `Fut`: Future produced by the operation factory.
    ///
    /// # Parameters
    /// - `operation`: Factory creating one future for each admitted attempt.
    ///
    /// # Returns
    /// The successful value with its execution context, or the terminal retry
    /// error with its context.
    ///
    /// # Errors
    /// Returns the terminal attempt, cancellation, timeout, budget, callback,
    /// or infrastructure failure.
    ///
    /// # Panics
    /// Operation panics unwind through the caller. Polling this future outside
    /// a Tokio runtime with an enabled time driver may also panic.
    #[allow(
        clippy::result_large_err,
        reason = "the public error intentionally retains lossless terminal context"
    )]
    pub async fn run<T, F, Fut>(&self, mut operation: F) -> Result<RetrySuccess<T>, RetryError<E>>
    where
        F: FnMut() -> Fut,
        Fut: Future<Output = Result<T, E>>,
    {
        self.run_with_attempt(move |_| operation()).await
    }

    /// Executes one future per admitted attempt and passes its one-based
    /// ordinal.
    ///
    /// The factory is called after admission commits and before its future is
    /// polled. Ordinals start at one and reset for each call; failed admission
    /// does not invoke the factory. The future need not be `Send` or `'static`.
    /// The Tokio timer is selected when this future is polled. Panics
    /// propagate.
    ///
    /// # Type Parameters
    /// - `T`: Successful value returned to the caller.
    /// - `F`: Factory that creates one operation future per admitted attempt.
    /// - `Fut`: Future produced by the operation factory.
    ///
    /// # Parameters
    /// - `operation`: Factory receiving the admitted attempt ordinal.
    ///
    /// # Returns
    /// The successful value with its execution context, or the terminal retry
    /// error with its context.
    ///
    /// # Errors
    /// Returns the terminal attempt, cancellation, timeout, budget, callback,
    /// or infrastructure failure.
    ///
    /// # Panics
    /// Operation panics unwind through the caller. Polling this future outside
    /// a Tokio runtime with an enabled time driver may also panic.
    #[allow(
        clippy::result_large_err,
        reason = "the public error intentionally retains lossless terminal context"
    )]
    pub async fn run_with_attempt<T, F, Fut>(&self, operation: F) -> Result<RetrySuccess<T>, RetryError<E>>
    where
        F: FnMut(NonZeroU32) -> Fut,
        Fut: Future<Output = Result<T, E>>,
    {
        let default_timer = TokioTimer::current();
        self.inner.run_with_default_timer(&default_timer, operation).await
    }
}
