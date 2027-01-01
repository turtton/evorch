# B3-07 real 85-second expiry and exit 74 (Linux, release only)

Updated 2027-01-01 (todo 43 B-expiry): the planned finalization and its 10 s deadline are
deleted, so this leaf now expires on the ordinary 85 s shutdown watchdog.

Separate `harness = false` leaf. Its cell is an **ignored** test (the debug
inventory never runs it); CI runs it once per event, in a **release** build, in the
`release-expiry` job of `.github/workflows/ci.yml` (`scripts/release-expiry.sh`, which
runs `scripts/guard-cargo.sh run --run-ignored only` over metadata prepared with
`-p evorch-core --release --features bootstrap-test-support --test core_expiry
--test core_browser_expiry`). The controller
refuses to run when built with debug assertions.

## What it is, and is not

Evidence class: **T**. The artifact is the release *test* binary. It links the
same product parts the core links: `run_with_runtime` and the real watchdog
thread, the real `LifecycleDriver` and signal reader,
`OwnedSession::spawn_owned` and the process guard. It is **not
the product ELF** and not P/P\*. No product hook, no shortened clock, no
feature-gated build is used.

The worker is `composition.rs` of `planned_shutdown_watchdog_composition`, included
by path. It boots cold, starts the owned-child fixture, then holds the host mutex
and runs the lifecycle loop, which blocks on that mutex. The controller reuses the
B3-06 `kill_observer` unchanged: pidfd pins, `/proc` re-validation, reachability
from validated rows, a subreaper for cleanup.

## Cell

| Cell | Stall | Sequence | Observed |
|---|---|---|---|
| `expiry_after_signal` | held host mutex | SIGTERM after the stall is armed | worker, root, grandchild and guard still alive 80 s after the send; exit 74 at >= 85 s |

The worker owns a root plus a same-PGID grandchild through the typed owner API
(`OwnedSession::spawn_owned`, ChildKind::Other, no ledger, so cleanup never
reaches them). After exit 74 the root, the grandchild **and the guard** must be
dead by their pidfds. Only then does the controller clean up. The exit status must
be 74 with no signal, and stderr must carry the fixed ordinary diagnostic.

## Bounds

Success comes from events (pidfd readiness, stdout events, the READY connection).
Both clock bounds start at one instant, taken just before SIGTERM is sent:

* **One failure budget**: exit 74 is observed within `EXPIRY + BACKSTOP` = 115 s of
  that instant. The budget includes the check at 80 s that the worker and every
  pinned member are still alive and unchanged, so a member that died early cannot
  pass as reaped by the watchdog.
* **A causal lower bound**: the process must not die earlier than 85 s after the
  same instant (the watchdog arms after it), so it needs no tolerance.

There is no upper bound on speed. Other failure backstops: READY 60 s, cell 240 s,
cleanup 30 s. Cleanup uses retained pidfds and a subreaper, never an unbounded
`waitid`.

## Not covered, and why

* **A repeated signal must not renew the deadline** (mutation W4). Not reachable
  here: a stalled lifecycle reads nothing after the watchdog is armed. It is
  covered by the unit tests
  `restart::shutdown_watchdog_tests::deadline_is_armed_once_then_only_ever_shortened`
  (a later or equal candidate keeps the armed deadline) and
  `...::teardown_arms_the_ordinary_budget_without_a_signal_and_never_extends_or_forges`
  (a repeat or a later signal never renews it).
* **Per-root reaping at expiry.** The 11 roots (8 ChildKinds, StdioSession, PTY,
  js-worker) are each proven reaped after core SIGKILL by `core_sigkill` (B3-06).
  This leaf exercises one representative guard-owned root (ChildKind::Other via
  `OwnedSession::spawn_owned`). It relies on the guard's owner-death path being the
  same for `_exit(74)` and SIGKILL; it does not re-run the 11 roots at expiry.
  Real Chromium/CEF after navigation at 74 is B3-08.
* A stall *before* the product's own `ChildrenReaped` stage is not reproduced:
  the children here are outside the host ledger by design, so they model owned
  children that a stalled cleanup never reached.
* The actual `evorch eval run` two-stage owner chain: a separate follow-up on the
  `core_sigkill` leaf.
* Code 74 certifies neither cleanup nor lease release (product README). This leaf
  asserts exit 74, the diagnostic and reaping of guard-owned children, nothing more.

## Runner timeout

`.config/nextest.toml` gives only this binary a 300 s slow-timeout (default 180 s):
the cell watchdog ends at 240 s and its controller cleanup takes up to 30 s more,
which the runner must not cut short.

## Running locally

Build the sealed product (`scripts/product-artifact.sh build DIR`, export its
variables) and run `scripts/guard-cargo.sh run -p evorch-core --release --features
bootstrap-test-support --test core_expiry --run-ignored only --test-threads 1
--no-tests fail` under `timeout -k`. `EVORCH_B3_EVIDENCE_DIR` keeps one JSON per
cell (exit, elapsed, guard identity, dead pids). Local acceptance: three
consecutive passes.

## Mutations (disposable checkout; code is not committed)

Applied to `lifecycle/shutdown_watchdog{,/state}.rs` and `process-guard` before
todo 43 B-expiry, against the earlier cells; results are in those PRs. A mutation
that does not reach the path is not evidence.
