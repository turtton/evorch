# AGENTS.md — working policy

`turtton/evorch` is both the **intent host** (`.intent-cli/`, `intents/evorch/`, domain `evorch`) and the **implementation repository** (`crates/` etc.).

## Working policy

- **Host state and operating docs** (`.intent-cli/`, `intents/`, `docs/`, `AGENTS.md`, `CLAUDE.md`): work directly on `main`; do NOT open a PR unless the operator explicitly asks.
- **evorch code changes** (`crates/` etc.): work in a worktree and open a PR (`worktree-pr` skill). Do not work directly on `main`.
- Screenshots for review/sharing are attached to the PR with `gh pr create/comment --attach`; do not commit them to the repository.
- **Commits**: real commits must use an email verified on the committer's GitHub account and be signed with the configured signing method/key. Never bypass signing failures; GitHub must report pushed commits as verified. Applies even when the `git-best-practices` skill is unavailable.
- **Sync and publish**: `git pull --ff-only` before edits; commit and push after each coherent change (`main` for host state/operating docs, PR branch for code).

## intent-cli operations

- Workflow label transitions go only through installed `intent-cli automation` / `intent-cli worker`. Never edit GitHub labels by hand.
- Routine collaboration uses `intent-cli guide ...`. Do NOT read `intents/rules/**`, copied prompt files, or local workflow-restating skills (`gh-issue-to-pr`, `gh-fix-pr-comment`, copied runbooks). Carve-out: the CLI-owned `intent-cli` dispatcher skill installed via `intent-cli skill install` (single-sourced with `intent-cli skill diff`) is permitted.
- Do NOT call `intent-cli run` or `dotnet run` as a fallback, and do NOT ask `intent-cli` to launch Claude/Codex.
- **Self-describing & ledger**: never answer `intent-cli` command, concept, or protocol questions from memory alone. Resolve from the CLI (`intent-cli --help`, `intent-cli guide commands list`, `intent-cli <group> --help`, and CLI-owned G-numbered guides `grill`/`inspect`/`stack`/`improve`/`next`), and always read `docs/intent-cli-ledger.md` first before operating `intent-cli`. When compressing long sessions, keep only pointers to the CLI and `docs/intent-cli-ledger.md`; do not copy command catalogs or ledger entries into summaries.
- **Wrong-host (G301)**: `.intent-cli/host-binding.toml` records the canonical host repo. If `intent-cli` emits a wrong-host warning from another repo, follow its remediation and do not silently mutate parent state.

## Compatibility policy (pre-v1)

While evorch is v0.x, do NOT preserve backward compatibility for internal on-disk formats (persisted layouts, panel registries, event/storage schemas, e.g. new `PanelKind` variants). Do not add downgrade tolerance or migration layers; failing to load on mismatch is acceptable. Revisit before v1.

This covers only the mismatched record itself failing to load. Threads and lanes that were running before an update must still be able to resume and continue their work without a fatal failure: a mismatched record must not block other valid records (batch/queue/claim processing), and a load failure must not be invisible to the lead or the user. If this is hard to guarantee for a change, consult the user on the handling policy before merging it.

## Development environment

- Build toolchain (`turtton/cargo` fork, shared `~/.cargo/targets` pool, `CARGO_TARGET_DIR`, content-keyed cache rules, `upstream-cargo`/sccache): see `docs/development.md`. For sandbox builds (`LIBCLANG_PATH`, `CEF_PATH`, `LD_LIBRARY_PATH`, guard bundle), use the `sandbox-build` skill; for CEF/browser tests, see `docs/browser.md`.
- Never run unqualified `cargo clean` during concurrent builds (use `cargo clean -p <pkg>`).
- To reproduce flaky tests/hangs under CPU/memory pressure, use `scripts/reproduce-under-limits.sh` (see `test-policy` skill; requires host `systemd-run`, so request unsandboxed approval from a sandbox). Never generate load outside a limited scope.

## Cache correctness gate

Prompt cache preservation is a cost-sensitive correctness contract enforced in CI by `scripts/check-cache-contracts.sh` (run locally when focused validation is needed).

- **Normal turns**: preserve the already-sent provider input prefix, stable instructions, model/settings, tool schemas/order, and cache affinity key.
- **Tool results**: bound output and create artifact references when returning the result; never rewrite previously sent ToolResults based on age or result count.
- **Compaction boundary**: a successful compaction is an explicit one-request history-replacement boundary. System/tools stay unchanged, and subsequent turns preserve the new prefix. A checkpoint-looking string alone does not authorize a reset.
- **Role-chain model switch**: an explicit boundary where cache restarts on the new member. Any required re-summary/compaction is that boundary's single history replacement. Only at the first request to the new member may the runtime additionally re-select the model-dependent System sections fixed at run start (family baseline and model-specific preset); all other System content, tools (schemas/order/descriptions), sent history, ToolResults, and cache affinity key remain unchanged, and later turns preserve the new prefix.
- **Verified planned core handoff (different build)**: may introduce a one-request tool-schema cache boundary only when the new build changes effective tool schemas or their order. Record old/new build identities and schema fingerprints. Not a history-replacement boundary: keep sent conversation, ToolResults, and cache affinity key unchanged, and do not authorize unrelated instruction, model, settings, or permission changes. Subsequent turns preserve the new prefix. Same-build restarts or build changes with unchanged tool schemas/order are not cache boundaries.
- **Non-handoff restart after build update**: continue with the current build's effective tool catalog (do not refuse). Only if it differs from the last sent catalog is the next request a one-request tools-only boundary (not history replacement): keep sent conversation, system/instructions, model/settings, ToolResults, and cache affinity key unchanged, and preserve the new prefix afterward.
- **Tests & enforcement**: cache-affecting features must extend E2E scenarios for their affected paths using the input-derived mock cache and independent wire-prefix assertions (fixed high cached-token fixtures alone cannot prove preservation). For the two tools-only boundaries (verified planned core handoff and non-handoff restart), E2E tests must prove unchanged history and affinity, the intended tool-schema/catalog transition, and prefix reuse on the following turn. For history-replacement boundaries (compaction and role-chain model switch), verify that the new prefix is reused on subsequent turns. Never weaken or remove this contract to make a feature pass; intentional invalidation requires a documented boundary and post-boundary reuse tests.
- **Claude Agent SDK subscription backend only (ADR 0048)**: apply this exception to requests actually served by the resident Claude Agent SDK backend, not to a provider name or model family. SDK-owned preambles, billing blocks, message serialization and provider-side cache affinity need not be byte-identical. Keep the host-owned instructions, settings, ordered tool catalog, canonical conversation, ToolResults and logical run affinity under the rules above. Append only new input on normal turns; do not silently flatten or reseed history.
- **SDK boundaries**: one host-authorized compaction may take multiple SDK requests. After compaction, resume (including verified handoff) or restart, verify reuse of the prefix established at the boundary on the **next normal turn**. Only at a role-chain model switch may the SDK also change its representation of earlier messages on the first follow-up; verify reuse starting with the **normal turn after that first follow-up**. Record the reason and session/build identities. Preserve the host-side history, model-switch and tools-only boundary rules above, including catalog fingerprints on handoff. A cold SDK cache is not permission to replace host history, change permissions or replay a tool. A checkpoint-looking string is not a boundary.
- **SDK verification**: use the pinned SDK against an isolated, input-derived mock. Independently assert the host input, MCP catalog, call/result pairing and prefix reuse on the turns specified above. Before switching the default, run a bounded, authorized live check with two independent fixed-model sessions and distinct, equal-token-length identifiers in their initial inputs. In **each** session, cache-read tokens on the ordinary follow-up must cover the **previous turn's total input in that same session**, within an agreed counting tolerance (proposed: at most 32 tokens below that total). A hit on the shared preamble or catalog alone must not pass. Keep live checks out of CI. All other backends, including native Claude subscription while it exists and Anthropic API-key clients, retain the full wire-prefix gate and its negative mutation tests.

## Current role boundary (ADR 0035, ADR 0040, ADR 0046)

- Flow: **Plan → Work → Final review** (`intents/evorch/decisions/0046-development-roles-and-review-rounds.md` §1). PR2 (file-submitting Planner) is on hold (#1179), so Planner returns plans in its response body (ADR 0046 Appendix A).
- Ownership: **Worker** implements; **Planner** writes detailed execution plans; **Reviewer** exclusively verifies plans/implementations against requirements and issues acceptance verdicts. Plans with design choices receive an initial `plan-review` yielding a three-way verdict (`Approve`, `Conditional approval`, `Send back`; ADR 0046 §4).
- **Final review** allows at most **3 rounds**: specify the primary Worker via `review_of` to pick the Reviewer from configured opposing `review_models`, consult Advisor after a 2nd failure before the next fix, and stop unaccepted if round 3 fails unless the lead decides to continue (ADR 0046 §5 exception).
- Category selection follows the effective `delegate` catalog; model assignments in config are provisional pending eval review (ADR 0046 §3).
- **Advisor** (formerly Oracle) is an optional, read-only pre-decision consultant, not a mandatory stage; it runs nothing, and permission or user-intent questions go to the user, not Advisor (ADR 0035, ADR 0040, ADR 0046 §4).
- The final independent Reviewer must use a separate context from any consulted Advisor; advice is not an acceptance verdict (ADR 0035, ADR 0046 §4).
- **Trial — C1 PRs**: C1 means ≥1000 additions+deletions excluding generated files and at least 2 of 4 flags (public interface, persistence format, permissions/trust boundary, concurrency/async); see `evals/review-split/report.md` §2.1.
- For C1 PRs, add one Reviewer for viewpoint B (correctness & tests), separate from the primary Reviewer, to final-review R1; send both results to the Worker and treat its `must`s like ordinary `must`s. R2 onward uses only the primary Reviewer.
- For each C1 PR, append the added Reviewer's cost, total `must` count, and effective `must` count not overlapping the primary Reviewer's findings to `evals/review-split/trial-log.md`.
- Reassess whether to continue or stop after 10 PRs are recorded; use K1/K2 as guides, not absolute conditions.
