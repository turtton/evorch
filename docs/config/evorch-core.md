# evorch-core（ADR 0045 P7a）

```sh
evorch-core --config-dir ~/.config/evorch --web --foreground
curl http://127.0.0.1:7878/api/v1/health
```

`--config-dir` は設定・credentials・`evorch-events.db`・artifacts のディレクトリ。
省略時は既存のユーザー設定ディレクトリ。P7a は常に foreground で動作し、
daemon 化や GUI からの自動起動はしない。readiness は Unix/Web listener の
bind 後、stdout に JSON 一行（`status=ready`, `socket`, `core`, `web`）で通知する。
同じ canonical config directory の起動中・稼働中プロセスがあれば終了コード 2、
その他の起動エラーは 1。PID ファイルや socket の存在は生存判定に使わない。

ユーザー層 `config.toml`:

```toml
[core]
idle_grace_secs = 60

[web]
enabled = false
port = 7878
allowed_hosts = ["my-host.my-tailnet.ts.net"]
allowed_origins = []
```

Web は明示的に有効化したときだけ `127.0.0.1` に bind する。`--web` は今回の
起動だけ `enabled=true` にする。プロジェクト層から Web を有効化できない。
ローカルの loopback Host と同一 Origin は既定で許可される。

スマホからの接続例:

```sh
tailscale serve --bg http://127.0.0.1:7878
```

Serve が表示する実際のホスト名（scheme・port なし）を `allowed_hosts` に登録する。
同一オリジンの Serve には `allowed_origins` の追加は不要。別 frontend を置く場合
だけ `https://frontend.example` のような完全な Origin を追加する。独自認証はないため、
Tailscale の認証・ACL を信頼境界とし、公開リバースプロキシで露出しない。
この PR の UI は既存 adapter の assets を使う。スマホ UI の P6 は別 PR。

`core.restart.targets`（planned restart が起動してよい実行ファイル）は、Web からの設定保存では
変更できない。loopback や Tailscale Serve 経由は同じマシン上のブラウザーでも不可で、
Host・Origin・セッションは判定に使わない。変更できるのは、core が Unix socket の接続元ユーザーを
core と同じ OS ユーザーと検証したローカルの GUI の設定ファイル全文の保存だけで、
設定ファイルを直接編集してもよい。ファイルを現在の設定として読めないときも、
同じ検証済みローカル接続でだけ保存できる。保存しても再起動は実行・承認されず、
target 一覧は再起動の準備時に再取得される。

## メモリ（glibc arena 上限）

Linux/glibc の `evorch-core` は起動直後（`at_entry()` の直後。planned 再起動の exec 後も同じ入口）に
`mallopt(M_ARENA_MAX, 1)` を呼び、malloc arena を main arena の 1 個に制限する。履歴読み出しなど
複数スレッドで確保した後の解放済みページを再利用しやすくし、常駐メモリを抑えるため。
`MALLOC_ARENA_MAX` または `GLIBC_TUNABLES` の `glibc.malloc.arena_max` が指定されている場合
（空・不正値を含む）は何も呼ばず glibc に委ね、環境変数も書き換えない。設定に失敗した場合は
固定文言の警告を stderr に出して起動を続ける。GUI・CLI・非 glibc では何もしない。

## sandbox shell の CPU 上限

Linux の cgroup v2 と systemd user manager が利用できる場合、同じ core の
`isolated`・承認済み `network` の shell とその子孫に一つの CPU 時間予算を適用する。
pipe、PTY、バックグラウンド、`run_js` 経由と同じ core 内の eval replay を含む。
replay のプロジェクト枠は作業用 clone ではなく、記録元のプロジェクトと共有する。
core 自身と `unsandboxed`
（yolo 承認を含む）、GUI 端末、MCP、LSP、git、browser には適用しない。
CPU の固定割当や予約ではなく、複数の shell が同時に動いても上限は**合計**にかかる。

```toml
[sandbox]
cpu_limit = 6
```

ユーザ設定で省略すると、core が利用可能と認識した論理 CPU 数を `N` として
`max(1, N − 1)` が使われる。明示値は正の 32 ビット整数で、`N` に丸めない。
プロジェクトの `.agents/evorch/config.toml` に同じキーを書くと、そのプロジェクト内で
さらに上限を絞れる。実効値は `min(project, 全体)`。例えば全体 6、A が 2、B が 8
なら、A の shell の合計は 2、A・B・その他すべての shell の合計は 6。
ユーザ層は `config.toml` のあとに、ルートの `include` 配列が明示したファイルを配列順（glob は辞書順）で読み、後勝ち。`config.d/` は `include` に書かない限り読まれず、project 層は `.agents/evorch/config.toml` だけを読む（`config.d/` も `include` も読まない）。全体の不正値は設定エラー、
project の最終指定が不正なら警告して全体値を使う。他の `[sandbox]` 設定を
project から変えることはできない。環境変数や CLI では上書きできない。

変更を反映するには core を再起動する。非対応 OS、user manager の不在、
移動で失う既存の CPU・メモリ上限などがあるときは、理由を core ログに記録し、
従来の sandbox のまま実行する。配置が確認できないときも、コマンドを再実行せず
その起動を続ける。ただし管理コマンドの回収まで確認できなければ、その shell は
開始せず、core は終了時に回収未確認として扱う。

配置は、core と user manager が同じ PID 名前空間にいると確認できた場合に限る。
登録は照合済みの manager の D-Bus 固有名宛てに行う。接続先が失効した場合は
次の準備で改めて照合する。この照合では、別の PID 名前空間で PID 番号と
`/proc` のパスが偶然一致する同一ユーザー起因のケースは除外できない。
この残余リスクは現方式の前提として受け入れている。

将来は `PIDFDs` により対象プロセスの同一性をカーネルで保証できる。
無負荷 probe では `busctl` v262 に socket activation の fd 3 を
`LISTEN_PID` / `LISTEN_FDS` で渡すと `PIDFDs ah 1 3` が成立した。
現行の guard はこの fd 受け渡しを提供しないため、製品では使わない。

## ライフサイクルと所有権

Unix socket は検証済みの `$XDG_RUNTIME_DIR/evorch-core-<uid>/<config-identity-hash>.sock`
を優先する。`XDG_RUNTIME_DIR` 未設定時だけ `/tmp/evorch-core-<uid>/` を使う。
設定済みの場合は絶対パス・実ディレクトリ・当該 UID 所有・0700・非 symlink を
要求し、不正・存在しない・長すぎるパスでは起動を拒否する（黙って fallback しない）。
ディレクトリ 0700、socket/lock 0600、所有者・symlink を検査する。
startup lock と、プロセス終了まで保持する flock は canonical config directory 内の
`.evorch-core.start` / `.evorch-core.lock` に置く。runtime directory の設定が異なる
起動間でも同じ DB の lifetime lock を共有する。
stale socket は lifetime lock の取得後だけ回収する。lock ファイルは unlink しない。

GUI・CLI（Unix socket）と Web の実接続がすべて 0 件で、かつ実行中作業なしの
状態が `idle_grace_secs` 継続した場合だけ自動終了する（段階 18a）。Web 配信が
有効なだけでは保持しない。HTTP keep-alive と SSE も接続の存続中は保持する。
接続・切断を観測すると猶予をリセットし、最後の切断から改めて全猶予を取る。
0 秒は即時アイドル終了。プラットフォームの時計で表現できない巨大な猶予は
期限なしとして扱い、overflow させない。

完了済み interactive turn の通常の次回チャット入力待ちは「作業なし」とする。
phase が `Waiting` であるだけでは idle とせず、turn 完了記録と未処理入力・
割り込みメッセージ・compaction の有無を確認する。active turn、tool・子 run・
lane・escalation などの active wait、shell job、background/area 作業、評価、
復旧の再試行・lane admission/停止の永続化、restart/drain は引き続き保持する。
P9（段階 06）の復旧が完了するまでは、未回答の質問（blocking でないものや
停止済み requester の質問を含む）と承認権限も保持理由とし、保存済み質問の
読み取りに失敗した場合は終了しない。18a はそれらの復旧や自動回答を追加しない。
SIGTERM/SIGINT も同じ終了経路（受付停止、接続/SSE 閉鎖、
run/checkpoint と shell の drain、永続化 flush、lease・lock 解放）を使う。
（以前の終了経路にあった owner quiesce は、ADR 0024 の owner 機構とともに PR 20（#866）で撤去された。）

> **歴史的記述（PR 20 / #866 で撤去済み）。** 次の段落の ADR 0024 の owner registry
> （`owners.db`）は撤去され、core は `owners.db` を作らず、読みも書きもしない。
> 新しい chat thread の owner 行の予約も、他 GUI 所有による `PermissionDenied` もない。
> 切り替え手順は [single-core-integration.md](../dev/single-core-integration.md) の
> 「[更新・停止・切り替え手順（restart / clean stop / protocol v5）](../dev/single-core-integration.md#更新停止切り替え手順restart--clean-stop--protocol-v5)」を参照。

P7a は ADR 0024 の追加 owner。registry は GUI と同じ
`${XDG_STATE_HOME:-~/.local/state}/evorch/threads/owners.db` を使う。
新しい chat thread の未登録 owner 行だけ予約し、既存行を claim/handoff しない。
他 GUI 所有の書き込みは `PermissionDenied`。Released 行も自動取得しないため、
既存会話の編集や再起動後の所有権移譲は後続作業。

起動時に `sidebar.json` の project id/root を読み取り、現在のディレクトリも
安定した project id で公開する。projects は `ListProjects` で取得できる。
sidebar の draft・archive 状態は書き換えない。モデルのない設定ではツールを一切
登録せず、履歴・health の閲覧は可能だがモデル実行は失敗する。

## learning の durable queue

learning のジョブは durable queue（`learning_jobs`）に積まれる。admission で dedup claim、
Pending のジョブ、不変の evidence を 1 つのトランザクションで作る。状態は
Pending → Started（CAS）→ Finished / Failed / Abandoned と進み、戻らない。
core の再起動時は、同じ config の死んだ core が残した Pending のジョブだけを引き継ぐ。
GUI のジョブ、生きている別プロセスのジョブ、生死の判定できない origin のジョブは奪わない。
Started のまま残ったジョブは再実行せず、終端にして evidence を削除する。
共有 janitor は死んだ origin のジョブを清掃する。

## 出力と後続作業

Unix/Web は同じ CommandHost と Projection を使う。どちらも環境の持ち主本人だけが使う
client なので、`HostBackend` は reply、subscription snapshot、event を表示目的で
伏せ字にせず、host が作った内容のまま送る。伏せ字は第三者が見る adapter だけの責務である。
WorkbenchBackend の protect_output は JSON 応答の最終 layer と SSE data のシリアライズ時に
呼ばれる出口 hook で、既定は値をそのまま返す。
backend を通らない decode エラーも入力値を反射しない。未知 type・未知フィールド名・
不正な値はエラー文に含めず、JSON syntax エラーは固定文言と行・列だけを返す。
runtime の入力・既送信 prompt は transport が書き換えない。
SafeRestart capability はまだ提供しない。

> **後続更新（#781 / #1184 / #1194）**: `safe_restart.v1`（planned restart、clean stop、`--interrupt-on-timeout`）は後続 PR で実装・有効化された。現行の運用手順は [single-core-integration.md](../dev/single-core-integration.md#更新停止切り替え手順restart--clean-stop--protocol-v5) を参照。

`CoreStatus` は Unix と Web の実接続数を `running.clients` に集計し、接続中の
`connected_clients` と Running turn の `active_turn` を `retention_reasons` に
公開する。hello・health・GetCoreStatus は同じ集計を使用する。HTTP keep-alive と
SSE は TCP 接続単位で数え、タブや session ID の重複排除はしない。実 Web owner を
引き渡さない旧 embedding API だけは、保守的な `web_serving` 保持を継続する。
`renderer_reconnect_grace` は、CLIENT preview の制御接続が切れた後の有限の再接続
猶予（30 秒）だけを表す wire 上の保持理由で、生きた client・helper の watcher・
実行中の tool ではないため `running` には数えない。この変更ではまだ誰も出さない。
`tool_calls` / `waiting_lanes` / `shell_jobs` の公開 counter と、それらの保持理由は
まだ未集計（0 / 未掲載）。実際の idle 判定は公開 status ではなく、runtime・shell・
compaction の作業状態と接続 census、切断後も残る accepted Web command / SSE
delivery の活動で行う。これらの完了通知でも猶予をリセットする。detached work の
panic / abort で正常完了を確認できない場合は、保守的に自動終了を抑止する。

TODO(P10/P11): GUI と headless の composition は今回は変更せず、bootstrap と
重複している。両者の bootstrap 利用、GUI/CLI の自動接続・起動、旧所有権撤去、
live 設定/sidebar reload、GUI trust/allowed-directory 設定の統合は後続。
P7a は shared maintenance leases と tombstone fence、確定済み削除の reclaim を
組み立てるが、GUI sidebar の archive 判定・移行や新規 retention 削除確定はしない。
durable lane の自動復旧と安全点再起動・自動再開も後続であり、GUI を置き換えない。

## スレッド保守と idle

~~~toml
[storage.thread_retention]
tool_body_delete_after_days = 7 # 0 は Tool 本文の除去だけを無効化
~~~

Tool の長い表示用本文は、canonical thread（root と子 run 全体）に最後の活動から
7 日以上更新がないと [removed by retention] へ置換される。archive の有無は問わず、
ツール名・呼び出し ID・成否などの概要は残る。既定 7 日は既存の自動 archive とそろえた値。
1 週間以上更新のない本文の参照は少なく、必要な thread は pin や eval sample で守れる。
実行中・入力待ち・未確定 admission・未回答質問・attached/summary の open lane・
pin・eval sample は保護される（detached lane や未完了 goal だけでは保護しない）。
archive 済みの thread は上記の保護条件を満たせば 7 日を待たず、256 bytes 以上の
短い inline 本文もまとめて置換される（`0` ではこの置換も無効）。
provider 用の run_messages・run_contexts・checkpoint は変更せず、共有 blob も残るため、
完全な情報消去ではない。参照を外した後の GC と online incremental vacuum は独立して
進む。[予算・所要時間・停止中の保守](../storage-maintenance.md#tool-本文の保持期限とオンライン回収) を参照。
停止中の保守には、`auto_vacuum` の切替（`evorch maintenance vacuum`）、空きページを返す `PRAGMA incremental_vacuum`、
手動の full VACUUM の 3 つがあり、別の操作として扱う。

[storage.thread_retention] の auto_archive_after_days と archived_delete_after_days はそれぞれ既定 7 日、独立した 0 で新規処理を停止する。削除の既定 30→7 日化により、次回の起動時排他フェーズで 7〜30 日前の既存 archive が削除対象になり得る。30 の明示設定は維持される。

~~~toml
[storage.thread_retention]
archived_temp_file_delete_after_days = 1 # 0 は猶予なし（削除の無効化ではない）
~~~

archive した thread の scratch ディレクトリと添付ファイルは、archive から
`archived_temp_file_delete_after_days`（既定 1 日、24 時間単位）が過ぎてから削除する。
archive 自体（手動・自動・lane の close）は即時のままで、猶予中に復元すればファイルは残る。
同じ節の他のキーと違い、`0` は「猶予なし」で、archive 後の最初の機会に従来どおり削除する。
起点は family の archive 時刻、close だけによる archive では現在の close の時刻（ns）。
時刻のない古い archive は猶予を過ぎたものとして扱う。期限は記録せず、既存の cleanup の
巡回と core 起動時の整理がその都度比べるため、猶予後の削除は次の巡回か次の起動になる。
tombstone 後の回収と明示的な破棄は猶予を待たない。詳細は
[設定リファレンス](../../intents/evorch/operations/config-reference.md#storagethread_retentionthreadretentionconfig)。

PR1 は通常 core（単一 core でも）へ auto-archive authority を渡さず、`AuthorityUnavailable` で自動 archive・添付整理・scratch hint を保留する（この間は DB・sidebar・添付を開かず lock も取らない）。PR2 で配線される。判定は派生状態を持たず、1 tick・1 family を正本から直接読む。詳細は [ストレージ保守](../storage-maintenance.md#thread-自動-archivepr1-正本判定と保留中の実装)。

保守 backlog・将来の期限は busy() に加えない。保守だけのために idle 終了を抑止せず、停止中の別 daemon もない。次回稼働で再開する。shutdown／planned exit は retention producer を止め、実行中の有界処理の ACK と worker join の後に bridge flush／storage barrier を行う。barrier 後の retention commit は許さない。
