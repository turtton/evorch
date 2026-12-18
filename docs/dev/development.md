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

The Nix jobs of `.github/workflows/ci.yml` read and write the attic server through `scripts/setup-attic.sh` and `scripts/push-attic.sh`. Two caches are used (`home` is only the attic client's name for the server, not a cache):

- `evorch`: the main cache. It is public, keeps paths for 14 days, and is the cache that the flake (`flake.nix`) and the pod image trust. Only `main` writes to it.
- `evorch-pr`: the PR cache. It is private, keeps paths for 14 days, and no flake, pod image or `main` job trusts its signing key.

Premise: authors of same-repository pull requests are trusted (they can push to the repository); only fork pull requests are untrusted, and they receive no secrets. The split keeps unmerged builds out of `evorch`. The scope of each token on the server is the real boundary; the script's refusals only guard against configuration mistakes. Neither defends against someone with push permission.

`ATTIC_TOKEN` (which can push to `evorch`) is passed to non-pull-request events only, and `ATTIC_PR_TOKEN` to pull requests only.

| Event | Token | Reads | Writes |
|---|---|---|---|
| push to `main` | `ATTIC_TOKEN` | `evorch` | `evorch` |
| same-repository PR, `ATTIC_PR_TOKEN` set | `ATTIC_PR_TOKEN` | `evorch` + PR cache (best effort) | PR cache (CLI and CEF dependencies only), if the PR cache is usable |
| same-repository PR, `ATTIC_PR_TOKEN` not registered | none | `evorch` (anonymous) | nothing |
| fork PR (no secrets) / pod image | none | `evorch` (anonymous) | nothing |

`main` does not read the PR cache: its output must not depend on unmerged PR builds. The first `main` build after a dependency change therefore builds the dependencies itself.

The PR cache read is best effort: if the cache does not exist, the token cannot pull from it or `ATTIC_PR_CACHE` is not a plain cache name, the job prints a `::warning::` and keeps using `evorch` alone (and the pull request pushes nothing). Only a failure to use `evorch` fails the job.

The PR cache name is the repository variable `ATTIC_PR_CACHE` (a bare cache name; `evorch-pr` when unset; `server:cache` and `evorch` are refused).

Server-side setup (maintainer; the workflow does none of it):

```sh
# 1. The PR cache: private (the default), 14 days. Passing --upstream-cache-key-name
#    replaces the default, so keep cache.nixos.org-1. Paths signed by `evorch` are
#    skipped on push (the PR build substitutes them from `evorch`).
attic cache create evorch-pr --upstream-cache-key-name cache.nixos.org-1 --upstream-cache-key-name evorch
attic cache configure evorch-pr --retention-period "14 days"

# 2. The main cache: public, 14 days. It holds everything not on cache.nixos.org,
#    because consumers trust no other cache.
attic cache configure evorch --public --retention-period "14 days" --upstream-cache-key-name cache.nixos.org-1

# 3. Tokens. atticd-atticadm takes one pattern per flag occurrence, not a
#    comma-separated list. Use no wildcard patterns.
atticadm make-token --sub github-ci-main --validity 1y --pull evorch --push evorch
atticadm make-token --sub github-ci-pr --validity 1y --pull evorch-pr --push evorch-pr --pull evorch
```

Register them as the repository secrets `ATTIC_TOKEN` (main) and `ATTIC_PR_TOKEN` (PR), and set the variable `ATTIC_PR_CACHE` to `evorch-pr`.

- Every `attic cache configure` call must pass `--retention-period`: without it the retention resets to the server's global default, which is 0 (no garbage collection).
- attic cannot revoke a single token (it has no revocation list). Revoking means rotating the server's JWT signing secret, which invalidates every token it issued.
- CI no longer uses `home`.

Not needed under the premise above: serving the main-cache secret from a protected GitHub environment (restricted to `main`) would keep it out of pull request runs by configuration rather than by the workflow expression, but a same-repository pull request author can already push.
