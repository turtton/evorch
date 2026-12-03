# MVP Roadmap（v0.1 – v0.9）

[architecture](architecture.md) / [product overview](../product/overview.md)

最初から全機能を作らない。段階的に拡張する。

**ステータス（2026-09-18 queue-state 時点）**: 本ロードマップは v0.1 から v0.9 までを対象とし、全 wave（v0.1 – v0.9）の 68/68 unit が完了済み。

## v0.1 — 最小構成の動くもの

```text
Rust / Tokio / SQLite / egui + egui_dock prototype（ADR 0007）

Native Agent Runtime

Provider: OpenAI / Anthropic / OpenAI-compatible

Agents: Orchestrator / Explorer / Worker / Reviewer

Tools: read / edit / grep / shell / git diff

Security (ADR 0008 v0.1):
  sandbox + approval 二層分離
  credential 隔離（keychain 優先 / 0600 fallback）
  network egress 既定 deny
  制御マーカー エスケープ

Features:
  independent agent contexts
  background agent
  provider profile
  simple fallback
  event stream
  session persistence
  basic GUI panes
```

**成功基準**: Orchestrator が依頼を受け、Explorer/Worker/Reviewer を background 起動し、event stream が観測でき、GUI で複数 pane が表示され、session が SQLite に永続化される。

**v0.1.1 進捗（2026-08-30、PR #30）**: 製品 GUI（`evorch-gui`）が実 AgentRuntime へ wiring 済み。`EmptyAgentSource` は廃止され、runtime と EventPump が同一 `Arc<EventBus>` を共有する。`--demo` は外部 AI provider 不要の決定的 scripted session で、tasks pane に name/role/status/model の live 表示と Pending→Running→Done 遷移を確認できる（手順は `evorch-gui --help` に同梱）。残る v0.1 GUI 側の gap は文字内容レイアウトの automated 検証（headless screenshot 基盤が前提）と実 provider 配線時の routing 実装。

## v0.2 — 実装ループ内製化と GUI 再構成

grill `grill-v02-loop-foundation`（2026-09-02、11/11 accepted、`intents/evorch/interviews/grill-v02-loop-foundation.json`）で確定。`subagent-internalization`（2026-08-30）の messaging / workspace 計画を内包しつつ、loop 完結に必要な全層を v0.2 に確定する。

```text
Loop 基盤（packet 9 本）:
  v02-agent-messaging          reply / completion channel、transcript 永続、steering / wake
  v02-workspace-isolation      runtime 所有 worktree（evorch/task/<run-id>）、sandbox 内 git writable、project 許可ディレクトリ一体化
  v02-prompt-assembly          category→論理モデル config 結線、モデル別ベース最適化、preset / override 2層、
                               Orchestrator intent gate、provider/model fallback 区別（omo bug 非再現）
  v02-skill-loader             agentskills 仕様準拠（SKILL.md + bundled resources）、遅延ロード
  v02-project-rules            AGENTS.md ネスト closest wins、scoped rules、tool 実行後 synthetic 注入
  v02-context-compaction       75% 自動 + 手動、DCP 型 agent tool（cache 配慮の閾値調整）
  v02-provider-codex-subscription  ChatGPT Plus/Pro 経由 codex subscription（v0.3 から前倒し）
  v02-gui-workbench-restructure    t3code 基準レイアウト（左: project/thread、右: tabbed surfaces）、
                               Agents 一覧+drill-down+複数 pane 同時ライブ、最小 diff tab
  v02-orchestrator-loop        goal 固定、finish gate（composite gate + Reviewer 承認）、idle 駆動 continuation、
                               review 往復、停滞検知、人間 merge 承認のみ

既存 v0.2 seed（grill web-tools-v02 確定分）:
  NetworkGuard / web_search / web_fetch / OTel metrics exporter / OTel span exporter
```

**v0.2 進捗（2026-09-03、issue #55）**: OTel metrics exporter の slice ①（写像層＋OTLP metrics exporter）が landed。`crates/event-bus` に `event_bus::otel` module（写像層は常時 compile、SDK 接続は opt-in feature `otel-exporter`、既定 off）を追加し、`gen_ai.*` 標準属性＋`evorch.*` 拡張への写像・属性 whitelist 8 key の cardinality guard・golden fixture 検証・InMemory＋実 OTLP HTTP の二重 reader による最小 E2E を実装（詳細は ADR 0023 最終版）。`CacheStats`（hit/miss 系）は v0.3 以降送りを維持。残る v0.2 gap は slice ②（span exporter）のみとなった（後続の issue #57 で landed。次項）。

**v0.2 進捗（2026-09-03、issue #57）**: OTel span exporter の slice ②（写像層の span 化拡張＋OTLP span exporter）が landed。`crates/event-bus` の `event_bus::otel::span` に stateful span mapper（feature 非依存、opentelemetry 非参照）を追加し、内部 event から session / run / agent(`invoke_agent`) / request(`chat`) / tool(`execute_tool`) の 5 層 span tree を構築する（GenAI spans v1.37.0 pin）。run 相関のため `LifecycleEvent::AgentRunStarted` と provider / tool event の `run_id` フィールドを additive に schema 追加（schema_version=1 維持）し、runtime / providers / tools の boundary context（AgentInvocationContext / ObservationContext / ToolExecutionContext）で threading した（ObservationContext は wire 非搭載）。span attribute はソート済み whitelist 18 key の閉集合＋key 別閉 domain 検査＋raw-content denylist で規律化し、ID 系は span 層限定（metrics whitelist との非交差を guard で保証）。run sampling（決定的 FNV-1a、ratio 既定 1.0、子相続）と ADR 0012 hard limits（per-run in-flight 128／global 4096／window 10_000・60s／属性 32 件・16KiB・値 1KiB／lifetime 30min eviction／tombstone 4096）を admission 一箇所に実装し、写像不能事象は typed drop 10 種として記録する。SDK 接続層は feature `otel-exporter` の `OtelSpanEmitter`＋OTLP / InMemory tracer provider 構築関数（`/v1/traces` 手動 normalize、`SimpleSpanProcessor`＋`Sampler::AlwaysOn`、新規依存なし）。検証は手書き golden fixture 10 本＋cardinality guard span 5 本追加＋InMemory／loopback OTLP HTTP（POST `/v1/traces` 疎通 assert）の二重 reader span E2E＋runtime integration（実 provider wire 経由の run_id 相関）で、issue の AC1-7（委譲親子 = span 親子写像／semconv pin 明記／ID の span 保持と metrics 非載／raw 非含有／sampling＋hard limits 実効／golden＋CI cardinality guard 拡張／最小 OTLP E2E 1 本）を充足した。subscription wiring（EventBus→mapper→emitter の常駐配線）は ADR 0014 の config 有効化経路に属するため後続 slice に defer。これにより v0.2 seed の OTel export 面（metrics＋span）は揃った。

**成功基準**: evorch orchestrator が goal+contract 投入から worker 起動・実装・PR 作成・review 往復を経て人間 merge 承認まで GUI 起点で完走し（OpenCode / omo / herdr 非依存。GitHub / intent-cli 連携は shell tool 経由）、queue 済み v0.2 unit の後半 1-2 本を evorch 自身のループで消費できること（headless で再現可能）。

**v0.3 以降へ送り**: Librarian / Oracle role 追加、Role / Category separation の role 拡張面、Tree-sitter / LSP、ContentOrigin の web tools 外 generalization、provider affinity、cache metrics 単独項目（compaction / OTel で部分カバー。v0.2 slice ① で cache_read/cache_write の `gen_ai.token.type` 拡張値は出力済み、`CacheStats` の hit/miss 集計はこちらに残す）、github-copilot / anthropic-subscription provider（v0.3 計画維持）、diff / file tree 完全版。Planner / Multimodal の導入は v0.6 で正式化（下記「v0.6 以降の拡張 wave」を参照）。

## v0.3 — プロバイダ拡張と cache 高度化

```text
openai-codex subscription provider（ChatGPT Plus/Pro 経由）
github-copilot provider（device code OAuth。AI Credits 課金）
anthropic-subscription provider（Claude Pro/Max 経由）
cache-aware wait
agent-triggered compaction
OpenAI official compaction
```

**成功基準**: subscription 系 provider が profile として利用でき、cache-aware wait が長時間 command 中に cache TTL を維持し、agent 判断での compact が動作する。

## v0.4 — メモリとルーティング高度化

```text
Memory
Task boundary
multi-task sessions
advanced routing
provider health / cooldown
```

**成功基準**: task boundary を跨いで memory が反映され、provider health に基づく routing/cooldown が動作する。

## v0.5 — 自己改善

```text
Diagnostics
automatic Issue creation
self-improvement agent
semantic UI introspection
test harness instance
```

**成功基準**: runtime fault が DiagnosticBus に流れ、harness bug が自動 Issue 化され、semantic UI API 経由で agent が UI を検査・改善できる。

## v0.6 以降の拡張 wave（競合調査確定分）

2026-09-10 の外部ハーネス調査（opencode / oh-my-openagent / oh-my-pi / t3code / orca）と実装裏取りに基づく、既存 intent に未収だった採択項目の配置。詳細な設計・受け入れ基準は該当 ADR / feature overview / packet に集約する。

### Bundle A: コア GUI UX（v0.6）
- undo/redo 用 git snapshot の可視化・操作（working state の巻き戻し。非破壊）
- 画像添付 UI（composer にペースト/ドラッグ、thumbnail preview、送信）。`v05-image-attachment-ui` はこれに統合
- session tree / fork UI（複数 thread の親子・分岐の可視化と切替。transcript registry / event sourcing の既存基盤上に構築）
- keymap / theme のユーザー公開設定（runtime reload 可能な config、ADR 0014 準拠）
- slash command 拡張の最小機構（registry へ外部コマンドを追加可能にする。既存 `composer` 構造を拡張）

### Bundle B: 拡張基盤（v0.6）
- MCP client registry + permission scope（外部 MCP server の tool を runtime tool として登録。信頼境界は ADR 0008 準拠）
- LSP diagnostics feedback（compiler 診断を tool outcome / DiagnosticBus へ接続し、agent へ actionable に返す）
- 追加 role capability: Planner / Librarian / Oracle / Multimodal Looker（ADR 0002 の capability 行列へ追加。worker direct 置換ではなく Coordinated 実行時の専門分解用）
- compaction UX 可視化（cache transition / compaction reason / after-token を Diagnostics と transcript へ表示）
- model capability normalization（provider 側の差分を canonical model capability へ正規化し、routing / prompt assembly が参照）
- diagnostics v0.5 骨格（DiagnosticBus の event 契約と最小 collector。自動 Issue 化は後続）

### Bundle C': thread process ownership / multi-GUI 連携（v0.6）
- 新 ADR 0024: single-host の process-owner / claim モデル。GUI 複数起動時に thread ごとの owner を lease + generation で管理し、attach / handoff / shutdown warning を提供する。Raft 等の分散合意は採用しない

### Bundle D: memory / task boundary / persistent task system（v0.7）
- memory backend: SQLite append-only event ledger + projection（decision / constraint / lesson / failure_pattern）。LLM は提案のみ、promotion は deterministic gate
- post-run interview: run 終了後に worker / reviewer を quick model がヒアリングし、candidate lesson を evidence 紐付きで保存
- persistent task system: `blocks` / `blockedBy` を持つ durable task queue。同一 workspace を跨ぐ長期作業の依存関係を解決
- self-improvement loop: 観測のみ → 固定 arena → role matrix → prompt optimizer → online feedback の 5 段階。Phase 1–3 を先に実装
- 関連 ADR 0024: lease/generation による registry と handoff

### Bundle E2: team mode（opt-in、v0.7）

> **廃止済み（PR #1346）**: 以下は導入時の記録。現在は lane と `delegate` を使う。

- `ExecutionShape::Coordinated(DynamicTeam)` として実装。root coordinator + 最大 3 worker、capability role、atomic task claim / lease / heartbeat、append-only finding log、artifact ownership、failure recovery、可視化。固定 pipeline / 常時 verifier / 全文 broadcast / 自動 merge は採用しない
- 有効性は delegation value 明示時のみ。直接実行の代替にしない

### Bundle E4: role / model 適正評価 + arena mode（v0.7）
- 役割別評価（Orchestrator / Explorer / Worker / Reviewer / QA / tool use）
- 構成別 arena（同一 task / budget / timeout で model・prompt・routing・topology を比較）
- 評価 drive の prompt 自動最適化（hard gate → Pareto → pairwise。train/validation/holdout/redteam 分割、failure attribution、promotion gate）
- 関連: Bundle D の memory に evaluation trace を保存

### Bundle Browser: 埋め込みブラウザ（opt-in、v0.7）
- 既定: 外部 Playwright/Chromium プロセス + CDP screencast を egui の Browser pane へ JPEG フレームとして stream
- 将来: `cef-rs` OSR / `browser-relay` を feature flag で追加
- 2026-10-18 更新（[ADR 0034](../decisions/0034-browser-engine-split.md)）: agent の閲覧は外部 Chromium + CDP、`present` した HTML のプレビューと操作は CEF OSR に分ける。agent 用 tool は AX snapshot と ref による共通の層とする
- 2026-10-19 進捗（ADR 0034 A 段階 1）: `crates/browser` の `agent` module（`CdpTarget` / `PageAgent` / `AgentBrowser`）と `browser_*` tool 8 種を追加。Chromium 検出時のみ登録し、WebResearcher と会話 root Worker に公開。全通信を evorch の loopback proxy（DNS pinning・TLS のみ）経由にし、CDP Fetch と合わせて `web_fetch` と同じ guard に通す。GUI 観察 pane は段階 2
- 2026-10-19 進捗（ADR 0034 A 段階 2）: GUI に読み取り専用の **Agent browser** window を追加。`AgentBrowser::pages`（page 開閉の購読）と `AgentBrowser::screencast` で選択中 run の page だけを screencast し、`PageAgent::activity`（直近の操作・遮断した request）を重ねて表示する。run ごとの executor も親の agent browser を共有する。あわせて GUI Browser pane の起動 switch が `----` になり無視されていた不具合を修正
- 2026-10-19 進捗（ADR 0034 A 段階 3-1）: user 設定に `[tools.browser]`（`enabled` / `executable` / `max_pages` / `coordinate_actions`）を追加。`comment_checker` と同じく defaults と user/global ファイルからのみ読み、project・env・CLI では変えられない。`coordinate_actions = true` のときだけ座標クリックの `browser_click_at` を登録する。headless と run ごとの executor も設定に従う
- 2026-10-19 進捗（ADR 0034 A 段階 3-2）: `browser_navigate_back` / `browser_navigate_forward` / `browser_hover` / `browser_select_option` / `browser_handle_dialog` を追加。JS dialog は保留せず、alert は閉じ、confirm / prompt は agent が直前に `browser_handle_dialog` で答えた場合だけ accept し、既定は dismiss。あわせて同一文書内の遷移（`#` link）で click が戻らなくなる不具合を、main frame の load 開始・終了を数えて待つ方式で修正
- 2026-10-19 進捗（ADR 0034 A 段階 3-3）: `browser_upload_file`（`DOM.setFileInputFiles`）を追加。渡せるのは run の sandbox が読めるファイルだけで、`read` と同じ境界判定を symlink 解決後に行い、`unsandboxed` の逃げ道はなく、境界のない executor では拒否する。upload は毎回、送り先の origin・URL とファイル（workspace 相対パス・サイズ）を軽量モデルのレビューに通し、承認がなければ渡さない。32 MiB 超と secret guard が credential と判定したファイルも拒否する
- 2026-10-19 進捗（ADR 0034 A 段階 3-4）: 複数タブに対応。`--block-new-web-contents` をやめ、browser への 2 本目の CDP 接続で `Target.setAutoAttach`（`waitForDebuggerOnStart` / `flatten`）により新しいタブを止めたまま捕まえ、Fetch を有効にしてから再開するので、popup も最初の request から同じ guard と proxy を通る。popup は開いた page の run のタブ（`t1`, `t2`, ...）になり、`browser_tabs` / `browser_switch_tab` / `browser_close_tab` を追加。開いた操作の結果に "Tabs:" で知らせる。user 設定に `max_tabs`（run ごと、既定 4）を追加し、run の上限は `min(max_tabs, max_pages)`、`max_pages` は全 run のタブ数で、超えると最も古い他 run をタブごと閉じる。Agent browser window は選んだ run のアクティブなタブを追う。あわせて、chromiumoxide 自身の target 初期化（viewport・touch emulation）が非同期に走って click を取りこぼす race を、viewport emulation をやめて解消し、証明書エラーを無視していた設定も改めた。load 待ちは main frame の loaderId で判定する方式に変えた
- 2026-10-19 進捗（ADR 0034 A 段階 3-5）: `browser_wait_for` を追加。テキストの出現・消失、ref の出現・消失、in-flight の request が 0、URL の部分一致・変化を待ち、満たしたら outline を返す。条件は page event（isolated world の MutationObserver が binding で知らせる DOM 変更、Network domain の request 開始・終了、main frame の load・遷移）ごとに確かめ直す。上限は page event 1000 件で、event が来ない無反応のページには CDP request timeout と同じ 30 秒の時間上限をかける。諦めた場合は outline 付きの error result
- 2026-10-19 進捗（ADR 0034 A 段階 3-6）: `browser_snapshot` に `ref`（部分木の起点）と `depth`（深さ）を追加し、切った階層は「… N more lines deeper」の 1 行にまとめる。navigate・タブ切り替え以外の操作の結果は、前回読んだ outline からの差分（追加・削除・変更と、それを含む親の行）を既定にし、差分が outline の半分以上になるときは全体を返す。行は DOM node で対応づけ、ref（backend DOM node id）は要素がある限り変わらない。部分木でも差分でも、page に今ある要素の ref はすべて操作に使える
- 2026-10-23 更新（ADR 0034）: 利用者との相談で、手動の **Browser** window（URL の Navigate と CSS セレクタの Click、`browser.action` などの診断）を廃止した。HTML の操作は CEF のプレビューが担い、agent の閲覧は Agent browser が担うので、用途が残っていなかった。`crates/browser` の `BrowserSession` と診断の実装、その実 Chromium テストも削除した（診断コードは保存済みイベントのため残す）。**Agent browser** は浮動 window から、page を開いた run の会話にだけ出る dock の **Browser** タブ（subagent 領域）に移した。最後に browser tool を使った run を追い、`browser_*` の tool カードの **View** で開き直せる。閉じた page は最後のフレームを残す
- headless 実行の可視化: action log + 前後 screenshot + DOM diff。フォーカスは明示操作時のみ

### Bundle 却下（採用しない）
- Bundle C の常駐 server / OpenAPI SDK / CLI 拡張分（evorch は GUI-first、external SDK は scope 外）
- E1: 固定 leader/member team（ADR 0001 no-fixed-workflow に抵触）
- E3: computer-use 完全版（GUI 操作を自動化する広範なデスクトップ制御。scope 外）

## Open questions

- v0.1 の GUI は egui + egui_dock で基本 pane（agent / terminal / tasks）とする（ADR 0007 で確定）。Floem 評価用 prototype は必須ではなく任意の並行調査
- ~~v0.1 で用意する provider は OpenAI / Anthropic / OpenAI-compatible の3種で確定か~~ → 2026-08-29 確定（PR #13 で `ProviderClient` 3 実装としてコード化、ADR 0020）
- ~~Planner / Multimodal role の導入 version~~ → 2026-09-10 確定。v0.6 の Bundle B で Planner / Librarian / Oracle / Multimodal Looker を追加する
- 各 version のリリース基準（tag / ブランチ戦略）

（v0.2 追記・PR #74）orchestrator loop（goal→PR→review→merge 承認まで継続する durable loop）を crates/runtime/src/orchestration/ に内製化済み。self-dogfood（queued unit 1 本の実 loop 消費 evidence）は closeout 時義務として残存。
