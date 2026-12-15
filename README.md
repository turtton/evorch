# evorch

evorch is an AI-native agent harness and workbench written in Rust. It runs several AI agents in parallel and shows what each one is doing: its role, model, provider, prompt cache, and tool executions.

<!-- screenshot: evorch workbench with several agents running in parallel -->

evorch is for developers who run several AI agents at once and want to see how each one behaves. It is also for operators who use more than one provider or account and care about cache efficiency and cost. See the [product overview](docs/product/overview.md) and [mission](docs/product/mission.md).

The core is a headless agent kernel. The GUI is a client of that core ([ADR 0005](docs/adr/0005-headless-kernel-and-gui-separation.md)).

evorch is pre-1.0 (version 0.1.0). Internal on-disk formats may change between versions without migration. Some planned parts are still in progress; see the [roadmap](docs/product/roadmap.md).

## Requirements

- Linux. The GUI and the Claude subscription backend (Claude Agent SDK) support x86_64 Linux only. Other platforms, including macOS, are not covered by this release ([ADR 0009](docs/adr/0009-platform-linux-first-gui-only.md)).
- [Nix](https://nixos.org/) with flakes enabled.
- A Claude subscription, with Extra Usage turned off, for the sign-in below.
- Optional: Chromium or Chrome, for the agent browser tools ([Embedded browser](docs/browser.md)).

## Getting started

### 1. Start evorch with Nix

```sh
nix run github:turtton/evorch
```

On x86_64 Linux, this starts the GUI (`evorch-gui`). The GUI connects to the core for your configuration directory, or starts the `evorch-core` installed beside it. The first build downloads the CEF browser distribution and compiles the workspace, so it takes a long time.

Other outputs of the flake:

```sh
nix build github:turtton/evorch          # ./result/bin/: evorch, evorch-core, evorch-gui, evorch-gui-cef
nix run github:turtton/evorch#evorch     # the command-line tool only
```

From a local checkout, use `.` in place of `github:turtton/evorch`. The flake's `packages` and `apps` are defined in [flake.nix](flake.nix). On other systems, the flake provides the command-line tool and core only, without the GUI.

No configuration file is needed to start. evorch stores its settings in the user configuration directory (`$XDG_CONFIG_HOME/evorch`, or `~/.config/evorch`). See [evorch-core](docs/config/evorch-core.md) for the configuration reference.

### 2. Sign in to Claude with your subscription

You do not need to write a configuration file for this.

1. Open the **⚙** menu at the bottom of the window and choose **Model Settings**. Then open the **Providers** tab.
2. Click **Add** and choose **Claude subscription**. Give the provider a name.
3. Click **Sign in**. Open the Claude login page (or copy its link), and log in as the account you want to use.
4. Paste the code that the page shows after login into evorch. evorch checks that the account has Extra Usage off and that the sign-in works before it keeps anything.
5. Select the models to enable, choose a default, and click **Save**.
6. In a new setup, evorch asks you to restart once after the first provider is saved. Restart it.

<!-- screenshot: Providers tab with the Claude subscription sign-in form -->

Notes:

- Extra Usage (paid overflow) must stay off for the account. evorch cannot read this setting reliably, so also check it on the account's subscription page.
- A provider stays bound to the account of its first sign-in. To use another account, add a new provider with a different name.
- New runs of a Claude subscription provider use the Claude Agent SDK. The Nix build includes the pinned Claude Code that it runs.
- For manual setup, the limits, and the update procedure, see [Claude subscription on the Agent SDK](docs/providers.md#claude-subscription-on-the-agent-sdk-the-default-for-new-runs).

### 3. Other providers

Claude API keys, OpenAI API, Codex (Sign in with ChatGPT), and Cursor are also supported. Some of them need an entry in `config.toml`. See [Providers](docs/providers.md).

## Features

Each feature links to the document that describes it.

- **Background agents and roles.** The Orchestrator can delegate work to agents that run in the background, send them messages, wait for them, and cancel them. Each role (orchestrator, explorer, worker, reviewer, web researcher, planner, advisor) has a capability boundary that the runtime enforces. See [design rationale](docs/dev/design-rationale.md#agent-runtime-kernel) and [ADR 0002](docs/adr/0002-role-capability-boundaries.md).
- **Providers and model chains.** A provider profile is separate from the model and from the API protocol. Each role can have a chain of models that falls back in order. See [Providers](docs/providers.md#model-chains-and-fallback), [ADR 0004](docs/adr/0004-provider-routing-separation.md), and [ADR 0030](docs/adr/0030-role-model-chains.md).
- **Sandboxed tools on Linux.** Shell and file tools run in a bubblewrap sandbox. A command that needs more than the sandbox allows goes through an escalation review. External MCP stdio servers run outside the sandbox and need your approval first. See [ADR 0021](docs/adr/0021-bwrap-linux-sandbox.md), [ADR 0033](docs/adr/0033-file-tool-path-boundary.md), and [External MCP servers](docs/mcp.md).
- **Cache-aware context.** The context keeps a stable prefix so that the provider's prompt cache can be reused across turns. Cache behavior is checked by contract tests. See [ADR 0003](docs/adr/0003-cache-first-context-engine.md) and [Providers](docs/providers.md).
- **Persistent threads.** Threads are stored in `evorch-events.db` in the configuration directory. A running thread can resume after a restart. See [ADR 0027](docs/adr/0027-restore-contract.md) and [evorch-core](docs/config/evorch-core.md).
- **Desktop GUI and optional web UI.** The GUI is a native window. The core can also serve a web UI. It is off by default and binds to `127.0.0.1`. See [ADR 0007](docs/adr/0007-gui-framework-egui-first.md) and [evorch-core](docs/config/evorch-core.md).
- **Agent browser and HTML preview.** When Chromium or Chrome is installed, agents get `browser_*` tools for navigation, snapshots, clicks, typing, and screenshots. On x86_64 Linux, HTML that an agent presents opens in an in-app preview. See [Embedded browser](docs/browser.md) and [ADR 0034](docs/adr/0034-browser-engine-split.md).
- **Conversation artifacts and image generation.** Agents can present images and HTML in a conversation. Image generation uses an `openai` profile. See [Conversation artifacts](docs/conversation-artifacts.md) and [Image generation](docs/image-generation.md).
- **External MCP tools.** A project can declare MCP servers whose tools appear next to the built-in tools. See [External MCP servers](docs/mcp.md).
- **Plans, goals, and conversation search.** A conversation can hold a plan and goals, and agents can search and read other threads. See [Conversation plans and goals](docs/conversation-procedures.md), [Conversation index](docs/thread-index.md), and [ADR 0041](docs/adr/0041-thread-context-reference.md).

## Documentation

- [Documentation index](docs/README.md)
- [Product overview](docs/product/overview.md), [mission](docs/product/mission.md), and [roadmap](docs/product/roadmap.md)
- [Architecture](docs/dev/architecture.md) and [design rationale by area](docs/dev/design-rationale.md)
- [Architecture decision records](docs/README.md#decisions)

## Contributing

Bug reports and pull requests that fix bugs are welcome. New features start with an issue. Write issues, pull requests, commit messages, and documentation in English. See [CONTRIBUTING.md](CONTRIBUTING.md). For the development environment, see [docs/dev/development.md](docs/dev/development.md).

## License

evorch is licensed under either of the [Apache License, Version 2.0](LICENSE-APACHE) or the [MIT license](LICENSE-MIT), at your option. `crates/apply-patch` is licensed under Apache-2.0 only. Third-party notices are in [THIRD_PARTY_NOTICES.md](THIRD_PARTY_NOTICES.md).
