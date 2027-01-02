# evorch

evorch is an agent harness and workbench written in Rust. It runs several agents in parallel,
from an Orchestrator that delegates to subagents and lanes, and shows what each agent is doing.

![The evorch workbench](docs/assets/screenshots/overview.png)

## Getting Started

Requirements: x86_64 Linux with [Nix](https://nixos.org/) (flakes enabled).

### 1. Start evorch

```sh
nix run github:turtton/evorch
```

This starts the GUI. The first build downloads the browser runtime and compiles the workspace, so
it takes a while.

### 2. Register a provider

On the first start, evorch opens **Model Settings** on the **Providers** tab. Add a provider,
follow the on-screen sign-in or key entry, select the models to enable, choose a default, and save.
Later, open Model Settings from the ⚙ menu at the bottom of the window.

The providers that evorch supports, and how each one authenticates, are listed in
[Providers](docs/providers.md).

### 3. Set up the agents

When the first provider is saved, the **Settings assistant** opens.

Saving applies the provider to the running core; no restart is needed, and the assistant can start
once it is applied. If applying fails, the bottom of the Model Settings navigation says why: fix the
cause and save again, or press **Try again**.

Choose a model and press **Start with this model** to let it help you assign models to roles.
You can also choose them yourself in the **Agent Roles** tab of Model Settings; the
[model routing guide](docs/model-routing-guide.md) describes each role and suggests models.

## Features

### Subagents and lanes

![Subagents and lanes](docs/assets/screenshots/subagents-and-lanes.png)

The Orchestrator hands work to subagents and opens lanes, threads that run in parallel. The sidebar
lists each thread's lanes, and the Agents tab shows every subagent with its status and transcript.

### Cache hit rate, TPS and TTFT

![Cache hit rate, TPS and TTFT](docs/assets/screenshots/cache-tps-ttft.png)

Each subagent card shows its cost, the prompt cache hit rate of its latest request, and its average
tokens per second (TPS) and time to first token (TTFT). The status line shows the thread's latest
request next to its average.

### Plan

![Plan](docs/assets/screenshots/plan.png)

A thread keeps a plan that the agents update as they work. The band above the message box shows its
progress, and the Plan tab shows each task and its state.

### Role-based agents

![Role-based agents](docs/assets/screenshots/role-agents.png)

Each role, such as Orchestrator, Explorer, Planner, Worker or Reviewer, has its own chain of models,
tried in order.

### Usage

![Usage](docs/assets/screenshots/usage.png)

The Usage tab shows requests, tokens and recorded cost across all projects, day by day. The footer
shows today's cost and, where the provider reports it, the subscription quota left.
