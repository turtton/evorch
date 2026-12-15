# Mission

## Mission statement

evorch provides an **AI-native Agent Harness / Agent Workbench** that can improve itself: multiple specialized agents act in parallel, and humans can observe their state, judgments, cache, provider and tool execution at all times. It does not fix the workflow. Instead, it fixes each agent's responsibility, cognitive mode, permissions and execution policy, and aims at an execution environment in which the Orchestrator dynamically builds the topology according to the request.

## Vision

The end state is an **Agent Operating Environment** that sits one level above a typical Coding Agent (LLM + Tools + Chat UI).

```text
Zed / IDE-style Native Workspace
          +
omo-style Dynamic Orchestration
          +
pi-style Cache Efficiency
          +
Codex-style Sandbox
          +
Senpi-style Cache-aware Runtime / Memory
          +
Provider Router
          +
Self Diagnostics / Self Improvement
```

Ultimately, the harness behaves as an "execution environment" that draws out the capabilities of agents. Models, providers, agent roles and UI are each replaceable, and the design does not depend on a specific vendor or a specific orchestration.

## Values / principles

1. **Do not fix the workflow**  
   Do not make a fixed state machine such as Explore → Plan → Execute → Review → Fix its core. According to the user's request (research, implementation, bug analysis, review, design consultation, documentation writing, etc.), the Orchestrator dynamically builds the topology.

2. **Capability discipline over prompt discipline**  
   A prompt that says "please only research" is weak. Explorer / Librarian / Reviewer and similar roles have read / search / write / edit / delegate permissions separated at the runtime level, which prevents role contamination. A Role is not a personality but a capability boundary.

3. **Cognitive isolation**  
   Separate generation from independent review into different contexts and roles (Planner → Reviewer, Worker → Reviewer). If one LLM is made to research, design, implement, review and fix everything, it tends to move toward justifying the plan it once chose.

4. **Cache-first context engine**  
   Design the prompt cache hit rate as a runtime health metric, not as a billing metric. Treat the Stable Prefix as an invariant, and observe runtime health through cache metrics.

5. **Vendor independence**  
   Separate Provider Type / Provider Profile / Logical Model / API Protocol, and realize multiple accounts of the same provider, model-aware fallback and session affinity. Do not depend on a specific vendor or a specific orchestration.

6. **Headless kernel first**  
   The GUI only sits on top of the Headless Agent Kernel. The Agent Runtime and the UI are separated and connected through the layers of the UI Event Bus, Workspace Model and GUI Renderer.

7. **Observability by design**  
   Do not treat background agents as "something running somewhere behind the scenes". Always make agents, cache, providers and the runtime visible, and collect runtime faults from every component through the DiagnosticBus.

8. **Self-improvement through dogfooding**  
   By dogfooding the harness itself, build a self-improvement loop that includes the UI, through the introspection API.

## Glossary

| Term | Definition |
|---|---|
| **Agent Operating Environment** | The end state that `evorch` aims for: an integration of a Zed/IDE-style Native Workspace, omo-style Dynamic Orchestration, pi-style Cache Efficiency, a Codex-style Sandbox, Senpi-style Cache-aware Runtime / Memory, a Provider Router, and Self Diagnostics / Self Improvement. |
| **Intent Gate** | Receives the user's request and extracts the task type, required capabilities, whether mutation is allowed, scope, uncertainty, expected output, completion criteria, and the likely need for delegation. It does not decide a workflow; it decides only a coarse `ExecutionShape` (Direct / Coordinated). |
| **Execution Shape** | The output of the Intent Gate. Either `Direct` (a simple question or a local fix) or `Coordinated` (complex research, implementation or parallel exploration is needed). |
| **Agent Instance** | An agent definition composed of five axes: `Role + Category + Skills + Execution Policy + Route Policy`. |
| **AgentRun** | One unit of agent execution. It has `id`, `role`, `category`, `skills`, `route`, `context` and `policy`, and runs as an independent Tokio task. |
| **Role** | An agent's responsibility, cognitive mode, permissions and output contract. Examples: orchestrator, explorer, librarian, advisor, planner, reviewer, worker, multimodal. |
| **Category** | The nature of the work. Examples: quick, deep, high-reasoning, visual, writing, research. It describes what kind of load and thinking characteristics the work has, not who does it. |
| **Skills** | Specialized knowledge, tools or prompts added to an agent. Examples: rust, kotlin, frontend, git, database, aws, linux. |
| **Execution Policy** | Constraints on an agent's execution: sandbox policy, filesystem permissions, network permissions, background allowed, concurrency, cost budget, timeout, etc. |
| **Route Policy** | Which logical model or provider profile to use. Example: the orchestrator prefers claude-class models, and the worker prefers gpt-class models. |
| **Role Contamination** | Having one LLM research, design, implement, review and fix everything. It tends to justify the plan it once chose. |
| **Cognitive Isolation** | Separating generation from independent review into different contexts or roles, such as Planner → Reviewer or Worker → Reviewer. |
| **Capability Discipline** | Restricting tool permissions at the runtime level rather than by prompt discipline, so that the Orchestrator itself cannot use strong mutation tools. |
| **Provider Type** | The kind of provider. Examples: anthropic, anthropic-subscription, openai, openai-codex, github-copilot, openrouter, openai-compatible. |
| **Provider Profile** | A credential instance created on top of a Provider Type. Examples: claude-personal, claude-business, copilot-personal, copilot-work. |
| **Logical Model** | The higher-level concept of model selection. Examples: gpt-main, claude-main. It is specified by a Route Policy and resolved to multiple provider profiles. |
| **API Protocol** | An API protocol layer independent of the provider. Examples: anthropic-messages, openai-responses, openai-completions, openai-codex-responses, google-generative-ai, copilot-compatible. |
| **Provider Capability** | A structure that makes the differences between providers explicit: prompt_cache / reasoning / tool_calling / compaction / streaming / transport. |
| **Session Affinity** | For the sake of the prompt cache, a strong provider affinity within the same task or session. Cooldown is managed according to 429 / 5xx / timeout / quota / auth. |
| **Stable Prefix** | The fixed leading part that is not regenerated every turn: system prompt, role definition, tool schema, project instruction snapshot, skill snapshot and memory snapshot. Its opposite is the Append-only Context. |
| **Append-only Context** | The history part made of user / assistant / tool / assistant ..., which is appended below the Stable Prefix. |
| **Cache-aware Wait** | A runtime primitive that waits during a long command while monitoring the expiry of the cache lease, so that the prompt cache TTL does not lapse. |
| **Cache Regression** | A diagnostic sent to the DiagnosticBus when the expected cacheable tokens, actual cache read tokens or cache hit ratio, recorded for each request, drop sharply. |
| **Compaction** | A control-flow primitive that an agent can call as `compact_context`. After a long session or the consecutive execution of several tasks, it compresses the context and updates the checkpoint. |
| **Provider-specific Compaction** | The compaction implementation of each provider. For OpenAI / GPT models, the official Responses API compaction is preferred; other providers use model-aware summarization. |
| **Task Boundary** | A boundary below the Session. A session holds Task A, Task B and Task C, and compaction can be performed between tasks. |
| **Persistent Memory** | Knowledge that the Quick Agent extracts and saves at the end of a Task or Session because it will be useful in the future. From the next Task boundary, it is included in the Stable Prefix as a snapshot. |
| **Background Agent** | An independent AgentRun that the Main Agent can `delegate` (started in the background with `background: true`; the default, false, is a synchronous run that waits for completion), `send_message`, `wait` for or `cancel`. It is also visible in the GUI. |
| **Semantic UI API** | An API that exposes the GUI as a semantic object graph, so that agents do not treat the GUI as a pixel surface. Examples: `ui.inspect`, `ui.find`, `ui.open_panel`, `ui.set_layout`. |
| **Workspace Model** | Workspace state held as data that does not depend on the GUI framework. It is expressed as Panel / LayoutNode enums. |
| **DiagnosticBus** | The bus to which every component inside the harness sends diagnostics. It handles ProviderProtocolViolation, CacheRegression, ToolCrash, SandboxViolation, AgentDeadlock, UiError, CompactionFailure, SessionCorruption, UnexpectedModelSwitch, and others. |
| **Crash Spool** | A mechanism that durably saves diagnostic information to `~/.harness/crash-spool/` or a similar location when a panic or similar event prevents the session-end hook from running. |
| **DelegationValue** | The concrete value of a delegation: Expertise / Parallelism / ContextIsolation / IndependentReview / DifferentInformationSource / Scale. |
| **Self-improvement Loop** | A loop that detects an inconvenience, creates an improvement proposal, changes the workspace config or the source, runs a test instance, verifies the result, and replays the screenshot or interaction. |
