# UI デザインガイドライン（現状の明文化）

evorch のネイティブ GUI（egui、`crates/gui`）と Web UI（`crates/workbench-web/assets`）が**現在実装している**見た目の規則を書き留めた文書。後続の Web UI 再構築の前提資料として使う。

- 本文は現状の実装を記録し、ここに書く値・規則は実装を読んで確認したものだけである。今後の UI 文言・操作には末尾の「UI 文言方針」を適用する。
- 「修正候補」は現状の不統一の記録であり、直す決定ではない。
- 見本は [`assets/ui-guidelines-mock.html`](assets/ui-guidelines-mock.html)（ブラウザで開く単体 HTML。テーマ切替あり）。部品ごとに使用トークンを注記している。mock は実装からの近似を含む（フォントは system 代替、Phosphor グリフは代替文字など）ので、値の正は本書の表と実装側とする。
- ペイン内リストの高さとページ読み込みの詳細は [`gui-layout-notes.md`](gui-layout-notes.md) に残し、本書は重複させず参照だけにする。
- 2026-09 の調査レポート [`ui-ux-design-patterns.md`](ui-ux-design-patterns.md) は再設計前の調査で、行番号や値が現状と異なる場合がある。値は本書と実装を優先する。

## 凡例と略記

| 略記 | パス |
|---|---|
| `tokens.rs` | `crates/gui/src/theme/tokens.rs` |
| `style.rs` | `crates/gui/src/theme/style.rs` |
| `widgets.rs` | `crates/gui/src/theme/widgets.rs` |
| `dock.rs`（theme） | `crates/gui/src/theme/dock.rs` |
| `app.css` | `crates/workbench-web/assets/app.css` |

- ネイティブの寸法は egui の論理座標（pt 相当）。Web は CSS の px / rem（ルート 16px）。
- ネイティブの色はすべて不透明（alpha 255）の sRGB。Web の「dark」は `@media (prefers-color-scheme: dark)` による `:root` の上書き。
- 値はソース上の定義を示す。実行時に別の値で上書きされるかは個別に確認していない箇所がある（末尾「未確認事項」）。

## 1. 目的と範囲

- 対象は 2 つ。ネイティブ GUI（`crates/gui`。dock 付きの多ペイン workbench）と、Web UI（`crates/workbench-web/assets` の `index.html`・`app.css`・`js/*.js`・`icon.svg`・`manifest.webmanifest`。モバイル縦画面優先の単一列）。
- 2 つは**トークンを共有していない**。ネイティブは Rust の `Palette` 構造体と `pub const`、Web は CSS カスタムプロパティで、名前も値も別々に定義されている（§10）。
- Web の資産は `crates/workbench-web/src/assets.rs` の固定テーブルから配信される。これ以外の Web UI 資産は確認していない。

## 2. 色

### 2.1 テーマの構造

ネイティブ（`style.rs` の `ThemePreset`、`visuals_for`、`install_preset`）:

- プリセットは **Graphite / HighContrast / TokyoNight** の 3 つ。既定は Graphite。
- **HighContrast は Graphite と同じ `Palette`** を使い、テキスト選択の色だけが違う（§2.2）。名前に反して高コントラスト化された配色ではなく、選択ハイライト以外は Graphite と同一。Theme settings のラジオに hover で "Same colors as Graphite; only the selection highlight differs" と出る。選択文字のコントラストは既知の未解決事項（§11.1 N6）。
- 3 つとも暗色の `Visuals::dark()` を土台にする。`Theme::Light` 側にも同じ暗色スタイルを設定する（ライト配色は存在しない）。
- パレットは `tokens.rs` の `Palette`（`Palette::graphite()` / `Palette::tokyo_night()`）。描画側は `palette()` 経由で現在の値を読む。

Web（`app.css` の `:root`）:

- `color-scheme: light dark`。**light** が `:root` の基本値、**dark** は `prefers-color-scheme: dark` の上書き。OS 設定に追従し、アプリ内に切替手段はない。
- HTML の `theme-color` メタも light `#f6f7f9` / dark `#16181d`（`index.html`）。

### 2.2 色の役割

ネイティブ（トークン名は §9.1）:

- **面の階層**: `CANVAS`（ペイン背景）< `SURFACE` < `SURFACE_RAISED`（コード・通常ボタン・タブ active）< `OVERLAY`（ウィンドウ・モーダル背景）。入力欄は `INPUT`。`visuals_for` の割当: panel_fill=`CANVAS`、window_fill=`OVERLAY`、faint_bg=`SURFACE`、code_bg=`SURFACE_RAISED`、extreme_bg / text_edit_bg=`INPUT`。
- **文字**: 通常 `TEXT`、弱い `TEXT_MUTED`。アクセント面上は `ACCENT_FG`。リンクは `ACCENT`。
- **行の状態**: hover `HOVER_ROW`、active `ACTIVE_ROW`、選択 `SELECTED_ROW`（使われる箇所は限定的: TokyoNight のテキスト選択背景（§2.2）、plan の選択行、model picker の選択行。値は §9.1）。
- **意味色**: error / warning / success / info / running / waiting。error と warning は「基本色（`ERROR` `WARNING`）」「前景（`*_FG`）」「面（`*_SURFACE`）」の 3 段を持つ。状態を文字・アイコン・進捗の色で伝えるときは**前景（`*_FG`）と `SUCCESS` / `RUNNING` / `WAITING`** を使い、状態の割当は §7.1・§7.2 を参照する。基本色は状態語の色の基準ではなく、認証状態が `ERROR`、添付失敗の枠が `WARNING` のように一部の枠・強調に残っている。実際の画面は主に `*_FG` と `*_SURFACE` の組を使う。
- **値ではなく役割でトークンを分ける**: 2 つのトークンが片方のテーマで偶然同値でも、役割が違えば別トークンのまま残す（例: `INFO` と `WAITING` は両テーマで同値だが「情報」と「待機」は別の意味。`BORDER` は Graphite では `OVERLAY`、TokyoNight では `SURFACE_RAISED` と同値になるだけ）。統合してよいのは、利用先が同じで将来も独立に選ぶ理由がないときだけ。かつてあった `SIDEBAR` は、サイドバーの面が dock のタブ本体と同じ `CANVAS` で、どこからも読まれていなかったため削除した。
- **同じ意味は同じトークン**: Running は `RUNNING`、成功・完了は `SUCCESS`、停止・中断は `WARNING_FG`、失敗は `ERROR_FG`（シェルジョブ・run フェーズ・plan・レーン・PR で共通。§7.2）。意味が違う語は同じ見た目にしない。plan / run の Pending は未着手なので `TEXT_MUTED`、PR の Pending は未完了の CI check があるという判定なので `RUNNING` を使う。
- **注意行の専用ペア**: `QUESTION_*`、`UNREAD_*`、`EXTERNAL_WORKING_*`（それぞれ FG と SURFACE）。マージ済み PR は `MERGED_FG`。
- **テキスト選択**（`visuals_for`）:

| プリセット | selection.bg_fill | selection.stroke（幅 1） |
|---|---|---|
| Graphite | `ACCENT` | `ACCENT_FG` |
| HighContrast | `WARNING_FG` | `ACCENT` |
| TokyoNight | `SELECTED_ROW` | `ACCENT` |

- 他: hyperlink=`ACCENT`、error_fg=`ERROR_FG`、warn_fg=`WARNING_FG`、weak_text=`TEXT_MUTED`、dock 区切り線は idle `BORDER` / hover `TEXT_MUTED` / drag `ACCENT`。

Web（`app.css` の変数名）:

- **面**: `--bg`（ページ・入力欄背景）、`--surface`（トップバー・カード・一覧・ボタン・コンポーザー）、`--surface-2`（hover・通常チップ・lead 経由カード背景）。コード背景は `--code-bg`、ユーザー発言の吹き出しは `--user-bubble`。
- **文字**: `--text`、`--muted`、リンク `a` は `--accent`。
- **意味色**: `--danger` / `--warn` / `--info` が前景、`--*-soft` が背景の組。`--ok` は接続 live のドットにだけ使われる。`--accent-soft` は有効な受信箱リンクの背景。
- **フォーカス**: `--focus`（`:focus-visible` の 3px outline、offset 2px）。

### 2.3 テーマ外の固定色

ネイティブで、テーマ（`Palette`）に属さずコード内に固定されている色。**ガイドライン上の意図が明記されているもの**と**明記がないもの**を分ける。

| 値 | 用途 | 定義場所 | 意図 |
|---|---|---|---|
| Usage `SERIES`（8 色）`#3987e5 #d95926 #199e70 #c98500 #d55181 #008300 #9085e9 #e66767` | Usage 画面のカテゴリ色（固定順。9 番目以降は `TEXT_MUTED` の "Other"） | `crates/gui/src/panes/usage_widgets.rs` `SERIES` / `other_color` | コメントでデータ可視化パレットと明記 |
| Usage `SEQUENTIAL`（6 段）`#104281 #1c5cab #2a78d6 #5598e7 #86b6ef #b7d3f6` | 量的ランプ（小→大。0 は `SURFACE_RAISED`） | `usage_widgets.rs` `SEQUENTIAL` / `sequential` | 同上 |
| ターミナル ANSI 0–7 `#15161e #f7768e #9ece6a #e0af68 #7aa2f7 #bb9af7 #7dcfff #a9b1d6` | 端末の標準色 | `crates/gui/src/terminal/colors.rs` `ANSI` | 端末色として明記 |
| ターミナル ANSI 8–15 `#414868 #ff899d #b9f27c #ff9e64 #8db6ff #c7a9ff #a4daff #c0caf5` | 端末の明色 | `terminal/colors.rs` `ANSI` | 同上 |
| ターミナル 16–231 / 232–255 | 6×6×6 cube（段階 `0,95,135,175,215,255`）/ グレー `8 + 10×(i−232)` | `terminal/colors.rs` `CUBE_LEVELS` `resolve_rgb` | 同上 |
| ターミナル既定前景/背景 | `TEXT` / `INPUT`（テーマ追従） | `terminal/colors.rs` `default_rgb` | — |
| 黒 α170 / 白 | ブラウザ観察画面の、ページ画像の上に重ねる暗幕と通常の活動テキスト。任意のページ画像の上で読めるよう、暗幕と白を組で固定する（失敗・blocked 行は `error_fg`）。画像がないときは暗幕を描かず、通常行は `TEXT` | `crates/gui/src/core_client/features/browser/observation/view.rs` | コメントで明記 |
| 黒 α160 | ウィンドウ・ポップアップ影 | `style.rs` `visuals_for`（`window_shadow` / `popup_shadow`） | — |

diff の追加行・削除行は固定 RGB ではなく、テーマ色の混合で作る（`crates/gui/src/panes/diff.rs`）: 追加行背景 = `SURFACE` に `SUCCESS` を 10%、削除行背景 = `SURFACE` に `ERROR_FG` を 10%、行番号 gutter = 行背景に種別色（`SUCCESS` / `ERROR_FG` / `TEXT_MUTED`）を 8% 混色、hunk 行 = `SURFACE_RAISED`、その他 = `SURFACE`。

Web で変数を経由しない色: `#fff`（`.button.danger.armed` / `.button.primary.armed` の前景、`.count-badge` の前景）、`#000 → transparent`（折り畳んだ承認概要のマスク）、`rgb(0 0 0 / 0.2)`（`.new-messages` の影）、`icon.svg` の `#2f5bd3` / `#fff`、`index.html` の `theme-color`（`#f6f7f9` / `#16181d`）、`manifest.webmanifest` の `background_color` `#16181d` / `theme_color` `#2f5bd3`。

## 3. 余白・角丸・線

### 3.1 ネイティブ

- 余白は 4px グリッドの `SP_1..SP_4`（4 / 8 / 12 / 16）。`tokens.rs` のテストが主要定数が 4 の倍数であることを検査する。例外は `DOT_SIZE` 10 と `TAB_GAP` 2（コメントで光学補正と明記）。部品近傍の局所定数（§9.3。switch の 18、spinner 線幅 3、Diff の本文 Y オフセット 5 など）は部品の寸法に合わせた値で、4 の倍数に丸めない。
- egui の `Style`（`style_for`）: `item_spacing` (8, 4)、`button_padding` (8, 4)、menu / window margin 8、indent 16、`interact_size` (40, 24。`INTERACT_MIN_WIDTH` / `INTERACT_MIN_HEIGHT`。タブ高 `TAB_HEIGHT` とは独立に選び、現状は高さが同値)、`text_edit_width` 280、スクロールバー `ScrollStyle::thin()`。
- 角丸は `R_SM 6 / R_MD 8 / R_LG 10 / R_XL 14 / R_2XL 20 / R_PILL 255`。widget（noninteractive / inactive / hovered / active）は `R_SM`、window は `R_LG`、menu は `R_MD`。
- 線は基本 1（`STATUS_STROKE` 1、widget の bg_stroke 1）。widget の線色は通常 `BORDER`、active のときだけ `ACCENT`。window も `BORDER` 1。
- フレーム（`widgets.rs`）: `surface_frame(fill)` = 余白 12・角丸 `R_MD`・`BORDER` 1 の線。`soft_frame(fill)` = 余白 (12, 8)・角丸 `R_LG`・線なし。
- 影: window / popup とも offset (0, 2)、blur 8、spread 0、黒 α160。
- 動き: hover の fade は `HOVER_FADE` 0.12 秒。実行中の halo は静的（呼吸アニメーションなし）。spinner は 150ms 刻みで再描画（`SPINNER_FRAME`）。

### 3.2 Web

- 変数化されているのは `--radius: 12px`（一覧・カード・メッセージ・受信箱サマリー等）と `--tap: 44px`（最小タップ高さ）だけ。余白は CSS 内の数値直書き（2 / 4 / 6 / 8 / 10 / 12 / 14 / 16px など）。
- 角丸の直書き: ボタン・入力欄 10px、コード表示 8px、インラインコード 4px、チップ・トースト・件数バッジ・受信箱リンク 999px。
- 線: 一般的な境界は `1px solid var(--border)`。カード左端 4px（意味色）、blockquote 左線 3px、フォーカス outline 3px。
- 影: 新着メッセージボタンのみ `0 2px 8px rgb(0 0 0 / 0.2)`。
- 動き: `prefers-reduced-motion: no-preference` のときだけ、`.button` と `.row` の背景色を 0.12s ease で遷移。
- 代表的な寸法: 一覧行 最小高さ 60px・padding 10px 14px・gap 10px、受信箱サマリー 最小高さ 52px、カード padding 12px 14px・gap 8px（カード間 gap 10px）、画面内 gap 12px、トップバー padding 6px × max(12px, safe-area)・gap 8px、バナー padding 10px 16px。

## 4. 文字

### 4.1 ネイティブ

| スタイル | サイズ | 定義 |
|---|---:|---|
| Heading（H1） | 20 | `tokens.rs` `FONT_H1`（`style.rs` で `TextStyle::Heading`） |
| H2 / H3 / H4 | 18 / 16 / 14 | `FONT_H2` / `FONT_H3` / `FONT_H4`（`text_style_h2..h4`） |
| Body / Button | 14 | `FONT_BODY` |
| Small | 12 | `FONT_SMALL` |
| Monospace | 12 | `FONT_MONO`（Monospace ファミリ） |
| Badge | 11 | `FONT_BADGE`（`text_style_badge`） |
| Icon | 16 | `FONT_ICON`（`widgets.rs` `icon_text`） |

- UI フォントの先頭は同梱 Inter（可変フォント `InterVariable.ttf`）。ウェイトは `wght` 軸で選ぶ: 通常（既定 400）、`medium` 500、`semibold` 600（`crates/gui/src/theme/text.rs` `WEIGHT_MEDIUM` / `WEIGHT_SEMIBOLD`）。`h2` `h3` `h4` は semibold、`section`（サイドバー見出し）は medium・12・`TEXT_MUTED`、`muted` は 12・`TEXT_MUTED`。
- 等幅の先頭は egui 既定の Hack。両ファミリの後ろに Phosphor、利用可能ならシステムの CJK sans（fontconfig `sans:lang=ja`）をフォールバックとして追加する（`crates/gui/src/theme/fonts.rs`）。

### 4.2 Web

| 項目 | 値 | 定義 |
|---|---|---|
| 本文フォント | `--font`: `system-ui, -apple-system, "Segoe UI", "Hiragino Sans", "Noto Sans JP", "Yu Gothic UI", sans-serif` | `app.css` `:root` |
| 等幅 | `--mono`: `ui-monospace, SFMono-Regular, Menlo, Consolas, "Noto Sans Mono CJK JP", monospace` | 同 |
| 本文 | 16px / line-height 1.6 | `body` |
| トップバータイトル | 1.05rem / 650 | `.topbar-title` |
| セクションタイトル | 0.95rem / 650 / `--muted` | `.section-title` |
| ボタン | 0.95rem（small は 0.85rem） | `.button` / `.button.small` |
| チップ・バッジ | 0.75rem / 600 / line-height 1.6 | `.chip` `.badge` |
| 行サブ・時刻 | 0.82rem / 0.8rem | `.row-sub` `.row-time` |
| Markdown 見出し | H1 1.25rem、H2 1.12rem、H3–H6 1rem、line-height 1.35 | `.md-h*` |
| コードブロック | 0.85rem、line-height 1.45、`--mono` | `.msg-body pre` |
| 入力欄 | 16px、line-height 1.5（iOS Safari のフォーカス時ズーム回避とコメントされている） | `.answer-input` `.composer-input` |

## 5. アイコン

ネイティブ:

- **Phosphor** のフォントグリフ。Regular を Proportional / Monospace ファミリのフォールバックとして登録し、Fill は名前付きファミリ `phosphor-fill` で選ぶ（`icons::filled`。未登録のときは通常グリフにフォールバック）。`icons::with_icon(icon, text)` はグリフと文字列を半角空白で連結する。
- アイコンだけのボタンは `widgets.rs` の `icon_button` / `icon_button_rich`: 最小寸法 24×24（`ROW_DENSE − SP_1`）、ghost スタイル、`labeled` でアクセシブル名とツールチップを付ける。アイコンサイズは `FONT_ICON` 16。
- 状態を**形でも**示すため、`crates/gui/src/panes/phase_glyph.rs` が一部の run フェーズ用の線画グリフを `Painter` で描く（14 角、線幅 1.8/16 単位）: Idle=月、Question=吹き出し、Approval=盾、Done=チェック付き円、Stopped=角丸四角、Error=三角。Pending / Running / Waiting は専用グリフを持たず、Running は spinner、それ以外は状態ドット。
- plan タスク（`conversation_plan.rs` `status_style`）: Completed `CHECK_CIRCLE`、In progress `CIRCLE_HALF`、Interrupted `WARNING_CIRCLE`、Pending `CIRCLE`、Blocked `PROHIBIT`。PR 状態（`pull_request_widgets.rs` `glyph_style`）: Passing `CHECK`、Failing `X`、Pending `CIRCLE`、Merged `GIT_MERGE`、Closed `PROHIBIT`、Unknown `QUESTION`。両方とも色だけに頼らず語とグリフを併記する設計（コメント "Colour is never the only signal"）。

Web:

- アプリアイコン `icon.svg`（64×64 viewBox、角丸 `rx=14` の `#2f5bd3` 背景に白い 3 本線、線幅 6、丸端）。`manifest.webmanifest` からも参照。
- UI 内のアイコンは文字グリフ: 戻る `‹`（`aria-label="戻る"`）、一覧の遷移 `›`（`aria-hidden`、`.chevron`）。アイコンフォント・SVG スプライトはない（確認範囲）。

## 6. ペインとレイアウト

> ペイン内リストの高さの配分・ページ読み込みの規則は [`gui-layout-notes.md`](gui-layout-notes.md) が正。ここには書かない。

### 6.1 ネイティブ: dock と既定配置

- 配置は `egui_dock`。既定配置（`crates/gui/src/core_client/shell.rs` `default_leaves` / `default_dock`）:
  - 左上: Projects。左下: Notifications / Diff / Lanes / Memory / Improvement（タブ）。
  - 中央: Conversation / Browser（タブ）。その下に Terminal（初期状態は折りたたみ、タブバーだけ見える）。
  - 右上: Execution / Shell Jobs / Working Note。右下: Artifacts / Pull Requests。
- 分割比: サイドバー（左）`SIDEBAR_FRACTION` = `MIN_SIDEBAR_FRACTION` 0.24（`crates/gui/src/dock.rs`。これを下回らないよう強制）、左の上下 0.65、会話と右カラム 0.67（`CONVERSATION_FRACTION`）、右の上下 0.5、会話と Terminal 0.7（`TERMINAL_FRACTION`）。
- dock スタイル（`dock.rs`（theme） `dock_style`）:
  - 区切り線: 幅 1、追加の操作幅 6。色は idle `BORDER` / hover `TEXT_MUTED` / drag `ACCENT`。
  - タブバー: 背景 `CANVAS`、高さ `TAB_HEIGHT + 2×TAB_GAP` = 28、内側余白 (4, 2)、下線 `BORDER`、あふれたらスクロールバー。
  - タブ: 「ピル」型（角丸 `R_SM`）。active `SURFACE_RAISED`、フォーカス中のリーフの active `ACTIVE_ROW`、inactive は背景 `CANVAS`・文字 `TEXT_MUTED`、hover `HOVER_ROW`。キーボードフォーカス時は outline `ACCENT`。タブ本体の内側余白 8（`SP_2`）、背景 `CANVAS`。
  - 注意タブ（`attention_tab_style`）: inactive の文字色と outline（0.6 倍）を状態色にする。`PaneAttention` の Info=`INFO` / Error=`ERROR_FG`（`crates/gui/src/panes/tab_attention.rs`）。
- 寸法トークン: `TOPBAR` 52、`ROW_DENSE` 28（サイドバーの project / thread 行）、`ROW_COMPACT` 36、`TAB_MAX_WIDTH` 144、Agents telemetry の列 `AGENTS_COL_MIN` 56 / `MAX` 160、Markdown 表のセル左右余白 `CELL_PAD_X` 8（`SP_2`）、操作部品の最小寸法 `INTERACT_MIN_WIDTH` 40 / `INTERACT_MIN_HEIGHT` 24。
- モーダル（`egui::Modal`）: **すべて** `.backdrop_color(palette().OVERLAY)`（不透明。背後の画面は見えない）と `.frame(surface_frame(palette().SURFACE_RAISED))`（余白 12・角丸 `R_MD` 8・線 1 `BORDER`）で組む。egui 既定の暗幕・枠（黒 α100 の暗幕と popup 枠）や、暗幕を `OVERLAY` から薄めた値は使わない。標準の Modal を返す共通関数はなく、各画面がこの 2 行を書く。内側余白だけが違う派生が 2 つある: Model Settings と feature options は、ヘッダ・ナビ・本文を自前で配置するため `inner_margin(Margin::ZERO)`、model picker は `picker_frame()`（中身は `surface_frame(SURFACE_RAISED)`）。**幅は内容ごとに決め、共通の幅トークンは作らない**: theme settings / thread search / PR リンク・宛先 / lane / project は `min(viewport×0.6 または 0.5, PROVIDER_MODAL_MAX_WIDTH 720) − 余白`、model picker は `min(viewport×0.5, 560) − 余白`、設定モーダルは最大 1080×780・外側マージン `SP_4×1.5`・左ナビ 188・ヘッダ `TOPBAR`・フッタ `TOPBAR − SP_2`、Restart/Stop は `viewport−48` を 0..560 に clamp、Confirm GitHub issue は `viewport−48` を 180..720 に clamp、Setup diagnostics は最大 640。標準の枠と暗幕は `theme/widgets.rs` の `assert_standard_modal`（テスト用）で検査している。
- コンポーザー（`crates/gui/src/core_client/conversation/composer.rs`）: 外枠は `surface_frame(SURFACE_RAISED)` に角丸 `R_2XL` 20・内側余白 (`SP_3`, `SP_2`) = (12, 8)。中の入力は手で伸ばさず、折り返した内容に合わせて高さが自動で伸びる。**入力ビューポートの高さ**は下限 `COMPOSER_MIN_HEIGHT − 2×SP_2` = 32、上限 `COMPOSER_MAX_HEIGHT` 180 で、内容が上限を超えると入力欄の内部でスクロールする。`COMPOSER_MIN_HEIGHT`（48）は外枠込みの目安値で、入力欄そのものの高さではない。入力背景は `INPUT`。
- ペイン内の一覧の高さとページ読み込み: [`gui-layout-notes.md`](gui-layout-notes.md) を参照（数値は §9.3）。

### 6.2 Web: 単一列

- モバイル縦画面優先。`.view` は最大幅 760px・中央寄せ・左右 `max(12px, safe-area)`。画面は縦方向の flex（gap 12px）。サイドバー・多ペイン・タブ・モーダルは持たない（確認範囲）。
- 固定要素: `.chrome`（トップバー + バナー、sticky・z-index 10）、`.composer`（下端に sticky・z-index 5・safe-area 考慮）、`.toast`（fixed・z-index 20）。
- ブレークポイント: `max-width: 520px` で接続ラベルを視覚的に隠す。`min-width: 900px` でトップバーとバナーの左右 padding を 760px 列に合わせ、コンポーザーに枠と上側角丸を付ける。
- アンカー: `scroll-padding-top` 72px、コンポーザーがあるとき `scroll-padding-bottom` 160px。

## 7. 状態の表現

### 7.1 ネイティブ: run フェーズ

`phase_color` / `phase_label`（`tokens.rs`）と `Glyph::of`（`phase_glyph.rs`）。

| フェーズ | ラベル | 色 | 形 |
|---|---|---|---|
| Pending | Pending | `TEXT_MUTED` | ドット |
| Running | Running | `RUNNING` | spinner |
| Waiting | Waiting for input | `WAITING` | ドット |
| Idle | Idle | `TEXT_MUTED` | 月 |
| Question | Needs you | `WARNING_FG` | 吹き出し |
| Approval | Needs you | `WARNING_FG` | 盾 |
| Done | Done | `SUCCESS` | チェック付き円 |
| Error | Failed | `ERROR_FG` | 三角 |
| Stopped | Stopped | `WARNING_FG` | 角丸四角 |

- 同じ色を複数のフェーズが使う（Pending と Idle、Question / Approval / Stopped）。テスト `every_phase_is_told_apart_by_colour_or_by_shape_and_words` が色と形の組で区別されることを検査する。
- 所有者が取り消した run は `Error` だが "Cancelled"（`TEXT_MUTED`）と表示する（`CANCELLED_LABEL` / `cancelled_color`）。
- バッジ表現（`phase_indicator.rs` `phase_indicator_with_ack`）: Pending は `badge`（文字=phase 色、背景=`SURFACE_RAISED`）。Running は spinner。他は枠 1（`STATUS_STROKE`）・角丸 `R_SM` の枠付きバッジで、**ユーザー対応が必要な phase（Question / Approval）は常に塗り**（背景 phase 色、文字 `CANVAS`）、それ以外は未読のとき塗り、Idle / Done / Stopped は未読でも枠線のみ。
- 状態ドット（`widgets.rs`）: 直径 `DOT_SIZE` 10。`halo_dot` は active のとき半径 +3 の同色（`gamma_multiply(0.2)`）を下に敷く。

### 7.2 ネイティブ: 注意行・通知・その他

ネイティブの状態色の割当（意味 → トークン → その色を使う文脈）。画面ごとに色を選び直さず、ここを参照する。値は §9.1。

| 意味 | 色 | 文脈 |
|---|---|---|
| 実行中 | `RUNNING` | run phase Running、シェルジョブ running、plan In progress、レーン Working、PR Pending（未完了の CI check） |
| 成功・完了 | `SUCCESS` | run phase Done、シェルジョブ exit 0、plan Completed、PR Passing、通知 Completed |
| 停止・中断 | `WARNING_FG` | run phase Stopped、シェルジョブ cancelled / interrupted、plan Interrupted、レーン Blocked / Ready |
| ユーザー対応が必要 | `WARNING_FG` | run phase Question / Approval、通知 Question / Approval、サイドバーの Approval 行。サイドバーの Question 行だけは他の注意行と区別するため `QUESTION_*` |
| 失敗 | `ERROR_FG` | run phase Error、シェルジョブの非ゼロ終了・failed・timed out、plan Blocked、レーン Failed、PR Failing、通知 Failed |
| 待機 | `WAITING` | run phase Waiting、レーン Waiting |
| 未着手・弱い | `TEXT_MUTED` | run phase Pending / Idle、plan Pending、PR Closed / Unknown、通知 Cancelled |

語が同じでも文脈で意味が違う場合は値を揃えない（Pending は上表のとおり plan / run と PR で意味が違う）。Web の承認色などネイティブ外の割当は §10 と §11.3 に残す。

- サイドバー行の注意（`sidebar_widgets.rs` `RowAttention::colors`）: 文字色・左の 3px 帯 = FG、行背景 = SURFACE。ExternalWorking=`EXTERNAL_WORKING_*`、Unread=`UNREAD_*`、Approval=`WARNING_FG` / `WARNING_SURFACE`、Question=`QUESTION_FG` / `QUESTION_SURFACE`。優先は Question > Approval > Unread > ExternalWorking。選択中の注意行は色を保ち、1px の `ACCENT` 枠で示す。hover / 選択の色は、注意色と `HOVER_ROW` / `ACTIVE_ROW` を半分混ぜる（`toned_row_target`）。
- 通常の行（`compact_row`）: 高さ `ROW_DENSE`、角丸 `R_SM`、横余白 `SP_2`。透明から hover で `HOVER_ROW`、選択で `ACTIVE_ROW` へ 0.12 秒で遷移。
- 通知（`notification_widgets.rs`）: 種別ピル（`status_pill`）+「Unread」/「Read」+ 要約。ピルは角丸 `R_SM`・枠 1・文字 `FONT_BADGE`。**未読は塗り（文字 `CANVAS`）、既読は枠線のみ**。要約は未読が `TEXT`・strong、既読が `TEXT_MUTED`。トースト型の通知は確認していない。
- レーンの report 状態（`lane_widgets.rs` `status_colors`）: Working=`RUNNING` / `SURFACE_RAISED`、Waiting=`WAITING` / `SURFACE_RAISED`、Blocked・Ready=`WARNING_FG` / `WARNING_SURFACE`、Failed=`ERROR_FG` / `ERROR_SURFACE`。
- シェルジョブ（`shell_jobs.rs` `tone_color`）: Running=`RUNNING`、Success（exit 0）=`SUCCESS`、Failure（非ゼロ終了・failed・timed out）=error_fg（`ERROR_FG`）、Stopped（cancelled・interrupted）=warn_fg（`WARNING_FG`）。サブエージェントペインの Shell 表示（`status_text`）も同じ割当。
- plan タスク（`conversation_plan.rs` `status_style`）の色: Completed `SUCCESS`、In progress `RUNNING`、Interrupted `WARNING_FG`、Pending `TEXT_MUTED`、Blocked `ERROR_FG`。PR 状態（`pull_request_widgets.rs` `glyph_style`）: Passing `SUCCESS`、Failing `ERROR_FG`、Pending `RUNNING`（未完了の check がある）、Merged `MERGED_FG`、Closed / Unknown `TEXT_MUTED`。グリフは §5。
- disabled: 専用スタイルは確認していない（egui 既定）。

### 7.3 Web

| 対象 | 表現 | 定義 |
|---|---|---|
| 接続 | 10px の丸。既定（接続中）`--warn`、`live` `--ok`、`waiting` / `stopped` は `--danger`（この 2 つは同じ見た目） | `.conn-dot` |
| スレッド状態チップ | `running`: `--info-soft` / `--info`。`waiting_for_user` / `waiting_for_approval`: `--warn-soft` / `--warn`。`failed`: `--danger-soft` / `--danger`。**`idle` は着色なし**（既定チップ） | `.chip.state-*`、`js/views.js` |
| run フェーズチップ | **色分けなし**（`js/views.js` が既定の `.chip` で出す。pending / running / done / failed / cancelled など） | `RUN_PHASE`（`js/format.js`） |
| 質問 | 質問カード（`js/cards.js` `questionCard`）: 見出しの「質問」は**無着色の `.chip`**、ブロッキング時だけ `.chip.warn`「実行を停止中」（`--warn-soft` / `--warn`）。カード左 4px 線 `--warn`。一覧行の件数表示 `.badge.question`（`js/views.js` `badges`）は `--warn-soft` / `--warn` | `.card`、`.badge.question` |
| 承認 | 区別して使う 4 要素: ①一覧行の件数表示 `.badge.approval`（`--danger-soft` / `--danger`、`js/views.js`）、②承認カードの見出し「承認待ち」は**無着色の `.chip`**（`js/cards.js` `approvalCard`）、③同見出しのツール名 `.chip.tool`（`--danger-soft` / `--danger`）と run `.chip.muted`、④カード左 4px 線 `--danger`。受信箱リンクの件数 `.count-badge` は別（下の「件数」） | `.card.approval` |
| 承認ボタンの状態 | 承認は**全文を画面に出すまで無効**（要約が途中までなら全文の読み込み、折り畳まれているなら「すべて表示」が必要。無効の間は理由をヒント文で示す）。有効になっても押下は二度押し確認: 最初の押下で `armed`（背景 `--danger`・前景 `#fff`、文言「もう一度押して承認」）、4 秒以内にもう一度押すと送信、フォーカスが外れると戻る。拒否はいつでも押せる | `.button.primary` `.armed`、`cards.js` `approvalReady` `confirmButton` |
| lead 経由 | `.chip.info`、カード左線 `--info`、背景 `--surface-2` | `.card.lead-routed` |
| 件数 | `.count-badge`: 背景 `--danger`、前景 `#fff` | |
| ボタン | 通常: `--surface` / `--border`、hover `--surface-2`、disabled は opacity 0.5。primary: `--accent` / `--accent-text`。danger: 文字・枠 `--danger`。armed（確認待ち）: 背景 `--danger`、前景 `#fff` | `.button*` |
| バナー | 背景 `--warn-soft`、下線 `--border` | `.banner` |
| 受信箱サマリー | 背景 `--warn-soft`、枠 `--border` | `.attention-summary` |
| 部分取得の注記 | `--info-soft` / `--info` | `.partial-note` |
| トースト | 背景 `--text`、前景 `--bg`（反転）、999px | `.toast` |
| フォーカス | 3px outline `--focus`（offset 2px、一覧行は −3px） | `:focus-visible` |

Web には Done / Stopped / Idle / Unread / ExternalWorking / Merged に相当する専用の色・形は確認できない。形（グリフ）で状態を示す仕組みもなく、状態は日本語ラベル（`THREAD_STATE` / `RUN_PHASE`）と色で示す。

## 8. 主要コンポーネント

### 8.1 ネイティブ

| 部品 | 規則 | 定義 |
|---|---|---|
| 通常ボタン | inactive `SURFACE_RAISED` + `BORDER` 線、hover `HOVER_ROW`、active `ACTIVE_ROW` + `ACCENT` 線、角丸 `R_SM`、文字 `TEXT` | `style.rs` `visuals_for` |
| Primary ボタン | 背景 `ACCENT`、文字 `ACCENT_FG`（medium）、線なし、角丸 `R_SM` | `widgets.rs` `primary_button` |
| Ghost ボタン | 非操作時は枠なし、角丸 `R_SM` | `widgets.rs` `ghost` |
| アイコンボタン | ghost・24×24・アクセシブル名＋tooltip | `widgets.rs` `icon_button` |
| 危険操作 | 専用の danger ボタン部品は確認していない。画面側で `ERROR_FG` / `ERROR_SURFACE` を使う例がある | — |
| 入力欄 | 背景 `INPUT`、既定幅 280 | `style.rs` |
| コンポーザー | 外枠 `SURFACE_RAISED`・`R_2XL` 20・余白 (12, 8)・線 1 `BORDER`。入力ビューポートは自動で伸び、下限 32・上限 180（内部スクロール）。手でのリサイズなし（§6.1） | `crates/gui/src/core_client/conversation/composer.rs` |
| バッジ | pill（`R_PILL`）、横余白 6・縦 0、文字 `FONT_BADGE`（medium）。塗りのみ・枠なしの「事実ラベル」用（設定の `chip` もこれに委譲） | `widgets.rs` `badge` |
| 状態バッジの枠 | 角丸 `R_SM`・横余白 `SP_1` 4・枠 `STATUS_STROKE` 1、塗りは引数 `filled`。共有するのは枠の組立だけで、塗る判断・ラベル・グリフ・hover・未読判定は呼出し側。Pending の pill、Running の spinner、等幅の `route_chip` は統合しない | `widgets.rs` `state_badge_frame`（使用: `phase_indicator.rs`、`notification_widgets.rs`） |
| 通知ピル | `state_badge_frame` を使う。未読=塗り / 既読=枠 | `notification_widgets.rs` `status_pill` |
| スイッチ | 32×18（`SWITCH_WIDTH` / `SWITCH_HEIGHT`）、角丸とつまみの中心位置は高さの半分 9、つまみ半径はそこから余白 `SWITCH_KNOB_INSET` 2 を引いた 7。on=`ACCENT` / つまみ `ACCENT_FG`、off=`INPUT` / つまみ `TEXT_MUTED`（無効の on は `ACCENT` を 0.5 倍） | `widgets.rs` `switch` |
| Spinner | 線幅 3（`SPINNER_STROKE_WIDTH`）、色は既定で strong text、サイズは `interact_size.y`（24）または指定 | `widgets.rs` `spinner` |
| 空状態 | 中央寄せ、H3 + muted の説明 + 任意の primary ボタン | `widgets.rs` `empty_state` |
| Frame | `surface_frame`（余白 12・角丸 8・線 1）、`soft_frame`（余白 12×8・角丸 10・線なし） | `widgets.rs` |
| モーダル | 暗幕 `OVERLAY`（不透明）+ `surface_frame(SURFACE_RAISED)` が標準。幅は画面ごと（§6.1） | 各 `egui::Modal` の呼出し側 |
| Markdown | 本文色 `TEXT`、コード背景 `SURFACE_RAISED`。表: 外枠と区切り線 `BORDER` 1、外枠角丸 `R_SM`、セル余白 横 `CELL_PAD_X`（=`SP_2`）縦 `SP_1`、ヘッダ行 `SURFACE_RAISED`、本文は偶数行のみ `SURFACE` | `markdown_render.rs`、`markdown_render/table.rs` |
| Diff | 色の混合は §2.3。gutter 幅は unified 112（`DIFF_GUTTER_UNIFIED`）/ それ以外 64（`DIFF_GUTTER_SPLIT`）、行番号は等幅 12 で右寄せ・右余白 `SP_1`、本文は選択可能・本文の Y オフセット 5（`DIFF_TEXT_TOP`。光学値でグリッド対象外）、行高 24（`DIFF_ROW_HEIGHT`。仮想化と描画が同じ定数を読む） | `panes/diff.rs` |
| Usage | 凡例の swatch 10×10・角丸 2、share bar の区間間隔 2・角丸 4、sparkline 線幅 2 | `panes/usage_widgets.rs` `legend_item` / `share_bar` / `sparkline` |
| ターミナル | 色は §2.3 | `terminal/colors.rs` |
| テーマ設定 | Graphite / HighContrast / TokyoNight のラジオ。HighContrast の hover に「Graphite と同じ色で選択ハイライトだけが違う」英語 tooltip（§2.1） | `panes/theme_widgets.rs` |

### 8.2 Web

| 部品 | 規則 | 定義 |
|---|---|---|
| トップバー | sticky、`--surface`、下線 `--border`。戻る（`.icon-button` 44px）・タイトル（省略表示）・接続状態・受信箱リンク | `.topbar` |
| ボタン | 最小高さ 44px、padding 8px 16px、角丸 10px、枠 1px。種類: 通常 / primary / danger / armed / small / link / option / send（最小幅 72px） | `.button*` |
| 一覧 | `--surface`・枠・`--radius`・行間に 1px 線。行 hover `--surface-2` | `.rows` `.row` |
| チップ / バッジ | 999px、padding 1px 8px、0.75rem / 600 | `.chip` `.badge` |
| カード | `--surface`、枠 1px、左 4px の意味色線、`--radius`、padding 12px 14px | `.card` |
| メッセージ | 通常: `--surface` + 枠。ユーザー: 右寄せ・最大幅 92%・`--user-bubble`・枠なし。ツール: 透明・破線・padding 4px 12px。送信中 opacity 0.85 | `.msg*` |
| 入力欄 | 最小高さ 44px、padding 10px 12px、角丸 10px、背景 `--bg` | `.answer-input` `.composer-input` |
| コンポーザー | 下端 sticky、`--surface`・上線。入力は内容に合わせて自動で伸び（`js/views.js`）、最大高さ 40vh（手でのリサイズなし） | `.composer` `.composer-input` |
| 新着ボタン | 999px・`--accent`・影あり。コンポーザーの上に浮く | `.new-messages` |
| コード | `--code-bg`、ブロック: padding 10px・角丸 8px・横スクロール。インライン: 0.88em・角丸 4px | `.msg-body pre/code` |
| 引用 / 区切り | 引用: 左 3px `--border`・文字 `--muted`。hr: 上線 1px `--border` | `.msg-body` |
| 折り畳み | `<details>`（run 一覧・ツール出力・lead セクション）。summary は最小高さ 44px | `.runs-details` `.tool-output` |
| トースト | 画面上部固定（top 68px + safe-area）、中央、`--text` 地に `--bg` 文字、角丸 999px | `.toast` |

## 9. トークン表

「定義」列のパスは実在するファイル。ネイティブの色は `Palette` のフィールド名がそのままトークン名で、`Palette::graphite()` と `Palette::tokyo_night()`（いずれも `crates/gui/src/theme/tokens.rs`）が値を定義する。HighContrast は Graphite と同じパレット。値が同じでも役割が違うトークンは別のまま残す（基準と例は §2.2）。

### 9.1 ネイティブ: 色（`tokens.rs` の `Palette.<名前>`）

| トークン | Graphite（= HighContrast） | TokyoNight | 役割 |
|---|---|---|---|
| `CANVAS` | `#0a0a0a` | `#1a1b26` | ペイン背景（panel_fill） |
| `SURFACE` | `#111111` | `#1f2335` | 面（faint_bg） |
| `SURFACE_RAISED` | `#141414` | `#292e42` | 一段上の面（コード・通常ボタン・タブ active） |
| `OVERLAY` | `#191919` | `#323850` | ウィンドウ・モーダルの背景 |
| `TEXT` | `#f5f5f5` | `#c0caf5` | 通常文字 |
| `TEXT_MUTED` | `#818181` | `#737aa2` | 弱い文字 |
| `BORDER` | `#191919` | `#292e42` | 境界線 |
| `INPUT` | `#1e1e1e` | `#16161e` | 入力背景 |
| `ACCENT` | `#346bf1` | `#7aa2f7` | アクセント・リンク |
| `ACCENT_FG` | `#ffffff` | `#1a1b26` | アクセント上の文字 |
| `HOVER_ROW` | `#131313` | `#1f2335` | hover 行 |
| `ACTIVE_ROW` | `#1a1b1b` | `#283457` | active 行・フォーカス中タブ |
| `SELECTED_ROW` | `#111111` | `#283457` | 選択行 |
| `ERROR` | `#fb414a` | `#db4b4b` | エラー基本色（状態語の基準ではない。認証状態など一部の枠・強調。§2.2） |
| `ERROR_FG` | `#ff6467` | `#f7768e` | エラー前景（失敗。§7.2） |
| `ERROR_SURFACE` | `#301214` | `#37222c` | エラー面 |
| `WARNING` | `#fe9a00` | `#ff9e64` | 警告基本色（状態語の基準ではない。添付失敗の枠など一部の枠・強調。§2.2） |
| `WARNING_FG` | `#ffb900` | `#ffc777` | 警告前景（停止・中断・ユーザー対応が必要。§7.2） |
| `WARNING_SURFACE` | `#312108` | `#3c2f2f` | 警告面 |
| `SUCCESS` | `#34d399` | `#9ece6a` | 成功・完了（run Done、シェルジョブ exit 0、plan Completed、PR Passing） |
| `INFO` | `#60a5fa` | `#2ac3de` | 情報 |
| `RUNNING` | `#22d3ee` | `#7dcfff` | 実行中（run、シェルジョブ、plan、レーン、PR の未完了 check。§7.2） |
| `WAITING` | `#60a5fa` | `#2ac3de` | 待機 |
| `QUESTION_FG` | `#f472b6` | `#ff8ac7` | 未回答質問の前景 |
| `QUESTION_SURFACE` | `#2b1320` | `#3a2537` | 未回答質問の面 |
| `UNREAD_FG` | `#60a5fa` | `#7aa2f7` | 未読レポートの前景 |
| `UNREAD_SURFACE` | `#121f35` | `#252e48` | 未読レポートの面 |
| `EXTERNAL_WORKING_FG` | `#a78bfa` | `#bb9af7` | 外部作業の前景 |
| `EXTERNAL_WORKING_SURFACE` | `#1f1635` | `#302c4b` | 外部作業の面 |
| `MERGED_FG` | `#a371f7` | `#bb9af7` | マージ済み PR |

### 9.2 ネイティブ: テーマ別の選択色（`style.rs` `visuals_for`）

§2.2 の表（Graphite / HighContrast / TokyoNight で `selection.bg_fill` と `selection.stroke` が異なる）。HighContrast の違いはこの選択色だけで、Palette は Graphite と同じ。`WARNING_FG` 背景×`ACCENT` 線の選択文字は 4.5:1 を満たさず、`selected_text_contrasts_with_the_selection_fill` の検査対象から外している（未解決。§11.1 N6）。選択 stroke は入力欄だけでなく選択ボタンなどにも効くため、この色だけを変えて解決済みとはしない。

### 9.3 ネイティブ: 寸法・文字・時間

| トークン | 値 | 意味 | 定義 |
|---|---|---|---|
| `SP_1` / `SP_2` / `SP_3` / `SP_4` | 4 / 8 / 12 / 16 | 余白 | `tokens.rs` |
| `ROW_COMPACT` | 36 | エディタ系の行高（コメントで agent.rs 向けと明記） | `tokens.rs` |
| `ROW_DENSE` | 28 | サイドバーの行高、icon button の基準（−`SP_1` で 24） | `tokens.rs` |
| `COMPOSER_MIN_HEIGHT` / `COMPOSER_MAX_HEIGHT` | 48 / 180 | 下限は `COMPOSER_MIN_HEIGHT − 2×SP_2` = 32 で入力ビューポートに適用（48 は外枠込みの目安）。上限 180 は入力ビューポートの上限で、超えたら内部スクロール | `tokens.rs`（使用: `composer.rs`） |
| `DOT_SIZE` | 10 | 状態ドット直径 | `tokens.rs` |
| `TAB_HEIGHT` / `TAB_GAP` / `TAB_MAX_WIDTH` | 24 / 2 / 144 | タブ | `tokens.rs` |
| `TOPBAR` | 52 | モーダルのヘッダ高 | `tokens.rs` |
| `AGENTS_COL_MIN` / `AGENTS_COL_MAX` | 56 / 160 | Agents telemetry 列幅 | `tokens.rs` |
| `PROVIDER_MODAL_MAX_WIDTH` | 720 | モーダル幅上限 | `tokens.rs` |
| `CELL_PAD_X` | 8（`SP_2`） | Markdown 表のセル左右余白（測幅・描画・内幅計算が同じ値を読む） | `tokens.rs`（使用: `panes/markdown_render/table.rs`） |
| `INTERACT_MIN_WIDTH` / `INTERACT_MIN_HEIGHT` | 40 / 24 | 操作部品の最小寸法（`interact_size`）。タブ寸法とは独立。現状は高さが `TAB_HEIGHT` と同値だが連動は強制しない | `tokens.rs`（使用: `style.rs`） |
| `R_SM` / `R_MD` / `R_LG` / `R_XL` / `R_2XL` / `R_PILL` | 6 / 8 / 10 / 14 / 20 / 255 | 角丸 | `tokens.rs` |
| `STATUS_STROKE` | 1 | 状態表現の線幅 | `tokens.rs` |
| `FONT_BODY` / `FONT_SMALL` / `FONT_MONO` | 14 / 12 / 12 | 本文・小・等幅 | `tokens.rs` |
| `FONT_H1`..`FONT_H4` | 20 / 18 / 16 / 14 | 見出し | `tokens.rs` |
| `FONT_BADGE` / `FONT_ICON` | 11 / 16 | バッジ・アイコン | `tokens.rs` |
| `HOVER_FADE` | 0.12 秒 | hover の fade | `tokens.rs` |
| `WEIGHT_MEDIUM` / `WEIGHT_SEMIBOLD` | 500 / 600 | Inter `wght` | `crates/gui/src/theme/text.rs` |
| `TONE_STRIPE_WIDTH` | 3 | 注意行の左帯幅（非公開 const） | `widgets.rs` |
| `SPINNER_FRAME` | 150ms | spinner の再描画間隔 | `widgets.rs` |
| `SWITCH_WIDTH` / `SWITCH_HEIGHT` / `SWITCH_KNOB_INSET` | 32 / 18 / 2 | switch のトラックとつまみの内側余白。角丸・つまみ半径は高さから導出（非公開 const） | `widgets.rs` |
| `SPINNER_STROKE_WIDTH` | 3 | spinner の線幅（非公開 const） | `widgets.rs` |
| `DIFF_ROW_HEIGHT` / `DIFF_GUTTER_UNIFIED` / `DIFF_GUTTER_SPLIT` / `DIFF_NUMBER_INSET` / `DIFF_TEXT_TOP` | 24 / 112 / 64 / 4（`SP_1`）/ 5 | Diff の行高・gutter・行番号余白・本文 Y オフセット（非公開 const。最後の 5 は光学値でグリッド対象外） | `panes/diff.rs` |
| `MIN_SIDEBAR_FRACTION` | 0.24 | サイドバー既定・下限の比率 | `crates/gui/src/dock.rs` |
| `CONVERSATION_FRACTION` / `TERMINAL_FRACTION` | 0.67 / 0.7 | 既定分割比 | `crates/gui/src/core_client/shell.rs` |
| `MIN_LIST_HEIGHT` / `LIST_MAX_HEIGHT` | 64 / 240 | 一覧の最小高 / ペイン外の上限 | `crates/gui/src/core_client/features/layout.rs` |
| `NAV_WIDTH` / `MODAL_MAX_WIDTH` / `MODAL_MAX_HEIGHT` / `MODAL_MARGIN` | 188 / 1080 / 780 / 24（`SP_4×1.5`） | 設定モーダル | `crates/gui/src/panes/model_settings.rs` |
| `PICKER_MAX_WIDTH` | 560 | model picker の幅上限 | `crates/gui/src/panes/model_picker.rs` |
| `GLYPH_SIZE` | 14 | 状態グリフの一辺 | `crates/gui/src/panes/phase_glyph.rs` |

`style_for` が設定する値（`style.rs`）: `item_spacing` (`SP_2`, `SP_1`)、`button_padding` (`SP_2`, `SP_1`)、menu / window margin `SP_2`、indent `SP_4`、`interact_size` (`INTERACT_MIN_WIDTH` 40, `INTERACT_MIN_HEIGHT` 24)、`text_edit_width` 280。`visuals_for` が設定する角丸: window `R_LG`、menu `R_MD`、widget `R_SM`。

### 9.4 Web: 色（`app.css` の `:root` と dark 上書き）

すべて `crates/workbench-web/assets/app.css` の CSS 変数。light は `:root`、dark は `@media (prefers-color-scheme: dark) { :root { … } }`。

| 変数 | light | dark | 確認した用途 |
|---|---|---|---|
| `--bg` | `#f6f7f9` | `#16181d` | ページ・入力欄背景、トースト前景 |
| `--surface` | `#ffffff` | `#1f2229` | トップバー・カード・一覧・ボタン・コンポーザー |
| `--surface-2` | `#eef0f4` | `#2a2e37` | hover・通常チップ・lead 経由カード |
| `--text` | `#1b1e24` | `#e7e9ee` | 本文、トースト背景 |
| `--muted` | `#59606d` | `#a3aab6` | 補助文字 |
| `--border` | `#d5d9e0` | `#3a3f4b` | 境界線 |
| `--accent` | `#2f5bd3` | `#7aa2ff` | リンク・primary |
| `--accent-text` | `#ffffff` | `#0d1424` | primary の前景 |
| `--accent-soft` | `#e3eafc` | `#24304d` | 有効な受信箱リンクの背景 |
| `--danger` | `#b42318` | `#ff8a80` | 危険・失敗・承認・件数バッジ背景 |
| `--danger-soft` | `#fdecea` | `#3d2222` | 承認・失敗バッジ背景 |
| `--warn` | `#8a5a00` | `#f5c451` | 質問・警告前景、接続中のドット |
| `--warn-soft` | `#fff4d6` | `#3b3220` | 質問・警告背景、バナー |
| `--ok` | `#1d7a3e` | `#6fd391` | 接続 live のドットのみ |
| `--info` | `#155e94` | `#8cc8ff` | 実行中・lead 経由・部分取得の前景 |
| `--info-soft` | `#e1effa` | `#1d3346` | 同背景 |
| `--code-bg` | `#f0f2f5` | `#262a33` | コード背景 |
| `--user-bubble` | `#e3eafc` | `#24304d` | ユーザー発言の背景 |
| `--focus` | `#1f6feb` | `#8ab4ff` | フォーカス outline |

### 9.5 Web: 色以外の変数と代表値（`app.css`）

| 名前 | 値 | 意味 |
|---|---|---|
| `--radius` | 12px | 共通角丸 |
| `--tap` | 44px | 最小タップ高さ |
| `--font` / `--mono` | §4.2 | フォント |
| `.view` の `max-width` | 760px | 本文列の幅 |
| `--` 変数なし: 角丸 | 10px（ボタン・入力）/ 8px（コード）/ 4px（インラインコード）/ 999px（チップ） | 個別直書き |
| トランジション | 0.12s ease（背景色。`prefers-reduced-motion: no-preference` のみ） | |
| ブレークポイント | 520px（接続ラベル）/ 900px（列幅揃え） | |
| z-index | chrome 10 / composer 5 / toast 20 | 固定要素の重なり |

## 10. ネイティブと Web の食い違い

用途に基づく参考対応であり、実装上の共有ではない。

役割による索引（native のトークン名・値・用途・定義場所は §9.1・§9.3、Web は §9.4。値の一致でも同期義務でもない。対応が弱いものは備考に書く）:

| 役割 | ネイティブ | Web | 備考 |
|---|---|---|---|
| 通常文字 / 弱い文字 | `TEXT` / `TEXT_MUTED` | `--text` / `--muted` | D4 |
| 境界線 | `BORDER` | `--border` | D4 |
| アクセントとその上の文字 | `ACCENT` / `ACCENT_FG` | `--accent` / `--accent-text` | D5。値は一致しない |
| ページ・入力の背景 | `CANVAS` と `INPUT` | どちらも `--bg` に近い | D3。Web は専用の入力背景を持たない |
| 面 / 一段上の面 | `SURFACE` / `SURFACE_RAISED` | `--surface` / `--surface-2`（コードは `--code-bg`） | D3・D27。段数が違う |
| 失敗 / 警告 / 実行中 | `ERROR_FG` / `WARNING_FG` / `RUNNING` | `--danger` / `--warn` / `--info` | D7〜D9。状態への割当は別（§7.2・§7.3） |
| 成功・完了 | `SUCCESS` | 汎用の同等物なし（`--ok` は接続 live のみ） | D6 |

| # | 項目 | ネイティブ | Web |
|---|---|---|---|
| D1 | テーマの軸 | ユーザーが 3 プリセットから選ぶ。すべて暗色 | OS の light / dark に追従。選択手段なし |
| D2 | トークンの持ち方 | Rust の `Palette` と `pub const` | CSS 変数（色と `--radius` `--tap` `--font` `--mono` のみ） |
| D3 | 面の命名と段数 | `CANVAS` / `SURFACE` / `SURFACE_RAISED` / `OVERLAY` / `INPUT`（5 段） | `--bg` / `--surface` / `--surface-2`（3 段）。入力欄背景は `--bg`（native は専用 `INPUT`） |
| D4 | 文字・境界の命名 | `TEXT` / `TEXT_MUTED` / `BORDER` | `--text` / `--muted` / `--border` |
| D5 | アクセント | `ACCENT` `#346bf1`（Graphite）/ `#7aa2f7`（TokyoNight） + `ACCENT_FG` | `--accent` `#2f5bd3` / `#7aa2ff` + `--accent-text`。値はどのテーマとも一致しない |
| D6 | 成功色 | `SUCCESS`（Done・シェルジョブ exit 0・PR passing など。§7.2） | 成功を表す変数なし。`--ok` は接続 live のみ |
| D7 | 承認の色 | `WARNING_FG`（phase・サイドバー行とも警告色。§7.1・§7.2） | 件数の `.badge.approval`、ツール名チップ `.chip.tool`、カード左線が `--danger`（危険色）。カード見出しの「承認待ち」は無着色 `.chip`。承認ボタンは全文表示後に有効、二度押しで確定（§7.3） |
| D8 | 質問の色 | phase と通知は `WARNING_FG`、サイドバー行は専用 `QUESTION_*`（ピンク）。§7.2 | 質問カードの左線と一覧の `.badge.question` が `--warn`。カード見出しの「質問」は無着色 `.chip`（ブロッキング時のみ `.chip.warn`）、lead 経由カードの見出しは `.chip.info` |
| D9 | 実行中の色 | `RUNNING`（シアン系。run・シェルジョブ・plan・レーンで共通。§7.2） | `--info`（青系） |
| D10 | 待機（Waiting）/ idle | Waiting は `WAITING`、Idle は `TEXT_MUTED` + 月グリフ | `waiting_for_*` は `--warn`、`idle` は着色なし |
| D11 | 完了・停止・取消 | Done `SUCCESS`、Stopped `WARNING_FG`、Cancelled `TEXT_MUTED`（§7.1・§7.2） | run フェーズ（done / cancelled など）は着色なし |
| D12 | 未読・外部作業・マージ済み | 専用トークン `UNREAD_*` `EXTERNAL_WORKING_*` `MERGED_FG` | 相当する変数・表現を確認できない |
| D13 | 形による状態表現 | 線画グリフ・Phosphor アイコン・spinner・halo。色に頼らない設計 | 日本語ラベル + 色。グリフなし |
| D14 | 意味色の段数 | error / warning は基本・FG・SURFACE の 3 段 | `--danger` / `--warn` / `--info` は前景 + `-soft` 背景の 2 段 |
| D15 | 余白の単位 | 4px グリッド（4 / 8 / 12 / 16）をテストで検査 | 2〜16px の直書き。6 / 10 / 14px など 4 の倍数でない値がある |
| D16 | 角丸 | 6 / 8 / 10 / 14 / 20 / pill。widget は 6 | `--radius` 12px、他 10 / 8 / 4 / 999px。6 と 14 と 20 はない |
| D17 | 基準フォントサイズ | 本文 14、小 12、バッジ 11、等幅 12 | 本文 16、チップ 12（0.75rem）、等幅 13.6（0.85rem） |
| D18 | フォント | Inter（同梱）+ Hack（等幅）+ Phosphor + システム CJK | OS のシステムフォント（`system-ui` 系） |
| D19 | 最小操作寸法 | 行 28、アイコンボタン 24、`interact_size` 高 24 | 44px（`--tap`）、一覧行 60px |
| D20 | 見出し階層 | H1 20 / H2 18 / H3 16 / H4 14 | Markdown 見出しのみ 1.25 / 1.12 / 1rem。画面見出しは 1.05rem / 0.95rem |
| D21 | ウェイト | 400 / 500 / 600（可変フォント軸） | 500 / 550 / 600 / 650 |
| D22 | フォーカス | dock タブのキーボードフォーカスは `ACCENT` outline（theme の `dock.rs`）。他の widget は theme 側で個別指定を確認していない | 全要素 `:focus-visible` 3px `--focus` |
| D23 | 影 | window / popup: offset (0, 2) / blur 8 / 黒 α160 | `.new-messages` のみ: 0 2px 8px 黒 α0.2 |
| D24 | 通知の形 | 種別ピル + Unread / Read + 要約の行。トースト型は未確認 | 画面上部に固定の反転色トースト + 受信箱（要対応）リスト |
| D25 | モーダル・ダイアログ | `egui::Modal` が多数 | なし（`<details>` の折り畳みのみ） |
| D26 | レイアウト | dock の多ペイン + 区切り線のドラッグ | 単一列（最大幅 760px）、sticky のトップバーとコンポーザー |
| D27 | コード背景 | `SURFACE_RAISED` | `--code-bg` |
| D28 | 動き | hover fade 0.12 秒（常時） | 背景色 0.12s ease（reduced-motion を尊重） |
| D29 | 状態ドット | 直径 10、active は halo を足す | 直径 10（接続状態のみ）、halo なし |

## 11. 修正候補

直さない。後続の整理・再構築で判断するための記録。「影響」は実装を読んで推測できる範囲に限る（実害の確認はしていない）。

### 11.1 ネイティブ

| ID | 場所 | 内容 | 影響 |
|---|---|---|---|
| N6 | `style.rs` `ThemePreset::HighContrast` | 配色は変えない。Palette は Graphite と同一で選択色だけが違い、`WARNING_FG` 背景×`ACCENT` 線の選択文字は 4.5:1 を満たさない（`selected_text_contrasts_with_the_selection_fill` が除外。選択 stroke は入力欄以外の選択ボタンなどにも効くため、この色だけを変える解決はしない）。範囲は §2.1・§2.2・§9.2 に書き、Theme settings の hover で「Graphite と同じ色で選択ハイライトだけが違う」ことを案内する | 名称から期待されるコントラスト強化がなく、選択文字の可読性は未解決 |

### 11.2 Web

| ID | 場所 | 内容 | 影響 |
|---|---|---|---|
| W1 | `app.css` `.count-badge` / `.button.danger.armed` / `.button.primary.armed` | 前景が `#fff` 直書き。dark では背景 `--danger`（`#ff8a80`）の上に白（概算のコントラスト比 約 2.3:1、手計算） | dark で件数バッジ・armed ボタンの文字が読みにくい可能性。`--accent-text` のようにテーマで変わる変数を経由していない |
| W2 | `app.css` `--accent-soft` / `--user-bubble` | light / dark とも同値（`#e3eafc` / `#24304d`）の別変数 | 一方だけ変えると、用途の違いが意図か偶然か判別できない |
| W3 | `icon.svg`、`index.html`、`manifest.webmanifest`、`app.css` | `#2f5bd3`（= light の `--accent`）、`#f6f7f9`（= `--bg`）、`#16181d`（= dark の `--bg`）が別ファイルに直書き。`#000` と `rgb(0 0 0 / .2)` も直書き | accent や背景を変えると 4 ファイルを揃えて直す必要がある |
| W4 | `js/views.js`、`app.css` `.chip.state-*` | スレッド状態チップは running / waiting_* / failed だけ着色、`idle` は着色なし。run フェーズチップ（pending / done / failed / cancelled …）はすべて着色なし | 完了・失敗・取消が run 一覧で色で区別されない。同じ「失敗」が thread では `--danger`、run では無色 |
| W5 | `app.css` `.badge.approval, .chip.tool` | 一覧の承認件数 `.badge.approval` と承認カードのツール名 `.chip.tool` が同じ danger 色（カード見出しの「承認待ち」自体は無着色） | ツール名が危険な意味の色で出る。承認が警告系（native）と逆の危険色になる |
| W6 | `app.css` `.conn[data-state]` | `waiting` と `stopped` が同じ `--danger` | 2 つの状態が色では区別できない |
| W7 | `app.css` 全体 | 余白・角丸が直書き。`--radius` 以外の角丸（10 / 8 / 4 / 999）、4 の倍数でない値（6 / 10 / 14px）が混在 | 値の変更が全文置換になる。ネイティブの 4px グリッドと対応づけられない |
| W8 | `app.css` | font-size が px（本文・入力 16px）と rem（0.75〜1.8）の混在。ウェイトも 500 / 550 / 600 / 650 | 文字階層の規則が読み取りにくい |
| W9 | `app.css` `html` / `.toast` | `scroll-padding-top: 72px`、`scroll-padding-bottom: 160px`、トースト `top: 68px` がクロームの高さを前提にした固定値 | トップバーやバナーの高さを変えると位置がずれる |
| W10 | `app.css` `--ok` | success 色が接続ドットにしか使われていない | 完了を示す色が UI にない（D6 と同じ事実） |

### 11.3 両者にまたがる

| ID | 内容 | 影響 |
|---|---|---|
| X1 | Web の状態色の割当がネイティブと異なる（D7〜D11）。特に承認は native が警告色、Web が危険色。ネイティブ側の割当は §7.1・§7.2 に整理済みで、この項目は Web 側をどちらに合わせるかの判断だけが残る | Web 再構築時に「どちらに合わせるか」の判断が要る。割当表はネイティブ（§7.2）と Web（§7.3）で別々に管理されている |
| X2 | native の名前・値・用途・定義場所は §9.1・§9.3 に、役割による Web との参考対応は §10 の索引にまとめた。残るのは、両者を結ぶ**共有定義**（共通の JSON・生成器・CSS 変数の共有）がないこと（D2〜D5）。この対応は値の一致でも同期義務でもない | 色を変えるたびに 2 か所を手で追う。共有定義を作るかは Web 再構築での判断 |

## 12. UI 文言方針

- 文章は大幅に減らし、要点だけを残す。説明文は読まれない前提で書く。
- 表せるものはアイコンにする。アイコンだけの箇所には tooltip とアクセシビリティ用ラベルを付ける。
- システム内部の都合は書かない（悪い例:「OS Keyring に保存しています」／良い例:「stored」）。secret は入力欄と replace ボタンで扱い、設定済みなら「stored」とだけ表示する。
- ID ではなく表示名を出す。
- 手入力より選択を優先し、ID の入力を強いず一覧から選べるようにする。面倒なセットアップをユーザーに求めない。

## 未確認事項

調査で確認しきれていない点。「存在しない」とは限らない。

- ネイティブ: 全 `.rs` のハードコード色・寸法の網羅（`Color32::from_rgb` 等を grep した範囲で非テストの該当は §2.3 のもののみ。`from_rgb` 以外の生成や寸法リテラルの全件は未確認）。トースト型の通知、disabled の見た目、Markdown 本文（見出し・コード）の個別寸法、コードのシンタックス色（`egui_extras` の `CodeTheme` 依存）、widget のフォーカス表現（egui 既定のまま使っているか）。
- Web: 他の Web UI 資産・Rust 側のマークアップ生成の有無。JS が DOM に付けるクラスのうち CSS が定義していないもの、CSS にあって JS が使っていないもの（未使用変数の厳密な検証は未実施）。
- 色のコントラスト比は W1 の概算を除き未計算。
- mock（`assets/ui-guidelines-mock.html`）が実装から近似した箇所は mock 側の注記に従う。
