# ADR 0030: ロール単位のモデルチェーンと同一モデルの経路プール

## Status

Accepted（2026-10-12）。利用者との設計相談で方針に合意した。[ADR 0004](0004-provider-routing-separation.md) の「current provider profile → same model / another profile → alternative logical model」というフォールバック順を、設定と実行時の挙動として具体化する。

## Context

`routing.routes.<名前>` は候補リスト（provider profile + model + reasoning_effort）で、ロールは `logical_model` で 1 つの route を指す。実際の設定では route がほぼ「同じモデルへの冗長経路」（例: `sol` = codex-work → codex-personal）として使われている。一方で、別モデルへの切り替えも同じ route に混ぜるしかなく、`kimi-k2` という名前の route に `gpt-6.1-sol` が入るように、名前と中身がずれていた。

2 つのフォールバックは性質が違う。

| | 同じモデルの冗長経路 | 別モデルへの切り替え |
|---|---|---|
| 名前 | 何であるか（モデル名） | 何に使うか（ロール） |
| セッション途中の切り替え | ほぼ無害 | prompt cache、thinking block、context window、料金が変わる |
| 推論強度 | モデルの属性ではない | ロールとモデルの組で決まる |

route から route を参照する案も検討したが、依存関係が任意のグラフになり、循環や優先順位の解釈が難しくなるため採用しない。

運用で次の問題も確認した（thread-124 のエスカレーション先、2026-10-12）。

- Kimi サブスクリプションの quota 切れは HTTP 403 で返り、`Auth` に分類される。レスポンスボディはイベントにも run にも残らず、quota 切れと認証エラーを区別できない。
- プロファイルの状態を持たないため、新しい run が毎回 quota 切れのプロファイルを最初に叩く（`k3 403 → neuralwatt` が約 15 秒おきに繰り返された）。
- session affinity はメモリ上にしかなく、再起動や設定の再構成でピンが消える。スナップショットの `selected_model` は表示にしか使われていない。
- Codex 公式 compaction の結果は暗号化された blob で、Anthropic / OpenAI 互換の wire は警告だけ出して捨てる。Codex で compaction したセッションが他プロバイダへ移ると、圧縮済みの文脈が黙って消える。

## Decision

### 2 層に固定する

- **Tier 1: 経路プール（`routing.routes`）**。同じモデルへの経路だけを並べる。候補は `profile` と `model` に加えて `speed` / `daybreak` の属性を持ち、`reasoning_effort` は持たない。速度・料金の区分（候補の `speed`、プロバイダ独自の `-flex` / `-fast` など）は経路の属性としてプール側に残す。コスト管理のため、ロール側では切り替えない。候補は `(profile, 解決後の model ID, speed, daybreak)` の 4 要素で識別される。詳細は末尾の追補を参照。
- **Tier 2: ロールのチェーン（`agents.*.models`）**。Tier 1 の名前を優先順に並べ、要素ごとに `reasoning_effort` を指定する。チェーンは Tier 1 だけを参照でき、チェーンがチェーンを参照することはできない。深さは常に 2 で、循環は起きない。
- 名前付きのチェーンは作らない。チェーンの名前はロール（とカテゴリ）そのものである。ロールのセットを切り替えたい場合は既存の `role_profiles` を使う。

```toml
[[routing.routes."moonshotai/kimi-k3"]]
profile = "kimi"
model = "k3"

[[routing.routes."moonshotai/kimi-k3"]]
profile = "neuralwatt"
model = "kimi-k3"
auto = true

[agents.roles.planner]
models = [
  { route = "moonshotai/kimi-k3", reasoning_effort = "high" },
  { route = "anthropic/claude-fable-5-1", reasoning_effort = "medium" },
]
```

- `models` を省略したロールは、従来どおりロール名と同名の route を 1 要素のチェーンとして使う。
- 設定スキーマは v3 とする。v2 → v3 の移行は、各ロールの `logical_model = "x"` を `models = [{ route = "x", reasoning_effort = <x の候補の effort> }]` に書き換え、route 側の `reasoning_effort` を削除する。同じ route の候補間で effort が異なる場合や、参照先 route が同じファイルにない場合は、移行内容を警告する。

### フォールバックは一周だけ回る

チェーンは実行時に「Tier 1 の候補を連結した列 + プールの境界」に展開する。

- 位置 i で失敗したら i+1 から末尾まで試し、先頭に戻って i-1 まで試す。元の位置まで戻ったら打ち止めにして、エラーとして返す。元の位置は、失敗が一時的なもの（429・5xx・timeout・transport）だった場合に限り、一周の最後にもう一度試す。
- 各メンバーは一周につき 1 回だけ試す。クールダウン中のメンバーはリクエストを送らずに飛ばす。
- プールの境界は、この一周の中でプールの全メンバーが失敗済みかクールダウン中になったら、失敗の種類に関係なく越える。障害で作業が止まるなら冗長性を用意した意味がないためである。
- 例外として、Retry-After が短い（既定 30 秒以下）一時的な失敗でプールが尽きた場合は、プールを越える前に一度だけその時間待って再試行する。短い障害で長いセッションが高価なモデルに移るのを避けるためである。
- 成功したメンバーにピンを移し、元には戻さない。プロバイダやモデルをまたぐ切り替えは cache を壊すので、頻繁に行わない。新しいセッションはチェーンの先頭から解決する。

### プロファイルの状態とエラーの分類

- `RequestFailed` に、secret-guard で伏せて短く切り詰めたエラー詳細を残す。
- 失敗の分類はプロバイダ種別ごとの規則を持つ。Kimi サブスクリプションの 403 は、ボディが利用上限を示す場合 `Quota` とする。
- プロファイル単位のクールダウン状態を runtime 内に持つ。`Quota` はプロファイル全体、`RateLimited` は（プロファイル, モデル）単位で止める。期間は Retry-After やリセット時刻があればそれに従い、なければ設定の既定値を使う。一般の `Auth` は固定 60 秒でプロファイル全体を止める（設定不可）。詳細は末尾の追補を参照。クールダウンは永続化しない。

### ピンを永続化する

- ピン（チェーン内の位置、プロファイル、具体モデル）を run のスナップショットに保存し、復元時に affinity へ戻す。
- 復元時にピン先が使えない（クールダウン中、設定から削除済みなど）場合は、復元を切り替えとして扱い、通常のフォールバックと同じ手順を通す。

### compaction はチェーンで行い、切り替え時は元の履歴から要約し直す

- 要約のモデルは、①その場のプロバイダの公式 compaction → ②実行中ロールのチェーン（使える状態で、context window が入力より大きいメンバー）→ ③構造的要約、の順で選ぶ。構造的要約はモデルを使わないので必ず完了する。
- `agents.roles.compactor` を設定した場合だけ、②をそのチェーンに置き換える。
- 切り替え（フォールバック・復元）の直前に、切り替え先が解釈できないブロック（Codex の compaction blob など）を含む checkpoint があれば、blob ではなく **その checkpoint が覆う元のメッセージ** を入力にして要約し直し、テキストの checkpoint に置き換える。元の履歴は `RunContext.messages` と run スナップショットに残っている（`crates/runtime/src/context.rs` の `apply_checkpoint`、`crates/runtime/src/restore.rs` の書き出し）。
- 切り替え後の履歴が切り替え先の context window × 閾値を超える場合は、送信前に通常の compaction を行う。
- 切り替えた時点で cache はどのみち失われるので、ここでの compaction は追加の cache 損失にならない。AGENTS.md の cache 契約上も、切り替えは明示的な境界として扱う。

### スレッドの次回選択の採用（ADR 0045 E1）

- model／effort／Role default の保存は実行中の選択を変更しない。次の通常ユーザー入力が採用され、適用済みの選択値と異なるとき、その最初の request の前に既存の `prepare_model_switch` を通す。同じ実効モデルを別の選択値で指定した場合も、この境界を一度許容する。
- 編集インターフェース、編集呼出し、opaque checkpoint の replay が互換なら、replay reset と必要時の context fit のみを行い、履歴置換用の再要約を必須にしない。非互換な編集・opaque checkpoint は既存の再要約条件に従う。
- この境界は既送信履歴、ToolResult、system、tool schema、cache affinity key の独自な変更を許可しない。境界後の通常 request は新しい prefix を維持する。
- 選択の保存だけ、内部 wake、Continue、goal 投入、設定 reload は E1 の追加トリガではない。設定 reload や routing fallback、直接の `set_model_preference` は既存の切替判定を維持する。
- 採用後・最初の送信前の再起動では、snapshot の適用済み選択と最小の transition 証拠（直前の選択、準備済みか）を保持する。旧 provider input は旧選択で厳密に検証し、新選択の検証や現在の権限検証を省略しない。未送信のスレッド保存値で復元時の選択を上書きしない。

### 同一モデルの自動グルーピング

- プロバイダを追加したりモデルを有効にしたりした時点で、models.dev の `canonical_model_id` を引き、同じ canonical id（と速度区分）のプールがあれば最低優先度に `auto = true` で書き込む。ロールが参照していないプールは作らない。
- models.dev のどのプロバイダとして照合するかは `ProviderTypeConfig::models_dev_provider_candidates` に従い、対応表がなければプロファイル名や一意一致で推定する。
- 同じプロファイル内で、有効なモデルのうち複数が同じ canonical id に当たる場合（例: `k3` と `k3-256k`、`kimi-k3` と `kimi-k3-flex`）は自動で入れず、利用者に選ばせる。canonical id は「同じ重み」を表すだけで、context window や料金区分までは同じとは限らないためである。
- 設定を読むたびに計算し直す方式は採らない。`kimi-for-coding` のように中身が入れ替わるエイリアスで、プールの構成が黙って変わるためである。models.dev 側で canonical id が変わったら、警告だけ出す。
- `family` は粒度が粗すぎる（`kimi-k2` に 2.5〜2.7 が含まれる）ので使わない。canonical id がないモデルは自動で入れない。
- context window はプール単位ではなく、メンバー単位で判定する。

## Consequences

- route の名前を「何であるか」、チェーンを「何に使うか」に分けられ、名前と中身のずれが解消する。
- `reasoning_effort` を設定する場所がロール側に移る。同じモデルでもロールごとに推論強度を変えられる。
- 移行は 1 ファイル単位で行うため、route と agents を別の層に書いている場合は移行内容の確認が必要になる。
- フォールバックの一周と Retry-After の待機で、全滅時にエラーが返るまでの時間が延びる。
- 実装は 4 段に分ける。①エラー詳細と分類・クールダウン、②設定 v3・ルーター・ピンの永続化、③compaction、④自動グルーピングと GUI のチェーン編集。

## Related

- [ADR 0003](0003-cache-first-context-engine.md)、[ADR 0004](0004-provider-routing-separation.md)、[ADR 0013](0013-model-catalog.md)、[ADR 0014](0014-config-architecture.md)、[ADR 0027](0027-restore-contract.md)
- [design-rationale: Provider routing](../dev/design-rationale.md#provider-routing)
- [design-rationale: Context engine](../dev/design-rationale.md#context-engine)

> [ADR 0046](0046-development-roles-and-review-rounds.md) により一部改訂: 最終レビューのモデル候補は Reviewer 自身でなく、対象 Worker の binding にある対抗候補列から解決する。

## 追補: モデル系統別の System 指示

Run の開始時に、実際の invocation で解決したメンバーから family 基礎文とモデル用 preset を選ぶ。モデル用 preset は entry の `preset`、当該 binding の `family_presets`、同梱既定の順で一つだけ選ぶ。明示的な初回モデル指定は entry の指定を借りない。Reviewer base の同梱既定は `gpt`（GPT-5 以降）だけに適用する。

開始時の全候補と全 6 系統の本文を、単一 System 内の置換範囲および適用済み宛先と共に保存する。固定表の上限は直列化後 131,072 バイト。共有 preset、category、Intent Gate、rules や skills などは切り替えない。routing は live のままで、既知宛先は固定済みの選択、未知宛先は固定済みの系統表を使う。

実際のチェーンメンバーが変わる場合だけ、preflight と実送信前に照合し、送信前に二枠を選び直す。元の履歴を再要約または compact する必要があれば同じ境界で準備し、候補 System と replay 状態を一緒に確定する。pin は次に試す宛先であって、適用済みの証拠ではない。fork は固定表を継ぐが pin は継がない。固定表のない旧 run は選び直さずに継続する。

E1 の往復、通常の compaction、Responses scope の変更、tools-only 境界は System の選び直しを許さない。ツール説明、ツールの順序、開始時系統に依存するツール追記と compaction 方針文、affinity key はこの追補によって変えない。

## 追補: 候補属性（`speed` / `daybreak`）と 4 要素のメンバー識別

- **候補の属性と `+fast` 廃止**: Tier 1（`routing.routes`）の各候補に閉じた列挙値 `speed = "standard" | "fast" | "ultrafast"`（省略時 `standard`）と `daybreak = "off" | "blue" | "red"`（省略時 `off`）を追加する。`model+fast` 接尾辞は廃止し、`model` にはプロバイダが受け取る実 slug を指定する（残った `+fast` は速度指定ではなく literal の slug として扱う）。`ultrafast` と非 `off` の `daybreak` は Codex（`openai-codex-responses`）専用、`fast` は `service_tier` を送れるプロトコル（`openai-responses` / `openai-completions` / `openai-codex-responses`）専用、画像生成候補には非既定値を指定できない。
- **4 要素の `MemberKey`**: メンバー識別 `MemberKey` を `(profile, 解決後の model ID, speed, daybreak)` に拡張する。同一 profile・同一 slug でも属性が異なれば別のフォールバック候補および pin 対象となる（`reasoning_effort`、preset、候補番号、`auto` は含めない）。`model_grouping` の自動グルーピングは非既定値を推測せず、手動で属性を分けた行を統合しない。
- **事前判定と送信規則**:
  - `standard` / `off` は能力判定の対象外とし、常に送信可能とする（`off` では `access_programs` キー自体を送らず、`standard` は `service_tier` を送らない）。
  - カタログ（`service_tiers[].id` / `available_access_programs.cyber`）で**非対応と確定**した候補には推論 HTTP を送らず、非一時的な候補失敗として次候補へ進む（単独・全滅・明示選択は理由付きエラー）。
  - カタログ情報が欠落・破損・未取得等で**不明**な場合は、**指定どおり送信する**（未広告・不明時に標準へ落とす upstream Codex とは意図的に異なる）。
- **403 と 429 の health 範囲**:
  - Codex の非 `off` 候補が HTTP 403（`/detail/code`・`/error/code`・`x-error-json` の `error.code`）または SSE 失敗由来の HTTP 400 で正確に `access_program_not_enabled` を返した場合のみ、一般 `Auth`（profile 全体停止）から分離し、その `MemberKey` だけを当該 run の health 寿命まで停止する（永続化しない）。なお 403 / ストリーム拒否の形状は `rust-v0.171.0` のソース・テスト由来であり、実サブスクリプション backend では未観測である（`docs/codex-compatibility.md`）。一般の 403 や `off` 候補の 403 は従来どおり profile 全体を停止する。
  - `RateLimited`（429）は従来どおり `(profile, 実 slug)` 単位で冷却し、同じ profile・slug であれば `speed` / `daybreak` 属性をまたいで共有する。
- **`+fast` からの移行（手動）**: 自動の書き換えや互換パーサは行わない。利用者は手動で ①`providers.*.models` / `default_model` を実 slug に集約、②必要な route 候補に `speed = "fast"` を追加、③名前付き `role_profiles` やモデル別設定（`model_tool_descriptions` / `edit_tool` / `context_window` / 料金 / `preset`）の差を確認、④保存済みの選択や pin を選び直す。残った `+fast` は literal の slug として扱われる。

## 追補: 待機中の自動 compact（idle）の要約モデル

`[compaction.idle]`（[config-reference](../config/evorch-core.md#compactionidle-automatic-compact-while-waiting)）による待機中の compact だけは、上記の選択順（公式 compaction → チェーン → 構造的要約）の例外とする。

- 要約は **最後に成功した通常リクエストと同じ profile / モデル**へ、そのリクエスト（system・tools・`tool_choice`・設定・送信先は不変）に最終 assistant 応答と一時的な要約指示を足して送る。目的は、cache が切れる直前に旧 prefix の cache を使うことだからである。別モデル・別 system への送り直しはしない。
- 公式（native）compaction は使わない。部分範囲だけを置き換える checkpoint に旧 prefix 全体から得た不透明 blob を入れると、保持する tail が二重になるため。Codex を明示の分指定で有効にした場合も同一モデルのテキスト要約を使う。
- モデル要約の失敗（tool call・空・異常終了・timeout）は構造的要約へ落とす。入力による中断はこの fallback の対象にせず、候補ごと破棄して旧履歴のまま入力を処理する。
- 手動・通常自動・agent 起因・モデル切替の選択順は変えない。idle の成功は通常の compaction と同じ history-replacement boundary 一回であり、次のリクエストが新しい checkpoint の prefix を作る。

## 追補: 一般 Auth クールダウンの固定 60 秒化（PR #1296 / issue #1292）

PR #1296 により、「Auth は設定の再読み込みまで止める」という従来の決定を、一般の provider 認証失敗について次のように改訂する。

- HTTP 401 / 403 の一般 `Auth` は、会話・画像生成のどちらも同じ run 内でプロファイル全体を固定 60 秒停止する。`Retry-After` や `routing.cooldown` の設定値は使わず、Auth 用の設定項目も設けない。
- 60 秒の期限が過ぎるとその run の次の要求から候補として使える。期限経過だけでは要求を自動再試行しない。再度 Auth 失敗が記録された場合は、その失敗時点からの 60 秒を記録し、既存のより遅い期限を短縮しない。
- Kimi サブスクリプションの HTTP 403 が利用上限を示す場合は従来どおり `Quota` とし、この Auth cooldown の対象にしない。Codex の非 `off` Daybreak で正確な `access_program_not_enabled` が返る場合も、上記の一般 Auth ではなく、候補メンバー単位で run の health 寿命まで止める既存規則を維持する。
- health は run ごとのメモリ上の状態であり、別 run には引き継がれない。runtime の再構成でも状態は引き継がない。
