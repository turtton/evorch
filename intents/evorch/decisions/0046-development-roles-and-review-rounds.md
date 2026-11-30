# ADR 0046: 計画と実装を自己レビューし、実装の最終判定には対抗モデルを使う

## Status

Proposed。次の決定を継承・改訂する。

- [ADR 0002](0002-role-capability-boundaries.md)：role を runtime の権限境界とする原則を継承する。Planner に自分の計画・試作だけを書ける権限を追加する。計画の**改訂ごと**に別 context の Reviewer を起動する要件は緩めるが、実装者と最終 Reviewer は引き続き分離する。
- [ADR 0030](0030-role-model-chains.md)：経路プールとモデルチェーンの二層を維持する。ただし、最終レビューに限り、Reviewer 自身の binding ではなく、対象 Worker の binding にある対抗候補列をモデル選択に使う。これは「実行する role/category が自分のチェーンを決める」規則の限定的な拡張である。
- [ADR 0035](0035-advisor-consultation-boundary.md)・[ADR 0040](0040-advisor-stuck-point-triggers.md)：Advisor の権限、助言の出力契約、合否判定をしない境界を維持する。担当を要件の整理・拡張案と最適化にも広げ、Planner / Worker 起点の相談と、最終レビューでの 2 アウト時の相談を定める。

## Context

現行の `role-orchestrator.md` は、**設計判断を含む計画**を実装前に `reviewer:plan-review` に渡す。すべての局所修正が対象ではない。範囲と検証が明白なら計画委譲自体を省ける。一方、計画の再審査には改訂版を添えた新しい Reviewer を起動する。現在の Planner は計画・試作ファイルを作れず、計画を最終応答本文で返す。

evorch の lane **23 thread（審査あり 20、比較 3）**を調べた。plan-review の起動は 56 件、重複疑い・判定不明等を除く 51 件中 25 件（49.0%）に必須相当の修正があった。**初回は 21/28（75.0%）、再審査は 4/23（17.4%）**である。設計判断のある計画を初めて独立に読む効果と、直した計画を再び読む効果は区別すべきである。初回の実績には、認証情報が意図しない接続先へ送られる既定値や、live event を変更して既存 ADR に反する設計の発見がある。再審査でも、初回に見落とした承認待ち経路などが見つかっている。

事前審査を通った実装にも約 186 件の must が出た。計画段階で検出可能と見積もられたのは、一方の調査で約 115 件中約 14 件、他方で約 71 件中 18 件。ただし後者の多くは**既に計画に書いてあった制約への実装違反**であり、「事前審査を増やせば防げた件数」ではない。比較群の実装後 must はそれぞれ実質 1 件、約 29 件以上、約 8 件以上。難度・PR 数を揃えた比較ではなく、自己レビューが初回の独立審査を代替できるというデータもまだない。

したがって、**初版では設計判断のある計画の初回審査を残し、改訂版の一律再審査をやめる**。同時に、計画レビューが明らかにした制約を、Worker の自己レビューで実際の差分と照合する。調査の出典は `run-01m8njctvzt5tccvv4h8wjfczh`、`run-01m8njctz13fbf46vhzsv19rpt`。

## Decision

### 1. 開発の流れは Plan → Work → Final review とする

| 担当 | 責務 | 渡すもの |
|---|---|---|
| Orchestrator | 範囲、担当、依存順序、相談・審査の起動と停止を管理する。ユーザーの判断が必要な点を取り次ぐ | 要件、許可の出どころ、受入単位、対象版 |
| Planner | 必要な試作を作り、根拠・反例・未確認事項を調べ、自分の計画を直す。本番変更はしない | 提出版の計画。各制約の ID・適用範囲・根拠・検証方法、試作で確かめた点と残る仮定 |
| Worker | 指定版で実装し、制約ごとに実際の差分・テスト結果を照合する | 実装版、制約を満たす証拠、計画からの逸脱、未検証事項 |
| Reviewer | 作成者とは別の context で、対象の版を要件・制約と照合する。修正実装はしない | 根拠のある合否、不合格なら範囲内の must と再確認方法 |
| Advisor | 判断前に選択肢・トレードオフ・推奨・不確実性・判断を変える追加情報を返す | 助言。実装、検証の実行、合否判定、権限付与はしない |

自己レビューは独立した合格判定ではない。Orchestrator は Reviewer の判定を受けて進行を決めるが、未解決の must を自分で合格に変えない。Explorer、WebResearcher、MultimodalLooker、Evaluator は専門用途に残し、必須工程にしない。調査のみの依頼に実装を足さず、明白な局所修正に別 Planner を強制しない。

### 2. 計画はファイルで提出し、引き渡す版を固定する

Planner は、自 run の草稿領域に計画の Markdown と使い捨ての試作を書ける。プロジェクト本体、他 run の草稿、追加の許可ディレクトリには書けない。汎用 shell、commit、push、汎用 `delegate` は与えない。試作の実行・計測が必要なら、親が範囲を限定して Worker に依頼する。「作った」「実行して確認した」「まだ仮定である」を計画上で区別する。

`submit_plan(path)` は、runtime が範囲内の非空 UTF-8 ファイルを読み、**そのとき読んだ本文**を Planner の完了出力として確定して終了する。モデルに本文を転記し直させない。親は既存の `(run_id, output_ref)` と `output_attachments` で Worker と Reviewer に同じ提出版を渡す。パス、後から読んだ内容、要約は代用にならない。不一致、上限超過、提出失敗時は実装へ進まない。改訂版を採用するときは差分と新しい参照を明示する。

草稿・試作は一時ファイルで、再起動をまたぐ保存を保証しない。提出後の正本は既存の run 出力であり、`output_ref` 自体は永久保管庫でない。正式な文書を後でリポジトリに置くかは別の判断とする。提出・添付・技術助言はユーザーの実行許可を意味しない。

### 3. category は探り方と費用を表し、モデル名を規範にしない

横断探索は「候補、利用箇所、入口、影響面を広く探す」、集中探索は「一つの不変条件、障害、競合、原因仮説を掘る」、定型作業は「入出力とチェックが定まっている」で選ぶ。難しさだけを表す `deep` と `high-reasoning` は廃止する。廉価なモデルで始めたい場合は軽量枠を選ぶ。障害時の fallback に費用選択を兼ねさせない。

| 用途 | 初期 category 案 | 割当例。規範ではない |
|---|---|---|
| Worker の横断／集中 | `wide` / `wide-lite`、`focused` / `focused-lite` | Opus / Sonnet、Sol / Terra |
| Worker の定型 | `quick` | Haiku または Luna |
| Planner の横断／集中 | `plan-wide`、`plan-focused`。費用・effort は binding で選ぶ | 横断に Opus または Sonnet、集中に Sol または Terra |
| Advisor の要件整理／最適化 | `requirements`、`optimization` | Fable、Astra |

Planner の定型枠は初版では作らない。`visual`、`writing`、`research` は今回一律に廃止しない。特に `visual` には専用の成果物ツールがある。`conversation`、`lesson`、`lesson_review`、`tool-execution` は公開しない。`quick` の binding は Web・upload の許可審査にも使われるので、そのモデル変更は一般作業の費用調整だけではない。

**初版は既存の `define_categories!` レジストリを維持する。** 現在すでに、順序付きの一宣言から型付き ID・所属 role・公開可否・選択基準・設定画面の項目が生成され、delegate の schema と実行時検証もこれを参照する。通常 category の増減はレジストリの一項目と overlay、再ビルドで行う。他の箇所に同じ一覧を作らない。単にモデルが入れ替わるときは既存の `agents.*.models` / `role_profiles` の設定変更だけでよい。

### 4. Advisor への相談、独立した計画審査、自己レビューを混同しない

**Advisor の選び方：**

- `requirements` は、要件間の緊張、スコープの取り方、受入条件の不足、要求を拡張する複数案を整理したいときに使う。追加案はユーザーが採用するまでは要件でない。権限や「ユーザーが何を望むか」を代理で決めさせない。
- `optimization` は、制約を保ったまま費用・性能・複雑さを下げる案、原因仮説を見分ける次の確認、修正が収束しない技術的理由を比べたいときに使う。測定やコマンド実行は Worker の担当とする。
- Planner / Worker は「決めたいこと・証拠・答えによって変わる作業」を既存の親子質問で送る。親が上記の論点で Advisor を選び、元の子に回答する。2 アウト時も、受入条件の解釈が争点なら `requirements`、技術的な不一致や修正方法なら `optimization` とし、原則一方に相談する。明らかな意図・許可の問題は親からユーザーへ戻す。

これは ADR 0035/0040 の「設計案・原因仮説」「行き詰まりの三場面」への**担当拡張**であり、Advisor を毎回の審査役にする変更ではない。2 アウト前でも、見解の不一致、仕様で決まらない技術判断、証拠から仮説を絞れない場面では相談できる。相談した Advisor と最終 Reviewer は別 context とする。

**plan-review の扱い：** 設計判断を含む提出計画は、Plan 工程内で初回だけ独立 Reviewer に渡す。Reviewer が「この明示した修正を反映すれば着手可」とした場合は、Planner が改訂し、親が新旧版とその条件を照合して Worker に渡すだけでよい。判定が明示的な差し戻し、条件の充足が判断不能、または受入条件・設計前提そのものが変わった場合は例外として改訂版を再審査する。差し戻しを自己レビューで承認に読み替えない。これは ADR 0002 の Planner → Reviewer を**改訂のたびには要求しない**という変更であり、Worker → 最終 Reviewer の分離は変えない。

### 5. 最終レビューは一工程、最大 3 ラウンドとする

対象は、一つの PR または独立して受け入れられる開発成果物。`plan-review`、ADR 0044 の lane 検証、goal review、lesson review、ツール実行許可の審査にはこの回数制・対抗候補を適用しない。

| 判定 | 次の動作 |
|---|---|
| R1 合格 | 終了。任意指摘だけで再審査しない |
| R1 不合格 | 1 アウト。Worker が修正・自己レビューし、改訂版を R2 へ |
| R2 合格 | 終了 |
| R2 不合格 | 2 アウト。同じ must か別の must かを問わず、**次の修正発注前に Advisor に相談**。最終修正へ進むか、範囲・要件をユーザーに戻す |
| R3 合格／不合格 | 合格なら終了。不合格なら未受入で停止し、残る must と選択肢をユーザーへ返す。自動 R4 はない |

一つの判定に must が複数あっても 1 アウト。任意指摘、CI 待ちだけの通知、重複配送、判定が得られなかったモデル障害はアウトに数えない。判定不能を合格にもしない。「一回のみ」は最終審査**工程が一つ**という意味で、不合格時だけ工程内で再審査する。R2・R3 は原則同じ Reviewer を継続し、前回 must・対象版・修正結果を照合する。継続不能で別 Reviewer が必要でも、受入単位とラウンド数は戻さない。

**対抗モデルは運用者が category ごとに設定する。** 最終レビューを始める時点で、対象の実装を取りまとめた**主担当 Worker を一つ**明示し、その category の `review_models`、未指定なら Worker base の `review_models` を使う。例として横断枠の Claude 系実装には GPT 系、集中枠の GPT 系実装には Claude 系を割り当てる。複数 Worker が寄与しても全員のモデルの補集合は取らない。別 category の Worker が修正しても、R1 で選んだ基準は R3 まで変えない。

この候補列は ADR 0030 の route と effort を再利用する。Reviewer の role・権限・instructions は Reviewer のままとし、**最終レビューのモデルチェーンの出どころだけ**を Worker 側に変える。初版は名称から「系統」を推定・強制しない。同一 route を両側に設定する明らかな誤りは検証するが、route 別名の先に同じモデルがある場合まで独立性を証明するものではない。候補未設定・枯渇時は通常 Reviewer に黙って落とさず、親が設定変更か明示的な例外をユーザーに求める。

## Alternatives

- **計画審査を現状のまま維持する／高リスク論点だけにする／全廃する。** 初回 75% と再審査 17.4% をひとまとめにして全体を縮小しない。初版は初回の検出力を残し、明示条件の反映だけの往復を削る。自己レビューで実際に拾えた問題を追跡してから、高リスク限定への移行を再判断する。
- **公開 category を運用者の設定だけで定義する。** 再ビルド不要という利点はあるが、設定依存の delegate schema・実行時 parser の版を run に持ち、再開時に同じ版を復元する必要がある。長寿命の lead は固定した旧一覧のままとなる。一方、現行のレジストリ方式ならモデル交代は設定だけで済み、category 自体を変えたときは既存の build 更新時の tools-only 境界を使える。再ビルド不要が必須でない限り、後者の方が小さい。
- **Planner に Worker の汎用書込み・shell を与える。** 試作の自由度は上がるが、本番実装との境界をプロンプトに依存させる。限定書込みを採る。
- **モデル系統を自動判定して、全担当と異なる Reviewer を強制する。** prompt 選択用 `ModelFamily` の `Unknown`、別名、fallback、複数 Worker の扱いが必要になる。二系統で実装・修正しただけで第三系統を要求するのは意向を超える。初版は明示候補に限定する。

## Validation and limits

権限、提出版の一致、対抗候補の解決、質問の取り次ぎは runtime で検証する。ラウンドの進行は親の運用規則とし、新しいワークフローエンジンは作らない。採用後は、初回・再審査別に「計画が変わった指摘」「明記済み制約への実装違反」、最終ラウンド数、相談後の帰結、費用・所要時間を既存 run 記録から比較する。指摘数だけを品質や節約額とみなさない。

## 付録 A. 移行計画

**承認後の順序：文書上の合意 → PR1 → PR2・PR3 → PR4 → 運用切替。** 今回は設計・計画までで、ファイル編集、設定変更、テスト、commit は行っていない。

### 0. 採択・設定の事前確認

- C の判断を確定し、ADR 0002・0030・0035・0040 に改訂箇所から 0046 への参照を付ける。ADR、運用文書、`AGENTS.md` は原則 `main`、コードは worktree と PR に分ける。新機能がない段階で稼働中の role 規則だけを先に変えない。
- 要望の原文は `docs/todo.local.md:33–34`、現行モデル割当の調査元は `run-01m8nhtd5a9x8pc8w7xtap4veh`。その報告では通常構成の `worker:deep` は Sonnet → Opus、`worker:high-reasoning` は Sol、Planner は Astra → Opus、`reviewer:plan-review` は Fable。一方 `gpt-kimi` profile の `deep` は Astra。**旧名の一括置換で各 profile の意図は保存できない。**
- 通常構成・`gpt-kimi` の匿名化 fixture を作る。移行表は role / 旧 category / 新 category / 実装候補 / 対抗候補 / `run_js` scope を並べる。`oracle` alias と base 継承も検証する。ユーザー設定は無断で編集せず、切替前に控えと strict 検証を用意する。内部保存形式に downgrade 用変換は作らない。

### PR1 — 既存レジストリで category を再編する

- **変更範囲：** `crates/config/src/agent_categories.rs`、`types/{agents,tools}.rs`、`assets/presets/category-*.md`、`crates/runtime/src/meta/{mod,specs,delegation}.rs`、prompt の key triggers・composition、`crates/workbench-host/src/areas/settings/bindings.rs` と設定 DTO。現在 Planner / Advisor は通常の `RoleBindingConfig` なので、これらにも既存のカテゴリ付き binding を配線する。Planner の `plan-*` は既存 ID が role 横断で一意であることに合わせた命名である。
- **同時に直すもの：** `deep` / `high-reasoning` の削除と、`role-orchestrator.md:10` の旧名による選択指示の更新は**同じ PR**に入れる。Planner が read-only であることや、現在の plan-review 手順はまだ変えない。`tools.run_js` は既定 off、オン時の既定 scope は `worker:wide` / `worker:focused` 相当に限定する。`visual` の成果物ツールと `escalation_review.rs` の `Quick` による Web/upload 審査は維持する。`quick` の実モデルを替える運用は、審査結果にも影響するので別途確認する。
- **検証・完了条件：** 登録順と role 別の enum・説明・検証・GUI が一致する。旧名・他 role・内部用 ID の公開呼出しを拒否する。新旧 profile、設定保存、route 改名・削除の参照追跡、`run_js` の有無、`quick` の審査経路を回帰テストする。`evals/run-js`、`crates/workbench-protocol/tests/golden/areas/settings.json`、`docs/config/evorch-config-v3.schema.json` も照合する。`docs/` の反映は対応する `main` 上の文書更新とする。
- **cache：** 公開一覧は build 所有のままなので、run 別の category レジストリは新設しない。新規 run は新しい preset と schema。既送信 run は system を差し替えず、再起動時の catalog 差だけを既存の tools-only 境界で扱う。旧 instructions に従った廃止 ID の新規委譲には有効な選択肢を通常のエラーとして返す。廃止 category の実行中 Worker は切替前に完了・停止を確認し、別のモデルや scope に黙って移さない。

### PR2 — Planner に限定書込みと提出を実装する

- **変更範囲：** `crates/agents/src/role.rs`、`runtime/src/{run,policy}.rs`、`runtime/src/meta/` の登録・dispatch・完了処理、scratch / file boundary、`runtime/src/output_attachments.rs`、run snapshot・restore・`quiesce` の復元情報、Planner preset と delegate の Planner 説明。スレッド進捗用 `plan_read` / `plan_update` は転用しない。
- **権限と寿命：** 汎用 `write` を足すと `ExecutionPolicy::allowed_access()` が追加ディレクトリまで RW とみなす。代わりに `write_plan_file(relative_path, content)` 等の限定操作で、runtime が用意した自 run の草稿領域だけを扱う。共有の thread `$TMPDIR` 全体を所有境界にしない。領域外、別 run、リンク経由、非通常ファイルを拒否し、`run_js` 経由でも判定を迂回できないことを試す。再起動で未提出草稿が消えたら「未提出・再作成が必要」と返す。
- **旧 run と新 run の区別：** runtime が新しいファイル提出型 Planner を作るときだけ `RunConfig` に提出モードを設定する。モードの持ち主は **Planner の run** で、通常復元の run descriptor/snapshot と planned resume が参照する同じ実行記述に保存する。旧 run などで値がない場合は本文型。復元時に role 名・現在の preset・草稿の有無から書込み権限を推測しない。実効 catalog は**現 build のツールを、その run の保存済みモードと現在の許可で絞ったもの**。したがって旧 run の再開は拒まず、tools-only 境界を権限追加には使わない。
- **受入・cache：** `submit_plan` は一度取得・検査した本文を完了出力にする。空、不正 UTF-8、機密保護に抵触、上限超過、未解決の blocking question では成功終了しない。直接子限定、1 出力 64 KiB・合計 128 KiB 等の現行添付上限、変更済み ref の拒否を維持する。**旧本文型の再開／新提出型の再開／未提出草稿の喪失／提出後に同じ版を二つの子へ添付**を検証する。親の履歴は結果の追記だけとし、過去の ToolResult は後から短縮し直さない。

### PR3 — Worker の category から最終 Reviewer の候補を解決する

- **変更範囲：** Worker base/category に `review_models` を追加し、既存の `{route, reasoning_effort}` の列を再利用する。`config/src/types/agents.rs`、profile・strict load/save・設定画面、`runtime/src/meta/{delegation,specs}.rs`、モデル解決・復元を担当する。例：`worker:wide-lite` の `models` は `claude-sonnet`、`review_models` は `gpt-sol`。どちらも設定上の route 名である。
- **インターフェース：** 最終審査の Reviewer 委譲には `review_of: <主担当Workerのrun_id>` を指定する。呼出元の直接子で、対象版の成果を返した Worker であることを確認し、実際の category から候補を引く。別親・別 role・`plan-review` との併用は拒否する。初回に選んだ主担当と候補列は Reviewer の run 記述に保持し、再開時・修正担当交代時に引き直さない。
- **検証の境界：** profile 解決後、`review_models` の route 存在と、基準 Worker の有効チェーンとの**同一 route 名の重複**を検査する。候補内の fallback は ADR 0030 に従う。`ModelFamily` での拒否、全 Worker の系統突合、新しいモデル分類表は入れない。`review_of` なしの通常 Reviewer は既存用途に必要であり、runtime が保証するのは**指定された最終審査の候補制限**まで。「指定なしの判定を最終合格として扱わない」のは親の規則で、全 Reviewer に対する runtime 強制ではない。
- **受入・cache：** base 継承、同一 route 拒否、未設定・枯渇、複数担当、R1 後に別 category が修正しても基準が変わらないこと、通常・内部 Reviewer が不変であることを検証する。対抗 Reviewer の起動は親のモデル切替ではない。Reviewer 自身が候補列でモデルを切り替えた場合だけ既存の switch 境界を通し、必要な再要約・compaction 後の次ターンで新 prefix を再利用する。

PR2 と PR3 は PR1 の category と binding の形が確定後に並行できる。PR2 は Planner branch と提出処理、PR3 は Reviewer branch とモデル選択を担当し、両方が触る delegate schema、run 記述、復元 fixture の統合テストは一度合流して行う。

### PR4 — 開発フローを切り替える

- **変更範囲：** `role-{orchestrator,planner,worker,reviewer,advisor}.md`、`category-plan-review.md`、Advisor の category overlay、`runtime/src/prompt/{composition,key_triggers}.rs`、delegate の説明・テスト。PR1 の category 名変更をここまで遅らせない。PR4 では初回／例外再審査、相談、自己レビュー、最終判定の進め方を変える。
- **親の記録：** 既存の子出力と working note に、受入単位、計画 ref、対象版、主担当 Worker、Reviewer、ラウンド、判定 run、未解決 must、相談結果を残す。同じ判定の再配送を二重に数えない。再開時に食い違えば元出力に照合する。同じ Reviewer の R2・R3 には新しい対象版・修正結果を送る。計画自体が変わって新たな完全添付が必要なら、新 Reviewer に改訂版を添付しラウンドを引き継ぐ。
- **決定的に試せること：** 合成 prompt に「初回の対象」「例外再審査」「2 アウト後は次の修正前に相談」「R3 不合格で停止」が矛盾なく現れること。親子質問 → Advisor → 元の子への回答が実行許可にならないこと。スクリプト化した R1 合格、R2 不合格からの相談、R3 不合格の経路で run/context・参照・対象版が一致し、履歴には末尾追記だけが起きること。
- **採用後に観測すること：** モデルが実案件で正しく相談するか、再審査を省いた条件反映を見落とさないか、3 ラウンドで止まるか。これは prompt テストだけでは証明できない。過去には provider 対応だけで約 7 往復に及んだ例があり、上限到達時は「失敗を合格扱い」ではなく「人が判断できる形で未受入停止」を成功条件とする。
- コード反映後に `AGENTS.md` と運用例を `main` で切り替え、利用者が確認した profile から新規運用を始める。問題時は新規採用を止め、対応する build・設定の組で戻す。過去の会話の system や審査結果は書き換えない。

**全 PR の cache gate：** `scripts/check-cache-contracts.sh` に含まれる `cache_preservation_e2e`、`model_switch_cache`、`planned_exec_cache`、`public_restart_cache` 等を該当経路で拡張する。入力由来の mock cache **と独立した provider wire 比較の両方**で確認する。通常ターンは既送信 prefix、system/instructions、model/settings、tool schema・順序、affinity key を維持する。異なる build の verified planned handoff で実効 schema が変わる場合だけ、旧新 build ID・fingerprint を記録して 1 request の tools-only 境界を許す。非 handoff の build 更新再起動も現 build の実効 catalog で継続し、差があれば一回の tools-only 境界、なければ境界なしとする。いずれも履歴・ToolResults・権限を置き換えず、**境界の次の request が新 prefix を再利用するところまで**試す。設定 reload・同一 build の再開・preset 更新を system 差替えの口実にしない。

## 付録 B. 採択前に確認したいこと

| 判断 | 選択肢と推奨 |
|---|---|
| **1. plan-review をどこまで残すか** | 現行維持／**設計判断のある計画の初回を残し、条件反映だけの再審査を省く（推奨）**／認証・競合等の特定論点だけ／全廃。初回 21/28 に指摘があり、自己レビューによる代替実績はまだない。推奨案でも明示的な差し戻しは独立再審査する。 |
| **2. category の「簡単な追加・削除」は再ビルド不要まで必要か** | **既存の一宣言＋overlay＋再ビルド（推奨）**／運用者設定だけで増減。モデル交代だけならどちらも binding 変更で足りる。後者が必須なら PR1 を別設計とし、run ごとの一覧保存・復元と長寿命 lead の更新方針まで合意してから進める。 |
| **3. 対抗候補と 2 アウトをどう扱うか** | **主担当を R1 で固定、設定候補だけを使い、枯渇時は停止して確認、同一受入単位の不合格 2 回で相談（推奨）**。代案は通常 Reviewer へ警告付き fallback、全担当との系統不一致の強制、または「同一 must の再発」だけを 2 アウトとする方式。後二者は、二系統が作業した案件を止める／異なる must の連鎖を拾えないという違いがある。 |
| **4. Planner の試作の置き場所・寿命・実行範囲は十分か** | **run 専用一時領域に書き、提出本文だけを確定。実測と Advisor 相談は親が取り次ぐ（推奨）**／草稿・試作も再起動後に保存／Planner 自身が隔離実行・直接相談する。後二案には保存・破棄または権限の追加設計が必要。本番 worktree の自由書込みは推奨しない。 |

## 付録 C. plan-review 実績の集計根拠

**標本の範囲：** 親の `thread_search` 記録（`run-01m8nhn1xjwssf4h017b5n50x8#25.0`、`#27.0`）で、採用した evorch lane の当時の**更新日は 2026-11-27〜11-30 UTC**。その一覧から root に plan-review 委譲を確認した 20 thread と、委譲なしで実装後レビューを追えた比較用 3 thread を抽出し、各 thread の調査時点までの記録を読んだ。更新日はレビューの実施日ではなく、期間内の全 PR を網羅した無作為標本でもない。全 thread ID と起動 ordinal は下表の集計 run の最初の依頼（`#0.0`）から辿れる。

| 集計元 run | thread | 起動／判定集計可 | must あり：初回／再審査 | 実装後 must・計画段階での検出可能性 |
|---|---:|---:|---:|---|
| `run-01m8njctvzt5tccvv4h8wjfczh` | 審査あり 11 | 42 / 37 | 16/19、3/18 | 約 115 件。可は 2 群・約 14 件。ほかは保留 7 群、不可 8 群。競合・状態遷移に計画で検討できた例あり |
| `run-01m8njctz13fbf46vhzsv19rpt` | 審査あり 9 | 14 / 14 | 5/9、1/5 | 約 71 件。可 18、不可 12、保留 41。可の多くは計画に明記済みの制約違反。provider 対応 1 thread が約 38 件を占める |
| **審査あり計** | **20** | **56 / 51** | **21/28、4/23** | **約 186 件**。検出可能とされた約 14 と 18 は分類基準が異なる。足して「32 件を実際に予防できた」とはしない |

比較群の出典も `run-01m8njctz13fbf46vhzsv19rpt`。比較群は**実装後 must の件数・種類のみ**を調べており、計画段階での検出可能性は分類していない。

| plan-review なしの thread | 実装後 must の所見 |
|---|---|
| `lane-thread-run-01m8kgamt9jsg86mgk7zpmvg46` | 実質 1 件。ほかに CI 成功確認待ちという形式的 1 件 |
| `lane-thread-run-01m8j7t7v8njf92vb9y3yh4rse` | 7 PR で約 29 件以上。狭幅 UI、再起動、保存競合など。**審査ありの** `lane-thread-run-01m8j7t7tp7czna5pa5b8rb094`（#905）**とは別 thread** |
| `lane-thread-run-01m8kgamrn5gqjg1rf5dj7p3et` | 約 8 件以上。archive ガードの鮮度、retention、mutex 待ちなど |

**数字の読み方：**

- 単位は判定された欠陥数でなく、まず**委譲起動 1 回**。一部承認でも対象範囲内に必須修正があれば「must あり」。最初の集計の 5 起動（異常終了 1、判定不明 3、重複疑い 1）は判定率の分母から外した。主値は **25/51 = 49.0%**、全起動を分母にした確認下限は **25/56 = 44.6%**。`f19n` の「must」と明記されない条件付き修正を外せば **24/51 = 47.1%**。
- 最初の集計 run は小計の「初回 18・再 19」と行別分類が逆なので、判定済み ordinal 行の **初回 19・再 18** を使った。2 集計を足すと初回 75.0%、再審査 17.4%。比較群との重複はなく、異なる thread は **20 + 3 = 23**。
- 全レビュー本文の通読ではなく、親の relay、子出力冒頭、委譲文等による再構成。実装後 must は往復ごとの指摘を含み、固有欠陥数ではない。「計画の穴」「既存制約への実装違反」「実測後に初めて分かった問題」を区別しないまま予防効果を推定することはできない。
