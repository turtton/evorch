# evorch documents

evorch is an AI-native agent harness and workbench written in Rust. This index lists the
documents in this directory.

## Product

- [Mission](product/mission.md): mission, vision, principles and glossary
- [Product overview](product/overview.md): what evorch is, target users, agent design, non-goals
- [Roadmap](product/roadmap.md): the v0.1 – v0.9 roadmap and its success criteria

## Using evorch

- [Configuration reference and evorch-core](config/evorch-core.md) (JSON Schema:
  [evorch-config-v3.schema.json](config/evorch-config-v3.schema.json))
- [Providers](providers.md) and the [model routing guide](model-routing-guide.md)
- [Conversation artifacts](conversation-artifacts.md),
  [conversation plans and goals](conversation-procedures.md) and
  [image generation](image-generation.md)
- [apply_patch](apply-patch.md) and the [post-edit comment checker](comment-checker.md)
- [Embedded browser](browser.md) and [external MCP servers](mcp.md)
- [Conversation index and reindexing](thread-index.md) and
  [storage maintenance](storage-maintenance.md)
- [Discord intake](discord.md) and [federation with a cluster core](federation.md)
- [CLI tools that stay outside the core](cli-offline-tools.md) and
  [updating evorch from the GUI](update.md)

## Decisions

Architecture decision records are in [adr/](adr/). They keep their original numbers; numbers
that are missing belong to removed ADRs.

- [0001](adr/0001-no-fixed-workflow.md) No fixed workflow
- [0002](adr/0002-role-capability-boundaries.md) Roles are capability boundaries enforced by permissions, not prompt discipline
- [0003](adr/0003-cache-first-context-engine.md) Cache-first context engine
- [0004](adr/0004-provider-routing-separation.md) Separate provider type, provider profile, logical model, and API protocol
- [0005](adr/0005-headless-kernel-and-gui-separation.md) Headless agent kernel and GUI separation
- [0006](adr/0006-self-improvement-and-diagnostics.md) Diagnostics and self-improvement of the harness itself
- [0007](adr/0007-gui-framework-egui-first.md) GUI framework: egui + egui_dock first, Floem limited to prototypes
- [0008](adr/0008-threat-model-phased-adoption.md) Threat model — phased adoption of countermeasures
- [0009](adr/0009-platform-linux-first-gui-only.md) v0.1 platform: Linux first; client form
- [0010](adr/0010-extension-architecture-v2-style.md) Extension architecture: small typed core, default plugins, domain transforms
- [0011](adr/0011-release-and-diagnostics-ops.md) Release form and operating policy for turning diagnostics into issues
- [0012](adr/0012-metrics-architecture.md) Metrics architecture: OTel API, bounded in-memory buffer, downsampled SQLite, optional OTLP export
- [0013](adr/0013-model-catalog.md) Model catalog: hybrid of four sources
- [0014](adr/0014-config-architecture.md) Configuration architecture: TOML, multiple sources, versioned schema
- [0015](adr/0015-verification-two-layer.md) Verification operations — two layers: CI mock contract tests and periodic live API verification
- [0017](adr/0017-event-bus-transport.md) Event bus transport fixed to in-process tokio broadcast
- [0019](adr/0019-runtime-reload-semantics.md) Runtime reload semantics
- [0020](adr/0020-canonical-message-normalization.md) Canonical message normalization and conversion for OpenAI, Anthropic, and OpenAI-compatible
- [0021](adr/0021-bwrap-linux-sandbox.md) Adopt bubblewrap (bwrap) as the first Linux v0.1 sandbox implementation
- [0022](adr/0022-parent-child-tree-addressing-and-nested-delegation.md) Parent-child tree addressing and opening can_delegate to other roles
- [0023](adr/0023-otel-attribute-conventions.md) OTel attribute conventions: partial gen-ai semantic conventions, evorch.* extensions, mapping layer
- [0025](adr/0025-agent-experience-evaluation.md) Feature direction based on experience evaluation of the agent environment (2026-09-12)
- [0026](adr/0026-durable-execution-substrate.md) Durable execution substrate for interruptible, resumable, verifiable long-running agent work
- [0027](adr/0027-restore-contract.md) Restore contract and separation of execution state
- [0028](adr/0028-thread-goals-and-completion-checks.md) General thread goals and completion checks
- [0029](adr/0029-conversation-artifacts.md) Presenting artifacts in a conversation (images and HTML mockups)
- [0030](adr/0030-role-model-chains.md) Per-role model chains and a pool of routes for the same model
- [0031](adr/0031-remove-isolated-workspaces.md) Remove isolated workspaces and workspace snapshots
- [0032](adr/0032-project-allowed-directories.md) Deliver project allowed directories to the runtime and to agents
- [0033](adr/0033-file-tool-path-boundary.md) Give direct file tools the same boundary and escalation path as shell
- [0034](adr/0034-browser-engine-split.md) Split the browser foundation by purpose: CEF OSR for HTML preview, external Chromium over CDP for agent browsing
- [0035](adr/0035-advisor-consultation-boundary.md) Rename Oracle to Advisor, a consultation-only role
- [0036](adr/0036-thread-replay-evaluation.md) Evaluate agent configurations by replaying threads and LLM grading
- [0038](adr/0038-image-generation.md) Image generation tool and image generation model kind
- [0039](adr/0039-js-code-mode-tool.md) A JS execution environment that can call tools (code mode)
- [0040](adr/0040-advisor-stuck-point-triggers.md) Define when Advisor is consulted when stuck
- [0041](adr/0041-thread-context-reference.md) Refer to conversations in other threads (thread_search / thread_grep / thread_read)
- [0042](adr/0042-event-driven-waits.md) Make shell poll and Orchestrator wait return only when an event occurs
- [0043](adr/0043-pull-request-integration.md) The harness fetches the state of PRs linked to a thread and uses it for display, notification and review
- [0044](adr/0044-lane-threads.md) Manage lanes as independent Orchestrator threads
- [0045](adr/0045-single-core-and-client-protocol.md) One core process, with GUI, Web, and CLI as clients of a common protocol
- [0046](adr/0046-development-roles-and-review-rounds.md) Self-review plans and implementations, and use an opposing model for the final verdict on implementations
- [0047](adr/0047-project-discord-integration.md) Notify a project's new Discord messages to a dedicated intake, and limit reading and replying to dedicated tools
- [0048](adr/0048-claude-subscription-agent-sdk.md) Move Claude subscription inference to the Claude Agent SDK, and keep tool execution permissions in evorch
- [0049](adr/0049-project-discord-multi-source-intake.md) The project's Discord intake handles multiple connections and subscribes to chosen public threads
- [0050](adr/0050-core-federation-for-cluster-lanes.md) Federate a cluster core with the local core to run lanes off the PC
- [0051](adr/0051-thread-read-only-directories.md) Thread-scoped read-only directories, so that investigation agents can read self-improvement drafts

## Developing evorch

- [Publication decisions](dev/publication.md): license status, contribution policy, the scope of the English-language change and the distribution plan
- [Developer documents](dev/README.md): the development environment, compatibility and
  verification records, measurements and design notes
- [Architecture](dev/architecture.md) and the [design rationale by area](dev/design-rationale.md)
- [Technology re-evaluation (2026-08)](dev/research/re-evaluation-2026-08.md)
- Clarifications: [cache policy 2026-09-17](dev/clarifications/cache-policy-2026-09-17.md),
  [2026-09-23](dev/clarifications/cache-policy-2026-09-23.md),
  [2026-10-03](dev/clarifications/cache-policy-2026-10-03.md),
  [durable execution vocabulary](dev/clarifications/durable-execution-vocabulary-2026-09-18.md)
