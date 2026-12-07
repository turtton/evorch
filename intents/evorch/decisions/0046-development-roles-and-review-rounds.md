# ADR 0046: 計画と実装を自己レビューし、実装の最終判定には対抗モデルを使う

## Status

Accepted。次の決定を継承・改訂する。

- [ADR 0002](0002-role-capability-boundaries.md)：role を runtime の権限境界とする原則を継承する。Planner に、workspace を変更せず、自 run の scratch で計画・試作を書き、試作を実行する権限を追加する。計画の改訂ごとに別 context の Reviewer を起動する要件は緩めるが、実装者と最終 Reviewer は引き続き分離する。
- [ADR 0030](0030-role-model-chains.md)：経路プールとモデルチェーンの二層を維持する。ただし最終レビューに限り、Reviewer 自身の binding ではなく、対象 Worker の binding にある対抗候補列をモデル選択に使う。
- [ADR 0035](0035-advisor-consultation-boundary.md)・[ADR 0040](0040-advisor-stuck-point-triggers.md)：Advisor の権限、助言の出力契約、合否判定をしない境界を維持する。担当を要件の整理・拡張案と最適化にも広げ、Planner / Worker 起点の相談と、最終レビューでの 2 アウト時の相談を定める。
- ADR 0033 の scratch の管理・回収を再利用する。ただしファイル提出型の Planner には、通常の「同一 thread の子と共有する一時領域」ではなく、**当該 Planner run 専用の管理済み scratch** を割り当てる。

## Context

現行の `role-orchestrator.md` は、**設計判断を含む計画**を実装前に `reviewer:plan-review` に渡す。すべての局所修正が対象ではない。範囲と検証が明白なら計画委譲自体を省ける。一方、計画の再審査には改訂版を添えた新しい Reviewer を起動する。現在の Planner は計画・試作ファイルを作れず、計画を最終応答本文で返す。

evorch の lane **23 thread（審査あり 20、比較 3）**を調べた。plan-review の起動は 56 件、重複疑い・判定不明等を除く 51 件中 25 件（49.0%）に必須相当の修正があった。**初回は 21/28（75.0%）、再審査は 4/23（17.4%）**である。設計判断のある計画を初めて独立に読む効果と、直した計画を再び読む効果は区別すべきである。初回には、認証情報が意図しない接続先へ送られる既定値や、live event を変更して既存 ADR に反する設計を発見した例がある。再審査でも、初回に見落とした承認待ち経路などが見つかっている。

事前審査を通った実装にも約 186 件の must が出た。計画段階で検出可能と見積もられたのは、一方の調査で約 115 件中約 14 件、他方で約 71 件中 18 件。ただし後者の多くは**既に計画に書いてあった制約への実装違反**であり、「事前審査を増やせば防げた件数」ではない。比較群の実装後 must はそれぞれ実質 1 件、約 29 件以上、約 8 件以上。難度・PR 数を揃えた比較ではなく、自己レビューが初回の独立審査を代替できるというデータもまだない。

したがって、**設計判断のある計画の初回審査を残し、Reviewer が条件を確定できた改訂の一律再審査をやめる**。同時に、計画レビューが明らかにした制約を、Worker の自己レビューで実際の差分と照合する。調査の出典と限界は付録 C に示す。

## Decision

### 1. 開発の流れは Plan → Work → Final review とする

| 担当 | 責務 | 渡すもの |
|---|---|---|
| Orchestrator | 範囲、担当、依存順序、相談・審査の起動と停止を管理する。ユーザーの判断が必要な点を取り次ぐ | 要件、許可の出どころ、受入単位、対象版 |
| Planner | 必要な試作を自 run の scratch で作って確かめ、根拠・反例・未確認事項を調べ、自分の計画を直す。本番変更はしない | 提出版の計画。制約の ID・適用範囲・根拠・検証方法、試作結果と残る仮定 |
| Worker | 指定版で実装し、制約ごとに実際の差分・テスト結果を照合する | 実装版、制約を満たす証拠、計画からの逸脱、未検証事項 |
| Reviewer | 作成者とは別の context で、対象版を要件・制約と照合する。修正実装はしない | 計画には §4 の三値判定と制約、実装には §5 の合否と、必要なら must・再確認方法 |
| Advisor | 判断前に選択肢・トレードオフ・推奨・不確実性・判断を変える追加情報を返す | 助言。実装、検証の実行、合否判定、権限付与はしない |

自己レビューは独立した合格判定ではない。Orchestrator は Reviewer の判定に基づいて進行を決めるが、未解決の must を自分で合格に変えない。Explorer、WebResearcher、MultimodalLooker、Evaluator は専門用途に残し、必須工程にしない。調査のみの依頼に実装を足さず、明白な局所修正に別 Planner を強制しない。

### 2. Planner は scratch で試作を実行し、計画をファイルで提出する

> **採用範囲（#1550）：** 付録 A の PR2 軽量版として、専用 scratch での試作と workspace・許可ディレクトリの RO を採用する。以下のうち、ファイル提出（`submit_plan`）と `apply_patch` の開放は今回採用しない。計画は最終応答本文で返し、親は `output_ref` で渡す。

**書ける場所は自 run の scratch だけとする。** ファイル提出型の Planner には、既存の `write` / `edit`、試作用の隔離 `shell` を開放する。モデルが `apply_patch` 方式を使う場合は、既存の編集インターフェース選択に従い、同じ境界で `write` / `edit` の代わりに使う。workspace は `.git` を含めて read-only。追加の許可ディレクトリ、その HOME 側の別名、共有ビルドキャッシュも read-only とする。thread の共有 `$TMPDIR` をそのまま RW では渡さない。shell と直接のファイルツールは同じ境界を使う。

これにより、git リポジトリでないプロジェクトでも、チェックアウトや worktree を作らずに計画を書き、試作品を実行できる。ビルド出力と試験データも自分の scratch に置く。workspace 内のソースを変更しなければ成立しない実験や、隔離外のコマンドが必要なら、その限界を親に報告する。Planner に非隔離 shell、境界外の書込み許可、汎用 `delegate` を与えない。本番変更は Worker の役割である。

**ツール一覧を変えるだけでは、この境界は成立しない。** 現行の `ExecutionPolicy::allowed_access()` は `write` / `edit` / `apply_patch` / `shell` の一つでもあれば追加ディレクトリを RW にする。また `SandboxBoundary::mount_plan()` は最後に workspace root を RW で積む。前段に RO bind を追加しても最後の mount が勝つ。一方、production の shell mount と直接のファイルツール検査は同じ `SandboxBoundary` を使っている。PR2 で提出型 Planner に限ってこの共通境界を「workspace RO・追加ディレクトリ RO・専用 scratch RW」に組み立て、境界を外す実行経路を閉じる。隔離が成立しない環境では書込み・shell を有効にしない。専用の `write_plan_file` は新設しない。

**回収は既存の scratch cleanup に任せる。** `ThreadScratch` は所有者別の管理領域を持ち、thread に結び付かない run 用には `r.<run_id>` を作れる。現行の通常の委譲では thread または root run の key を共有するため、提出型 Planner に限って自身の run ID の key を選ぶ。実行・shell 利用の追跡も同じ key を使う。`ThreadScratch::sweep` は他プロセスが使用中の可能性があれば回収せず、排他的な掃除では管理下の run ディレクトリを対象にする。管理オブジェクトの破棄時にも、登録した run ディレクトリを既存の discard 処理に渡す。Planner 専用の GC、git による削除、`/var/tmp` 全体を対象とした削除は作らない。**これは submit 直後の即時削除や、thread archive による run 領域の即時削除の約束ではない。** 未提出ファイルは復元の正本にしない。

`submit_plan(path)` は、runtime が自 run の scratch 内の非空 UTF-8 ファイルを読み、**そのとき読んだ本文**を Planner の完了出力として確定して終了する。モデルに転記させない。親は既存の `(run_id, output_ref)` と `output_attachments` で Worker と Reviewer に同じ提出版を渡す。パス、後から読んだファイル、要約は代用にならない。提出失敗、参照不一致、上限超過なら実装へ進まない。改訂版には新しい参照を使う。

提出後の正本は既存の run 出力であり、`output_ref` 自体は永久保管庫でない。試作の検証結果と限界は提出本文に含める。試作品そのものを恒久保存したり、本番文書をリポジトリに置いたりするのは別の判断である。提出・添付・技術助言はユーザーの実行許可を意味しない。

### 3. category は探り方を表し、モデル名を規範にしない

横断探索は「候補、利用箇所、入口、影響面を広く探す」、集中探索は「まだ確定していない一つの不変条件、障害、競合、原因仮説を掘る」（確定後の修正・実装には使わない）、定型作業は「入出力とチェックが定まっている」で選ぶ。難しさだけを表す `deep` と `high-reasoning` は廃止する。

| 用途 | 初期 category | モデル割当例。規範ではない |
|---|---|---|
| Worker の横断探索 | `wide` | Opus または Sonnet |
| Worker の集中探索 | `focused` | Sol または Terra |
| Worker の定型作業 | `quick` | Haiku または Luna |
| Advisor の要件整理・拡張案 | `requirements` | Fable |
| Advisor の最適化・仮説の切り分け | `optimization` | Astra |

各 category へのモデル割り当てと category の分け方自体は、eval による検証を前提とした暫定のものであり、結果に応じて見直す。

Planner は **role の base binding のみ**を使う。Planner の category も各 category の `-lite` 版も今回は設けず、独立に選ぶ必要が生じたときに追加する。初版で費用を替えたい場合は、用途に合う `quick` を選ぶか、binding / role profile でモデルと effort を選ぶ。障害時の fallback に費用選択を兼ねさせない。

`visual`、`writing`、`research` は今回一律に廃止しない。特に `visual` には専用の成果物ツールがある。`conversation`、`lesson`、`lesson_review`、`tool-execution` は一般委譲向けには公開しない。`quick` の binding は Web・upload の許可審査にも使われるので、そのモデル変更は一般作業の費用調整だけではない。

**初版は既存の `define_categories!` レジストリを使う。** 一つの順序付き宣言から型付き ID・所属 role・公開可否・選択基準・設定画面の項目を得て、delegate の schema と実行時検証もこれを参照する。通常 category の増減は一項目と overlay の変更・再ビルド、モデルだけの交代は `agents.*.models` / `role_profiles` の設定変更で行う。

**設定だけで公開 category を追加・削除する仕組みの着手条件は一つとする。`docs/todo.local.md` F 節の「Agent roles の下書きに drop-in・環境変数を含む実効設定を反映する」改修へ着手する時に、同じ変更単位で設計・実装する。** PR1〜4 の完了自体はトリガーにしない。現在、`workbench-host` の `SavedBindings::of` は保存済み `config.toml` を `load_standalone_text` で読み、`visible_categories` は build 内のレジストリを列挙する。一方、保存処理は元ファイルの一項目を編集してから多層設定を検証し、上位層をファイルに書き戻さない。先に category だけ動的にすると、GUI の選択肢、編集できる項目、runtime が実際に委譲できる項目の出どころが揃わない。F の改修で、表示する実効値と書き込む設定層を区別し、protocol・core・client・delegate が同じ一覧を扱う。内部 category の権限まで設定可能にはしない。

### 4. Advisor 相談と計画審査は別の判断とする

**Advisor の選び方：**

- `requirements` は、要件間の緊張、スコープの取り方、受入条件の不足、要求を拡張する複数案を整理するときに使う。追加案はユーザーが採用するまでは要件でない。権限や「ユーザーが何を望むか」を代理で決めさせない。
- `optimization` は、制約を保ったまま費用・性能・複雑さを下げる案、原因仮説を見分ける次の確認、修正が収束しない技術的理由を比べるときに使う。検証の実行は Advisor でなく作業担当が行う。
- Planner / Worker は「決めたいこと・証拠・答えによって変わる作業」を既存の親子質問で送る。親が論点に合う Advisor を選び、元の子に回答する。2 アウト時も、受入条件の解釈が争点なら `requirements`、技術的な不一致や修正方法なら `optimization` とし、原則一方に相談する。ユーザー意図・許可の問題は親からユーザーへ戻す。

これは ADR 0035/0040 の担当拡張であり、Advisor を毎回の審査役にする変更ではない。2 アウト前でも、見解の不一致、仕様で決まらない技術判断、証拠から仮説を絞れない場面では相談できる。相談した Advisor と最終 Reviewer は別 context とする。

**plan-review の判定は次の三値とする。** 設計判断を含む提出計画は、Plan 工程内で初回の独立審査を受ける。この表は**計画**用であり、実装の最終レビューを三値にはしない。

| 判定 | Reviewer が選ぶ基準・確定するもの | 次の動作 |
|---|---|---|
| 承認 | 着手前に必要な修正がない。提出版を特定し、実装に引き継ぐ制約一覧を確定できる | 親がその版と一覧を Worker へ渡す |
| 条件付き承認 | 必須修正はあるが、その**全件**について、何をどう直せばよいか、改訂版のどこを照合すれば反映を確認できるかが一意。修正のための新しい設計判断・調査・ユーザー判断が要らない | **Reviewer がこの判定時に**、条件 ID・照合方法と、反映後に適用する制約の最終一覧（ID・範囲・根拠・検証方法）を確定する。Planner が改訂・再提出し、親は条件ごとの反映箇所と新 ref を記録する。すべて一致した場合に限り、新版と Reviewer 確定一覧を Worker に渡す。新規 Reviewer は起動しない |
| 差し戻し | 設計の選択、範囲・受入条件の再決定、未確認の前提が残る。または、反映後の制約一覧や条件の充足を先に確定できない | Planner が再計画し、改訂版を独立 Reviewer に渡す。承認、または明示条件の充足まで着手しない |

例えば、「提出計画の検証対象に指定済みの入口 X を追加し、対応テスト Y を列に明記する」は条件付きにできる。「どの入口まで対象か調べて境界を設計し直す」は差し戻しである。親は反映の事実だけを照合し、制約一覧の作成・緩和・新しい合否判定を引き取らない。一条件でも未反映なら Worker に渡さず、曖昧さ・新たな変更・条件同士の矛盾が判明したら独立再審査へ戻す。

### 5. 最終レビューは一工程、最大 3 ラウンドとする

対象は一つの PR または独立して受け入れられる開発成果物。`plan-review`、ADR 0044 の lane 検証、goal review、lesson review、ツール実行許可の審査にはこの回数制・対抗候補を適用しない。

| 判定 | 次の動作 |
|---|---|
| R1 合格 | 終了。任意指摘だけで再審査しない |
| R1 不合格 | 1 アウト。Worker が修正・自己レビューし、改訂版を R2 へ |
| R2 合格 | 終了 |
| R2 不合格 | 2 アウト。同じ must か別の must かを問わず、**次の修正発注前に Advisor に相談**。最終修正へ進むか、範囲・要件をユーザーに戻す |
| R3 合格／不合格 | 合格なら終了。不合格なら未受入で停止し、残る must と選択肢をユーザーへ返す。ただし、lead（Orchestrator）は自分の判断で作業継続を決めてよい |

一つの判定に must が複数あっても 1 アウト。任意指摘、CI 待ちだけの通知、重複配送、判定が得られなかったモデル障害はアウトに数えない。判定不能を合格にもしない。「一回のみ」は最終審査**工程が一つ**という意味で、不合格時だけ工程内で再審査する。R2・R3 は原則同じ Reviewer を継続し、前回 must・対象版・修正結果を照合する。継続不能で別 Reviewer が必要でも、受入単位とラウンド数は戻さない。

R3 不合格後に lead が継続を決めた場合、例えば Worker に修正させ、新しい context の Reviewer の承認を得てから受け入れる、範囲を縮める、または停止することができる。これは自動 R4 を設けるものではなく、継続の判断とその理由をユーザーへの報告に含める。#1283 は lead がこの判断で作業を継続した実例である。

**対抗モデルは運用者が category ごとに設定する。** 最終レビュー開始時に、対象の実装を取りまとめた**主担当 Worker を一つ**明示し、その category の `review_models`、未指定なら Worker base の `review_models` を使う。例として横断枠の Claude 系実装には GPT 系、集中枠の GPT 系実装には Claude 系を割り当てる。複数 Worker が寄与しても全員のモデルの補集合は取らない。別 category の Worker が修正しても、R1 で選んだ基準は R3 まで変えない。

候補列は ADR 0030 の route と effort を再利用する。Reviewer の role・権限・instructions は Reviewer のまま、**モデルチェーンの出どころだけ**を変える。初版は名称から「系統」を推定・強制しない。同一 route 名が両側にある場合は警告し、設定順で続行する。重複によって設定の保存・読み込み・`review_of` を失敗させない（[issue #1367](https://github.com/turtton/evorch/issues/1367)、[PR #1370](https://github.com/turtton/evorch/pull/1370)）。別名の先に同じモデルがある場合まで独立性を証明するものではない。候補未設定・枯渇時は停止し、親が設定変更か明示的な例外をユーザーに求める。通常 Reviewer に黙って落とさない。

## Alternatives

- **計画審査を現状のまま維持する／高リスク論点だけにする／全廃する。** 初回 75% と再審査 17.4% を一括りにしない。初回の検出力を残し、Reviewer が最終制約を決められた場合だけ、条件反映のための往復を削る。
- **今すぐ category を設定化する。** モデル交代には既存 binding で足りる。初版に GUI の設定層、動的な delegate schema、進行中 run の一覧の復元を一度に持ち込まず、§3 の F 節改修に揃える。
- **Planner に専用のファイル書込み操作だけを作る／Worker と同じ書込み権限を与える。** 前者は試作を自分で実行できず、後者は本番変更を技術的に防げない。既存の編集・実行ツールを再利用し、書ける場所を sandbox で制限する。
- **モデル系統を自動判定して全担当と異なる Reviewer を強制する。** 別名、fallback、複数 Worker を考慮すると二系統で作業しただけで第三系統を要求しうる。初版は明示候補に限定する。

## Validation and limits

権限、提出版の一致、対抗候補の解決、質問の取り次ぎは runtime で検証する。計画の三値判定と最終ラウンドの進行は Reviewer・親の運用規則とし、新しいワークフローエンジンは作らない。採用後は、三値判定の内訳、条件付きから再審査へ戻った理由、計画が変わった指摘、明記済み制約への実装違反、最終ラウンド数、相談後の帰結、費用・所要時間を既存 run 記録から比較する。指摘数だけを品質や節約額とみなさない。

## 付録 A. 移行計画

**依存順序：採択 → PR1 と利用設定の切替 → PR2・PR3 → PR4 → 新フローの運用開始。** category を設定だけで増減する後続作業の着手条件は §3 に定めた一つだけであり、この列に自動で PR5 を足さない。

PR2 は、#1179 の全体案からファイル提出（`submit_plan`）と `apply_patch` の開放を除いた**軽量版（issue #1550）**として採用する。Planner は専用 scratch で試作・実測でき、計画は従来どおり最終応答本文で返し、親は既存の `output_ref` で渡す。提出機能がないため、PR1・PR3・PR4 は PR2 と独立に進められる。

### 0. 採択・設定の事前確認

- 採択時に ADR 0002・0030・0035・0040 と scratch の運用文書から該当箇所を参照できるようにする。ADR・運用文書・`AGENTS.md` は原則 `main`、コードは worktree と PR に分ける。機能がない段階で稼働中の role 指示を先行変更しない。
- 要望の原文は `docs/todo.local.md`、現行割当の調査元は `run-01m8nhtd5a9x8pc8w7xtap4veh`。通常構成の `worker:deep` は Sonnet → Opus、`worker:high-reasoning` は Sol、Planner は Astra → Opus、`reviewer:plan-review` は Fable。一方 `gpt-kimi` profile の `deep` は Astra。**旧名を機械的に置換せず、各 profile で探り方と費用の意図を確認する。**
- 通常構成・`gpt-kimi` の匿名化 fixture を用意し、role / 旧・新 category / モデル候補 / `run_js` scope を照合する。対抗候補は設計しておくが、`review_models` を設定に書くのはそのキーを理解する PR3 build から。`oracle` alias と base 継承も検証する。内部保存形式の downgrade 用変換は作らない。

### PR1 — 既存レジストリで Worker・Advisor の category を再編する

- **変更範囲：** `crates/config/src/agent_categories.rs`、`types/{agents,tools}.rs`、`assets/presets/category-*.md`、`crates/runtime/src/meta/{mod,specs,delegation}.rs`、prompt の選択指針、`crates/workbench-host/src/areas/settings/bindings.rs` と設定 DTO。Worker に `wide` / `focused`、Advisor に `requirements` / `optimization` を接続する。`quick` は維持する。カテゴリ付き binding への拡張が必要なのは Advisor であり、**Planner の設定型・画面・schema には category を足さない**。
- **同時に直すもの：** `deep` / `high-reasoning` の削除と `role-orchestrator.md` の旧名による選択指示の変更は同じ PR に入れる。`tools.run_js` は既定 off、オン時の旧 2 scope は `worker:wide` / `worker:focused` に対応させる。`visual` の成果物ツールと Web/upload 審査の `quick` binding を維持する。Planner の tool 権限と計画審査の判定規則はまだ変えない。
- **受入：** 登録順、role 別 enum・説明、実行時検証、GUI が一致する。廃止 ID、他 role の ID、内部 ID の一般委譲を拒否する。profile の load/save、route 改名・削除時の参照追跡、`run_js`、`quick` 審査経路を確認する。`evals/run-js`、設定 golden、**設定型から生成する `docs/config/evorch-config-v3.schema.json` を型変更と同じコード PR に含める**。これは後日書く運用文書ではなく、型の検証対象である。
- **運用切替の単位：** 旧設定の控えを取り、PR1 build で移行候補を strict 検証する。廃止 category で実行中の仕事を完了・停止できることを確認し、**利用者が PR1 build へ切り替える時点で、選択中および利用する profile と明示 scope の設定も移す**。PR4 まで待たず、逆に旧 build 稼働中に新設定を reload させない。検証不合格なら旧 build と旧設定の組を維持する。利用者の設定は無断で編集しない。
- **cache：** 新規 run は新 preset と schema。既送信 run は system を差し替えず、再起動時に変わった実効 catalog だけを tools-only 境界で扱う。旧 instructions に従った廃止 ID の新規委譲には、有効な選択肢を通常のエラーとして返す。別のモデル・scope に黙って移さない。

### PR2（軽量版・#1550）— Planner の編集・隔離 shell を専用 scratch に閉じる

本 PR は §2 のうち、専用 scratch・編集・隔離 shell・workspace と許可ディレクトリの RO だけを実装する。**§2 のファイル提出（`submit_plan`）と `apply_patch` の開放は今回採用しない。** 計画は最終応答本文で返し、親は既存の `(run_id, output_ref)` で Worker と Reviewer に同じ版を渡す。#1179 の全体案は、scratch が他 run の実効 RW 範囲と run の存続中ずっと重ならないことの強制点を要するため採らず、本 PR は run ごとの専用 key と mount の順序（最後の RO workspace bind が勝つ）で足りる範囲に限る。

- **run と権限の持ち主：** `crates/runtime/src/{run,policy,agent_loop}.rs` で、新しく delegate される通常の Planner で sandbox root があり benchmark でないときだけ、runtime が専用 scratch モードを設定する（親から継承せず、delegate 引数と設定には出さない）。通常復元の run 記述と planned resume で同じモードを保存値から復元し、記録がない旧 Planner は従来の読み取り専用 catalog のままにする。このモードで増えるのは `shell` / `write` / `edit` だけで、`apply_patch`・`submit_plan`・`delegate` は増えない。role 名・現在の preset・草稿の存在からモードを推測しない。`Role::Planner` 全体を一律に Worker 相当にしない。
- **scratch と回収：** `runtime/src/scratch.rs` の準備・実行登録・shell 利用追跡に、専用 scratch モードだけ `ScratchKey::Run(当該Plannerのrun_id)` を使う経路を接続する。通常の thread の key 解決は変えない。既存の管理親の下に `r.<run_id>` を置き、利用者に示す `$TMPDIR` と「専用／共有」の説明を実態に合わせる。並行 2 Planner の書込み先が異なること、使用中に掃除しないこと、排他的 sweep で試作も配下ごと回収されることを試す。最終応答の本文は scratch の削除後も既存出力として扱い、試作ファイルが消えた復元では再作成を求める。attach­ments・別の live thread・他の所有者の領域に回収対象を広げない。
- **境界を作る箇所：** `runtime/src/policy.rs` の `allowed_access()` のツール名由来の既定は他 role で維持し、専用 scratch モードでは RO を明示する。`WorkspaceMounts` → `runtime/src/network.rs::sandbox_boundary` → `crates/sandbox/src/boundary{,/mounts}.rs` に workspace の access を渡し、最後の workspace bind **自体**を RO にする。自 run の scratch のみ RW、余分な `rw_binds` なしとする。`bwrap` の `$TMPDIR`・`/tmp` はその scratch を指す。直接の編集・読取り・提出では host 側の正しい run パスを使う。別名・重複 mount・許可ディレクトリの動的更新でも workspace や cache が RW にならないことを確かめる。
- **境界を使う箇所：** `crates/tools/src/executor/workspace_boundary.rs` の直接ツールと shell に同じ実効境界を適用する。専用 scratch モードでは境界外書込みや `sandbox_access: unsandboxed` による shell・編集への昇格を、通常の審査・承認に渡す前に拒否する。`run_js` 内のツール呼出し、複数パスを取る patch、復元後の dispatch にも同じ上限を適用する。sandbox 未構成・作成失敗・隔離されない executor で通常の編集ツールや host shell に fallback しない。Planner 用の新コマンド言語や汎用権限管理機構は作らない。
- **提出（今回は採用しない）：** `submit_plan`、提出ファイルの形式、提出の完了処理は作らない。Planner preset と `delegate` の Planner 説明は、専用 scratch で試作でき、計画は本文で返すことだけを伝える。
- **受入・cache：** git なしの fixture で「scratch に書く → 編集 → 隔離 shell で試作を実行 → 計画を本文で返す」を通す。直接ツール・実 sandbox の双方で、workspace・追加ディレクトリは読めるが変更できず、他 run や境界外に書けないことを確認する。Worker / Reviewer の従来の access は不変。復元時は**現 build の catalog を保存済みモードと許可で絞る**。旧本文型の再開で権限が増えず、専用 scratch の新モードの再開で境界が緩まず、過去の system・ToolResult を再生成しないことを wire で試す。

### PR3 — Worker の category から最終 Reviewer の候補を解決する

- **変更範囲：** Worker base/category に `review_models` を追加し、既存の route・effort の列を再利用する。`config/src/types/agents.rs`、profile・strict load/save・設定画面、`runtime/src/meta/{delegation,specs}.rs`、モデル解決・復元が対象。**PR3 の設定型変更に対応する生成 schema も PR3 に含める**。例：`worker:wide` の `models` は `claude-sonnet`、`review_models` は `gpt-sol`。
- **インターフェース：** 最終審査の Reviewer 委譲には `review_of: <主担当Workerのrun_id>` を指定する。呼出元の直接子で、対象版の成果を返した Worker であることを確認し、その category から候補を引く。別親・別 role・`plan-review` との併用を拒否する。最初に選んだ主担当と候補列は Reviewer の run 記述に保持し、復元時や修正担当交代時に引き直さない。
- **検証の境界：** profile 解決後に候補 route の存在を検査する。主担当 Worker の有効チェーンと同一 route 名が重複する場合は警告し、設定順で続行する。重複しても設定の保存・読み込み・`review_of` は失敗させない（[issue #1367](https://github.com/turtton/evorch/issues/1367)、[PR #1370](https://github.com/turtton/evorch/pull/1370)）。候補内の fallback は ADR 0030 に従う。モデル名からの系統推定、全担当の系統突合、新しいモデル分類表は作らない。指定なしの通常 Reviewer は既存用途に必要であり、その判定を最終合格に流用しないのは親の規則とする。
- **受入・cache：** base 継承、同一 route の重複警告と設定順での続行、未設定・枯渇、複数担当、R1 後に別 category が修正しても基準が変わらないこと、通常・内部 Reviewer が不変であることを試す。対抗 Reviewer の起動は親のモデル切替ではない。Reviewer 自身のチェーン切替時だけ既存の switch 境界を通し、次ターンで新 prefix を再利用する。

PR2 と PR3 は PR1 の設定・category 確定後に並行できる。PR2 は Planner branch・sandbox・専用 scratch、PR3 は Reviewer branch・モデル解決を担当する。delegate schema、run 記述、復元 fixture は合流して確認する。

### PR4 — 計画の三値判定と最終ラウンドを運用に接続する

- **変更範囲：** `role-{orchestrator,planner,worker,reviewer,advisor}.md`、`category-plan-review.md`、Advisor の category overlay、`runtime/src/prompt/{composition,key_triggers}.rs`、delegate の説明・テスト。**三値判定、その選択基準、条件付き時に Reviewer が最終一覧を確定する規則は、この PR にまとめる。** 判定側と進行側を別々に切り替えない。
- **親の記録：** 既存の子出力と working note に、受入単位、計画 ref、Reviewer 確定制約、条件の反映箇所、実装版、主担当 Worker、最終 Reviewer、ラウンド、判定 run、残る must、相談結果を記録する。同一判定の再配送を二重に数えない。R2・R3 には対象版と修正結果を送る。新 Reviewer が必要でも前の判定根拠とラウンドを引き継ぐ。
- **決定的に試せること：** 計画の承認、条件付きで全条件反映、未反映で着手不可、新判断が必要で独立再審査、明示的差し戻しの各 fixture を試す。親が制約を追加・緩和しないこと、計画の判定を最終ラウンドに数えないことを確認する。実装側は R1 合格、R2 不合格から相談、R3 不合格で停止を試す。
- **Advisor 指示の重複を戻さない：** `crates/runtime/tests/prompt_skills/additional_roles.rs` の `advisor_stuck_points_reach_the_orchestrator_once_and_the_advisor` を更新して引き継ぐ。Orchestrator の合成 prompt には各起用条件を `keyTriggers` から **1 回だけ**届ける。Advisor 自身には相談場面と非実行の境界を届ける。role preset・category overlay・delegate 説明に同じ起用条件を重ねて、assert を単なる「含む」に弱めない。
- **採用後に観測すること：** 実案件で条件付き承認の使い過ぎや反映漏れがないか、2 アウトで相談するか、3 ラウンドで未受入停止できるか。prompt テストは実モデルの判断を保証しない。過去には provider 対応だけで約 7 往復に及んだ例がある。上限到達時は、人が判断できる形で未受入停止することを成功条件とする。
- コード反映後に `AGENTS.md` と運用例を `main` で切り替える。問題時は新規採用を止め、対応する build・設定の組で戻す。過去の会話の system や審査結果は書き換えない。

### 全 PR の cache gate

`scripts/check-cache-contracts.sh` に含まれる `cache_preservation_e2e`、`model_switch_cache`、`planned_exec_cache`、`public_restart_cache` 等を該当経路で拡張する。判定には**入力由来の mock cache と独立した provider wire 比較の両方**を使う。

通常ターンは既送信 prefix、system/instructions、model/settings、tool schema・順序、affinity key を維持する。異なる build の verified planned handoff で実効 schema が変わる場合だけ、旧新 build ID・fingerprint を記録して 1 request の tools-only 境界を許す。非 handoff の build 更新再起動も現 build の実効 catalog で継続し、差があれば一回の tools-only 境界、なければ境界なしとする。既送信の履歴・ToolResults・権限は置き換えず、**境界の次の request が新 prefix を再利用するところまで**試す。

PR1 は enum・順序・選択説明、PR2 は Planner の専用 scratch モード・編集面・scratch 案内、PR3 は `review_of` と Reviewer のチェーン切替、PR4 は三値判定・起用条件を含む新規 run の prompt が検証対象となる。設定 reload、同一 build の再開、preset 更新を既存 run の system 差替えに使わない。後続の F 節改修でも、設定変更で既送信 run の schema を無断で変えない。新規 run への適用と進行中 run の復元・検証を、動的 category の受入条件に含める。

## 付録 B. 採択前の確認結果

| 項目 | ユーザー回答を反映した方針 |
|---|---|
| C1　plan-review | 初回独立審査を残す。§4 の三値とし、Reviewer が条件と最終制約を確定した場合のみ、反映のための再審査を省く |
| C2　category 増減 | 初版はレジストリ変更・再ビルド。設定だけで増減する仕組みは F 節の Agent roles 下書きの多層化に着手するときに合わせる。Planner category と全 `-lite` 版は今回は作らない |
| C3　最終レビュー | R1 で主担当を固定。設定候補のみを使い、枯渇時は停止。同一受入単位の不合格 2 回で Advisor に相談し、R3 不合格は未受入停止 |
| C4　Planner の試作 | git 不要。既存編集ツールと隔離 shell で自 run の管理済み scratch にのみ書込み、計画は最終応答本文で返す（`submit_plan` による確定は #1179 の全体案で、今回は採らない）。workspace・追加ディレクトリは RO。既存 cleanup を使い、即時削除・草稿の永続保存は保証しない |

C1〜C4 の選択は回答済み。前草案の「専用書込み操作・shell なし」から**PR2 の権限設計が変わる**ため、改訂内容はユーザーが確認し、Accepted とした。

## 付録 C. plan-review 実績の集計根拠

**標本の範囲：** 親の `thread_search` 記録（`run-01m8nhn1xjwssf4h017b5n50x8#25.0`、`#27.0`）で、採用した evorch lane の当時の**更新日は 2026-11-27〜11-30 UTC**。その一覧から root に plan-review 委譲を確認した 20 thread と、委譲なしで実装後レビューを追えた比較用 3 thread を抽出し、各 thread の調査時点までの記録を読んだ。更新日はレビューの実施日ではない。全 thread ID と起動 ordinal は下表の集計 run の最初の依頼（`#0.0`）から辿れる。

| 集計元 run | thread | 起動／判定集計可 | must あり：初回／再審査 | 実装後 must・計画段階での検出可能性 |
|---|---:|---:|---:|---|
| `run-01m8njctvzt5tccvv4h8wjfczh` | 審査あり 11 | 42 / 37 | 16/19、3/18 | 約 115 件。可は 2 群・約 14 件。ほかは保留 7 群、不可 8 群。競合・状態遷移に計画で検討できた例あり |
| `run-01m8njctz13fbf46vhzsv19rpt` | 審査あり 9 | 14 / 14 | 5/9、1/5 | 約 71 件。可 18、不可 12、保留 41。可の多くは明記済み制約への実装違反。provider 対応 1 thread が約 38 件を占める |
| **審査あり計** | **20** | **56 / 51** | **21/28、4/23** | **約 186 件**。約 14 と 18 は分類基準が異なる。足して「32 件を実際に予防できた」とはしない |

比較群の出典も `run-01m8njctz13fbf46vhzsv19rpt`。比較群は実装後 must の件数・種類のみを調べ、計画段階での検出可能性は分類していない。

| plan-review なしの thread | 実装後 must の所見 |
|---|---|
| `lane-thread-run-01m8kgamt9jsg86mgk7zpmvg46` | 実質 1 件。ほかに CI 成功確認待ちという形式的 1 件 |
| `lane-thread-run-01m8j7t7v8njf92vb9y3yh4rse` | 7 PR で約 29 件以上。狭幅 UI、再起動、保存競合など。審査ありの `lane-thread-run-01m8j7t7tp7czna5pa5b8rb094`（#905）とは別 thread |
| `lane-thread-run-01m8kgamrn5gqjg1rf5dj7p3et` | 約 8 件以上。archive ガードの鮮度、retention、mutex 待ちなど |

- **分母：** 1 回の委譲起動を 1 件とする。一部承認でも対象範囲内に必須修正があれば「must あり」。異常終了 1、判定不明 3、重複疑い 1 は判定率の分母から外した。主値は **25/51 = 49.0%**、全起動を分母にした確認下限は **25/56 = 44.6%**。`f19n` の「must」と明記されない条件付き修正を除けば **24/51 = 47.1%**。
- **初回と再審査：** 最初の集計 run は小計の「初回 18・再 19」と行別分類が逆なので、判定済み ordinal 行の初回 19・再 18 を使った。2 集計を足すと初回 75.0%、再審査 17.4%。比較群との重複はなく、異なる thread は **20 + 3 = 23**。
- **限界：** 全レビュー本文の通読ではなく、親の relay、子出力冒頭、委譲文等による再構成。実装後 must は往復ごとの指摘を含み、固有欠陥数ではない。無作為抽出でもなく、計画の穴、明記済み制約への実装違反、実測後に初めて分かった問題を単一の予防効果には換算できない。
