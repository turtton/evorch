# Design rationale by area

This note keeps, for each area of evorch, the product policies and design reasons from the former
per-area feature overviews that are not recorded in an ADR. Specifications and implementation
records that the code or other documents already describe were removed; they remain in the git
history. Decisions are in the [ADRs](../adr/), and the overall product direction is in the
[product overview](../product/overview.md) and the [mission](../product/mission.md).

## Agent runtime kernel

- background agent を一級機能とする（`delegate`（`background: bool` で背景起動を切替、既定 false は完了を待つ同期実行）/ `send_message` / `wait` / `cancel`）。
- Session より下に Task 境界を持ち、1 conversation = 1 task に固定しない長寿命 workspace とする。
- メッセージングは oh-my-pi（can1357/oh-my-pi、commit 51f0380 調査）の設計をベースに、evorch の event sourcing・親子ツリー topology・Linux-first sandbox（ADR 0021/0009）へ合わせて改修して取り込む。宛先規則は [ADR 0022](../adr/0022-parent-child-tree-addressing-and-nested-delegation.md)。
- SQLite event sourcing 上に置くため、oh-my-pi の cap 100 非 durable mailbox と異なり、メッセージの durable 化・監査・再送制御が構造的に可能。
- Project rules: an uncommitted `AGENTS.local.md` in the project root is read right after `AGENTS.md` (heading `## rules: AGENTS.local.md`) under the same trust gate, root-escape/symlink checks and injection budget; a missing file changes nothing (`crates/runtime/src/rules/api.rs`).

関連: [ADR 0001](../adr/0001-no-fixed-workflow.md)、[ADR 0005](../adr/0005-headless-kernel-and-gui-separation.md)、[ADR 0022](../adr/0022-parent-child-tree-addressing-and-nested-delegation.md)、[ADR 0028](../adr/0028-thread-goals-and-completion-checks.md)、[ADR 0042](../adr/0042-event-driven-waits.md)

## Orchestration

- workflow は固定しない。Agent の責任・認知モード・権限・実行ポリシーを固定し、Orchestrator が依頼に応じて動的に topology を構築する（[ADR 0001](../adr/0001-no-fixed-workflow.md)）。Orchestrator の役割と delegation の価値の考え方は [product overview](../product/overview.md#orchestrator-and-delegation) を参照。
- 通常会話からの PR マージ（2026-10-03）: マージまで依頼された agent は、既存の sandbox と権限昇格審査を使ってマージを実行できる。GUI 専用承認を追加の必須条件にしない。
  - 認可の根拠は実ユーザーの依頼・追加指示・回答である。agent が書いた委譲指示や実行理由、project rules だけでマージ権限を増やしてはならない。
  - agent は依頼された PR の head に対する CI 成功を確認し、その SHA を `--match-head-commit` に指定してマージする。通常 shell の昇格 reviewer 自体が GitHub の CI や PR head を取得・保証する仕様ではない。
- モデル shell に、プログラム名による拒否の一覧は置かない（2026-10-22）。モデル shell のコマンドは、ほかのコマンドと同じく sandbox と権限昇格の審査だけに従う。

関連: [ADR 0001](../adr/0001-no-fixed-workflow.md)、[ADR 0002](../adr/0002-role-capability-boundaries.md)、[ADR 0022](../adr/0022-parent-child-tree-addressing-and-nested-delegation.md)、[ADR 0028](../adr/0028-thread-goals-and-completion-checks.md)、[ADR 0029](../adr/0029-conversation-artifacts.md)、[ADR 0031](../adr/0031-remove-isolated-workspaces.md)、[ADR 0036](../adr/0036-thread-replay-evaluation.md)

## Provider routing

- Provider は Agent Runtime と完全に分離する。Agent SDK を中心に据えず、Claude / OpenAI / ChatGPT Codex / GitHub Copilot 等を普通の Model Provider として扱う。pi と同様に Provider ≠ API Protocol とする。
- provider attempt の観測イベントの失敗 payload には、診断情報（レスポンス本文・credential）を意図的に含めない（bus/storage に流れるため）。

関連: [ADR 0003](../adr/0003-cache-first-context-engine.md)、[ADR 0004](../adr/0004-provider-routing-separation.md)、[ADR 0013](../adr/0013-model-catalog.md)、[ADR 0020](../adr/0020-canonical-message-normalization.md)、[ADR 0030](../adr/0030-role-model-chains.md)、[サブスクリプション系 provider の再評価](research/re-evaluation-2026-08.md)

## Context engine

- Prompt cache hit rate は後付け optimization ではなく、Runtime correctness の一部として設計する。pi のような高い cache hit rate を狙う。cache は billing metric ではなく runtime health metric。
- Cache-aware wait: tool call 自体を cache TTL より長く block させない（Senpi の cache-aware wait を runtime primitive にする）。
- Memory は、cache を壊さないため session 途中で stable prefix に挿入せず、次の task boundary から利用する（Relevant Memory Retrieval → Memory Snapshot → Stable Prefix）。

関連: [ADR 0003](../adr/0003-cache-first-context-engine.md)、[ADR 0004](../adr/0004-provider-routing-separation.md)、[ADR 0030](../adr/0030-role-model-chains.md)、[ADR 0032](../adr/0032-project-allowed-directories.md)、cache 方針の補足（[2026-09-17](clarifications/cache-policy-2026-09-17.md)、[2026-09-23](clarifications/cache-policy-2026-09-23.md)、[2026-10-03](clarifications/cache-policy-2026-10-03.md)）

## GUI workbench

- TUI に限定しない。目標は **IDE / Workbench 的な Native GUI** で、Qt の Dock Widget のように各機能を自由に配置できること。Panel は left / right / bottom / tabs / floating / separate OS window に自由に配置できる。
- **Subagent の可視化**: background agent を「裏で動いている何か」にしない。可能なら全 agent を表示し、難しくてもデフォルトで3つ程度を常時表示。各 Agent Panel で status / role / model / provider / reasoning / tool execution / transcript / cache / usage を確認できる。
- **Semantic UI API**: Agent から GUI を pixel surface として扱わせず、semantic object graph として expose する（ui.inspect / ui.find / ui.open_panel / ui.close_panel / ui.move_panel / ui.focus / ui.set_layout / ui.save_workspace / ui.screenshot）。GUI 自体も agent から理解・改善可能にする。
- **UI 自己改善（3段階）**: Level 1 runtime configuration（pane placement / filters / keybind 等の即時変更）、Level 2 UI composition（既存 primitive の組み合わせによる新 view: Cache Dashboard 等）、Level 3 framework implementation（Rust source 変更が必要なものは worktree → build → test instance → semantic inspection → screenshot / interaction replay で自己検証）。
- **大容量 transcript の扱い**: 行単位 chunking + 差分更新 + 明示的 virtualization の自前 widget とし、framework 非依存設計にする（egui immediate mode の制約。Floem/GPUI への切り替え時も流用可能に）。
- 既定レイアウトは t3code（pingdotgg/t3code、commit b883fc0 調査）を基準にし、egui_dock の自由配置機構は保持する。Agents の可視化は t3code の Agents tab が dashboard 止まりなので、独自に実装する。
- agent が自分の会話の HTML artifact を CEF の offline ページで操作する `inspect_artifact` は、送り先を切り替える引数を `browser_*` に足さず専用 tool にした。公開先（visual Worker と会話の持ち主）と network 権限の有無が `browser_*` と異なり、URL を受け取らないことで artifact の外へ出られないことを tool の形で保証するためである。

関連: [ADR 0005](../adr/0005-headless-kernel-and-gui-separation.md)、[ADR 0006](../adr/0006-self-improvement-and-diagnostics.md)、[ADR 0007](../adr/0007-gui-framework-egui-first.md)、[ADR 0028](../adr/0028-thread-goals-and-completion-checks.md)、[ADR 0029](../adr/0029-conversation-artifacts.md)、[ADR 0031](../adr/0031-remove-isolated-workspaces.md)、[ADR 0032](../adr/0032-project-allowed-directories.md)、[ADR 0034](../adr/0034-browser-engine-split.md)

## Tools and sandbox

- **Shell / PTY 分離**: 通常 command（cargo test / git diff / rg foo）は `tokio::process::Command`、interactive（ssh / REPL / interactive installer）は PTY。
- **Code Intelligence**: LSP と Tree-sitter を独立機能として扱う。Tree-sitter（syntax-aware search / symbol extraction / AST navigation）、LSP（diagnostics / definition / references / hover / rename）。
- `web_fetch` を `read` に統合する方式（omp 由来）は不採用。external untrusted コンテンツと local ファイルで `ContentOrigin` 型付け・権限境界が曖昧になるため。
- `web_fetch` の spill-to-file は不採用。untrusted web コンテンツを disk に落とすと「ローカルファイル」扱いで制御マーカー escape と `WebUntrusted` 型付けが外れ、ADR 0008 脅威モデルを実質破壊する。worker の workspace 外 write denied とも衝突する。
- `ContentOrigin` は `ToolExecutor` の結果正規化層で tool が要求する capability から機械導出する（fail-closed、tool 自己申告は不可）。
- NetworkGuard は loopback と RFC 1918 private IP を許可する（開発者の内部サービス到達のため）。

関連: [ADR 0002](../adr/0002-role-capability-boundaries.md)、[ADR 0006](../adr/0006-self-improvement-and-diagnostics.md)、[ADR 0008](../adr/0008-threat-model-phased-adoption.md)、[ADR 0021](../adr/0021-bwrap-linux-sandbox.md)、[ADR 0031](../adr/0031-remove-isolated-workspaces.md)、[ADR 0032](../adr/0032-project-allowed-directories.md)、[ADR 0033](../adr/0033-file-tool-path-boundary.md)、[ADR 0051](../adr/0051-thread-read-only-directories.md)

## Storage and memory

- SQLite を中心とした event-sourced runtime とする。Event Log を source of truth とし、state projection → GUI という流れで resume / branch / rewind / timeline / debugging / usage analysis を可能にする。
- memory は二層にする: (1) SQLite append-only の event ledger（run / tool / review / success/failure / feedback を収集し監査可能）、(2) 派生 projection（decision / constraint / lesson / failure_pattern / workflow / handoff を FTS で検索可能な小さな memory entry）。LLM は extraction / 要約のみ担当し、昇格・promotion は deterministic gate で実施する。
- Post-run interview の回答は、次の task 開始時からのみ stable prefix へ反映し、現 task の prompt cache を不意に変えない。
- lesson は `project` / `user` / `harness` のいずれかへ分類する。`harness` lesson（evorch 自身のツール・プロンプト・runtime への気づき）は task prompt へ注入せず、昇格後に self-improvement 改善候補としてのみ取り込む。
- ストレージ ingress の secret guard は、ADR 0008「credential 隔離」に対する **heuristic な defense-in-depth** であり、完全な secret 非漏洩保証ではない。構造上 credential を持たない型経路に加える第 2 の堤防である。
  - 拒否時の error / tracing / Debug 出力へ値本体と前後コンテキストを一切含めない。決定的ハッシュによる fingerprint 表現も含めない（「拒否された値が何か」を外部から照合確認できる oracle になるため）。

関連: [ADR 0003](../adr/0003-cache-first-context-engine.md)、[ADR 0008](../adr/0008-threat-model-phased-adoption.md)、[ADR 0012](../adr/0012-metrics-architecture.md)

## Diagnostics and self-improvement

- Harness 自身の不具合を runtime が直接捕捉し、Issue 化し、dogfooding によって自分自身を改善可能にする。
- 昇格済み lesson のうち scope が `harness` のものだけを改善候補にする。`project` / `user` lesson は task memory であり、改善候補には混ぜない。
- 委譲直後の取り消しの繰り返し（`DelegationRetracted`）を診断にする理由: 有効だが意図と違う role/category は target 検証を通るため、この自己修正の繰り返しが唯一の痕跡になる。`delegate` の説明やスキーマが誤選択を誘っていないかを見る入口にする。
- 外部エージェント向けの調査経路（`evorch inspect` と repo skill `harness-diagnosis`）は、evorch 内エージェントを対象外とする（sandbox のため）。

関連: [ADR 0005](../adr/0005-headless-kernel-and-gui-separation.md)、[ADR 0006](../adr/0006-self-improvement-and-diagnostics.md)、[ADR 0011](../adr/0011-release-and-diagnostics-ops.md)、[ADR 0051](../adr/0051-thread-read-only-directories.md)
