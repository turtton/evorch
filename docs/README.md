# evorch documents

evorch is an AI-native agent harness and workbench written in Rust. This index lists the
documents in this directory.

## Product

- [Mission](product/mission.md): mission, vision, principles and glossary
- [Product overview](product/overview.md): what evorch is, target users, agent design, non-goals
- [Roadmap](product/roadmap.md): the v0.1 – v0.9 roadmap and its success criteria

## Using evorch

- [Configuration reference and evorch-core](config/evorch-core.md) (JSON Schema:
  [evorch-config-v3.schema.json](config/evorch-config-v3.schema.json))
- [Providers](providers.md) and the [model routing guide](model-routing-guide.md)
- [Conversation artifacts](conversation-artifacts.md),
  [conversation plans and goals](conversation-procedures.md) and
  [image generation](image-generation.md)
- [apply_patch](apply-patch.md) and the [post-edit comment checker](comment-checker.md)
- [Embedded browser](browser.md) and [external MCP servers](mcp.md)
- [Conversation index and reindexing](thread-index.md) and
  [storage maintenance](storage-maintenance.md)
- [Discord intake](discord.md) and [federation with a cluster core](federation.md)
- [CLI tools that stay outside the core](cli-offline-tools.md) and
  [updating evorch from the GUI](update.md)

## Decisions

Architecture decision records are in [adr/](adr/). They keep their original numbers; numbers
that are missing belong to removed ADRs.

- [0001](adr/0001-no-fixed-workflow.md) 固定 workflow を採用しない
- [0002](adr/0002-role-capability-boundaries.md) Role は capability boundary とし、prompt discipline ではなく権限で分離する
- [0003](adr/0003-cache-first-context-engine.md) Cache-first Context Engine
- [0004](adr/0004-provider-routing-separation.md) Provider Type / Profile / Logical Model / API Protocol の分離
- [0005](adr/0005-headless-kernel-and-gui-separation.md) Headless Agent Kernel と GUI の分離
- [0006](adr/0006-self-improvement-and-diagnostics.md) Harness 自身の診断と自己改善
- [0007](adr/0007-gui-framework-egui-first.md) GUI 第一候補を egui + egui_dock に、Floem を評価用 prototype に限定
- [0008](adr/0008-threat-model-phased-adoption.md) 脅威モデル — 対策の段階導入
- [0009](adr/0009-platform-linux-first-gui-only.md) v0.1 プラットフォーム Linux 先行・クライアント形態
- [0010](adr/0010-extension-architecture-v2-style.md) 拡張アーキテクチャ — OpenCode V2 型
- [0011](adr/0011-release-and-diagnostics-ops.md) リリース形態と Diagnostics Issue 化の運用方針
- [0012](adr/0012-metrics-architecture.md) 計測アーキテクチャ
- [0013](adr/0013-model-catalog.md) モデルカタログ — ハイブリッド4供給源
- [0014](adr/0014-config-architecture.md) 設定アーキテクチャ — TOML・マルチソース・versioned schema
- [0015](adr/0015-verification-two-layer.md) 検証運用 — CI mock 契約テスト + 定期実 API 検証の2層
- [0017](adr/0017-event-bus-transport.md) Event Bus の transport を in-process tokio broadcast に確定する
- [0019](adr/0019-runtime-reload-semantics.md) runtime reload セマンティクス
- [0020](adr/0020-canonical-message-normalization.md) canonical message 正規化と OpenAI / Anthropic / OpenAI-compatible 変換
- [0021](adr/0021-bwrap-linux-sandbox.md) Linux v0.1 sandbox 第一実装に bubblewrap（bwrap）を採用する
- [0022](adr/0022-parent-child-tree-addressing-and-nested-delegation.md) 親子限定ツリー addressing と can_delegate の Role capability 開放
- [0023](adr/0023-otel-attribute-conventions.md) OTel attribute 規約
- [0025](adr/0025-agent-experience-evaluation.md) エージェント環境の体験評価に基づく機能方向
- [0026](adr/0026-durable-execution-substrate.md) Durable execution substrate
- [0027](adr/0027-restore-contract.md) 復元契約と実行状態の分離
- [0028](adr/0028-thread-goals-and-completion-checks.md) 汎用thread goalと完了チェック
- [0029](adr/0029-conversation-artifacts.md) Conversationへの成果物提示（画像・HTMLモック）
- [0030](adr/0030-role-model-chains.md) ロール単位のモデルチェーンと同一モデルの経路プール
- [0031](adr/0031-remove-isolated-workspaces.md) isolated workspace とワークスペース snapshot を廃止する
- [0032](adr/0032-project-allowed-directories.md) プロジェクトの許可ディレクトリを runtime とエージェントに届ける
- [0033](adr/0033-file-tool-path-boundary.md) 直接のファイルツールに shell と同じ境界と昇格の経路を持たせる
- [0034](adr/0034-browser-engine-split.md) ブラウザ基盤を用途で分ける
- [0035](adr/0035-advisor-consultation-boundary.md) Oracle を相談専用 Advisor に改称する
- [0036](adr/0036-thread-replay-evaluation.md) thread の再実行と LLM 採点で agent 構成を評価する
- [0038](adr/0038-image-generation.md) 画像生成ツールと画像生成モデルの種別
- [0039](adr/0039-js-code-mode-tool.md) ツールを呼べる JS 実行環境（code mode）
- [0040](adr/0040-advisor-stuck-point-triggers.md) Advisor を行き詰まり時の相談役として起用条件を定める
- [0041](adr/0041-thread-context-reference.md) 他スレッドの会話を参照する（thread_search / thread_grep / thread_read）
- [0042](adr/0042-event-driven-waits.md) shell の poll と Orchestrator の wait を、出来事が起きるまで待つ方式にする
- [0043](adr/0043-pull-request-integration.md) スレッドに紐づいた PR の状態をハーネスが取得し、表示・通知・審査に使う
- [0044](adr/0044-lane-threads.md) lane を独立した Orchestrator thread として管理する
- [0045](adr/0045-single-core-and-client-protocol.md) コアを 1 プロセスにし、GUI・Web・CLI を共通 protocol のクライアントにする
- [0046](adr/0046-development-roles-and-review-rounds.md) 計画と実装を自己レビューし、実装の最終判定には対抗モデルを使う
- [0047](adr/0047-project-discord-integration.md) プロジェクトの Discord 新着を専用受付に通知し、読取りと返信を専用 tool に限る
- [0048](adr/0048-claude-subscription-agent-sdk.md) Claude サブスクリプションの推論を Claude Agent SDK に移し、tool の実行権限は evorch に残す
- [0049](adr/0049-project-discord-multi-source-intake.md) project の Discord 受付が複数の接続先を扱い、公開 thread を選んで購読する
- [0050](adr/0050-core-federation-for-cluster-lanes.md) Federate a cluster core with the local core to run lanes off the PC
- [0051](adr/0051-thread-read-only-directories.md) thread 単位の読み取り専用ディレクトリで、self-improvement の draft を調査 agent に読ませる

## Developing evorch

- [Developer documents](dev/README.md): the development environment, compatibility and
  verification records, measurements and design notes
- [Architecture](dev/architecture.md) and the [design rationale by area](dev/design-rationale.md)
- [Technology re-evaluation (2026-08)](dev/research/re-evaluation-2026-08.md)
- Clarifications: [cache policy 2026-09-17](dev/clarifications/cache-policy-2026-09-17.md),
  [2026-09-23](dev/clarifications/cache-policy-2026-09-23.md),
  [2026-10-03](dev/clarifications/cache-policy-2026-10-03.md),
  [durable execution vocabulary](dev/clarifications/durable-execution-vocabulary-2026-09-18.md),
  [open clarifications](dev/clarifications/open.md)
