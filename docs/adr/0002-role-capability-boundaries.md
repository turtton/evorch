# ADR 0002: Role は capability boundary とし、prompt discipline ではなく権限で分離する

## Status

Accepted

## Context

1 つの LLM に調べる・設計する・実装する・レビューする・修正するを全部やらせると、自分が一度選んだ案を正当化する方向へ寄りやすい。従来の「あなたは調査だけしてください」という prompt による制御は弱い。

## Decision

Role を personality ではなく capability boundary とする。

- Orchestrator / Explorer / Librarian / Oracle / Planner / Reviewer / Worker / Multimodal を分離する。
- runtime レベルで tool 権限を制限する。
  - Explorer: read / search allowed、write / edit / delegate denied、network optional
  - Librarian: read / search / network allowed、write / edit / delegate denied
  - Worker: workspace read-write、network denied by default
  - Orchestrator: delegate / read / grep / git_diff / compact / finish / web_fetch(network: OptIn) のみ。write / edit / apply_patch / arbitrary shell / git commit / web_search は持たせない。単一 URL 確認用途の fetch は許可するが、open-ended な検索は Librarian 専用とする
- 生成と独立レビューを別 context / 別 role にする（Planner → Reviewer、Worker → Reviewer）。
- web_fetch 開放の補足（2026-09-03 確定）: Orchestrator への fetch 提供は「小さな検証コストの delegation 往復」を削るためであり、`ContentOrigin::WebUntrusted` 型付けで untrusted 扱いを維持する。web_search は open-ended 調査の起点として Librarian 専用に据え置くことで capability discipline を保持する

## Consequences

- 自己正当化による品質低下を抑えられる。
- 2026-09-19 追記: 呼び出し単位の非隔離 shell エスカレーション（quick category モデルによる審査、人間へのフォールバックは opt-in）は審査済み sandbox 例外とし、role capability 行列は変更しない。
- Orchestrator が「何でも自分でやる」問題を capability 制限で防げる。
- 各 Role に対応する sandbox policy との整合が必要。

## Related

- [design-rationale: Orchestration](../dev/design-rationale.md#orchestration)
- [design-rationale: Tools and sandbox](../dev/design-rationale.md#tools-and-sandbox)
- [product/mission](../product/mission.md)
- [ADR 0022: 親子限定ツリー addressing と can_delegate の Role capability 開放](0022-parent-child-tree-addressing-and-nested-delegation.md) — `can_delegate` の適用範囲拡大（boundary 設計自体は不変）

## 2026-09-03 確定: Direct→Orchestrator escalation の capability 影響

- escalation は capability boundary を変更するものではなく、run の lifecycle 遷移。
- escalation 時に workspace を引き継ぐ場合、排他的制御で二重変更リスクを防ぐ。
- memo スキーマ（`EscalationMemo`）は ADR 0001 に記載の通り、構造化された handoff 情報を保持する。

## 2026-09-05 確定: Orchestrator capability へ web_fetch(OptIn) を追加し、web_search は Librarian 専用に据え置く

- `Role::Librarian` を crates/agents/src/role.rs に追加 (allowed_tools: read / grep / web_search / web_fetch、NetworkAccess::Allowed、can_delegate=false)。
- Orchestrator: allowed_tools に web_fetch を追加 (17 tools)、NetworkAccess を Denied → OptIn。web_search は非公開のまま。Explorer / Worker / Reviewer は不変 (両 web tool を拒否)。
- model-visible surface: `standard_tool_specs()` (crates/runtime/src/agent_loop/tool_calls.rs) に web_search / web_fetch を登録し、`ExecutionPolicy::filter_tool_specs` (layer-1 role filter) が非対称を適用する。
- production registry: `ToolExecutor::with_web_tools()` (WebSearch::keyless_default / WebFetch::new) を `AgentRuntime::production` / `production_with_project` / isolated workspace の executor 構築に配線。NetworkGuard 初期化失敗は `RuntimeError::NetworkGuard` として fail-closed に伝播する。`with_production_sandbox` は sandbox-only の sibling entry のまま。
- tripwire: web_search_network_gate.rs / web_fetch_network_gate.rs を非対称公開へ更新 (Librarian=両方許可 / Orchestrator=fetch のみ OptIn / Explorer・Worker・Reviewer=拒否)。Orchestrator の web_fetch は agent loop が network 権限ツールへ `judge_web_network_access` (role / per-tool / session の 3 層 AND) を適用し、session 層 (`RunConfig::network_access`、既定 Denied = ADR 0008 fail-closed) が OptIn のとき EventBus の `ApprovalRequested` / `ApprovalResolved` による承認を経てのみ executor に到達する。session Denied では executor 到達前に拒否される (ToolStarted なし)。
- 承認は loop 側の `ApprovalGate` が 1 回だけ発行する (production executor の ApprovalPolicy は allow_all のまま = per-tool 層は AutoAllow で二重 ask なし)。承認待ちは cancel を尊重し、300 秒で TimedOut → error result として run は継続する。承認相関キーは `{run_id}:{call_id}` に run スコープ化し、同一 EventBus 上の並列 run が他 run 宛ての `ApprovalResolved` を受け付けない (call_id は model 由来で run-local)。
- ContentOrigin::WebUntrusted は ToolExecutor が権限宣言から機械導出し fail-closed を維持 (回帰テスト追加)。
- sandbox 影響: Orchestrator の OptIn は explicit_opt_in=false では Unshared に解決され bwrap 挙動は不変。web tool は in-process reqwest で bwrap の外 (NetworkGuard が境界)。
- 未配線 (後続 slice): GUI からの `ApprovalResolved` 発行 UI と `network_access` 設定 surface (現状 GUI 起動の run は session Denied で fail-closed に拒否される)、delegate 系 meta-op への `network_access` 引数・親 run からの継承、Librarian の config フィールド / prompt baseline / `parse_role` / GUI 露出。

## 2026-09-23 確定: Librarian を WebResearcher に改称し、委譲先へ配線

- 外部の Web 情報を収集・検証する責務を名前で示すため、`Librarian` を `WebResearcher` に改称する。過去の本 ADR にある Librarian は同じロールの旧称。
- Rust のロール名は `Role::WebResearcher`、delegate と設定の識別子は `web_researcher`、設定バインディングは `[agents.roles.web_researcher]` とする。pre-v1 の方針に従い、旧設定キー・保存済みロール名の互換層は設けない。
- 調査ツールは `read` / `grep` / `web_search` / `web_fetch`。書き込み・編集・shell・再委譲は不可。全ロール共通の ledger / user question 操作は引き続き利用できる。
- delegate のロール解析・schema、設定のモデル解決、同梱の `role-webresearcher` 基準プロンプト、production prompt catalog、GUI のロール設定を接続する。Orchestrator の委譲案内に外部調査の担当として記載する。
- role capability の `NetworkAccess::Allowed` はネットワーク利用能力の上限を示す。実行時は per-tool と session の各層の判定も必要。WebResearcher への委譲だけは session を既定 `Allowed` とし、明示 `OptIn` が選択された場合は呼び出しごとの承認を要する。Orchestrator および他 run の既定 session は `Denied`。

## 2026-10-21 確定: Evaluator を追加する（ADR 0036）

- agent の振る舞いや構成の相談を受ける読み取り専用ロールとして `Role::Evaluator` を追加する。delegate と設定の識別子は `evaluator`、設定バインディングは `[agents.roles.evaluator]`、同梱の基準プロンプトは `role-evaluator`。
- ツールは `read` / `grep` と評価用の `eval_list_threads` / `eval_inspect_thread` / `eval_save_sample` / `eval_remove_sample` / `eval_start` / `eval_report` / `eval_apply_config`。書き込み・編集・shell・再委譲・Web は不可。全ロール共通の ledger / user question 操作は引き続き利用できる。
- 評価用ツールはユーザー DB と `<user config dir>/eval/` を読む host tool で、GUI プロセスが executor に登録し、run ごとの executor へ引き継ぐ。capability で Evaluator 以外には公開しない。サンプルの保存・解除は DB への書き込みとして `fs_write` を宣言し、副作用のあるツールとして並行実行しない。
- `eval_start` は `evorch eval run` の起動として `process_spawn` を、`eval_apply_config` はユーザー設定の書き込みとして `fs_write` を宣言する。`eval_apply_config` は実行前に tool 自身が承認ゲートでユーザーの承認を待ち、model はそれを省略できない。`eval_start` は承認を要さず、費用の見込みを Evaluator が会話で伝える。書き込めるのは設定保存処理が扱う `agents` / `routing` / 既存の `role_profiles.<name>` の同じ節に限る。
- Orchestrator は Evaluator へ委譲できる。headless 実行はユーザー DB を持たないため評価用ツールを登録しない。

## 2026-11-12 確定: Reviewer に shell を追加し、read-only 運用は指示で行う（PR #567）

- `Role::Reviewer` の許可ツールに `shell` を追加し、`read` / `grep` / `shell` / `git_diff` / `run_js` とする（全ロール共通の ledger / user question 操作は引き続き利用できる）。`write` / `edit` / `apply_patch` / `delegate` / `skill_load`・AgentRun 間メッセージ操作・Web ツールは持たせない。
- サンドボックスは変更せず、ワークスペースと許可ディレクトリ（allowed directories）を変更しない read-only 運用は技術的強制ではなく Reviewer の指示（`role-reviewer`）で求める。`shell` は差分・ログの確認と対象を絞ったテスト実行に限り、ファイルの編集、commit / checkout など Git 状態を変える操作、worktree の新規作成は行わず、生成物やログは `$TMPDIR` に置く。
- `shell` を持つため、既存の `ExecutionPolicy::allowed_access` の導出（[ADR 0032](0032-project-allowed-directories.md)）により通常の Reviewer の allowed directories は `ReadWrite` になる。
- 内部用途の Reviewer（`RunPurpose::ThreadGoalReview` / `LaneVerification` / `LessonReview`）は目的別のツール集合で上書きされ、`shell` は付かない。
- あわせて Reviewer の `plan-review` カテゴリを実装前の設計・計画レビュー（design and plan review）に拡張し、承認時は合意済み設計制約の一覧を返す。

> [ADR 0046](0046-development-roles-and-review-rounds.md) により一部改訂: Planner は自 run の scratch に限り計画・試作の書込みと実行ができ、計画改訂ごとの別 context 審査要件は緩和する一方、実装者と最終 Reviewer は分離する。

## 2026-12-02 確定: 読み取り専用のコード探索ツール `code_symbols` を追加する（PR #1255）

- 標準ツール `code_symbols` を追加する。Rust のみ対応し、`.rs` ファイルの宣言一覧（outline）と、ファイルまたはディレクトリ内の宣言名の完全一致検索を、`read` で確認できるパスと行範囲で返す。本文・参照解決・呼び出し関係・関連ファイルの順位付けは行わない。出現箇所の検索は `grep`、原文は `read` が担う。
- `Permissions::read_only()` の探索ツールで、`grep` と同じ 8 role に許可する: Orchestrator / Explorer / Worker / Reviewer / WebResearcher / Planner / Advisor / Evaluator。`read` のみの MultimodalLooker には許可しない。
- 目的別の Reviewer のうち `ThreadGoalReview` / `LaneVerification` は `grep` と同様に許可する。`LessonExtract` / `LessonReview` の専用ツール集合は拡張しない。
- ファイル境界は `read` / `grep` と同じ扱い（ADR 0033）。`sandbox_access` / `justification` を持ち、benchmark では workspace 固定とする。宣言一覧は本文を読んだ証拠ではないため `FileAccess::Read` を発行しない。`run_js` からは呼べない。
- role と approval policy は緩めない。標準 catalog に 1 件増えるため、ツール定義の追加は cache の 1 要求限りの tools-only 境界として扱う（AGENTS.md の cache correctness gate）。
