# UI デザインガイドライン（現状の明文化）

The native GUI and the browser UI both use egui in `crates/gui`. This guide records their shared design and the browser-specific layout and input rules.

- 本文は現状の実装を記録し、ここに書く値・規則は実装を読んで確認したものだけである。今後の UI 文言・操作には末尾の「UI 文言方針」を適用する。
- 「修正候補」は現状の不統一の記録であり、直す決定ではない。
- [Historical mock](assets/ui-guidelines-mock.html): a standalone comparison with the retired JS workbench. Use the current implementation, not the mock, for Web layout and values.

## 凡例と略記

| 略記 | パス |
|---|---|
| `tokens.rs` | `crates/gui/src/theme/tokens.rs` |
| `style.rs` | `crates/gui/src/theme/style.rs` |
| `widgets.rs` | `crates/gui/src/theme/widgets.rs` |
| `dock.rs`（theme） | `crates/gui/src/theme/dock.rs` |
| `app.css` (browser canvas host) | `crates/gui/web/app.css` |

- egui uses logical points in both clients. DOM input geometry uses CSS pixels.
- Both clients use the Rust palette.
- 値はソース上の定義を示す。実行時に別の値で上書きされるかは個別に確認していない箇所がある（末尾「未確認事項」）。

## 1. 目的と範囲

The native workbench uses a dock. The Web workbench reuses its theme and permitted panes, displays them in a dock at desktop sizes, and switches to a single column on smaller viewports. The HTML and CSS in `crates/gui/web` host the canvas; the Web UI itself is built from Rust and served at `/`.

## 2. 色

### 2.1 テーマの構造

ネイティブ（`style.rs` の `ThemePreset`、`visuals_for`、`install_preset`）:

- プリセットは **Graphite / HighContrast / TokyoNight / CatppuccinMocha** の 4 つ。既定は Graphite。
- **HighContrast は Graphite と同じ `Palette`** を使い、テキスト選択の色だけが違う（§2.2）。名前に反して高コントラスト化された配色ではなく、選択ハイライト以外は Graphite と同一。Theme settings のラジオに hover で "Same colors as Graphite; only the selection highlight differs" と出る。
- 4 つとも暗色の `Visuals::dark()` を土台にする。`Theme::Light` 側にも同じ暗色スタイルを設定する（ライト配色は存在しない）。
- パレットは `tokens.rs` の `Palette`（`Palette::graphite()` / `Palette::tokyo_night()` / `Palette::catppuccin_mocha()`）。描画側は `palette()` 経由で現在の値を読む。
- **CatppuccinMocha** uses only the official Mocha colours ([palette](https://github.com/catppuccin/palette)) in the roles of the official [style guide](https://github.com/catppuccin/catppuccin/blob/main/docs/style-guide.md), or one of them at a stated opacity over Base. Its `OVERLAY` is Mantle, a secondary pane darker than the canvas, not a lighter step above `SURFACE_RAISED`: muted and red text would fall under 4.5:1 on Surface 1. Every text colour reaches 4.5:1 on every ground (`catppuccin_mocha_text_reaches_aa_on_every_ground`); keep it so when changing a colour.
- **TokyoNight** uses `#9aa5ce` (enkia, Markdown text) for `TEXT_MUTED`, not the darker official `#737aa2`: muted, warning and error text must reach 4.5:1 on every ground, menus included (`tokyo_night_muted_warning_and_error_text_reach_aa_on_every_ground`). `OVERLAY` deviates from the official palette for this.
- **Search matches** (every preset): the current one is `ACCENT` at 85% with its text in `ACCENT_FG`, the others are `SEARCH_MATCH` with their text in `TEXT`, whatever color the text has elsewhere (muted, link, syntax). Both must reach 4.5:1 on every ground (`text_on_every_search_hit_reaches_aa_in_every_preset`).

The Web UI uses the same dark presets; it does not switch to a separate light theme when the OS does.

### 2.2 色の役割

ネイティブ（トークン名は §9.1）:

- **面の階層**: `CANVAS`（ペイン背景）< `SURFACE` < `SURFACE_RAISED`（コード・通常ボタン・タブ active）< `OVERLAY`（ウィンドウ・モーダル背景）。入力欄は `INPUT`。`visuals_for` の割当: panel_fill=`CANVAS`、window_fill=`OVERLAY`、faint_bg=`SURFACE`、code_bg=`SURFACE_RAISED`、extreme_bg / text_edit_bg=`INPUT`。
- **文字**: 通常 `TEXT`、弱い `TEXT_MUTED`。アクセント面上は `ACCENT_FG`。リンクは `LINK`（どの面でも 4.5:1 以上。Graphite の `ACCENT` は文字としては暗いため分ける。`links_reach_aa_on_every_ground_in_every_preset`）。アクセント色のボタン文字（"Link PR" など）も `LINK`。
- **行の状態**: hover `HOVER_ROW`、active `ACTIVE_ROW`、選択 `SELECTED_ROW`（使われる箇所は限定的: TokyoNight・CatppuccinMocha のテキスト選択背景（§2.2）、plan の選択行、model picker の選択行。値は §9.1）。
- **意味色**: error / warning / success / info / running / waiting。error と warning は「基本色（`ERROR` `WARNING`）」「前景（`*_FG`）」「面（`*_SURFACE`）」の 3 段を持つ。状態を文字・アイコン・進捗の色で伝えるときは**前景（`*_FG`）と `SUCCESS` / `RUNNING` / `WAITING`** を使い、状態の割当は §7.1・§7.2 を参照する。基本色は状態語の色の基準ではなく、認証状態が `ERROR`、添付失敗の枠が `WARNING` のように一部の枠・強調に残っている。実際の画面は主に `*_FG` と `*_SURFACE` の組を使う。
- **値ではなく役割でトークンを分ける**: 2 つのトークンが片方のテーマで偶然同値でも、役割が違えば別トークンのまま残す（例: `INFO` と `WAITING` は Graphite と TokyoNight で同値だが「情報」と「待機」は別の意味。`BORDER` は Graphite では `OVERLAY`、TokyoNight では `SURFACE_RAISED` と同値になるだけ）。統合してよいのは、利用先が同じで将来も独立に選ぶ理由がないときだけ。かつてあった `SIDEBAR` は、サイドバーの面が dock のタブ本体と同じ `CANVAS` で、どこからも読まれていなかったため削除した。
- **同じ意味は同じトークン**: Running は `RUNNING`、成功・完了は `SUCCESS`、停止・中断は `WARNING_FG`、失敗は `ERROR_FG`（シェルジョブ・run フェーズ・plan・レーン・PR で共通。§7.2）。意味が違う語は同じ見た目にしない。plan / run の Pending は未着手なので `TEXT_MUTED`、PR の Pending は未完了の CI check があるという判定なので `RUNNING` を使う。
- **注意行の専用ペア**: `QUESTION_*`、`UNREAD_*`、`EXTERNAL_WORKING_*`（それぞれ FG と SURFACE）。マージ済み PR は `MERGED_FG`。
- **テキスト選択**（`visuals_for`）:

| プリセット | selection.bg_fill | selection.stroke（幅 1） |
|---|---|---|
| Graphite | `ACCENT` | `ACCENT_FG` |
| HighContrast | `HIGH_CONTRAST_SELECTION` `#946b00` | `ACCENT_FG` |
| TokyoNight | `SELECTED_ROW` | `ACCENT` |
| CatppuccinMocha | `SELECTED_ROW` | `ACCENT` |

- 他: hyperlink=`LINK`、error_fg=`ERROR_FG`、warn_fg=`WARNING_FG`、weak_text=`TEXT_MUTED`、dock 区切り線は idle `BORDER` / hover `TEXT_MUTED` / drag `ACCENT`。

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

Use the shared Rust spacing, color, corner and stroke tokens for egui and DOM controls. The page stylesheet sizes the stage and canvas; it is not a second widget theme.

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

The canvas uses Inter, Hack, and Phosphor; the browser provides system glyph fallback (including Japanese). Use at least `WEB_INPUT_FONT` (16 CSS px) in DOM inputs to avoid focus-induced zoom on iOS.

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
- コンポーザー（`crates/gui/src/core_client/conversation/composer.rs`）: 外枠は `surface_frame(SURFACE_RAISED)` に角丸 `R_XL` 14・内側余白 (`SP_2`, `SP_1`) = (8, 4)（Web は縦 6）。行間は 2、セレクタ行は高さ 20 のゴースト（ホバー時だけ枠）、主ボタンは 28。中の入力は手で伸ばさず、折り返した内容に合わせて高さが自動で伸びる。**入力ビューポートの高さ**は下限 `COMPOSER_MIN_HEIGHT − 2×COMPOSER_INPUT_PAD.1` = 24（入力の余白は (10, 4)。1 行のときはボタンと中心を揃える）、上限 `COMPOSER_MAX_HEIGHT` 180 で、内容が上限を超えると入力欄の内部でスクロールする。`COMPOSER_MIN_HEIGHT`（32）は外枠込みの目安値で、入力欄そのものの高さではない。入力背景は `INPUT`。
- ペイン内の一覧の高さとページ読み込み: `crates/gui/src/core_client/features/layout.rs` を参照（数値は §9.3）。

### 6.2 Web: dock or single column

- Use the Web dock at 900 × 600 logical points and above (both limits); otherwise show one pane at a time with a top bar and a back path. Use the Web allowlist for the default dock, menus and restored layouts.
- Use hash routes for projects, conversations, and the cross-thread Inbox. The management address explains that management is disabled on the Web; it offers no management actions.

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

Use the shared run, question, approval, and notice widgets. Keep connection and reload notices visible in the shell. Approve and Stop follow the same single-press interaction as the approved Web layout. Keep pending message outcomes distinct: Sending, Unconfirmed, and Not sent.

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
| コンポーザー | 外枠 `SURFACE_RAISED`・`R_XL` 14・余白 (8, 4)・線 1 `BORDER`。入力ビューポートは自動で伸び、下限 24・上限 180（内部スクロール）。手でのリサイズなし（§6.1） | `crates/gui/src/core_client/conversation/composer.rs` |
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
| テーマ設定 | Graphite / TokyoNight / CatppuccinMocha / HighContrast のラジオ。HighContrast の hover に「Graphite と同じ色で選択ハイライトだけが違う」英語 tooltip（§2.1） | `panes/theme_widgets.rs` |

### 8.2 Web

- Keep the composer as a browser textarea. Open other text inputs in a bottom editing sheet. Keep the focused element and controls inside the visual viewport when the keyboard opens or resizes it.
- Use DOM Send and Paste controls without taking focus from the textarea. Do not send while an IME composition is active.
- On touch devices, dragging the conversation scrolls it instead of selecting text. Offer Copy for text that cannot be selected by long press.

## 9. トークン表

「定義」列のパスは実在するファイル。ネイティブの色は `Palette` のフィールド名がそのままトークン名で、`Palette::graphite()`、`Palette::tokyo_night()`、`Palette::catppuccin_mocha()`（いずれも `crates/gui/src/theme/tokens.rs`）が値を定義する。HighContrast は Graphite と同じパレット。値が同じでも役割が違うトークンは別のまま残す（基準と例は §2.2）。

### 9.1 ネイティブ: 色（`tokens.rs` の `Palette.<名前>`）

| トークン | Graphite（= HighContrast） | TokyoNight | CatppuccinMocha | 役割 |
|---|---|---|---|---|
| `CANVAS` | `#0a0a0a` | `#1a1b26` | `#1e1e2e` | ペイン背景（panel_fill） |
| `SURFACE` | `#111111` | `#1f2335` | `#181825` | 面（faint_bg） |
| `SURFACE_RAISED` | `#141414` | `#292e42` | `#313244` | 一段上の面（コード・通常ボタン・タブ active） |
| `OVERLAY` | `#191919` | `#30354e` | `#181825` | ウィンドウ・モーダルの背景 |
| `TEXT` | `#f5f5f5` | `#c0caf5` | `#cdd6f4` | 通常文字 |
| `TEXT_MUTED` | `#818181` | `#9aa5ce` | `#a6adc8` | 弱い文字 |
| `BORDER` | `#191919` | `#292e42` | `#45475a` | 境界線 |
| `INPUT` | `#1e1e1e` | `#16161e` | `#11111b` | 入力背景 |
| `ACCENT` | `#346bf1` | `#7aa2f7` | `#89b4fa` | アクセント |
| `ACCENT_FG` | `#ffffff` | `#1a1b26` | `#1e1e2e` | アクセント上の文字 |
| `LINK` | `#60a5fa` | `#7aa2f7` | `#89b4fa` | リンクの文字、アクセント色のボタン文字 |
| `HOVER_ROW` | `#131313` | `#1f2335` | `#282839` | hover 行 |
| `ACTIVE_ROW` | `#1a1b1b` | `#283457` | `#3b3d4f` | active 行・フォーカス中タブ |
| `SELECTED_ROW` | `#111111` | `#283457` | `#3b3d4f` | 選択行 |
| `ERROR` | `#fb414a` | `#db4b4b` | `#f38ba8` | エラー基本色（状態語の基準ではない。認証状態など一部の枠・強調。§2.2） |
| `ERROR_FG` | `#ff6467` | `#f7768e` | `#f38ba8` | エラー前景（失敗。§7.2） |
| `ERROR_SURFACE` | `#301214` | `#37222c` | `#3e2e40` | エラー面 |
| `WARNING` | `#fe9a00` | `#ff9e64` | `#f9e2af` | 警告基本色（状態語の基準ではない。添付失敗の枠など一部の枠・強調。§2.2） |
| `WARNING_FG` | `#ffb900` | `#e0af68` | `#f9e2af` | 警告前景（停止・中断・ユーザー対応が必要。§7.2） |
| `WARNING_SURFACE` | `#312108` | `#3c2f2f` | `#3f3b41` | 警告面 |
| `SUCCESS` | `#34d399` | `#9ece6a` | `#a6e3a1` | 成功・完了（run Done、シェルジョブ exit 0、plan Completed、PR Passing） |
| `INFO` | `#60a5fa` | `#2ac3de` | `#74c7ec` | 情報 |
| `RUNNING` | `#22d3ee` | `#7dcfff` | `#89dceb` | 実行中（run、シェルジョブ、plan、レーン、PR の未完了 check。§7.2） |
| `WAITING` | `#60a5fa` | `#2ac3de` | `#b4befe` | 待機 |
| `QUESTION_FG` | `#f472b6` | `#ff8ac7` | `#f5c2e7` | 未回答質問の前景 |
| `QUESTION_SURFACE` | `#2b1320` | `#3a2537` | `#3e374a` | 未回答質問の面 |
| `UNREAD_FG` | `#60a5fa` | `#7aa2f7` | `#89b4fa` | 未読レポートの前景 |
| `UNREAD_SURFACE` | `#121f35` | `#252e48` | `#2e354d` | 未読レポートの面 |
| `EXTERNAL_WORKING_FG` | `#a78bfa` | `#bb9af7` | `#cba6f7` | 外部作業の前景 |
| `EXTERNAL_WORKING_SURFACE` | `#1f1635` | `#302c4b` | `#38324c` | 外部作業の面 |
| `MERGED_FG` | `#a371f7` | `#bb9af7` | `#cba6f7` | マージ済み PR |
| `SEARCH_MATCH` | `None` | `#2c3a64` | `ACCENT` at 25% | Background of a search match that is not the current one (`None`: `ACCENT` at 30%) |

### 9.2 ネイティブ: テーマ別の選択色（`style.rs` `visuals_for`）

§2.2 の表（Graphite / HighContrast / TokyoNight / CatppuccinMocha で `selection.bg_fill` と `selection.stroke` が異なる）。HighContrast の違いはこの選択色だけで、Palette は Graphite と同じ。選択文字は全プリセットで 4.5:1 以上（`selected_text_contrasts_with_the_selection_fill`）。ステータス色のラベルは選択中だけ `status_label_color` を通し、Graphite / HighContrast では選択文字の色にする（塗りの上ではどのステータス色も 4.5:1 に届かない）。ロール色など任意の色のラベル（Discord の quarantine role の選択肢）は、全プリセットで選択中は色を指定せず選択文字の色にする。Features の "Applies now" チップの塗りは、Graphite / HighContrast の選択ハイライトが 3:1 以上になるよう `SUCCESS` の 14%（他のチップより薄い）。選択 stroke は、フォーカス中の入力欄の枠、選択中のアイコンボタン、ブラウザのタブ名では塗りなしで暗い面に直接描かれる。塗りだけに合わせて暗い色にしない。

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

### 9.4 Web

Browser-specific values live in `crates/gui/src/theme/tokens.rs`. `WEB_DOCK_MIN_WIDTH` and `WEB_DOCK_MIN_HEIGHT` select the shell; `WEB_INPUT_FONT` sets the minimum CSS font size of page inputs.

## 10. Native and Web differences

The design tokens are shared. Window, local preview, Terminal, and other desktop-only panes are not available in the browser. The browser manages the keyboard, text composition, clipboard, and system font fallback; keep these behaviors native to the browser rather than emulating them in the canvas. By user decision, the new Web UI does not include speech output (SpeechSynthesis).

## 11. 修正候補

直さない。後続の整理・再構築で判断するための記録。「影響」は実装を読んで推測できる範囲に限る（実害の確認はしていない）。

### 11.1 ネイティブ

None open. N6 (selected text in High Contrast at 2.70:1) was fixed in #2339.

**Not planned (user decision `question-6a6dc098e35fd8a3b5776c1e795830b5-0`, #2339)**: these are below 4.5:1 and stay as they are. Do not report them as new findings.

- Muted text in Graphite and High Contrast on the input, active-row and status-tinted surfaces: 4.0 - 4.4.
- Code-block syntax colours: comments (Graphite 4.17, Tokyo Night 3.04, Catppuccin Mocha 2.85), strings (Tokyo Night 4.43, Catppuccin Mocha 4.14), keywords (Catppuccin Mocha 4.35), literals (Catppuccin Mocha 4.42).

### 11.2 Web

Verify Web-specific layout and native browser behaviors with the checks in [Browser verification](browser.md#web-workbench-verification). A passing Chromium check does not establish that the iOS keyboard behaves the same way.

## 12. UI 文言方針

- 文章は大幅に減らし、要点だけを残す。説明文は読まれない前提で書く。
- 表せるものはアイコンにする。アイコンだけの箇所には tooltip とアクセシビリティ用ラベルを付ける。
- システム内部の都合は書かない（悪い例:「OS Keyring に保存しています」／良い例:「stored」）。secret は入力欄と replace ボタンで扱い、設定済みなら「stored」とだけ表示する。
- ID ではなく表示名を出す。
- 手入力より選択を優先し、ID の入力を強いず一覧から選べるようにする。面倒なセットアップをユーザーに求めない。

## 未確認事項

調査で確認しきれていない点。「存在しない」とは限らない。

- ネイティブ: 全 `.rs` のハードコード色・寸法の網羅（`Color32::from_rgb` 等を grep した範囲で非テストの該当は §2.3 のもののみ。`from_rgb` 以外の生成や寸法リテラルの全件は未確認）。トースト型の通知、disabled の見た目、Markdown 本文（見出し・コード）の個別寸法、コードのシンタックス色（`egui_extras` の `CodeTheme` 依存）、widget のフォーカス表現（egui 既定のまま使っているか）。
- 色のコントラスト比は未計算。
- mock（`assets/ui-guidelines-mock.html`）が実装から近似した箇所は mock 側の注記に従う。
