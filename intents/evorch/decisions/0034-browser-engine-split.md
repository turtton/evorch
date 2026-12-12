# ADR 0034: ブラウザ基盤を用途で分ける（HTMLプレビューはCEF OSR、agentの閲覧は外部Chromium + CDP）

## Status

Accepted（2026-10-18）。利用者との設計相談で方針に合意した。[ADR 0029](0029-conversation-artifacts.md) が保留した「egui内でのwebview埋め込みと、会話内での対話的なHTML表示」を閉じる。ADR 0029 段階2の「HTMLはChromiumのスナップショットを撮り、操作はBrowser paneで行う」のうち、Browser paneの実体をこのADRで決める。→ 2026-10-22 に、利用者との相談で配布の方針を変更した。Nixの既定パッケージ（x86_64-linux）はCEFを含み、`gui`の`browser` featureは既定で有効にする。cargoの`cef` featureはopt-inのまま残す（下記「配布」）。→ 2026-10-23 に、利用者との相談で手動のBrowser windowを廃止し、Agent browserはwindowから会話ごとのdockタブに移した（[docs/browser.md](../../../docs/browser.md)）。→ 2026-12-01 に、利用者の回答（question-9a70f08204480fd4ce2eacb03e528ddb、question-07ebf19ba9a8622fcd46817100a78f0d）で、desktop previewの描画をGUI所有のrenderer helperへ移す方針と、CEFが使えないときの扱い（Portal fallbackの廃止）を決めた（下記「2026-12-01 改訂」）。sidecarの未決事項も閉じた。→ 2026-12-12 に、会話カードの静止画を大きくし、押すとその場でライブにする改訂を行った（下記「2026-12-12 改訂」）。→ 同日、その後続（PR-C）として、カードの拡大modalと「既定のアプリで開く」を実装し、カードからBrowser paneへ開く入口を撤去した。外部アプリに渡す操作は信頼境界の変更を含み、利用者の承認を得た（qgroup-53b9f965、qgroup-d6ccc2a5。同じ「2026-12-12 改訂」の「PR-Cの実装」）。

## Context

2026-10-17時点の部品は次のとおりである。

- opt-inの`browser` feature（`crates/gui/src/browser/`、[docs/browser.md](../../../docs/browser.md)）は、chromiumoxideで外部のChromiumを起動し、CDPのscreencastで届くJPEGをeguiのtextureに描く。操作はHTTP(S)へのNavigateとCSSセレクタのClickだけで、マウス・キー・IMEは転送しない。浮動windowとして開き、agentからは使えない。
- `present`したHTMLは、カードの「Open」でXDG Desktop Portal経由の外部アプリに渡すだけである（`crates/gui/src/model/artifact_opener.rs`）。
- agentが使えるWebツールは`web_search`と`web_fetch`だけである。
- tool結果は`ToolResultContent::Text`だけで、MCPの画像も`McpToolResult::text()`で捨てている。

求めるものは2つある。

- **A: agentのブラウザ操作。** navigate・click・type・scroll・screenshot・ページ構造の取得をtoolとして持たせ、結果（画像を含む）をmodelへ返す。
- **B: 利用者が`present`されたHTMLをアプリ内で操作できること。** 表示はoffline（ネットワーク遮断）で行う。

### 候補の比較（2026-10-17）

| 候補 | 判断 | 理由 |
|---|---|---|
| wry / WebKitGTK | 不採用 | `build_as_child`はX11専用で、Waylandのeframe windowには埋め込めない。CDPがなく、Aは独自のJS操作になる。依存が約0.9 GB増える |
| Servo | 保留 | AとBの両方を満たしうるが、毎月のAPI破壊、mozjsのビルド、GLとwgpuの同居、実ページ互換に課題がある |
| Blitz | 保留 | wgpu 30でeframeと相性がよいが、JSを実行できない |
| 既存のCDP screencastを拡張 | Aに採用 | 試作で検証（下記） |
| CEF OSR（tauri-apps/cef-rs） | Bに採用 | 試作で検証（下記） |

### 試作の結果

同じfixture（ネイティブのpopupとIMEの`controls.html`、遮断を検査する`leak.html`、agent操作シナリオの`app.html`）で、releaseビルドで自動計測した。計測環境はRyzen 9 7900、Chromium 154、niri（Wayland）。

| 項目 | CDP screencast | CEF OSR |
|---|---|---|
| `<select>`・date・colorのpopup | 映らない | textureに描画される |
| HiDPI | screencastはCSS pxの解像度しか出さない。静止後150 msで2xのscreenshotに差し替えても、動いている間はぼやける | 常に2xで描画される |
| fps | 60 | 60 |
| CPU（アニメーション中） | Chromiumで1コアの63〜73% | プロセスツリー全体で5%（2xのスクロールは49%） |
| クリックから表示まで | p50 12.3 ms | p50 16.5 ms（約1フレーム） |
| メモリ（ページ1枚、PSS） | 544 MiB | 335 MB |
| CDP経由のIME | 変換・確定は正しい。変換中のEnterがページに届くので、埋め込み側で止める必要がある | 変換・確定は正しい。確定のEnterはページに届かない |
| offline表示の遮断 | 外部への接続0件。WebRTCのUDPはprofileの`webrtc.ip_handling_policy`でしか止まらない | 外部へのTCP・UDPは0件。WebRTCはrendererでAPIを削除して止めた |
| 通常ブラウジングとの同居 | 1つのChromiumの中でbrowser contextを分けられる | 不可。CEF 154はrequest context単位のproxyとWebRTCの設定を無視する |
| agentシナリオ（AX snapshotとref） | 4/4成功。snapshotは約54〜421 token | 4/4成功。snapshotは約108〜336 token |
| クラッシュ | 別プロセスなのでGUIに影響しない | rendererをkillしてもGUIは残り、reload 31 msで復帰する。browserプロセスはGUIと同じプロセスで動く |
| 配布 | 外部のChromiumを使う | 約310〜375 MB（strip後）。cef-rsはCEFのversionと`=`で固定される |

CEFは`ozone-platform=headless`ならWayland、X11、ディスプレイなしのどれでも初期化できた。GPU経路は、dev shellのglibcと`/run/opengl-driver`のmesaが合わず評価できていない。計測はGPUを無効にして行った。

## Decision

### 用途でエンジンを分ける

- **B（HTMLプレビュー）はCEF OSRをeguiに埋め込む。**
  - **注（2026-12-01）**: このBの項目のうち、GUIプロセス内でCEFを動かすこと、popup・JSダイアログ・クリップボードの転送、ページからホストへのコピー連携は、**当初のGUI内CEF（旧`CefView`）の設計**である。現在の製品の仕様ではない。CEFはGUIと別プロセスのrenderer helperで動く（[ADR 0045](0045-single-core-and-client-protocol.md) §3）。desktop previewの機能範囲は下記「2026-12-01 改訂」による。そこでは対話ダイアログとコピー連携を含めず、pasteも転送しない。下の「ページはホストのクリップボードを読めない」、agent用ページのダイアログの扱い、用途の限定、遮断の条件は現行も有効である。
  - CEFの描画（OnPaintのCPUバッファ）をwgpuのtextureに書き込み、eguiのpaneに表示する。マウス・ホイール・キー・IME・カーソル・popup・JSダイアログ・クリップボードはevorchが転送する。
  - クリップボードはページからホストへのコピーだけを渡す（2026-10-19）。headlessのCEFは自前のクリップボードを持つので、各ページのcontextにページのscriptより先に入れるhookが、ユーザー操作に伴うコピーを拾ってbrowserプロセスに送る。対象はcopy・cutイベント（`element.select()`後のCtrl+Cと`execCommand('copy')`を含む）と`navigator.clipboard.writeText`である。ページはホストのクリップボードを読めない。
  - 利用者が見ていないagent用のページでは、JSダイアログを誰にも出さない。alertは閉じ、confirmとpromptは取り消し、tool結果に記録する。
  - このCEFは`present`されたartifactの表示とagentによるartifactの確認だけに使い、通常のWeb閲覧には使わない。CEF 154ではcontext単位のネットワーク設定が効かないためである。
  - 遮断は多層で行う。
    - artifactは架空のoriginで、scheme handlerから配信する。
    - それ以外のrequestはすべて取り消す。
    - CSPを付ける。
    - プロセス全体のproxyを到達不能な値にする。
    - WebRTCのAPIは削除する。
  - 遮断を検査するテスト（`leak.html`と同等）を常設する。
- **A（agentの閲覧）は外部のChromiumをCDPで操作する。**
  - 既存の`browser` featureの実装（chromiumoxide）を土台にする。headlessで起動し、信頼できないWebページをGUIとは別のプロセスに閉じ込める。
  - 到達できる先は`web_fetch`と同じネットワーク方針（network guard）に従わせ、CDPのFetchドメインで強制する。
  - 利用者はscreencastのpaneでagentの閲覧を観察できる。このpaneは観察用で、ネイティブのpopupが映らない制約は受け入れる。
- **agent用toolの層は1つにし、CDPの送り先を差し替えられるようにする。**
  - ページ構造は`Accessibility.getFullAXTree`から作ったsnapshotに要素ごとの`ref`を付けて返す。操作は`ref`で指定する。座標による操作はopt-inにする。CSSセレクタをmodelに推測させない。
  - 送り先は外部Chromium（chromiumoxide）とCEFのプロセス内DevTools（`execute_dev_tools_method`）の2つとする。agentが自分の作ったHTMLを確かめる用途（ADR 0029 段階3）は、CEFを送り先にしてofflineで行う。

### 前提として先に行うこと

- tool結果に画像を加える。providerごとの差は[ADR 0020](0020-canonical-message-normalization.md)の正規化で吸収する。MCPの画像も捨てずに渡す。
- ブラウザのセッション管理を`crates/gui`から独立したcrateに切り出し、runtimeとtoolsから使えるようにする。

### 会話のカード

- HTMLのカードは静的なスナップショットを表示する。スナップショットはCEFで撮る。
- カードを開くと、アプリ内のCEF paneで対話的に操作できる。
- ~~CEFを含まないビルドでは、これまでどおりPortalで外部アプリに渡す。~~ 2026-12-01 に廃止した（下記「2026-12-01 改訂」）。
- 会話のスクロールの中に動くブラウザを複数並べることはしない。1つのブラウザごとにrendererプロセスが付き、メモリが膨らむためである。
- 2026-12-12: 静止画を押すとカード内でライブになる（windowごとに1つ）。下記「2026-12-12 改訂」。

### 2026-12-01 改訂: desktop preview の描画元と、CEF が使えないときの扱い

利用者の回答（question-9a70f08204480fd4ce2eacb03e528ddb、表示先は question-07ebf19ba9a8622fcd46817100a78f0d）で次を決めた。所有の分担は[ADR 0045](0045-single-core-and-client-protocol.md) §3に書く。

- **表示先**: 利用者が開いたHTML artifactは、現行の**Browser pane**に表示して操作する。会話カードは上記のとおり静的スナップショットを出し、Openでpaneに大きく表示する（カードのOpenは2026-12-12に撤去した。下記「PR-Cの実装」）。カード内でのライブ操作は範囲外とする（2026-12-12に採用した。下記）（カードの静的スナップショットは別の作業単位）。
- **描画元**: desktop previewは、GUIが所有するrenderer helper（`evorch-renderer`）で描画する。GUIはartifactの本文をcoreから既存の読み取りで取得し、表示後の入力・resize・frame・Capture・Notices・Inspectはcoreを通さない。agentの`inspect_artifact`は引き続きcoreが所有するhelperで動く。
- **CEFが使えないとき**: CEF、helper、必要なbundleが使えない場合は、理由と上限付きのHTMLソースをpaneに表示する。**XDG Portalや外部ブラウザには渡さない。coreのrendererにも渡さない。** 外部アプリは同じ遮断の下にないためである。これにより上記のPortal fallbackは廃止する。
- **初回の範囲**: 自己完結したHTML（取り込み時に`<img src>`とCSS `url()`の画像をdata URIとして埋め込んだもの）と、現行のdesktop previewの入力・resize・Capture・Notices・Inspectとする。旧`CefView`の対話ダイアログ、ホストへのコピー連携、追加のHiDPI対応、切断をまたぐページ状態の保存は含めない。
- **paste**: ホストのクリップボードからの貼り付けはページへ転送しない。現行のdesktop previewは貼り付けを`Input.insertText`として転送しているので、これは意図的な動作の変更である。上記の「ページはホストのクリップボードを読めない」を優先する。通常のキー入力と日本語IMEは維持する。
- **遮断**: GUI所有のhelperも同じ`evorch-renderer`とofflineの設定（架空origin、request・navigationの遮断、CSP、到達不能なproxy、WebRTC APIの削除、Chromium sandbox）を通す。このADRの遮断の条件は変えない。

### 2026-12-12 改訂: 会話カードの静止画を大きくし、押すとその場でライブにする

[PR #1684](https://github.com/turtton/evorch/pull/1684)と[PR #1714](https://github.com/turtton/evorch/pull/1714)で実装した。上記の「カード内でのライブ操作は範囲外」と「会話のカード」の「静的なスナップショット」を、次のとおり改訂する。「会話のスクロールの中に動くブラウザを複数並べることはしない」は維持する（ライブはwindowごとに1つ）。

- **静止画**: HTMLカードの静止画は、高さを幅の16:9、transcriptのスクロール領域の0.7倍以下、120ポイント以上とする大きな枠に、撮った960x540を拡大せずに全体表示する。ディスクには書かない。
- **ライブ化**: 会話タブで静止画を押すと、そのカードのページがその場でライブになる。ページはBrowser paneと同じGUI所有のhelperで動き、同じofflineの遮断を通し、helperの4枠の1つを使う。
  - ライブはwindow全体で1つまで。別のカードを押すと、それまでのライブは元の静止画に戻る。
  - 画面外に出たら描画を止め、threadを切り替えたら閉じる。Browser paneへのOpenはインラインのライブを先に閉じる。
  - Runタブとsubagentsのpaneは静止画のままで、ライブにならない。
  - ホイールは、ページがキーボードを持ち、ポインタがページの上にあるときだけページへ送る。
  - 停止は、カードのヘッダーの「Stop live page」（STOP_CIRCLE）で行う。ページの外に置く。
  - 描画できるrendererがない場合とwasm32ビルドでは、ライブにならない。当初は押すとOpenと同じくpaneで開いたが、PR-Cで下記のとおり改めた。

#### PR-Cの実装（2026-12-12。拡大modal: #1730、既定のアプリで開く: #1731）

- **拡大modal（#1730）**: Conversationタブのカードは、モーダルに拡大できる。すでにライブのページはそのまま移し、静止画のカードはそのページをライブにしてモーダルに出す。どちらも既存のライブpreviewを使い回し、新しいページは作らないので、ライブはwindowに1つのままである。閉じると、ページはそのカードの中でライブのまま残る。
  - 入口は、カードの行の拡大ボタン（CORNERS_OUT）と右クリックメニューの「Expand」である。
  - 閉じるのは、Esc、×、暗幕のいずれかである。ページがキーボードを持つ間のEscはページへ渡す。
  - ページにフォーカスがないとき、ホイールはページに渡さない。ライブ中だけ「Live」のピルを出す。読み込みに失敗したら「Open again」を出す。
  - 拡大できるのは、自分のconversationのカードで、rendererが動かせるときだけである。
- **既定のアプリで開く（#1731）**: 利用者が明示して操作したときだけ、検証済みのHTMLをOSの既定のアプリ（`text/html`に関連付けられたアプリ）に渡す。
  - **入口**は、右クリックメニューの「Open in default app」（Conversation、Run、Subagentsのカード）、拡大modalのヘッダーのボタン、rendererが動かせない窓のカード枠のボタン、ライブがUnavailableになったときのボタンである。確認は出さず、押したらすぐ開く。自動のfallbackは作らない。Run・Subagentsのカードは押しても何もせず、メニューにだけ出す。受け継いだカード、projectが不明なカード、wasm32、Web shellには出さない。
  - **完了の定義（B）**: GUIが、検証付きの読み取りで得たバイト列を一時ファイルに書き、読み取り専用で開き直して同じファイルだと確かめたFDを、XDG Desktop Portalの`OpenURI.OpenFile`に渡す。Portalがメソッドを受け付けた時点で完了とする。何で開くかはOSが決め、evorchは`ask`などを指定しない。受け付けの拒否、渡せなかった場合、起動の失敗は、statusに1行だけ出す。受け付け後は追わない（最終Responseの待機、安全弁、OS側の件数制限、切断後の回収はしない）。取り消せるのは、受け付けから読み取りの完了までで、この間はGUIで1件に限る。
  - **一時ファイル**: OSの一時領域に`evorch-*.html`を排他的に作成し（0600）、自動では消さない。開いたアプリが後から読むことがあるためである。
  - **撤去したもの**: HTMLカードの行のOpen、rendererがないときのカードの静止画の押下でpaneへ開く経路、その会話側の保留（`pending_pages`、`MAX_PENDING_PAGES`、`open_card_artifact`のpageの分岐）。画像カードのOpen、Artifactsタブの「Open preview」、会話ヘッダーのPreviewボタンは残る。
- **信頼境界の変更**: 上記「2026-12-01 改訂」は、CEFが使えないときも**XDG Portalや外部ブラウザには渡さない**とし、外部アプリは同じ遮断の下にないことを理由にPortal fallbackを廃止した。この決定は、**自動のfallbackとしては**そのまま有効である。PR-Cは、それとは別に、利用者の明示の操作に限って外部アプリへ渡す入口を足す。開いたページはevorchの遮断（offline、CSP、到達不能なproxy、WebRTCの削除）の外で動き、scriptは外部と通信できる。この境界の変更を利用者が承認した（qgroup-53b9f965、qgroup-d6ccc2a5）。Browser paneとカードのライブpreviewの遮断は変えない。
- **既知の制限**: snap版のブラウザなど、一時領域を読めないアプリでは開けないことがある。実際のPortalでは、同じ接続からの2回の連続した受け付けまでを確かめた。ブラウザへの実際の表示と、Portalが止まっているときのstatus表示は未確認である。

### 配布

- CEFは当面cargo featureでopt-inにする。
  - 2026-10-22改訂: cargoの`cef` featureはopt-inのまま残す。既定で有効にすると、Nixの外のcargoビルド（CIの各jobと各開発環境）がCEF（展開後約1.8 GB）の取得を必要とするためである。
  - 代わりにNixの既定パッケージ（`packages.default`と`evorch-gui`）を、x86_64-linuxではCEF入りにする。CLIなどは`evorch`から取り、`evorch-gui`は`evorch-gui-cef`を起動する。CEFの配布物がない他のsystemでは、これまでの`evorch`のままとする。CEFを含まない版は`.#evorch`で引き続き取得できる。
  - `gui`の`browser` feature（Agent browserの表示。当初はBrowser windowも含んだが2026-10-23に廃止）は既定で有効にする。`runtime`と`tools`がすでに`browser` crateに依存しているので、依存は増えない。`cef` featureも`browser`を有効にする。
- Nixでは、cef-rsが固定するversionのCEF配布物を`fetchurl`でhashを固定して取得する。`libcef.so`をstripし、localeを絞る。helperバイナリをevorch-guiと同じディレクトリに置く。
- SUIDの`chrome-sandbox`は使わず、user namespaceのsandboxに頼る。
- GPUは既定で無効にし、GPU経路は後で評価する。

## Consequences

- 利用者は`present`されたHTMLモックを、本物のChromiumとしてアプリ内で操作できる。popup、HiDPI、IME、CPU負荷のどれも、screencast方式より良い。
- agentはrefを使った安定した操作でWebを閲覧でき、閲覧するページはGUIと別のプロセスに閉じ込められる。
- Chromiumが2系統になる。同梱するCEFと、外部のChromiumである。
- 配布物が約310〜375 MB増える。
- CEFの更新への追従が月に1回ほど、1回0.5〜1日かかる。cef-rsの`accelerated_osr`はwgpuのversionを固定するので、eguiの更新でCEF側の追従を待つことがある。
- （当初のGUI内CEF、旧`CefView`の構成では）CEFのbrowserプロセスがGUIと同じプロセスで動くので、libcefの異常終了はGUIごと落ちる。現在はGUIと別プロセスのrenderer helperで動くので、GUIを巻き込まない（Open questionsのsidecarの項）。
- 工数の見込みは次のとおりである。
  - Bの製品化: 3〜4週
  - Aの製品化: 2〜3週
  - 共通の前提（tool結果の画像化とcrateの切り出し）: 1〜2週

## Open questions

- niri上のfcitx5で、CEFでの実際の日本語入力（変換中の表示、候補窓の位置、確定のEnter）が正しく動くか。利用者が実機で確かめる。
- GPU経路（dmabufの取り込み）を使うかどうか。dev shellのglibcとmesaの不整合を解消してから評価する。
- ~~CEFをsidecarプロセスに分けて、GUIを巻き込まないようにするか。~~ 解決済み。CEFはGUIと別プロセスの renderer helper（`evorch-renderer`）で動く（[ADR 0045](0045-single-core-and-client-protocol.md) §3）。desktop previewのhelperはGUIが所有する方針とし（2026-12-01決定、未実装。現行はcoreが所有）、agent用のhelperはcoreが所有する。libcefの異常終了はGUIを巻き込まない（上記Consequencesの該当項を参照）。
