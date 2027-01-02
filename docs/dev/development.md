# Development environment

Build toolchain, shared Cargo build pool, CEF setup, and local test-reproduction details moved from `AGENTS.md`.
For running `cargo` commands inside the evorch sandbox (loading `LIBCLANG_PATH`, `CEF_PATH`, `LD_LIBRARY_PATH`, and the process-guard bundle), use the `sandbox-build` skill (`.agents/skills/sandbox-build/SKILL.md`).

## Nix dev shells (`turtton/cargo` fork vs `upstream-cargo`)

- On `x86_64-linux` and `aarch64-darwin`, the default Nix dev shell resolves `cargo` to the `turtton/cargo` fork from the tag-pinned `turtton-cargo` flake input (the systems for which that flake outputs a cargo package). Other systems use upstream cargo.
- `rustc`, `rustfmt`, `clippy`, and `rust-analyzer` still come from the fenix toolchain. CI and crane builds keep upstream cargo.
- `nix develop .#upstream-cargo` gives the previous setup: fenix's cargo, a `target/` per checkout, and `sccache`.
- The fork shell does not use `sccache`: an unset `RUSTC_WRAPPER` becomes the empty string, which also overrides a `build.rustc-wrapper` in Cargo config (the user's `~/.cargo/config.toml` may set one). A non-empty `RUSTC_WRAPPER` already set when the shell starts is kept.

## Shared Cargo build pool and sandbox usage

- The Cargo selected inside a sandbox depends on the evorch process's `PATH`; entering a dev shell in another terminal does not select the fork for an already-running evorch.
- To share the fork's build pool across thread scratches, explicitly allow the existing host `~/.cargo/targets` (read-write for Worker and Reviewer, read-only for other roles). Allow only `targets` — allowing all of `~/.cargo` also exposes config and credentials.
- Allowed canonical strict descendants of the process `HOME` are mirrored at the same relative paths under `/tmp/home` with the same access (explicit permissions still apply when automatic cache sharing is disabled).
- Every Cargo sharing the pool must be `turtton.5` or newer: older GC can mistake an active host/sandbox symlink for a dangling link and delete it (fixed in [turtton/cargo v0.103.0-9-turtton.5](https://github.com/turtton/cargo/tree/v0.103.0-9-turtton.5)).
  - After updating the flake, re-enter the host dev shell and restart evorch from that shell.
  - The current floor is [`v0.103.0-9-turtton.9`](https://github.com/turtton/cargo/tree/v0.103.0-9-turtton.9): check `cargo -V` on the host and in the sandbox for `turtton/cargo 0.103.0-9-turtton.9` or newer.
  - Once all pool users are updated, this GC race no longer requires `CARGO_BUILD_GC_ENABLED=false`, serialized builds, or a fallback to `nix develop .#upstream-cargo`. Adjust job counts for CPU/memory separately.
- Concurrent builds sharing the pool can rarely stop with an error containing `retry the build` (`… changed after this build checked it …`): another build rebuilt a unit after this build had checked it. Since `turtton.8` Cargo stops instead of linking the rebuilt unit, and nothing was built from the outdated check. Run the same command again to recover.
- The sandbox does not inherit `RUSTC_WRAPPER` or `sccache` settings. When needed, run `RUSTC_WRAPPER= cargo ...` explicitly; `sccache` configuration and server access are not implicitly shared.

### Early release of package locks (opt-in marker)

Status (2026-12-28 06:57:53 UTC): the empty marker was created per the procedure, so early release is **ON**. The process check must use host-visible `ps` (a sandbox's `pgrep` cannot see host processes); one pre-existing `cargo-nextest` was still running for about 3 minutes when the marker was enabled.

`~/.cargo/targets/.cargo-gc-early-release` switches `turtton.9` to early release. Each Cargo process reads it once at startup and keeps that mode until it exits.

- **OFF (no marker)**: locking and GC selection are identical to `turtton.8`. Tests run by `cargo test` are not protected from collection.
- **ON (marker present)**: a build pins each unit it uses and releases the package GC locks before compiling, so unused units of those packages can be collected while it runs. Pins are held until the command ends, `cargo test` and doctests included.

**With the marker ON, an older Cargo must never run on the pool.** That means `turtton.8` or older, and also a `turtton.9` process started before the marker was created. It ignores pins and is **worse off than today**: it loses the protection it had by accident, and its units can be evicted first. If this cannot be guaranteed, stay OFF.

#### Enable

1. Restart the evorch core from a `turtton.9` dev shell.
2. Pause new Cargo launches (lane builds, terminals, editors) until step 5.
3. Verify that **every launch path** reports `turtton/cargo 0.103.0-9-turtton.9,` in `cargo -V`: host shells and every sandbox, direnv and already-open dev shells, editors, `~/.cargo/bin`, the Nix profile, queued jobs, other projects using the pool, and **old worktrees**. `.agents/skills/sandbox-build/scripts/with-dev-env.sh cargo -V` picks the dev shell from that worktree's own flake, so an old worktree can still start an old Cargo.
   - Also run `stat -L -c '%d:%i' "${CARGO_HOME:-$HOME/.cargo}/targets"` on the host and in a sandbox of each pool access type (read-write: Worker and Reviewer; read-only: other roles). The same value means the shared pool. A different value is a private pool that the marker does not affect.
4. Wait until the host-visible process list shows that every running Cargo has exited, then `touch ~/.cargo/targets/.cargo-gc-early-release`.
5. While still paused, run `test -e "${CARGO_HOME:-$HOME/.cargo}/targets/.cargo-gc-early-release"` on the host and in each sandbox that shares the pool, without starting Cargo. Lift the pause only if all of them see it; record the date, the paths checked and the `dev:ino` values here.
   - If any check fails or cannot be run: stay paused, remove the marker, confirm with `test ! -e` in the same places, then resume in OFF mode. Fix the cause before trying again.

#### Disable

1. Pause new Cargo launches.
2. Wait until the host-visible process list (`ps`) shows zero `cargo`, `rustc`, and `cargo-nextest` processes.
3. Run `rm ~/.cargo/targets/.cargo-gc-early-release` and confirm with `test ! -e` on the host and in each sharing sandbox.
4. Optionally revert the `turtton-cargo` input.
5. Resume.

#### Tests run by `cargo nextest`

`cargo nextest` runs the tests after the building Cargo has exited. Fork version `v0.103.0-9-turtton.10` (turtton/cargo#23 and #24) keeps unit pins and the project lock for the whole nextest run. With `turtton.10` or newer, on Linux and in ON mode, the units of that build and its project build directory stay protected for a direct `cargo nextest run` and for `scripts/guard-cargo.sh run`:

| Event | Protection |
|---|---|
| nextest, or the guard's runner, exits | released |
| only the outer guard shell is killed | kept until the runner exits |
| the whole job (process group) is killed | released |
| `kill -9` of nextest alone | released; tests it had started in their own process groups are unprotected |
| only the pin holder process is killed | released while the run goes on (not supported) |

If the pin holder cannot be started (for example, because `pidfd` or `close_range` is unavailable), the build continues with a warning, but the nextest run is not protected.

- The guard lists and then `exec`s the run in one subshell. On Linux with the marker present it names that subshell in `CARGO_FORK_GC_PIN_OWNER`, on the `list` command only. Cargo alone decides whether to use it; `turtton.9` and stock cargo ignore it.
- Never `export CARGO_FORK_GC_PIN_OWNER` in a shell: the units of every build would stay pinned while that shell lives.
- `__CARGO_FORK_DEFAULTS_OPT_OUT=1` turns this off only in a debug build of Cargo; released binaries ignore it.

#### Residual risks

- **Not protected**: running `cargo-nextest` directly; `guard-cargo.sh prepare DIR` or a manual `cargo nextest list` followed by a run in another process; the guard with `--cargo-metadata`/`--binaries-metadata`; non-Linux; plain `cargo test` binaries run by hand after Cargo has exited; `turtton.9` or older for any `cargo nextest` run. ON mode also removes the accidental protection those runs had. A collected binary makes the test fail with `ENOENT`: do not rebuild the same targets in a worktree while its tests run.
- `cargo clean -p` and removal of a whole idle project do not look at pins (the `cargo nextest` protection above holds the project lock, which does block that removal). Incremental directories and `tmp/` are not covered. A writer can rebuild a unit of the same hash.
- The guard disables GC for its builds, so they record no last use: after the run their units are among the first to be collected. A guard killed with `SIGKILL` leaves its temporary metadata directory behind.
- Long runs keep their units, so the pool can grow for their duration.
- `Blocking waiting for writer` may appear briefly in ON mode while GC examines a unit.

#### Expected steady state

The configured targets are about 300 GiB for the evorch build directory, 50 GiB for `shared-deps` and 50 GiB for all other projects together (about 400 GiB). They are targets, not guarantees. The pool can exceed them because of:

- output of builds running at the same time (the largest recorded single build is 111.66 GiB);
- units pinned by running tests in ON mode;
- GC running only after successful builds;
- builds that do not see the host Cargo config and use the `auto` limit;
- hard links from worktree `target/` directories (41.8 GiB across 9 worktrees when measured);
- other projects built within the last 6 hours, which are not reclaimed.

## Cargo fork cache layout, invalidation rules, and cleanup

- The fork ignores `CARGO_TARGET_DIR`, `build.target-dir`, and `build.build-dir` (with a warning), so do not set them.
- Intermediate artifacts go to `${CARGO_HOME:-~/.cargo}/targets/<workspace>-<hash>/`, with dependencies in `shared-deps/`, shared across checkouts; only final and test binaries land in each checkout's `target/`.
- A new checkout of the same commit reuses workspace crates as well, keyed by file content, with two exceptions that rebuild in every new worktree:
  1. **Compile-time path env vars**: a unit whose rustc dep-info names `CARGO_MANIFEST_DIR` or `CARGO_BIN_EXE_*`. In tests, read them at run time with `std::env::var("CARGO_MANIFEST_DIR")` (`cargo test` and `cargo nextest` set both) instead of `env!`.
  2. **Non-content-keyed files (mtime fallback)**: the fork keys a target by files of its package in directories holding no other target's root. Other targets' root files (`tests/*.rs`), the directories they sit in (`tests/`, `examples/`, `src/` for an integration test), and anything outside the package (`docs/`, other crates) are mtime-checked, which a fresh worktree always fails.
     - Put data that both a lib and its tests `include_str!` in a directory other than `src/` and `tests/` (for example `fixtures/`, `undo/`, `shared-test-support/`).
     - Read files outside the package at run time rather than with `include_str!`; otherwise a lib reading from `tests/` invalidates its crate and every dependent.
- Pool directories live outside the repository and are not removed with a worktree; delete them by hand (`rm -rf ~/.cargo/targets/<dir>`) when they grow large, but never while in use.
- Unqualified `cargo clean` deletes the shared build directory without locking; do not run it during concurrent builds. Use `cargo clean -p <pkg>` for package-scoped cleanup.

## Disk guard

`scripts/disk-guard.sh` watches the file system of the shared Cargo pool from the host and reports private Cargo pools left in evorch scratch directories. It never removes anything it watches.

- **Free space** (`evorch-disk-guard-space.timer`, every minute): warns below 200 GiB, critical below 100 GiB, for `~/.cargo/targets` (and `/var/tmp` when it is on another file system).
- **Private pools** (`evorch-disk-guard-scan.timer`, every 15 minutes): reports each pool with build output in `/var/tmp/evo-<uid>-*`, with its size. A `scan incomplete` line means part of a scratch directory could not be read.
- It only detects. Growth between two runs, or by builds that are already running, is not prevented.
- Inside a sandbox, `df /` shows a tmpfs; use `df -BG ~/.cargo/targets`.

### Install and uninstall

Run these on the host. Install from a verified copy of a commit on `origin/main`, never from a working tree (a sandboxed run can edit it). `M` is the squash merge commit, `H` the reviewed PR head, and `D` the SHA-256 of `scripts/disk-guard.sh` recorded on the PR:

```sh
work=$(mktemp -d "$HOME/.cache/disk-guard-install.XXXXXXXX")  # not writable from a sandbox
git clone https://github.com/turtton/evorch.git "$work/repo"
cd "$work/repo"
git show "$M:scripts/disk-guard.sh" >"$work/disk-guard.sh"
echo "$D  $work/disk-guard.sh" | sha256sum -c - &&
    bash "$work/disk-guard.sh" install --commit "$M" --review-head "$H" --sha256 "$D"
```

`install` copies the script to `~/.local/libexec/evorch/disk-guard.sh`, writes its record (`disk-guard.install`, next to the copy) and four units in `~/.config/systemd/user/`, then enables both timers. It changes nothing if a file it does not own is in the way. The installed copy changes only when `install` is run again.

```sh
~/.local/libexec/evorch/disk-guard.sh uninstall
```

`uninstall` stops and removes only what it can prove is its own; it lists anything else and exits 2.

### Reading the journal

```sh
systemctl --user list-timers 'evorch-disk-guard-*'
journalctl --user -u evorch-disk-guard-space --since -5min
journalctl --user -u evorch-disk-guard-scan -o json  # PRIORITY and MESSAGE
```

`PRIORITY` is 6 for ok, 4 for a warning or a private pool, 2 for critical, and 3 for a failure. Desktop notifications are sent only when `notify-send` is on the `PATH` of the systemd user manager; otherwise the journal is the only report.

### Check before a build (`turtton/cargo`)

From `v0.103.0-9-turtton.7`, the fork also checks free space on the build directory's file system before a build. The threshold is `build.gc.min-free` (`CARGO_BUILD_GC_MIN_FREE`), by default the smaller of 5% of the disk and 100 GiB. Below it the build warns; below half of it the build does not start. Nothing is removed, the check also applies with `gc.enabled = false`, and `none` turns it off. The `turtton-cargo` input in `flake.nix` must be at that tag or newer for evorch's dev shell to have the check.

### Deployment record

- 2026-12-26: merged ([#2082](https://github.com/turtton/evorch/pull/2082)), **not installed**. `M` = `9fd0af6154cd9d40d107277edad56ea2b7dbb1f8`, `H` = `37f89a4e3a39b7ce335d3b87cdfb1a1b5f1b4d08`, `D` = `a3af5d0cd03d6061b5d7f0b9143a6dd94925593a5d7092d18d2bcffe7503985a` (checked against `M`). Installed paths, their SHA-256 and the run checks are to be added after the install.

## Debuginfo in test builds

`[profile.test] debug = 0` in the root `Cargo.toml` builds tests, lib dependencies included, without debuginfo. `cargo build` and `cargo run` (`[profile.dev]`) keep line tables.

- A failing test still reports the panic message with its `file:line`, and backtraces keep function names.
- Backtrace frames no longer show `file:line`. The macOS CI jobs do not override debuginfo, so their logs change the same way.

To rerun one test with more debuginfo (add `--features` and other options as your usual run does):

```sh
# file:line in every backtrace frame (enough for most failures)
RUST_BACKTRACE=1 CARGO_PROFILE_TEST_DEBUG=line-tables-only \
  cargo test -p <crate> --test <target> <filter>
RUST_BACKTRACE=1 CARGO_PROFILE_TEST_DEBUG=line-tables-only \
  cargo nextest run -p <crate> --test <target> <filter>

# variable inspection in a debugger (full debuginfo, dependencies included)
cargo test --profile debugging -p <crate> --test <target> <filter>
cargo nextest run --cargo-profile debugging -p <crate> --test <target> <filter>
```

Both build separate artifacts, so the normal test artifacts stay valid, and `cargo nextest` reuses what `cargo test` built with the same setting.

Measured in 2026-12 on one `runtime` integration test with `-j4` on a loaded 24-core host; expect times to vary with load:

| | `line-tables-only` | `--profile debugging` |
|---|---|---|
| First run | 60–100 s, about +3 GiB | 145–160 s, about +5–9 GiB |
| After a small `runtime` lib edit, incremental compilation on | 7–21 s | 8–9 s |
| After a small `runtime` lib edit, incremental compilation off | about 40 s | about 60 s |

The first `line-tables-only` run assumes a normal test run has already built the dependencies, so mainly workspace crates rebuild. The first `debugging` run rebuilds everything. Incremental compilation is off when `CI` is set or a Cargo config has `build.incremental = false`.

## CEF builds

- `gui` links no CEF; `evorch-renderer` and `browser-cef` (its `cef` feature) do, so cargo builds of them need the CEF distribution.
- The default Nix dev shell sets `CEF_PATH` and `LD_LIBRARY_PATH`, but a sandbox does not inherit them: pass both explicitly (see `docs/dev/browser.md` and `scripts/setup-cef.sh`) or use the `sandbox-build` skill wrapper, which loads the full dev shell environment (including `LIBCLANG_PATH`).

## The GUI for the browser (wasm32)

The `gui` crate also compiles for `wasm32-unknown-unknown` (ADR 0045), and the lint job checks it. The desktop-only parts (the window, the terminal, the launcher, the update flow, the local preview, the local Diff and File panes) are behind `cfg(not(target_arch = "wasm32"))`; use `cfg(target_arch = "wasm32")` for what only the browser build has. To check it locally, add the target to a rustup-managed toolchain (the Nix dev shell's toolchain has no wasm32 standard library and `rustup target add` cannot add it, so use a rustup toolchain of the version in `rust-toolchain.toml`) and run what the lint job runs:

```sh
rustup target add wasm32-unknown-unknown
cargo clippy -p gui --lib --bin evorch-web --target wasm32-unknown-unknown -- -D warnings
```

The Web listener serves the wasm UI at `/` when it has been bundled. Both Nix packages (`nix build .#default` and `nix build .#evorch-core`) bundle it. For a Cargo product build, install the pinned `wasm-bindgen-cli` (same version as `wasm-bindgen` in `Cargo.lock`), Binaryen (`wasm-opt`), Brotli, and the wasm target above, then run:

```sh
scripts/product-artifact.sh build /path/to/product
```

To embed it in a development build, build the dist separately and pass its absolute path to Cargo:

```sh
scripts/build-web-ui.sh "$PWD/target/web-ui-dist"
EVORCH_WEB_DIST="$PWD/target/web-ui-dist" cargo build -p evorch-core
```

A plain `cargo build -p evorch-core` without `EVORCH_WEB_DIST` does not build or bundle the browser UI. With Web access enabled, that binary displays **Web UI not built** at `/`; it does not serve the retired JS UI. To check a finished binary, use `evorch-core --print-web-ui-digest` (`none` means it carries no dist).

### Reloading the Web UI without restarting the core (development only)

A core built with the `web-dev-dist` feature can serve the dist from a directory, read on every request, so a Web UI change needs no core rebuild or restart and running agents are not interrupted.

1. Build the core with the feature, and the dist into a dedicated directory (the script empties it):

   ```sh
   cargo build -p evorch-core --features web-dev-dist
   scripts/build-web-ui.sh "$HOME/.cache/evorch-web-dev-dist"
   ```

2. Start that core with `EVORCH_WEB_DEV_DIST_DIR` set to the directory and Web access enabled (`--web`, or `[web] enabled`). The variable is read from the core's environment when the Web server starts, so a core that is already running without it has to be restarted once.
3. After a Web UI change, run `scripts/build-web-ui.sh` with the same directory again, wait for it to finish, and reload the browser. `WASM_OPT=skip` shortens the build.

- Choose a directory that agent runs cannot write, outside every workspace and allowed directory. The browser runs whatever is in it with the authority of the Web UI, and every file below it can be read by anyone who can reach the Web port.
- The rebuilt UI talks to the running core. A change that also needs new core code (for example a protocol change) still needs a core rebuild and restart.
- Responses are sent with `no-cache`. Only files that resolve inside the directory are served: a symlink that leads out of it is answered with `404`. The Host and Origin checks and the security headers are the same as for the embedded dist.
- While the script is rewriting the directory, a reload can fail or get a partial file; reload again once it has finished.
- `--print-web-ui-digest` still describes the embedded dist, not the directory.
- Default, Nix and product builds do not enable the feature: they serve only the embedded dist and ignore the variable. Never enable it in a packaging path.
- Tests: `cargo nextest run -p workbench-web --features dev-dist --test dev_dist`.

## `upstream-cargo` shell and `sccache`

- In `nix develop .#upstream-cargo`, every checkout (main clone and each git worktree) builds into its own `target/` (Cargo's default, gitignored). Do not point `CARGO_TARGET_DIR` at one directory from several checkouts: same-named workspace crates overwrite each other's artifacts and cause spurious compile errors.
- That shell sets `RUSTC_WRAPPER=sccache`, so most compiled dependency crates are reused across checkouts. `sccache` does not cache workspace crates (incremental in the dev profile), proc-macros, or build scripts, and dependencies compiling checkout-specific paths (such as build-script output in `OUT_DIR`) miss once per checkout.
- Default cache location and cap: `~/.cache/sccache` on Linux (`~/Library/Caches/Mozilla.sccache` on macOS), 10 GiB. `SCCACHE_DIR` and `SCCACHE_CACHE_SIZE` (for example `20G`) override them, but a running `sccache` server keeps the values it started with.
- One `sccache` server is shared across checkouts and host builds. To apply new values, run `sccache --stop-server`; the next compile starts a new server with that build's environment. Stopping the server resets statistics for all builds sharing it, and `sccache --show-stats` counts all of them.
- A non-empty `RUSTC_WRAPPER` already set when the shell starts is kept. To disable `sccache`, set it to empty: `RUSTC_WRAPPER= nix develop .#upstream-cargo`, or `RUSTC_WRAPPER= cargo build` for one command (also overrides `build.rustc-wrapper` in Cargo config).

## Reproducing flaky tests or hangs under resource limits

- Follow the `test-policy` skill ("flaky や hang の再現") and use `scripts/reproduce-under-limits.sh`; never generate load outside a limited scope.
- The script needs host `systemd-run`, so from inside a sandbox ask for approval to run it unsandboxed.

## CI attic cache (main and pull requests)

The Nix jobs of `.github/workflows/ci.yml` read and write the attic server through `scripts/setup-attic.sh` and `scripts/push-attic.sh`. There is one cache, `evorch` (`home` is only the attic client's name for the server, not a cache). It is public, keeps paths for 14 days, and is the cache the flake (`flake.nix`) and the pod image trust. Both `main` and same-repository pull requests push to it.

Premise: authors of same-repository pull requests are trusted (they can push to the repository), so their builds may go into `evorch`. Only fork pull requests are untrusted, and they receive no secrets. The token scope on the server and the workflow expression below are the real boundary; neither defends against someone with push permission.

`ATTIC_TOKEN` is passed to non-pull-request events only, and `ATTIC_PR_TOKEN` to pull requests only, so a pull request run (which runs the pull request's own scripts) never receives the main token. Both tokens can pull and push `evorch`; they are kept separate so each can be replaced on its own.

| Event | Token | Reads | Writes |
|---|---|---|---|
| push to `main` | `ATTIC_TOKEN` | `evorch` | `evorch` |
| same-repository PR, `ATTIC_PR_TOKEN` set | `ATTIC_PR_TOKEN` | `evorch` | `evorch` (CLI and CEF dependencies only) |
| same-repository PR, `ATTIC_PR_TOKEN` not registered | none | `evorch` (anonymous) | nothing |
| fork PR (no secrets) / pod image | none | `evorch` (anonymous) | nothing |

A failure to use `evorch` fails the job (a silent cold build is worse).

The repository variable `ATTIC_PR_CACHE` is no longer read by `setup-attic.sh`. `ci.yml` still passes it, harmlessly; the variable can be deleted once `ci.yml` stops passing it.

Server-side setup (maintainer; the workflow does none of it):

```sh
# The cache: public, 14 days. It holds everything not on cache.nixos.org,
# because consumers trust no other cache. Every `attic cache configure` call
# must pass --retention-period: without it the retention resets to the server's
# global default, which is 0 (no garbage collection).
attic cache configure evorch --public --retention-period "14 days" --upstream-cache-key-name cache.nixos.org-1

# Tokens. atticadm takes one pattern per flag occurrence, not a comma-separated
# list. Use no wildcard patterns.
atticadm make-token --sub ci-main --validity 1y --pull evorch --push evorch
atticadm make-token --sub ci-pr --validity 1y --pull evorch --push evorch
```

Register them as the repository secrets `ATTIC_TOKEN` (main) and `ATTIC_PR_TOKEN` (PR).

attic cannot revoke a single token (it has no revocation list). Revoking means rotating the server's JWT signing secret, which invalidates every token it issued.
