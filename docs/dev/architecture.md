# Architecture（アーキテクチャ）

[product overview](../product/overview.md) / [roadmap](../product/roadmap.md)

## 全体構造

```text
Agent Kernel
├ Runtime
├ Orchestration
├ Context
├ Provider Routing
├ Tools
├ Sandbox
├ Storage
├ Diagnostics
└ Event Bus
```

Agent Kernel → UI Event Bus → Workspace Model → GUI Renderer の層構造。GUI framework は application architecture の中心にしない。

## 主要データ構造（概念）

```rust
struct AgentRun {
    id: AgentId,
    role: Role,
    category: Category,
    skills: Vec<Skill>,
    route: RoutePolicy,
    context: AgentContext,
    policy: ExecutionPolicy,
}

struct ProviderCapabilities {
    prompt_cache: PromptCacheCapabilities,
    reasoning: ReasoningCapabilities,
    tool_calling: ToolCapabilities,
    compaction: CompactionCapabilities,
    streaming: StreamingCapabilities,
    transport: TransportCapabilities,
}
```

## Event Bus transport（2026-08-29 解決）

in-process tokio broadcast 固定（ADR 0017）。将来の分散化は gateway subscriber で serde_json bridge し、イベント型と購読 API は不変。
