# Model routing guide

This guide explains the roles and categories evorch uses, recommends a model tier for each, and
gives configuration examples. The installed evorch decides what it accepts; this guide is a
reference for choosing.

## Roles

| Role | Job | Recommended tier |
| --- | --- | --- |
| Orchestrator | Breaks a request down, delegates, combines results and decides when to stop. Rarely implements. | Strong |
| Explorer | Finds the relevant places in local code and reports them briefly with evidence. | Fast |
| Planner | Turns a requirement into boundaries, an order of dependencies and checks that can be verified. | Strong |
| Worker | Changes code, uses tools, runs tests and repairs failures. Uses categories (below). | Balanced to strong |
| Reviewer | Checks a plan or an implementation against the requirements and looks for counterexamples. | Strong |
| Advisor | Compares hypotheses and trade-offs before a decision. It runs nothing and gives no pass/fail verdict. | Strong |
| WebResearcher | Collects outside material, cross-checks sources and summarizes. It does not search local code. | Balanced |
| MultimodalLooker | Reads images and screens, and separates what it observes from what it guesses. Needs image input. | Balanced, with image input |
| Evaluator | Compares configurations with real threads and evaluation results. | Strong |

## Worker categories

A category is a Worker assignment for one kind of job. If a category has no models, the Worker's
own chain is used.

| Category | Use for | Recommended tier |
| --- | --- | --- |
| `quick` | Routine work whose steps and pass conditions are already settled. Also used for some internal judgments (such as allowing a web or upload request, titles and learning), so do not lower quality too far. | Fast |
| `wide` | Changes that span several modules. | Strong |
| `focused` | Investigation in one area with an unresolved cause or invariant, which needs careful reasoning. A settled fix belongs in `module-fix`. | Strong |
| `module-fix` | A settled fix inside one responsibility, where the owning module and its tests are known. | Balanced |
| `visual` | Work that depends on screens or images. | Balanced, with image input |
| `writing` | Documents and text. | Balanced |
| `research` | Investigation that reads and summarizes many sources. | Balanced |

## Reviewer and Advisor categories

- Reviewer `plan-review`: reviews a plan before work starts. Use a strong model that is not the
  Planner's model when you can.
- Reviewer default: the final review of an implementation. For a Worker that is a different family
  from the reviewer, set the final-review candidates on the Worker, so the work is checked by a
  different model family. evorch does not choose a different family by itself.
- Advisor `requirements`: clarifies requirements and open questions.
- Advisor `optimization`: lowers cost, latency or complexity while keeping the constraints, and
  separates cause hypotheses by the next check to run.

Shell and file-permission reviews use the internal Reviewer category `tool-execution`; it is not
configured in this guide.

## Choosing in practice

- Start with one model you use well for every role, then split roles where a job is too slow,
  too expensive or not good enough.
- Spend on roles where mistakes are costly or hard to notice: Planner, Reviewer and Worker.
  Save on roles that mostly read or search: Explorer and WebResearcher.
- Prefer models you have verified over models that only look suitable.
- A model or provider you cannot reach cannot be chosen. Pick the closest one you can use.
- Roles you already configured stay as they are.

## Configuration

Providers are registered as described in [Providers](providers.md). The routing and role
settings below are in the configuration file. The full reference is
[evorch-core](config/evorch-core.md).

- `[providers.<name>]`: `type`, `models` and `default_model`.
- `[routing.routes]`: each `<name> = [...]` is an ordered list of candidates `{ profile, model }`.
  Fallback tries them from the top.
- `[agents.<role>]`: `models = [{ route = "...", reasoning_effort = "..." }]`. The chain falls back
  in order. Worker categories are `[agents.worker.categories.<name>]`, Reviewer categories are
  `[agents.reviewer.categories.<name>]`, and WebResearcher, Planner, Advisor, MultimodalLooker and
  Evaluator are under `[agents.roles.<name>]`.
- `review_models` on `[agents.worker]` or a Worker category lists the final-review candidates for
  that work. A category without its own list uses the Worker's. Choose a route that differs from
  the one doing the work.
- `reasoning_effort` values depend on the model. Examples use `medium`, `high`, `xhigh` and `max`.

### Example 1: GPT and Claude

This is the author's current arrangement, shown as an example, not a recommendation.

The subscription providers keep their sign-in in the keyring, so each one needs the `keyring`
credential and, for Codex, `api_protocol = "openai-codex-responses"`. When you add a provider in
Model Settings, evorch writes these lines for you and uses the provider name as the keyring
account. The examples assume providers named `claude`, `codex` and `gpt`; if yours are named
differently, keep the `account` that Model Settings shows.

```toml
version = 3

[providers.claude]
type = "anthropic-subscription"
credential = { type = "keyring", service = "evorch", account = "claude" }
models = ["claude-opus-5-5", "claude-sonnet-5-5", "claude-haiku-5-5", "claude-fable-5-2"]
default_model = "claude-opus-5-5"

[providers.codex]
type = "openai-codex"
api_protocol = "openai-codex-responses"
credential = { type = "keyring", service = "evorch", account = "codex" }
models = ["gpt-6-sol", "gpt-6-astra", "gpt-5.6-terra", "gpt-5.6-luna"]
default_model = "gpt-6-sol"

[routing.routes]
claude-opus = [{ profile = "claude", model = "claude-opus-5-5" }]
claude-sonnet = [{ profile = "claude", model = "claude-sonnet-5-5" }]
claude-fable = [{ profile = "claude", model = "claude-fable-5-2" }]
gpt-sol = [{ profile = "codex", model = "gpt-6-sol" }]
gpt-astra = [{ profile = "codex", model = "gpt-6-astra" }]
gpt-terra = [{ profile = "codex", model = "gpt-5.6-terra" }]
gpt-luna = [{ profile = "codex", model = "gpt-5.6-luna" }]

[agents.orchestrator]
models = [{ route = "claude-opus", reasoning_effort = "high" }, { route = "gpt-sol", reasoning_effort = "medium" }]

[agents.explorer]
models = [{ route = "gpt-terra", reasoning_effort = "medium" }, { route = "gpt-luna", reasoning_effort = "medium" }]

[agents.worker]
models = [{ route = "claude-opus", reasoning_effort = "high" }]
review_models = [{ route = "gpt-sol", reasoning_effort = "xhigh" }]

[agents.worker.categories.quick]
models = [{ route = "gpt-luna", reasoning_effort = "medium" }]
review_models = [{ route = "claude-sonnet", reasoning_effort = "high" }]

[agents.worker.categories.wide]
models = [{ route = "claude-sonnet", reasoning_effort = "high" }]

[agents.worker.categories.focused]
models = [{ route = "gpt-sol", reasoning_effort = "xhigh" }]
review_models = [{ route = "claude-opus", reasoning_effort = "xhigh" }]

[agents.worker.categories.visual]
models = [{ route = "claude-opus", reasoning_effort = "high" }]

[agents.worker.categories.writing]
models = [{ route = "claude-sonnet", reasoning_effort = "medium" }]

[agents.worker.categories.research]
models = [{ route = "gpt-terra", reasoning_effort = "medium" }]
review_models = [{ route = "claude-sonnet", reasoning_effort = "high" }]

[agents.reviewer]
models = [{ route = "gpt-sol", reasoning_effort = "xhigh" }]

[agents.reviewer.categories.plan-review]
models = [{ route = "claude-fable", reasoning_effort = "xhigh" }]

[agents.roles.web_researcher]
models = [{ route = "gpt-terra", reasoning_effort = "medium" }]

[agents.roles.planner]
models = [{ route = "gpt-astra", reasoning_effort = "xhigh" }, { route = "claude-opus", reasoning_effort = "max" }]

[agents.roles.advisor]
models = [{ route = "claude-fable", reasoning_effort = "xhigh" }]

[agents.roles.multimodal_looker]
models = [{ route = "gpt-sol", reasoning_effort = "xhigh" }]

[agents.roles.evaluator]
models = [{ route = "claude-opus", reasoning_effort = "xhigh" }]
```

### Example 2: GPT and open-weight models (first pass)

This is a first-pass assignment for GPT plus open-weight models. The open-weight models (Kimi, GLM
and DeepSeek) are served through OpenCode Go for now. Every `<...>` value is a placeholder: replace
it with the exact model ID you confirm. The repository's OpenCode Go tests use `kimi-k3` as an
example ID. Strong models go to the Orchestrator, Planner and Reviewer; fast models go to Explorer
and `quick`.

```toml
version = 3

[providers.gpt]
type = "openai-codex"
api_protocol = "openai-codex-responses"
credential = { type = "keyring", service = "evorch", account = "gpt" }
models = ["<GPT-6.3-Astra ID>", "<GPT-6.2-Sol ID>", "<GPT-6.1-Terra ID>", "<GPT-6-luna ID>"]
default_model = "<GPT-6.2-Sol ID>"

[providers.opencode-go]                     # Kimi, GLM and DeepSeek through OpenCode Go (for now)
type = "opencode-go"
credential = { type = "env", var = "OPENCODE_API_KEY" }
models = ["<Kimi K3.1 Pro ID>", "<Kimi K2.8 ID>", "<GLM-5.4 ID>", "<GLM-5.3 ID>", "<GLM-5.3-Flash ID>", "<DeepSeek V4.1 Flash-1214 ID>"]
default_model = "<Kimi K3.1 Pro ID>"

[routing.routes]
gpt-astra = [{ profile = "gpt", model = "<GPT-6.3-Astra ID>" }]
gpt-sol = [{ profile = "gpt", model = "<GPT-6.2-Sol ID>" }]
gpt-terra = [{ profile = "gpt", model = "<GPT-6.1-Terra ID>" }]
gpt-luna = [{ profile = "gpt", model = "<GPT-6-luna ID>" }]
kimi-pro = [{ profile = "opencode-go", model = "<Kimi K3.1 Pro ID>" }]
kimi-k2 = [{ profile = "opencode-go", model = "<Kimi K2.8 ID>" }]
glm-54 = [{ profile = "opencode-go", model = "<GLM-5.4 ID>" }]
glm-53 = [{ profile = "opencode-go", model = "<GLM-5.3 ID>" }]
glm-53-flash = [{ profile = "opencode-go", model = "<GLM-5.3-Flash ID>" }]
deepseek-flash = [{ profile = "opencode-go", model = "<DeepSeek V4.1 Flash-1214 ID>" }]

[agents.orchestrator]
models = [{ route = "kimi-pro", reasoning_effort = "high" }, { route = "gpt-sol", reasoning_effort = "medium" }]

[agents.explorer]
models = [{ route = "deepseek-flash", reasoning_effort = "medium" }, { route = "gpt-luna", reasoning_effort = "medium" }]

[agents.worker]
models = [{ route = "gpt-sol", reasoning_effort = "high" }]
review_models = [{ route = "kimi-pro", reasoning_effort = "xhigh" }]

[agents.worker.categories.quick]
models = [{ route = "glm-53-flash", reasoning_effort = "medium" }]

[agents.worker.categories.wide]
models = [{ route = "kimi-k2", reasoning_effort = "high" }]
review_models = [{ route = "gpt-astra", reasoning_effort = "xhigh" }]

[agents.worker.categories.focused]
models = [{ route = "gpt-sol", reasoning_effort = "xhigh" }]

[agents.worker.categories.module-fix]
models = [{ route = "glm-54", reasoning_effort = "high" }]

[agents.worker.categories.visual]
models = [{ route = "gpt-sol", reasoning_effort = "high" }]

[agents.worker.categories.writing]
models = [{ route = "glm-53", reasoning_effort = "medium" }]

[agents.worker.categories.research]
models = [{ route = "gpt-terra", reasoning_effort = "medium" }]

[agents.reviewer]
models = [{ route = "gpt-astra", reasoning_effort = "xhigh" }]

[agents.reviewer.categories.plan-review]
models = [{ route = "kimi-pro", reasoning_effort = "xhigh" }]

[agents.roles.web_researcher]
models = [{ route = "gpt-terra", reasoning_effort = "medium" }]

[agents.roles.planner]
models = [{ route = "gpt-astra", reasoning_effort = "xhigh" }]

[agents.roles.advisor]
models = [{ route = "kimi-pro", reasoning_effort = "max" }]

[agents.roles.multimodal_looker]
models = [{ route = "gpt-sol", reasoning_effort = "high" }]

[agents.roles.evaluator]
models = [{ route = "gpt-astra", reasoning_effort = "xhigh" }]
```
