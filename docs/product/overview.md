# Product Overview

[Mission, vision and principles](mission.md) / [MVP roadmap](roadmap.md)

## What it is

evorch is an **AI-native Agent Harness / Agent Workbench** written in Rust. Building on the high-quality multi-agent experience that OpenCode + oh-my-opencode (omo) provides, it aims to be a development environment that integrates prompt cache, provider routing, sandbox, observability and self-improvement as first-class features.

The core is the **Headless Agent Kernel**, and the GUI sits on top of it. The Agent Runtime and the UI are independent, and the GUI only subscribes to the event stream.

## Target users

- Developers who run several AI agents in parallel and want to check with their own eyes how each agent behaves and what state its cache and provider are in
- Developers who find a single chat UI or a fixed workflow insufficient, and want to control and extend agent capabilities at the runtime level
- Operators who use several providers and several accounts, and care about cache efficiency and cost

## User journey (overview)

1. The user enters a request (research, implementation, review, questions, anything)
2. The Intent Gate decides the Execution Shape (Direct / Coordinated)
3. For Coordinated, the Orchestrator dynamically builds the agent topology and starts background agents as needed
4. On the GUI, the user observes the status / role / model / provider / reasoning / tool execution / transcript / cache / usage of all agents in parallel
5. At task boundaries, compaction runs and carries context over to the next task
6. Faults are detected by the runtime and automatically turned into issues

## Starting point of agent design

The reason omo's quality is high is not simply that it has many agents. What matters is that, for each agent, it separates responsibility, cognitive mode, information sources, permissions, whether it may delegate, output contract, and fit with the model family. evorch takes in this essence (for the capability boundary of Roles, see [ADR 0002](../adr/0002-role-capability-boundaries.md)).

## Orchestrator and delegation

The Orchestrator is not a "main agent that can do everything". It is an agent that decides **what to hand to whom, in what order, and to what extent**. Actual work is left to Workers.

To prevent overuse of delegation, delegation must show a concrete value (DelegationValue: Expertise / Parallelism / ContextIsolation / IndependentReview / DifferentInformationSource / Scale), rather than "it is complex, so delegate". When the Orchestrator starts a subagent, it must be able to explain internally why that delegation is needed.

- Example: Explorer (local repository evidence) and Librarian (official docs / upstream evidence) have independent information sources, so parallelizing them has value.
- On the other hand, sending the same thing to two agents in the same context is in principle unnecessary.

## Non-goals

- **Not merely a replacement for OpenCode**: does not aim to reimplement a chat-first coding agent
- **No enforced fixed workflow**: does not make a state machine such as Explore → Plan → Execute → Review → Fix its core
- **Not a chat UI**: not limited to a TUI or a single-window chat
- **No vendor dependence**: does not depend on a specific model, provider or orchestration
- **Not every feature from the start**: v0.1 begins with a minimal configuration and extends step by step
- **Eradicating prompt injection**: as with existing harnesses, injection is positioned as something to "reduce but never eradicate" ([ADR 0008](../adr/0008-threat-model-phased-adoption.md))

## Final image

> **A self-improving Native Agent Workbench in which multiple specialized agents act in parallel, and humans can observe their state, judgments, cache, provider and tool execution at all times**

For details, see [design rationale by area](../dev/design-rationale.md) and [architecture](../dev/architecture.md).
