# Qubit Retry Design

[简体中文](design.zh_CN.md) · [User guide](user_guide.md) · [README](../README.md) · [API reference](https://docs.rs/qubit-retry/0.27/qubit_retry/)

This document records the maintenance contract of **qubit-retry ^0.27**. Public
usage belongs in the user guide; the invariants here govern internal changes.

## Scope and dependency direction

The engine separates validated policy, flow accounting, and execution mechanics.
It does not implement a worker pool, circuit breaker, or an async executor,
or parent/child cancellation hierarchy. SSE and custom reconnect loops may use
budget/backoff directly; they do not need a synthetic operation executor.

```mermaid
flowchart TD
    subgraph executors [Execution facades]
        F1[Retry]
        F2[AsyncRetry]
        F3[TokioRetry]
        F4[WorkerRetry]
    end
    SESS[RetrySession]
    F1 --> CFG[RetryConfig]
    F2 --> CFG
    F3 --> CFG
    F4 --> CFG
    SESS --> CFG
    CFG --> C[RetryFlowController]
    C --> S[RetryFlowState / RetryBudgetState]
    CFG --> P[RetryPolicy / BackoffState]
    CFG --> O[RetryRules / RetryObservers controls]
    F1 --> R[RetryConfig::complete]
    F2 --> R
    F3 --> R
    F4 --> R
    SESS --> R
    R --> D[Completion observers and attached diagnostics]
    F1 --> W[Timers / blocking wait / worker protocol]
    F2 --> W
    F3 --> W
    F4 --> W
    SESS --> C
    SESS --> TC[session timer.clock]
    ES[External scheduler] -. "waits for RetryAt in same clock domain" .-> TC
    ES -. "supplies operation" .-> SESS
    B[Standalone RetryBudget] --> S
```

- `RetryPolicy` validates limits and backoff only. It is serializable with `serde`
  and can be reused across multiple `RetryConfig` values.
- `RetryConfig` binds a policy to ordered rules, observers, and fallback for one
  application error type. It holds no runtime resources; cloning shares callback
  collections through reference counting.
- `RetryConfigBuilder` forwards the full `RetryPolicyBuilder` surface so callers
  can chain `.max_attempts(...)`, `.backoff(...)`, and `.rule(...)` in one builder.
  Use `.policy(prebuilt)` only when a policy already exists (JSON, shared variable,
  or helper such as `retry_once_policy()`).
- Execution facades (`Retry`, `AsyncRetry`, `TokioRetry`, `WorkerRetry`) take `&RetryConfig`,
  own per-run runtime options (timer, random source, cancellation token, hard
  timeouts, worker stack size), and delegate flow decisions to the controller.
- `policy`, `backoff`, and `budget` validate values and calculate continuation
  decisions. They do not invoke application callbacks or schedule operation execution.
- `executor/internal/flow/retry_flow_controller.rs` owns one flow's decisions and
  retained failure. State snapshots and plans separate preparation from admission.
- Async attempt/backoff outcomes and worker event/waker types stay internal.
- `AsyncRetry` uses `StdTimer` by default and standard-library future polling;
  `TokioRetry` reuses its flow with `TokioTimer` as the default. Both accept an
  injected `Arc<dyn Timer>`, so deterministic and custom timer backends remain
  available.
- `RetryConfig::complete` alone dispatches completion notifications after an
  executor returns its frozen result. It is outside the controller and never
  reenters it.
- `internal/retry_panic_from_payload.rs` is the single captured-payload decoder
  used by rules, control/completion observers, workers, and reaper join failures.

Each run creates fresh accounting and backoff state. Cloning `RetryConfig`, rules,
or observers shares callback objects through reference counting without requiring
`E: Clone`. Mutable per-run state lives on the executor and is never shared by
that cloning operation.

## Admission and accounting protocol

An attempt proceeds through preparation and commitment:

1. Validate current time, check flow timeout/cancellation/soft limits, and notify
   before-attempt observers. This notification does not count an operation.
2. Refresh after normal control return and check cancellation. Prepare the
   effective absolute timeout and register its timer before admission.
3. In worker mode, spawn both worker and reaper behind a start gate. Failure of
   either spawn leaves zero additional admitted operations.
4. Recheck admission at commitment, increment attempts once, and release work.
   `AsyncRetry::run_with_attempt` and `TokioRetry::run_with_attempt` share this
   async loop and pass that committed, one-based ordinal to the operation
   factory. The ordinal resets for each run; the original `run` entry points
   adapt by ignoring it.
5. On completion, commit admitted-attempt time from admission through accounting
   completion, then clear active state when appropriate. This uses the configured
   clock, not CPU time; it excludes retry backoff and control callbacks. In worker
   mode it includes post-admission scheduling, TLS destruction, exit confirmation,
   and cleanup observed before the terminal snapshot. On failure, retain the
   application error, timeout, or panic for later decisions.
6. Notify failure observers, select the first decisive rule, calculate backoff,
   check continuation, and notify scheduling observers only if currently eligible.
   Recheck after callbacks and actual waiting before another admission.

When async backoff is zero, each retry that is currently allowed to continue first
performs one cooperative suspension using a standard-library `Future` and waker.
On resumption, cancellation is attributed to `Backoff`. This boundary requests no
wall-clock wait and does not promise a fixed wait duration, priority for a particular
task, or preemption of a blocking `poll`. The future obeys the `Future` contract:
after returning `Pending`, it arranges a wake through the supplied waker before it
can complete on a later poll.

`RetrySession` exposes these boundaries to an external scheduler. It reads only
`timer.clock()`; it does not register a timer or wait on one. After
`record_result` returns `RetryAt(due)`, the caller owns the wait and must use
the session timer's monotonic clock domain. `begin_attempt` returns
`Ok(RetrySessionAdmission::Waiting(due))` while the deadline is still in the
future; this is recoverable and does not run observers, admit an attempt, or
calculate another backoff. Each check validates and refreshes the clock first,
then checks cancellation as `Backoff`, then checks whether `due` has been
reached. At or after the deadline, normal before-attempt and commitment checks
run. Cancellation or invalid time ends the session with the corresponding
structured terminal error.

Only successful commitment increments `attempts`. `current_attempt` is an overlay:
it can identify the upcoming before-attempt callback before admission or retained
active worker state after grace expiry. It is not an executed-operation counter.
Inactive cancellation after controls clears the overlay but preserves committed
attempts, last failure, and selected next delay when one exists.

`operation_time_budget` sums admitted operation durations; `total_time_budget`
includes monotonic flow time, control callbacks, and backoff. They are continuation
budgets and never revoke an admitted success. Standalone `RetryBudget` binds each
linear token to one budget identity; overlap and foreign tokens are errors.
Dropping a token leaves that flow closed. Snapshot observations do not fabricate
completed operation duration for work still active.

## Control callback boundary and priorities

The four normal control-return boundaries are BeforeAttempt, AttemptFailed,
RuleDecision, and RetryScheduled. Each uses one shared refresh helper:

1. Sample the configured clock and validate/refresh accounting.
2. If validation fails, return `Infrastructure::Clock` with the last valid state.
3. If cancelled, construct a terminal using the refreshed snapshot.
4. Otherwise continue the phase's rule, timeout, or budget decision.

BeforeAttempt cancellation reports `BeforeAttempt`; the other three report
`Backoff`. A callback panic bypasses normal-return processing: `CallbackFailed`
is the primary reason and time refresh is best effort. A failed refresh cannot
replace that primary failure or manufacture elapsed time. The 0.22 ordering also
means an invalid post-rule clock precedes a normally returned Abort decision.

There is deliberately no single priority order across all phases:

| Observation point | Priority |
| --- | --- |
| Ordinary admission | Clock validity → flow timeout → cancellation → soft budget |
| Normal control callback return | Clock validity → cancellation → phase decision |
| Control callback panic | CallbackFailed; best-effort refresh only |
| Sync operation returns Ok | Valid completion accounting → success; soft limits/cancellation do not revoke it |
| Async branches ready in one poll | Operation result → cancellation → timer; a selected Err enters failure handling |
| Worker waiting for completion/exit | Cancellation → timer → collected result and confirmed join |
| Backoff cancellation and delay ready | Cancellation → delay |
| Equal effective attempt/flow deadlines | Attribute timeout to Attempt |

Sync cannot preempt its closure. Async uses biased polling and cannot preempt a
blocking poll or synchronous callback. Flow timeout caps backoff waits but does
not bound completion callbacks or worker cleanup grace.

## Clock and timer validity

Control accounting uses the monotonic clock associated with the injected timer.
Samples must preserve domain and monotonic ordering. Timer registration errors
occur before attempt commitment; active timer failures and inactive backoff timer
failures retain different context overlays. Soft elapsed budgets do not require
constructing a representable absolute deadline. Hard timeout preparation does.

Manual clocks are appropriate for deterministic operation, callback, admission,
and wait-boundary tests. Worker cleanup uses `std::time::Instant` independently
of the injected timer so a frozen manual clock cannot extend OS cleanup forever.
Time recorded after a normal callback includes that callback; completion-observer
time is excluded because the terminal snapshot is already frozen.

## Worker and reaper lifecycle

`WorkerAttemptExecutor` creates a worker plus detached reaper for each attempt.
The worker waits behind a start gate until admission succeeds. The reaper owns
the only join handle; the calling retry thread never blocks directly on join.
A shared channel carries three private `WorkerEvent` variants:

| Event | Meaning |
| --- | --- |
| Completed | Operation returned or its panic was captured; TLS destruction may still run |
| Joined | Reaper completed join, including TLS destruction; join panic can supply a failure without Completed |
| Wake | Cancellation or timer future needs another poll |

Completed and Joined can arrive in either order. Both a result and exit proof
are required for normal completion. Wakers use weak senders so they cannot hide
loss of both worker/reaper senders. A disconnected incomplete protocol becomes
an infrastructure error, never proof of successful exit.

On cancellation, timeout, or active timer failure, cancel the attempt token and
observe exit using standard monotonic time, independently of the injected timer.
Unrelated events do not reset a representable deadline; a join marker alone
proves exit during cleanup. If the deadline is representable, expiry returns
`WorkerStillRunning` with Cancellation, AttemptTimeout, FlowTimeout, or
TimerFailure attribution. If `Instant::checked_add(grace)` cannot represent a
deadline, cleanup waits without a time bound instead, including after those
triggers; `Duration::MAX` is such a grace. Do not rely on a platform-wide maximum
finite grace. A channel failure remains structural failure. The flow never
starts another worker while the previous one may remain alive. Worker exit
includes TLS destruction. Uncooperative work or TLS destruction can leave worker
and reaper threads alive; with no timeout or cancellation, the normal exit wait
can also remain unbounded.

Worker attempt accounting ends after normal exit confirmation or after the
terminal infrastructure snapshot. Cancellation cleanup observed before that
snapshot can contribute to `operation_elapsed`; the grace deadline itself uses
standard `Instant`, while elapsed values use the configured timer clock. Time
consumed by a worker that remains alive after the frozen result is not tracked.
Because operation budgets are soft admission limits, a failed attempt whose
worker-exit wait exhausts the budget cannot start another attempt; successful
admitted work remains successful even when accounting exceeds the budget.

## Panic isolation and completion ownership

Only worker execution captures operation panics. Sync/async operation creation
or polling panics propagate and bypass completion. Rules and control observers
capture their own panics as terminal `CallbackFailed`; later controls do not run.
Completion observers instead capture diagnostic failures, continue in registration
order, and cannot change the already frozen success or failure.

Captured payload decoding preserves static string, String, or NonString identity.
Dropping a non-string payload is guarded; if its destructor panics, NonString
remains the classification and only the secondary payload is forgotten to prevent
recursive destruction. This is not a guarantee for arbitrary result/error
value destructors, panic hooks, process abort, or TLS destructor double panic.

`RetrySuccess::into_parts` returns a triple with completion diagnostics;
`RetryError::into_parts` returns four elements: reason, last failure, context,
and completion diagnostics. No lossy failure-consumer alias exists.
`into_value_discarding_diagnostics` also discards context. `map_error` consumes
only a retained application error with an `FnOnce` mapper called zero or one times;
it preserves all other data and imposes no extra Clone/Send/static bounds.

All four run facades dispatch completion exactly once through
`RetryConfig::complete` after the shared flow returns a frozen result (`TokioRetry`
shares the `AsyncRetry` flow and does not dispatch a second time). `RetrySession`
dispatches once when it reaches a terminal state. A dropped async run future, outward
unwind, or abort has no completion guarantee. There is no second completion event
after observer failure.

## Backoff numerical and hint contracts

Base strategies, hint resolution, jitter, and the final delay cap are distinct.
Uniform interpolation returns exact endpoints for samples zero and one, bypassing
floating Duration round trips, and clamps intermediate results to its closed
interval. Custom random sources must supply finite in-range samples; invalid
NaN input is not a promised recovery protocol. Exponential growth saturates.

A strategy's `maximum_delay` describes only the base delay. Full/bounded jitter
and preferred/minimum hints may change the effective range. Normal hints do not
jitter the server value; jittered hints explicitly permit it. `limit_delay` is
applied last and can truncate even a minimum hint. Preserve source labels and
base/effective values in `BackoffStep`; domain adapters decide whether a truncated
server minimum is acceptable. Serde DTOs reject unknown/irrelevant fields and
keep absent numeric ratio distinct from null.

## Downstream ownership boundaries

The behavior descriptions below were checked against the current downstream source on 2026-10-29. The dated dependency columns remain historical snapshots; this source review does not establish a local-path integration pass.

| Consumer | Terminal conversion and diagnostics | Dependency facts (2026-10-28) | Verification status |
| --- | --- | --- |
| rs-http | Outer domain kind/message and HTTP fields are projected by borrowing; complete RetryError is moved into source, preserving the original HttpError/backend chain and completion failures | Manifest `0.26` with `tokio`; lock `0.26.0`, crates.io registry | Manifest/lock read only; current local path integration not rerun |
| rs-cas | Consumes `RetryError` into CAS-owned termination, context, and `CasAttemptFailure`; converts completion failures into `CasDiagnostic`. `into_last_failure` returns only the retained failure and discards the remaining metadata. | Manifest `0.26`; lock `0.26.0`, crates.io registry | Manifest/lock read only; current local path integration not rerun |
| rs-event-bus | `PublishError::Retry` and `DeliveryError::Retry` retain the complete `Box<RetryError<...>>`, including terminal context and completion diagnostics. These domain errors do not provide the previously described `Clone`/`Eq` contract. | Manifest `^0.26` with `worker, async`; lock `0.26.0`, crates.io registry | Manifest/lock read only; current local path integration not rerun |
| rs-event-bus-redis | Retry-related behavior is primarily exercised through EventBus consumer tests; this round records the declared dependency only | Manifest `0.26`; lock `0.26.0`, crates.io registry | Manifest/lock read only; current local path integration not rerun |
| rs-http SSE | Independently compose RetryBudget and BackoffState; enforce domain 1ms floor/server cap; no completion observer conversion | Same `rs-http` manifest/lock above | Manifest/lock read only; current local path integration not rerun |

The 2026-10-08 dependency snapshot is retained as historical context: the entries
then recorded `0.25` for `rs-http`, `rs-cas`, and `rs-http` SSE, and local `0.26`
integration for `rs-event-bus`. The 2026-10-28 facts above come only from reading
the four current manifests and lockfiles. This round did not rerun local-path
integration, so it makes no current integration-pass claim.

HTTP method, URL, status, preview, `retry_after` and `log_redactor` are retained;
source ownership is not duplicated. EventBus retains the terminal retry error
directly in its domain retry variants. Built-in adapter success paths register
no completion observers and explicitly discard empty diagnostics. Future
observer registration requires a success diagnostic outlet as part of the same
change.

## Verification contract

Public behavior lives under root tests; only private protocol seams remain
inline. Test modules follow responsibility; comment-only mirrors add no coverage.
Use deterministic manual-clock/poll/channel regressions for ordering, payload
Drop panic, interval endpoints, diagnostics ownership, and worker exit proof.
Do not replace those with timing-sensitive sleeps or wall-clock thresholds.

The `validate-feature-matrix` GitHub Actions job validates `.infra/ci/cargo-matrix.json`,
whose Cargo checks cover no-default-features, serde-only, async-only, worker-only,
tokio-only, and all-features clippy. The `rust-ci` job covers strict rustdoc, doctests,
and benchmark compilation. The separate GitHub Actions `verify-scripts` job runs
the checker regression tests, bilingual executable examples, and worker feature gate.
Locally, run `python3 -B -m unittest scripts/check_doc_examples_tests.py
scripts/check_worker_feature_gate_tests.py scripts/migrate_retry_config_api_tests.py`,
`python3 -B scripts/check_doc_examples.py --fetch`, and
`python3 -B scripts/check_worker_feature_gate.py --fetch` explicitly. Fetch prepares
each temporary consumer before its offline run, and all consumers and the shared
Cargo target directory stay outside the repository. Documentation blocks carry explicit feature annotations
and use the current path dependency. The checker preserves file/line diagnostics.
Benchmarks compare representative sync, retry, completion-observer, and worker
costs; performance is measured separately from correctness.

Coverage exemptions require concrete unreachable instrumentation evidence and
independent behavior tests. Do not change production code through coverage cfg.
Run alignment, inspect the diff, then full CI and required feature checks. Validate
HTTP, CAS, and EventBus separately, including lockfile dependency provenance.
