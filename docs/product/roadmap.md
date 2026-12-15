# MVP Roadmap (v0.1 – v0.9)

[architecture](../dev/architecture.md) / [product overview](overview.md)

Do not build every feature from the start. Extend in stages.

**Status (as of the 2026-09-18 queue-state)**: This roadmap covers v0.1 through v0.9. All waves (v0.1 – v0.9) have their 68/68 units completed.

## v0.1 — A minimal working configuration

```text
Rust / Tokio / SQLite / egui + egui_dock prototype (ADR 0007)

Native Agent Runtime

Provider: OpenAI / Anthropic / OpenAI-compatible

Agents: Orchestrator / Explorer / Worker / Reviewer

Tools: read / edit / grep / shell / git diff

Security (ADR 0008 v0.1):
  sandbox + approval separated into two layers
  credential isolation (keychain preferred / 0600 fallback)
  network egress denied by default
  control marker escaping

Features:
  independent agent contexts
  background agent
  provider profile
  simple fallback
  event stream
  session persistence
  basic GUI panes
```

**Success criteria**: the Orchestrator receives a request, starts Explorer/Worker/Reviewer in the background, the event stream can be observed, multiple panes are displayed in the GUI, and the session is persisted in SQLite.

**v0.1.1 progress (2026-08-30, PR #30)**: The product GUI (`evorch-gui`) is wired to the real AgentRuntime. `EmptyAgentSource` has been removed, and the runtime and EventPump share the same `Arc<EventBus>`. `--demo` is a deterministic scripted session that needs no external AI provider. The tasks pane shows name/role/status/model live, and the Pending→Running→Done transitions can be confirmed (the procedure is bundled with `evorch-gui --help`). The remaining v0.1 GUI gaps are automated verification of the text layout of the contents (which assumes the headless screenshot infrastructure) and the routing implementation when real providers are wired.

## v0.2 — Implementation loop brought in-house and GUI restructuring

Fixed by the grill `grill-v02-loop-foundation` (2026-09-02, 11/11 accepted). While including the messaging / workspace plan of `subagent-internalization` (2026-08-30), all layers needed to complete the loop are fixed in v0.2.

```text
Loop foundation (9 packets):
  v02-agent-messaging          reply / completion channel, transcript persistence, steering / wake
  v02-workspace-isolation      runtime-owned worktree (evorch/task/<run-id>), git writable inside the sandbox, project allowed directories integrated
  v02-prompt-assembly          category→logical model config wiring, per-model base optimization, two-layer preset / override,
                               Orchestrator intent gate, distinction between provider/model fallback (omo bug not reproduced)
  v02-skill-loader             conforms to the agentskills spec (SKILL.md + bundled resources), lazy loading
  v02-project-rules            AGENTS.md nesting with closest wins, scoped rules, synthetic injection after tool execution
  v02-context-compaction       75% automatic + manual, DCP-style agent tool (threshold adjusted for the cache)
  v02-provider-codex-subscription  codex subscription via ChatGPT Plus/Pro (brought forward from v0.3)
  v02-gui-workbench-restructure    t3code-based layout (left: project/thread, right: tabbed surfaces),
                               Agents list + drill-down + simultaneous live display of multiple panes, minimal diff tab
  v02-orchestrator-loop        fixed goal, finish gate (composite gate + Reviewer approval), idle-driven continuation,
                               review round trips, stall detection, human merge approval only

Existing v0.2 seeds (confirmed in grill web-tools-v02):
  NetworkGuard / web_search / web_fetch / OTel metrics exporter / OTel span exporter
```

**v0.2 progress (2026-09-03, issue #55)**: Slice ① of the OTel metrics exporter (the mapping layer + OTLP metrics exporter) has landed. It adds the `event_bus::otel` module to `crates/event-bus`. The mapping layer is always compiled; the SDK connection is the opt-in feature `otel-exporter`, off by default. It implements the mapping to the `gen_ai.*` standard attributes and the `evorch.*` extensions, a cardinality guard with a whitelist of 8 attribute keys, golden fixture verification, and a minimal E2E with a double reader of InMemory and real OTLP HTTP (details in the final version of ADR 0023). `CacheStats` (the hit/miss family) remains deferred to v0.3 or later. The only remaining v0.2 gap is slice ② (the span exporter), which later landed in issue #57 (the next item).

**v0.2 progress (2026-09-03, issue #57)**: Slice ② of the OTel span exporter (the extension of the mapping layer to spans + OTLP span exporter) has landed. A stateful span mapper (feature-independent, does not reference opentelemetry) is added to `event_bus::otel::span` in `crates/event-bus`. It builds a five-level span tree from internal events: session / run / agent (`invoke_agent`) / request (`chat`) / tool (`execute_tool`) (pinned to GenAI spans v1.37.0). For run correlation, a `run_id` field is added as an additive schema change to `LifecycleEvent::AgentRunStarted` and to the provider / tool events (schema_version=1 is kept), and it is threaded through the boundary contexts of the runtime, providers and tools (AgentInvocationContext / ObservationContext / ToolExecutionContext). ObservationContext is not carried on the wire. Span attributes are disciplined by a closed set of 18 sorted whitelisted keys, a per-key closed-domain check and a raw-content denylist. ID attributes are limited to the span layer, and a guard ensures they do not overlap with the metrics whitelist. Run sampling (deterministic FNV-1a, ratio default 1.0, inherited by children) and the ADR 0012 hard limits (per-run in-flight 128 / global 4096 / window 10_000 and 60s / 32 attributes, 16KiB, value 1KiB / 30-minute lifetime eviction / tombstone 4096) are implemented at a single admission point. Events that cannot be mapped are recorded as 10 kinds of typed drops. For the SDK connection layer, the feature `otel-exporter` provides `OtelSpanEmitter` and the OTLP / InMemory tracer provider construction functions (manual normalization for `/v1/traces`, `SimpleSpanProcessor` + `Sampler::AlwaysOn`, no new dependencies). Verification consists of 10 hand-written golden fixtures, 5 added cardinality guard spans, a double-reader span E2E with InMemory and loopback OTLP HTTP (with an assertion that POST `/v1/traces` is reachable), and a runtime integration (run_id correlation over a real provider wire). It satisfies AC1-7 of the issue (delegation parent/child mapped to span parent/child / semconv pin stated / IDs kept on spans and absent from metrics / no raw content / sampling and hard limits in effect / golden fixtures and CI cardinality guard extended / one minimal OTLP E2E). Subscription wiring (the resident wiring EventBus → mapper → emitter) belongs to the config enablement path of ADR 0014, so it is deferred to a later slice. With this, the OTel export surface of the v0.2 seeds (metrics and spans) is complete.

**Success criteria**: Starting from the GUI, the evorch orchestrator completes the whole flow, from submitting a goal and contract, through starting a worker, implementation, PR creation and review round trips, to human merge approval. It does this independently of OpenCode / omo / herdr, and GitHub integration goes through the shell tool. It can also consume the latter 1–2 of the queued v0.2 units with evorch's own loop (reproducible headless).

**Deferred to v0.3 or later**: adding the Librarian / Oracle roles, the role extension surface of the Role / Category separation, Tree-sitter / LSP, generalizing ContentOrigin beyond the web tools, provider affinity, the standalone cache metrics item (partly covered by compaction and OTel; slice ① of v0.2 already outputs the `gen_ai.token.type` extension values for cache_read/cache_write, and the hit/miss aggregation of `CacheStats` remains here), the github-copilot / anthropic-subscription providers (the v0.3 plan is kept), and the complete diff / file tree. The introduction of Planner / Multimodal is formalized in v0.6 (see "Extension waves from v0.6 on" below).

## v0.3 — Provider extensions and advanced cache

```text
openai-codex subscription provider (via ChatGPT Plus/Pro)
github-copilot provider (device code OAuth; billed in AI Credits)
anthropic-subscription provider (via Claude Pro/Max)
cache-aware wait
agent-triggered compaction
OpenAI official compaction
```

**Success criteria**: subscription-type providers can be used as profiles, cache-aware wait keeps the cache TTL alive during a long command, and compaction driven by the agent's judgment works.

## v0.4 — Memory and advanced routing

```text
Memory
Task boundary
multi-task sessions
advanced routing
provider health / cooldown
```

**Success criteria**: memory is reflected across task boundaries, and routing and cooldown based on provider health work.

## v0.5 — Self-improvement

```text
Diagnostics
automatic Issue creation
self-improvement agent
semantic UI introspection
test harness instance
```

**Success criteria**: runtime faults flow into the DiagnosticBus, harness bugs are automatically turned into issues, and agents can inspect and improve the UI through the semantic UI API.

## Extension waves from v0.6 on (confirmed by competitive research)

Placement of the adopted items that were not yet covered by an existing intent, based on the external harness survey of 2026-09-10 (opencode / oh-my-openagent / oh-my-pi / t3code / orca) and verification against the implementation. Detailed design and acceptance criteria are consolidated in the relevant ADRs, feature overviews and packets.

### Bundle A: Core GUI UX (v0.6)
- Visualization and operation of git snapshots for undo/redo (rolling back the working state; non-destructive)
- Image attachment UI (paste or drag into the composer, thumbnail preview, send). `v05-image-attachment-ui` is merged into this
- Session tree / fork UI (visualize and switch the parent-child relations and branches of multiple threads; built on the existing transcript registry and event sourcing foundation)
- User-facing keymap / theme settings (config reloadable at runtime, conforming to ADR 0014)
- Minimal mechanism for extending slash commands (allows external commands to be added to the registry; extends the existing `composer` structure)

### Bundle B: Extension foundation (v0.6)
- MCP client registry + permission scope (registers tools of external MCP servers as runtime tools; the trust boundary conforms to ADR 0008)
- LSP diagnostics feedback (connects compiler diagnostics to the tool outcome and DiagnosticBus, and returns them to the agent in an actionable form)
- Additional role capabilities: Planner / Librarian / Oracle / Multimodal Looker (added to the capability matrix of ADR 0002; for specialist decomposition during Coordinated execution, not as a direct replacement of the worker)
- Visualization of the compaction UX (shows the cache transition, compaction reason and after-token count in Diagnostics and the transcript)
- Model capability normalization (normalizes provider-side differences into canonical model capabilities, which routing and prompt assembly refer to)
- Diagnostics v0.5 skeleton (the DiagnosticBus event contract and a minimal collector; automatic issue creation follows later)

### Bundle C': Thread process ownership / multi-GUI coordination (v0.6)
- New ADR 0024: a process-owner / claim model for a single host. When several GUIs are launched, it manages the owner of each thread by lease + generation, and provides attach, handoff and shutdown warnings. Distributed consensus such as Raft is not adopted.

### Bundle D: Memory / task boundary / persistent task system (v0.7)
- Memory backend: a SQLite append-only event ledger + projection (decision / constraint / lesson / failure_pattern). The LLM only proposes; promotion goes through a deterministic gate
- Post-run interview: after a run ends, a quick model interviews the worker / reviewer and saves candidate lessons linked to their evidence
- Persistent task system: a durable task queue with `blocks` / `blockedBy`, resolving the dependencies of long-running work that spans the same workspace
- Self-improvement loop: five stages of observation only → fixed arena → role matrix → prompt optimizer → online feedback. Phases 1–3 are implemented first
- Related ADR 0024: a registry and handoff based on lease/generation

### Bundle E2: team mode (opt-in, v0.7)

> **Retired (PR #1346)**: The following is a record from the time of introduction. Lanes and `delegate` are used now.

- Implemented as `ExecutionShape::Coordinated(DynamicTeam)`: a root coordinator with up to 3 workers, capability roles, atomic task claim / lease / heartbeat, an append-only finding log, artifact ownership, failure recovery, and visualization. A fixed pipeline, an always-on verifier, full-text broadcast and automatic merge are not adopted
- It is effective only when a delegation value is stated explicitly. It is not a substitute for direct execution

### Bundle E4: Role / model fitness evaluation + arena mode (v0.7)
- Evaluation by role (Orchestrator / Explorer / Worker / Reviewer / QA / tool use)
- Arena by configuration (compares models, prompts, routing and topology under the same task, budget and timeout)
- Automatic prompt optimization driven by evaluation (hard gate → Pareto → pairwise; train/validation/holdout/redteam split, failure attribution, promotion gate)
- Related: evaluation traces are saved to the memory of Bundle D

### Bundle Browser: Embedded browser (opt-in, v0.7)
- Default: an external Playwright/Chromium process plus CDP screencast, streamed as JPEG frames to the egui Browser pane
- Future: `cef-rs` OSR / `browser-relay` added behind feature flags
- Update of 2026-10-18 ([ADR 0034](../adr/0034-browser-engine-split.md)): an agent's browsing uses an external Chromium + CDP, while previewing and operating the HTML it `present`s uses CEF OSR. The tools for agents form a common layer built on the AX snapshot and refs
- Progress of 2026-10-19 (ADR 0034 A stage 1): Added the `agent` module of `crates/browser` (`CdpTarget` / `PageAgent` / `AgentBrowser`) and 8 kinds of `browser_*` tools. They are registered only when Chromium is detected, and exposed to WebResearcher and the root Worker of a conversation. All communication goes through evorch's loopback proxy (DNS pinning, TLS only), and together with CDP Fetch it passes through the same guard as `web_fetch`. The GUI observation pane is stage 2
- Progress of 2026-10-19 (ADR 0034 A stage 2): Added a read-only **Agent browser** window to the GUI. Through `AgentBrowser::pages` (subscribing to page opening and closing) and `AgentBrowser::screencast`, only the page of the selected run is screencast, and `PageAgent::activity` (recent operations and blocked requests) is overlaid. Each run's executor also shares the parent's agent browser. Also fixed a bug in which the GUI Browser pane's startup switch became `----` and was ignored
- Progress of 2026-10-19 (ADR 0034 A stage 3-1): Added `[tools.browser]` (`enabled` / `executable` / `max_pages` / `coordinate_actions`) to the user settings. As with `comment_checker`, it is read only from the defaults and the user/global files, and cannot be changed from the project, env or CLI. The coordinate-click tool `browser_click_at` is registered only when `coordinate_actions = true`. Headless mode and each run's executor also follow the settings
- Progress of 2026-10-19 (ADR 0034 A stage 3-2): Added `browser_navigate_back` / `browser_navigate_forward` / `browser_hover` / `browser_select_option` / `browser_handle_dialog`. A JS dialog is not held: alerts are closed; confirm and prompt are accepted only when the agent has answered them with `browser_handle_dialog` just before, and are otherwise dismissed by default. Also fixed a bug in which a click did not return after a transition within the same document (a `#` link), by waiting while counting the start and end of loads in the main frame
- Progress of 2026-10-19 (ADR 0034 A stage 3-3): Added `browser_upload_file` (`DOM.setFileInputFiles`). Only files that the run's sandbox can read can be passed. The same boundary check as `read` is applied after symlink resolution. There is no `unsandboxed` escape route, and executors without a boundary reject the request. Each upload passes the destination origin and URL and the file (workspace-relative path and size) through review by a lightweight model, and is not passed without approval. Files over 32 MiB, and files the secret guard judges to be credentials, are also rejected
- Progress of 2026-10-19 (ADR 0034 A stage 3-4): Supports multiple tabs. `--block-new-web-contents` was dropped. A second CDP connection to the browser uses `Target.setAutoAttach` (`waitForDebuggerOnStart` / `flatten`) to catch new tabs while they are paused, and resumes them after Fetch is enabled. A popup therefore passes through the same guard and proxy from its first request. A popup becomes a tab of the run that opened the page (`t1`, `t2`, ...), and `browser_tabs` / `browser_switch_tab` / `browser_close_tab` are added. The result of the operation that opened it is reported with "Tabs:". Added `max_tabs` (per run, default 4) to the user settings. The per-run limit is `min(max_tabs, max_pages)`, and `max_pages` is the number of tabs across all runs; when it is exceeded, the oldest other run is closed together with its tabs. The Agent browser window follows the active tab of the selected run. Also fixed a race in which chromiumoxide's own target initialization (viewport and touch emulation) ran asynchronously and dropped clicks, by removing viewport emulation. A setting that ignored certificate errors was also corrected. Load waiting now uses the main frame's loaderId
- Progress of 2026-10-19 (ADR 0034 A stage 3-5): Added `browser_wait_for`. It waits for text to appear or disappear, for a ref to appear or disappear, for zero in-flight requests, or for a URL to partially match or change, and returns the outline once the condition is met. The condition is re-checked on each page event (DOM changes reported by a MutationObserver in an isolated world through a binding, the start and end of requests in the Network domain, and load and navigation in the main frame). The upper limit is 1000 page events. For an unresponsive page that sends no events, a time limit of 30 seconds applies, the same as the CDP request timeout. When it gives up, it returns an error result with the outline
- Progress of 2026-10-19 (ADR 0034 A stage 3-6): Added `ref` (the starting point of a subtree) and `depth` (the depth) to `browser_snapshot`. A cut-off hierarchy is summarized in a single line, "… N more lines deeper". For the results of operations other than navigation and tab switching, the default is the difference from the outline read last time (additions, removals and changes, together with the parent lines that contain them). When the difference is half or more of the outline, the whole outline is returned. Lines are matched by DOM node, and a ref (the backend DOM node id) stays the same as long as the element exists. Refs of all elements now on the page can be used for operations, whether in a subtree or in a difference
- Update of 2026-10-23 (ADR 0034): After consultation with the user, the manual **Browser** window (URL Navigate, CSS selector Click, and diagnostics such as `browser.action`) was removed. Operating HTML is now handled by the CEF preview, and agent browsing is handled by the Agent browser, so the manual window no longer had a use. The `BrowserSession` and diagnostics implementation in `crates/browser`, and its real Chromium tests, were also removed (the diagnostic code remains because it is stored as events). The **Agent browser** moved from a floating window to the **Browser** tab of the dock (the subagent area), which appears only in the conversation of the run that opened a page. The most recent run that used a browser tool is followed, and it can be reopened with **View** on the `browser_*` tool card. A closed page keeps its last frame
- Visualization of headless execution: action log + before/after screenshots + DOM diff. Focus is taken only on explicit operation

### Bundles rejected (not adopted)
- The resident server / OpenAPI SDK / CLI extension parts of Bundle C (evorch is GUI-first; an external SDK is out of scope)
- E1: a fixed leader/member team (conflicts with ADR 0001 no-fixed-workflow)
- E3: the complete computer-use (broad desktop control that automates GUI operation; out of scope)

## Open questions

- The v0.1 GUI uses egui + egui_dock with the basic panes (agent / terminal / tasks) (fixed by ADR 0007). A Floem evaluation prototype is not required; it is an optional parallel investigation
- ~~Are the providers prepared for v0.1 fixed as the three kinds OpenAI / Anthropic / OpenAI-compatible?~~ → Fixed on 2026-08-29 (codified as three `ProviderClient` implementations in PR #13; ADR 0020)
- ~~The version in which the Planner / Multimodal roles are introduced~~ → Fixed on 2026-09-10. Planner / Librarian / Oracle / Multimodal Looker are added in Bundle B of v0.6
- Release criteria for each version (tag / branch strategy)

(v0.2 addendum, PR #74) The orchestrator loop (a durable loop that continues from goal → PR → review → merge approval) has been brought in-house under `crates/runtime/src/orchestration/`. Self-dogfooding (evidence of an actual loop consuming one queued unit) remains as an obligation at closeout.
