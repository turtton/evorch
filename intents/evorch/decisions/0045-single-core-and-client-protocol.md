# ADR 0045: コアを 1 プロセスにし、GUI・Web・CLI を共通 protocol のクライアントにする

## Status

Proposed

## Context

[ADR 0005](0005-headless-kernel-and-gui-separation.md) および mission 原則 6（GUI は Headless Agent Kernel の上に乗るだけ）では、Agent Kernel を headless な中核とし、GUI はイベントストリームを購読する設計を掲げていた。しかし現在の実装では、`crates/gui` が `runtime`・`storage`・`sandbox` など 16 の内部 crate に直接依存しており、各 GUI プロセスが個別に runtime を内蔵している（`bin/evorch-gui.rs` が composition root となっている）。

この構成により、複数 GUI 間の協調において以下の複雑さが生じている。

- **所有権と調停の複雑さ**: [ADR 0024](0024-process-owner-claim.md) で導入された `owners.db`、プロセス間 Unix domain socket、heartbeat、claim/handoff、generation fence、`readonly_threads`。
- **表示同期と競合**: 共有 DB ポーリングによる表示同期（`shared_feed`）、および `sidebar.json` の 3-way merge。
- **高負荷時の障害実績**: 高負荷環境下で `owners.db` のロック競合により run が Error 終了し、終端イベント欠落によって GUI 上で実行中表示が残る問題が発生した（ADR 0024 追記参照）。
- **プロセス独立の利点の形骸化**: 「個別の GUI を再起動して最新版に更新できる」という利点は、頻繁な SQLite スキーマ変更により結局すべての GUI プロセスの停止が必要となるため、実際には薄れている。

さらに利用形態として、外出先や離席時にスマートフォンから Tailscale 経由で evorch を操作したいという強い要求がある（チャット返信、`ask_user` への質問回答、ツール実行承認など）。

先行するシステム設計として以下を参考にする。
- **OpenCode**: `serve` と `attach` / `web` の分離、HTTP + SSE による接続、`127.0.0.1` へのローカルバインド。
- **Codex app-server**: read / resume / subscribe / unsubscribe の分離、購読者ゼロになったスレッドのアンロード機構。

これらを踏まえ、runtime・storage・sandbox を単一のコアプロセスに集約し、GUI・Web・CLI を同一の共通 protocol を介したクライアントとするアーキテクチャへ移行する。

## Decision

### 1. ユーザー設定ディレクトリごとの単一コアプロセス

コアプロセス（`evorch-core`）は、ユーザー（設定ディレクトリ＝DB の配置場所）単位で 1 つだけ起動する。

- コアプロセスは `runtime`、`storage`、`sandbox`、`credential`、`secret-guard` を一元的に保持する。
- 同一設定ディレクトリ配下の全プロジェクト・全スレッド・全 run は、同一のコアプロセスが管理・実行する。
- 設定ディレクトリ（`EVORCH_CONFIG_DIR` 等）が異なれば別コアとして起動できる。これにより、開発中の試験ビルドや別環境を互いに干渉せず並行して動かせる。

### 2. ライフサイクル（オンデマンド自動起動とアイドル終了）

コアプロセスは OS 起動時の自動起動や常時常駐サービス（systemd 等）とはしない。最初のローカルクライアントが必要としたときにオンデマンドで自動起動し、不要になれば自動終了する。

- **起動契機**: 最初のローカルクライアント（デスクトップ GUI 等）の起動時に、コアプロセスが動いていなければ別プロセスとして自動起動する。Web UI は稼働中のコアに接続するだけであり、停止中のコアをブラウザから起動しない。コアが停止中（OS 起動直後等）は、ローカルでデスクトップ GUI を開く等して起動する。
- **単一インスタンス保証（ロック 2 本）**: 単一起動はロックファイルで保証する。ロックは次の 2 本とする。
  - `.evorch-core.launch`: 起動役の選出から readiness までの排他。cold spawn 時は起動役が子プロセスへ FD を継承する。
  - `.evorch-core.lock`: コアの lifetime。予定再起動の exec 時に後継へ FD を継承する。
  - 既存の `.evorch-core.start` は廃止する。
  - lifetime probe（生存確認）は `.evorch-core.launch` を保持している間だけ行う。
  - Unix domain socket の存在のみで生存を判定せず、接続試行と readiness 応答を確認して判定する。
  - 保証の対象はローカル FS のみとする。ネットワーク FS 上の設定ディレクトリでの動作は保証しない。
- **起動の競合**: 子プロセスが AlreadyRunning で終了した場合は、起動失敗ではなく既存コアへの再接続として扱う。この場合、再起動予算（§9）は消費しない。
- **GUI と CLI の起動**: GUI と CLI はどちらも、コアが稼働していなければ起動してから接続する（connect-or-start）。
- **維持と終了**: 実行中の作業（turn、tool 実行、待機中の lane 等）が存在する間はコアプロセスを維持する。接続クライアント数が 0 かつ実行中作業がないアイドル状態が一定時間継続した場合に自動終了する。ただし、Web 配信機能が有効な間は Web 配信を常駐クライアント相当の保持理由とみなし、コアをアイドル自動終了しない。

#### 常駐する thread index owner（17d-3 の前提）

明示的に起動される単一コアは、activation から停止まで thread index owner を
1 つ持ち、クライアント操作がなくても公開済み request を終端まで進める。
ADR 0041 R5 の「隠れた daemon は起動しない」は、別の索引用 process の暗黙起動を
禁止するものであり、このコア内の常駐背景処理を禁止しない。lease が取れない間は
heartbeat ごとに再取得し、有効な lease なしには step しない。通常停止と planned
exit は lease を返し、planned exit では StopRequested で owner を止めて storage
barrier 後の索引 commit を防ぐ。異常終了後は lease の期限切れを待つ。

`pending` request が `pending` target を持つ間は idle 終了を抑止し、protocol の
retention reason は `pending_reindex` とする。背景の discovery だけでは抑止しない。
コアが lease を持つと、R5 の表どおり `--wait` なしの `reindex-threads` の既定出力は
`accepted` となり、終端を必要とする呼出しには `--wait` を用いる。19a までは旧 GUI
との lease 排他を維持する。v27 の `gui`/`cli` 制約に合わせコアは `cli` 種別を流用し、
独立した種別は follow-up とする（本変更で schema は変更しない）。

### 3. クライアントとしてのデスクトップ GUI

デスクトップ GUI（egui 描画・GPU 処理・CEF browser）はコア外のクライアントプロセスとする。

- GUI プロセスを閉じても、コア側で進行中の作業は中断されず継続する。
- GUI プロセスの再起動や更新を、実行中のエージェント作業を停止させることなく行える。
- GPU や CEF のクラッシュがエージェントの作業コンテキストを破壊しない。
- CEF / browser は、オンデマンドで起動される renderer helper としてコアの外に分離する。これにより、GUI が存在しなくてもエージェントのブラウザ関連の能力を維持する。helper は監視プロセスではなく、コアや GUI の死活監視を行わない。
- **renderer helper の所有の分担（2026-12-01）**: helper の実体（`evorch-renderer`）と offline の遮断（[ADR 0034](0034-browser-engine-split.md)）は共通とし、所有者を用途で分ける。
  - **desktop preview（利用者が開いた HTML artifact）は GUI が所有する helper で描画する。** 表示先は現行の Browser pane とする。GUI は artifact の本文を既存の `ArtifactsQuery::Get` と `ReadContent` でコアから取得する。検証の分担は次のとおりとする。
    - コアは、認可（project/thread、artifact ID）と保存レコード、digest の照合を行う。
    - GUI は、結合した本文を helper に渡す前に照合する。対象は、返った参照、`text/html`、上限（8 MiB）以内の長さ、offset の連続、EOF、全長、SHA-256 である。不一致・切断・取消のときは helper に渡さない。
    - 表示後の入力・resize・frame・Capture・Notices・Inspect は、GUI とその helper の間だけで行う。コアの renderer の資源枠を使わず、描画ごとにコアを往復しない。
  - **agent の `inspect_artifact` と agent 用のページはコアが所有する helper で動かす。** GUI の有無にも GUI の寿命にも依存させない。
  - CEF 同梱対象の Linux では、GUI は自分の helper を既存の `process-guard` を通してだけ起動する。GUI が強制終了しても、guard が所有者の終了を検知してその helper のプロセス群だけを終わらせる。helper 自身が GUI を監視するのではない。独自の監視 daemon や PID による掃除は作らない。
  - CEF・helper・bundle が使えないときは、desktop preview は理由と上限付きの HTML ソースを表示し、外部アプリにもコアの renderer にも渡さない（ADR 0034 の 2026-12-01 改訂）。GUI 本体は止めない。
  - **会話カードのライブ表示（2026-12-12）**: 会話タブでカードの静止画を押すと、そのページは Browser pane と同じ GUI 所有の helper でカード内に動く（window ごとに 1 つ、helper の 4 枠の 1 つを使う）。所有者・遮断・検証の分担は上記のままで、コアの経路や資源枠は増えない。決定は [ADR 0034](0034-browser-engine-split.md) の 2026-12-12 改訂。

### 4. 共通 protocol の定義と通信方式

すべてのクライアント（Desktop GUI、Web、CLI）は、フレームワークや runtime に依存しない serde 可能な共通 protocol を用いてコアと通信する。

- **メッセージ構成**: `Command`、`Query`、`Snapshot`、`UiEvent`、および構造化エラーから成る。
- **機能交換**: 接続確立時に protocol version と capability のハンドシェイクを行う。
- **統一ハンドラ**: デスクトップ GUI からの操作も Web からの操作も、コア内の同一の host handler および検証ロジックを通過する。
- **内部型の非公開**: raw `Event` や runtime / storage の内部型は外部 protocol に直接公開せず、クライアント向けの安定した DTO に変換して配信する。
- **Transport**:
  - デスクトップ GUI / CLI: Unix domain socket を使用する。
  - Web UI: HTTP（Command / Query 用）+ Server-Sent Events（SSE、UiEvent 配信）を使用する。
- **SSE の整合性と本文配信**:
  - SSE はメッセージの重複を許容する設計とする。欠落時は `Last-Event-ID` とコア側の bounded replay バッファ、または snapshot による再同期を行い、subscribe と snapshot の間に隙間を作らない。
  - メッセージ本文（body）は確定分のみを配信する（token streaming のクライアント配信は後続段階で検討）。

### 5. Web UI とリモート操作のセキュリティ

Web UI はデスクトップ GUI の別表現であり、機能制限は設けない。

- **操作権限**: ユーザー入力、質問回答、ツール実行承認をデフォルトで有効とする。
- **配信設定**: コアの Web 配信機能自体は設定により明示的にオン/オフを切り替えられる。
- **ネットワーク境界と利用者前提**: クライアントは agent を動かす環境の持ち主本人だけが使う前提とし、Web（loopback または Tailscale 経由）も本人用として扱う。コアの HTTP/SSE サーバーは `127.0.0.1` のみにバインドする。外部からのアクセスは Tailscale（Tailscale Serve 等）による安全なトンネリングを前提とする。
- **初期セキュリティ**: 初期段階では独自認証を設けず、Tailscale 等のネットワーク層でのアクセス制限に委ねる（後日、トークン認証等を別途検討）。ただし、ブラウザ経由の攻撃を防ぐため、CSRF 対策および DNS rebinding 対策として `Origin` ヘッダーおよび `Host` ヘッダーの厳格な検証を行う。
- **出力保護（クライアント表示と漏洩防止の境界）**:
  - 本人用クライアント（Unix domain socket のデスクトップ GUI、loopback / Tailscale 経由の Web）への出力（reply、snapshot、event）には、表示目的の伏せ字をかけない。
  - 表示目的の伏せ字は、第三者が見る空間（Discord 等）につなぐ adapter にだけ適用する。非プライベート空間を判定する仕組みや新しい設定項目は設けない。
  - 外部や他経路への漏洩を防ぐための保護は維持し、弱めない。対象は [ADR 0008](0008-threat-model-phased-adoption.md) の credential 隔離、[ADR 0018](0018-sqlite-storage-schema.md) の DB 保存、[ADR 0041](0041-thread-context-reference.md) の thread 参照と検索テキスト、各種保存、ログ・診断、および agent や provider への漏洩防止である。
  - なお、ツール結果に含まれる secret 形の文字列を保存・送信前に伏せ字化して run を止めない扱いは別途定める。

### 6. Provenance とマルチクライアント協調

回答や承認のトレーサビリティおよび複数クライアントからの操作の整合性を保つ。

- **Provenance 記録**: 質問回答およびツール承認の provenance には、行為者種別（Human または Agent）とインターフェース種別（Desktop、Web、CLI。CLI は既存の `Surface::Cli` を用いる）を記録する。端末固有情報や IP アドレスはプライバシー保護のため記録しない。
- **切断時の扱い（GUI と CLI で異なる）**: GUI は切断しても run を止めない（§3）。CLI は、Ctrl-C・切断・終了時に、その invocation が開始した run incarnation とその subtree だけを止める（§10）。
- **質問の扱い**: [ADR 0044](0044-lane-threads.md) の lead 宛て質問の扱いは、Web でもデスクトップ GUI と同様に処理する。
- **同時送信の競合**: 複数クライアントから同一スレッドへ同時にユーザー入力が送信された場合は、現行 GUI における同時送信と同様、コア側のメッセージキュー到着順で直列化して受け付ける。

### 7. ADR 0024 所有権モデルの置換

コアプロセスへの一元化に伴い、複数プロセス間の所有権機構を撤去する。

- **撤去対象**: 複数プロセス間の `owner` / `claim` / `handoff`、`owners.db`、`readonly_threads`、共有 DB ポーリング同期（`shared_feed`）、および `sidebar.json` の 3-way merge は、コア移行完了後に完全に撤去する。
- **Event Bus の位置づけ**: [ADR 0017](0017-event-bus-transport.md) で確定した in-process tokio broadcast の Event Bus は、「コアプロセス内」に適用範囲を限定して維持する。クライアントへは共通 protocol の `UiEvent` として配信する。
- **ADR 0044 Phase 1c との統合**: lane における wake → 復元 → ACK の往復処理はコアプロセス内で完結する。他 GUI 所有を理由とする NACK や調停待ち処理は不要となる。

### 8. 更新・再起動: 安全点再起動と自動再開

コアプロセスのバイナリ更新や設定変更を円滑に行うため、「安全点再起動＋自動再開」機構を設ける。

- **restart transaction**: 再起動要求には restart_id を割り当てる。複数クライアント（GUI・CLI）からの要求は、進行中の transaction に統合して 1 回の再起動にまとめる。
- **後継の起動**: 後継は、検証済みの対象バイナリ（新しい sibling や Nix store path など）へ exec する。旧コアは `.evorch-core.lock` の lifetime FD を後継へ引き継ぎ、単一インスタンスを切らさない。
- **予定再起動の扱い**: 予定再起動の 1 回はクラッシュ予算（§9）に数えない。
- **CLI の再接続**: （設計上の予定。現行の CLI では 5b 未実装で、invocation はプロセスをまたいで継続せず、この token 再接続は使えない。）CLI は後継が readiness になるまで最大 120 秒待つ。その後 30 秒以内に、同じ CLI が token で再接続した場合に限り、run を再開する。
- **安全点での停止手順**:
  1. コアは新規ターンの開始を停止する。
  2. 実行中のターンについて、tool call 境界（モデルへのリクエスト前または tool 完了後）まで進行させて checkpoint を保存する。
  3. コアプロセスを安全に終了する。
- **再開意図の永続化と自動再開**:
  - 停止直前に実行中（Active）だった run の再開意図をストレージに永続化する。
  - 新しいコアプロセスの起動時に、永続化された再開意図を読み込んで自動的に run を復元・再開する。
  - **cold 採用の条件（clean stop からの再開）**:
    - clean stop（`evorch core stop`、GUI の「Stop core」、`SIGTERM`/`SIGINT`）は自然待ち（45 秒）と封緘予算（受付から計 75 秒）の中で安全点 capture と clean seal を行うが、**45s / 75s はプロセス退出の SLA ではない**（プロセス回収や未完了 I/O の終了時刻を保証しない）。
    - cold 起動時に自動で再開するのは、**一意で検証済みの完全な clean seal と現在の権限（thread・project・binding・catalog/tool 整合）が揃っているときだけ**とする。`resume_intent` 単独では再開しない。
    - 封印できなかったもの（unsealed・重複/破損 seal・状態不整合・権限/tool 不一致等）は「要確認」になる。要確認には 2 種類あり、quarantine された graph（`quarantine` / `graphs` の一覧に ID が出るもの）だけが管理 CLI の明示処分を待つ。復旧 manifest がない run（`NoCommittedManifest`。たとえば停止時に shell が実行中で seal から除外された component）には graph ID がなく、管理 CLI では扱えないため、診断と会話の状態で確認する。また CLI invocation と承認権限はプロセスをまたいで継続せず、承認は再承認が必要となる。
- **長時間シェルジョブの扱い**:
  - コア再起動時に実行中のバックグラウンド shell job が存在する場合、再起動画面に一覧表示する。
  - ユーザーは「ジョブの完了を待ってから再起動」または「ジョブを中断して再起動後にモデルへ再実行を任せる」を選択できる。既定値は「待つ」とする。
- **DB スキーマ更新**: データベーススキーマの変更を伴う更新の際も、停止・マイグレーション・再起動の対象が単一のコアプロセスのみとなり、複数プロセス間の競合を排除できる。

### 9. 障害隔離と再接続

- **Panic 隔離**: run 単位の panic 隔離（既存の `AgentRunPanicked` イベントおよび `catch_unwind`）はコア内でそのまま維持する。1 つの run の失敗がコアプロセス全体を巻き込まないようにする。
- **再接続と自動リカバリ**: コアとの接続が切断された場合、ローカルクライアント（デスクトップ GUI、CLI）は接続先コアの再起動と再接続を試みる。
  - 自動再起動は、GUI / CLI などのローカルクライアントがいる間だけ行う。監視プロセスは置かない。
  - 再起動予算は設定ディレクトリ単位で共有し、永続化する。上限は 5 分に 3 回までとする。
  - 上限超過時: 再起動を停止し、ユーザーにエラーを表示して手動復旧を促す。
  - CLI が開始した run は、コアがクラッシュしても自動では復活させない。
- **残存リスクの明記**: プロセス単位の致命的障害（メモリ不足による OOM Killer、外部からの `kill -9`、プロセス abort 等）が発生した場合は、そのコアが扱っていた全プロジェクト・全作業が同時に影響を受ける。これは単一コア化に伴う残存リスクとして受容し、安全点 checkpoint とストレージ復旧契約（[ADR 0027](0027-restore-contract.md)）により復旧可能性を担保する。

### 10. CLI の動作（全面改訂・connect-or-start）

CLI（`evorch run` 等）は次の方針とする。

- **standalone 実行の廃止**: コアの外で単体動作する経路は持たない。CLI は connect-or-start とし、コアが稼働していなければ起動してから接続する。`run --db` も廃止し、設定は `--user-config` で指定する。
- **thread の扱い**: 実行のたびに新しい thread を作成し、GUI のサイドバーに表示する。`--thread <id>` を指定すると既存の thread を継続する。
- **終了時の停止範囲**: Ctrl-C、切断、終了時に止めるのは、その invocation が開始した run incarnation とその subtree だけとする。他の run への入力は、queue 中であれば取り消し、投入済みであれば detach を通知する（その run は止めない）。
- **質問と承認**: 既定では待機する。回答は terminal・GUI・Web のどこからでも行える。`--no-wait` を指定した場合は、入力待ちになったとき exit 3 で終了する。
- **終了コード**: 成功 0、失敗 1、`--no-wait` で入力待ちになったとき 3、Ctrl-C は 130。
- **サブコマンドの扱い**:
  - `eval`、`reindex-threads`、`maintenance backfill-events` はコア経由で実行する。
  - それ以外の `maintenance` は、コア停止時専用の管理ツールとする。
  - `inspect` は read-only の診断ツールとし、`--db` を維持する。
  - `benchmark` は、独立したストレージを持つ開発ツールとして例外扱いにする（設定 DB を開かない）。

### 11. アーキテクチャ境界の CI 検証

内部 crate 間の依存方向を確実に保つため、Cargo metadata（`cargo metadata`）ベースの静的依存検査を CI に組み込む。

- `crates/gui` や client crate が `crates/runtime` や `crates/storage` などのコア内部実装 crate に直接依存することを禁止する。
- 移行期間中は、既存の依存違反を allowlist として固定し、移行ステップの進捗に合わせて allowlist を段階的に削減する。19b で allowlist をゼロにする。
- **GUI 限定の依存（2026-12-01）**: §3 の GUI 所有 helper のため、`gui` に限って次の 2 つの workspace 依存だけを認める。
  - `gui` → `renderer-ipc`（CEF に依存しない helper のクライアント、制御・frame の socket）。
  - Linux の `gui` → `process-guard`（helper の起動と所有者の監視）。
  - どちらも他の workspace crate に依存しない。これは例外の追加であって allowlist ではない。違反の allowlist は空のままとする。検査（`scripts/check-workbench-boundaries.sh`）はこの 2 つを `gui` にだけ許し、`evorch` など他の frontend や、これらを経由したコア内部への依存には広げない。
  - `gui` は引き続き CEF をリンクしない。CEF をリンクするのは `evorch-renderer` と `browser-cef`（`cef` feature）だけである。

### 12. 段階的移行順序

並行作業との競合を避け、安全に移行を進めるため、以下の順序で実装する。実害が owner 機構側にあるためその撤去を早め、GUI の依存分離より先に PR 20 を行う。19b-G は GUI と protocol を広く変更するため、並行 lane との競合を避けて PR 20 の後に行う。B と C に技術的依存はない。

1. **Protocol / Client 層の策定**: `crates/protocol`（Command/Query/Snapshot/UiEvent/DTO）およびクライアント通信基盤の定義。
2. **Host ロジックの実装**: コア側のコマンド・クエリハンドラ、および承認要求の有効性管理（有効期限や解決済み判定）の実装。
3. **Web Adapter とスマホ向けフロントの構築**: HTTP + SSE の Web サーバー機能と、スマホ操作用 Web フロントエンドの実装（フロントエンドは §13 で egui wasm へ作り直す）。
4. **コア独立バイナリの構築と接続**: `evorch-core` バイナリの分離、単一インスタンス管理、およびプロセス間接続の実装。
5. **安全点再起動＋自動再開の実装**: checkpoint 保存、再開意図の永続化、および自動復元パイプラインの構築。
6. **デスクトップ GUI のクライアント化（opt-in）**: デスクトップ GUI の接続先をコアプロセスへ切り替える。初期は opt-in の core-client モードとし、embedded runtime への fallback は禁止する。デフォルトの切り替えは 19a で行う（安全点再起動機構が安定する前には切り替えない）。
7. **旧 embedded GUI と専用検証基盤の削除（A）**: `--legacy-embedded` と旧 GUI 専用検証基盤を削除する。
8. **owner 以外の責務の分離（C0）**: 挙動を変えずに owner 以外の責務を分離する準備 PR。
9. **ADR 0024 の撤去（C / PR 20）**: 旧所有権機構・共有 DB 同期として `owners.db`、heartbeat/claim、`readonly_threads`、`shared_feed`、`sidebar.json` merge を完全削除する。**完了**（#866、main `4f02becf`）。以後の排他は単一 core 前提の次の三つである: core lifetime lock、DB writer lock、`.ownership-lock` lease の下での root 全体の scratch sweep（起動時に DB と root の排他 lease を取れた core だけが行い、同じ root を共有する別 config が稼働中なら行わない）。同じ config を使う複数 core の同時運用はサポートしない。旧 core から新 core への更新は、旧 core を止めてから新 build を cold 起動する。`restart request` では handoff 1/2 の不一致のため切り替えられない（詳細は `docs/single-core-integration.md` と `crates/evorch-core/src/restart/README.md`）。
10. **GUI の内部 crate 依存ゼロ化（B / 19b-G）**: GUI の内部 crate への直接依存をなくす。
11. **依存 allowlist 全体のゼロ化（D / 19b-C）**: §11 の allowlist を CLI を含めて 0 にし、内部 crate への直接依存を CI で禁止する。

**移行期間の既知制約（PR 20 まで）**:

- **Stop の永続化遅延**: lane の起動待ち中に operator が Stop を出しても、owners registry の EXCLUSIVE ロックが長時間保持されていると Stop を直ちに durable に記録できない。その場合は Stop をメモリ上で先に有効化し、ロック解放後に記録を書き直す。書き直し前にコアが強制終了されると、再起動後に lane が復活することがある。この制約は PR 20 で解消し、所有権 guard の外に journal は新設しない（ユーザー決定: `question-5a4cb7e9cf8474970666fd7ee1b7667e`）。
- **一時的な二重 MCP 接続**: GUI とコアが並存している間、idle thread の handoff 直後に旧・新の MCP 接続が同時に存在することがある。ツールの二重実行は per-call fence で防止し、旧 owner は fence を検知したら MCP セッションを drain する。この状態は PR 20 で解消する（暫定判断）。
- **MCP 結果内の credential**: MCP の成功結果またはエラー content にサーバが credential を echo して含めても redaction は行わず、既存の挙動を維持する。一方、host が生成するログや診断には credential を含めない。

**19a の条件**: 単一 writer をデフォルトにするのは、管理画面の更新操作の移行が完了してからとする。read-only 表示だけは暫定の例外として、移行完了前も認める。

**並行開発との競合回避**:
現在並行して進んでいる PR #473（GUI 本文遅延読込）、PR #477（lane runtime）、および ADR 0044 Phase 1c と競合する箇所（`crates/gui/src/bin/evorch-gui.rs`、`crates/gui/src/app/history.rs`、`crates/gui/src/body/`、および Phase 1c の GUI wake 経路）の改修は、これらの PR および Phase 1c の完了を待ってから着手する。

### 13. Web UI クライアント: egui wasm（2026-12-11）

This section replaces the hand-written JS Web UI decision implied by §12 item 3. The transport (§4: HTTP + SSE), the security model (§5) and the protocol are unchanged; only the Web client implementation changes.

**Decision**

- The Web UI is rebuilt as an egui wasm application (option (c), eframe). It uses egui 0.38, and the native GUI and its vendored crates move to 0.38 as well.
- Japanese text is rendered by the browser with the fonts of the end device (`font=sys`); no CJK font is shipped.
- Text input on the Web uses a DOM `<textarea>` overlaid on the canvas ("B" variant) as the standard. Send and Paste are DOM buttons that do not take focus away from the textarea, so the on-screen keyboard stays open.
- Layout: a PC-width viewport uses the same dock as the native GUI; a phone-width viewport uses a single column without a dock. The native GUI keeps the current dock unchanged.
- Target devices: Android Chrome is the primary target; iOS (Safari and Chrome) is best-effort.
- Local-only features (terminal, diff, file pane, CEF preview, folder picker, `@` file mentions) are not available in the Web build.
- Reductions approved with the mock (M1, user approval): reading aloud is only what eframe provides through `SpeechSynthesis`, and no other screen-reader support is built; there is no light colour scheme (dark only); a device whose pointer is a finger has a Copy button in place of long-press text selection.
- Approve and Stop in the Inbox act at one press on the Web, as they do in the native GUI (user decision); there is no second confirming step.
- Every text field the Web allow-list can reach goes through a page element (`<textarea>` or `<input>`): egui's own text edit never takes the keyboard in a browser tab, and read-only code blocks take no egui focus either. The elements are styled at run time from the design tokens through the CSSOM, so the policy needs no inline style.
- Turning Web access on or off in Features applies at once on save, without restarting the core (W0, PR #1710; ProtocolVersion 49).

**Rollout stages**

1. Stages C3–C5: the wasm dist is embedded in the shipped artifacts but is **not published**; `/` keeps serving the current JS UI and `/next/` returns 404.
2. Stage P: the wasm UI is published at `/next/`. The conditions are the approved mock, the merged screens and input, the allow-list test of Web features, and a CSP check against the real dist.
3. After the user accepts it on real devices (Android Chrome, iOS Safari, iOS Chrome), stage C6 switches `/` to the wasm UI and removes the old JS UI and its tests.

**Status (2026-12-12)**: stage P is done (PR #1745, `e8a1bf0b`): the wasm UI is served at `/next/` and `/` is still the old JS UI. C3–C5 (bundle, Web shell, text input) are merged. C6 waits for acceptance on real devices and for the approval of U2 (below), which is still undecided.

**Drafts and sends**

- The draft of a thread's composer is kept in `localStorage` under `evorch:draft:<thread>` as plain text, the same key as the old page, so that the two pages at `/` and `/next/` share it.
- Sending a message to an existing thread (`SendChat`) removes the key at the send when it holds the words sent, as the old page does. Another tab that holds the same words loses them too; this is a known behaviour accepted by a lead decision and is to be reconsidered at C6. What the core answers never touches the key.
- The first message of a new conversation (`CreateExecution`) is the exception: its screen shows no bubble, so the key is removed only when the core has taken the message in (answer or receipt), and only if it still holds the words sent. A refusal for good puts the words of that message back in the composer; a lost answer and Dismiss leave the key.
- The thread id of a new conversation is made by the tab and kept per tab (`sessionStorage`, `evorch:new-conversation:<project>`) until the core has the thread, so a reload of the tab finds its draft and another tab's New conversation is a conversation of its own. A duplicated tab shares the id, and an address carried into another tab finds none (known limits).
- A message that may have left the tab is kept as a record (`evorch:pending:<submission>`) and is asked about by its receipt in the session it was sent in; nothing is sent again by itself.

**Bundling and evidence**

The wasm dist is built by one script and bundled through three routes: the Cargo product artifact, the Nix `evorch` package, and the Nix `evorch-core` package. For each route, two facts are verified separately: (a) the old UI opens and the new UI is not published; (b) the correct dist is present in the finished artifact.

The evidence for (b) must inspect the assets that the finished artifact actually retains, not a build-time constant. `evorch-core` provides a read-only mode (like `--print-renderer-helper`, it does not bootstrap and does not touch the network) that reads the same embedded asset table the router serves and prints a digest computed over the retained paths and bytes. The binary holds no digest constant: the digest is computed when the mode runs, from the embedded table. Each route compares this digest with the manifest written by the build script. A negative test confirms that a build with the assets removed but the digest constant left in place fails the check.

**Security**

The Content-Security-Policy changes only by adding `'wasm-unsafe-eval'` to `script-src`. The served HTML contains no inline code, and the existing Trusted Types policy is kept. Needing anything beyond this requires going back to the user.

**Pending decision (U2)**

After C6, a plain `cargo build` that does not run the web build script will not embed the Web UI, and the Web endpoint will show a "Web UI not built" page that points to the build procedure. This needs the user's approval **before C6**; it is undecided and recorded here until then.

## Consequences

### メリット（消せる複雑さ）
- [ADR 0024](0024-process-owner-claim.md) に由来する `owners.db`、Unix domain socket による claim/handoff、heartbeat、`Suspect`/`Stale`/`Claimable` 状態遷移、generation fence のコードを全廃できる。
- `owners.db` のロック競合による run のエラーや、終端イベント欠落による GUI のゾンビ実行中表示が根本的に解消される。
- 各 GUI が SQLite を直接ポーリングして同期していた `shared_feed` や、`sidebar.json` の 3-way merge の複雑さを撤去できる。
- 外出先・別端末（スマホ等）から安全に会話の閲覧、返答、質問への回答、ツール承認を行えるようになる。
- GUI プロセスを気軽に閉じたり再起動したりできるようになり、GPU/描画の不具合が実行中エージェントに波及しなくなる。

### デメリット・新たに必要な仕組み
- **単一インスタンス管理**: ロックファイルとソケットの健全性判定、プロセス起動・終了のライフサイクル管理が必要になる。
- **バージョン不一致のハンドリング**: コアとクライアントのバージョンが異なる場合、稼働中のジョブを勝手に強制終了させず、GUI 側の再起動やコアの再起動を促すプロトコルネゴシエーションが必要になる。
- **切断と再接続**: ネットワーク瞬断やコア再起動時のクライアント再接続処理、および未配信イベントの再同期（Last-Event-ID / snapshot）が必要になる。
- **承認要求の有効性管理**: 過去の `ApprovalRequested` イベントがクライアントの再接続やリロードで replay された際に、既に解決済みの承認要求を復活させないよう、コア側で承認要求の有効状態を一元管理する必要がある。
- **障害範囲の拡大と緩和**: 単一コアプロセスのクラッシュ（OOM 等）が全作業に波及する。これに対し、run 単位の catch_unwind 隔離、自動再起動、および安全点 checkpoint による復旧の確実化が不可欠となる。

## Alternatives

- **現状維持（GUI ごと runtime 内蔵＋ADR 0024 所有権モデル）**:
  複数プロセスのロック競合や表示の不整合が残り続け、Web/スマホ対応のたびに別プロセスとして所有権調停へ参加させる必要があり、保守コストが破綻する。
- **常時常駐 daemon（systemd 等によるサービス化）**:
  evorch を起動していない時もバックグラウンドでリソースを消費し続ける。また OS ごとのサービス登録や権限管理の負荷が増える。オンデマンド自動起動の方が利用実態に合致する。
- **最初の GUI プロセス内にコアを置き、他 GUI が接続する方式**:
  最初に起動した GUI ウィンドウをユーザーが閉じると全停止してしまう。また GUI 側の描画不具合やクラッシュにコアが巻き込まれる。
- **プロジェクトごとのコアプロセス分離**:
  evorch では同一の SQLite データベースやストレージをプロジェクト間で共有しているため、DB スキーマ変更時の全体停止問題が解消されず、所有権調停の複雑さも残る。
- **画面ストリーミング（VNC や WebRTC 等）による Web 操作**:
  スマホ環境における IME 日本語入力、テキスト選択、アクセシビリティ（a11y）、画面解像度追従に著しい難がある。
- **eframe wasm（当初は却下、2026-12-11 に見直して採用。§13）**:
  当初は、IME 日本語入力・テキスト選択・a11y の難しさと、現行 GUI が 16 crate に直接依存していて wasm 化が極めて困難なことを理由に却下していた。再比較のため P0（実機試作）で eframe 0.37/0.38 の wasm 版をスマホ実機で試した。判定表の 1（日本語入力）、2（貼り付け）、3（キーボード表示時に入力欄が隠れないこと）、6（日本語の表示）が○だったため採用した。依存の問題は、§11・§12 の GUI の内部 crate 依存ゼロ化と、ネイティブ専用部分の `cfg(target_arch = "wasm32")` による分離で解消できる。テキスト選択は Copy ボタンで代用し、スクリーンリーダー対応は行わない（利用者の決定）。
- **手書き JS の Web UI を維持する**:
  Web 専用の UI コードと検証基盤を、デスクトップ GUI と別に持ち続けることになる。egui wasm なら画面と共有ロジックをネイティブと共有でき、別実装の乖離を避けられる。

## 未決事項

- **素の `cargo build` で Web UI が入らなくなる件（U2、§13）**:
  C6 の後は、web build script を使わない `cargo build` に Web UI が含まれなくなる。C6 の前にユーザー承認を取る。**未決**。
- **Unix domain socket 上の Desktop 用 transport の詳細**:
  JSON-RPC 2.0、長さプレフィックス付き serde_json、あるいは WebSocket over Unix socket のいずれを採用するか。
- **Web 配信無効時のコアのアイドル終了の猶予時間**:
  Web 配信が無効で最後のクライアントが切断されてから、何分間待機してコアプロセスを安全に終了させるか（例: 5 分〜15 分）。
- **tool call 境界で止められない tool の扱い**:
  外部 LLM provider からの長文ストリーミング受信中や、外部 API コール待機中の turn をどのように安全点として中断・再開するか。
- **複雑な状態での再起動復元確認**:
  `ask_user` の未回答待ち状態、delegate された子 run の実行中状態、および [ADR 0042](0042-event-driven-waits.md) の wait 状態における、再起動後の復元動作の網羅的検証。
- **クロスプラットフォーム対応**:
  現時点では Linux first（[ADR 0009](0009-platform-linux-first-gui-only.md)）であるが、将来の Windows / macOS 対応における IPC（Named Pipes 等）の抽象化設計。
- **認証の後日導入**:
  Tailscale 外部からのアクセスを許可する場合の、セッショントークン発行やパスワード認証の仕様。

## Related

- [mission.md](../../mission.md): 原則 6（GUI は Headless Agent Kernel の上に乗るだけ）。
- [ADR 0003](0003-cache-first-context-engine.md): キャッシュ第一コンテキストエンジン（run 内安定性）。
- [ADR 0005](0005-headless-kernel-and-gui-separation.md): Headless Agent Kernel と GUI の分離。
- [ADR 0008](0008-threat-model-phased-adoption.md): 脅威モデル（credential 隔離・漏洩防止）。
- [ADR 0009](0009-platform-linux-first-gui-only.md): プラットフォーム方針（Linux first GUI）。
- [ADR 0017](0017-event-bus-transport.md): Event Bus の transport（in-process tokio broadcast のコア内維持）。
- [ADR 0018](0018-sqlite-storage-schema.md): SQLite アクセス層と storage schema（DB 保存時の秘密情報保護）。
- [ADR 0024](0024-process-owner-claim.md): thread process owner / claim モデル（本 ADR により置換・撤去済み）。
- [ADR 0027](0027-restore-contract.md): 復旧契約（restore contract）。
- [ADR 0037](0037-owner-checkpoint-metadata.md): owner checkpoint metadata。
- [ADR 0041](0041-thread-context-reference.md): 他スレッドの会話参照（thread 参照・検索テキストの秘密情報保護）。
- [ADR 0042](0042-event-driven-waits.md): イベント駆動待機。
- [ADR 0044](0044-lane-threads.md): lane を独立した Orchestrator thread として管理する。

## 改訂履歴

- 2026-12-12: §13 を C3〜C5 と P の完了に合わせて追記。公開の状況（P の #1745 で `/next/` 公開済み、`/` は旧 JS、C6 は実機受入と U2 の承認待ちで U2 は未決）、M1 でユーザーが承認した縮小（読み上げは eframe の `SpeechSynthesis` のみ、light 配色なし、指の端末は長押し選択の代わりに Copy ボタン。「スクリーンリーダー対応はしない」を改める）と Approve/Stop の一度押し、入力は許可リストの全欄を page の要素経由にすること、下書きの規則（既存 thread の SendChat は送信時に同値なら key を削除、新規会話の初回送信 `CreateExecution` は受理時に同値なら削除し確定拒否で本文を入力欄に戻す、新規会話の仮 ID はタブ単位）、同梱の証拠は実行時に埋め込み表から digest を計算し定数を持たないこと、W0（#1710）の Web アクセスのオン/オフの即時反映。
- 2026-12-12: §3 に、会話カードのライブ表示（GUI 所有の helper をカード内で使う。window ごとに 1 つ）を追記。所有の分担は変わらない。決定は [ADR 0034](0034-browser-engine-split.md) の 2026-12-12 改訂。
- 2026-12-11: Web UI を手書き JS から egui wasm（eframe、egui 0.38）で作り直す決定を §13 に追記（font=sys、DOM textarea 入力、PC 幅は dock・スマホ幅は 1 列、ネイティブは dock のまま、iOS は best-effort）。公開の段階（C3〜C5 は同梱のみ非公開 → P で `/next/` → 実機受入後 C6 で `/` 切替）、3 つの同梱経路（Cargo product、Nix `evorch`、Nix `evorch-core`）と完成品が保持する資産そのものを検査する同梱の証拠、CSP は `'wasm-unsafe-eval'` の追加のみ、を明記。Alternatives の「eframe wasm」の却下を、P0 実機判定（判定表 1・2・3・6 が○）により採用へ見直した。素の `cargo build` の件（U2）は未決事項に追加（C6 の前にユーザー承認）。§12 の項目 3 に §13 への参照を追記。
- 2026-12-01: §3 に renderer helper の所有の分担を追記。desktop preview は GUI が所有する helper（Linux では `process-guard` 経由で起動）で描画し、agent の `inspect_artifact` と agent 用ページはコア所有の helper のままとする。§11 に GUI 限定の依存境界（`gui` → `renderer-ipc`、Linux の `gui` → `process-guard` のみ。allowlist は空のまま、他の frontend には広げない）を追記。利用者の回答（question-9a70f08204480fd4ce2eacb03e528ddb、question-07ebf19ba9a8622fcd46817100a78f0d）による。CEF が使えないときの扱いと paste の扱いは [ADR 0034](0034-browser-engine-split.md) の 2026-12-01 改訂。移行前の実測は `docs/renderer-measurement.md` §11。
- 2026-11-29: §5 の利用者前提と出力保護を改訂。本人用クライアント（Unix socket の GUI、loopback / Tailscale 経由の Web）への出力には表示目的の伏せ字をかけず、第三者が見る空間（Discord 等）につなぐ adapter に限定すること、および ADR 0008 / 0018 / 0041 等による漏洩防止の契約を維持することを明記。
- 2026-11-28: §12 に PR 20（ADR 0024 の撤去、#866、main `4f02becf`）の完了、単一 core 前提の排他、複数 core 非サポート、旧 core からの更新手順を追記。
- 2026-11-10: §12 に PR 20 までの移行期間の既知制約（Stop の永続化遅延、一時的な二重 MCP 接続、MCP 結果と credential redaction の扱い）を追記。
- 2026-11-09: §2（ロック 2 本、AlreadyRunning の再接続扱い、connect-or-start）、§3（CEF renderer helper の分離）、§6（CLI の Provenance、切断時の扱い）、§8（restart transaction、予定再起動、CLI の再接続）、§9（ローカル限定の自動再起動、永続予算、CLI run の非復活）、§10（CLI の全面改訂）、§11（allowlist のゼロ化）、§12（opt-in 移行と 19a / 20 / 19b の順序）を反映。
