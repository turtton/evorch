# Feature: Agent Runtime Kernel

[features 一覧](../) / [orchestration](../orchestration/overview.md) / [architecture](../../technology/architecture.md)

## 概要

Harness の中心は **Headless Agent Kernel** とする。GUI はその上に乗るだけで、Agent Runtime と UI は独立させる。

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

各 AgentRun は独立 context を持ち、Tokio task として動作する。

## 要件

- **汎用goalの完了境界（2026-10-04）**: keep-alive runのターン終了と`finish`の両方で自己確認を行い、任意の独立reviewを含めて同じ依頼の完遂を保証する。履歴・累積予算・安定したtool schemaを維持し、Stopやchecks Pauseで失効した確認結果を拒否する。永続状態の復元から旧権限で自動起動しない。[ADR 0028](../../decisions/0028-thread-goals-and-completion-checks.md)参照。
- AgentRun 構造: id / role / category / skills / route / context / policy を持つ
- Runtime 内部は event-driven とする（Started / MessageDelta / ReasoningDelta / ToolStarted / ToolCompleted / Delegated / BackgroundTaskStarted / BackgroundTaskCompleted / Usage / CacheStats / ProviderFallback / Completed / Failed）
- GUI は Event Stream を購読する。UI と runtime が密結合しない
- background agent を一級機能とする（delegate（`background: bool` で背景起動を切替、既定 false は完了を待つ同期実行）/ send_message / wait / cancel）
- **出来事まで待つ待機（2026-10-27）**: Orchestrator の `wait` と shell の `poll` は待機時間の上限を持たず、子の完了・未通知の質問・メッセージ・入力など、何かが起きたときだけ戻る。`wait` は届いたメッセージを結果に含め、待機時間は実行時間の予算に数えない。何も新しくない即時の戻りはループ検出の対象に残す。[ADR 0042](../../decisions/0042-event-driven-waits.md)参照。
- Session より下に Task 境界を持ち、1 conversation = 1 task に固定しない長寿命 workspace とする

## v0.1 role 実行 runtime の実装確定（2026-08-30）

`crates/agents/`（Role / RoleCapabilities / NetworkAccess・ADR 0002 capability 行列を `Role::capabilities()` にコード化）と `crates/runtime/`（AgentRun の 5 相状態遷移 Pending/Running/Waiting/Done/Error を EventBus へ event-sourced で emit）がコード確定（PR #16、issue #7）。要点:

- **capability 強制**: runtime は `RoleCapabilities` のみを消費し `Role` にマッチしない。Librarian / Advisor（旧 Oracle、ADR 0035） 追加は Role 定義 + capability 表の追加だけ（v0.2）
- **independent context**: `AgentContext` は run タスク専有で、複数 AgentRun が同時並行動作
- **background agent**: `delegate`（`background: true`）/ `send_message` / `wait` / `cancel` を `BackgroundTaskStarted` / `Completed` / `Cancelled` イベントで観測（GUI 非依存）
- **routing 委譲境界**: `AgentModel` trait が role → model routing の境界。v01-routing-profiles（実装中）が本 trait を実装する
- **orchestrator meta 操作**: 委譲系操作は ToolUse dispatch として runtime 内で処理

v0.2 で messaging op 再編と workspace 隔離を予定している。後述の「v0.2 計画」節を参照。

## v0.2 計画: メッセージング再編と workspace 隔離（grill subagent-internalization 確定、2026-08-30）

oh-my-pi（can1357/oh-my-pi、commit 51f0380 調査）の設計をベースに、evorch の event sourcing（ADR 0018）・親子ツリー topology・Linux-first sandbox（ADR 0021/0009）へ合わせて改修して取り込む。以下は v0.2 ターゲットの計画であり、現行 v0.1 実装との gap を明示する。宛先規則（親子限定ツリー addressing）と `can_delegate` の Role capability 開放の決定自体は [ADR 0022](../../decisions/0022-parent-child-tree-addressing-and-nested-delegation.md) を参照。

### messaging op 再編（`crates/runtime/src/meta.rs`）

- `send`: fire-and-forget。相手の応答や完了を待たない（返信の場合は相関用に `reply_to` を指定）
- `wait`: イベント待機。メッセージ・返信、質問・回答、ホスト入力、lane、親の終了、shell 完了などを待つ（PR #630 で旧 `wait_reply` を廃止し `wait` へ一本化）
- `inbox`: 未読メッセージの pull 参照

現行 `send_message` は送信後に相手 run の完了を待つ同期寄りの形であり、この構成に再編する。宛先検証は delegation tree の親子関係で行う（ADR 0022）。

### 配送语义

- 相手が busy の場合、sender が親なら steering（実行中の turn に注入）、sender が親でなければ aside（step boundary まで保留）。親子ツリー規則と整合する注入 policy
- 相手が Waiting / idle なら wake
- parked（session 解放済み）なら DM で revive
- 完了通知と mid-run relay の channel を分離する: `AgentMessage` イベントを `BackgroundTaskCompleted` / finish 結果の経路から独立させる（`crates/event-bus` 拡張）

ADR 0018（SQLite event sourcing）上に置くため、oh-my-pi の cap 100 非 durable mailbox と異なり、メッセージの durable 化・監査・再送制御が構造的に可能。

### RunConfig.workspace_mode と git worktree backend（`crates/runtime/src/run.rs`）

> 2026-10-13: `workspace_mode` と runtime 所有の worktree は [ADR 0031](../../decisions/0031-remove-isolated-workspaces.md) で廃止を決め、2026-10-14 に削除した。以下は当時の計画として残す。

- `workspace_mode = shared`: 親と同じ cwd で動作（現行相当）
- `workspace_mode = isolated`: runtime が委譲時に git worktree を作成し run の cwd として绑定。bwrap fs sandbox（ADR 0021/0009、Linux-first）と組み合わせ、worktree を rw、それ以外を policy 通りに mount する
- worktree の作成・破棄・merge は harness（evorch runtime）が所有する
- merge mode: `patch`（差分を .patch artifact として親へ返す）と `branch`（`evorch/task/<run-id>` branch に commit し親が merge/cherry-pick）を両サポート。branch が既定（herdr-opencode-loop の実運用が branch + PR フローのため整合）
- 並列 worker が同一 checkout を触る競合をツール側で防げるようになる

### parked 状態

AgentRunPhase に parked 相当の状態（または Done + revive 経路）を追加し、session を解放した agent が DM で revive できるようにする。

**スコープ修正（grill grill-v02-loop-foundation Q2、2026-09-02）**: 厳密な revive（会話・tool 状態のスナップショット復元を含む durable inbox）は v0.3 送りとする。v0.2 では AgentMessage（send / reply / steering）を Event Bus イベントとして transcript 永続化（message repo 既存）し、run crash 時は親が新規 run を起動して transcript から文脈を再構成する運用とする。durable 化・監査基盤（ADR 0018 event sourcing）の上に置く構造は維持。

**実装確定（issue #47、PR #48、2026-09-02、PR #630 で wait_reply 廃止・wait 一本化）**: 上記 messaging op 再編が runtime/event-bus/storage に実装済み。envelope は `crates/event-bus/src/event.rs` の `AgentMessage`（message_id / sender_run_id / recipient_run_id / kind（send/reply/steering）/ content / reply_to 任意 / disposition）で、serialization は `EventKind::AgentMessage` として lifecycle event とは別種。配送 core は `crates/runtime/src/mailbox.rs`（fire-and-forget send、wait によるイベント駆動のメッセージ・返信受信、inbox は未観測完了通知やキューの配送順 pull・提示により既読化）。親子限定 addressing（ADR 0022）は meta / runtime 両層で全入口強制、sibling・無関係 run・自己宛は fail-closed。steering（親→Running 宛に進行中 turn 注入）/ aside（非親→step boundary まで保留）/ wake（Waiting 宛を Running へ）は agent loop 内で実装済み。永続化は Event Bus → storage bridge → `agent_messages_by_session` 読取 API（順序 / sender / recipient / correlation の復元可）。crash 復旧は親が新規 run を起動して transcript から文脈を再構成する方式で実装・検証済み（厳密 revive は引き続き v0.3）。meta op 面は `meta/messaging.rs` へ再編（旧 `send_message` は fire-and-forget alias 化）。既存 delegate / wait / cancel / orchestration consumer と `orchestrator_demo` の回帰は無差異。

### loop 基盤の関連 packet 索引（grill grill-v02-loop-foundation、2026-09-02）

本 feature（kernel）の v0.2 計画は messaging / workspace / parked が対象。loop 完結に必要な残り層は別 packet が担う（詳細は `technology/mvp-roadmap.md` v0.2 節と各 packet）: `v02-prompt-assembly`（category routing + モデル別最適化 + preset/override 2層 + intent gate）、`v02-skill-loader`（agentskills 準拠）、`v02-project-rules`（AGENTS.md ネスト + tool 後注入）、`v02-context-compaction`（75% 自動 + 手動 + DCP 型）、`v02-orchestrator-loop`（goal 固定 + finish gate + continuation）。

### 参照

oh-my-pi（can1357/oh-my-pi）の参照は commit 51f0380 の調査に基づく。参照ファイル: `registry/agent-lifecycle.ts`（idle → parked → revive）、`registry/agent-tree.ts`、`irc/bus.ts`（mailbox + waiter + delivery receipt）、`session/irc-bridge.ts`（steer / aside）、`task/engine.ts`、`config/agents-config.ts`、`messaging.ts`、`projections/pipeline.ts`。

## v0.2 prompt assembly の runtime seam 実装確定（issue #49、PR #50、2026-09-02）

- `AgentRuntime::with_system_prompts(Arc<SystemPromptCatalog>)` / `with_config_prompts(&CatalogBuildInput)` で catalog を接続。`build_catalog` は `config::resolve_prompt_sources` を先行呼出し fail-closed（`PromptCompositionError{PresetResolution,Catalog}`、Display は name/path/key のみで本文・credential を含まない）とし、Ok 時のみ runtime に接続。
- agent_loop は `AgentContext::new` 直後・push_user 前に `push_system`（Role::System 単一 Text）を run 開始時 1 回のみ挿入（Stable Prefix、全ターン byte-identical）。catalog 未接続時は v0.1 動作（User 先頭）を維持。
- `RunConfig.category: Option<String>`、delegate args の category は固定 6 種で検証（`parse_category`、未知は model call 前に拒否）。委譲 meta op は単一 `delegate` tool に統合済みで、`role` は optional（既定 worker）、`background: bool`（既定 false は完了を待つ同期実行、true は run_id を即返す背景起動）、`interactive: true` は `background: true` を必須とする。

## v0.2 workspace 隔離の実装確定（issue #51、PR #52、2026-09-02）

> 2026-10-14: この節の isolated mode、`MergeMode`、worktree manager、worktree 用の mount policy は [ADR 0031](../../decisions/0031-remove-isolated-workspaces.md) ③ で削除した。すべての run はプロジェクトルートで動く。`SandboxFactory` と mount の構造体（`WorkspaceMounts` に改名）は run ごとの sandbox の組み立てに残る。以下は当時の記録として残す。

- `RunConfig.workspace_mode` は typed enum（`Shared` 既定で既存呼出し互換 / `Isolated`）。`MergeMode::Branch` 既定（branch が deliverable）で serde 未知値は fail-closed。
- isolated run は runtime 所有の worktree manager（`crates/runtime/src/workspace.rs`）が `<repo>/.agents/evorch/worktrees/<run-id>` に worktree + branch `evorch/task/<run-id>` を作成。branch・worktree path の pre-existing 衝突は fail-closed で拒否、作成途中失敗は自前作成物のみ stages rollback し、user の既存 branch / worktree は決して触らない。
- mount policy は最小権限: worktree root が新 workspace_root、git common dir は ro overlay、`worktrees/<name>` / `objects` / `refs/heads` / `logs` のみ rw。`packed-refs` は rewrite を要するため意図的に writable にしない。承認拒否 / capability deny の tool call は process を起動せず、writable `.git` が権限昇格経路にならないことを test で固定。
- runtime wiring は fail-closed `SandboxFactory` seam + run ごとの executor 差替で実装し、`run_agent` tail で worktree を決定的に cleanup。branch は merge deliverable として cleanup 後も保持する。`AgentInspection.workspace` で branch / path を観測可能。
- panic 時の cleanup 抜け（Drop-guard 化）と refs/heads rw 範囲の絞込みは将来検討事項。

## v0.2 skill loader の実装確定（issue #53、PR #54、2026-09-02）

- agentskills 仕様準拠の skill loader が `crates/runtime/src/skill/`（frontmatter.rs 16-rule 検証 / resource.rs 一段相対参照制限 / discovery.rs repo・user 2 スコープ / registry.rs progressive disclosure）と `crates/runtime/src/meta/skills.rs`（skill_load meta op）に実装済み
- 2 スコープ発見: repo scope `<repo_root>/.agents/evorch/skills/`、user scope `<user_config_dir>/skills/`（`crates/config/src/load.rs` の `user_config_dir` を pub 化）。同名 skill は repo が user に shadow し、shadowing は `FaultEvent::SkillDiagnostic{kind: Shadowed}` で観測可能
- progressive disclosure: run 開始時は name+description metadata のみ prompt assembly に露出（本文非 materialize）。第 2 段は skill_load で SKILL.md 本文返却、第 3 段は resource 指定でのみ読み込み
- skill-load surface は **meta op `skill_load`** として確定（ToolExecutor tool 案を却下: register が `&mut self` 要求 + Isolated 子 run が executor を再生成して custom tool が消失する 2 点の硬い根拠）
- role gate は RoleCapabilities で Orchestrator / Worker のみ許可、Explorer / Reviewer は `CapabilityDenied`（authorize-before-dispatch で検証済み）
- 委譲時 `load_skills` 相当は `crates/runtime/src/meta/delegation.rs` で子 run prompt assembly への単一 System メッセージ注入として実装（spawn 前に存在検証）
- YAML frontmatter 解析依存は serde_yaml_ng 0.10 を採用（実ビルド確認済み。fallback 候補は serde-norway → serde_yaml）
- Config schema 拡張は意図的に不採用（deny_unknown_fields 維持）。発見失敗 / 検証違反は `FaultEvent::SkillDiagnostic{kind, skill, scope, detail}` + SkillDiagnosticKind{DiscoveryError, ValidationError, Shadowed} で静かにしない（ADR 0010）

## v0.2 project rules 注入の実装確定（issue #61、PR #62、2026-09-04）

- 実装位置: `crates/runtime/src/rules/`（session.rs / source.rs / types.rs / budget.rs / loader 系）+ runtime run bootstrap 接続
- startup注入: root AGENTS.md + user scope always-apply rules のみを単一 synthetic System message として prompt assembly seam 経由で注入（model-visible のみ、ToolResult・disk・event payload 不変）
- post-tool hook: 成功した read / edit / grep 実行後に対象ファイルの最寄り rules を発見（対象 dir → root の nested AGENTS.md chain を root→deep closest-wins で全件、`.omo/rules` / `.claude/rules` / `.cursor/rules` / `.github/instructions` 4 scoped rules dir の alwaysApply/glob 解決、安定 union+dedup、batch 1 件あたり1 回注入、shell/失敗/拒否は非 trigger）
- trust gate: ADR 0008 の trust-before-load で未承認 project の AGENTS.md / scoped rules は一切 load しない
- dynamic truncation: budget 超過時に closest 優先・UTF-8 境界安全な byte-prefix 切詰め + `truncate` marker
- Reviewer Gate 検出済み修正: render/api の header/marker への未エスケープ rel_path 混入（`<system-reminder>` directory 経由の制御構文注入を防ぐ escape 強制、RED→GREEN 回帰 4 件）
- 制御構文・制御マーカー類を含む rules コンテンツは既存 sanitize/escape 経路で保護（挿入は model-visible System のみ）

## v0.2 context compaction の実装確定（issue #63、PR #64、2026-09-04）

- 実装位置: `crates/runtime/src/compaction/`（mod / policy / estimator / cut / summary）。発火は usage ratio ≥ 75%（既定、config `[compaction] threshold`）で turn boundary に一度だけ。手動 compact と agent compact tool は同一 engine・`CompactionReason` 分離
- 構成: checkpoint + visible_messages 射影で provider request は checkpoint+recent のみ（raw rows 前後不変・監査可能）。summary 失敗は atomicity（部分置換なし）。estimator は model-visible token 推定で cut-point は open tool pair を切断しない（tool pair 不変条件）
- 永続化・監査: `CompactionEvent`（event-bus variant、storage / otel / gui / sandbox へ no-op mapping、後方互換）で replay で切替追跡可能。storage `repo/event` へイベント append
- prompt seam 経由で cache-aware policy（`[compaction]` 設定・summarizer 種別）を system prompt に注入
- 実行ガード: 試行予算・自動トリガの ratchet・手動 compact の in-flight 拒否・cooldown/hysteresis・diagnostics（security 審査 4 findings 修正済み）
- 検証: 長期 session fixture（replay→自動 compaction→Done 継続、summary/tail/AGENT_MESSAGE 含有）・audit byte-proof・失敗原子性・新境界意味論

## v0.3 provider composition root の実装確定（issue #79、PR #80、2026-09-05）

- composition root は `routing::compose_providers`（config → profile 検証 → factory で client 構築 → env 認証解決 → ModelCatalog へ model 登録 → Router 構築）と `runtime::compose_runtime`（ModelSource / WorkspaceSeam / RoutedModel の注入 seam。GUI demo/non-demo・headless(`evorch run`)・test の 3 経路で同一構成）の 2 層。注入 seam は AgentModel
- openai-compatible 最終 schema: `[providers.<name>] type = "openai-compatible"` + `base_url` / `api_key_env` / `models` / `default_model`（`api_protocol` 省略時は openai-completions 自動既定）。mirror deserializer で deny_unknown_fields を維持
- credential 受け口は `api_key_env` が指す環境変数のみ。平文 key や keyring 参照は fail-closed 拒否
- headless 実 run E2E は 127.0.0.1 recording mock 方式で、goal → worker → edit tool → 応答テキストの MessageDelta 発行までを検証
- CI 安定化（同 PR 同梱）: WorkspaceSeam::with_factory による test 用 seam 注入、goal 結合 race の決定論化（GoalCreated 待機）、worktree branch 解放 race の有限 retry（100×100ms）

## v0.3 run_id attribution の実装確定（issue #85/#78、PR #86、2026-09-06）

- run_id attribution の確定方式: MessageDelta/ReasoningDelta への `#[serde(default)] run_id: Option<String>` additive 拡張（ToolStarted/ToolCompleted 先例準拠、SCHEMA_VERSION=1 維持、skip_serializing_if なし）。emit 側は `Some(self.task.run_id.to_string())`（runtime/agent_loop.rs）
- 並行 run streaming の配送保証: payload の run_id が唯一の帰属根拠。GUI TranscriptRegistry::route は Some→[Thread, Run(id)] / None→[Thread] のみ。frame.rs の単一 Running 推測ミラーは run_id: None の legacy delta 限定に縮小（二重適用防止）
- otel / storage への追従: otel は Message variant 全体を従来どおり非写像（run_id 付きでも lock テスト済み）。storage は EventKind 全体を JSON payload 保存のため schema migration 不要、projection は run_id を無視して蓄積、SecretGuard は run_id をスキャンしない（内部生成識別子）
- follow-up 候補: ReasoningDelta の production emit 経路新設（現状 runtime は Reasoning を bus event 化しない）、frame.rs legacy mirror（run_id: None 向け）の将来的撤去

## v0.3 streaming mock + burst 検証の実装確定（issue #89、PR #90、2026-09-06）

- streaming mock は新規 crate crates/mock-openai（lib のみ、std+serde_json で外部依存ゼロ）。ScriptedResponse::text_stream/tool_call が OpenAI wire 形式の SSE frame 列を生成し、StreamingMockOpenAi が std-TCP HTTP/1.1 server として script を FIFO 消費・request 記録（path/authorization/body/stream flag）。body["stream"]==true なら SSE（FramePerWrite/WholeBody 両モード）、それ以外なら JSON（dual-mode）
- 消費側検証: mock crate の client contract テスト（providers の実 client で SSE 検証）+ runtime E2E（compose_runtime 経由の complete()/JSON 経路、実 edit tool 完走）
- burst 検証: EventBus(容量 8192)→EventPump→WorkbenchState へ 1500 events/tick × 20 ticks（計 30,000 MessageDelta、2 run 交互）で drop/lag ゼロ、run 別順序と連結本文の完全一致。計測 508,075 events/sec、tick latency p50 1.925ms / max 2.632ms（bus→pump drain のみ）
- ボトルネック所見: 現在の runtime agent run は provider SSE を使わず complete() 一発（stream:false）。per-token streaming を GUI に届けるには AgentModel trait の stream 対応 + agent_loop の delta 中継が別途必要。event-bus→GUI 経路は 30k events/60ms を処理可能。主な drop リスクは broadcast 容量超過時の Lagged（EventPump が無視）+ GUI frame 停止時の受信停滞

## v0.3 follow-up cleanups の実装確定（issue #96、PR #97、2026-09-06）

- ReasoningDelta production emit: agent_loop が非空 Reasoning ブロックを ReasoningDelta（run_id: Some）として emit（PR #86 規約整合）。GUI 実配線到達テスト（reasoning_stream_wiring.rs）
- frame.rs legacy mirror 撤去: run_id:None delta は TranscriptRegistry 層で drop + tracing::warn（ルーティング権威の単一化、payload run_id 帰属経路のみ）
- agents グリッド列幅自動フィット: theme tokens AGENTS_COL_MIN=56/AGENTS_COL_MAX=160/CELL_PAD_X=8、可視 clip 幅基準 fit_columns + truncate。列幅測定は available_width ではなく min(clip_rect.width()) を使う（dock 非有界幅の落とし穴）

## 受け入れ基準

- AgentRun を Tokio task として起動・停止でき、各 run が独立 context を持つこと
- event stream が外部から購読でき、GUI 無しに runtime の挙動を観測できること
- background agent の起動・完了・キャンセルが event として観測できること

## Related decisions

- [ADR 0001: 固定 workflow を採用しない](../../decisions/0001-no-fixed-workflow.md)
- [ADR 0005: Headless Agent Kernel と GUI の分離](../../decisions/0005-headless-kernel-and-gui-separation.md)
- [ADR 0006: Harness 自身の診断と自己改善](../../decisions/0006-self-improvement-and-diagnostics.md)
- [ADR 0022: 親子限定ツリー addressing と can_delegate の Role capability 開放](../../decisions/0022-parent-child-tree-addressing-and-nested-delegation.md)
- [ADR 0031: isolated workspace とワークスペース snapshot を廃止する](../../decisions/0031-remove-isolated-workspaces.md)

## Open questions

- AgentRun の最大同時起動数の既定値
- Task boundary を自動検出するか、明示的なコマンドのみにするか
- 最大委譲深度の確定値（ADR 0022 では推奨 2–3。実装時に確定）
- parked run の状態保持方針（revive 可能な期限・event stream 上の扱い）
