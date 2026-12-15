# Product Overview

[Mission・Vision・原則](mission.md) / [MVP ロードマップ](roadmap.md)

## これは何か

evorch は Rust 製の **AI-native Agent Harness / Agent Workbench** である。OpenCode + oh-my-opencode（omo）で得られる高品質なマルチエージェント体験をベースに、prompt cache、provider routing、sandbox、可観測性、自己改善を一級機能として統合した development environment を目指す。

中核は **Headless Agent Kernel** で、GUI はその上に乗る。Agent Runtime と UI は独立しており、GUI は event stream を購読するだけである。

## 目標ユーザー

- 複数の AI agent を並行させながら、その挙動・cache・provider 状態を自分の目で確認したい開発者
- 単一の chat UI や固定 workflow では物足りず、agent の能力を runtime レベルで制御・拡張したい開発者
- 複数 provider / 複数 account を使い分け、cache 効率とコストを重視する運用者

## ユーザージャーニー（概要）

1. ユーザーが依頼を入力する（調査・実装・レビュー・質問など何でも）
2. Intent Gate が Execution Shape（Direct / Coordinated）を決定する
3. Coordinated なら Orchestrator が動的に agent topology を構築し、必要に応じて background agent を起動する
4. ユーザーは GUI 上で全 agent の status / role / model / provider / reasoning / tool execution / transcript / cache / usage を並列して観測する
5. Task 境界で compact が行われ、次の task に context を引き継ぐ
6. 不具合は runtime が検出し、自動で Issue 化される

## Agent 設計の出発点

omo の品質が高い理由は、単に「Agent の数が多い」ことではない。重要なのは、Agent ごとに責任・認知モード・情報源・権限・delegation 可否・出力契約・model family との相性を分離していることである。evorch はこの本質を取り込む（Role の capability boundary は [ADR 0002](../adr/0002-role-capability-boundaries.md)）。

## Orchestrator と delegation

Orchestrator は「何でもできる main agent」ではなく、**何を、誰に、どの順序で、どの程度まで任せるべきかを判断する agent** とする。実作業は Worker に任せる。

delegation の乱用を防ぐため、「複雑だから delegate」ではなく、delegation に具体的価値（DelegationValue: Expertise / Parallelism / ContextIsolation / IndependentReview / DifferentInformationSource / Scale）を要求する。Orchestrator が subagent を起動する場合、なぜこの delegation が必要かを内部的に説明可能であることを求める。

- 例: Explorer（local repository evidence）と Librarian（official docs / upstream evidence）は情報源が独立するため、並列化の価値がある。
- 一方、同じ context で同じことを2 agent に投げるだけなら原則不要。

## Non-goals

- **OpenCode の単なる代替ではない**: chat-first の coding agent の再実装は目指さない
- **固定 workflow の強制**: Explore→Plan→Execute→Review→Fix のような状態機械を中核にしない
- **Chat UI**: TUI / 単一ウィンドウのチャットに限定しない
- **特定ベンダー依存**: 特定モデル・provider・orchestration に依存しない
- **初版から全機能**: v0.1 は最小構成で始め、段階的に拡張する
- **prompt injection の根絶**: 既存 harness 同様、injection は「低減するが根除しない」ものと位置づける（[ADR 0008](../adr/0008-threat-model-phased-adoption.md)）

## 最終イメージ

> **複数の専門 Agent が並行して活動し、その状態・判断・cache・provider・tool execution を人間が常時観測できる、自己改善可能な Native Agent Workbench**

詳細は [機能領域別の設計の理由](../dev/design-rationale.md) と [architecture](../dev/architecture.md) を参照。
