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
  - Check `cargo -V` on the host and in the sandbox for `turtton/cargo 0.103.0-9-turtton.6` or newer.
  - Once all pool users are updated, this GC race no longer requires `CARGO_BUILD_GC_ENABLED=false`, serialized builds, or a fallback to `nix develop .#upstream-cargo`. Adjust job counts for CPU/memory separately.
- The sandbox does not inherit `RUSTC_WRAPPER` or `sccache` settings. When needed, run `RUSTC_WRAPPER= cargo ...` explicitly; `sccache` configuration and server access are not implicitly shared.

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
