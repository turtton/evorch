# B3-08b real Chromium and real CEF, navigation complete, then the real 85-second expiry (Linux)

Updated 2027-01-01 (todo 43 B-expiry): the planned finalization and its 10 s deadline are
deleted, so these cells now expire on the ordinary 85 s shutdown watchdog.

Separate harness=false, release-profile, ignored leaf. It is the expiry half of
B3-08, after the SIGKILL half (`tests/core_browser_sigkill/`, unchanged) and the
B3-07 expiry leaf (`tests/core_expiry/`, unchanged). It reuses, read-only through
`#[path]`: the B3-07 composition worker
(`tests/planned_shutdown_watchdog_composition/composition.rs`, one additive
extension point, see below), the B3-06 kill observer
(`shared-test-support/kill_observer`), and from B3-08 `procs.rs`, `tls.rs`,
`fixtures.rs`.

## What is claimed, and what is not

**Class T.** The owner is the B3-07 composition worker, a release **test**
binary built from the product's components (real `LifecycleDriver`, real signal
reader, the real 85-second watchdog). It is not the product ELF. The engines and
their launch/ownership code are the product's: Chromium is started by the real
`AgentBrowser` (B3-04 owned launch) and CEF by the real `RendererOwner` through
`RuntimePages::open_artifact` (the code behind `inspect_artifact`). The cells are
**not P\*** (no sealed product ELF is started and driven) and prove nothing about
a product-ELF expiry, which is 5a-V T3.

| Cell | Engine and entrance (in the worker) | Extra |
|---|---|---|
| `expiry_chromium_t` | real `AgentBrowser::page` → `navigate` → `snapshot`; the controller's HTTPS fixture; Chromium trusts it only through an NSS database in the cell's own temporary HOME | none |
| `expiry_chromium_stopped_t` | same | the guard subtree members other than the target root and the guard are SIGSTOPped before the window |
| `expiry_cef_t` | real `evorch-renderer` + CEF through `RuntimePages::open_artifact` → `agent().snapshot()` | none |
| `expiry_cef_stopped_t` | same | same SIGSTOP |

Chromium and CEF are separate paths; neither stands in for the other. The
children are owned through the typed owner API but are in no ledger the host
cleanup drains (the worker holds a private `SpawnLedger`, or none), so the
stalled cleanup never reaches them: only the guard can reap them after the
worker's `_exit(74)`.

Not claimed: a product-ELF expiry; that cleanup or lease release succeeded
(code 74 certifies neither); any guarantee for `setsid`-escaped processes (the
crashpad handlers are observed and required to die, as in B3-08, which is not an
ownership claim); speed; the deadline-update path (the unit tests named in
`tests/core_expiry/README.md`); `renderer`/`CEF` failure injection (B3-08).

## Sequence and events

1. The worker finishes bootstrap, runs the registered fixture, and prints
   `NAVIGATED <engine> <heading>` **only after reading the page back** from the
   engine (Chromium `snapshot` carries the heading; CEF `snapshot` carries a
   heading that the page's script writes after it touched 384 MiB).
2. The controller requires that event and an observation of its own: for
   Chromium its HTTPS fixture received `GET /b3-08`; for CEF a guard-owned member
   other than the root and the guard holds at least 300 MiB resident (only the
   page's script does that; the B3-08 `cef_p` cell checks that no such member
   exists without a script). Engine processes are also required (renderer and
   GPU/utility for Chromium, zygote-forked and utility for CEF).
3. The worker then holds its host mutex and prints `BLOCKED host_lock`; the
   lifecycle loop blocks on that mutex, so no cleanup runs. The controller
   requires this event second, then pins the owner-rooted tree by
   pidfd (re-validated through `/proc`), the target root, the guard
   (`--launch`, owner argv equals the worker) and every descendant, with
   PID/PPID/PGID/SID/starttime, and pins processes outside that graph whose
   command line carries the cell's private directory.
4. `_stopped_` cells SIGSTOP the members other than root and guard.
5. The worker, root and guard (and the stopped members) must be alive just
   before the signal.
6. SIGTERM to the worker. About 80 s after it they must still all be alive (a
   stopped member cannot exit by itself, so only a kill can end it). The lower
   bound is causal: the worker may not die earlier than 85 s after the moment
   just before the send. There is **no upper bound** on speed; only failure
   backstops (below).
7. Exit status 74 with no signal and the fixed stderr diagnostic. Then every
   pinned member, the guard and every pinned process outside the graph must be
   **dead by pidfd readiness**, before any cleanup. A process whose parent or
   group changed is not dead. A final scan finds no process of the cell.

## Bounds

Exit 74 is observed within `EXPIRY + BACKSTOP` = 115 s of the SIGTERM send. That
is one budget from one instant, including the liveness check at 80 s; the causal
lower bound of 85 s starts at the same instant.

Failure watchdogs only: navigation event 100 s (the worker's own bound is
90 s). The Chromium worker uses that same budget for its endpoint wait via
`browser/startup-test-support` (enabled only by `bootstrap-test-support`): this
cell tests expiry after navigation, not the product's 20 s startup deadline.
`BLOCKED` 60 s, each death/reap 30 s, the
whole cell 360 s, then 30 s of controller cleanup and 5 s of runtime shutdown.
The nextest override for this binary is 480 s. Cleanup uses retained pidfds and a
subreaper controller, never an unbounded `waitid`; it runs after success,
failure and panic. No virtual time is used with the real I/O.

## Extension point in the composition worker

`composition.rs` gained one `OnceLock` (`OWNED_FIXTURE`) and a four-line call
site after the existing owned-child block. It is unset in every other includer
(`planned_shutdown_watchdog_composition`, `core_expiry`), where it is a no-op.
This leaf registers `fixture::start` before calling `composition::run`.

## Running locally

Seal the product (`scripts/product-artifact.sh build DIR`, export its
variables; the cells need only its guard bundle). Chromium needs `CHROME` and
`certutil` (`EVORCH_B3_CERTUTIL`), CEF needs `EVORCH_RENDERER_EXE` with
`evorch-cef-helper` beside it. A missing one fails the cell; nothing skips.

```sh
timeout -k 30 900 scripts/guard-cargo.sh run -p evorch-core --release \
  --features bootstrap-test-support --locked --test core_browser_expiry \
  -E 'test(=expiry_chromium_t)' --run-ignored only --test-threads 1 --no-tests fail
```

`EVORCH_B3_EVIDENCE_DIR` keeps one JSON per cell (`ready`, `death`).

## Mutations (disposable checkout; code is not committed)

Run before todo 43 B-expiry (10 s planned deadline, capture-first order), on a
disposable edit of the worktree (reverted with `git checkout`),
each after the engines were running. A mutation counts only when the cell
fails **for the intended reason**.

| Mutation | Applied to | Cells | Observed failure |
|---|---|---|---|
| Watcher disabled (`watch` parks forever) | `evorch-core/src/lifecycle/shutdown_watchdog.rs` | `expiry_chromium_t`, `expiry_cef_t` | `exit 74 not observed` (30 s backstop after the signal) |
| Guard removed (`Lease::signal` and `Lease::force` no-ops, resealed artifact) | `process-guard/src/guard.rs` | `expiry_chromium_t`, `expiry_chromium_stopped_t`, `expiry_cef_stopped_t` | `owned processes survived owner death: [pids]` |
| Navigation omitted (engine started, no navigate / an empty page, and `NAVIGATED` printed anyway, so the worker's own read-back check is bypassed) | `core_browser_expiry/fixture.rs` | `expiry_chromium_t`, `expiry_cef_t` | Chromium: `the HTTPS fixture never received the request: []`; CEF: `no guard-owned member holds the page script's memory` |

`expiry_cef_t` (natural) does **not** detect a removed guard: the real renderer
exits by itself on IPC EOF and the helper children follow. It passed under that
mutation, as `cef_p` does in B3-08; `expiry_cef_stopped_t` is the cell that
detects it. This is stated, not hidden.
