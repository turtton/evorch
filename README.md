# evorch

evorch is an agent harness and workbench written in Rust. It runs several agents in parallel,
from an Orchestrator that delegates to subagents and lanes, and shows what each agent is doing.

## Getting Started

Requirements: x86_64 Linux with [Nix](https://nixos.org/) (flakes enabled). Without Nix, use a
[prebuilt release](#install-without-nix) and continue with step 2.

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

## Install without Nix

Releases with prebuilt assets attach `evorch-<version>-x86_64-unknown-linux-gnu.tar.gz` and
`SHA256SUMS`. The tarball holds the GUI and its browser engine (CEF), the command line, the core
with the Web UI, and the tools. It is built for Ubuntu 22.04, Debian 12 and newer.

1. Check the download:

   ```sh
   sha256sum -c --ignore-missing SHA256SUMS
   gh attestation verify evorch-<version>-x86_64-unknown-linux-gnu.tar.gz --repo turtton/evorch
   ```

2. Install the host packages (Ubuntu 22.04 and Debian 12 names; on newer releases some of them
   end in `t64`, such as `libasound2t64`), plus a Vulkan driver for your graphics hardware (for
   example `mesa-vulkan-drivers`):

   ```sh
   sudo apt install bubblewrap git debianutils \
     libvulkan1 libwayland-client0 libwayland-cursor0 libwayland-egl1 libxkbcommon0 \
     libxkbcommon-x11-0 libx11-6 libx11-xcb1 libxcursor1 libxi6 libxrandr2 \
     libasound2 libatk-bridge2.0-0 libatk1.0-0 libatspi2.0-0 libcairo2 libcups2 libdbus-1-3 \
     libexpat1 libgbm1 libglib2.0-0 libnspr4 libnss3 libpango-1.0-0 libudev1 libxcb1 \
     libxcomposite1 libxdamage1 libxext6 libxfixes3
   ```

3. Extract it and link the entry points:

   ```sh
   (umask 022; mkdir -p ~/.local/opt ~/.local/bin)
   tar -xpzf evorch-<version>-x86_64-unknown-linux-gnu.tar.gz -C ~/.local/opt
   ln -sfn ~/.local/opt/evorch-<version>-x86_64-unknown-linux-gnu/AppRun ~/.local/bin/evorch
   ln -sfn ~/.local/opt/evorch-<version>-x86_64-unknown-linux-gnu/AppRun ~/.local/bin/evorch-gui
   ```

`evorch` is the command line and `evorch-gui` is the GUI. For a menu entry, copy `evorch.desktop`
to `~/.local/share/applications/` and set its `Exec=` to the full path of `AppRun`.

**Keep the modes of the archive.** Extract with `tar -p` and a umask such as `022`. The core
refuses to run from a directory that the group or others can write.

**Upgrading:** extract the new version into its own directory, quit the GUI, run
`evorch core stop`, then point the links at the new directory. Keep the old directory until its
core has exited.

**Sandboxes:**

- The HTML preview (CEF) needs unprivileged user namespaces for the Chromium sandbox. Ubuntu
  24.04 and newer restrict them with AppArmor; see [docs/browser.md](docs/browser.md).
- The agent sandbox and `run_js` need a host `bwrap` that can create its sandbox on your machine.
  Where it cannot, these features fail with an error.
- evorch never turns either sandbox off by itself.

**Only in the Nix package:** the Claude subscription SDK backend, the cloud environment bundle and
in-app updates. The license texts of the tarball are in `usr/share/licenses/evorch/`.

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
