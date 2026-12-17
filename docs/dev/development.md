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
  - Check `cargo -V` on the host and in the sandbox for `turtton/cargo 0.103.0-9-turtton.5` or newer.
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

## CI attic caches (main vs pull requests)

The Nix jobs of `.github/workflows/ci.yml` read and write the attic server through `scripts/setup-attic.sh` and `scripts/push-attic.sh`. Pull requests never write to the main cache `home`, and they never receive the main token: `ATTIC_TOKEN` (which can push to `home`) is passed to non-pull-request events only, and `ATTIC_PR_TOKEN` to pull requests only.

| Event | Token | Reads | Writes |
|---|---|---|---|
| push to `main` | `ATTIC_TOKEN` | `home` + PR cache (best effort) | `home` (never the PR cache) |
| same-repository PR, `ATTIC_PR_TOKEN` set | `ATTIC_PR_TOKEN` | `home` + PR cache (best effort) | PR cache (CLI and CEF dependencies only), if the PR cache is usable |
| same-repository PR, `ATTIC_PR_TOKEN` not registered | none | `home` (what it serves without a token) | nothing |
| fork PR (no secrets) | none | `home` (without a token) | nothing |

The PR cache read is best effort everywhere: if the cache does not exist, the token cannot pull from it or `ATTIC_PR_CACHE` is not a plain cache name, the job prints a `::warning::` and keeps using `home` alone (and a pull request pushes nothing). Only a failure to use `home` fails the job. `main` reads the PR cache so that the first `main` build after a dependency change can substitute what a PR already built; it still pushes to `home` only.

The PR cache name is the repository variable `ATTIC_PR_CACHE` (a bare cache name; `server:cache` and the name of the main cache are refused). When the variable is unset the script falls back to `home-pr`. This repository's actual cache is `evorch`; the commands below use that name.

Server-side setup (maintainer, once; the workflow does none of it):

```sh
# 1. A cache with a short retention. Paths signed by `home` are skipped on push
#    (the PR build substitutes them from `home`), so the PR cache only receives
#    what the PR itself built. Passing --upstream-cache-key-name replaces the
#    default, so keep cache.nixos.org-1.
attic cache create evorch --upstream-cache-key-name cache.nixos.org-1 --upstream-cache-key-name home
attic cache configure evorch --retention-period "14 days"

# 2. A token that can push to the PR cache only and pull from both caches.
#    atticadm takes one pattern per flag occurrence, not a comma-separated list.
atticadm make-token --sub github-ci-pr --validity 1y --pull home --pull evorch --push evorch
```

Register the token as the repository secret `ATTIC_PR_TOKEN` and set the variable `ATTIC_PR_CACHE` to the cache name. `ATTIC_TOKEN` stays the main-cache token: for `main` to read the PR cache it needs pull permission on it (or make the PR cache public-read), and it needs no push permission there.

Not done here: serving the main-cache secret from a protected GitHub environment (restricted to `main`) would keep it out of pull request runs by configuration rather than by the workflow expression.
