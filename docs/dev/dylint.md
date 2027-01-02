# dylint lints

evorch checks its own rules about test code and error handling
with [Dylint](https://github.com/trailofbits/dylint) lints: Rust lints that see
types and definitions, which a text search cannot. They live in `lints/`, run on
a pinned nightly of their own, and are a CI job of their own (`dylint`). Nothing
in the product build depends on them.

```sh
scripts/check-dylint.sh            # everything: bootstrap, UI tests, baseline tests, the check
scripts/check-dylint.sh check -p model    # the lints over one package (investigation)
```

`scripts/check-dylint.sh` enters the flake's `dylint` dev shell itself when it
is not inside it (`nix develop .#dylint -c scripts/check-dylint.sh ...` is the
same). The first run downloads and builds about 6 GiB (see [Cost](#cost)); later
runs take seconds.

| command | does |
|---|---|
| `bootstrap` | links the pinned nightly into a private rustup, installs `cargo-dylint` and `dylint-link` 6.4.0, clones rust-clippy, builds the lint library and the driver, and verifies every identity |
| `ui [--bless]` | the UI snapshots in `lints/ui/` and the Tokio and error-cause fixtures in `lints/fixtures/`. The fixtures also send their Cargo JSON through the baseline gate. `--bless` rewrites the `.stderr` files after a deliberate change; review the snapshot diffs |
| `baseline-test` | the tests of the baseline gate and of the sharing between runs (`scripts/tests/test_dylint_baseline.sh`, `test_check_dylint_runs.sh`; no compiler) |
| `check [-p PKG]...` | the lints over the product workspace, then the baseline gate. With `-p` only new sites are checked (no coverage check, no list of gone entries) |
| `shrink-baseline` | a full check, then deletes the baseline entries whose sites are gone |
| `bootstrap-baseline LINT` | freezes the sites of a lint that is just introduced (see [Baseline](#baseline)) |

## What is checked, and what is not

- **Checked**: every member of the root workspace (`crates/*`), `--all-targets`
  (libraries, binaries, unit-test builds, integration tests, examples, benches),
  in five passes: the default workspace; `core-instance` and `core-launcher`
  with their handoff fixtures and `event-bus` with `otel-exporter` (the extra
  `cargo clippy` runs of the `lint` CI job); and `evorch-core` with
  `bootstrap-test-support` and `renderer-test-helper`, and `gui` with
  `transcript-bench`, whose targets need them.
  The gate then compares the targets cargo reported with `cargo metadata`, by
  package, name, **kind and source file** (a library and an integration test of
  one name are two targets): a target that no pass checked (a new
  `required-features` target, say) fails the run instead of being skipped. If one appears, add a pass to `passes` in
  `scripts/check-dylint.sh`.
- **Not checked**: doctests, other operating systems (`aarch64-apple-darwin`),
  code under a `cfg` or feature that no pass enables, `vendor/` and
  dependencies. "No violations" means none in this set.
- **Test code**, for `evorch_std_thread_sleep`: a `#[test]` function (and what
  it contains, closures and nested items included); anything under an item
  whose `cfg` holds only in a test build (`#[cfg(test)]`, `#[cfg(all(test,
  unix))]`; `any(test, ...)` is not, since a product build compiles it too);
  and every function of an integration test target of Cargo, helpers no test
  calls included. That target is told by Cargo, not by a path or `--test`:
  Cargo sets `CARGO_TARGET_TMPDIR` for the units of the `test` (and `bench`)
  kinds only, so a `[[test]]` in `src/` and one with `harness = false` count and
  the unit-test build of a library does not. Product code that a `--test` build
  compiles again is **not** test code.
  Shared helper crates (`test-support`, ...) are product code to the lint: a
  `std::thread::sleep` there is not reported.

## The lints

| lint | level | what |
|---|---|---|
| `evorch_std_thread_sleep` | warn | `std::thread::sleep` in test code. The path is resolved to the standard library's function, so `use std::thread::sleep as nap`, `thread::sleep` and `.for_each(std::thread::sleep)` are found, and a function named `sleep` of your own is not. A paused Tokio clock is **no** exception: the call blocks the OS thread in real time either way. |
| `evorch_tokio_real_time_sleep` | warn | A directly awaited `tokio::time::sleep` in the body of a Tokio test with a wall clock. |
| `evorch_tokio_fixed_completion_timeout` | warn | An immediately awaited `tokio::time::timeout` with a positive fixed duration around `AgentRuntime::wait(...)` or a Tokio `JoinHandle` passed by value, where `.expect(...)` or `.unwrap()` on the outer result fails the wall-clock test when the deadline expires. |
| `evorch_error_cause_stringified` | warn | A typed error used as `ToString::to_string` or a `format!` argument directly in a `String` field of another error enum ([ERR-01](error-handling.md#err-01-原因の保持)). |
| `evorch_unjustified_suppression` | forbid | an exception to an evorch lint without a reason, with a blank reason, or on a whole module or crate (see [Exceptions](#exceptions)). Forbid, so `allow(evorch_unjustified_suppression)` is a compile error. |
| `evorch_driver_probe` | allow | not a rule: it finds `std::time::Duration` through `clippy_utils::sym::Duration`. Only its UI test turns it on. A driver that lacks the extra symbols of its rust-clippy revision (below) still loads and still finds everything that needs no such symbol, so this probe is what fails when the driver is wrong. |

Why a lint: the test policy (`.agents/skills/test-policy`) forbids waiting for a
fixed time in a test. A grep cannot tell a test from product code, an alias from
the real function, or a paused clock from a real one.

### Which error conversions are gated?

The lint checks explicitly written tuple and named enum variants, inside or
outside `map_err`. It resolves the constructor, `String`, the `ToString` method
or standard `format!` macro and its typed arguments (including captures and
`Debug` formatting). The enum and the cause must implement `std::error::Error`;
references, bounded generic causes and boxed error trait objects are also
recognized. A value that only implements `Display`, logs and non-error DTOs are
not flagged. Passing the same local cause separately to the constructor as a
typed field is accepted; the lint does not verify that `source()` returns that
field. `#[from]` and `?` do not stringify a cause.

This is not a check of all of ERR-01: it does not track a string through a local
variable or a helper, recognize struct (non-enum) errors, or inspect
macro-generated constructors. It does not check the semantics of `kind()` or
log output (ERR-02), or cloning, equality and downcasts (ERR-03). Reviewers
still check those and any other error boundaries the lint cannot see.

For an [ERR-04 exception](error-handling.md#err-04-許可する例外), both the
reasoned `allow` and the boundary comment are required. Put the comment on
the line immediately above the enum construction:

```rust
#[cfg_attr(
    dylint_lib = "evorch_lints",
    allow(evorch_error_cause_stringified, reason = "final human-facing CLI exit")
)]
fn present(err: std::io::Error) -> CliOutcomeError {
    // error-boundary: presentation — final human-facing CLI exit
    CliOutcomeError::Text(err.to_string())
}
```

The lint checks the marker format and the four permitted IDs; a reviewer
checks that the reason and the actual boundary agree. A fixed redaction such
as returning a discriminant without storing or printing the cause's text
does not match the lint. Existing detections are frozen by site, not fixed
en masse (ERR-05).

### Which Tokio waits are gated?

The lints resolve definitions, including aliased imports. They identify the
Tokio test's generated runtime builder and inspect its typed `start_paused`
argument, rather than searching the source for the attribute's spelling. A
resolved `tokio::time::pause()` in an unconditional top-level statement also
establishes virtual time for later statements. Sites before that pause, or in
tests with conditional clock changes, `resume()`, or another runtime, are
not gated. A direct local helper that visibly controls the clock (e.g.
`ManualClock::pause()`) also makes the clock uncertain. Waits inside helper
functions, nested futures, or spawned tasks are not attributed to a caller's
clock. The lints do not trace calls past one local function or infer the
effects of opaque calls. Generated wait expressions and futures that are
not immediately awaited are outside the gate.

The timeout lint recognises positive integer literals passed to
`Duration::from_secs`, `from_millis`, `from_micros` or `from_nanos`, including
a same-crate constant or an immutable local binding with that initializer.
It does not flag zero-duration probes, timeouts whose result is only observed,
expiry tests (`unwrap_err` or `#[should_panic]`), or arbitrary futures and
duration expressions. The broad timeout rule was not adopted: e.g. the fake
pull-request source uses a timeout
to model expiry and the provider image-limit test uses both clocks. The
limited rule catches real completion waits in the CLI, recorder and runtime
tests without treating those counterexamples as violations.

The introduction census used the four Linux CI passes at `044cf59f`. Typed
calls were deduplicated by source path and span; a grep of lines matching
`\bsleep\s*\(` or `\btimeout\s*\(` in `crates/**/*.rs` is shown for comparison
(it includes other APIs and text but misses renamed imports). These are
**candidates, not violation counts**:

| API | grep lines | typed calls (all) | direct virtual | direct wall clock | mixed | helper / unknown | outside test corpus |
|---|---:|---:|---:|---:|---:|---:|---:|
| Tokio sleep | 95 | 65 | 1 | 4 | 0 | 28 | 32 |
| Tokio timeout | 329 | 282 | 3 | 124 | 4 | 81 | 70 |

The helper/unknown sleep sites split into 20 outside a recognized Tokio test
body (including helpers and measurements) and 8 in nested futures or tasks.
`SlowStream` and the renderer's spawned reader are two known-virtual examples
in that column. The fake pull-request source's scripted hang is a known-virtual
timeout via a helper. The three user-question timeouts and one provider
image-limit timeout are mixed-clock sites (before `pause()` or after
`resume()`). Absence of a visible pause is not evidence about the helper's clock.

The plan's numbers were lower bounds on source candidates, not on violations.
The same files gave these results in the typed census:

| Sample from the plan | Typed sites | Gated | Why the others stay out |
|---|---:|---:|---|
| Sleep: six core integration sites, two recorder sites, two `git_diff_tool`, two `delegation_progress`, two `host_input_tests`, one `admission_retry` | 15 | 2 | 11 outside a recognized test body (e.g. `host_input_tests` helpers and renderer measurements); 2 in nested async blocks (recorder and `admission_retry`). The two gated sites are in `shell_cpu_quota` and `storage_bridge`; the other two frozen sleeps are in `eval`. |
| Timeout: `compaction_budget` | 23 | 3 | 14 helper/unknown sites and 6 other futures, e.g. `started.notified()` and polling for a model request. |
| Timeout: `core-client-e2e/tests/run_suite/run_cli.rs` | 12 | 6 | 1 helper (`Core::reached`) and 5 other futures (client `execute`, `Notify`, or a ticket wait). |
| Timeout: `recorder/tests/storage_bridge.rs` | 4 | 2 | 1 helper and 1 polling future; the plan counted only the 3 test-body sites. |

Of the 124 direct wall-clock timeouts, the limited rule reports 25. Of the other
99, 69 use a different future (including the CLI calls and `Notify` above),
21 don't apply a method to the outer result immediately (e.g. `while let Ok`
in `eval/src/evaluator/tests/apply.rs`), and 9 call a method other than
`expect` or `unwrap` (e.g. `is_err()` in `providers/src/http/stream/tests.rs`).
These exclusions describe the gate, not permission to add fixed timeout
assertions. The first version gated 20: it missed four `AgentRuntime::wait`
calls in the `runtime` crate's own unit tests because the printed definition
path omitted the local crate name, and one Tokio task join in
`evorch/src/cli/run.rs` because the fixed duration was an immutable `let`.

Product-code time budgets stay a review concern. A fixed retry interval and
attempt cap in `evorch-core/src/restart/preparing.rs` can decide whether
observation succeeds. In contrast, the independent OS watchdog for clean
stop (`evorch-core/src/restart/README.md`, D-3a2-A) forces a last-resort exit
when the ordinary shutdown cannot finish; it does not detect successful
shutdown.
The timer and its consumer can be resolved statically, but not in general
whether the time is part of correctness, whether it is a sufficient last-resort
bound, or whether a completion event could replace it. This PR applies
neither Tokio lint to product code.

An `Instant` ban would also catch valid uses, e.g. `runtime/src/compose/tests/chains.rs`
asserts elapsed time on a paused Tokio clock. A narrower check could resolve
`std::time::Instant::elapsed` inside an assertion, as in
`core-launcher/tests/preflight_regression.rs`, but the assertion there
distinguishes a process-death event from a probe's own fallback deadline. The
type and comparison alone cannot establish that distinction. No `Instant`
lint is added by this PR.

## Baseline

The code already has sites that the new lints report. Allow attributes at each
of them (many files, in conflict with every other lane) or a per-file count (fix
one site, add another, still green) would both let the rule rot. Instead each lint
has a baseline, `lints/baselines/<lint>.tsv`, that freezes the existing sites:

```
<lint> TAB <repo-relative path> TAB <owning item> TAB <site> TAB <count>
```

The Tokio ledgers are `evorch_tokio_real_time_sleep.tsv` (4 sites: evaluation,
recorder, and two external-process/OS polling cases) and
`evorch_tokio_fixed_completion_timeout.tsv` (25 sites: 16 lifecycle waits and
9 task joins). All are direct wall-clock sites; no virtual, mixed, or
unknown-clock site is frozen. Existing tests are unchanged. New exceptions
use the existing reasoned `allow` spelling with the appropriate lint name.

The key is what the lint itself reports as two notes of the diagnostic
(`evorch-item:` the definition path of the owning item, `evorch-site:` the
statement kind and the call's source, whitespace collapsed, and the branches,
match arms, loops and closures around it within the item, named by their
condition, pattern or head: `... [in if ready: else]`). Loops additionally name
the branches around their source-written exits: a `break` targeting that loop,
or a function `return` that crosses no closure. Implicit exits from `for`,
`while`, `?` and `.await` do not count. For example:
`for _ in 0..2000 (exits: break in if started.exists(): then)`.

**The invariant is that structures coexisting in one item have distinct
identities.** Every loop, closure, if branch and match arm of the item is
counted, not only those with waits: identical labels get source-order ordinals
(`closure`, `closure #2`, ...; the first stays unmarked). Thus moving a wait to
another coexisting structure fails even when both heads and exit conditions
are identical. Replacing a polling loop with one whose exit label differs also
fails. Conditions, patterns and loop heads are whitespace-normalised and
bounded to 80 characters; they are source labels, not semantic identities.
A different call in the same file, a second copy of the same call in one
item (counted separately), or a moved item is a new site.

The key has no line number, absolute path or message text, so inserting lines,
ordinary statements or rewording diagnostics preserves it. There is no hash of
the whole body. Residual boundaries are deliberate:

- Moving an identical call within the same block is not distinguished.
- Removing a structure and rebuilding it with the same label/ordinal is not
  distinguished (including a loop with the same head and same exits).
- Inserting another same-label structure **before** an existing one changes
  its ordinal and requires an explicit reviewed re-key. Adding an enclosing
  `if` likewise changes the key.

`scripts/check-dylint.sh site-keys` runs real Cargo JSON through the comparator:
line/statement insertion passes; moving between same-head loops with different
or identical exits, closures, if branches and match arms fails; rebuilding with
a different exit fails. It also tests the residual boundaries above and
cold/warm key equality. UI snapshots separately cover conditional `break` and
`return`, labelled/nested loops, closure returns and desugared exits.

- `scripts/dylint-baseline.sh compare` is the gate. It fails when the run did
  not finish (`build-finished` missing or not successful, a truncated message
  stream), when a target of the workspace was never reported, when a diagnostic
  cannot be keyed, and for every site beyond the baseline. It reports the sites
  with `file:line:column`, and lists baseline entries that now have fewer sites
  than frozen. A failed or incomplete run is never read as "no violations".
- A site that is fixed leaves its entry behind as "gone": run
  `scripts/check-dylint.sh shrink-baseline` in the same PR. It only deletes or
  lowers entries, never adds or raises one, and refuses a run with violations.
  Reintroducing the site later is a new site.
- **CI never writes a baseline.** `bootstrap-baseline LINT` is the one way to
  create one (for a lint that is being introduced; it refuses to overwrite), and
  `evorch_unjustified_suppression` can never be frozen.
- **Moving or renaming an item or file** changes the key: the old entry is gone
  and the site is new. That is a *re-key*: in the same PR, rename the entry in
  the baseline (path and item; the count stays), as a separate commit whose
  message says which entries moved, so that the review sees a rename and not a
  new freeze. Do not use `bootstrap-baseline` for it.
- Do not re-collect a baseline because the nightly changed. A rustc update
  changes how the lints compile, not which sites exist; if the key of a lint
  changes, the PR that changes the lint re-keys its baseline and says why.

## Exceptions

A site that is right as written gets an exception on the smallest item or
statement, with a reason a reviewer can judge:

```rust
#[cfg_attr(
    dylint_lib = "evorch_lints",
    allow(evorch_std_thread_sleep, reason = "waits for a file no event announces")
)]
fn waits_for_the_pid_file() { /* ... */ }
```

`cfg_attr(dylint_lib = ...)` keeps the stable build (`cargo clippy -D warnings`)
from seeing a lint it does not know. The stable compiler does see the `cfg`
name, so the package that uses it declares it once, in its own `Cargo.toml`:

```toml
[lints.rust]
unexpected_cfgs = { level = "warn", check-cfg = ['cfg(dylint_lib, values("evorch_lints"))'] }
```

That edit belongs to the PR that adds the first exception of the package; it is
a manifest change, so it takes the full Nix build. (No product manifest is
touched until then, and the workspace's `unexpected_cfgs` is not relaxed.)

`allow` and `expect` need a `reason`; a blank reason, a bare `allow`, an
`expect` without reason, and an `allow` or an `expect` on a module or the crate are reported
as `evorch_unjustified_suppression`. Whether the reason is good enough is the
reviewer's judgement; the baseline is for what existed, an exception is for
what was decided.

## Why it is isolated

A nightly with `rustc-dev` must not leak into anything else. The design:

| what | how |
|---|---|
| The compiler | `lints/rust-toolchain.toml` is the one place the nightly is named. `flake.nix` reads it with fenix (`fromToolchainFile`) and the SHA-256 of that day's `channel-rust-nightly.toml`, so the bytes are pinned. The root `rust-toolchain.toml` (1.99.0), the `default`/`upstream-cargo`/`cef` dev shells and the dependency derivations (`evorch-deps`, `evorch-gui-cef-deps`) are untouched: their derivation paths are unchanged. The product and test derivations (`evorch`, `checks.tests`, ...) do change, because their source is the whole repository and now contains `scripts/`, `docs/` and `.github` files of this change; `lints/` is not in it. |
| The shell | `devShells.dylint` is its own `mkShell`: no turtton/cargo fork, no sccache, no lefthook hook, no `mold`. `cargo` and `rustc` on its PATH are **rustup's proxies**, because cargo-dylint asks rustup. |
| rustup | `RUSTUP_HOME` is private, holds one toolchain (a symlink to the fenix store path under the official name `nightly-2026-08-20-<host>`), `RUSTUP_AUTO_INSTALL=0`, and `RUSTUP_TOOLCHAIN` names it. Nothing is downloaded and a missing toolchain is an error, never another compiler. |
| Cargo and caches | `CARGO_HOME`, the cargo-dylint prefix, `DYLINT_DRIVER_PATH`, the rust-clippy clone (`DYLINT_CLIPPY_REPO`) and `CARGO_TARGET_DIR` all live under `$EVORCH_DYLINT_HOME/<pin>` (default `~/.cache/evorch-dylint/<pin>`), where `<pin>` is the nix hash of the toolchain and the dylint version: a new pin starts a new directory and an old one is deleted by hand. Not the fork's `~/.cargo/targets`, not `target/`. |
| Identity | each entry stage records `rustc -vV`, `cargo -V`, the sysroot and the rustup selection and **fails** unless `cargo` is rustup's proxy, is not the fork, and the sysroot is exactly the pinned store path. |
| The workspace | `lints/` is an independent workspace (`[workspace]` in its manifest), not a member of `crates/*`, with its own `Cargo.lock`. `flake.nix` filters `lints/` out of the crane source, so neither its git dependency nor its fixtures reach the product's vendoring and a lint change does not rebuild the product. The run asserts that root `Cargo.toml`, `Cargo.lock` and `rust-toolchain.toml` are unchanged after it. |
| CI | one `dylint` job, in `ci.needs`. It uses the flake's dev shell through `cachix/install-nix-action`; it needs no Tailscale, attic or secret (the flake's attic substituter is simply unused there). It shares nothing with `target/ci-shared`, the workspace `rust-cache` or sccache, and nothing is cached between runs. |

### The driver and `clippy_utils::sym`

Dylint's driver is a rustc driver built for the library's toolchain. At its
build it generates `EXTRA_SYMBOLS`, the list of `clippy_utils::sym` names, from
the rust-clippy commit that introduced the newest channel at or before the
nightly's **date**, which it reads from the toolchain name in `RUSTUP_TOOLCHAIN`.
So the name must be the dated official one (`nightly-2026-08-20-<host>`). With
a custom name, or the undated `nightly`, the build succeeds, the driver loads,
the DefId-based lints work, and `EXTRA_SYMBOLS` is silently empty: every lint
that compares with such a symbol (`sym::Duration`, `sym::tokio`, ...) stops
matching. `scripts/check-dylint.sh bootstrap` therefore also checks that the
rust-clippy revision the driver will pick has the same `clippy_utils/src/sym.rs`
as the `clippy_utils` pin of `lints/Cargo.toml`, and `evorch_driver_probe`'s UI
test proves the built driver resolves them.

### Cost

Measured on the introduction (x86_64-linux, 24 cores, `build.jobs = 4`; a
GitHub runner has fewer cores):

| stage | cold | warm |
|---|---|---|
| `nix develop .#dylint` (fenix nightly, 1.8 GiB closure; CEF distribution 0.5 GiB) | not in the totals (store already warm) | seconds |
| install `cargo-dylint` + `dylint-link` | 53 s | skipped |
| clone rust-clippy | 10 s | skipped |
| lint library + driver (`cargo dylint list`) | 179 s | 2 s |
| UI tests | 50 s | 2 s |
| baseline gate tests | 2 s | 3 s |
| check: default workspace | 294 s | 4 s |
| check: handoff fixtures / otel / `evorch-core` features | 32 s / 19 s / 180 s | 2 s / 2 s / 3 s |
| **total** (`scripts/check-dylint.sh all`, empty home) | 825 s (13 min 45 s) | **22 s** |

Disk under `~/.cache/evorch-dylint/<pin>`: cargo home 1.5 GiB, target 4.3 GiB
(`dylint/` 2.5 GiB, the library and its tests 1.7 GiB), rust-clippy 0.13 GiB,
driver 42 MiB, cargo-dylint 12 MiB; plus 1.8 GiB of nix store for the toolchain.
A warm run still shows every site (cargo replays the diagnostics of an unchanged
unit), so the baseline gate sees the same result cold and warm.

After adding the structural-key regression suite, two local `all` runs took
142 s / 36 s in stage totals (first: workspace rebuild, **not** an empty home).
The new `site-keys` stage took 27 s / 28 s: its 191 MiB private target is rebuilt
and removed on every invocation. Both runs found 10 site groups, no new or
shrinkable entry, and emitted identical nonempty item/site keys. Largest observed
persistent sizes were target 4387 MiB, cargo home 1476 MiB, clippy 133 MiB,
driver 42 MiB and prefix 12 MiB (6050 MiB total, plus the temporary 191 MiB
and the Nix closures above). These are measured directory sizes, not a
filesystem-wide peak.

Delete `~/.cache/evorch-dylint/<pin>` to start cold, when no dylint run is
active. Each run writes its JSON, stderr, target list, timings and UI temp files
into its own
`<pin>/runs/run.XXXXXX/`, removed when it ends (`EVORCH_DYLINT_KEEP_OUT=1`
keeps it; one older than a day is swept). The bootstrap assets (cargo-dylint, the
rust-clippy clone, the driver) are shared, and building them takes the lock
`<pin>/bootstrap.lock` (a directory naming its owner's pid; a lock whose owner
is gone is taken over); cargo itself serialises the shared target and cargo
home. This isolates the run's output, not its compiled artifacts: the target
directory is shared by pin. Serialise runs of different source revisions;
the site-key tests use a private temporary target to avoid replaying diagnostics
from another same-named fixture or reference library.

## Updating the pin

One date, one chain. Do these in order and in one PR; each step has a failure
that the next would hide:

1. **Date.** Choose the nightly (`nightly-YYYY-MM-DD`) and set `channel` in
   `lints/rust-toolchain.toml`.
2. **Manifest hash.** `curl -sSf https://static.rust-lang.org/dist/<date>/channel-rust-nightly.toml.sha256`;
   put the hex digest in `dylintToolchain` in `flake.nix`.
3. **rust-clippy revision.** Take the `clippy_utils` rev of upstream dylint's
   `examples/general/Cargo.toml` at the dylint version you use (it pins the
   revision that matches that day's nightly) and set it in `lints/Cargo.toml`.
   `scripts/check-dylint.sh bootstrap` fails if its `sym.rs` is not the one the
   driver is built from.
4. **Dylint.** If the dylint version moves, change `DYLINT_VERSION` in
   `scripts/check-dylint.sh` and the `=x.y.z` of `dylint_linting` and
   `dylint_testing` in `lints/Cargo.toml`; commit `lints/Cargo.lock`.
5. **rustc API and UI.** Fix what the new nightly breaks in `lints/src`; review
   every `.stderr` change (`ui --bless`, then read the diff).
6. **Cold, then warm.** Delete the home of the new pin, run
   `scripts/check-dylint.sh`, then run it again.
7. **Review the differences**: site counts per lint (the baseline gate must pass
   without a baseline change: a nightly alone does not freeze new sites), the
   times of [Cost](#cost), and the disk.

**Effect on the stable job's cache.** `Swatinem/rust-cache`, which the stable
jobs use, hashes every `rust-toolchain`, `rust-toolchain.toml` and
`.cargo/config.toml` under the repository root into its **exact** key. Adding
`lints/rust-toolchain.toml` and `lints/.cargo/config.toml`, and every later
change of either (a pin update does one), therefore changes that exact key once:
the stable jobs miss it and **restore** the previous cache through the restore
key (the key without the lock hash, which does not change), and the `cache-save`
job on main writes a new entry. Nothing is shared between the two toolchains;
the cost is one extra cache entry per pin update and a first run that restores
the older cache. The measured keys of the introduction are in the PR description.

## Files

| path | what |
|---|---|
| `lints/Cargo.toml`, `Cargo.lock`, `rust-toolchain.toml`, `.cargo/config.toml` | the library package (an independent workspace), its pin and the `dylint-link` linker |
| `lints/src/` | `lib.rs` registers the lints; `std_thread_sleep.rs`, `tokio_test_policy.rs`, `error_cause.rs`, `suppression.rs` (exceptions), `site.rs` (the baseline key), `driver_probe.rs` |
| `lints/ui/`, `lints/tests/ui.rs` | UI fixtures and their expected `.stderr` (no baseline: they test the lints' own power) |
| `lints/baselines/` | the baselines |
| `scripts/check-dylint.sh` | the entry |
| `scripts/dylint-baseline.sh`, `scripts/tests/test_dylint_baseline.sh`, `scripts/tests/test_check_dylint_runs.sh` | the gate and its tests; the tests of per-run directories and the bootstrap lock |
| `scripts/tests/test_dylint_site_keys.sh`, `lints/fixtures/site-keys/` | end-to-end site identity tests over real Cargo diagnostics and source variants |
| `scripts/tests/test_error_cause.sh`, `lints/fixtures/error-cause/` | error conversions and exception UI with the workspace's existing `thiserror` version; cold/warm Cargo JSON and a new site through the comparator |
| `flake.nix` | `dylintToolchain`, `devShells.dylint`, the `lints/` filter of the crane source |
| `.github/workflows/ci.yml` | the `dylint` job |

## Known limits

- The host's cargo configuration of parent directories (for example a
  `~/.../.cargo/config.toml` above the checkout) is still read by cargo; it is
  not isolated by `CARGO_HOME`.
- Cargo `[env]` of the root `.cargo/config.toml` (`RUST_TEST_THREADS`) and
  `build.jobs = 4` apply to the nightly runs too.
- A `bench` target is built like an integration test target (Cargo sets the same variable), so a `std::thread::sleep` in one is reported too; the workspace has none.
- `evorch_std_thread_sleep` does not follow helper calls: a sleep in a shared
  `test-support` crate, or in a product function that only tests call, is not
  reported.
