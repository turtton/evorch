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
- Allowed canonical strict descendants of the process `HOME` are mirrored at the same relative paths under `/tmp/home` with the same access (see `docs/harness-reliability.md` for full mount and precedence rules; explicit permissions still apply when automatic cache sharing is disabled).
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
- The default Nix dev shell sets `CEF_PATH` and `LD_LIBRARY_PATH`, but a sandbox does not inherit them: pass both explicitly (see `docs/browser.md` and `scripts/setup-cef.sh`) or use the `sandbox-build` skill wrapper, which loads the full dev shell environment (including `LIBCLANG_PATH`).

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

The Nix jobs of `.github/workflows/ci.yml` read and write the attic server through `scripts/setup-attic.sh` and `scripts/push-attic.sh`. Pull requests never write to the main cache:

| Event | Reads | Writes |
|---|---|---|
| push to `main` | `home` + PR cache (best effort) | `home` (unchanged; never the PR cache) |
| same-repository PR, `ATTIC_PR_TOKEN` set and the PR cache (`home-pr`, or `ATTIC_PR_CACHE`) usable | `home`, PR cache | PR cache (CLI and CEF dependencies only) |
| same-repository PR, `ATTIC_PR_TOKEN` unset or the PR cache unusable | `home` (+ PR cache, best effort, with `ATTIC_TOKEN`) | nothing |
| fork PR (no secrets) | `home` (without a token) | nothing |

The PR cache read is best effort everywhere: if the cache does not exist or the token cannot pull from it, the job prints a `::warning::` and keeps using `home` alone. Only a failure to use `home` fails the job. `main` reads the PR cache so that the first `main` build after a dependency change can substitute what the PR already built; it still pushes to `home` only.

Server-side setup (maintainer, once; the workflow does none of it):

```sh
# 1. A cache with a short retention. Paths signed by `home` are skipped on push
#    (the PR build substitutes them from `home`), so `home-pr` only receives what
#    the PR itself built. Passing --upstream-cache-key-name replaces the default,
#    so keep cache.nixos.org-1.
attic cache create home-pr --upstream-cache-key-name cache.nixos.org-1 --upstream-cache-key-name home
attic cache configure home-pr --retention-period "14 days"

# 2. A token that can push to home-pr only and pull from both caches.
atticadm make-token --sub github-ci-pr --validity "1y" --pull "home,home-pr" --push "home-pr"
```

Then add the token as the repository secret `ATTIC_PR_TOKEN`. The cache name defaults to `home-pr`; to use another name, set the repository variable `ATTIC_PR_CACHE` (and create the cache, and scope the token, under that name). A name equal to the main cache is refused. The existing `ATTIC_TOKEN` stays as the main-cache token and is used by `main` runs; for `main` to read the PR cache it needs pull permission on it (or make the PR cache public-read). It needs no push permission on the PR cache. Without `ATTIC_PR_TOKEN`, pull requests push nothing and read `home` (plus the PR cache if `ATTIC_TOKEN` can pull from it).
