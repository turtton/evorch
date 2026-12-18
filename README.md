# evorch

evorch is an agent harness and workbench written in Rust. It runs several agents in parallel,
from an Orchestrator that delegates to subagents and lanes, and shows what each agent is doing.

## Getting Started

Requirements: x86_64 Linux with [Nix](https://nixos.org/) (flakes enabled).

### 1. Start evorch

```sh
nix run github:turtton/evorch
```

This starts the GUI. The first build downloads the browser runtime and compiles the workspace, so
it takes a while.

### 2. Register a provider

1. Open **Model Settings** from the ⚙ menu at the bottom of the window.
2. In the **Providers** tab, add a provider and follow the on-screen sign-in or key entry.
3. Select the models to enable, choose a default, and save.

The providers that evorch supports, and how each one authenticates, are listed in
[Providers](docs/providers.md).

### 3. Assign models to roles

In Model Settings, open the **Agent Roles** tab and choose the model for each role. The
[model routing guide](docs/model-routing-guide.md) describes each role and suggests models.

## Features

### Subagents and lanes

![Subagents and lanes](docs/assets/screenshots/subagents-and-lanes.png)

The Orchestrator hands work to subagents and runs independent lanes in parallel. Each one is shown
with its status and transcript.

### Cache, speed, and cache hit rate

![Cache, speed, and cache hit rate](docs/assets/screenshots/cache-tps-ttft.png)

Each run shows its prompt cache hit rate, tokens per second (TPS), and time to first token (TTFT).

### Plan

![Plan](docs/assets/screenshots/plan.png)

A thread keeps a plan that the agents update as they work.

### Role-based agents

![Role-based agents](docs/assets/screenshots/role-agents.png)

Each role, such as Orchestrator, Explorer, Planner, Worker or Reviewer, has its own model chain
and its own permissions.

### Usage

![Usage](docs/assets/screenshots/usage.png)

Token usage and cost are shown per thread, project and provider, with the remaining subscription
quota where the provider reports it.
