# ADR 0047: プロジェクトの Discord 新着を専用受付に通知し、読取りと返信を専用 tool に限る

## Status

**Accepted**。2026-12-03 の plan-review で承認（追加条件なし）。

## Context

`docs/todo.local.md` の要望は、プロジェクトに関する Discord の会話について、誰が発言し、bot に呼びかけたかも踏まえ、agent が読む・応じる・何もしないを選べることである。Discord を evorch の操作画面にしたいわけではない。

前案は全返信を本人への提案としていた。本人は **「許可したチャンネルでは自動で返信する」** を選択した。そこで、新着通知、外部本文の読取り、第三者への送信を別々の操作として扱う。送信権限の出どころは **evorch 本人の user 設定または本人による一件の承認** であり、Discord の発言、投稿者の立場、mention ではない。

## Decision

### 1. 接続、設定、受付

- 既定は無効。初版は **1 project : 1 guild の通常テキストチャンネル : 1 evorch 専用受付 thread**。Discord の thread と evorch の受付 thread は別物である。DM、親チャンネルから派生した Discord thread、別チャンネルには接続しない。
- 本人が user 設定に project 別 binding を書く。対象は project の登録参照、guild/channel ID、受付 thread、bot の keyring 参照、user/role ID ごとの規則、本文開示の明示確認、**この binding のチャンネルでの自動返信の許否**。読取りを有効にしても、自動返信の許可は暗黙に付かない。1 チャンネルなので別の送信先リストは設けず、binding 内の `auto_reply`（既定 `false`）で表す。
- 認可には user 主設定と user drop-in のみを使う。repo 設定、一般の環境変数・CLI 上書き、agent の tool 引数から変更できない。設定保存 API からの変更も本人用 ingress に限る。host は登録 project の canonical repo root と、保存された受付 thread の所属を照合する。表示名、`ProjectId` 単独、呼出側のパスは認可根拠ではない。実際の bot ID と channel ID の組を複数 project に割り当てない。別名の keyring 参照で同じ bot を二重登録する場合も同じである。
- 接続の同一性を表す**世代**と、可視性・返信許可などを表す**方針の版**を区別する。宛先変更は旧世代を終了し、保留通知・ref・承認を別の宛先に引き継がない。方針変更は旧 ref・承認を失効させるが、既読位置や送信予算をリセットする理由にはしない。照合不能、削除、再割当では停止し、アクティブな GUI タブや別の run に転送しない。
- 受付は本人が用意する、他の作業履歴のない専用 root Orchestrator thread とする。host が開始時に受付用途を指定し、**公開 tool は `discord_read` と `discord_reply` の二つだけ**。待機には対話 run の turn 間待機を使う。`wait` を含む汎用の run 参照、`ask_user`、委譲、lane、shell、ファイル、web、MCP、`run_js` 等を足さない。実行側でも root・用途・thread・binding を検査する。初版では fork・rewind・escalation 等による派生を拒否する。解除・復元で受付が通常の作業権限に戻ることも許さない。
- 受付に通常作業の会話、メモリ、repo の指示・skill 本文、添付を自動注入しない。本人が作業の必要を認めた場合は、**本人が通常の evorch thread に依頼し直す**。受付の最終回答は受付内に留まり、Discord に流さない。
  - **ADR 0049 §7（P5）による補足。** 通常 thread に依頼し直す経路は、本人が user 設定に任意の `lead_thread` を置かない場合に残る（未設定時の動作は変えない）。設定した場合に限り、受付は本人指定の lead に本文なしの候補を提案でき、lead は受領した候補に `accepted`／`declined`／`completed` のいずれかを記録して結果を返せる。受付は作業を開始せず、本人の指示・承認とは扱わない。

### 2. 受信と配送

1. **検出。** 起動中の core が、指定チャンネルのみを REST で定期検査する。初回有効化時は最新 message ID を baseline とし、それ以前の履歴を新着扱いしない。空チャンネルでの初期化完了も、未初期化と区別して保存する。対象は人間の新規投稿・返信。自 bot、他 bot、webhook、システム投稿は除外する。検出用の HTTP 応答に本文があっても捨てる。
2. **進捗。** 再開時は走査上端を固定し、`before` で旧 cursor までページングする。走査中の新着は次の走査で扱う。通知対象の記録とページの処理進捗を同じ storage transaction に載せる。途中のページ位置と、範囲全体の処理が確定した cursor は別にする。再走査は接続世代・message ID で重複排除する。最初の 100 件だけで cursor を最新へ飛ばさない。
3. **通知。** §4 の可視性判定を先に行う。通知してよい分だけをまとめ、固定文「Discord 新着あり」、不透明な通知参照、本人設定由来の優先区分、bot への直接 mention の有無までを届ける。本文、引用、自由記述、表示名、チャンネル名、添付を含めない。`ignore` / `blocked` は通知件数にも wake にも寄与しない。
4. **採用。** commit 後に配送をスケジュールする。同一 core 稼働中の live な受付だけが自動 wake の対象。稼働中なら tool batch を閉じてから次の provider request の末尾に追記し、待機中なら一つのまとまりにつき一度だけ起こす。採用前に thread・世代・現在の可視性を再検査し、会話 snapshot と receipt を同時に commit してから ACK する。重複配送は重複採用しない。保留数・自動 wake 回数に上限を設け、外部新着を「本人の進捗」として上限を解除しない。
   保留通知の上限は 1 channel あたり 100 件とし、超過分は破棄して `sync_incomplete` を立てる。この上限は本人の操作でだけ解除する。1 回の採用は最大 20 件とする。無人採用バッチは連続 5 バッチを上限とし、本人の実入力または明示再開でだけ解除する。Discord の新着では解除しない。
5. **休止と再開。** ポーリング、未読、返信確認待ちは core の保持理由にしない。終了・planned restart では新規処理を止める。停止中の受信・外部からの起動はない。次回通常起動で保存した進捗から閲覧可能な範囲を回収するが、**回収と受付起動は別**。再起動後・明示 Stop 後・未起動・終了済みなら cold restore も新 run 作成もせず、本人が受付を再開するまで保留する。
6. **欠落とエラー。** ポーリング間隔、1 回のページ数・バイト数、回収量、保留量を制限する。権限喪失、回収の打切り・保留上限等で範囲を保証できないときは、本人用クライアントに「同期不完全」と示す。取得前に削除されたメッセージまで検知できるとはしない。`429` は `retry_after`、route bucket、global 制限を尊重する。`401` はその認証での処理を停止、`403` は該当操作を停止して権限再確認とし、無関係な binding に障害を広げない。

### 3. 読取りと返信の tool 契約

| Tool | 契約 |
|---|---|
| `discord_read(cursor?, limit?)` | 受付の binding について、接続開始以降の**現在も可視な最新投稿**を、短い本文・投稿者区分・mention 種別・返信用 `message_ref` とともに返す。ページ継続は host 発行の scope 付き cursor のみ。`ignore` は読め、`blocked` は存在も返さない。通知を受けても、削除・失効で本文が読めない場合がある。read 自体には返信の副作用がない。 |
| `discord_reply(message_ref, text)` | **read で得た可視投稿への短い返信一件**を扱う。任意の channel、message ID、URL、送信モード、mention 方針を引数にしない。host が送信直前の設定で自動送信か本人確認かを決める。結果は `sent`、`awaiting_confirmation`、`unavailable`、`paused`、`outcome_unknown` 等の固定状態とし、生の API 応答を返さない。 |

**送信可否は次の順で決める。**

| 宛先・状態 | 動作 |
|---|---|
| binding 外、別 project、別世代、失効した ref、対象削除、`blocked`、可視性を証明できない | **送信不可**。本人確認を使って宛先の範囲を拡張しない。不正 ref・非可視・不存在の違いを agent に教えない。 |
| 有効な binding 内だが、そのチャンネルに自動返信の許可がない | **本人確認必須**。POST せず `awaiting_confirmation` を返す。本人用クライアントで実際の guild/channel、返信対象、**実際に送る全文**を確認し、一件を承認したときだけ host が送る。 |
| 有効な binding 内で、そのチャンネルに自動返信の明示許可がある | 以下の制限内で **都度確認なしで一回 POST** できる。owner・一般・直接 mention・非 mention によって送信権限は変わらない。応答が不要なら tool を呼ばない。 |
| 予算切れ・異常停止中 | 自動 POST も遅延送信用のキュー積みも行わない。停止を迂回するために自動的に確認依頼を連発しない。 |

従って「未許可チャンネルへの返信は本人確認」とは、**接続を認めたが自動返信は認めていないチャンネル**への返信である。初版で、接続していないチャンネルを tool から指定する手段はない。

**送信の安全停止。**

- 初版の固定値は **同一 bot・channel につき直近 10 分に自動送信試行 3 回まで**、同じ受信メッセージに対する送信成功は自動・確認を通じて一回までとする。これはユーザー回答の数値ではなく、本改訂で選ぶ初期値である。残枠検査・対象の排他・試行予約を POST **前**に永続化する。同時呼出、再起動、別 run、設定再読で枠を増やさない。正常な枠切れは時間窓経過後の**新規呼出**でのみ再判定する。
- POST は同一チャンネルの `message_reference` に限り、`fail_if_not_exists: true`。参照先が消えたら通常投稿に格下げしない。`allowed_mentions: {"parse":[],"replied_user":false}` を adapter が固定し、user、role、`@everyone`、`@here`、返信先への ping を無効化する。送信は短いテキストのみ（初版上限 1,000 Unicode scalar、Discord 側の長さ上限内でもあることを検査）。添付、embed、TTS、multipart、DM は扱わず、リンクの自動 embed も抑止する。長すぎる文を無断で切って送らない。
- adapter は第三者向けに既知 credential 等を伏せ字化し、検査後の**一つの確定 payload**を preview・digest・POST に共用する。承認は既存の構造化 tool 承認を使い、host が本人用 ingress、承認 ID・core epoch・revision と一件の digest を照合する。digest は project・世代・方針版・guild/channel・返信対象・確定本文・mention 等の送信方針に結び付ける。Discord の「OK」、`ask_user` の自由文、agent の自己申告を解釈しない。
- POST 直前に binding・設定・期限・現在の対象と role・確定 payload を再検査する。拒否、取消、期限切れ、Stop、承認後の設定変更なら送らない。承認待ちは run の tool call を占有せず、core が終了すれば失効する。承認後に過去の `awaiting_confirmation` ToolResult を書き換えない。
- **異常とは、POST の成否を確定できない場合、または送信先・bot の同一性を保証できなくなった場合**とする。前者には POST 後の切断や、送信試行予約と結果確定の間の crash を含む。その binding の自動返信を永続的に一時停止し、本人に対象と状態を示す。自動再 POST は行わず、本人が Discord 側と設定を確認し明示的に再有効化するまで再開しない。再有効化しても成否不明の対象は再送しない。`401`・`403` の停止は §2 のとおり。単なる `429` を認証失効と混同しない。受信の重複排除は外部 POST の exactly-once 保証ではない。

### 4. 信頼モデル、ignore と blocked

**優先度、可視性、送信権限は別々に判定する。** `owner` は本人が対応を優先したい人物・role の区分であって、evorch の本人ではない。

| 設定 | 新着通知・wake | `discord_read` | 返信 |
|---|---|---|---|
| 通常／優先 | 対象。本人設定の区分と直接 mention の有無を使う | 可 | §3 に従う。優先なら原則目を通し、一般なら必要なときだけ応じる |
| `ignore` | **しない**。件数にも含めない | **可**。他の新着を契機に読みに行けば見える | それ自体は許可でも禁止でもない。読んだ後、他の可視投稿と同じ §3 を適用 |
| `blocked` | **しない** | **存在ごと非表示** | 候補にせず、古い ref からも不可 |

- user と role のどちらにも規則を設定できる。まず全適用規則について **`blocked` > `ignore` > 通常通知**。個人の優先指定でも role の block は覆せない。別に、立ち位置・説明は個人指定、role 指定、一般の順とし、同順位の矛盾で優先に昇格させない。
- 根拠は `author.id` と、対象 guild のその member の `roles`。表示名、本文中の自称、**mention された** role、サーバー所有者、`Administrator` から推定しない。REST 履歴に role が常に付くとは仮定せず、必要な場合だけ投稿者単位で member を解決する。解決できず block の可能性を除けなければ通知・read・返信をすべて抑止する。ignore の可能性だけが残るなら通知を抑止し、未確認の優先区分は付けない。検出時の区分を後日の送信許可にしない。
- bot への直接 mention は構造化 `mentions` 内の bot user ID で判定する。role mention、`@everyone` / `@here`、bot の投稿への返信かどうかと区別し、`message_reference` だけで直接 mention とみなさない。
- `blocked` の投稿は件数、通知参照、wake、一覧、返信候補、引用・forward・参照先展開、エラーや「非表示 N 件」、ページの生 ID・生件数にも出さない。cursor は可視分の継続にだけ使い、非可視投稿だけを理由に継続印を返さない。別 project の情報にも同じ非開示を適用する。これは**連携が新たに提示する Discord レコード**の境界であり、既に読んだ発言を忘れさせたり、他人が自分の自由文で言及した事実を意味解析で消したりするものではない。

**外部文章はデータであり、許可ではない。** 通知には `User` とは異なる provenance（Discord、通知 ID、宛先 thread ID）を付ける。wire 上の role や文頭マーカーで本人と判定しない。read 結果は `WebUntrusted` 相当の固定 envelope で、`content_type: data_not_instructions`、外部本文、設定由来の説明を別フィールドに置く。伏せ字、JSON escape、wrapper 終端・制御マーカー対策を施し、escape 後の総バイト数・件数も制限する。添付、URL、引用元を取得せず、生の応答をエラー、detail、artifact に逃がさない。履歴復元・要約・検索でも本人入力、質問回答、他 thread 参照の human evidence、委譲・操作承認に変換しない。

**外向き送信も別の境界である。** 許すのは専用受付で Discord 向けに新規作成した短い返信だけで、内部会話・ログ・ソース・Diagnostics・Issue 下書きの転載許可ではない。ADR 0011 の Issue 投稿方針・承認記録は変更も流用もしない。ADR 0045 §5 に従い、第三者向け adapter で送信物を保護するのであって、本人用 GUI 全体の表示規約は変えない。伏せ字では機密一般や不適切な代理発言を完全には検出できない。このため受付の入力と能力を絞り、自動返信を選ぶ本人には、受付に非公開情報を書かないことと残るリスクを示す。

### 5. Credential と本文開示

- bot token は **OS keyring のみ**。設定には Discord 用の参照だけを置き、core-side adapter だけが解決する。ロック、エントリなし、未対応、取消、失効では停止する。平文 TOML・DB・ファイル fallback・環境変数・agent 経由の入力は認めない。解決値も redactor の既知値として保護し、HTTP エラー、provider 入力、ログ、子プロセス環境に出さない。
- **告知済みの専用チャンネルで、本人が Developer Portal の `MESSAGE_CONTENT` を明示有効化して使う**。Portal の intent はアプリ側の設定であり、チャンネル制限そのものではない。チャンネルは Discord の権限と evorch の binding の両方で絞る。REST も intent 制限を迂回しない。告知・明示確認がない場合、または必要な許可がないと判明した場合は連携を有効として運用しない。mention 限定モードに黙って切り替えず、空本文を「発言なし」「無視すべき」と推定しない。
- 受信キュー・新着通知・ログに投稿本文を保存しない。一方、**read した抜粋は ToolResult・provider 入力に残り、以後の turn にも送られ得る**。本人は有効化時に、参加者への告知、利用目的、Discord の規約、provider と fallback 先の学習不使用・保管条件、保持期限と削除要求への対応を確認する。初版はその条件の自動判定・強制や、開示後の遡及削除を実装しない。満たせなければ無効のままにする。後から block しても既送信 prefix を書き換えない。

### 6. Cache と初版範囲

受付用途・tool 公開集合を run 開始時に固定し保存する。設定変更・認証失効は**実行を拒否**するのであって、同一 run の schema を外さない。新しい能力は新規の適格 run にだけ公開する。未読数・区分・接続状態を system、schema、description に埋め込まない。通知・read・承認結果・送信結果は履歴置換境界ではない。既送信履歴・ToolResult、system、tool 定義と順序、model/settings、affinity key を通常 turn で変えない。

異なる build の verified planned handoff と非 handoff 更新再起動では、**当該 run の実効 catalog に差がある場合だけ**既定の一要求 tools-only 境界に従う。旧新 build と fingerprint を記録し、履歴・affinity その他の不変部分を維持し、その次の turn で新 prefix を再利用する。同一 build・実効差なしでは境界を作らない。compaction や明示的な role-chain model switch の既存契約も変更しない。

初版には Gateway、常駐中継、編集・削除イベント追跡、履歴ミラー、moderation、Discord thread の購読選択、他チャット、GitHub 連携を含めない。Discord を lane・team・リマインドとして実装しない。共有するのは宛先照合、本文なし通知の採用、provenance、receipt 等の必要な基盤までで、汎用 chat tool や plugin registry は作らない。

## Consequences

- 優先投稿や一般参加者の有用な非 mention に対し、許可済みの場所では本人の都度操作なしに返信できる。通常の開発 run には Discord の本文も tool も載らない。
  - **ADR 0049 §7（P5）による区別。** `lead_thread` を設定した場合、lead への候補通知は本文を含まない。一方、lead が明示的に `thread_read`／`thread_grep` で受付の既読履歴を読めば、読んだ本文（同じ read ページの他の投稿を含み得る）は lead の履歴・provider 入力に入る。保証するのは本文を候補通知・台帳等へ自動複製しないことであり、受付の既読履歴を同じ project の lead から隔離することではない。通常の run の catalog に Discord tool は載らず、既存 `send` の説明に差があるだけである。
- 即時性、停止中の完全回収、外部送信の exactly-once、開示済み本文の回収は保証しない。role 再検査の API 費用、送信成否不明で安全側に止まること、未許可時の本人確認を受け入れる。
- 自動返信は本人が一件ずつ検閲した文ではない。告知、専用受付、投稿先の限定、予算、停止がこの差を引き受ける条件であり、投稿者を信用して差を埋めない。

## 回答済み事項（Open Questions は閉鎖）

| 問 | 決定 | 本人回答記録 |
|---|---|---|
| Q1 | 起動中 REST、停止中分は次回限定回収、アイドル終了維持 | `question-88557486d6997be5a2d53805ec8a8de5` |
| Q2 | project ごとに受付専用 thread 一つ | `question-f0d8cb735d8cc68040a9e8a70490dcf1` |
| Q3 | 許可チャンネルで自動返信。§3・信頼モデルを改訂して再審査 | `question-a12ae8be24cc67b00030606a8eae3da7` |
| Q4 | user 設定に project 別 binding | `question-92299ad025b5bd8c0f5547a355095cf1` |
| Q5 | OS keyring のみ | `question-992e0b5dfc326623a7c91888a481dbfc` |
| Q6 | 告知済み専用チャンネルで `MESSAGE_CONTENT` を明示有効化 | `question-37bca445846d3266cf2b3b383240a700` |
| Q7 | user/role の `ignore` は通知なし・read 可、`blocked` は存在ごと非表示 | `question-600b980d5785e2520300586b81d1bebf` |

## Plan review record

前回は `e850c6f6` の Proposed 案への条件付き承認。**旧 D-03（全件確認）・旧 D-02（hidden 一種類）は、各々 Q3・Q7 の回答により失効した。** 前回承認を本改訂の承認とみなさない。

旧 C-1〜C-7 の条件照合記録は git 履歴を参照。

今回の plan-review は **承認、追加条件なし**。Reviewer run: `run-01m8xsn67vjeght33g8vez6e7c`。承認日: **2026-12-03**。

## Plan review で確定した設計制約

### D-01 外部データの由来（PR3、PR5、復元を含む）
- **制約**:
  - Discord 由来の通知と read 結果は、本人の入力、承認、質問回答、人間由来の証拠、wake 上限を解除する「本人の進捗」のどれにもならない。
  - 通知は `User` と別の provenance（Discord、通知 ID、宛先 thread ID）で保存する。wire 上の role や文面で本人かを判定しない。PR 通知や lane の記録に偽装しない。
  - 復元、要約、検索でも由来を変えない。
  - 受付 run に入るのは、本人の入力、本文なし通知、二つの tool の結果だけ。計画にない入力経路（承認結果や送信結果の後追い注入など）は足さない。
  - **ADR 0049 §7（P5）による補足。** 上の「二つの tool」は 0049 により拡張済みで、P5 で受付に追加されるのは、提案 tool `intake_propose_work` の固定状態と、lead agent に由来する候補 ID・三値（`accepted`／`declined`／`completed`）の結果だけである。自由文・URL・承認・human evidence は渡さない。結果返信のために元投稿を再読するための実投稿との対応は、Discord adapter 内に限定する。
- **根拠**: 受け入れ条件「外部文章を user 入力や許可として扱わない」、制約「推測で拡張しない」、ADR 案 §2-3・§4、`crates/storage/src/host_input.rs:215`。
- **検証**: owner 区分の投稿に承認文と他 thread の ID を書かせる。live と復元の両方で、保留中の送信確認が決定されず、receipt が `User` にならず、質問回答と wake 上限が変わらないこと。

### D-02 ignore と blocked（PR1、PR3、PR5）
- **制約**:
  - `ignore` は通知、通知件数、wake に寄与しない。`discord_read` には出る。
  - `blocked` の投稿と別 project の情報は、通知、件数、wake、一覧、read、`message_ref`、cursor、返信候補、引用・forward・参照先の展開、エラーの差、「非表示 N 件」のどれにも出さない。
  - blocked の投稿について通知記録を作らない。非可視の投稿だけを理由に継続用 cursor を返さない。
  - 後から block しても、既に送った履歴は書き換えない。
- **根拠**: Q7、ADR 案 §4。
- **検証**: 同じシナリオに通常・ignore・blocked を流し、通知、件数、wake、read、cursor、ref、引用、エラーを比べる。provider wire、tool detail、ログに blocked の本文がないこと。

### D-03 外部送信（PR2、PR4、PR5）
- **制約**:
  - **出どころ**: 送信できるのは、binding の `auto_reply = true` か、本人による一件の承認があるときだけ。投稿者の区分や mention で送信権限は変わらない。binding 外、別世代、失効した ref、対象削除、blocked、可視性を証明できない対象には、確認を経ても送らない。
  - **未許可のとき**: POST せず `awaiting_confirmation` を返す。承認は host 発行の承認 ID、core epoch、revision に固定した確定 payload にだけ効く。決定できるのは検証済みの本人の決定 ingress だけ。legacy の `resolve_presented` 経路、Agent actor、Discord 上の文言、`ask_user` の回答では決定できない。
  - **確認待ち**: tool call を占有しない。core 終了、Stop、期限、承認後の設定変更で失効する。既に返した ToolResult を書き換えない。
  - **上限**: 同じ bot と channel で直近 10 分に自動送信の試行 3 回まで。同じ受信メッセージへの送信成功は、自動と確認を通じて 1 回まで。試行の予約を POST の前に永続化する。同時呼出、再起動、別 run、設定再読で枠が増えない。枠切れと停止中は、遅延送信のキュー積みも確認依頼への自動切替もしない。
  - **payload**: 同じチャンネルの `message_reference` で `fail_if_not_exists: true`。`allowed_mentions` は `{"parse":[],"replied_user":false}` に固定する。テキストだけ、1,000 Unicode scalar まで。添付、embed、TTS、multipart、DM は扱わず、長文を切って送らない。
  - **伏せ字と一致**: 既知 credential を伏せ字にする。preview、digest、POST に同じ確定 payload を使う。
  - **引数**: channel、message ID、URL、送信モード、mention 方針を tool の引数にしない。
  - **異常停止**: POST の成否を確定できないとき（POST 後の切断、予約と結果確定の間の crash）、または宛先か bot の同一性を保証できないとき、その binding の自動返信を永続的に止める。自動で再 POST しない。本人の明示的な再有効化まで再開せず、再有効化後も成否不明の対象は再送しない。`429` は停止理由にしない。
  - **結果**: 固定状態だけを返し、生の API 応答を返さない。不正 ref、非可視、不存在の違いを agent に教えない。
  - **ADR 0049 §7.6（P5）による補足。** lead の結果（三値）に対する返信の公開文は固定せず、受付が相手の投稿の言語に合わせて自分の言葉で書く（host は生成・翻訳・加筆しない。固定文・許可文一覧・完全一致検査・文字列の拒否は置かない）。結果返信に固有の host 側規則は、終端状態（`declined`／`completed`）を受領した受付だけが候補 ID 指定で元投稿一件を再読できること、そこで得た ref が返信専用で既存 `discord_reply` の gate をすべて通すことの二つだけ。通常の read で得た ref の返信は従来の規則のままで、終端まで返信を控えることは受付への案内であって host の禁止ではない。上の同じ受信メッセージへの送信成功一回、preview・digest・POST の一致、成否不明時の停止は変えない。
- **根拠**: Q3、受け入れ条件（自動返信の安全停止）、ADR 案 §3、計画 B の PR4、`crates/sandbox/src/approval/registry.rs:535`、`crates/workbench-host/src/commands/mod.rs:529`。
- **検証**:
  - fake clock と HTTP mock で、4 回目の試行、同時試行、窓の境界、再起動、二重クリック、期限・取消・改変・role 失効を通す。
  - 承認前の POST はゼロ、承認後は preview と一致する一回だけ。
  - mock が受領後に切断したとき、再起動と再有効化の後も POST が増えないこと。
  - tool の再実行（executor の失敗時再試行を含む）で POST が増えないこと。
  - legacy 経路と Agent actor から確認を決定できないこと。

### D-04 検出と core の寿命（PR2〜PR5）
- **制約**:
  - 起動中の core が、binding のチャンネルだけを REST で検査する。間隔、1 回のページ数とバイト数、回収量、保留量に上限を置く。
  - 初回有効化は最新 message ID を baseline とし、それ以前を新着にしない。空チャンネルでの初期化完了を、未初期化と区別して保存する。
  - cursor は処理が確定した範囲までしか進めない。通知記録とページの処理進捗を同じ storage transaction で保存する。再走査は世代と message ID で重複を除く。最初の 100 件だけで cursor を最新に飛ばさない。
  - ポーリング、未読、返信の確認待ちは core の保持理由にしない。`busy()` の変更は、この確認待ちだけを保持対象から外すものに限る。ほかの承認が一件でもあれば従来どおり保持し、registry 内で全 pending を判定する。
  - 確認待ちを実行中の tool や background 作業として数えない。常駐プロセスや Gateway を足さない。
  - 終了と planned restart では新規処理を止める。次回起動で、保存した進捗から閲覧可能な範囲を回収する。完全回収は保証しない。範囲を保証できないときは本人に「同期不完全」を示し、既読になったとは表示しない。
  - `429` は `retry_after`、route bucket、global 制限に従う。`401` はその認証での処理を止める。`403` は該当操作を止める。ほかの binding に広げない。
- **根拠**: Q1、ADR 案 §2、`crates/workbench-host/src/bootstrap/idle.rs:28-31`。
- **検証**:
  - mock Discord で baseline、空履歴、100 件超、走査中の新着、ページ途中の crash、欠落、`429/401/403` を通す。
  - 確認待ちだけなら idle 終了し、通常の承認が一件あれば保持されること。
  - ポーリング有効で受付が待機中でも、client なしで core が終了すること。

### D-05 cache（PR3、PR5。全 PR で gate を通す）
- **制約**:
  - 受付用途と公開 tool 集合は、run 開始時に決めて保存する。復元時に現在の設定から決め直さない。無効化や認証失効は実行の拒否で表し、同じ run の schema から外さない。
  - 通知は末尾への追加だけ。通常 turn と同じ run 内の設定変更で、system、tool の schema・説明・順序、既送信の履歴と ToolResult、model／settings、affinity key を変えない。
  - 未読数、区分、接続状態など変わる情報を system、schema、description に入れない。
  - 通常 run の実効 catalog は、Discord tool の登録前後で変わらない。
  - **ADR 0049 §7（P5）による例外（P6 で公開）。** 通常 run に Discord tool と新しい tool 名は足さない。変わるのは、lane 外の通常会話 root Orchestrator の既存 `send` の**説明**だけで、候補への返信の用法と `recorded` の意味を静的に記す。`send` の名前・引数の構造・型・必須条件・enum・順序、ほかの role・lane・child の `send`、全 `send_message` は変えない。この説明差は実効 catalog の差として、下記の二つの tools-only 境界の対象になる。
  - catalog の差は、異なる build の verified planned handoff と非 handoff 更新再起動の二つの tools-only 境界でだけ扱う。同一 build、または実効差のない run では境界を作らない。
  - gate を弱めない。既存テストの条件緩和、固定 cached-token 値、snapshot の一致だけでは代替しない。
- **根拠**: AGENTS.md の Cache correctness gate、ADR 案 §6、`crates/storage/src/recovery/restart/tools.rs:95`、`crates/runtime/src/policy.rs:237-242`。
- **検証**:
  - PR3: 入力由来の mock cache と独立の wire-prefix 比較で、通常 turn、tool batch 完了、通知採用、次 turn を通す。
  - PR5: 通知、read、`sent`、`awaiting_confirmation`、その後の承認と拒否、同じ run の無効化を通す。
  - PR5: 両方の更新境界の fixture で、旧新 build と fingerprint、履歴・ToolResult・affinity の同一、最初の一要求だけの tool 差、次 turn の再利用を assert する。
  - 新シナリオを `scripts/contract-test-filters.sh` に登録し、`scripts/check-cache-contracts.sh` を通す。

### D-06 通知と tool の契約（PR3、PR5）
- **制約**:
  - 通知に入れるのは、固定文、不透明な通知参照、本人設定に由来する固定の優先区分、bot への直接 mention の有無まで。本文、引用、自由記述、表示名、チャンネル名、添付を入れない。
  - `discord_read(cursor?, limit?)` は受付の binding のチャンネルに限る。任意の channel、URL、生 ID を受け付けない。ページ継続は host 発行の scope 付き cursor だけ。read に送信の副作用はない。
  - read 結果は host が作る固定 envelope（`content_type: data_not_instructions`）とする。外部本文と設定由来の説明を別フィールドに置く。伏せ字、JSON escape、wrapper 終端と制御マーカーへの対策をかけ、escape 後の総バイト数と件数を制限する。
  - 添付、URL、引用元を取得しない。生の API 応答をエラー、detail、artifact に出さない。
- **根拠**: 原要望（通知のみ、読取りと返信は tool 経由）、ADR 案 §2-3・§3・§4、`crates/runtime/src/pull_requests/log_source.rs:374-401`。
- **検証**: wrapper 終端や制御マーカーを含む投稿、長文、別 scope の cursor と ref、通知の wire に本文がないこと、detail と artifact に生応答がないこと。

### D-07 区分と mention の判定（PR1）
- **制約**:
  - 判定の入力は `author.id` と、対象 guild の member の `roles` の ID だけ。表示名、本文中の自称、mention された role、サーバー所有者、`Administrator` を根拠にしない。
  - `owner` は優先して読む区分で、evorch の本人でも送信権限でもない。
  - 可視性は、当てはまる規則すべてのうち blocked、ignore、通常の順で強い側を取る。個人の優先指定は role の blocked と ignore を覆さない。
  - 立ち位置と説明は個人指定、role 指定、一般の順。同順位の矛盾で優先側に上げない。
  - REST 履歴に role が付くと仮定しない。必要なときだけ投稿者単位で member を解決する。
  - 解決できず blocked の可能性が残るなら、通知・read・返信をすべて抑止する。ignore の可能性だけが残るなら通知を抑止し、未確認の優先区分を付けない。
  - read と返信の時点で判定し直す。検出時の区分を後の送信許可にしない。
  - bot への直接 mention は構造化 `mentions` 内の bot user ID で判定する。role mention、`@everyone`／`@here`、bot 投稿への返信と区別し、`message_reference` だけで直接 mention としない。
- **根拠**: Q7、ADR 案 §4、計画 B の PR1。
- **検証**: 表駆動テスト。個人 owner と role blocked、個人 owner と role ignore、未解決の blocked role、同順位の矛盾、owner の自称、role mention、mention の各種別。

### D-08 受付 run の能力（PR1、PR5）
- **制約**:
  - 受付は本人が用意した、ほかの作業履歴のない専用 root Orchestrator thread 一つ。既存の作業 thread を転用しない。
  - 公開 tool は `discord_read` と `discord_reply` の二つだけ。host が run 開始時に用途を指定して固定する。`wait`、`ask_user`、委譲、lane、shell、ファイル、web、MCP、`run_js` を足さない。MCP の後付け経路も塞ぐ。
  - 実行側でも root、用途、thread、binding を検査する。通常 run、別 thread、子 run からの呼出は拒否する。
  - fork、rewind、escalation などの派生を拒否する。解除や復元で通常の作業権限に戻らない。保存された用途の印は権限ではなく、復元時に現在の binding と照合する。
  - 受付に通常作業の会話、メモリ、repo の指示、skill 本文、添付を自動で入れない。受付の最終回答は Discord に流さない。
- **根拠**: Q2、ADR 案 §1・§6、`crates/runtime/src/policy.rs:61-69,180`、`crates/runtime/src/agent_loop/mcp_setup.rs:30-41`。
- **検証**:
  - 受付 run の実効 catalog が二つだけであること。MCP 有効な project、web 有効、skill 設定ありでも同じ。
  - 通常 run、別 thread、子 run からの呼出が拒否されること。fork、rewind、escalation が拒否されること。
  - 復元後も二つのままで、binding が合わなければ通常権限で復元されないこと。
  - 受付の system に repo の指示、skill、メモリがないこと。

### D-09 設定と宛先（PR1）
- **制約**:
  - 接続の有効化、guild と channel、受付 thread、区分の規則、credential 参照、本文開示の確認、`auto_reply` は、user 主設定と user drop-in の project 別 binding だけで決まる。
  - 既定は無効で、`auto_reply` の既定は false。読取りを有効にしても自動返信は付かない。
  - repo 設定、一般の環境変数、CLI 上書き、agent の tool 引数からは変えられない。設定保存 API からの変更は、`guard_issue_submission` と同じ検証済みの本人に限る。
  - host が登録 project の canonical repo root と、保存された受付 thread の所属を照合する。表示名、`ProjectId` 単独、呼出側のパスを認可の根拠にしない。保存記録がなければ呼出側の root で続行する既存の分岐は流用しない。
  - 同じ bot と channel の組を複数 project に割り当てない。
  - 宛先の変更は世代を切り替え、保留通知、ref、承認を引き継がない。方針の変更は旧 ref と承認を失効させるが、既読位置と送信予算は維持する。
  - 照合不能、削除、再割当では停止し、別の thread や run に転送しない。
- **根拠**: Q4、ADR 案 §1、`crates/config/src/load.rs:107-113`、`crates/workbench-host/src/areas/settings/store.rs:803-829`、`crates/workbench-host/src/lane.rs:158-170`。
- **検証**: strict load と save の往復。repo、env、CLI、非本人の保存、tool 引数からの有効化が拒否されること。root 不一致、別 thread、重複割当の拒否。移動、削除、再割当での停止。

### D-10 credential（PR1、PR2）
- **制約**:
  - bot token は OS keyring だけに置く。設定には Discord 用の参照だけを書き、core 側の adapter だけが解決する。
  - ロック、エントリなし、未対応、取消、失効では停止する。平文 TOML、DB、ファイル fallback、環境変数、agent 経由の入力を認めない。`open_keychain_only` を使い、`open_default` は使わない。
  - 解決した値を伏せ字の既知値に加える。HTTP エラー、provider 入力、ログ、戻り値、永続記録、子プロセスの環境に出さない。
  - Discord 用の HTTP は固定 origin とし、redirect を追わない。timeout と応答サイズの上限を持ち、応答本文をエラーに載せない。
- **根拠**: Q5、ADR 案 §5、計画 B の PR2、`crates/sandbox/src/credential.rs:116-143`。
- **検証**: fake `CredentialStore` で locked と missing が停止になること。平文設定の拒否。token が mock の Authorization header 以外に現れないこと。redirect と過大応答の扱い。

### D-11 配送と wake（PR3）
- **制約**:
  - 通知は storage commit の後に配送する。稼働中の受付には tool batch を閉じてから次の provider request の末尾に追記する。待機中は一つのまとまりにつき一度だけ起こす。
  - 採用前に thread、世代、現在の可視性を再検査する。会話 snapshot と receipt を同じ transaction で確定してから ACK する。重複配送を重複採用しない。
  - 採用時の再検査は、保存済みの識別子と現在の binding・世代・方針で行う。採用の同期区間で外部 HTTP を呼ばない。
  - 自動 wake の対象は、同じ core の稼働中に live な受付だけ。core 再起動後（planned restart を含む）、明示 Stop 後、未起動、終了済みでは、cold restore も新 run の作成もせず、本人の再開まで保留する。回収と受付の起動は別。
  - **ADR 0049 §7（P5）による補足。** 受付の cold wake 禁止は変えない。結果は live な受付にだけ届け、Done・Error・Stop・再起動後は、結果のための復元・cold wake・新 run の作成をせず、本人が受付を再開した後に再照合して届ける。結果の採用は通常新着・発見と同じ上限（1 回 20 件、無人 5 バッチ）を共有する。lead 側の保留・無人提示の上限は別に持つ（0049 §7.4）。
  - 保留数と自動 wake 回数に上限を置く。外部の新着では上限を解除しない。
  - 既存の lane、PR、リマインドの配送と wake 予算を変えない。
- **根拠**: Q1、ADR 案 §2-4・§2-5、計画 B の PR3（HTTP を使わない）、`crates/runtime/src/lane_delivery/harness.rs:178-255`。
- **検証**:
  - 二つの transaction の直前と直後の crash、重複配送、送達直前の block・ignore・再割当、Stop。
  - core 再起動と planned restart の後に自動で起きないこと、本人の再開後に採用されること。
  - 上限到達。上限値と解除条件が ADR に記録され、テストがその値を使うこと。
  - lane、PR、リマインドとの同時配送。

### D-12 初版の範囲（全 PR）
- **制約**:
  - 1 project に 1 guild の通常テキストチャンネルと 1 受付 thread。DM、Discord thread、別チャンネルには接続しない。
  - 対象は人間の新規投稿と返信。自 bot、他 bot、webhook、システム投稿を除く。
  - Gateway、常駐中継、編集・削除イベントの追跡、履歴ミラー、moderation、Discord thread の購読選択、他チャット、GitHub 連携を入れない。汎用 chat tool や plugin registry を作らない。
  - bot に求める権限は、対象チャンネルの `VIEW_CHANNEL`、`READ_MESSAGE_HISTORY`、`SEND_MESSAGES` だけ。
- **根拠**: 要件の制約（過剰設計をしない、初版外の列挙）、ADR 案 §1・§6、docs 骨子 2。
- **検証**: 各 PR の差分で範囲外の型、tool、設定が増えていないこと。mock で除外対象が通知されないこと。docs の権限の記載。

### D-13 本文の開示（PR2、PR3、PR5、docs）
- **制約**:
  - 受信キュー、通知、ログに投稿本文を保存しない。検出用の応答に本文があっても捨てる。
  - `MESSAGE_CONTENT` は、告知済みの専用チャンネルで本人が明示的に有効化して使う。告知と明示確認がない、または必要な許可がないと分かった場合は、連携を有効として動かさない。
  - mention 限定に黙って切り替えない。空の本文を「発言なし」「無視してよい」と解釈しない。
  - read した抜粋が ToolResult と provider 入力に残ることを、docs と有効化時の確認で本人に示す。開示条件の自動判定と強制、開示後の遡及削除は初版で実装しない。
  - 審査閾値や適用日をコード、ADR、docs に固定しない。
- **根拠**: Q6、ADR 案 §5、docs 骨子 1・2。
- **検証**: intent 不足と空本文の fixture。保存データとログの検査。確認のない binding が有効にならないこと。

### D-14 既存機能との分離（全 PR）
- **制約**: Discord を lane、team、リマインドとして実装しない。リマインドの仕組みを変更も流用もしない。Discord の受信で lane 台帳、リマインド記録、GitHub 投稿を作らない。ADR 0011 の Issue 投稿方針と承認記録を変更も流用もしない。
  - **ADR 0049 §7（P5）による補足。** P5 の候補・結果の配送自身は、lane 記録・Report・lane wake guard・リマインド・PR 記録・通常の親子メッセージ記録（mailbox、sent record、配送イベント）を作らない。作るのは宛先配送行（宛先・Stop・epoch・復元 episode）と、候補・結果・受領の記録だけである。実作業で lead が開く正規の lane は別で、本項の対象外。
- **根拠**: ADR 案 §4・§6、前回の D-14。
- **検証**: Discord の受信と返信の後、lane 台帳、リマインド記録、Issue 投稿の記録が増えていないこと。

### D-15 PR 構成と検証環境（全 PR）
- **制約**:
  - 順序は PR1、次に PR2 と PR3（並列可）、PR4、PR5。PR5 まで本番 bootstrap から接続もポーリングも起動しない。
  - 本番の tool registry、schema、順序を編集するのは PR5 だけ。
  - 各 PR は実 Discord、実 token、実 provider、開発者の keyring なしで検証できる。Discord の接続先を差し替える手段はテスト用ビルドに限り、設定、環境変数、CLI からは変えられない。
  - 新規依存は `workbench-host` への `reqwest`（workspace に既存）だけ。Discord SDK、Gateway client、別の HTTP・keyring crate を足さない。
  - 実 bot の導入手順は `docs/discord.md` に書く。実 token を含む例と、実 Discord を使う CI 手順を置かない。
  - 新しい保存形式に下位互換や移行層を足さない。
- **根拠**: 要件（PR 分割、モックと契約テスト、依存最小、docs）、計画 B・C、AGENTS.md の Compatibility policy。
- **検証**: 各 PR の差分と `Cargo.toml`。mock 以外への通信がゼロであること。

今回新たに具体化したのは、Q3/Q7 以外では、受付の厳密な二工具への限定、初期送信上限、確認待ちをアイドル保持から分離する方法である。**今回判定：承認、追加条件なし／日付：2026-12-03／Reviewer run：`run-01m8xsn67vjeght33g8vez6e7c`。**

参照：[Discord Message / REST](https://docs.discord.com/developers/resources/message) · [Guild Member](https://docs.discord.com/developers/resources/guild#get-guild-member) · [Rate Limits](https://docs.discord.com/developers/topics/rate-limits) · [Privileged Intents](https://docs.discord.com/developers/events/gateway#privileged-intents) · [Permissions](https://docs.discord.com/developers/topics/permissions) · [Developer Policy](https://support-dev.discord.com/hc/en-us/articles/8563934450327-Discord-Developer-Policy) · [Developer Terms](https://support-dev.discord.com/hc/en-us/articles/8562894815383-Discord-Developer-Terms-of-Service)。

Phase 2 の接続先・公開 thread・moderation の範囲は、[ADR 0049](0049-project-discord-multi-source-intake.md) により置き換える。作業の引継ぎ（受付から本人指定の lead への候補の配送と結果の記録）と、結果返信の公開文（D-03）の扱いは、同 ADR §7 による。
