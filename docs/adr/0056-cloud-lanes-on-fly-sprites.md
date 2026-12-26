# ADR 0056: Run cloud lanes in a Fly.io Sprites environment

## Status

**Accepted** (2026-12-26). It adds a cloud execution target for lanes ([ADR 0044](0044-lane-threads.md)). Local lanes, the bubblewrap sandbox rules of [ADR 0021](0021-bwrap-linux-sandbox.md) and the one-core-per-configuration-directory model of [ADR 0045](0045-single-core-and-client-protocol.md) are unchanged. Option B of the design memo is deferred (section 12). It depends on [ADR 0050](0050-core-federation-for-cluster-lanes.md), which is still Proposed.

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
- The agent uses git itself. It fetches from the environment through a git remote that evorch configures for the lane. The transport is a core-spawned provider process, so the shell never sees the provider token.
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

- The provider token is a dedicated token in the core's CredentialStore. It is passed only to core-spawned provider processes and is never placed in the environment.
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
  - Not started: no record exists.
- A call of unknown outcome is never re-sent automatically. The agent sees the state and decides what to do.
- Existing local lanes are unaffected. An unreadable cloud binding stops only that lane. It is shown to the lead and the user, and the lane never falls back to local execution.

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
