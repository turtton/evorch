# ADR 0056: Run cloud lanes in a Fly.io Sprites environment

## Status

**Accepted** (2026-12-26). It adds a cloud execution target for lanes ([ADR 0044](0044-lane-threads.md)). Local lanes, the bubblewrap sandbox rules of [ADR 0021](0021-bwrap-linux-sandbox.md) and the one-core-per-configuration-directory model of [ADR 0045](0045-single-core-and-client-protocol.md) are unchanged. Option B of the design memo is deferred (section 12). It depends on [ADR 0050](0050-core-federation-for-cluster-lanes.md), which is still Proposed.

**Amended by** the [2026-12-27 addendum](#addendum-2026-12-27-manifest-sync-replaces-the-git-seed-and-remote) and the [2026-12-27 v1 addendum](#addendum-2026-12-27-v1-sync-sends-no-symlinks-no-windows-fallback). Manifest sync replaces the git seed and the agent-facing git remote. The sentences they supersede are listed in those addenda.

## Context

- The PoC in [`docs/dev/cloud-sandbox-research.md`](../dev/cloud-sandbox-research.md) §13 (2026-12-26, Fly.io Sprites 2) measured the following. A 32 GB Sprite ran a cold build in 244–250 s, against 3,132–4,354 s on a 16 GB Sprites 1. The 16 GB size was unstable because the balloon reclaimed memory. All 4,397 support tests passed on two 16 GB Sprites. A durable disk survived a cold stop. The PoC recommended conditional adoption, for build and test only.
- A first design iteration proposed a remote build/test executor that syncs and runs each command. The user rejected it as too CI-like: every command pays a sync and a turnaround, and the agent works in two places.
- The user then chose to run the whole lane against a cloud workspace. The environment holds no secrets, so cloud lanes should be at least as comfortable to use as local ones.

## Decision

### 1. Topology (option A)

- The evorch core, the agent loop, LLM credentials, lane management, questions, approvals, review, web search, MCP and the browser stay local.
- A cloud lane runs its workspace tools (shell, read, edit, apply_patch, grep, glob, code_symbols, git_diff, LSP, build and test) against a per-lane environment.
- A resident evorch tool executor runs inside the environment. It talks to the core over one stream carried by the provider's exec stream. One tool call is one round trip.
- The executor is started on each wake. A warm stop ends its processes (PoC §13.6), so its state lives only in the call ledger (section 10).
- The core treats every result from the environment as untrusted. It applies output limits and redaction again before the result reaches the model context.
- The agent can still run commands locally through the shell, with a local target directory.
- A tool that needs a local path (allowed directories, an MCP server that reads local files, a browser on localhost) returns an explicit error in a cloud lane.

### 2. Selection

- A project enables cloud in its settings (section 8). The lead chooses per lane with a `cloud` argument on `lane_open`.
- Omitting `cloud` opens a local lane. `cloud` is refused when the project has cloud disabled.
- The choice is fixed for the life of the lane.
- v1 is lane-level only. Mid-lane attach and thread-level use are later extensions. The binding is keyed by thread ID so that thread-level use can be added later.

### 3. Git

- There is no import or export feature.
- The agent uses git itself. It fetches from the environment through a git remote that evorch configures for the lane. The core relays the transport over the lane's exec stream, so the shell and its git helpers never see the provider token.
- Commits are made and signed locally, and pushes and PRs go out from the local checkout.
- No secret enters the environment: no GitHub token, no LLM credential, no signing key and no provider token.

### 4. No additional restrictions inside the environment

- There is no nested bwrap, no additional approval and no evorch-managed egress allowlist. The environment uses the provider's default networking.
- Because no nested sandbox is used, `sandbox_access` has no effect on cloud execution.
- Rationale: the sandbox protects the local machine by construction, and the environment holds no secrets.

### 5. Lifecycle, ledger and concurrency

- Each lane has one environment. It is forked from a per-project template checkpoint (about 3–5 s, PoC). The template holds the toolchain, the clone and a built `target/`.
- The workspace is on a durable disk for the life of the lane. The environment sleeps when idle and wakes on the next tool call (about 4–5 s from cold, PoC §13.6). A lease is held only while a call or a shell job is running.
- The environment is destroyed unconditionally when the lane closes, or after 7 idle days. Work that exists only in the environment is lost at that point. Fetch it into the local repository first (section 3).
  - The 7 idle days count from the last recorded use of the environment incarnation. The host keeps that time in its ledger and continues counting across core restarts.
  - Wall-clock changes of any kind are accepted and out of scope by user decision: forward or backward, at runtime or while the core is not running. The host adds no mechanism to detect or correct them; keeping the system clock correct is the user's responsibility. After a forward jump, an environment can be destroyed early if no later use was recorded, including when a lease was used across the jump and the core crashed or lost power before the next save. After a backward jump, it can be destroyed late.
- evorch keeps a ledger of environments: provider, environment ID, lane, state and limits. The ledger is the source for reconnection after a core restart.
- An environment that is not in the ledger is an orphan. Orphans are listed in the GUI and destroyed only after user confirmation.
- The number of simultaneously running environments is capped (default 4). At the cap, a wake either waits in a queue (default) or is refused. The user selects the behaviour in settings.

### 6. Cost, budget and provider limits

- There is no per-lane estimate, reservation or cap. Runtime cannot be predicted, and a cap would cut the agent's autonomy.
- evorch meters each lane's cost as awake seconds × rate. It reconciles the metered cost with the provider usage API, which lags by up to 5 minutes, and shows the result only.
- A monthly budget (default $100) is compared with metered spend. At 80% the user is notified.
- At 100%, new environments and new cloud tool calls are refused. Calls already in flight finish. Resuming or raising the budget is a user action only.
- evorch does not set or change provider spend limits. It shows them when the provider returns them, and leaves them to the user.
- Fly facts (sources in References). A per-Sprite spend limit is a UTC-month limit, checked every few minutes, not an exact cap. When it is reached, starts, exec, console, URL and fork are refused until it is raised or the month ends. Storage at rest is not counted. The organization spend alert emails at 90% and 100% and does not stop anything. The official docs reviewed describe no organization-wide hard cap. That is not proof that none exists.
- Consequence: the evorch budget gate is the primary guard. Destruction after 7 idle days is the main control over stored environments.
- Rates: 32 GB awake costs about $0.75/h (RAM about $0.70/h plus CPU; PoC §13.1 and the design memo). $100 covers about 130 awake hours, or about 25–30 five-hour lanes a month. Both figures are estimates (Open items, item 6).

### 7. Machine size

- v1 uses a fixed 32 GB of RAM. 16 GB was unstable in the PoC. Above 16 GB the full requested RAM is billed (PoC §13.1).
- Fly applies a RAM change at the next cold start, and a fork inherits its source's configuration (sources in References). v1 does not resize.
- Dynamic switching between a small size and 32 GB needs a later PoC. The user approves that PoC before any spending.

### 8. Credentials and settings

- The provider token is a dedicated token in the core's CredentialStore. It is used only by the provider implementation inside the core, in its API and exec-stream requests. It is never passed to a child process or an agent shell, and it is never placed in the environment.
- Settings exist at two levels: user (the user's configuration) and project (`.agents/evorch/config.toml`). A project setting may only narrow a user-level value. Widening is allowed only in user settings.
- A project's monthly budget and environment cap add per-project ceilings on top of user-wide values. Each must be less than or equal to the corresponding user value; larger values are invalid configuration. U1 defines and validates these values; U3 and U4 apply them.
- User settings: the provider, token state and region; the monthly budget and its warning level; the environment cap and its behaviour at the cap.
- Consent: before the first cloud lane of a project, the core shows what will be sent, namely the lane's base commit and that commit's tracked files. The user consents once per project.

### 9. Provider boundary

- A thin provider trait has two planes.
  - Control plane: create, fork from a checkpoint, checkpoint, sleep, wake, destroy, list, read usage and read the spend limit.
  - Data plane: the exec stream and the initial upload. File operations go over evorch's own protocol, not the trait.
- Capability flags declare whether the provider supports fork, a readable spend limit, a usage API and egress control.
- Fly Sprites is the first provider. A local test provider runs the same contract in tests. Other providers come later.
- Fly-specific behaviour stays inside the Fly implementation: warm and cold stops, durable and ephemeral disks, the region (iad only, per the PoC) and the pricing table.

### 10. Failure handling

- An unreachable environment and the waking state are shown to the user.
- The core chooses an ID for each tool call before sending it. The in-environment ledger records a start and a finish for each ID.
- After a disconnect, the core queries the ledger by ID. Each call resolves to one of three states.
  - Finished: the result is collected.
  - Interrupted: it started, and no process or finish record remains.
  - Not started is reported only when the executor refused that specific send on the live connection; a missing record is an observation, not proof that the call did not run.
- A call of unknown outcome is never re-sent automatically. The agent sees the state and decides what to do.
- Existing local lanes are unaffected. An unreadable cloud binding stops only that lane. It is shown to the lead and the user, and the lane never falls back to local execution.

Addendum (restart recovery): after a core restart, every interrupted cloud call is reported as possibly executed with an unknown outcome. The notice may list bounded, untrusted ledger observations for matching identifiers, but does not attribute them to the call, does not carry any result body, and gives no settled verdict, even when a matching record is final. This deliberately differs from live disconnect recovery, which collects the result. The runtime never replays a call.

### 11. GUI

- A "Cloud" dock tab in the right column shows the following.
  - A budget meter with metered and billed amounts.
  - All environments with their states: asleep, awake, waking, unreachable, destroying, queued.
  - The actions Sleep now and Destroy.
  - Orphans, each with confirmation before destruction.
- User settings appear as a card in Features. Project settings appear as a section in Project settings.
- Cloud badges appear on Lanes and Agents rows. A subtle cloud or local marker appears on tool rows. Cloud notifications are sent, and a cloud cost view appears in Usage.
- The layout follows the chosen mock, evorch artifact `artifact-f073920aef7299df3742720b20c91091`. The alternative `artifact-ad9a8c97cd13ea8057d84c7cca9a0794` was not chosen.

### 12. Option B (core and agent inside the environment): deferred

Option B would run the core and the agent loop inside the environment. Its risk is not the VM isolation itself. The risk is co-locating LLM credentials with code the agent runs, under DNS-only egress with no audit.

- An unsandboxed shell inherits the core's environment, including any API key in it. The same user or root can also read the credential file, `/proc/<pid>/environ` and process memory.
- The readers are build scripts, proc macros, dependency tests and commands steered by prompt injection.
- Unlike local execution, exfiltration cannot be detected. There is no egress audit, and the LLM API domain is itself allowed.
- The credential is copied into the provider's disk, checkpoints and forks. Option A's advantage, that the VM has nothing to steal, disappears.
- A nested bwrap would reproduce the local boundary for the `isolated` and `network` modes. It does not reach `unsandboxed` or VM root.
- Option B also needs two cores (ADR 0045), a relay or web transport for the GUI, and the ADR 0050 work.

Conditions to revisit option B:

1. Boundary tests for a nested sandbox, and a separate user ID for the core.
2. Measured egress enforcement and a means of recording egress.
3. ADR 0050 resumed.
4. A decision on short-lived, scoped API keys. A subscription OAuth token cannot be narrowed. Handing any such key to the environment needs the user's approval.

### 13. Implementation units

- U1: the provider trait, the Fly Sprites implementation, the local test provider, configuration and the CredentialStore token.
- U2: remote tool execution. This covers the in-environment executor, the stream protocol, the call ledger and the core-side result limits.
- U3: lane binding, lifecycle, the environment ledger, the concurrency cap, restart recovery, the git remote and consent.
- U4: metering and the budget gate.
- U5: GUI.
- Later: the size PoC (dynamic switching), thread-level use and option B.
- Cloud lanes are not used in a real project until U3 and U4 are in place.

## Consequences

- Tools in a cloud lane run against a remote workspace. Tools that need local paths fail explicitly (section 1).
- Unfetched work is lost when the environment is destroyed (section 5).
- At the budget limit, new environments and new cloud calls are refused. A long lane can stall until the user raises the budget.
- Cache: the tool catalog and its order do not change. The execution target is fixed when the lane opens and is described in the run-start System text, so the prefix does not change per turn. Cache-affecting parts need E2E tests with the input-derived mock cache, as AGENTS.md requires.
- Compatibility: existing lanes stay local. The binding is stored in the new ledger, and existing lane records do not change.
- Latency: each tool call adds one round trip. The PoC measured about 1.2 s for one exec through flyctl. The expected cost of many small calls depends on the RTT from Japan to iad, which is open.
- Cost is metered and shown per lane, but not capped per lane.

## Alternatives considered

- A remote build/test executor with per-command sync: rejected as too CI-like (see Context).
- One provider exec per tool call: about 1.2 s per call in the PoC, too slow for many small calls.
- A dedicated git import feature: rejected. The agent uses git itself (section 3).
- A nested bwrap inside the environment: rejected for v1 (section 4).
- A two-stage egress allowlist, evorch-set spend limits and a per-lane reservation: rejected.
- Option B now: deferred (section 12).

## Open items (not verified)

1. The RTT from Japan to iad, and its effect on many small tool calls.
2. The idle timeout, the awake ratio and their cost impact.
3. Wake time after a warm stop.
4. Stability of long exec streams.
5. Whether an open exec stream keeps the environment awake.
6. Whether the $100 budget covers the planned usage: about 130 awake hours at $0.75/h, which is the design memo's estimate.
7. Whether evorch can read the spend limit in practice, and whether a limit stop leaves the environment cold. The Fly docs do not confirm the latter.
8. Resizing at a cold start, and forking at a smaller size. The PoC did not test either.

## References

Fly.io official documentation and announcements, accessed 2026-12-26.

- Spend limit, CLI: https://docs.fly.io/flyctl/cmd/fly_sprites_spend-limit
- Spend limit set, CLI: https://docs.fly.io/flyctl/cmd/fly_sprites_spend-limit_set
- Update a Sprite, API (`spend_limit` field): https://docs.fly.io/sprites/api/2026-12-01/sprites/update-a-sprite
- Get a Sprite, API (storage at rest is not counted): https://docs.fly.io/sprites/api/2026-12-01/sprites/get-a-sprite
- Organization billing alert, CLI: https://docs.fly.io/flyctl/cmd/fly_billing_alert
- Sprite usage, CLI: https://docs.fly.io/flyctl/cmd/fly_sprites_usage
- Read Sprite usage, API (publication delay of 5 minutes): https://docs.fly.io/sprites/api/2026-12-01/usage/read-sprite-usage
- Read organization usage, API: https://docs.fly.io/sprites/api/2026-12-01/usage/read-organization-usage
- Sprite configuration update, CLI (RAM change takes effect at the next cold start): https://docs.fly.io/flyctl/cmd/fly_sprites_config_update
- Fork a Sprite from a checkpoint, API (the fork inherits the source's configuration): https://docs.fly.io/sprites/api/2026-12-01/checkpoints/fork-a-sprite-from-a-checkpoint
- Sprites 2.0 general availability: https://fly.io/changelog/sprites-2-0-is-generally-available/

Repository:

- PoC record: [`docs/dev/cloud-sandbox-research.md`](../dev/cloud-sandbox-research.md) §13.

## Addendum (2026-12-26): per-project template environments

This addendum defines how the template of section 5 is detected, built, refreshed and kept. It amends sections 5, 6 and 8 for template Sprites only. The rest of this ADR is unchanged.

### Context

- Section 5 says each lane forks from a per-project template, but not how the template is defined, built or refreshed.
- A missing or stale template makes every new cloud lane slow or broken.
- A build is mechanical: compare a fingerprint, then run fixed steps. It needs no LLM and no resident agent.

### Decisions

**Definition**

- The definition is detected from repository files, in this order:
  - `flake.nix` → `nix` preset.
  - `mise.toml`, `mise.lock` or `.tool-versions` → `mise` preset.
  - Otherwise → `script` preset (a repository script runs setup).
- A project can override it in `.agents/evorch/config.toml` under `[cloud.template]` (`kind`, `shell`, `warm`, `watch`). The shape is indicative; U6a fixes it.
- `devcontainer` is out of v1.
- evorch itself uses the `nix` preset. `mise` is the non-Nix preset. The mise `nix:` backend (experimental in v2026.12.15, cache-only, x86-64 Linux packages) is revisited after it leaves experimental status.

**Build**

- Builds are a core job. There is no resident environment agent, and no LLM runs in the build path.
- A build starts on:
  - `lane_open`, when the toolchain fingerprint (a hash of the definition and the watched lockfiles) differs from the last successful build;
  - a GUI Rebuild;
  - a lead operation.
- The lead is involved only when a build fails, and then delegates the fix to a Worker. The lead never runs a build itself.
- One dedicated durable template Sprite exists per project. It is updated in place. Each successful build creates a versioned checkpoint. Fork depth stays 1.
- Build steps:
  1. Restore the last successful version, or create the Sprite if none exists.
  2. Send the main commit T through the lane git path (section 3).
  3. Run setup.
  4. Write the activation env file (see below).
  5. Run `warm`.
  6. Run GC of the build pool (optional).
  7. Run the verification command.
  8. Checkpoint, labelled with the commit, fingerprint and schema version.
  9. Record the result in the ledger.
- A failed build keeps the current version, records the failure and keeps a bounded local log (last 5 runs). There is no automatic retry. The next trigger or a manual Rebuild restores the last successful version first. The lead and the user are notified.
- Checkpoints kept: the current version, the last successful version, and any version a live lane references. Fly keeps the last 100 checkpoints per Sprite.
- The template writes an activation env file, for example the output of `nix print-dev-env`, including shellHook. The U2 executor reads it. The executor binary and secrets are not baked into the template.

**Waiting and freshness**

- If no successful template exists at cloud `lane_open`, the core starts a build. The lane waits in the "waiting for template" state, using the same queue as the concurrency cap. If the build fails, `lane_open` returns an error to the lead.
- At `lane_open`, if the last successful template is 50 or more commits, or 7 days or more, behind main, the core starts a background incremental refresh.
- Running lanes are never mutated. A new lane always forks from the last successful version.

**Lifecycle, cap and budget (amends sections 5, 6 and 8)**

- While building, the template Sprite counts toward the concurrency cap and the budget. At the cap the build queues. At 100% of budget the build is refused.
- While idle, the template Sprite does not count toward the cap.
- The 7-day idle deletion of section 5 does not apply to the template. It is kept until cloud is disabled for the project or the user deletes it.
- Consent (section 8) covers the main commit sent for the template. Later refreshes need no further confirmation.
- A template cannot be deleted while lanes forked from it remain.

**evorch's own template**

- Shell: the default `turtton/cargo` shell, with fallback to `.#upstream-cargo`.
- The private attic cache is assumed unreachable from cloud. The core does not accept flake `nixConfig` in cloud.
- CEF is x86_64-linux only. v1 is limited to x86_64-linux.

### Consequences

- A cloud lane opened before the first successful build waits. The first full build is estimated at 20–40 minutes (unverified).
- The template is kept until the user acts. At rest, a 45 GB template in cold storage costs about $0.9 per month (estimate: 45 GB × $0.000027/GB-hour × 730 h).
- A lead-facing status or rebuild tool changes the tool catalog. Under the Cache correctness gate in AGENTS.md, it is a tools-only boundary and needs E2E tests.
- The build pool is garbage-collected only when the template is updated, never inside a lane.
- A fork inherits the source's configuration at fork time. The template Sprite therefore uses the lane configuration (32 GB, durable).

### Rejected alternatives

- **Resident environment agent.** It adds LLM cost and a restart path. The trigger is mechanical, and failure diagnosis can be delegated by the lead.
- **Lead builds the template itself.** Not possible: the provider token never enters a shell, and the lead has no remote tools.
- **Per-lane cold setup.** It conflicts with section 5 (fork from template) and pays a full build per lane.
- **devcontainer in v1.** Image build and runtime on Sprites are unverified. A prebuild is an image build step, not a scheduler ([containers.dev prebuild guide](https://containers.dev/guide/prebuild)).
- **mise-only definition.** The core needs only setup, an activation env and warm, which any preset provides. The mise `nix:` backend is experimental and cache-only.
- **Fork-chained template versions.** Fly limits fork chains to 8 levels. A checkpoint of a fork allows 100 live forks instead of 10,000.

### Implementation units

- **U6a** (definition): `[cloud.template]` parsing in the project layer, auto-detection, fingerprint, `TemplateRef`. After U1.
- **U6b** (build job): steps, versioned checkpoints, last-good, logs, triggers, waiting state, budget and cap gates. After U1, U3 and U4. Uses the U2 activation-file interface. Candidate for C1 plan-review.
- **U6c** (GUI): project settings section, Cloud tab rows, log viewer, notices, consent wording, Usage row. After U5 and U6b.

### Not verified

- Full build time (20–40 min) and incremental refresh time (3–6 min) are estimates. They are not measured on a template.
- Billed size of checkpoints, and whether forks share blocks in billing.
- Whether a checkpoint can be taken from a running Sprite.
- Effect of deleting a checkpoint that a fork still references.
- aarch64 support on Sprites.
- Whether the Nix installer runs on a Sprite (systemd presence), and whether Nix skips an unreachable substituter.
- Whether `mise --flake` runs shellHook. This matters only if the mise preset later uses it.

### References

- Fly checkpoints (last 100 per Sprite; 10,000 live forks, or 100 if the source is a fork; 8 fork levels; ephemeral disks cannot be checkpointed): https://docs.fly.io/sprites/concepts/checkpoints
- Fly Sprites 2 overview (durable root disk up to 1 TB; ephemeral up to 100 GB): https://docs.fly.io/sprites/sprites-2/overview
- Fly create-checkpoint API: https://docs.fly.io/sprites/api/2026-12-01/checkpoints/create-a-checkpoint
- Fly pricing (hot $0.000683/GB-hour, cold $0.000027/GB-hour): https://fly.io/sprites/
- mise v2026.12.15 release: https://github.com/jdx/mise/releases/tag/v2026.12.15
- mise v2026.12.18 release: https://github.com/jdx/mise/releases/tag/v2026.12.18
- mise Nix backend: https://mise.jdx.dev/dev-tools/backends/nix.html
- mise lock: https://mise.jdx.dev/dev-tools/mise-lock.html
- containers.dev prebuild guide: https://containers.dev/guide/prebuild
- Repository precedent for `print-dev-env`: `.agents/skills/sandbox-build/scripts/with-dev-env.sh`.

## Addendum (2026-12-27): manifest sync replaces the git seed and remote

This addendum amends sections 3, 5, 8 and 13, the Consequences and the Alternatives of this ADR, and the template addendum above (build steps 2 and 8, freshness, consent coverage). The sentences it supersedes are listed under "Superseded text". All other text is unchanged.

### Context

- Section 3 and the template addendum assume a git repository. The seed is a git clone or bundle, and the agent reaches the environment through a git remote.
- Projects need not be git repositories. A project root may be a subdirectory of a repository.
- The user decided that the environment works on the current project directory, including uncommitted and untracked files.
- The user accepted that the environment has no git history.
- A git-based path would need a second route for git-free projects. Preview, consent and seed could then list different files. One manifest path avoids this.

### Decisions

**Seed and source**

- The environment's `project/` tree is seeded from the project directory by manifest sync. The git clone, the git bundle and the agent-facing git remote are removed.
- The source is the current project directory at seed time, including uncommitted and untracked files.
- The template is a directory snapshot labelled by its manifest digest, not by main commit T.
- The token rule of section 3 is unchanged. No provider token, GitHub token, LLM credential or signing key enters the environment.

**Sync rules**

- The walk starts at the project root. It does not follow symlinks.
- Sent: regular files (content and executable bit), and relative symlinks whose target stays inside the project. Symlinks are sent as symlinks. [Superseded by the v1 addendum (2026-12-27): no symlink is sent in v1.]
- Excluded, each with a counted reason in the preview:
  - any entry named `.git`, at any depth;
  - paths matched by the project's own `.gitignore` or `.ignore` files, and, when the project root is inside a git repository, by that repository's `.git/info/exclude` (its patterns are relative to the repository root, so for a project root inside a repository subdirectory they are applied to the project's paths as seen from the repository root). Global git excludes (`core.excludesFile`) and ignore files in parent directories above the project root do not apply. In a non-git project only the project's own ignore files apply;
  - absolute symlinks or symlinks whose target leaves the project; [Superseded by the v1 addendum (2026-12-27): every symlink is excluded, with reason `Symlink`.]
  - special files;
  - names that cannot be represented as `RelPath`;
  - empty directories.
- Note (2026-12-27): `.git/info/exclude` of the containing repository is now read, on the user's decision (question-99b55db7a4a455e2f88d7ffa9184565c-0). Local-only excludes such as `.worktrees/`, `.claude/`, `.codegraph` and `.omo/` live only there, and without this rule all worktrees and local state would be synced. The change only narrows the synced set, so it needs no wider consent scope (re-consent is only for widening rules); as usual, if the manifest differs from the granted digest before the first transfer, the preview is shown again.
- Known limitation (D-16), 2026-12-27: the manifest enumerator finds the repository by stopping at the nearest `.git` marker. If the sync root lies inside an outer repository's git directory that itself contains a nested repository (for example an outer `.git` gitfile `gitdir: meta` where `meta/` also holds a `.git/`), the outer metadata is not detected and its files (including `config`) can enter the manifest. Until https://github.com/turtton/evorch/issues/2200 is fixed (the safety check walks all ancestors; the nearest-repo search stays for exclude rules), the manifest transfer path must not be wired. [Superseded by the resolution below (PR #2204, PR #2206): the D-16 limitation is resolved, and the gates #2200 and #2203 named above are satisfied.]
- Resolved (D-16), 2026-12-27, PR #2204 (#2200): the safety check judges every ancestor `.git` up to `/`, across filesystem boundaries, with the same rules. The exclude rules still come from the nearest repository within the same filesystem. Reopened ancestors are compared with the held identity chain, and the whole root-to-`/` chain is revalidated once before the walk; a mismatch refuses enumeration. A malformed, linked or special `.git` above the nearest repository refuses enumeration and names that path, so, for example, a symlinked `$HOME/.git` refuses projects under `$HOME`. Out of guarantee: git directories not referenced from the root's ancestors (bare repositories, `--separate-git-dir` targets elsewhere, `GIT_DIR`); replace-and-restore (ABA) or changes after the revalidation. With PR #2204 and PR #2206 (#2203) merged, the gates named in the superseded text above are satisfied. This note does not wire the manifest transfer path; wiring it is a separate change.
- The sync is refused when the file count, the total size or the per-file size exceeds its limit. It never truncates silently. Limit values are set by measurement (Not verified).

**Sync rules v1 — case handling (2026-12-27, PR #2206, #2203).** Case sensitivity is decided once per enumeration, from the root directory's filesystem: on macOS by `fpathconf(_PC_CASE_SENSITIVE)`, and on Linux ext2/3/4 and f2fs by the directory's casefold flag. It is never taken from git config. Case-sensitive: the rules are unchanged. Case-insensitive: all ignore and exclude patterns, including `!` re-includes and the root-exclusion check, match ASCII case-insensitively. Undetermined (other filesystems such as XFS, tmpfs, btrfs, overlayfs and NFS, or a failed query): each interpretation is evaluated fully, and a path is sent only if both allow it. Known side effects: on undetermined volumes that are in fact case-sensitive, extra paths are excluded, and the root is refused (`RootExcludedByRepo`) when an exclude matches it only case-insensitively; `!` re-includes take effect only when both interpretations re-include; ignore files inside directories excluded only by the case-insensitive interpretation are not read, so an enumeration that previously failed on such a file can now succeed. Not covered: trees that mix case sensitivity below the root, non-ASCII case folding, and Unicode normalization (NFC/NFD) differences. `SYNC_RULES_VERSION` and `RECONSENT_FLOOR` stay 1; this is the v1 definition.

**One manifest**

- One enumeration function produces the manifest: path, kind, mode, size and sha256 for each entry. Preview, consent grant, lane seed and template build all use this function and no other.
- The manifest digest identifies the snapshot.
- Transfer opens only the paths in the manifest and verifies each sha256. It fails the whole seed on a mismatch. It does not walk the tree again.
- The environment is not usable until the seed completes.

**Consent (U3c)**

- Consent is given once per project. Its scope is the project root and the sync rules.
- The first consent shows the full file list, paged, with excluded counts and reasons. The grant carries the manifest digest.
- The first transfer uses the consented manifest. If the tree changed since the grant, nothing is sent and the preview is shown again.
- Later transfers record digest, file count and total size. They need no new consent.
- Consent is needed again only when the sync rules widen.
- The contents of a trusted project are the user's responsibility. evorch still places no secret from the list above in the environment.
- Consent is requested in the waiting state of the first cloud `lane_open` (or of the first template build).

**Pull (v1)**

- Pull returns changes from the environment to a local directory.
- Pull enumerates the environment's `project/` with the same rules and compares the result with the seed manifest. It reports adds, changes and deletes.
- The caller specifies the local target directory (a human or the local lead via the CLI in v1; the agent later via the tool). The project root is never the implicit target, because several lanes may share it.
- A local file is applied when its hash equals the seed hash, or when it already equals the environment copy. Any other case is a conflict. Conflicts are reported, not overwritten. Merging is the agent's job.
- A file new in the environment and absent from both the seed and destination is written. A destination file already equal to the environment copy is a no-op.
- The core validates every incoming path as untrusted. The path must be relative, contain no `..`, contain no `.git` component, and must not be written through a symlink. The `.git` rule is mandatory: a written `.git/hooks` or `.git/config` could run outside the sandbox.
- Git projects: the agent pulls into a local worktree and commits, signs and pushes there. Commits are made and signed locally, as section 3 says.
- The agent may run `git init` inside the environment, create patches there, receive them through pull and apply them locally. No new mechanism is needed.
- Staging (lead decision, 2026-12-27): v1 pull is a core API and a CLI, run by a human or the local lead. The tool catalog does not change in v1.
- The agent-invoked pull tool is added in the later enable PR, together with the `cloud` argument of `lane_open`. The catalog changes once, in that PR. That PR carries the tools-only cache boundary and its E2E tests, as the cache gate requires.

**Template (amends the template addendum)**

- Build step 2 sends the snapshot of the project directory through the seed path. It no longer sends main commit T.
- Build step 8 labels the checkpoint with the manifest digest, the fingerprint and the schema version.
- The commit-count freshness trigger is removed. A freshness measure without git is defined in U6. Until U6 defines one, no freshness refresh starts.
- Consent covers the project root and the sync rules, not a commit. Refreshes under the same rules need no new consent.

**Git history**

- The environment has no git history. `git log` and `git blame` are unavailable.
- `git_diff` fails in a project without a repository.

### Superseded text

Quoted exactly from this ADR and the template addendum. Where only part of a sentence is superseded, the stated remainder is kept.

- Section 3:
  - "There is no import or export feature." Superseded. See Rejected alternatives.
  - "The agent uses git itself. It fetches from the environment through a git remote that evorch configures for the lane. The core relays the transport over the lane's exec stream, so the shell and its git helpers never see the provider token." Superseded in full. The rule that no provider token reaches the environment is kept (Decisions, Seed and source).
  - Kept: "Commits are made and signed locally, and pushes and PRs go out from the local checkout." and "No secret enters the environment: no GitHub token, no LLM credential, no signing key and no provider token."
- Section 5:
  - "The template holds the toolchain, the clone and a built `target/`." Only "the clone" is superseded; read it as "the snapshot of the project directory".
  - "Fetch it into the local repository first (section 3)." Superseded; read it as "Pull it back first (pull, above)."
- Section 8:
  - "Consent: before the first cloud lane of a project, the core shows what will be sent, namely the lane's base commit and that commit's tracked files. The user consents once per project." Superseded in full. See Consent (U3c).
- Section 13:
  - "U3: lane binding, lifecycle, the environment ledger, the concurrency cap, restart recovery, the git remote and consent." Only "the git remote and consent" is superseded; read it as "the manifest seed and consent (U3c)". The pull unit is listed below.
- Consequences:
  - "Unfetched work is lost when the environment is destroyed (section 5)." The loss stays true. "Unfetched" is superseded; read it as "Work not pulled back is lost when the environment is destroyed (section 5)."
- Alternatives considered:
  - "A dedicated git import feature: rejected. The agent uses git itself (section 3)." Superseded. The rejection is reversed (Rejected alternatives).
- Template addendum:
  - Build step 2: "Send the main commit T through the lane git path (section 3)." Superseded.
  - Build step 8: "Checkpoint, labelled with the commit, fingerprint and schema version." Only "the commit" is superseded; read it as "the manifest digest".
  - Freshness: "At `lane_open`, if the last successful template is 50 or more commits, or 7 days or more, behind main, the core starts a background incremental refresh." Superseded in full.
  - Consent coverage: "Consent (section 8) covers the main commit sent for the template." Superseded; read it as "covers the project root and the sync rules". "Later refreshes need no further confirmation." is kept, under the re-consent rule above.

### Consequences

- A project need not be a git repository. Its root may be a subdirectory of a repository.
- Git-only tools fail in a project without a repository. `git_diff` fails, and `git log` and `git blame` are unavailable.
- The agent may `git init` in the environment. The resulting history exists only there and reaches the local repository as patches through pull.
- The seed includes uncommitted and untracked files and excludes `.git`. Its size is not yet measured.
- A file the agent needs but ignore rules exclude (for example a local `.env`) is absent in the environment. The preview lists it as excluded, so the user sees this at consent.
- Pull conflicts become the agent's task. The core reports them and never overwrites.
- Cache: the tool catalog is unchanged in v1. It changes once, in the enable PR, with the tools-only boundary and E2E tests.
- The earlier Cache consequence's catalog/order invariant applies to ordinary turns. The enable PR's catalog update is the build-update tools-only boundary in AGENTS.md; E2E tests verify unchanged history and affinity, the catalog transition, and prefix reuse on the following turn.
- Template freshness is not measured until U6. A stale template may stay in use longer.
- Consent shows a file list instead of a commit. The list is paged and may be long.

### Rejected alternatives

- **Git import feature: reversed.** The earlier rejection (section 3, Alternatives considered) rested on the premise that the agent uses git through a remote. That premise no longer holds. The git remote is dropped, projects need not be git repositories, and a manifest pull serves both git and non-git projects. The reversal does not revive the per-command sync rejected in Context of section 1.
- **Send `.git` and its history.** Rejected. History contains deleted files outside the manifest, and `.git/config` may hold a token in a remote URL (section 3).
- **Keep a git path for git projects (clone or bundle, plus fetch).** Rejected. It keeps two routes and two consent texts, and it reintroduces the `.git` problems above.
- **Send everything, with no ignore rules.** Rejected. Build output such as `target/` and `node_modules` would be sent, reach the limits and make the consent list unreadable.
- **Pull into the project root by default.** Rejected. Several lanes may share the root.
- **Overwrite on conflict.** Rejected. The agent resolves conflicts.
- **Agent-invoked pull tool in v1.** Deferred to the enable PR, so that the catalog changes once, together with the `cloud` argument and its cache handling.

### Implementation units

- **U3c (consent and seed; replaces the git seed and consent of U3):** the enumeration function, the sync rules, the limits, the paged preview with reasons, the grant with the manifest digest, transfer with sha256 verification, and the seed state that gates use of the environment. Candidate transport, to confirm at plan-review: one manifest-ordered archive, written by the single-file upload and extracted in the environment.
- **Pull unit (named U3g here; the lead assigns the number):** v1 core API and CLI. It enumerates the environment with the same rules, compares with the seed manifest, applies the conflict rules, validates incoming paths as untrusted, and writes only to the caller-specified local directory. No catalog change.
- **Enable PR (later; not a unit here):** the `cloud` argument of `lane_open`, the agent-invoked pull tool, the tools-only cache boundary and its E2E tests.
- **U6 (template):** the freshness measure without git, and build steps 2 and 8 as amended above.

### Not verified

- Project sizes: file count and total size, with and without ignore rules. The limit values depend on this.
- Whether the environment has `tar`. The upload path already relies on `sh`, `mktemp`, `sha256sum` and GNU `mv`.
- Whether the sync keeps mtimes. The template's warm build uses an mtime fallback (`docs/dev/development.md:30`). If mtimes are lost, that fallback may rebuild more.
- Whether worktrees under the project root are ignored. If they are not, every worktree is sent.
- Whether matching the project's `.gitignore` and `.ignore` files plus the containing repository's `.git/info/exclude` gives the same set in git and non-git projects.
- The cost of paged preview for very large lists.
- Consent behaviour when the tree changes between the grant and the first transfer.

### References

- `crates/cloud/src/exec.rs:11` (`RelPath`).
- `Cargo.toml:41` (`ignore = "0.4"`, a workspace dependency).
- `docs/dev/development.md:30` (mtime fallback of the warm build).
- AGENTS.md, "Cache correctness gate" (tools-only boundaries and E2E tests).

## Addendum (2026-12-27): v1 sync sends no symlinks, no Windows fallback

This addendum amends the Sync rules of the 2026-12-27 manifest addendum above. The sentences it supersedes are listed under "Superseded text". All other text is unchanged.

### Context

- The user made two decisions for the v1 manifest sync (question-be82573ffa2038338635ae79bc2fb98a-0 and question-be82573ffa2038338635ae79bc2fb98a-1).
- The Sync rules of the 2026-12-27 addendum send in-project relative symlinks. The first decision below replaces that rule.

### Decisions

**Symlinks**

- v1 manifest sync sends no symbolic links. Every symlink is excluded, whatever its target. Each one is shown in the preview only as a counted exclusion with reason `Symlink`.
- Symlinks are never followed or read. Their targets are not resolved.
- Sending symlinks in a later version widens the sync rules. A version that does so needs re-consent under Consent (U3c).

**Platforms without rustix fs (Windows)**

- On a platform without rustix fs support, enumeration returns an explicit unsupported-platform error.
- There is no weaker path-based fallback.

### Superseded text

Quoted exactly from the 2026-12-27 manifest addendum (Sync rules). Where only part of a sentence is superseded, the stated remainder is kept.

- "Sent: regular files (content and executable bit), and relative symlinks whose target stays inside the project. Symlinks are sent as symlinks." Superseded in part. The remainder "Sent: regular files (content and executable bit)." is kept.
- "absolute symlinks or symlinks whose target leaves the project;" Superseded. Read it as: every symlink, whatever its target, is excluded with reason `Symlink`.
