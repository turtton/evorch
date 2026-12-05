# evorch config reference（v0.1）

設定は TOML。マルチソース・deep merge・version migration（ADR 0014）に基づく。
本書は `crates/config` の実装を正本とする利用者向けリファレンス。

## ソース層と優先順位（低い方から上書きされる）

1. **組み込み既定値**（`Config::default()`。全セクション省略可）
2. **ユーザ層**: `$XDG_CONFIG_HOME/evorch/config.toml`（未設定時は `~/.config/evorch/config.toml`）と、そのルートの `include` 配列が明示したファイル（配列順。[Include](#include-ユーザ層の追加ファイル) 参照）。`config.d/` は**自動では読まない**
3. **プロジェクト層**: `<project_dir>/.agents/evorch/config.toml` のみ（`LoadOptions.project_dir` で有効化）。`config.d/` も `include` も読まない
4. **環境変数層**（`crates/config/src/env.rs` 経由）
5. **CLI 上書き**（最優先。`LoadOptions.cli_overrides`）

プロジェクト層は `<project_dir>/.agents/evorch/config.toml` のみを読み込む。旧パス（プロジェクト直下の `evorch.toml` と `config.d/`）や `.agents/evorch/config.d/` は読み込まれない。プロジェクト層が受け付けるのは `version`・`role_profile` と `sandbox.cpu_limit`（共通設定には混ぜず、別に読む）だけで、ほかのキー（`include` を含む）は警告して無視する。`.agents/evorch/config.d/` に `*.toml` が残っているときは、`role_profile` と `sandbox.cpu_limit` を project の `config.toml` へ移すよう警告ログに出す（project に `include` は足せない）。

ファイル同士は順に deep merge（後勝ち）（`merge.rs` の `deep_merge`）。同名キーは後に読んだ層が上書きし、テーブルは再帰的に統合され、配列とスカラーは置き換わる。

### Include（ユーザ層の追加ファイル）

ユーザの `config.toml` の**ルート**（最初の `[table]` 見出しより前）に小文字の `include` 配列を書くと、そこに挙げたファイルがユーザ層として、本体のあとに配列順で読まれる。`include` は loader への指示で、実効 `Config` にも tool schema にも入らない。

```toml
include = ["config.d/*.toml", "~/dotfiles/evorch/work.toml"]
```

- **順序**: 既定値 → ユーザ本体 → `include` の各要素（配列順。glob は一致したファイル名の昇順）→ プロジェクト本体 → 環境変数 → CLI。後勝ち。各ファイルは従来どおりファイルごとに version migration を通す。
- **重複**: 同じ実体（symlink を解決した後）は**最初に現れた位置で一度だけ**読む。`A, B, A` で A が末尾で勝ち直すことはない。
- **欠落**: 直接指定したファイルが存在しなければ警告して続行する。glob が 0 件でもエラーではない。型違い（文字列でない）・空の要素・通常ファイルでない直接指定・権限エラー・不正な TOML・未来の `version` はエラー。
- **循環・入れ子の禁止**: 本体自身を指す指定はエラー。Include されたファイルに `include` キーがあれば（空配列でも）エラー。したがって入れ子にも相互参照にもならない。
- **相対パス**: 本体のあるディレクトリが基準（カレントディレクトリではない）。絶対パスと先頭の `~/`（`HOME`）だけを展開する。`~user`・環境変数・シェル構文は展開しない。
- **glob**: 最後のファイル名の部分だけが `*`（任意の長さ、0 文字を含む）と `?`（1 文字）を使える。どちらも先頭のドットにも一致する。ディレクトリ部の wildcard、`**`、`[...]`、`{...}`、末尾 `/` はエラー。1 つのディレクトリの通常ファイル（とそれを指す symlink）だけが対象で、再帰しない。
- **指定できる場所**: ユーザ本体だけ。プロジェクトの `include` は警告して無視し、パスは開かない。環境変数や CLI からファイルは追加できない。
- **信頼**: Include したファイルはユーザ本体と同じ権限の設定（実行する program、restart targets など）を供給できる。エージェントが書き込める場所（登録済みの project や許可ディレクトリの中）や、他人が書き換えられる場所は指定しない。信頼できる場所だけを指定する。
- **診断**: Include 先のファイルの内容は、エラーにも警告にも載せない。Include を 1 つでも読んだ構成の失敗は、どのファイルかを特定できないため、キーの path（provider 名や route 名などの利用者の名前は `<name>`）と種類（`unknown route`・`unknown field` など）だけを示す。構文エラーはファイル名と行・列だけ。
- **保存**: GUI と型付き保存が書くのはユーザ本体だけ。Include 先は書き換えない。編集対象のキーが Include 先にも定義されている provider プロファイルや名前付き role profile は、保存・改名・削除を拒否し、定義元のファイル名を示す。`include` 自体の変更は、ローカルで検証された操作でなければ候補のパスを開く前に拒否する。

**移行**: これまで `config.d/*.toml` を自動で読んでいた場合は、`config.toml` のルートに次の 1 行を足す（すべて明示済みでなければ、未指定のファイルがあるあいだ案内が出続ける）。

```toml
include = ["config.d/*.toml"]
```

すでに `include` がある場合は、2 つ目の `include` 行を作らず（TOML の重複キーになる）、既存の配列に `"config.d/*.toml"` を足す。`config.d` の中身が自動で読まれることも、自動で移行されることもない。本体の `agents` が旧 `config.d` にだけ定義した route などを参照している場合、更新後は core が起動時の厳格な読み込みで止まる（エラー文に上の案内が付く）。

この案内は次の 3 か所に出る。

- 起動・読み込み時の警告ログ: `Add include = ["config.d/*.toml"] at the top of config.toml, before any [table] to read the N file(s) in config.d that are no longer read automatically`（`include` がすでにあるときは `Add "config.d/*.toml" to the existing include list in config.toml (do not add a second include line) to read the N file(s) ...`）。
- Config file 画面の警告: 上と同じ手順に続けて `to read the N file(s) in config.d that are not read (a.toml, b.toml, c.toml and M more).`。直接指定したファイルが無いときは `Included file not found, so it is skipped: <path>`。最大 4 件・各 400 バイトまでで、保存を妨げる `problem` とは別に表示する。
- 読み込みが失敗したとき: 失敗の理由のあとに括弧で同じ案内を付ける（core の起動時の `load_strict` が止まっても、GUI を開かずに対処できる）。

## ルート構造 (`Config`)

```toml
version = 2          # スキーマバージョン（現在 2。ADR 0014。大きい/欠落は migration 経由）
include = []         # ユーザ本体だけ。読むファイルの一覧（上の「Include」参照）。実効設定には入らない

[providers.<profile-name>]   # マップキーがプロファイル名
[routing]
[panel]
[diagnostics]
[permissions]
[metrics]
[self_improvement]           # 既定で無効。候補とローカル下書きのみ
[storage.thread_index]       # 会話全文索引（既定で有効、論理予算 512 MiB）
[storage.thread_retention]   # 自動アーカイブ・期限削除・アーカイブ後の一時ファイル削除の猶予
[compaction.idle]            # 待機中の自動 compact（既定で無効）
```

通常の `Config::load` は未知キー・typo キーだけを無視し、`diagnotics`（ルート直下の typo）、`diagnostics.log_lvl`、`providers.foo.timeout` のような config path を警告ログへ出す。値はログに出さない。有効な provider・routing などの設定はそのまま読み込む。`Config::load_strict` と保存前の検証では未知キーも拒否する。いずれも deep merge と version migration の後のマージ済み値を検証する。

任意キーを許容するマップは `providers` のプロファイル名、`routing.routes` の route 名、`panel.keybinds` のキーのみ。未知キー以外の不正な値や平文 credential は通常の読み込みでもエラーになる。

version 管理 migration は起動時に適用（`migrate.rs`。古い version は現在値へ変換、未来の version はエラー）。

## providers（`ProviderProfileConfig`）

| キー | 型 | 説明 |
|---|---|---|
| `provider_type` | enum | anthropic / openai / openai-compatible 等（ADR 0004 の type） |
| `api_protocol` | enum | anthropic-messages / openai-chat 等（profile が protocol を選択） |
| `base_url` | string | エンドポイント（openai-compatible はここで切替） |
| `credential` | enum | **参照のみ。平文値は書かない**（ADR 0008） |
| `models` | string[] | この profile が提供するモデル id |
| `default_model` | string | 省略時の既定モデル |
| `edit_tool` | enum | モデルへ提示する編集ツール（`apply-patch` / `edit`）。省略可 |

### edit_tool（編集ツールの選択）

`edit_tool` は profile 直下とモデルエントリ（table 形式）の両方に書ける。値は `apply-patch`（Codex 準拠の `apply_patch`）か `edit`（文字列置換）で、それ以外の値は通常の読み込みでも `providers.<profile>.edit_tool` / `providers.<profile>.models[<i>].edit_tool` の config path 付きで拒否される。

```toml
[providers.openai]
type = "openai"
edit_tool = "edit"                      # profile 全体の指定
models = [
  { id = "gpt-5.5", enabled = true, edit_tool = "apply-patch" },  # モデル単位の指定が優先
  "gpt-6-astra",
]
```

解決順は model entry > profile > 既定判定。モデル ID は model entry の `id` と完全一致で照合され、`+fast` は特別扱いしない（残った `+fast` は literal な別モデル ID として扱う）。`speed` / `daybreak` 属性は `edit_tool` に影響しない。既定判定は、provider type が `openai` または `openai-codex` で、モデル ID が `gpt-<N>`（`gpt-` 直後の数字列で N≥5。例: `gpt-5`・`gpt-5.1-codex`・`gpt-6-astra`）のときだけ `apply-patch`、それ以外（`gpt-4.1`・`o3`・`gpt-oss-120b`、openai-compatible など他の type）は `edit`。モデル ID の `gpt-` 判定は大文字小文字を区別しない（runtime の model family 判定と同じく `GPT-5` も対象）。model entry の `id` との照合は完全一致。

GUI からの profile 保存・改名では、手書きの profile 直下の `edit_tool` は引き継がれる。モデルに見せるツール、履歴の再生、承認ポリシー、ファイル境界は `docs/apply-patch.md` を参照。

### credential (`CredentialRefConfig`、`type` タグ付き、kebab-case)

```toml
# OS キーリングから取得（優先）
credential = { type = "keyring", service = "evorch", account = "anthropic-personal" }
# 環境変数から取得
credential = { type = "env", var = "ANTHROPIC_API_KEY" }
```

### 平文 credential の明示拒否

ADR 0014 どおり credential は config に書かない。`providers.<profile>` 直下、およびその `credential` テーブル内に `api_key` / `api-key` / `token` / `secret` / `password` / `credential_value` などの credential-like なキーを書くと拒否される。キー名の照合は大文字小文字を区別せず、`-` と `_` は同一視される（例: `API_Key`・`api-KEY` も一致）。

```toml
[providers.foo]
api_key = "sk-..."   # 拒否される
```

拒否時のエラーには config path（`providers.<profile>.<field>`）と remediation 案内が含まれる。以下のいずれかの参照形式に置き換えること:

```toml
credential = { type = "keyring", service = "evorch", account = "..." }
credential = { type = "env", var = "..." }
```

## routing（`RoutingConfig`）

Logical route → 候補 profile の順序付きリスト。fallback は先頭から試行。

```toml
[routing.routes]
claude-main = [
  { profile = "claude-business", model = "claude-sonnet-4-5" },
  { profile = "claude-personal" },   # model 省略時は profile の default_model
]
```

| キー | 型 | 説明 |
|---|---|---|
| `routes.<name>` | `RouteCandidateConfig[]` | `profile`（必須）+ `model`（任意）の候補順リスト。`speed` と `daybreak` を属性として指定できる |

### 候補属性（`speed` / `daybreak`）

```toml
[routing.routes]
sol = [
  { profile = "codex-personal", model = "gpt-6-sol" },
  { profile = "codex-personal", model = "gpt-6-sol", speed = "fast" },
  { profile = "codex-personal", model = "gpt-6-sol", daybreak = "blue" },
]
```

| キー | 型 | 既定値 | 説明 |
|---|---|---|---|
| `speed` | enum (`"standard"` \| `"fast"` \| `"ultrafast"`) | `"standard"` | 処理速度。`standard` は `service_tier` を送らない。`fast` は `service_tier = "priority"`（`openai-responses` / `openai-completions` / `openai-codex-responses` で使用可）。`ultrafast` は `service_tier = "ultrafast"`（Codex `openai-codex-responses` 専用） |
| `daybreak` | enum (`"off"` \| `"blue"` \| `"red"`) | `"off"` | Codex の Daybreak（`openai-codex-responses` 専用）。`off` は `access_programs` キーごと送らない。`blue` は `{"cyber": "daybreak_blue"}`、`red` は `{"cyber": "daybreak_red"}` を送る |

- メンバー識別（`MemberKey`）は `(profile, 解決後の model ID, speed, daybreak)` の 4 要素になり、同一 profile・同一 slug でも属性が異なれば別のフォールバック候補および pin 対象になる（`role_profiles.<名前>.routing.routes` でも同じ）。
- `image_generation` モデルに非既定の `speed` / `daybreak` を指定した場合や、非対応プロトコルへ指定した場合は読み込み・保存時にエラーになる。
- Codex のカタログで非対応と確定した候補には推論 HTTP を送らず次候補へ進む。不明な場合は指定どおり送る（upstream Codex との意図的な違い）。
- 403 `access_program_not_enabled`（`rust-v0.171.0` ソース由来・未観測）時は該当 `MemberKey` だけを停止し、429 は `(profile, 実 slug)` 単位で属性をまたいで共有する。

### `+fast` からの手動移行手順

`+fast` 接尾辞は速度指定として使われなくなりました。**設定の自動書き換えや互換パーサは行われないため**、旧設定を利用している場合は以下の手順を手動で実施してください。

1. **`providers.*.models` と `default_model` を実際の slug にまとめる**
   `providers.<profile>.models` や `default_model` にある `<slug>+fast` 表記を、プロバイダが受け取る実際のモデル slug（例: `"gpt-6-sol"`）に統合する。重複した `<slug>` と `<slug>+fast` は 1 つの `<slug>` エントリにまとめる。
2. **必要な route 候補に `speed = "fast"` を加える**
   `[routing.routes.<名前>]` で従来 `<slug>+fast` を指していた候補を `model = "<slug>"` に変更し、`speed = "fast"` を付ける（プロバイダ固有の `-fast` / `-flex` や任意の route 名を一括置換しない）。
3. **名前付きの `role_profiles` とモデルごとの設定差を確認する**
   `role_profiles.<名前>.routing.routes` に残っている `+fast` 参照も同様に更新する。あわせて `model_tool_descriptions`、`edit_tool`、`context_window`、料金設定（`input_price` / `fast_price` など）、`preset` で `<slug>+fast` と `<slug>` に別設定を書いていた箇所を確認・統合する。
4. **保存済みの選択や pin を選び直す**
   スレッドに保存済みのチャット選択や route pin が `<slug>+fast` を指している場合は、新しい実 slug / 属性の候補を手動で選び直す。
5. **残った `+fast` は literal の slug として扱われる**
   移行後に設定ファイルへ残った `<slug>+fast` は、fast 速度の指定としては解釈されず、文字どおりの名前（literal の slug、既定の `speed = "standard"`）として通常の検証・送信が行われる。

## role_profiles（名前付き role 構成と project ごとの選択）

`role_profiles.<名前>` は `routing` と `agents` の組を名前付きで持つ。`default` は予約名で、ルートの `routing` / `agents` そのもの。使う構成は、ルートの `role_profile = "<名前>"`（ユーザ層。全 project の既定）か、project の `role_profile` で選ぶ。名前は `[a-z0-9_-]{1,64}`。

### 名前付き構成を作り、project ごとに選ぶ

1. **保存**: Model Settings の **New profile** で、選択中の構成を別名で複製して保存する。保存しただけではルートの `agents` / `routing` も project の選択も変わらない（全体の設定には反映されない）。名前付き構成の定義はユーザ層（本体、または `include` が指すファイル）にある。
2. **選択**: Project settings の **Role configuration** で名前を選ぶ。選択は `<project>/.agents/evorch/config.toml` の `role_profile` キーだけに保存する（`sidebar.json`・DB・GUI のローカル状態には持たない）。保存は、そのファイルの revision が読み込み時と同じときだけ行い、別窓や手編集と競合したら上書きせず読み直しを促す。`sandbox.cpu_limit`・コメント・ほかのキーは保持する。
3. **解除**: **Use global settings** を選ぶと、そのキーを削除する（`role_profile = "default"` を書くのではない）。未選択の project は、ユーザ層の選択（ルートの `role_profile`、なければ `default`）に従い、導入前と同じ実効値になる。選択されていないままの解除はファイルを作らない。

```toml
# <project>/.agents/evorch/config.toml
role_profile = "cheap"
```

- **候補**: ユーザ本体と、その [`include`](#include-ユーザ層の追加ファイル) が指すファイルが定義する名前の一覧（名前順）。Include 由来の構成も**選択できる**が、その**定義の作成・変更・削除は GUI からできない**（定義元のファイルを編集する。拒否時は `Role profile '<名前>' is defined in <ファイル>; edit that file instead.` と出る）。
- **未知の名前**: 手で書いた、ユーザ層に定義がない名前（削除済みを含む）は消さずに残し、その project は `default` で動く。Project settings に、その名前と `default` で動く理由を表示する。選択として保存できるのは、保存時点でユーザ層が定義している名前だけ。
- **書き込み先**: 登録済みの project の root だけ。クライアントからパスは渡さない。root や祖先が登録後にリンクになった場合、`.agents/evorch` がリンク・通常でないファイルの場合、core 自身の設定ディレクトリの中にある project は拒否する。

### 選択が効く run の範囲

選択は**これから起動する run** に効く。選択操作そのものは provider request を出さず、prompt cache の境界にもならない。

| run | 選択変更後の構成 |
|---|---|
| ループが生きている run（idle 待ちを含む） | 旧構成のまま。admission から終了まで同じモデル参照を使い、次の request も送信済みの prefix を延長する |
| 変更後に起動する run（旧構成の親が起動する子 run を含む） | 新しい選択の構成 |
| スナップショットから復元する run（core 再起動後、archive 済み thread の再開、完了済みの子への追送、質問回答後の子の継続） | 保存済みの現在の選択で構成し、route pin はその run の project のモデルへ戻す。pin 先が新しい chain に残らなければ role-chain model switch の境界が 1 回入る |
| 明示的な **Reload Models** | 旧構成の run にも届き、次の request から保存済みの選択（新構成）で動く。全 project が対象 |

選択の保存・解除は、その project だけを再構成する。ほかの project、trust、許可ディレクトリ、全体の Reload Models の挙動は変わらない。run ごとに旧構成を固定して保存する仕組みはない。

## panel（`PanelConfig`）

| キー | 型 | 説明 |
|---|---|---|
| `layout` | string | パネル配置プリセット名 |
| `keybinds` | map | キー → コマンド名 |

## diagnostics（`DiagnosticsConfig`）

| キー | 型 | 説明 |
|---|---|---|
| `log_level` | string | tracing レベル（debug/info/warn/error） |
| `log_dir` | string? | ログ出力先ディレクトリ（省略時は既定） |

## permissions（`PermissionConfig`）

| キー | 型 | 説明 |
|---|---|---|
| `preset` | string | approval 既定ポリシー（auto-allow / ask / deny の基準。v01-sandbox-approval） |

## metrics（`MetricsConfig`）

| キー | 型 | 説明 |
|---|---|---|
| `enabled` | bool | downsampled metrics とリクエスト単位の usage ledger 記録の有効化（ADR 0012） |
| `retention_days` | u32 | usage ledger のリクエスト単位の行を保持する日数（既定 90）。過ぎた行は日次集計 `usage_daily` へ畳み込む。0 は畳み込みを無効化 |

## self_improvement（`SelfImprovementConfig`）

`[self_improvement]` は **既定で無効**。`enabled = false` では候補収集・ドラフト生成を含め完全に停止する。
Phase A は evidence に基づく改善候補とローカルの packet / issue 下書きのみを扱い、GitHub issue の自動作成・公開は行わない。公開には ADR 0011 の確認ゲートが適用される。

| キー | 型 | 既定値 | 説明 |
|---|---|---|---|
| `enabled` | bool | `false` | 自己改善ドラフト生成の有効化 |
| `draft_dir` | string? | 未指定 (`None`) | runtime が storage dir 配下の既定位置に解決 |
| `max_candidates` | u32 | `200` | プロジェクトあたりの候補保持上限（1..=10_000） |
| `evidence_max_bytes` | u32 | `2048` | 候補 1 件あたりの evidence 最大バイト数（256..=65_536） |
| `daily_limit` | u32 | `20` | 1 日あたりの新規候補作成上限、UTC 日替わり（1..=1_000） |
| `duplicate_cooldown_secs` | u64 | `86_400` | 同一 dedup_key の再作成クールダウン秒数（60..=31_536_000） |
| `collect_diagnostics` | bool | `true` | Diagnostic イベントからの収集（`enabled = false` なら無効） |
| `collect_lessons` | bool | `true` | 承認済み lesson からの収集（`enabled = false` なら無効） |

範囲外の値は無効時も読み込み・保存で拒否し、丸めない。スキーマ再生成コマンドは後述の [JSON Schema](#json-schema) を参照。

## compaction.idle（待機中の自動 compact）

会話が完了ターンで入力待ちに入っている間に、prompt cache が切れる直前の cache を使って履歴を要約し、次のリクエストが全文を払い直さないようにする機能。**既定で無効**。有効にしても、通常の `compaction.enabled = false` が常に優先する。通常の自動 compaction（`threshold`、`model_overrides`）の意味は変えない。

```toml
[compaction.idle]
enabled = true
threshold_percent = 40          # 整数 1..=70、既定 40

[compaction.idle.providers."work-claude"]
delay = 4                       # 分。省略 / "inherit" = 継承

[compaction.idle.providers."work-claude".models]
"claude-opus-4-7" = 55
"claude-haiku-4-5" = "off"
```

| キー | 型 | 既定値 | 説明 |
|---|---|---|---|
| `enabled` | bool | `false` | 全体スイッチ。実行中の変更も待機中の run に反映する（Off は未発火の予約を直ちに消す） |
| `threshold_percent` | 整数 | `40` | context 使用量がこの割合（等号を含む）以上のときだけ対象。1..=70 |
| `providers.<profile>.delay` | 分 / `"off"` / `"inherit"` | 継承 | provider（設定したプロファイル名）単位の時間 |
| `providers.<profile>.models.<model-id>` | 分 / `"off"` / `"inherit"` | 継承 | 実モデル ID 単位の時間。`/` や `.` を区切りとして再解釈しない |

- **時間の解決順**はモデル → provider → provider 種別の既定。provider が `"off"` でもモデルの分指定は有効。分は 1..=1440 の整数で、`0` を Off の代わりに使えない。範囲外・型違いは無効時も読み込み・保存で拒否する。
- **種別の既定値**: Claude サブスクリプション 55 分（cache marker が 1h のため）、Anthropic API・OpenAI・OpenRouter 4 分（通常の 5 分 − 1 分。API のモデル別 1h cache を使う環境は明示指定する）、Codex サブスクリプションと cache 寿命の根拠がない種別は Off。明示の分指定はどの種別にも設定できるが、wire を検証していない protocol では **prefix 再利用は未検証**。cache hit そのものは保証しない。
- **時間の起点は、その run で最後に成功した通常リクエストの送信時刻**（応答完了時刻でも、待機開始時刻でもない）。発火は適格な待機（非 archive の会話 root の完了ターン待ち）に限る。待機に入ってから**最低 60 秒（内部定数）は送らない**。発火予定は `max(cache 期限, 待機入場 + 60 秒)` で、これが `cache 期限 + 30 秒` を超える場合、またはすでに期限を過ぎている場合はその回を見送る。OS の suspend 後に期限を `delay + 30 秒` 超えて起きた timer も送らず、予約を消す。
- 要約は、最後の成功リクエストの system・tools・設定・送信先を変えずに、最終 assistant 応答と一時的な要約指示を末尾に足して送る。Codex を明示指定した場合も、同一モデルのテキスト要約を使う（ADR 0030 追補）。tool call を含む応答、空・長さ超過・異常終了は成功扱いにしない。
- **入力との競合**: 履歴置換が確定する前に入力が届いたら、要約リクエストは待たずに中断・破棄し、旧履歴のまま入力を通常どおり処理する（区切りは出ない）。確定した後に届いた入力は新しい履歴に続く。idle の試行は `max_compactions_per_run` の残数を消費しない。
- **archive 済みの thread は対象外**。archive の判定は host の `sidebar.json`（family 継承と lane close を含む実効状態）で、SQLite の投影ではない。確認できない場合は予約しない。予約中に archive されたら予約を消し、unarchive しても同じ予約は再生しない。
- 予約・時刻・取消状態は incarnation ローカルで永続化しない。core の終了・handoff・復旧で予約は失われ、再起動後に追い掛けて送ることはない（復旧後に新しく応答を終えて初めて予約する）。

### GUI（workbench protocol 20）

- **Features**（⚙ → Features）の「Idle compaction」カードで全体スイッチだけを切り替える（既定 Off）。Off の間は Model Settings に **Compaction** 節を出さない。保存は他の Features と同じ経路（writer lock・expected revision・strict 検証・atomic write）で `config.toml` の `[compaction.idle]` だけを編集し、実行中の core には保存と同時に反映する（再起動不要）。
- **Model Settings → Compaction** は provider → モデルの木で、各行を Inherit / Custom（分入力は Custom のときだけ）/ Off から選び、Effective 列に実際に使われる分（または off）を出す。provider 種別の既定値は core が供給し GUI では計算しない。節が編集するのは閾値と変更した行だけで、他の設定・コメントは書き換えない。保存後に他の client が全体を無効化した場合、古い draft は保存しない。文言の「分」は最後のリクエストからの設定時間で、待機に入ってからの時間ではない。
- **残り時間**: core が予約を確定した適格な待機中だけ、chatbox 下の状態行と Agents カードに `compact in 12m`（切り上げの分）を出す。値は 60 秒の最低待機を反映した発火予定で、core が予約・取消のときだけ `RunSummary.idle_compact_due_at` として送る（毎分のイベントはない）。thread 一覧には出さない。GUI の時刻は表示専用で、発火の判定には使わない。
- **Compaction カード**: compact は作業を始めた操作ごとに会話内へ 1 枚のカードで出す（キーは run と operation。guard・閾値・cut で作業前に却下されたものは出さない）。作業中は `Compacting context…`・スピナー・経過時間（この窓が最初に受け取った時点からの GUI 時計。進捗率は出さない）。モデル要約は `Summarizing context…` と書き途中の本文（retry で前の本文は捨てる）。成功は確定行が `Context compacted` に置き換わり、理由（自動・手動・agent・モデル切替・idle）と前後の token 数を出し、閉じた `Details` に範囲・閾値・窓・checkpoint・要約（plain text。公式 compaction は固定説明のみ）を持つ。idle は月アイコンと `while idle (55 min)` で、分は発火に使った有効 delay の設定値（実測の待機時間ではない）。失敗・中断は `Context compaction did not complete` を会話末尾の live 要素として出すだけで履歴には残らず、その run の次の assistant 確定行か次の別の compaction 開始で消える（user の確定行や別 run の行では消えない）。
- protocol 版を 19 → 20 に上げたため（compaction のライブ状態と確定行の拡張）、**core と GUI の cold 再起動が必要**（片方だけの更新は handshake で拒否される）。

## storage.thread_index（`ThreadIndexConfig`）

会話全文索引（`thread_grep` の索引、ADR 0041 Phase B）の設定。user / env / CLI 層で設定でき、project 層の値は無視する（DB はユーザー単位で共有するため）。

| キー | 型 | 既定値 | 説明 |
|---|---|---|---|
| `enabled` | bool | `true` | 索引の作成・更新。`false` でも会話と note の正本は保存する |
| `max_bytes` | u64 | `536_870_912`（512 MiB） | 索引の論理予算（1_048_576..=10_737_418_240）。物理ファイルサイズではなく、本文・属性・per-block / per-run overhead による論理会計（`ACCOUNTING_VERSION=2`、FTS 係数なし）に対する上限。超過時は作成時刻の古い run から索引を外す |

範囲外・負・型違いの値は無効時も読み込み・保存で拒否し、丸めない（`0` で無効化する書き方は不可。`enabled = false` を使う）。現時点では型・検証・既定値だけで、writer へは未配線。ADR 0041 順序 7 で、GUI 起動時に `Storage::open` へ渡す `StorageConfig.thread_index` へ写して反映し、実行中の変更は writer の `apply_index_settings` で writer コマンド順に取り込む。

## storage.thread_retention（`ThreadRetentionConfig`）

スレッドの自動アーカイブ、アーカイブ済みスレッドの期限削除、アーカイブ後の一時ファイル削除の設定。いずれも `u32` の日数（1 日 = 24 時間）で、core の起動時に反映する。負・型違い・範囲外は拒否する。

| キー | 既定値 | `0` の意味 | 説明 |
|---|---|---|---|
| `auto_archive_after_days` | `7` | 新規の自動アーカイブをしない | 最終活動から自動アーカイブするまでの日数 |
| `archived_delete_after_days` | `7` | 新規の削除確定をしない | アーカイブからスレッドを削除するまでの日数 |
| `tool_body_delete_after_days` | `7` | 本文除去だけをしない | 最終活動から Tool の長い表示用本文を除去する日数 |
| `archived_temp_file_delete_after_days` | `1` | **猶予なし**（削除の無効化ではない） | アーカイブから、そのスレッドの scratch ディレクトリと添付ファイルを削除するまでの日数 |

`archived_temp_file_delete_after_days` は、他のキーと違って `0` が「猶予なし（アーカイブ後の最初の機会に削除）」を意味する。アーカイブ自体（手動・自動・lane の close）は即時のままで、猶予はファイルの削除だけを遅らせる。

- **起点**: 通常の family アーカイブは sidebar に保存された family のアーカイブ時刻（秒）。lane の close だけによるアーカイブは、lane 台帳と一致した現在の close の時刻（ns、複数あれば最古）。family がアーカイブ中は family の時刻だけで判定する。時刻を持たない古いアーカイブは猶予を過ぎたものとして扱う。
- **復元**: 猶予中に復元（unarchive・pin・lane の再開）するとファイルは残る。猶予後の復元は、従来どおり残った添付の削除を先に完了する。再アーカイブは新しい時刻から数える。
- **再試行**: 期限の記録や専用の worker はなく、既存の archive cleanup の巡回と core 起動時の整理がその都度時刻を比べる。猶予の終了前には削除しないが、終了直後に削除することは保証しない（巡回の順番、使用中の run、core の停止中など）。
- **cold start**: 猶予が正のとき、起動時の scratch 整理は猶予中のアーカイブ（と、現在の close と照合できない close アーカイブ）を残す。未投影の lane close がある起動や、存在する sidebar を読めない起動では、root 全体の scratch 整理を次の起動へ見送る。起動時の添付整理は猶予を過ぎた family アーカイブだけを対象にする。
- **猶予と無関係な削除**: スレッドの削除確定（tombstone）後の回収と明示的な破棄は猶予を待たない。

GUI の Features 画面には項目がなく、画面が他の項目を保存してもこのキーはファイルの値のまま残る。

```toml
[storage.thread_retention]
archived_temp_file_delete_after_days = 1   # 0 で猶予なし
```

## Web ツールのネットワーク設定

`[sandbox]` の `web_tools_enabled` は既定で `true`。`false` にすると、
新規 run の Web ツール一覧から `web_search` / `web_fetch` を外し、既存 run の
呼び出しも実行時に拒否する。CLI では `--web-tools-enabled true|false` で
起動時の設定を上書きできる。

Web ツールの権限は run 全体ではなく呼び出しごとに判定する。
ロールが `web_search` を持ち、ツールポリシーが自動許可なら検索を実行する。
`sandbox.escalation_approval` は昇格 shell（昇格 job の stdin / close を含む）、
境界外の read / grep / write / edit、ツールポリシーが自動許可の
`web_fetch` / `browser_navigate` / `browser_upload_file` に共通の審査モード。

| 値 | 対象呼び出しの判定 |
|---|---|
| `auto`（既定） | reviewer が判定。Web の重大リスク承認は本人確認へ、通常の拒否・審査エラーは実行しない |
| `user` | 毎回本人確認。upload は受取先 frame の origin、ファイル名、サイズを表示 |
| `off` | 毎回拒否。新しい URL を `browser_navigate` で開けないが、検索や開いているページの click / 戻る / 進むはこの設定の対象外 |
| `yolo` | reviewer・本人確認なし。sandbox、NetworkGuard、upload の境界・32 MiB 上限・既知 credential 検査・file input 確認などは有効 |

`yolo` でもツールポリシーの `Deny` は拒否し、Web/MCP scope の `Ask` は本人確認のまま。
MCP server の永続承認、評価開始・設定適用、`ask_user` の本人回答も独立している。
NetworkGuard の loopback / RFC1918 許可は維持され、`yolo` では reviewer が
こうした宛先や依頼外のファイル送信を止めない。shell を持たない WebResearcher
には新しい無審査送信経路になる。評価の thread replay は `off` を維持し、
runner 内部指定の `web_fetch` のみ自動 URL 審査を行う。
各判断は run ID、call ID、引数、判定元とともに診断イベントへ記録する。

`shell` の通信はコマンドの `sandbox_access = "network"` で要求する。
既定の `isolated` は通信を分離する。`network` はファイルシステムの分離を
保ったまま当該コマンドだけ通信を許可し、`unsandboxed` は両方の分離を外す。
後者 2 つは空でない理由が必要で、呼び出しごとに上表の判定が適用される。

## JSON Schema

`Config` から `schemars` で自動生成した JSON Schema を versioned artifact として公開している（ADR 0014）。

- **公開 artifact**: [`docs/config/evorch-config-v3.schema.json`](../../../docs/config/evorch-config-v3.schema.json)。ファイル名の `v{n}` は `Config` の `CURRENT_VERSION` に対応する（version bump 時は新しい `v{n}` 名の artifact を追加する）。
- **再生成**: `cargo run -p config --example dump_schema -- docs/config/evorch-config-v3.schema.json`。生成は deterministic（byte-identical）で、CI が checked-in artifact との drift を検査するため手編集は不可。引数なしで実行すると標準出力に出る。
- **エディタでの利用**: 設定ファイルの先頭に schema directive を書くと補完・検証が有効になる（taplo / Even Better TOML 拡張）。

  ```toml
  #:schema <このリポジトリへの相対パス>/docs/config/evorch-config-v3.schema.json
  ```

  `#:schema` には設定ファイルからの相対パスまたは URL を指定できる。

## 関連

- [ADR 0004: Provider Type / Profile / Logical Model / API Protocol の分離](../decisions/0004-provider-routing-separation.md)
- [ADR 0008: 脅威モデル](../decisions/0008-threat-model-phased-adoption.md)
- [ADR 0014: config アーキテクチャ](../decisions/0014-config-architecture.md)
- [features/provider-routing/overview](../features/provider-routing/overview.md)
