# AGENTS.md — working policy

This repository (`turtton/evorch`) is both the **intent host** for the
`evorch` domain and its **implementation repository**. It owns the durable
intent host state under `.intent-cli/` and `intents/evorch/` and also contains
the evorch code (`crates/` etc.).

- Target repo (implementation): `turtton/evorch` (same repository as the host)
- Domain: `evorch`
- Bootstrapped by `intent-cli intent init` (G293 / G301).

## Working policy

- **Host state and operating docs** — `.intent-cli/` (queue-state, runs.jsonl,
  packets), `intents/`, `docs/`, `AGENTS.md`/`CLAUDE.md`: work directly on
  `main` and do NOT open a PR unless the operator explicitly asks for one.
- **evorch code changes** (`crates/` etc.): work in a worktree and open a PR
  (worktree-pr skill). The "directly on `main`" rule above does not apply.
- Real commits must use an email verified on the committer's GitHub account
  and must be signed with the configured signing method and key. Signing
  failures must not be bypassed. GitHub must report the pushed commits as
  verified. The `git-best-practices` skill documents the general identity
  and signature checks; these requirements also apply when that skill is
  unavailable.
- `git pull --ff-only` before edits. Commit and push after each coherent
  change (to `main` for host state / operating docs, to the PR branch for
  code).
- All workflow label transitions go through installed `intent-cli automation`
  / `intent-cli worker` commands. Never edit GitHub labels by hand.
- Routine collaboration uses `intent-cli guide ...`. Do NOT read
  `intents/rules/**`, copied prompt files, or local skill files that restate
  workflow for routine operation.
- CARVE-OUT: the CLI-owned `intent-cli` dispatcher skill installed by `intent-cli skill install` is PERMITTED — it restates no workflow, is single-sourced from this CLI with `intent-cli skill diff` drift detection, and is distributed only by `intent-cli skill install`. Local skill files that restate workflow (`gh-issue-to-pr`, `gh-fix-pr-comment`, copied runbooks) remain forbidden.
- Do NOT call `intent-cli run` (advanced runtime) or `dotnet run` as a
  fallback. Do NOT ask `intent-cli` to launch Claude/Codex.

## intent-cli knowledge recovery (post-compression)

- `intent-cli` is **self-describing**: never answer intent-cli command /
  concept questions from conversation memory alone. Resolve them from the CLI
  itself first — `intent-cli --help`, `intent-cli guide commands list`,
  `intent-cli <group> --help` (guide / worker / automation / packet / issue /
  closeout / interview), and per-topic guides such as `intent-cli grill`,
  `intent-cli inspect`, `intent-cli stack`, `intent-cli improve`,
  `intent-cli next`.
- Interview / guide protocols (`grill`, `inspect`, `stack`, `improve`, `next`)
  are durable G-numbered guides owned by the CLI, not by this repo. The CLI is
  the single source of truth; a stale recalled summary is a bug, re-fetching
  from the CLI is the fix.
- When operating `intent-cli`, always read `docs/intent-cli-ledger.md` first.
  It is the append-only ledger of verified interfaces and known drifts that
  `--help` and the guides do not reveal.
- When compressing long sessions, keep only the pointers to the CLI and to
  `docs/intent-cli-ledger.md`; do NOT copy command catalogs or ledger entries
  into summaries (they go stale).

## Compatibility policy (pre-v1)

While evorch is v0.x, do NOT preserve backward compatibility of internal
on-disk formats. Persisted layouts / panel registries / event or storage
schemas may change freely (e.g. new `PanelKind` variants) without downgrade
tolerance or migration layers. Old persistence may simply fail to load on a
mismatch. Revisit this policy before cutting a v1 release.

## Development environment

- On `x86_64-linux` and `aarch64-darwin`, the default Nix dev shell resolves
  `cargo` to the turtton/cargo fork from the tag-pinned `turtton-cargo` flake
  input (the systems for which that flake outputs a cargo package). Other
  systems use upstream cargo. rustc, rustfmt, clippy and rust-analyzer still
  come from the fenix toolchain. CI and the crane builds keep the upstream
  cargo. `nix develop .#upstream-cargo` gives the previous setup: fenix's
  cargo, a `target/` per checkout, sccache.
- The Cargo selected inside a sandbox depends on the evorch process's
  `PATH`; entering a dev shell in another terminal does not select the fork
  for an already-running evorch. To share the fork's build pool across thread
  scratches, explicitly allow the existing host `~/.cargo/targets`
  (read-write for Worker and Reviewer, read-only for other roles).
- Allowed canonical strict descendants of the process HOME are also bound at
  the same relative paths below `/tmp/home`, with the same access as their
  original absolute binds. HOME is canonicalized at boundary construction;
  invalid, non-directory or root HOME disables mirrors. HOME itself, parents,
  siblings and external paths never mirror. Explicit permissions still apply
  when automatic cache sharing is disabled. Allow only targets for build
  sharing: allowing all of `~/.cargo` also exposes config and credentials.
- Every Cargo sharing the pool must be turtton.5 or newer: older GC can
  mistake an active host/sandbox symlink for a dangling link and delete it
  (fixed in [turtton/cargo v0.103.0-9-turtton.5](https://github.com/turtton/cargo/tree/v0.103.0-9-turtton.5)).
  After updating the flake, re-enter the host dev shell and restart evorch
  from that shell. Check `cargo -V` on the host and in the sandbox for
  `turtton/cargo 0.103.0-9-turtton.5` or newer.
  Once all pool users are updated, this GC race no longer requires
  `CARGO_BUILD_GC_ENABLED=false`, serialized builds, or a fallback to
  `nix develop .#upstream-cargo`. Adjust job counts for CPU/memory separately.
- The sandbox does not inherit `RUSTC_WRAPPER` or sccache settings. When
  needed, run `RUSTC_WRAPPER= cargo ...` explicitly; sccache configuration and
  server access are not implicitly shared either.
- To reproduce a flaky failure or hang under CPU/memory pressure, use
  `scripts/reproduce-under-limits.sh` (see the `test-policy` skill, "flaky や hang の再現");
  never generate load outside a limited scope. It needs host `systemd-run`, so inside
  the sandbox ask for approval to run it unsandboxed.
- `gui` links no CEF; `evorch-renderer` and `browser-cef` (its `cef` feature) do,
  so cargo builds of them need the CEF distribution. The default Nix dev shell
  sets `CEF_PATH` and `LD_LIBRARY_PATH` for it, but a
  sandbox does not inherit them: pass both explicitly (docs/browser.md,
  `scripts/setup-cef.sh`). The `sandbox-build` skill gives a wrapper that
  loads the whole dev shell environment (also `LIBCLANG_PATH`) in a sandbox.
- The fork ignores `CARGO_TARGET_DIR`, `build.target-dir` and
  `build.build-dir` (with a warning), so do not set them. Intermediate
  artifacts go to `${CARGO_HOME:-~/.cargo}/targets/<workspace>-<hash>/`, with
  dependencies in `shared-deps/`, shared by every checkout; only final and
  test binaries land in each checkout's `target/`. A new checkout of the same
  commit reuses the workspace crates as well, keyed by file content, with two
  exceptions that are rebuilt in every new worktree:
  - A unit whose rustc dep-info names `CARGO_MANIFEST_DIR` or
    `CARGO_BIN_EXE_*`. In tests, read them at run time with
    `std::env::var("CARGO_MANIFEST_DIR")` (`cargo test` and `cargo nextest`
    set both) instead of `env!`.
  - A file the unit reads that is not content-keyed, which falls back to an
    mtime check that a fresh worktree always fails. The fork keys a target by
    the files of its package in directories that hold no other target's root.
    The root files of other targets (`tests/*.rs`), the directories they sit
    in (`tests/`, `examples/`, `src/` for an integration test) and anything
    outside the package (`docs/`, other crates) are mtime-checked. Put data
    that a lib and its tests both `include_str!` in a directory other than
    `src/` and `tests/` (for example `fixtures/`, `undo/`,
    `shared-test-support/`), and read files outside the package at run time
    rather than with `include_str!`; otherwise a lib reading from `tests/`
    invalidates its crate and every dependent.
- Those directories live outside the repository and are not removed with a
  worktree; delete them by hand (`rm -rf ~/.cargo/targets/<dir>`) when they
  grow large, but never while in use. Unqualified `cargo clean` deletes the
  shared build directory without locking; do not run it during concurrent
  builds. Use `cargo clean -p <pkg>` when package-scoped cleanup is needed.
- The fork shell does not use sccache: an unset `RUSTC_WRAPPER` becomes the
  empty string, which also overrides a `build.rustc-wrapper` in Cargo config
  (the user's `~/.cargo/config.toml` may set one). A non-empty `RUSTC_WRAPPER`
  that is already set when the shell starts is kept.
- The rest of this section describes the `upstream-cargo` shell. Every
  checkout (the main clone and each git worktree) builds into its own
  `target/`, Cargo's default (gitignored). Do not point `CARGO_TARGET_DIR` at
  one directory from several checkouts: their same-named workspace crates
  overwrite each other's artifacts there and cause spurious compile errors.
- That shell sets `RUSTC_WRAPPER=sccache`, so most compiled dependency
  crates are reused across checkouts. sccache does not cache workspace crates
  (incremental in the dev profile), proc-macros or build scripts, and
  dependencies that compile checkout-specific paths, such as build-script
  output in `OUT_DIR`, miss once in each checkout.
- The cache uses sccache's defaults: `~/.cache/sccache` on Linux
  (`~/Library/Caches/Mozilla.sccache` on macOS), capped at 10 GiB.
  `SCCACHE_DIR` and `SCCACHE_CACHE_SIZE` (for example `20G`) change them, but
  a running sccache server keeps the values it started with. One server is
  shared by every checkout and by host builds that use sccache. To apply new
  values, run `sccache --stop-server`; the next compile from any build starts
  a new server with that build's environment. Stopping the server also resets
  the statistics of every build sharing it, and `sccache --show-stats` counts
  all of those builds, not only this checkout's.
- In the `upstream-cargo` shell, a `RUSTC_WRAPPER` that is already set when
  the shell starts is kept. To disable sccache, set it to the empty string:
  `RUSTC_WRAPPER= nix develop .#upstream-cargo`, or
  `RUSTC_WRAPPER= cargo build` for one command. The empty value also
  overrides a `build.rustc-wrapper` in Cargo config.

## Wrong-host detection (G301)

`.intent-cli/host-binding.toml` records the canonical host repo for this
domain. If you operate this domain from a different host repo, expect
`intent-cli` to surface a structured wrong-host warning with remediation
steps; do not silently proceed with parent-state mutation.

## Cache correctness gate

Prompt cache preservation is a cost-sensitive correctness contract. CI enforces
this contract with `scripts/check-cache-contracts.sh`. Run the script manually
when focused local cache validation is needed.

- Normal turns must preserve the already-sent provider input prefix and stable
  instructions, model/settings, tool schemas/order, and cache affinity key.
- Bound tool output and create artifact references when returning the result.
  Do not rewrite previously sent tool results based on age or result count.
- A successful compaction is an explicit one-request history-replacement
  boundary. Its system/tools remain stable, and later turns must preserve the
  new prefix. A checkpoint-looking string alone is not permission to reset.
- A role-chain model switch is also an explicit boundary: the cache restarts on
  the new member, the re-summary or compaction prepared for it is that
  boundary's one history replacement, and later turns must preserve the new
  member's prefix.
  A role-chain member transition may additionally re-select, only at the boundary of the first request to the new member, the model-dependent System sections fixed at run start (the family baseline and the model-specific preset). This exception does not permit changes to any other System content, tools, their order or descriptions, sent history, ToolResults, or the cache affinity key. Any required re-summary or compaction is the same single history replacement prepared at that boundary, and later requests must preserve the new prefix.
- A verified planned core handoff to a different build may introduce a
  one-request tool-schema cache boundary only when that build changes the
  effective tool schemas or their order. Record the old/new build identities
  and schema fingerprints. This is not a history-replacement boundary: keep
  the sent conversation, ToolResults and cache affinity key unchanged. It does
  not authorize unrelated instruction, model, settings or permission changes.
  Subsequent turns must preserve the new prefix. A same-build restart, or a
  build change with unchanged tool schemas/order, is not a cache boundary.
- End-to-end tests for this boundary must use the input-derived mock cache
  and independent wire assertions, proving unchanged history and affinity,
  the intended schema transition, and prefix reuse on the following turn.
- A non-handoff restart after a build update continues with the current build's
  effective tool catalog; it is not refused. When that catalog differs from the
  one the conversation last sent, the next request is a one-request tools-only
  cache boundary, not a history-replacement boundary: keep the sent
  conversation, system/instructions, model/settings, ToolResults and cache
  affinity key unchanged, and preserve the new prefix on subsequent turns.
  End-to-end tests for this boundary follow the same input-derived mock cache
  and independent wire-assertion rules.
- Cache-affecting features must extend the end-to-end scenarios for their
  affected paths. Keep the input-derived mock cache and independent wire-prefix
  assertions; fixed high cached-token fixtures alone cannot prove preservation.
- Do not weaken or remove this contract to make a new feature pass. Intentional
  invalidation requires a documented boundary and tests for reuse after it.

## Current role boundary (ADR 0035, ADR 0040, ADR 0046)

- Development follows Plan → Work → Final review
  (`intents/evorch/decisions/0046-development-roles-and-review-rounds.md` §1).
  PR2 (file-submitting Planner) is on hold (#1179), so Planner returns plans in
  its response body (ADR 0046 Appendix A).
- Implementation belongs to Worker; detailed execution plans belong to Planner.
  Comparing implementation results or plans against requirements and issuing an
  acceptance verdict belongs exclusively to Reviewer; `plan-review` runs
  initially on plans with design choices and yields a three-way verdict
  (`Approve`, `Conditional approval`, `Send back`; ADR 0046 §4).
- Final review allows at most 3 rounds: designate the primary Worker via
  `review_of` to select the Reviewer from configured opposing `review_models`,
  consult Advisor after a 2nd failure before the next fix, and stop unaccepted
  if round 3 fails (ADR 0046 §5).
- Worker categories include `wide`, `focused`, and `quick`; Advisor categories
  are `requirements` and `optimization`. Model assignments are set in config and
  provisional pending eval review (ADR 0046 §3).
- Advisor (formerly Oracle) is an optional, read-only consultant before a
  decision, not a mandatory stage (ADR 0035, ADR 0046 §4). Return options,
  trade-offs, a recommendation, uncertainty, and information that would change
  the decision.
- The Orchestrator consults Advisor when it needs a step back: a must finding
  persists after re-review, Worker and Reviewer disagree, or final review hits
  a 2nd failure (ADR 0046 §5); a child's technical question is not settled by
  the requirements and the Orchestrator lacks grounds to decide it alone; or
  collected evidence does not narrow the cause hypotheses (Advisor proposes the
  checks that discriminate them; it runs nothing). Permission and user-intent
  questions go to the user, not Advisor (ADR 0040, ADR 0046 §4).
- The final independent Reviewer must use a separate context from the consulted
  Advisor. Advice is not an acceptance verdict (ADR 0035, ADR 0046 §4).
