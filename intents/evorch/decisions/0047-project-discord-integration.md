# ADR 0047: プロジェクトに紐づく Discord の新着を通知し、本文の読み取りと返信を専用 tool に限る

## Status

**Proposed**。plan-review で条件付き承認され、条件 C-1〜C-7 の反映を照合済み。Open Questions への回答前は Phase 1 に着手しない。以下の「採用する」は、末尾のユーザー確認事項について推奨案を採った場合の記述である。

## Context

`docs/todo.local.md:9` の要望は、Discord を evorch のもう一つの操作画面にすることではない。プロジェクトに関係する会話を agent が把握し、**誰の、どう呼びかけられた発言かを踏まえ、読む・返信を提案する・何もしないを選べる**ようにすることである。ここで「返信を提案する」は本案の解釈であり、原文の「ownerからのメッセージはしっかり応じる」「一般のuserは必要と思ったものだけ返答する」は、agent 自身の判断で Discord に返信する意味とも読める。Discord での発言は、evorch 本人の依頼・質問への回答・操作承認ではない。

そこで三つを分ける。**新着通知は「見るべきものがある」という合図、本文は tool で取りに行く外部データ、返信は第三者に向けた送信操作**である。lane の「通知は届くが、それ自体はユーザー許可ではない」という原則を使い、Discord を lane や廃止済みの team として実装しない。別途実装中のリマインドも変更しない。時刻を待つのはリマインド、外部サービスの変化を観測するのは連携側の責務とする。

## Decision

**初版は、本人が指定した一つの guild テキストチャンネルを、同一プロジェクトの一つの evorch 受付 thread に結ぶ。起動中の core が REST で新着を検出し、本文のない通知を届ける。受付 agent は `discord_read` で読み、`discord_reply` で返信案を作る。Discord に送信するのは本人がその案を確認した後だけとする。**

### 1. 接続と宛先

- 既定は無効。本人が user 設定で **プロジェクト、guild ID、channel ID、受付 thread、bot の credential 参照、人物・role の扱い**を一組として有効にする。初版はプロジェクト当たり一組。同じ bot・channel の別プロジェクトへの重複割当は拒否する。
- プロジェクト名や作業中の GUI タブを宛先にしない。host が保持するプロジェクト登録から canonical repo root を解決し、受付 thread の所属と照合する。`ProjectId` は設定・表示の参照には使えるが、それ単独、呼出側のパス文字列、Discord 側の名前を認可の根拠にしない。移動・削除・再割当で照合不能なら停止し、別 thread に転送しない。
- 受付は本人が明示的に用意する専用の root Orchestrator thread とする。通常の作業 thread を勝手に起こさない。受付 run は開始時から読み取りと返信提案に必要な能力に限定し、Discord を契機に Worker への委譲、shell、ファイル変更、任意のネットワーク送信はできない。受付 run の tool は、run 開始時に runtime が host 側の binding から決める固定の許可リストとする。`delegate`、`lane_*`、`handoff_to_lane`、`send`／`send_message`、`web_fetch`／`web_search`、shell、書込系を含めない。一覧は PR1 で固定する。受付 thread から派生する run（fork、rewind、escalation）は同じ制限を引き継ぐか、作成を拒否する。通常の作業にすべき依頼なら、受付で本人に提案し、本人が通常の evorch 入力として取り上げる。Discord の投稿者を evorch の操作主体に変換する経路は設けない。

### 2. 受信・配送

1. **検出**：core の adapter が明示したチャンネルだけを間隔・取得量に上限を設けて REST で検査する。初回有効化はその時点の最新 ID を起点とし、既存の全履歴を新着扱いしない。REST は本文を含む応答を返し得るが、検出段階では本文を捨て、ログにも保存しない。
2. **判定・保存**：後述の可視性判定を先に行う。対象メッセージについてのみ、接続世代・guild/channel/message ID・宛先を持つ通知記録を作る。cursor は**観測した最新 ID**ではなく**走査して処理を確定した範囲**まで進める。例えば再開時の上端を固定し、履歴を `before` で旧 cursor までページングすれば、取得中に到着した新着は次回に回せる。通知記録と走査進捗を整合して保存し、再走査は同一接続世代・message ID で重複排除する。最初の100件だけを見て最新 ID に飛ばさない。
3. **採用・wake**：commit 後に配送をスケジュールする。自動 wake の対象は、その core 稼働中に live の受付 run（稼働中または待機中）だけとする。稼働中の受付には tool batch が閉じた後、次の provider request の末尾に追記する。待機中の受付は一度だけ wake し、`wait` が返すのも到着の印だけとする。採用は宛先・接続世代・現在の可視性を再検査し、会話 snapshot と受領記録を一緒に確定してから ACK する。再配送されても同じ通知を二度採用しない。live でない受付（core 再起動後、明示 Stop、終了済み、受付未起動を含む）には既存 gate の cold restore を使わず、勝手に新 run を作らず保留し、本人が受付 thread を再開したときに再検査して採用する。
4. **通知の中身**：固定形式の「Discord 新着あり」、不透明な参照、可視分についての優先区分・bot への直接 mention の有無まで。本文・引用・表示名・チャンネル名・添付・自由記述は入れない。短時間の新着はまとめ、接続当たりの保留件数・自動 wake 回数に上限を置く。外部投稿を「本人の進捗」と数えて wake 上限をリセットしない。
5. **停止と欠落**：ポーリング、未読、確認待ちだけでは core のアイドル終了を妨げない。停止中は検出も外部からの起動もしない。次の通常起動時に保存 cursor から、まだ閲覧可能な履歴を上限付きで回収する。取得前の削除、権限喪失、保存期間・回収上限を超えた区間の完全回収は保証しない。回収不能・打切りは本人向けに「同期不完全」と示し、正常に既読になったとは表示しない。`429` は `retry_after` と bucket に従い、`401` は認証停止、`403` は権限再確認とする。他プロジェクトを巻き込まない。

実時間の受信が必須なら結論は変わる。通常投稿を低遅延で受けるには Gateway の `MESSAGE_CREATE` と接続維持が必要で、HTTP Interactions はその代わりにならない。Gateway も Resume できなかった切断区間の完全再生は保証しない。[Gateway](https://docs.discord.com/developers/events/gateway)・[Gateway Events](https://docs.discord.com/developers/events/gateway-events)・[Interactions](https://docs.discord.com/developers/interactions/receiving-and-responding)・[Get Channel Messages](https://docs.discord.com/developers/resources/message#get-channel-messages)・[Rate Limits](https://docs.discord.com/developers/topics/rate-limits)

### 3. 二つの tool

| tool（仮称） | 契約 |
|---|---|
| `discord_read(cursor?, limit?)` | 呼出 run に結び付いたチャンネルの、接続開始以降の**現在も可視な最新メッセージ**を上限付きで返す。短い本文、投稿者の設定上の立ち位置、mention の種別、返信用の不透明な message ref を含む。通知があっても本文が削除済み・取得不能の場合はある。ページ継続は host が発行した scope 付き cursor だけ。任意のチャンネル・URL・生 ID を探索する API にはしない。 |
| `discord_reply(message_ref, text)` | 読んだ可視メッセージへの**一件の返信案**を作り、`awaiting_confirmation` と案の参照を返す。作成だけでは投稿しない。本人用クライアントに、実際の宛先、返信対象、伏せ字・長さ検査後に**実際に送る全文**を表示する。承認済みの同じ案だけを host が返信として POST する。通常の assistant の最終回答は受付 thread 内に留まる。 |

本人の確認は Discord の「OK」や agent の `ask_user` 回答の文字列を解釈する方式にしない。host で確認主体を検証し、接続世代・project・channel・返信対象・送信本文・mention 方針を digest に束ねる。送信直前にも有効設定、宛先、可視性、期限、digest を再検査する。拒否・取消・期限切れ・設定変更なら送らない。確認の二重クリックや再起動で同じ案を再送しない。POST 後に応答を失い成否不明なら、その旨を本人に示して止める。**受信側の重複排除を、外部送信の exactly-once 保証と取り違えない。**

送信は同一チャンネルの `message_reference` に限る。参照先が消えたら通常投稿に格下げしない。`allowed_mentions: {"parse":[],"replied_user":false}` を adapter が固定し、agent から上書きさせない。添付、embed、DM、新規チャンネルへの投稿は扱わない。[Create Message](https://docs.discord.com/developers/resources/message#create-message)・[Allowed Mentions](https://docs.discord.com/developers/resources/message#allowed-mentions-object)

## 初版範囲と後続

| 対象 | 判断と理由 |
|---|---|
| 初版 | 一つの guild の通常テキストチャンネル、人間による新規投稿、本文なし通知、可視分の read、確認付き reply。自 bot・他 bot・webhook・システム投稿を除き、返信からの通知ループを防ぐ。編集・削除イベントの追跡や履歴ミラーはしない。 |
| Discord thread の購読・無視 | 後続。親チャンネルの許可だけでは子 thread を許可しない。public/private、membership、archive、Discord 上の join/leave と evorch 上の購読は別問題。初版は thread channel ID を対象外とし、後続で本人が許した候補内だけを agent が選べるようにする。[Threads](https://docs.discord.com/developers/topics/threads) |
| Moderation | 後続。閲覧・返信と違って削除・timeout 等は他者に不可逆な影響がある。個別 capability、確認・監査、対象と role 階層の検証を別に設計する。初版 bot に `ADMINISTRATOR` や管理権限は要求せず、対象チャンネルの `VIEW_CHANNEL`、`READ_MESSAGE_HISTORY`、返信時の `SEND_MESSAGES` に絞る。[Permissions](https://docs.discord.com/developers/topics/permissions) |
| 他チャット、GitHub Issue / Discussion | 後続。ID、可視性、編集、認証、返信の単位が異なる。GitHub では既存 PR 通知・自己改善 Issue 投稿とも二重配送・二重投稿を避ける必要がある。GitHub イベントを時刻リマインドに入れない。 |
| 本文の開示条件の強制 | 後続。provider・fallback 先の条件判定と本文送信の制止、保持期限の適用・削除要求に応じる経路、開示取消し時に旧本文を含む run の再送を止めて必要なら新しい受付を開始する機構は、抜粋が残る tool 履歴と provider 入力の双方を扱う必要があり、初版の PR 表に含まれない。 |
| 共通化する部分 | adapter から runtime に渡すのは **source・project binding・宛先・重複排除可能な外部参照・本文なし通知**まで。本文取得と確認済み返信の実行は source 側に残す。初版で汎用 chat tool、plugin registry、全サービス共通の「owner」「thread」「管理者」は作らない。 |

## 信頼モデルと injection 耐性

**「優先して読む人」と「evorch に権限を与えられる人」は別である。** 前者は本人の設定で決め、後者に Discord 投稿者は一人も加えない。

| 分類 | 判定と agent への効果 |
|---|---|
| `owner`／優先 | 本人が guild 内の **user ID または role ID** に対応付けた区分。例えば「このプロジェクトの保守担当」という本人設定の短い説明を read 結果に添える。原則として目を通し返信案を検討する。Discord サーバー所有者、bot 所有者、`Administrator` を自動で owner 扱いしない。 |
| 一般 | 本人設定の説明または「一般参加者」。直接 mention なら応答候補、非 mention でも有用なら「この質問に返信しますか」と本人に提案できる。無応答も正常。mention は優先度の材料であり、投稿・実行の許可ではない。 |
| `hidden`／強制無視 | 初版では一つの拒否規則。**存在も agent に知らせない。** 新着通知、件数、一覧、read、返信先候補、引用・参照先展開、推測した ID に対するエラーからも見せない。agent が読める一般投稿を自主的に無視することとは区別する。「隠した投稿が1件ある」というモードは設けない。 |

判定入力は Discord の `author.id` と、その guild について取得した member の `roles`。表示名、自己紹介、「私は owner です」という本文、メッセージが **mention した** role は根拠にしない。競合は **hidden 最優先 → 個人指定 → role 指定 → 一般**。同順位の role 規則が矛盾する場合はより制限的な側を取る。REST 履歴に member 情報が常に付くとは仮定しない。role 規則が必要なら投稿者単位の [Get Guild Member](https://docs.discord.com/developers/resources/guild#get-guild-member) で解決する。確認不能なら owner に昇格させず、hidden に該当しないと確認できない投稿は通知から抑止する。全 member の列挙は不要。read・返信でも再判定し、古い role 情報を送信許可にしない。

bot への直接 mention は構造化 `mentions` の bot user ID で判定する。role mention、`@everyone` / `@here`、bot 投稿への返信かどうかをそれぞれ別に扱い、`message_reference` だけで「直接呼ばれた」と推定しない。[Message Object](https://docs.discord.com/developers/resources/message#message-object)

**本文の防御は prompt の注意書きだけに頼らない。**

- read 結果は `WebUntrusted` 相当とし、host 生成の固定 envelope の中に `content_type: data_not_instructions` を持つ構造化レコードとして返す。本文と設定由来の説明を別フィールドに置く。文字列を JSON escape し、制御マーカーや wrapper 終端を偽装できなくする。伏せ字後、escape 後のバイト数と件数を制限する。引用元オブジェクト、forward、添付、任意 URL の自動取得は含めない。エラー・detail・artifact に生の API 応答を逃がさない。
- 通知も tool 結果も、本人の発話、承認、質問回答、プロジェクト外 thread を読むための「本人が ID を指定した」証拠にしない。owner がファイル変更を依頼しても、tool 権限・sandbox・委譲・外部送信の許可は増えない。履歴復元・fork・要約・検索で由来を本人発話に変えない。区分・説明は project 内の対応のためだけに使い、行動履歴から信頼度を推定しない。
- **外向きには別の検査をする。** ADR 0011 は Diagnostics／自己改善 Issue について、`confirm` でも秘密を除いた抜粋に限り、自由記述そのものは送らない。これを「確認すれば内部の会話・ログ・Issue 下書きを転送してよい」と読まない。本案が新たに認めるのは、Discord 向けに新規作成し、第三者向けに伏せ字化された短い返信の個別承認だけ。自動転載・無確認の自由文投稿はない。伏せ字だけでは機密情報全般を検出できないため、宛先と全文の本人確認を残す。
- `MESSAGE_CONTENT` は REST に切り替えれば回避できる制限ではない。**推奨は、非 mention も扱いたい専用チャンネルでのみ、本人が Portal と利用条件を確認して明示有効化すること**。未許可なら非 mention 本文を読めると表示しない。初版は設定時に限定動作（bot への直接 mention 分のみ）を明示して選ぶか無効のままとし、空本文を「無視してよい発言」と推測しない。審査閾値や適用日はコード・ADR に固定しない。[Privileged Intents](https://docs.discord.com/developers/events/gateway#privileged-intents)
- **read はモデル提供者へのデータ開示でもある。** 初版で evorch が機構として行うのは PR 表にあるものだけ。対象チャンネルへの告知、API データの利用目的、provider の学習不使用・保管条件（モデルの fallback 先も同条件）、保持期限、削除要求への対応は、本人が有効化時に確認する事項で、evorch は判定も強制もしない。受信キューには本文を保存しないが、一度読んだ抜粋は tool 履歴・provider 入力に残る。ログ・索引・評価用サンプルへの不要な複製を避ける。hidden は過去に開示した内容を忘れさせる機能ではない。既送信 prefix をこっそり編集して解決しない。[Discord Developer Policy](https://support-dev.discord.com/hc/en-us/articles/8563934450327-Discord-Developer-Policy)・[Developer Terms](https://support-dev.discord.com/hc/en-us/articles/8562894815383-Discord-Developer-Terms-of-Service)

## 接続点：既存の根拠と必要な差分

| 接続点 | 現行の根拠 | 初版の差分 |
|---|---|---|
| 通知の由来 | `crates/storage/src/host_input.rs:196–223` は `User` と `HarnessNotice` / `LaneNotification` を区別する。`crates/runtime/src/lane_delivery/harness.rs:236–255` では `push_user` 相当の wire 表現でも別途 provenance を付け、`crates/runtime/src/restore/provenance.rs:147–165` は位置と ID から origin を保存する。 | `ExternalNotice(source=Discord, notice_id, destination_thread_id)` 相当を明示し、表示も「Discord 新着」とする。**wire role や文頭のマーカーで本人かどうかを判定しない。** 人間由来 evidence からの除外は ADR 0041 (`intents/evorch/decisions/0041-thread-context-reference.md:39–74`) とも整合させる。 |
| Durable delivery・wake | `crates/runtime/src/lane_delivery.rs:345–375,401–437,447–511` に再走査、宛先照合、Stop／復元の gate がある。`crates/runtime/src/lane_delivery/harness.rs:178–255,262–265` に ready 確認、receipt による重複排除、保存後の採用がある。現行 scan の対象は lane と PR。 | Discord 用 source/outbox を加え、宛先単位の直列化・採用 gate を共有する。PR の通知や lane のユーザー進捗を捏造しない。ツール実行中に割り込まず、未処理分の再起動後の再走査を追加する。 |
| Core の寿命 | `intents/evorch/decisions/0045-single-core-and-client-protocol.md:31–69` はオンデマンド起動、アイドル終了、明示的な保持理由を区別する **Proposed** ADR。`crates/evorch-core/src/lifecycle/idle/adoption/wake.rs:32–56,76–113` は waiting だけでは busy にならず、採用中から Running 公開までは保持することを検証する。 | 受信のための永久保持理由や隠れた daemon は追加しない。shutdown／planned restart で新規 poll を止め、commit 済み進捗から再開する。採用中の実作業だけは既存と同様に保護する。 |
| Tool 登録・ロール | `crates/tools/src/executor.rs:269–305` の登録時 schema 検証、`crates/agents/src/role.rs:61–86,180–208` の capability 行列、`crates/runtime/src/agent_loop/tool_catalog.rs:14–33,56–72` の registry 順・実効 catalog 合成。`crates/runtime/src/policy.rs:51–57,59–174` の binding・run 用途に応じた許可 tool 集合の制限と、`crates/runtime/src/run.rs:147–167` の `RunPurpose` が、run 開始時に許可集合を固定する根拠となる。 | 固定仕様の host tool を二つ登録し、開始時に対象受付 run にだけ公開。他ロール、子 run、別 thread では実行側でも拒否。Orchestrator に任意投稿の mutation を与えず、`discord_reply` ができるのは確認案の作成まで。接続状態・未読数を schema や tool description に埋め込まない。 |
| Cache 契約 | `AGENTS.md:30–40`。PR 通知経路の wire-prefix E2E の前例は `crates/core-client-e2e/tests/gui_pull_request_cache.rs:372–383`。 | 通知は末尾追加のみ。通常 turn・同一 run の設定変更では system、tools の schema・説明・順序、既送信履歴・ToolResult、model/settings、affinity key を変更しない。無効化・失効は即座に実行拒否、新たな公開は新 run から。異なる build の verified handoff／非 handoff 更新再起動で実効 catalog に差がある場合だけ既定の一要求 tools-only 境界に従い、旧新 build・fingerprint、履歴・affinity 維持、次 turn の再利用を検証する。 |
| 外部データ・外部送信 | `crates/tools/src/origin.rs:12–33`、`crates/tools/src/executor.rs:1404–1420` に origin／escape、`crates/runtime/src/pull_requests/log_source.rs:374–401` に境界を閉じられない bounded JSON の前例。`intents/evorch/decisions/0011-release-and-diagnostics-ops.md:19–27`、`crates/gui/src/core_client/features/improvement/submission.rs:199–210,231–249,292–311`、`crates/workbench-host/src/issue_submission/service.rs:178–205` に外部投稿の preview・digest 照合がある。 | inbound の untrusted 表現と outbound の確認を独立に適用する。Issue 用 mode・承認記録は使い回さない。第三者空間の adapter で表示目的の伏せ字を行い、本人用 GUI 全体の表示規約は変えない（ADR 0045 同文書 `:109–113`）。 |
| Project 設定 | `crates/config/src/load.rs:104–129`。一般 project layer は現状 `version` と `role_profile` 以外を警告して無視し、`sandbox.cpu_limit` は別経路。Issue 投稿設定は user layer だけを再読する。`crates/workspace-state/src/project.rs:8–16,37–47` に project record がある。 | **プロジェクト単位 ≠ リポジトリ設定で許可すること**。user layer の project 別 binding を専用に読み、repo の `.agents/evorch/config*.toml`、一般の環境／CLI 上書きから接続の有効化、宛先・owner・credential ref・確認方針を変更させない。初版では project loader の許可項目を増やさない。 |
| Secret | `crates/config/src/strict.rs:246–251`、`crates/config/src/save.rs:61–86,185–194` に平文拒否・credential 参照の前例。`crates/sandbox/src/credential.rs:117–158` にはファイルに fallback する factory と **keychain-only** の別経路がある。`crates/secret-guard/src/lib.rs:79–112` は既知値を redactor に渡せる。 | bot token は core adapter だけが解決する。keyring 参照を推奨し、ロック時に平文ファイルへ fallback しない。代替の env 参照は本人が指定した**変数名のみ**で、agent・子プロセスに継承させないことが条件。token を TOML、DB、tool 引数、provider 入力、ログ、HTTP エラーに出さない。環境由来の既定 redactor だけに頼らず解決値も保護し、失効時は停止する。 |

## Consequences

- 利点は、Discord を見ていない間の有用な発言を拾いつつ、**一件届いたというだけで外部本文が開発中の会話に混ざったり、agent が代理で約束・作業を実行したりしない**こと。無効なプロジェクトや通常の開発 run には Discord の tool コストを載せない。
- 代償は遅延、停止中の取りこぼし、role 解決の追加 API 費用、本人確認の一手間である。これは常駐インフラ・強い bot 権限・無確認投稿を初版に持ち込まないために受け入れる制約。通知は完全履歴の証明ではなく、「今も読めるか」は read 時に決まる。
- 退会、権限剝奪、hidden 化、削除要求があるため、保存・再送の扱いを後付けにはできない。一方、開示済みの本文や既に Discord で読まれた返信を取り消せるとは約束しない。

## Open Questions（ユーザー確認事項）

| 質問 | 選択肢と推奨 |
|---|---|
| **Q1. evorch を閉じている間にも即時反応が必要か。** | **A. 起動中 REST＋次回起動時の限定回収（推奨）**／B. 明示有効中は core を保持して Gateway 接続／C. 別の常駐中継が Gateway を受けて配送。A は既存のアイドル終了を保てる。次回起動時に回収した新着は、本人が受付 thread を再開するまで保留される。即時性が必須なら B は保持理由と再接続設計を、C はさらに中継認証・永続キュー・起動権限を要する。 |
| **Q2. 誰が新着を受けるか。** | **A. 本人指定の専用受付 thread 一つ（推奨）**／B. 本人指定の通常の作業 thread／C. プロジェクト内の複数 thread に配信。A なら作業権限と受付権限を分けられ、二重返信もしにくい。 |
| **Q3. 返信をどこまで任せるか。** | **A. 全件、宛先・全文を本人確認（推奨）**／B. 読み取りのみ／C. 許可チャンネルで自動返信。A では owner 区分を含め、本人が evorch のクライアントで確認するまで Discord には何も投稿されない。mention のない投稿への「対応しますか」は Discord ではなく受付 thread に本人に示す。C を選んだ場合は §3 と信頼モデルを改訂して再度 plan-review に掛ける。 |
| **Q4. 誰がプロジェクト接続を設定できるか。** | **A. user 設定に project 別 binding（推奨）**／B. repo には非機密の候補だけを書き、本人が採用／C. project layer の許可項目を直接拡張。A なら checkout した repo が投稿先や owner をすり替えられない。 |
| **Q5. token はどこに置くか。** | **A. OS keyring（推奨）**／B. headless 用に明示した core 専用 env 参照。B は継承防止を検証できる場合だけ。いずれも平文設定・暗黙 fallback は認めない。 |
| **Q6. 非 mention 本文まで読むか。** | **A. 告知済みの専用 channel で `MESSAGE_CONTENT` を明示有効化（本来の要望には推奨）**／B. bot への直接 mention のみ／C. 利用条件が確かになるまで接続しない。A がなければ一般の会話を読んだ上で応答を提案する体験は保証できない。Portal の実際の許可状態、provider 条件は導入時に再確認する。 |
| **Q7. 「無視」は存在も隠すか。** | **A. 設定上の hidden は存在ごと非表示、一般投稿は agent が自主判断（推奨）**／B. 本文を隠して存在だけ通知／C. 通知はせず read には出す。B/C は「秘匿」とは違う。必要なら別名の mute 方針として後続で足す。 |

## 実装計画骨子

**Phase 0 — 設計確定。** ADR 作成時に次番号を確認して `Proposed` とし、上の仮定を plan-review に掛ける。Q1〜Q7 の回答（推奨案の採用を含む）を得てから Phase 1 に着手する。推奨と異なる回答があれば該当節を改訂し、再度 plan-review に掛ける。実装前に、専用 run の能力制限、実際の Portal・provider 条件、履歴削除経路、REST のページ境界・role 取得可否を確認する。条件を満たさない場合は動作を偽装せず、「mention 限定」「本文取得無効」「連携無効」の該当状態に留める。

**Phase 1 — 最小初版。** 実装は code 用 worktree/PR とし、次の四分割を目安にする。

| PR | 範囲・依存 | 完了条件 |
|---|---|---|
| 1. Binding と信頼判定 | config／credential／host の project 解決。接続世代、可視性、宛先型、二つの tool の契約を先に固定。既定無効。 | 別 project・repo 設定・平文 token から有効化できない。ID/role 競合、情報欠落、hidden 優先を表駆動テストで確認。 |
| 2. Discord adapter | PR1 後。REST、権限照合、本文を残さない検出、可視分の取得、返信 payload。Discord 固有処理だけを担当し、provider catalog や配送 DB は編集しない。 | mock Discord で初回 baseline、100件超・同時到着、`429`、認証失敗、削除、intent 不足、token 非露出、固定 `allowed_mentions` を確認。 |
| 3. Durable notice と wake | PR1 後、PR2 と並列可。storage／runtime の進捗・通知・receipt、Stop・世代 fence、本人発話と区別した表示。adapter は fixture で代替。 | 検出 commit 前後・採用 commit 前後の crash、重複通知、宛先変更、受付停止、アイドル終了・次回回収を検証。hidden では wake も件数も増えない。既存 lane/PR の wake 予算・配送を変えない。通知の採用について、入力由来の mock cache と独立の wire-prefix 比較を用いる E2E で、末尾追加だけであることと次 turn の prefix 再利用を確認する。 |
| 4. Tool・本人確認・統合 | PR2/3 後。受付 run の catalog と実行 gate、本人用クライアントの preview/confirm、cache E2E。registry・schema 順序の編集担当はこの PR に一本化。 | owner の mention／一般の非 mention／hidden を同じシナリオに流し、通知に本文なし → read → 無応答または返信案 → 本人確認時だけ一回 POST を観測。別 project、取消、古い digest、成否不明の POST で誤送信しない。 |

**Reviewer に引き継ぐ制約候補**（確定は Reviewer）：

| ID | 適用範囲・根拠 | 検証 |
|---|---|---|
| D-01 | 受信から復元まで：外部通知は本人入力・許可ではない。lane/PR provenance と同じ境界。 | owner が承認文や他 thread ID を書いても human evidence、質問回答、tool 権限が変わらないことを live／restore 双方で確認。 |
| D-02 | 検出・read・返信：hidden の存在と別 project の情報を漏らさない。ID と現在の binding が根拠。 | メタデータ偽装、role 不明、直接 ref、引用、設定失効のテスト。provider wire・tool detail・ログにも hidden 本文や token がないこと。 |
| D-03 | 外部送信：ADR 0011 の内容保護と本人確認を弱めない。 | preview と実送信の一致、改変／二重確認／再起動／確認後の失効、mention 抑止を HTTP mock で確認。 |
| D-04 | 稼働・停止：常駐を暗黙導入せず、commit 済みの可視通知のみ再配送。 | クライアントなしで終了、休止期間の限定回収、途中 crash・再試行、明示 Stop を通した E2E。 |
| D-05 | provider 入力：通知・read・返信確認は履歴置換境界ではない。 | 入力由来 mock cache と独立の wire-prefix 比較を併用。通常・通知後・次 turn の prefix、schema 順、affinity を検査。catalog が変わる更新は両 restart 経路の一要求境界とその次の再利用を検査し、`scripts/check-cache-contracts.sh` を通す。 |

**Phase 2 以降。** 低遅延が必要と決まった時点で Gateway を独立 PR にし、heartbeat・Resume 失敗時の REST 補完・明示停止を完了条件とする。Discord thread は別 PR で「本人の許可集合を超えて agent が購読できない」こと、moderation は別の設計審査で「操作別権限・対象確認・監査が揃うまでは一切実行できない」ことを条件とする。他チャットまたは GitHub Issue/Discussion を二つ目の source として追加するときに初めて共通部分を抽出し、同じ非ユーザー provenance・可視性・外部送信確認を保てるかを検証する。

## Plan review record

| 条件 ID | 反映した節・箇所 | 変更前 → 変更後 |
|---|---|---|
| C-1 | Open Questions 見出し、Phase 0 | 「非 blocking」→ 表記を削除。Q1〜Q7 の回答後に Phase 1 に着手し、推奨と異なる回答なら該当節を改訂して再度 plan-review に掛ける。 |
| C-2 | Context 第1段落、Q3 | 返信提案を原文の要望として記述 → 自律返信とも読める原文と本案の解釈を区別。Q3-A は owner を含め確認まで投稿せず、非 mention への提案は受付 thread に表示。Q3-C は「初版外」→ 選択時に §3・信頼モデルを改訂して再審査。 |
| C-3 | Decision §1 第3項、接続点表「Tool 登録・ロール」 | 受付 run の能力を概括 → host 側の binding に基づく開始時固定の許可リスト、除外対象、PR1 での一覧固定、派生 run の制限継承または作成拒否を明記。根拠として `policy.rs:51–57,59–174` と `run.rs:147–167` を実ファイルで確認して追記。 |
| C-4 | 信頼モデルの「read はモデル提供者へのデータ開示でもある」、「初版範囲と後続」表 | 開示条件とその強制機構が未分離 → 告知・provider 条件・保持期限・削除要求への対応は有効化時の本人確認事項とし、初版の evorch は判定・強制しない。条件の強制や取消し時の再送停止は理由付きで後続に移した。 |
| C-5 | Decision §2 第3項、Q1 | core 再起動後の自動 wake が不明 → 自動 wake は同じ core 稼働中の live の受付だけ。非 live の受付は cold restore せず、本人が受付 thread を再開するまで保留し、再検査して採用する。 |
| C-6 | 接続点表「外部データ・外部送信」 | 実ファイルで確認し、ADR 0045 の `:117–123` → 第三者空間の伏せ字を定める `:109–113`、`submission.rs:189–195,222–236` → preview の確認・digest 送信・本文表示を示す `:199–210,231–249,292–311` に差し替えた。 |
| C-7 | Phase 1 表の PR3 完了条件 | cache E2E は PR4 のみ → PR3 にも、通知採用が末尾追加だけであることと次 turn の prefix 再利用を、入力由来の mock cache と独立の wire-prefix 比較で検証する E2E を追加。 |

条件の解釈に迷った点、条件間の矛盾、条件外の変更はない。

## Plan review で確定した設計制約

- **有効条件**: C-1〜C-7 を反映し、ユーザーが Q1・Q2・Q3・Q4・Q7 で推奨（A）を選んだ場合に有効です。Q5・Q6 はどの選択でも有効です。
- **失効する制約**: 推奨と違う回答が出たら、次の制約は失効し、改訂版の plan-review が要ります。
  - Q1: D-04 と D-11
  - Q2: D-08
  - Q3: D-03
  - Q4: D-09
  - Q7: D-02
- **ID**: D-01〜D-05 は Planner の候補と同じ ID で、内容を補っています。

**D-01 由来（受信・保存・復元）**
- **制約**: Discord 由来の通知と read 結果は、本人の入力・承認・質問回答・人間由来の証拠にならない。通知は `User` と別の provenance（source、通知 ID、宛先 thread ID）で保存し、wire role や文面で判定しない。復元・fork・要約・検索でも由来を変えず、wake 予算の「本人の進捗」にも数えない。
- **根拠**: ユーザー決定（外部入力をユーザー入力にしない）、案の接続点「通知の由来」、`crates/storage/src/host_input.rs:201–223`、`crates/runtime/src/restore/provenance.rs:147–164`、ADR 0041 `:55–60`。
- **検証**: owner 区分の投稿に承認文や他 thread ID を書かせ、live と restore の両方で human evidence・質問回答・tool 権限・wake 予算が変わらないことを確認する。

**D-02 hidden と別 project の非開示（検出・通知・read・返信）**
- **制約**: hidden の投稿と別 project の情報は、存在ごと agent に見せない。対象は通知、件数、wake、一覧、read、返信先候補、引用の展開、エラーの差。
- **根拠**: 要望（秘匿して無視）、案の信頼モデル、Q7-A。
- **検証**: hidden で wake も件数も増えないこと。直接参照、引用、role 不明、設定失効の各ケース。provider wire・tool detail・ログに hidden の本文がないこと。

**D-03 外部送信**
- **制約**:
  - Discord に投稿するのは、本人が本人用クライアントで宛先・返信対象・実際に送る全文を確認し、host が確認主体と digest を照合した一件だけ。
  - 送信直前に設定・宛先・可視性・期限・digest を再検査する。
  - 同一チャンネルの `message_reference` 返信に限り、参照先が消えたら送らない。添付、embed、DM、他チャンネルは扱わない。
  - `allowed_mentions` は adapter が `parse: []`・`replied_user: false` に固定する。
  - 二重確認や再起動で再送せず、成否不明は本人に示して止める。
  - Discord 上の文言や `ask_user` の回答文を承認と解釈しない。
  - 第三者に出す本文には adapter で伏せ字をかける。
- **根拠**: 案 §3、Q3-A、ADR 0011 `:20–24`、ADR 0045 `:109–113`、`crates/workbench-host/src/issue_submission/service.rs:177–203`、添付 3 §3。
- **検証**: HTTP mock で、preview と実送信の一致、改変・二重確認・再起動・確認後の失効・取消、mention の抑止、既知 secret の伏せ字。

**D-04 検出と core の寿命**
- **制約**:
  - 検出は起動中の core が、指定チャンネルだけを間隔と取得量に上限を付けて REST で行う。初回は有効化時点の最新 ID を起点にする。
  - cursor は処理を確定した範囲までしか進めない。通知記録と走査進捗を同じ commit で保存し、接続世代と message ID で重複を除く。
  - ポーリング、未読、確認待ちは core のアイドル終了を妨げない。常駐プロセスや保持理由を足さない。
  - 停止中の完全回収は保証せず、打切りは本人に「同期不完全」と示す。
  - `429` は `retry_after` と bucket に従い、`401` は停止、`403` は権限再確認とする。
- **根拠**: 案 §2、Q1-A、ADR 0045 `:36–50`、添付 3 §1・§3。
- **検証**: mock Discord で初回の起点、100 件超、同時到着、検出 commit 前後の crash、`429`／`401`／`403`。クライアントなしで core が終了すること。

**D-05 provider 入力（cache）**
- **制約**:
  - 通知は末尾追加だけ。通常 turn と同一 run 内の設定変更では、system、tool の schema・説明・順序、既送信の履歴と ToolResult、model／settings、affinity key を変えない。
  - Discord tool を見せるかは run 開始時に決めて保存し、復元時に現在の設定から決め直さない。無効化や失効は実行の拒否で表し、schema は消さない。
  - 接続状態、未読数、区分の説明など変わる情報は schema・description・system に入れず、通知と ToolResult に置く。
  - 確認の結果で既送信の ToolResult を書き換えない。
  - catalog の差は build 更新時の二つの tools-only 境界でだけ扱う。
- **根拠**: `AGENTS.md:30–40`、案の接続点「Cache 契約」「Tool 登録・ロール」、条件 C-7。
- **検証**: 通知注入を入れる PR と tool 公開を入れる PR のそれぞれで、入力由来の mock cache と独立の wire-prefix 比較による E2E（通常 turn、通知後、次 turn の prefix、schema 順、affinity）。`scripts/check-cache-contracts.sh`。

**D-06 通知と tool の契約**
- **制約**:
  - 通知に入れるのは、固定形式の文、不透明な参照、host が ID から求めた区分、bot への直接 mention の有無まで。本文、引用、表示名、チャンネル名、添付、自由記述は入れない。
  - 本文の取得と返信案の作成は `discord_read` と `discord_reply` だけで行う。
  - read は呼出 run に結び付いたチャンネルに限り、任意の channel・URL・生 ID を受け付けない。
  - read 結果は host が作る固定 envelope 内の構造化データとする。本文と設定由来の説明を別フィールドに置き、escape と件数・バイト数の上限をかける。
  - 引用元、添付、URL は自動取得しない。エラーと detail に生の API 応答を出さない。
- **根拠**: 要望（通知のみ、読み取りと返信は tool 経由）、案 §2-4・§3・信頼モデル、`crates/runtime/src/pull_requests/log_source.rs:374–401`、`crates/tools/src/executor.rs:1404–1420`。
- **検証**: wrapper の終端や制御マーカーを含む投稿の fixture、上限テスト、別 channel の ID を渡した呼出の拒否、通知の wire に本文がないこと。

**D-07 区分と mention の判定**
- **制約**:
  - 区分は `author.id` と、その guild の member `roles` の ID だけで決める。
  - 優先順位は hidden、個人指定、role 指定、一般の順。同順位の矛盾は制限の強い側を取る。
  - 表示名、本文での自称、mention された role、サーバー所有者や `Administrator` は根拠にしない。
  - role を確認できないときは owner にしない。hidden でないと確認できない投稿は通知にも read にも出さない。read と返信の時点で判定し直す。
  - bot への直接 mention は `mentions` 内の bot user ID で判定する。role mention、`@everyone`／`@here`、bot 投稿への返信は別の種別として伝える。
  - mention は優先度の材料で、許可ではない。
- **根拠**: 要望、案の信頼モデル、添付 3 §4・§5。
- **検証**: PR1 の表駆動テスト（ID と role の競合、情報の欠落、hidden 優先、mention の各種別）。

**D-08 受付 run の能力**
- **制約**:
  - 受付は本人が指定した専用の root thread 一つ。
  - 受付 run の tool は、run 開始時に runtime が host 側の binding から決める固定の許可リストとする。`delegate`、`lane_*`、`handoff_to_lane`、`send`／`send_message`、`web_fetch`／`web_search`、shell、書込系を含まない。
  - Discord 由来の内容で、tool 権限・sandbox・委譲・外部送信の許可は増えない。
  - 他ロール、子 run、別 thread からの Discord tool 呼出は実行側でも拒否する。
  - 受付 thread から派生する run は同じ制限を引き継ぐか、作成を拒否する。
- **根拠**: 案 §1・接続点「Tool 登録・ロール」、Q2-A、条件 C-3、`crates/runtime/src/policy.rs:59–174`。
- **検証**: 受付 run の実効 catalog の固定テスト、許可外 tool と別 thread からの呼出の拒否、fork・rewind・escalation のテスト。

**D-09 設定の出どころと宛先の照合**
- **制約**:
  - 接続の有効化、guild／channel、受付 thread、区分の規則、credential 参照、確認方針は、user layer の project 別 binding でだけ決める。repo の `.agents/evorch/config*.toml`、環境変数、CLI 上書きでは変えられない。既定は無効。
  - 宛先は canonical repo root と受付 thread の所属で照合する。`ProjectId`、パス文字列、Discord 側の名前を認可の根拠にしない。
  - 照合できなければ停止し、別 thread に転送しない。
  - 同じ bot・channel を複数 project に割り当てない。
- **根拠**: 案 §1・接続点「Project 設定」、Q4-A、`crates/config/src/load.rs:105–113,122–124`、ADR 0041 `:73`。
- **検証**: repo 設定・環境変数・別 project からの有効化が拒否されること。project の移動・削除・再割当で停止すること。

**D-10 secret**
- **制約**:
  - bot token を解決するのは core の adapter だけ。値を TOML、DB、tool 引数、provider 入力、ログ、HTTP エラーに出さない。
  - keyring 参照では、ロック時に平文ファイルへ fallback しない。
  - env 参照は変数名だけを設定に書き、agent と子プロセスに継承させない。
  - 解決した値を伏せ字の既知値に加える。`401` で停止する。
- **根拠**: 案の接続点「Secret」、Q5、`crates/config/src/strict.rs:246–251`、`crates/sandbox/src/credential.rs:139–157`、`crates/secret-guard/src/lib.rs:94–110`。
- **検証**: 平文 token の設定が拒否されること。token が wire・ログ・エラー・子プロセスの環境に現れないこと。

**D-11 配送と wake**
- **制約**:
  - 通知は commit 後に配送する。稼働中の受付には tool batch が閉じた後に追記し、待機中の live の受付は一度だけ wake する。
  - 採用時に宛先・接続世代・現在の可視性を再検査し、会話 snapshot と受領記録を同時に確定する。同じ通知を二度採用しない。
  - live でない受付（core 再起動後、明示 Stop を含む）は自動で起こさず、本人の再開まで保留する。
  - 保留件数と自動 wake 回数に上限を置く。
  - 既存の lane／PR の配送と wake 予算を変えない。
- **根拠**: 案 §2-3・§2-4、条件 C-5、`crates/runtime/src/lane_delivery.rs:447–511`、`crates/runtime/src/lane_delivery/harness.rs:178–258`。
- **検証**: 採用 commit 前後の crash、重複通知、宛先変更、Stop、core 再起動後に自動で起きないこと、上限到達。

**D-12 初版の範囲**
- **制約**:
  - 初版は 1 project に 1 guild テキストチャンネルと 1 受付 thread。
  - 対象は人間の新規投稿だけ。自 bot、他 bot、webhook、システム投稿は除く。
  - 編集・削除の追跡、履歴のミラー、Discord thread、moderation、Gateway、他チャット、GitHub Issue／Discussion は入れない。
  - 汎用 chat tool、plugin registry、サービス共通の owner・thread・管理者の概念は作らない。adapter から runtime に渡すのは source、binding、宛先、外部参照、本文なし通知まで。
  - bot の権限は対象チャンネルの `VIEW_CHANNEL`・`READ_MESSAGE_HISTORY`・`SEND_MESSAGES` だけ。
- **根拠**: 要件 2、案「初版範囲と後続」。
- **検証**: 各 PR の差分で範囲外の型・tool・設定が増えていないこと。招待時の permissions。

**D-13 本文の開示**
- **制約**:
  - 受信キュー、通知、ログに本文を保存しない。
  - `MESSAGE_CONTENT` が無効のとき、mention のない投稿の本文を読めると表示しない。空の本文を「無視してよい発言」と解釈しない。
  - 審査の閾値や適用日をコードと ADR に固定しない。
  - read した抜粋が tool 履歴と provider 入力に残ることを、有効化時に本人へ示す。既送信の prefix を編集して消さない。
  - provider 条件、告知、削除要求への対応は本人の確認事項で、初版の evorch は判定しない。
- **根拠**: 案の信頼モデル、Q6、条件 C-4、添付 3 §1・§8。
- **検証**: intent 不足の fixture、保存データとログの検査、有効化時の表示。

**D-14 既存機能との分離**
- **制約**: リマインドの仕組みを変更も流用もしない。Discord を lane や team として実装しない。GitHub のイベントを時刻リマインドに入れない。
- **根拠**: 既存のユーザー決定、案 Context。
- **検証**: Discord の binding が lane の台帳とリマインドの記録を作らないこと。
