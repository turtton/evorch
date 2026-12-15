# ADR 0005: Headless Agent Kernel と GUI の分離

## Status

Accepted

## Context

GUI を application architecture の中心にすると、GUI framework の変更が全体に影響する。Floem の先行評価の結果次第で egui + egui_dock へ切り替える可能性があるため、framework 非依存な中間層が必要。

## Decision

以下の層構造とする。

```text
Agent Kernel
    ↓
UI Event Bus
    ↓
Workspace Model
    ↓
GUI Renderer
```

- Agent Kernel は headless な runtime 中核とする。
- GUI は Event Stream を購読するのみ。
- Workspace Model / Layout は framework-independent data として保持する。
- 第一 GUI 候補は Floem（fallback: egui + egui_dock）。→ **Superseded by [ADR 0007](0007-gui-framework-egui-first.md)（2026-08-29）: 第一候補は egui + egui_dock、Floem は評価用 prototype に限定。層構造自体（本 ADR の Decision の主体）は維持。**

## Consequences

- GUI framework を切り替えても Workspace Model / UI Event Bus は保てる。
- Agent から GUI を操作する Semantic UI API は Workspace Model 上で実装される。
- Floem prototype で mouse UX / dock / undock / multi-window / large transcripts を評価する。

## Related

- [design-rationale: Agent runtime kernel](../dev/design-rationale.md#agent-runtime-kernel)
- [design-rationale: GUI workbench](../dev/design-rationale.md#gui-workbench)
- [design-rationale: Diagnostics and self-improvement](../dev/design-rationale.md#diagnostics-and-self-improvement)
- [dev/architecture](../dev/architecture.md)
- [ADR 0045](0045-single-core-and-client-protocol.md): 単一コアプロセスと共通 protocol クライアント（Headless Kernel と GUI 分離の再徹底により一部置換）
