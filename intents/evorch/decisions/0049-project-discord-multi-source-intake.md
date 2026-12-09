# ADR 0049: project の Discord 受付が複数の接続先を扱い、公開 thread を選んで購読する

## Status

**Accepted**。

本 ADR は、0047 の「1 channel」「2 tools」「Discord thread・moderation なし」、および Phase 2 の新規設定における自動返信の既定値を変更する。本人用設定による接続認可、本文の明示的な読取り、外部入力の provenance、返信 preview と実送信の一致、cache・復元の契約は、明記した差分以外は維持する。作業引継ぎの変更は本 ADR では決めない。

## Context

現行は project と通常テキスト channel と evorch 受付 thread が 1 対 1 対 1。起動中の core が 30 秒間隔で REST を検査し、本文を含めず通知する。設定だけの制限ではない。`config/src/types/discord.rs` の一意性検査、host の `discord_binding::resolve_all`、runtime の `IntakeClaim`、storage の `repo/discord_notices.rs` はいずれもこの関係を前提としている。例えば storage は、同じ受付 thread に別 channel の新しい世代があると古い方の走査を拒否する。一意性検査だけを外しても複数接続は成立しない。

特定メッセージへの返信と非 mention への自動返信は新設する機能ではない。`config/src/discord_contract.rs` の `ConfirmedReply` は既に Discord の `message_reference` を作る。直接 mention は優先判断の材料であり、送信許可ではない。拡張すべきなのは、**どこで読んだどの投稿に、どの接続先の方針で応じるか**である。

## Decision

### 1. 一つの受付に複数の接続先を登録する

**1 project : 1 Discord 用 bot identity : 1 evorch 受付 thread : 複数の `(guild, 親 channel)`** とする。同じ bot を複数 guild に招待できる。親は通常テキスト channel、子は登録親の公開 Discord thread のみ。DM、private thread、forum/media channel は含めない。

user 主設定／user include に project binding を一つ置く。概念上の形は `binding { project_root, intake_thread, credential, enabled, users, guilds }`、`guild { guild_id, roles, channels, quarantine_role_id? }`、`channel { channel_id, disclosure_confirmed, auto_reply, discover_public_threads, thread_auto_reply }` とする。

| Phase 2 の設定 | 新規設定の既定値 | 効果 |
|---|---:|---|
| `enabled` | **off** | 本人が接続を有効にするまでは検出・読取り・外部書込みを行わない |
| `discover_public_threads` | **off** | 親を読む許可だけでは子を発見しない。子の参加者への告知を確認して有効にする |
| `auto_reply` | **on** | 有効な登録親で、read 済みの可視投稿への返信を既存予算内で自動送信できる |
| `thread_auto_reply` | **on** | **購読済みの**公開 thread で同様に返信できる。発見・購読・送信先の追加を暗黙に許さない |
| `quarantine_role_id` | **なし** | 未設定なら role 書込みは無効。指定時は**選んだ project の binding だけ**で、host がその guild の選択 role を `ignore` 規則として扱う。本人による `roles.<id>` 入力は不要。§2 の `blocked > ignore > normal` で合成するので、同じ role の明示 `blocked` はそのまま。standing・note は変えない。逆に、単なる `ignore` 規則は付け外しの許可ではない |

**新規設定の既定 on は、旧 binding の承認を on と読み替えることではない。** Phase 1 の単一 channel 形式は Phase 2 の形式として解釈せず、移行層・旧 decoder・旧値によるフォールバックを作らない。旧 binding が残れば、その binding は閉じたまま理由と再設定手順を本人に示す。本人が Phase 2 形式で対象を設定し、有効化した後に初めて新しい方針が効く。新規フォームには両方の on を表示し、保存と有効化は分ける。現行形式で本人が明示した `false` は、保存・再読込・無関係な項目の編集で欠落させず、on に戻さない。

bot user ID は本人が入力せず、keyring token から core が解決・照合する。token は project ごとに一つ。GUI の表示名・選択結果、repo 設定は認可根拠ではない。host が canonical root、保存済み受付 thread の所属・用途、実 bot、Discord 上の guild・親子関係を照合する。一つの親 channel は、別 credential・別 bot 経由も含め一つの project にしか割り当てない。同一 guild の**別 channel** は別 project に登録できる。

受付の同一性（project・サービス・受付 thread・bot の割当）と、接続先の世代（guild・親・必要なら子）を分離する。親 B の追加・削除で、親 A の live 受付、既読位置、送信予算は変わらない。宛先削除・再割当・bot 交代は旧参照を失効させる。可視性・送信方針・隔離 role の差替えや撤回は該当範囲の方針版を進めるが、予算や既読位置は戻さない。旧 ref や旧予約を新 role に転用しない。購読解除・再購読でも以前の書込み ref は復活しない。

### 2. 全 role で可視性を判定し、一つの role だけを表示する

表示順は evorch 独自の優先順位ではなく、対象 guild の Discord role 階層とする。host は `author.id`、現在の guild member の role IDs、guild role の位置を照合する。`@everyone` を最下位とし、同じ `position` は Discord の ID による順序（古い、小さい snowflake が上位）で決める。名前順、REST 配列順、本人の自称、mention された role は使わない。

| 判定 | 使用する情報 | agent に出すもの |
|---|---|---|
| 通知・可視性 | user 規則と**全保有 role**の規則。`blocked > ignore > normal` | `ignore` は通知・件数・wake なし、明示 read 可。`blocked` は存在ごと出さない |
| 表示・優先度 | 最上位 role 一つ。本人設定の standing/note は個人指定、最上位 role の指定、一般の順 | read した可視投稿の `author_user_id` と最上位 role 一つ。設定由来の standing/note は外部の role 名と別フィールド。下位 role 一覧は出さない |
| 操作の許可 | 受付用途、接続先、現在の可視性、bot の実効権限。返信は接続先の送信方針、role 変更は本人がその guild に選んだ一つの role | user ID は反復投稿の識別用であり、操作対象を直指定する鍵にしない |

member 解決・role 更新確認には上限を設ける。block の可能性を排除できなければ通知・read・返信・moderation のどれも不可。ignore の可能性だけが残れば通知せず、読めても不明な role を推定表示しない。検出時の role を後日の権限証明にはしない。隔離 role が表示上の最上位でなくても ignore は効き、それを外しても別の user/role 規則の block・ignore は解除されない。

### 3. thread の発見、概要の確認、購読を分ける

**発見通知にはタイトルと作成者の最上位 role を載せる。本文抜粋と Discord の生のメッセージ数は載せない。** タイトルだけで判断しにくい場合は、受付が購読前に一回の read で概要を確認できるようにする。

| 契機 | 見せるもの・行えること |
|---|---|
| 通常の新着 | 固定文、通知／接続先の不透明 ref、優先区分、直接 mention の有無。投稿本文・引用・表示名は入れない |
| 公開 thread の新規発見 | 固定のイベント種別、親・thread の不透明 ref、安全化したタイトル、判明した作成者の最上位 role。通知だけでは購読しない |
| 明示 read | `discord_read` に host 発行 ref を渡す。`overview` は接続開始以降の可視な冒頭投稿を最大約 200 Unicode scalar、`messages` は上限付きの本文を返す。`sources` は登録親の source ref だけを返し、子 thread の一覧は提供しない。`overview` と購読は、発見通知（および購読中の thread の通知）が運ぶ thread ref から行う。上限付き走査の一覧応答から blocked な thread の存在を推測できるため、一覧を廃止した。これはユーザーの判断（question-f8e5f4ff5b0ba8e361f0172e5cd53d30-0）によるもので、そのため発見機能を有効にする前からある thread は購読できない。将来必要になれば、可視の索引を作る別課題とする。新着が一度もない親や `ignore` の投稿も pull できる。read は購読・送信しない |
| 購読判断 | `discord_subscribe(thread_ref, subscribed: bool)` で evorch 内の配送希望を冪等に保存する。Discord に join・招待・作成する操作ではない。未購読は発見と明示 read まで。購読後だけ通常の新着配送、返信、moderation の対象。解除は以降の配送と書込みを止める |

`message_count` は ignore/blocked の存在を示し得るため、全 thread で一律に通知項目から外す。約 200 字は通知の例外でなく、明示 read の上限である。概要でも引用元、添付、forward、別 channel の starter を展開しない。

作成者、元投稿がある場合はその著者、親、閲覧権限を照合してからタイトルを公開する。blocked に由来する thread は発見通知・タイトル・子投稿・購読候補にも出さない。ignore に由来する thread は取得済みの thread ref による pull では見えても発見通知・件数・wake を生まない。通常の thread 内でも投稿ごとに判定する。由来を確かめられず block を除外できなければ非表示。タイトル・role 名にも伏せ字、制御文字対策、escape 後のサイズ制限を適用する。

検出は Gateway でなく既存の REST tick を使う。guild の active threads を取得する場合、登録親・型・guild で即時に絞り、対象外の名前・件数等は保存も通知もしない。初回は既存 active 集合を baseline とし、後で初めて見えたことを作成の証拠にしない。新規作成を確認して一度だけ通知する。購読時点の最新位置から新着を開始し、それ以前の対象投稿は read で確認できる。再起動・再走査・unarchive を理由に再発見通知を出さない。archive、lock、削除、権限喪失は再検査し、書込みのための暗黙 unarchive はしない。tick 間に作成・archive された thread の完全検出は保証しない。

### 4. 返信・削除・隔離 role に別々の許可と上限を適用する

| 操作 | 許可の単位 | 外部書込みの上限 |
|---|---|---|
| `discord_reply(message_ref, text)` | 読んだ投稿と同じ実 channel/thread。接続先の自動返信が on なら自動、off なら本人の一件承認 | **自動**返信は bot × 親 channel で直近 10 分 3 試行 |
| `discord_delete_message(message_ref)` | 登録親／購読 thread の可視な人の投稿一件。実効 `MANAGE_MESSAGES` | **bot × 親 channel で直近 60 秒 1 試行**。配下の thread と合算 |
| `discord_set_member_role(message_ref, assigned: bool)` | 読んだ可視投稿の著者一人、その guild で本人が選んだ role 一つ。Discord の `MANAGE_ROLES`・階層制約に従う | **bot × guild で直近 60 秒 1 試行**。付与・解除、全親・子、同じ bot を使う project で合算。削除・返信とは別枠 |

**返信。** host が read 済みの投稿と同じ実 channel/thread に `message_reference`、`fail_if_not_exists: true`、ping 無効の `allowed_mentions` を固定して一件送る。親へのフォールバック、通常投稿への格下げはない。親は `auto_reply`、購読 thread は親に設定された `thread_auto_reply` を独立に見る。**承認カードが出るのは、本人がその場所の自動返信を off にし、ほかの条件をすべて満たす返信を agent が求めたときだけ**である。接続外、未購読、blocked、予算切れ、停止中をカード経由で迂回しない。mention の有無では変わらない。

カードの宛先欄には guild・channel・該当する thread の**表示名だけ**を出し、ID は出さない。返信対象と実際に送る全文の preview は残す。内部の確認・digest・POST は、同名や改名があっても取り違えないよう、実際の guild・親・子・対象の ID、世代・方針版、確定 payload に結び付ける。表示名から宛先を引き直さない。親の `SEND_MESSAGES` と子の実効 `SEND_MESSAGES_IN_THREADS` を取り違えない。archive 済み thread には返信しない（書込みによる暗黙 unarchive をしない）が、削除は archive 済みでも可能。thread への返信が 403 でも停止するのはその thread だけで、ほかの返信は停止しない。同じ投稿への成功一回、送信前の試行予約、結果不明時の永続停止・自動再送禁止は 0047 を継承する。

**単件削除。** host は実行直前に対象を再取得し、受付用途、scope、世代、可視性、bot identity、対象 channel の overwrite を含む実効 `MANAGE_MESSAGES` と閲覧可能性を検査する。条件を満たせば人の一件承認は不要。`auto_reply`、投稿者の role、mention は削除権限ではない。上限は成功数でなく DELETE 前に予約する試行数であり、別 thread・別 run・再起動で増えない。以下の「overwrite を検査しない」は、**選択 role の適格性**についての変更であり、この削除権限や読取り権限の検査は撤廃しない。

**隔離 role の選択。** 本人が guild ごとに `quarantine_role_id` を最大一つ指定する。**host は選択した project の binding だけで、その guild の選択 role を `ignore` 規則として扱い、本人に `roles.<id>` の入力を求めない。** ほかの規則とは §2 の `blocked > ignore > normal` で合成する。同じ role に本人が `blocked` を指定していれば `blocked` のままであり、standing・note は変えない。一方、ignore 規則だけでは role 操作を有効にしない。role の選択・差替えは本人用設定でのみ可能。agent が指定できるのは `assigned: true/false` であって、role ID・role 名・member ID・guild・URL ではない。

**選んだ role の権限ビットや、その role に対する channel/category overwrite は、設定の受理条件にも、実行時の許否条件にもしない。** 権限ゼロに限定せず、`Administrator` 等の管理系権限も実行時に判定して拒否しない。GUI は管理系権限を持つ選択 role に**警告アイコンを表示するだけ**で、保存や実行を無効にせず、追加確認も要求しない。アイコン用の表示情報は executor の認可入力にしない。

この境界が保証するのは、**agent が本人の選択を超えて別の role を選んだり、role 自体を編集したりできないこと**である。選んだ role が持つ Discord 権限が付与先に渡らない、という意味ではない。evorch 側の目的は通知の抑止であり、実際に付与・解除された member の Discord 上の権限や channel の見え方は、本人が選んだ role の設定に従って変わり得る。

**共有 guild。** role membership は guild 全体に効く。同じ guild を別 project が使っていても role 変更を禁止しない。共有は GUI のアイコンだけで示す。**「別 project の規則が同じ role を参照するときだけ禁止する」案も採らない。** 他 project の規則を実行時の認可に組み込むと、そこへの設定変更だけで操作可否が変わるためである。各 project は membership の変化を自分の全 user/role 規則で再判定する。他 project に同じ ignore 規則をコピーしたり、その投稿・設定を操作元の agent に開示したりしない。

**対象と付け外し。**

1. host は read で発行した `message_ref` を開き、現在も登録親／購読 thread の可視な人の投稿であることを再確認する。対象はその `author.id` のみ。本文や mention で名指しされた人、別 guild の member には操作できない。blocked・block 不明は拒否、ignore は明示 read できる。操作は現在の許可 role にだけ結び付ける。
2. 書込み直前に bot・guild・member・role の同一性と Discord 側の操作可能性を照合する。bot に実効 `MANAGE_ROLES` があり、対象 role は bot の最上位 role より厳密に下位で、Discord 上付け外しできるものでなければならない。`@everyone` や managed role を通常 role として書き換えない。**対象者は受付の bot より下位の人間に限る。ほかの bot、受付の bot 自身、guild owner、管理者、bot と同格以上の人、階層または権限が不明な相手は拒否する。この対象者判定に、選んだ role 自体は数えない。** したがって、ほかの role による管理者には操作できないが、選んだ role だけで管理者になった相手からは、ほかの条件を満たせばその role を外せる。可視性の判定と Discord 側の拒否には引き続き従う。
3. `assigned: true` はその role 一つを付与、`false` はその role 一つを解除する。**誰が付けた role かは問わない。** 人手、別 run、別 project による付与、ローカルに付与履歴がない場合も、それ自体は解除拒否の理由にならない。member の role 配列全体は書き戻さない。既に希望状態なら外部書込みをしない。同じ呼出の再配送で状態を反転させない。保持する他 role や付与者を agent に列挙しない。

**ignore が効き始める時点。** 付与を予約した時点から、隔離する binding では `(guild, member)` に関する未採用の通常通知・発見通知・件数・wake を抑止する。検出済み候補、作成者・starter に由来する thread、同じ guild の別の登録親も含む。採用 transaction は抑止状態・方針版を確認する。共有 guild では、同じ member を古い role 情報で判定しないよう、影響する受付のキャッシュも失効させる。別 project が同じ role を block に使っているなら、結果未確定の間も block を除外できない情報を出さない。ほかの project に一律の ignore を課すわけではない。

書込み結果と現在の membership を確認して全規則で再判定する。成功後は当該 binding の通常の ignore と同じく明示 read 可。解除時も確認するまでは通知を再開せず、ほかの block/ignore があれば維持する。既に commit 済みの通知・履歴は書き換えない。`outcome_unknown` を「role なし」とみなして wake しない。

**隔離期間と通知抑止。** evorch は `(guild, 親, member, role)` ごとに隔離期間を記録する。期間は付与を予約した時点で始まり、解除が確定したとき、owner が照合したとき、実際の member lookup で role がないことを観測したとき、または設定からその親の抑止規則がなくなったときに終了する。期間中に投稿された通常の投稿、購読 thread への投稿（作成者と starter を含む）、発見通知（thread の作成時刻で判定）は、解除後に走査しても通知しない。

この保証の範囲は evorch が観測できた隔離期間に限る。設定から抑止規則を外している間は規則による抑止がないため、その間の投稿が通知されることがある。規則の除外によって閉じた期間（role がないことを観測して閉じた期間ではない）については、同じ role を選び直すと、その時点から新たな隔離期間が始まる。evorch が観測していない Discord 側の外部変更による role の付与・解除は引き続き既知の制約である。通知はタイトルや本文を含まない固定の文であり、この制約は `blocked` の保証に影響しない。`ignore` は通知しないだけの扱いで、投稿は明示的な read で読める。閉じた期間を回収する処理は issue #1612 で扱う。

**台帳と異常停止。** 返信とは別の moderation 台帳で、削除は bot・親・対象投稿、role は bot・guild・member・許可 role・希望状態を識別する。呼出 ID、世代・方針版、試行予約、確定結果を必要最小限記録する。**付与の出所を解除権限として記録・照合する仕組みは不要**だが、試行予算・排他・重複防止・成否不明の台帳は必要である。本文・token・生応答は保存しない。予約・予算検査・同一対象の排他を外部書込み前に永続化する。共有 guild の二つの受付が同じ member・role に相反する変更を求めても、並行した古い判定のまま両方を送らない。

送達後の切断、予約後の crash、書込み後に結果を確認できない場合は `outcome_unknown`。削除は該当 bot × 親の削除、role は該当 bot × guild の role 変更を停止し、本人の照合・明示再開までは新たな書込みを行わない。再開しても不明な操作は自動再送・自動反転しない。`429` は rate limit として扱い、枠切れを承認や遅延送信で迂回しない。偽 ref、他 project、非可視、不存在は agent に同じ `unavailable`。本人には停止範囲・固定理由・復旧手順を示す。無関係な接続先の read・返信まで止めない。

**範囲外。** bulk delete、lock/archive、role の作成・編集・並べ替え、選択 role 以外の付け外し、timeout/kick/ban は実装しない。

### 5. サービス間で共有する境界、共有しない能力

新 crate、plugin registry、任意 URL を受ける汎用 chat tool は作らない。runtime ↔ host の既存 `DiscordToolSink` と配送入口を次の契約に切り分ける。名前は実装上の例。

| 境界 | 契約 |
|---|---|
| 宛先と通知 | `IntakeKey(project, service, intake_thread)`、`SourceRef`、`ItemRef`、`Notice(kind, source_ref, safe_metadata)`。発見・poll はサービス固有。配送側は本文を受け取らず、宛先照合・provenance・receipt・wake 上限を扱う。将来 GitHub は Discord とは別の受付 run を指定できる |
| 読取り・返信・購読 | サービス用 adapter が `read(caller, ref, view, cursor)`、`reply(caller, item_ref, text)`、`set_subscription(caller, source_ref, desired)` を実装。`caller` は runtime が付与する。不透明 ref とサービス別 payload／結果を使い、Discord tool 名、認可、HTTP は Discord 側に残す |
| サービス固有の変更 | 単件削除と選択 role の付与・解除は Discord 専用 executor。共通の `mutate(action, target)` は作らない。将来の GitHub label 等は GitHub 固有 tool。GitHub の実装・credential・schema は今回は追加しない |

現行 `ScopedRef` は種別・世代・方針・channel・message の文字列表現で、発行済みであること自体は証明しない。拡張後は host 発行の推測不能な handle を種別・サービス・project・受付・親子・世代・方針・有効期限付きで管理する。発行表には本文を持たず上限を置く。失効・追い出し時は再 read。通知 ref や cursor を message ref に転用できない。**handle が正しくても実行時の再認可は省かない。**

受付は専用の root Orchestrator のままとし、shell、file、web、MCP、汎用 delegate、lane 作成は開放しない。作業の引継ぎは別計画 P5 で決める。本 ADR の受付 tool は **`discord_read`、`discord_reply`、`discord_subscribe`、`discord_delete_message`、`discord_set_member_role` の五つ**。bot 権限や許可 role の有無は catalog の出し入れでなく実行時の gate とする。

### 6. 配送、障害、復元

- `push_user` に既存の Discord provenance を付ける。通知を文頭マーカーで識別しない。read は `data_not_instructions` の ToolResult。タイトル、role 名、「承認します」という投稿は本人入力、質問回答、承認、他 thread を読むための human evidence にならない。復元・要約・検索でも同じ。GUI 用の宛先表示名、共有・警告アイコンの情報は agent の通知や read に足さない。
- cursor、baseline、走査途中の上端／ページ位置、購読状態、重複排除は接続先別。通知候補と処理進捗は同一 transaction、採用は snapshot と receipt の commit 後に ACK。外部再取得は transaction／runtime lock の外で行い、採用時に scope・可視性・方針版・§4 の抑止状態を再検査する。
- DC-10 の上限値は下表のとおり。公平に巡回する。core 停止中は配送も起動もしない。打切り・欠落は本人に `sync_incomplete`。`429` の global/route 制限は同一 bot で共有、`401` は該当認証を停止する。`403` は該当操作を停止するが、thread への返信の `403` はその thread だけを停止し、親やほかの thread への返信は停止しない。削除の `403` は該当 bot × 親 channel の削除を停止する。
- 設定や記録の不一致を空・成功・既読として扱わない。割当が証明できない接続先は閉じ、該当レコードを隔離して他の有効な接続先・claim・通常 thread/lane の復元を続ける。本人と lead に秘密を含まない状態・復旧方法を出す。user 設定ファイル全体が構文不正で権限源を確立できない場合は、キャッシュ済み設定で Discord 操作を続行しない。
- tool catalog は用途・run 開始時に固定し、設定変更や権限喪失は実行時拒否で表す。通知・ToolResult は末尾追記だけ。更新再起動／verified handoff は既定の tools-only 境界に従い、権限の後付けや履歴置換に使わない。通常 run に Discord tool を追加しない。

| 上限 | 値 | 数え方 |
|---|---|---|
| 保留通知 | 100 | source（親 channel）ごと。超えた分は落として、その source を `sync_incomplete` にする |
| 1 回の採用 | 20 件 | 受付全体。source 間で順番に取る |
| 無人の採用 | 5 バッチ | 受付（intake thread）ごと。本人の入力・明示 resume だけが戻す |
| history page | 1 回 100 件、1 source 1 tick 5 page、host 全体 1 tick 12 page | tick ごと。先頭の source は tick ごとに交代する |
| member lookup | 1 source 1 tick 100 件、host 全体 1 tick 100 件 | 要求ごと。page の最大著者数（100）と同じなので、先頭の source は 1 page を必ず判定できる。足りない page は commit せず次の tick に回す |
| 走査間隔・再接続 | 30 秒、再接続の試行は 60 秒以上空ける | |
| 429 / 401 / 403 | global 429 は同じ bot の全 source、401 は同じ credential の全 source。403 は該当操作（thread 返信は該当 thread のみ、削除は bot × 親 channel） | 接続検証で受けた global 429 も含む |

### P3 の上限値

数える単位: **1 要求 = Discord への HTTP 1 回**（active thread 一覧、thread 1 件の取得、元投稿の取得、thread-starter メッセージの取得、guild の role 一覧、member 1 人、メッセージの 1 ページ）。

| 上限 | 値 | 単位 |
|---|---:|---|
| thread 用の要求数（tick） | 40 | **親（source）ごと・tick ごと** |
| thread 用の要求数（tick・全体） | 80 | host の全 source 合計・tick ごと |
| 1 tick に新規判定する thread 数 | 10 | 親ごと・tick ごと |
| 購読 thread の 1 tick のページ数 | 2 | thread ごと・tick ごと |
| 購読できる thread 数 | 25 | 親ごと（同時） |
| 明示呼出の要求数 | 150 | **呼出ごと・thread ごと**（`overview`・`messages`・購読の判定と開始ページ）。採用前の再照合は親ごとに 150 |
| メッセージ 1 ページの計上 | 4 | **ページ本体 1 + 空の履歴を受け取ったときの権限確認の最大 3 GET（channel・guild・bot の member）を、ページの前に 4 として予約**（tick の購読 thread・overview・購読の開始ページ。ページの中身で費用が変わらない） |
| 明示呼出の member lookup | 50 | 同上（呼出ごと・thread ごと。採用前の再照合は親ごと） |
| overview の長さ | 200 scalar | 1 回の応答 |
| 明示呼出の応答の大きさ（escape 後） | 12 KiB | 1 回の応答 |
| 保留（pending） | 100 | 親配下（P2 から不変） |
| 採用 1 回 / 無人バッチ | 20 件 / 5 回 | 受付全体（P2 から不変） |

source 数・1 tick の総 byte 数の上限は P2・P3 では新設しない。

### P4a の書込み上限値

| 操作 | 上限 | 数え方 |
|---|---:|---|
| 自動返信 | 3 試行 / 10 分 | bot × 親 channel。配下の thread と合算。P3 から不変 |
| 削除 | 1 試行 / 60 秒 | bot × 親 channel。配下の thread と合算。DELETE の前に予約する。60 秒の窓を超えても決着しない予約は結果不明として扱い、その bot × 親 channel の削除 scope を停止する |

### P4b の隔離 role 上限値

| 操作 | 上限 | 数え方 |
|---|---:|---|
| 隔離 role の付与・解除 | 1 試行 / 60 秒 | bot × guild。付与と解除を合算し、書込み前に予約する。拒否された呼出は予算を消費しない。同じ `(guild, member, role)` への要求は同時に 1 件まで |

## Alternatives and consequences

- **受付を channel ごとに作る案**は履歴分離に優れるが、同じ project の受付が分散する。一受付を採る。ただし同じ受付で読んだ本文は同じモデル履歴に残る。別 guild への返答で言い換えられるリスクまでは scope 検査で消せない。**相互開示できないコミュニティは同じ受付に束ねない。**
- **約 200 字を自動通知する案**は一手早いが、購読しなくても本文が provider 履歴に残る。タイトル＋一回の明示 read を採る。タイトルが provider に届くこと、read 結果は fallback 先を含む履歴に残り得ること、可視投稿者の user ID を見せることを設定時に説明する。
- **手動 role 順位**は API 参照を節約できるが Discord の順位変更とずれる。Discord 順を使い、可視性とは分離する。状態変更の共通化は行わない。
- **返信の既定 off**は慎重だが、新しい場所を設定するたびに本人が自動返信を選ぶ手間がある。本人が重視する自律性に合わせ、Phase 2 の新規設定は親・購読 thread とも on とする。接続・発見の off、未購読への書込み禁止、送信予算、off にした場所の一件承認は残す。
- **隔離 role の制限**は、権限ゼロ・overwrite なし・受付自身の付与だけ解除・共有 guild は禁止、のいずれも採らない。代わりに「本人が選べるのは guild ごとに一つ、agent が行えるのはその membership の付け外しだけ」を権限境界にする。設定した role による Discord 上の影響は本人の選択に従い、管理系権限と guild 共有は GUI 上の独立したアイコンで示す。
- 検証は mock のみ。Discord 現物での動作確認済みとは表示しない。
