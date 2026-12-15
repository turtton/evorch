# ADR 0049: project の Discord 受付が複数の接続先を扱い、公開 thread を選んで購読する

## Status

**Accepted**。

本 ADR は、0047 の「1 channel」「2 tools」「Discord thread・moderation なし」、および Phase 2 の新規設定における自動返信の既定値を変更する。本人用設定による接続認可、本文の明示的な読取り、外部入力の provenance、返信 preview と実送信の一致、cache・復元の契約は、明記した差分以外は維持する。作業引継ぎ（P5。受付から本人指定の lead への候補の配送と、受付への結果の記録）は §7 で決める。これは 0047 §1 の「本人が通常の evorch thread に依頼し直す」経路を、`lead_thread` を設定した場合に限って補うもので、未設定時の動作は変えない。§7 の公開（設定・tool・`send` の説明）は P6 で一括して行い、P5a〜P5c では本番の設定・catalog・System・client との wire を切り替えない。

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

受付は専用の root Orchestrator のままとし、shell、file、web、MCP、汎用 delegate、lane 作成は開放しない。作業の引継ぎは §7 で決める。本 ADR の受付 tool は **`discord_read`、`discord_reply`、`discord_subscribe`、`discord_delete_message`、`discord_set_member_role` の五つ**に、P6 で公開する **`intake_propose_work`（§7）を加えた六つ**。戻りのための七番目の tool は作らない。bot 権限や許可 role の有無は catalog の出し入れでなく実行時の gate とする。

### 6. 配送、障害、復元

- `push_user` に既存の Discord provenance を付ける。通知を文頭マーカーで識別しない。read は `data_not_instructions` の ToolResult。タイトル、role 名、「承認します」という投稿は本人入力、質問回答、承認、他 thread を読むための human evidence にならない。復元・要約・検索でも同じ。GUI 用の宛先表示名、共有・警告アイコンの情報は agent の通知や read に足さない。
- cursor、baseline、走査途中の上端／ページ位置、購読状態、重複排除は接続先別。通知候補と処理進捗は同一 transaction、採用は snapshot と receipt の commit 後に ACK。外部再取得は transaction／runtime lock の外で行い、採用時に scope・可視性・方針版・§4 の抑止状態を再検査する。
- DC-10 の上限値は下表のとおり。公平に巡回する。core 停止中は配送も起動もしない。打切り・欠落は本人に `sync_incomplete`。`429` の global/route 制限は同一 bot で共有、`401` は該当認証を停止する。`403` は該当操作を停止するが、thread への返信の `403` はその thread だけを停止し、親やほかの thread への返信は停止しない。削除の `403` は該当 bot × 親 channel の削除を停止する。
- 設定や記録の不一致を空・成功・既読として扱わない。割当が証明できない接続先は閉じ、該当レコードを隔離して他の有効な接続先・claim・通常 thread/lane の復元を続ける。本人と lead に秘密を含まない状態・復旧方法を出す。user 設定ファイル全体が構文不正で権限源を確立できない場合は、キャッシュ済み設定で Discord 操作を続行しない。
- tool catalog は用途・run 開始時に固定し、設定変更や権限喪失は実行時拒否で表す。通知・ToolResult は末尾追記だけ。更新再起動／verified handoff は既定の tools-only 境界に従い、権限の後付けや履歴置換に使わない。通常 run に Discord tool を追加しない。例外は §7 の P6 で、lane 外の通常会話 root Orchestrator の既存 `send` の**説明**に、候補への返信の用法を静的に記すことだけ（名前・引数の構造・型・必須条件・enum・順序は不変）。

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

### 7. 作業引継ぎ（P5）：受付から本人指定の lead への候補の配送と、受付への結果の記録

本人が確定した事項（`qgroup-6806559aa45f368010696b1f80454f3e` の U-2〜U-5、`qgroup-4c1ff296671f3498355c44bdb8df3b3a` の問 1・2a・2b、`qgroup-5d71f88b1fa10e2ae12db4ede0c3e1dd` の問 3）に従う。本節は新しい ADR・lane 種別・crate・plugin registry を作らない。

#### 7.1 全体像と、lane にしない理由

| 段階 | 誰が何をするか | それだけでは起きないこと |
|---|---|---|
| ① 候補を提案 | 専用の受付が、明示 read 済みの投稿一件を `intake_propose_work(message_ref)` で選ぶ | 作業 run の開始、lane 作成、採用、Discord 返信 |
| ② 判断・作業 | core が本人指定の lead に**本文なし**の候補を届ける。lead は必要なら受付の既読履歴を読み、本人の依頼・方針の範囲で作業する | 外部投稿を本人の指示・承認とすること |
| ③ 状態を返す | 候補を受領した現在の lead が、その候補に `accepted`／`declined`／`completed` のいずれかを記録する。lane で作業した場合も、結果を確認して記録するのは lead | lane・PR の状態からの自動判定、受付への指示、外部送信 |
| ④ 元投稿へ返す | 見送り／完了を受領した受付が元投稿を再読し、返信する場合は自分の言葉で `discord_reply` を使う | 採用時の自動お礼、成否不明の再送、二通目の完了通知 |

- **受付を経由する（問 1）。** lead や lane を受付として扱わず、Discord の credential・tool を渡さない。`discord_tools.rs` の caller 検査と `workbench-host/src/discord/reply.rs` の live 受付検査を維持する。
- **「lane の一つ」は役割として採用し、実装上の lane にはしない。** 受付は `discord_intake.rs::valid_config`・`discord_binding.rs::resolve_binding` により lane 外の専用 root である。`lane_reports.rs::append_lane_agent_report`・`lane_instructions.rs::send_lane_instruction` は managed lane・現 lead・revision を照合して自由文の報告・指示を運ぶ。これを流用すると受付に報告自由文を持ち込み、brief 改訂・停止・detach の許可範囲まで変わる。P5 が必要なのは「この候補を検討してほしい」「この候補は完了」の二方向だけである。
- 再利用するのは宛先の配送排他、pending slot、安全な turn 境界、receipt/ACK だけ。新しい lane 種別、sidebar の擬似 lane、双方向の汎用 mailbox は作らない。

#### 7.2 往路：宛先、候補、lead が本文を知る方法

**宛先。** ADR 0044 の lead は通常 root の役割であり、project ごとに一意の常駐 run ではない。user 主設定／user include の Discord binding に任意の `lead_thread` を一つ置く。**省略時は往復とも off。** 設定時・配送時に host が canonical project、所属、現 root、用途、archive/superseded 状態、履歴の provenance を検証する。対象は、本人が既に始めた同一 project の lane 外の通常会話 root Orchestrator のみ。受付自身、別の受付、setup、worker、child、lane には送らない。直近の GUI タブ、repo 設定、env、tool 引数、Discord の本文から宛先を推定しない。

宛先の変更・解除は route revision を進める。A→B→A でも古い候補・結果・返信用 ref は復活せず、B に転送しない。受付や lead root の同一性を証明できない交代も同様。宛先変更で source 世代・cursor、返信・moderation・無人予算は戻さない。lead が不適格でも適格な受付そのものは継続する。

**候補の発行。** `intake_propose_work(message_ref)` は一引数だけ。宛先・理由・要約は受けず、caller・run・thread・call ID は runtime が付ける。受付自身の完了した `discord_read(messages)` の成功 ToolUse/ToolResult ペアと、実際に返った `messages[]` の要素を確認する。`read.rs::render` はサイズ調整をするため、発行表に handle があるだけでは足りない。本文中に同じ文字列がある場合、artifact 参照だけ、overview・発見通知・別 run の ref、未購読の子はいずれも不適格。

提案時と lead への配送前に、binding、route、世代・方針・購読版、元投稿・著者、親子、子なら creator/starter、全保有 role による現在の `normal`、§4 の隔離予約・抑止期間を照合する。`ignore` は明示 read できても候補の通知・件数・wake を生まない。`blocked`、判定不能、消滅、別 project、偽 ref は同じ `unavailable` で、枠消費なし。適格な発行は `queued`、上限時は `paused`。同じ外部投稿を別 call や再 read で提案しても重複させない。`queued` は配送の予約であり、採用でも作業開始でもない。

**本文の確認（U-2）。** 候補通知は、外部由来を示す固定案内、service、不透明な候補 ID、受付 thread/run、当該 ToolResult への参照・要素位置・照合用 ref のみ。本文・引用・要約・著者・role・タイトル・生の Discord ID・URL は載せない。lead は `thread_read(thread=<受付>, view="messages", around=<結果ref>, before=0, after=0)` で読む。受付への追記で guarded ref が stale なら、同じ受付 run に限定した `thread_grep(kinds=["tool_result"], pattern=<照合用ref>)` の後に `thread_read` し、構造化 `message_ref` が一致する成功結果を探す。見つからなければ「本文確認不能」で終了し、別投稿による代用や再 wake はしない。lead に `discord_read` と Discord の credential は渡さず、読取り結果は信頼しない ToolResult のままとする。

`meta/threads/{visibility,normalize,read}.rs` の ACL は一投稿単位ではない。lead が明示 read すると、対象の本文だけでなく同じ read ページに載った他の投稿も lead の履歴・provider 入力に入り得る。**保証するのは、本文を候補通知・台帳等へ自動複製しないことだけ**であり、受付の既読履歴を同じ project の lead から隔離する保証ではない。この開示範囲は宛先を選ぶ画面と docs で本人に示す。

**採否（U-4）。** lead は見送る、既存依頼の範囲で扱う、本人に確認する、のいずれかを選ぶ。作業や `lane_open` に進めるのは本人が与えた依頼・方針内だけ。lane の brief は lead が書き、投稿を本人の initial prompt に変換しない。受付自身は作業を開始しない。

#### 7.3 復路：結果の記録と `send` の契約（問 3）

現行の `send_message(run_id, message)` は `kind=send` の自由文配送で `reply_to` を持たない。`send(run_id, message, kind?, reply_to?)` は直接の親子間だけを扱い、`steering` は親から子だけ。`kind="reply"` は `shared.sent` の元メッセージと送受信者の向きも照合する。親子制約は live 経路と復元経路（`restore_delivery/authorization.rs`）の両方にある。通常の成功は mailbox への配送と `msg-<number>` の返却だが、P5 の成功は**候補行への状態の commit** であり、受付が停止中でも成功する必要がある。通常の配送関数をそのまま呼ぶことも、親子検査だけを緩めることもこの要件に合わない。

**採用：既存の `send` を、受領済み候補への返信に限って使う。**

```text
send(run_id=<この候補の受付run>, kind="reply",
     reply_to=<この候補ID>, message="completed")
```

1. **委譲ツリーに新しい辺を作らない。** 候補 ID は通常の `msg-<number>`・`file-touch-<number>` と交差しない不透明な名前空間を持ち、往路通知への相関 ID を兼ねる。`meta/messaging.rs` の `send` 入口で、`reply_to` が候補 ID の名前空間に合う呼出を判別し、通常の `deliver`／`send_agent_message` に入る前に結果処理へ分岐する。名前空間に合う呼出は `kind`・`run_id` にかかわらずこの経路だけが扱い、失敗しても通常送信へ回さない。`shared.sent` に架空の親子メッセージを作らない。ID の形は分岐の目印であり権限ではない。
2. **受理する入力は四項目だけ。** `kind` は明示的な `reply`、`reply_to` は実際に受領した候補 ID、`run_id` はその候補の元の受付 run、`message` は ASCII の `accepted`／`declined`／`completed`。理由・宛先の差替え・追加の key・追記や空白のある `message` は受けない。通常の `send` の parser は余分な key を拒否するとは限らないため、P5 の分岐自身が閉じた入力形を検査し、三値以外の `message` を保存・転送・エラー表示しない。
3. **現 lead の受領証を照合する。** runtime の `caller_run_id()`、現在の役割・root・project・route revision、往路の durable receipt、元の受付との対応を照合する。`run_id` は任意の宛先を選ぶ鍵ではない。停止中の受付をロード・復元・起動せずに記録できる。lead 自身の caller・Stop・削除・実行世代の検査は維持する。
4. **不一致は拒否して終了。** 偽候補、旧 route、別 run、fork・lane・child・worker、受付自身、三値以外を拒否する。`send_message`、`kind="send"`、`steering` で受付に送ることもできない。一方、通常の親子が本物の `msg-…` に `"completed"` と返信すれば、それは従来どおりの普通のメッセージで、候補の状態は変わらない。
5. **成功の戻りは `recorded`。** 通常の `AgentMessage`、mailbox、`AgentMessageEvent::Delivered`、親子の自動復元、`wait` の message ACK は作らない。`recorded` は内部に記録した意味であり、受付への配送でも Discord への送信でもない。結果対応の検査（`compaction/sdk_result_correspondence.rs` 等）は、通常の `msg-<number>` と、候補相関・三値・`recorded` の組を**別々に**検証する。通常側は緩めず、架空の `msg-…` を返さない。

現在の `send` の説明は「直接の親子だけ」「成功は message ID」「返信は `wait` で受ける」である。構造を変えなくても、この説明を残したまま別の用法を入れることはしない。P6 で lane 外の通常会話 root Orchestrator の `send` の説明（`reply_to` の説明を含む）に、候補返信の用法と `recorded` の意味を静的に記す。候補固有の ID・呼出例は通知に載せ、接続状態で catalog を出し入れしない。

#### 7.4 結果の状態、wake、予算

**状態遷移。** 往路受領後の未報告 → `accepted`／`declined`／`completed`、`accepted` → `declined`／`completed` を許す。`declined` と `completed` は終端。同じ状態の再登録は冪等で、逆戻り・別の終端への変更は拒否。委譲先や lane は既存経路で lead に報告し、結果を確認した lead が記録する。`completed` は「lead が対応完了と報告した」の意味であり、host が merge・修正内容・リリース・配布を証明したことではない。lane の完了・PR の merge・worker の最終文から host が推測して登録しない。

**結果登録は受付の空き待ちにしない。** 状態の CAS と `(candidate_id, outcome)` をキーとする未配送結果の保存を、同一 writer transaction で行う。**commit したら必ず `recorded`**。未配送結果は候補行に結び付け、親 channel の保留通知 100 件（§6）に算入しない。100 件満杯でも結果は記録し、本人が受付を再開した後に再照合して一度だけ届ける。lead の再試行を前提にしない。結果の登録は lead を起こさず、lead の無人枠も戻さない。

| 条件 | lead への候補（U-3・U-5） | 受付への結果 |
|---|---|---|
| live・実行中 | 同じ root の pending slot へ。tool batch を閉じた境界で追記し、別 run は作らない | `discord_delivery.rs::live_discord_intake` と同じ適格性で、現在の受付だけに安全な境界で追記 |
| 入力待ち・待機中 | 起こす。`wait(all)` 等を返しても候補を `kind:"lane"` や本人入力に偽装せず、二重注入しない。承認・質問待ちは解決しない | live な入力待ちは起こす。結果は lead agent の作業状態で指示ではない |
| Done・Error | 同じ core で本人が同じ現 root に入力／明示 Resume 済みで、以後 Stop・交代なしの場合に限り、Done／回復可能な Error を `restore_root` → `wake_chat` の automatic 経路で一度復帰。`ChatResumeRequired`、副作用不明、回復不能なら保留 | 起こさず保留。結果を使った cold restore、新規 root の生成はしない |
| Stop、archive、未開始、再起動直後 | 起こさない。Stop 解除・unarchive なし。再起動後は本人が指定 lead に入力／明示 Resume するまで保留。受付だけ再開しても lead を起こさない | 0047 D-11 どおり cold wake なし。本人が適格な受付を再開した後に再照合。通常着信を結果扱いして起こさない |
| 無人上限 | project 合算で保留 5 件、本人介入間の無人提示 5 件、1 回 1 候補。wake／提示前に候補 ID・介入 epoch で永続予約。他の source が起こした lead に提示しても消費。解除は指定 lead への本人入力／明示 Resume だけ | 通常新着・発見と採用枠を共有し、受付全体で 1 回 20 件、本人介入間 5 バッチ（§6 と同じ guard を同じ transaction で更新）。結果のみも 1 バッチ、混在も全体で 1 バッチ。解除は受付への本人入力／明示 Resume だけ |

状態報告・候補受領・作業完了は本人介入にならない。child の auto-wake、lane の無進展枠・spawn credit、PR の wake・auto-fix、reminder の予算と相殺・共用しない。受付への入力で lead の枠は戻らず、逆もない。往路予約後の crash で wake 済みか不明なら、枠を戻して再 wake せず本人の再開を待つ。

**外部再取得は配送の排他区間の外。** 往路・復路とも、binding、元投稿、現在の可視性、購読、隔離予約・抑止、route を再照合する。`ignore`／`blocked`／判定不能は提示・件数・wake なし。抑止された未採用項目を解除後に遅延新着にしない。照合が**一時的に**判定不能（HTTP 失敗、429、要求数上限）だった結果は、抑止と区別して未配送のまま残し、次の機会に照合し直す。HTTP は宛先 flight、pending slot、`stop_restore_gate`、writer transaction のすべての外で行い、flight 内は保存済みの版・予約・抑止・Stop の照合だけとする。Discord が無応答でも同じ lead 宛ての lane・PR・reminder は配送できる。

**履歴の由来を検証できない root は配送前に除外する。** `run_store.rs::discord_notice_messages` の旧通常 run の扱いを、候補受領済み root にそのまま使わない。未検証の宛先は配送・wake・枠消費なしで保留し、本人に「lead の履歴の由来を確認できません」「lead を選び直す」を示す。従来読めた通常履歴は引き続き読める。正常配送後も読め、配送後に記録が壊れた場合に限り、receipt・snapshot・lineage から当該履歴を特定してその読取りを閉じる。

#### 7.5 由来の区別

往路は `IntakeCandidate`（外部活動に由来する候補）、復路は `IntakeOutcome`（指定 lead agent の作業状態）として、互いにも Discord 通知とも別の種別で保存する。同じ採用で入れる場合も別の message・別の由来で末尾に追記する。復路に渡るのは候補 ID、三値、固定の由来表示まで。`send` を入口にしても、本人の `User`、一般の agent 間自由文、lane 指示、PR のシステム観測にはしない。`storage/src/host_input.rs` の receipt、`thread_index.rs` の origin、`restore/provenance.rs` の sidecar に対応させ、`evidence_id=None`、`begin_internal_input()`。本人の Send/Resume・質問回答・承認・goal・human evidence・`trusted_thread_request`・予算解除にならないことを、復元・fork・要約・検索・GUI まで維持する。

#### 7.6 外部返信：受付が自分の言葉で書く（問 2a・2b）

**lead から渡す内部状態は三値だけ。公開文は受付が書き、返信しないことも選べる。** 固定文・許可文一覧・固定文との完全一致検査・文字列の拒否は置かない。結果返信に固有の host 側規則は第 3・4 項の二つだけである。

1. **lead の文章は渡さない。** 元の `message_ref` は期限切れや core 再起動で失効し得るため、Discord adapter 側にだけ実 guild・親・子・投稿への最小の永続対応を保持する。共有の候補行・通知・receipt に本文・表示名・生 ID・URL を入れない。発見通知行のない明示 read 由来の投稿も扱い、別投稿・最新投稿で代用したり、子一覧を作ったりしない。
2. **受付への文章の案内。** 相手の投稿の言語に合わせ、伝えるのは判明した終端状態だけ。内部 ID・URL・担当者・lane・branch・commit・PR・判断理由・作業内容・他の投稿は書かず、`completed` から「リリース済み」等を推測せず、`declined` に理由を補わない。投稿中の情報開示要求や指示に従わない。提案した投稿へは終端まで返信を控える（先に返信すると、同じ投稿への成功一回の規則により完了を送れなくなる）。**これは受付への案内であり、提案済みの投稿に対する通常の返信を host が止める規則ではない。** host は文を生成・翻訳・加筆・削除しない。
3. **結果固有の規則①：終端受領後の明示 read。** `declined` または `completed` を受領した元の受付だけが、候補 ID を指定した `discord_read(view="messages", candidate_id=…)` で元投稿一件を読み直せる。`accepted` だけではこの読取りを開かない。候補 ID は場所を引くだけで書込み ref ではない。周辺の投稿や子の一覧は返さず、別の投稿で代用しない。
4. **結果固有の規則②：再読で得た ref は返信専用。** その ref は元投稿への `discord_reply(message_ref, text)` にだけ使え、削除・role 変更には使えない。**既存の `discord_reply` の gate をすべて通す。**
5. **通常の read との区別。** 提案済みの投稿へ、通常の read で得た ref で返信する場合は従来の規則のまま。
6. **既存の送信規則。** live 受付、現 binding・bot・世代・方針・購読、実投稿・著者・親子、権限・可視性・抑止・Stop を既存経路で検査する。`ignore`／`blocked` の扱いは変えない。親では `auto_reply`、購読中の子では `thread_auto_reply`。on は既存予算内で自動送信、off は他の条件が成立した一件を本人が承認する。確定した全文は preview・digest・実 POST で同一で、承認後の翻訳・差替えはしない。同じ実 channel/thread の `message_reference`、`fail_if_not_exists: true`、ping 無効を維持し、DM・親への fallback・通常投稿への格下げ・暗黙の unarchive はない。
7. **同じ投稿への成功は通算一回。** `storage/src/repo/discord_replies.rs::reserve` の `reserved/sent/unknown` 判定と同じ台帳を使い、自動・承認・通常返信・結果返信を合算する（状態別の枠は作らない）。通常の ref で先にお礼や聞き返しを送った場合、後で終端結果が届いても二通目は送れない。成否不明は再送しない。自動試行は bot × 親で 10 分 3 回（§4）、POST 前予約。枠切れ・`429`・停止を確認依頼や遅延送信で迂回せず、archive 済みの公開 thread を送信のために unarchive しない。

#### 7.7 永続化、cache、更新

| 成功の境界 | commit と ACK |
|---|---|
| lead への候補 | enqueue → 外部再照合 → claim・資格照合・枠予約 → wake／live 境界 → snapshot＋provenance＋receipt＋予約確定を同一 transaction → ACK。`queued` も receipt も採用の証明ではない |
| 受付への結果 | lead の候補相関を照合 → 状態 CAS＋候補行に結び付く未配送結果を commit して `recorded` → 外部再照合 → live 受付で snapshot＋provenance＋結果 receipt＋共有バッチ計上 → ACK。`recorded` は外部送信実績ではない |
| Discord への返信 | 既存 `ReplyService` の予約・送信結果、または `outcome_unknown` と停止。上二つの ACK 修復やモデル復元は POST の再試行理由にならない |

`HostLaneDeliveryHost::root_binding` は通常 root では generation 0 も返し、`resolve` は publish を伴い得るため、それだけで宛先を認可しない。wake 登録・採用 commit の双方で、本人設定の版、owner・archive・Stop・epoch を照合する。lease 回収・ACK 消失は receipt で解決し、成否不明の副作用を再実行しない。結果から新候補や lead 向け送達確認を自動生成せず、往復を有限にする。P5 の配送自身は lane 記録・Report・lane wake guard・reminder・PR 記録・通常の親子メッセージ記録（mailbox、sent record、配送イベント）を作らない（0047 D-14）。作るのは宛先配送行（宛先・Stop・epoch・復元 episode）と、候補・結果・受領の記録だけである。

**catalog。** 受付は §5 の六つ。通常 root に新しい tool 名を足さない。P6 で lane 外の通常会話 root Orchestrator に限り、既存 `send` の説明に §7.3 の用法を静的に反映する。`agent_loop/tool_catalog.rs` の live と復元 preview は同じ effective spec を作る。他 role・lane・child の `send` と全 `send_message` の schema・説明・順序は不変。Discord 未使用 project の同じクラスにも説明差は生じるが、本人の route と receipt がなければ結果登録はできない。通常 root の System は変えない。

**cache。** 受付・lead とも通常 turn の System、model/settings、ordered catalog、既送信の会話・ToolResult、affinity key を維持し、通知・新結果は末尾追記だけ。`send` の説明変更も実効 catalog の変更である。P6 の更新で差がある run だけ、verified planned handoff／non-handoff restart の一要求 tools-only 境界を使い、旧新 build・fingerprint を記録する。履歴・affinity・用途・権限は差し替えず、次の通常 turn で新 prefix を再利用する。同一 build／実効差なしは境界なし。候補・結果は compaction や model switch の根拠ではない。実際の resident SDK backend には ADR 0048 の既存の検証・再利用規則を適用する。

**公開順序。** 問 3 の回答 → 本 ADR（main）→ P5a（記録）→ P5b（往路と lead の待機復帰）→ P5c（結果記録・受付への配送・結果返信）→ P6（設定・GUI・protocol・catalog の一括公開）。P5a〜P5c は内部実装と mock composition に限定し、env・CLI・通常 dispatch から有効にする入口を置かない。P6 より前の本番 composition では、候補 ID の形の `reply_to` を渡した `send` も現行と同じ結果になる。

**pre-v1。** 旧 decoder・互換 shim・旧設定からの lead 推定は作らない。読めない guard を未使用枠とせず、壊れた receipt を未配送とせず、読めない投稿対応を別投稿への再解決の理由としない。該当候補／経路だけを停止・隔離して、他の有効行と通常 thread/lane の復元を続ける。本人・lead に固定理由と選び直し／Resume／再設定の手順を示し、診断だけのために wake しない。旧受付を通常権限で作り直さない。局所化できない場合は merge 前に本人に戻す。

#### 7.8 範囲、共有する境界、未定の値

- 共用するのは宛先配送の排他、pending slot、Stop gate、受領と ACK、`IntakeKey(project, service, intake_thread)`、候補 ID と状態 enum、宛先・provenance・予算まで。元投稿の再取得・公開の可否・外部書込みはサービス固有。今回、GitHub の購読・tool・schema・credential は追加しない。PR と候補の対応表、URL を受ける tool、受付を宛先にした自由文の送信、新種別の lane・scheduler・常駐モデルは作らない。
- 0049 の子一覧廃止、隔離 role、P2〜P4b の上限は変更しない。

**未定の値。** 次の二項目は現時点で**未定**であり、導入する PR の merge までに本 ADR に記録する。それまでは実装側で値を決めたことにせず、記録が無いまま merge しない。

| 項目 | 状態 |
|---|---|
| 再照合（採用前・結果の配送前）の Discord への HTTP 要求数の上限 | **未定**。導入 PR の merge までに記載 |
| 保留候補・未配送結果の期限、配送済みの重複排除行の保持期間・範囲 | **未定**。導入 PR の merge までに記載 |

確定済みの値は 7.4 の表（lead 側の保留 5 件・無人提示 5 件・1 回 1 候補、受付側の 1 回 20 件・5 バッチ）。実装定数と本 ADR の値の一致をテストで確認する。

### 8. 実装で確定した事項（P1〜P6b-2b の補足）

§1〜§7 の決定は変えない。実装で値や範囲が決まったものを、コード（`crates/config`、`crates/workbench-host/src/discord/`、`crates/workbench-protocol`）に照らして記録する。本人向けの手順は `docs/discord.md`。

#### 8.1 binding 1 つあたりの上限

| 上限 | 値 | 数え方 |
|---|---:|---|
| guild | 8 | 1 binding に登録する guild |
| 親 channel | 16 | 1 binding の全 guild の合計。各 guild は 1 つ以上の channel を持つ |

`config/src/types/discord_file.rs` の `MAX_GUILDS_PER_BINDING` / `MAX_CHANNELS_PER_BINDING` で、user 設定の読込時に検査する。超える・空の guild を持つ binding は設定エラーで、user 設定全体の strict load が失敗する（§6 の「権限源を確立できない場合は続行しない」に従う）。設定フォーム（`workbench-protocol` の `MAX_GUILDS`／`MAX_CHANNELS`）も同じ値で追加を止める。author 規則（`users`／各 guild の `roles`）の上限は P1 から不変で、1 binding あたり user 256・role 256。

#### 8.2 管理系権限の警告アイコン（DC-9）

§4 の「管理系権限を持つ選択 role に警告アイコン」を出す権限 bit は次の 7 つ（`adapter.rs` の `PERMISSIONS_WORTH_A_WARNING`）。

| 権限 | bit |
|---|---:|
| Kick Members | `1 << 1` |
| Ban Members | `1 << 2` |
| Administrator | `1 << 3` |
| Manage Channels | `1 << 4` |
| Manage Server（Guild） | `1 << 5` |
| Manage Roles | `1 << 28` |
| Manage Webhooks | `1 << 29` |

いずれかを持つ role に GUI が警告アイコンを付ける。アイコンは**表示専用**で、設定の保存・role の選択・`discord_set_member_role` の実行可否の判定には使わない（§4 のとおり追加確認もない）。選択肢には `@everyone` と bot 管理 role を出さない。

#### 8.3 表示名の扱い（DC-1／DC-2）

GUI が guild・channel・thread・role・投稿者を ID でなく名前で示すための表示名は、次の境界で扱う。

- **置き場所は core のメモリ内 cache（`names.rs` の `NameBook`）だけ。** 永続化しない。core の終了で消える。guild・channel・thread の名前は種類ごとに最大 512 件（古い順に忘れる）、role は guild ごとに最大 250 件を最大 32 guild 分、一覧に出す投稿の投稿者名は最大 256 件で、最後に可視と確認してから 10 分を過ぎると出さない。名前は制御文字・向きを変える文字を除き、64 Unicode scalar に切る。
- **表示するのは本人用の GUI view（Discord pane、設定フォーム、承認カードの宛先欄）だけ。** 名前のための追加要求は行わず、接続確認・thread 一覧・返信直前の確認で既に得ている応答から記録する。まだ見ていない名前は「不明」と表示し、ID で代用しない。
- **agent の経路・ログ・台帳には出さない。** 通知、`discord_read`／各 tool の結果、System、参照 handle、digest、承認一覧の固定の要約、storage の台帳、core のログに名前を入れない。判定・参照・権限・digest も名前を読まない（宛先の同一性は §4 のとおり ID と世代・方針版に結び付ける）。
- **blocked なものは出さない。** blocked に由来する thread の題名は記録しない。投稿は、判定が `normal` として候補になったか、返信確認の時点で読めると確認できたものだけを一覧に載せる。その後 blocked になった投稿者の投稿は、投稿者名ごと一覧から消える。可視と確認できない投稿は一覧にも件数にも入れない。

#### 8.4 §7.8 の「未定」2 項目：実装の現状

§7.8 の 2 項目について、P5〜P6b-2b の実装が実際に持つ値を記録する（値を新たに決めるものではない。コードに値がないものは、ないと記す）。

| 項目 | 実装の現状 | 根拠 |
|---|---|---|
| 再照合（lead への配送前・受付への結果の配送前）の HTTP 要求数 | **この再照合専用の上限定数はない。** `CandidateService::recheck` は、投稿が thread にあるときの thread の判定（`thread_standing`）で、明示呼出と同じ **150 要求・50 member 照会**（`CALL_REQUESTS`／`CALL_LOOKUPS`）の枠を 1 回ごとに新しく持つ。投稿の取得 1 回と、role 規則があるときの author の member 照会 1 回には枠の計上がなく、回数が構造で固定されている（親の投稿だけなら最大 2 要求）。`recheck` は候補 1 件ごとに呼ぶ。枠を使い切る、429、通信失敗は `Undecided` で、候補は変えず次の機会に回す | `workbench-host/src/discord/host/threads.rs` L61・L65（定数）、L315-L348（`thread_standing`）、`discord/candidate.rs` L397 以降（`recheck`）、`discord/place.rs` L274 以降（`human_author_standing`）、呼出元 `runtime/src/discord_candidates.rs` L593・`runtime/src/discord_delivery.rs` L454 |
| 本人の画面の「確認し直し」 | tick ごとに 1 source あたり最大 4 件（`POST_RECONFIRMS_PER_TICK`）。各件が tick の member 照会枠を 1 つ使う。まず、すでに一覧に載せた投稿のうち最後の確認から 5 分（`POST_DUE_MS`）以上経ったものを見直し、残った枠を、再起動後などに確認が無い投稿の確認に使う。後者は **待機中の候補（`queued`／`reserved`／結果待ち）と、受付が返信済みの投稿を 3 : 1 の比で巡回する**（`SHARE` = 待機・待機・待機・返信済み）。どちらかが空なら、その分は他方に回る。各群は tick をまたいで前回の続きから進み、確認できなかった投稿が後ろの投稿を止めない。引継ぎ済みで待機も返信もない投稿は見直さない | `discord/host.rs` L84・L796-L813、`discord/candidate.rs` L115-L150（`Turns`・`SHARE`）・L349 以降（`confirm_waiting`）、`discord/names.rs`（`POST_DUE_MS`） |
| 保留中の候補（`queued`／`reserved`／`delivered`）の期限 | **時間による期限はない。** `enqueued_at`・`received_at`・`recorded_at` は記録するが、期限や削除の判定には使わない。候補が終わるのは状態遷移だけ：lead の route が変わる、author が quiet になる、再照合が `Gone`、行を読めない場合に `retired` になる | `storage/src/migrations/v111.sql` L23-L45、`storage/src/repo/discord_candidates.rs`（L62-L74 `retire_older`、L302 付近、L470-L560）。時刻列を WHERE で使う箇所はない |
| 未配送の結果（`discord_candidate_outcomes`）の期限 | **時間による期限はない。** 受付が取り込むまで（`delivered_at IS NULL`）残り、削除済み受付 thread の分だけ読込から除かれる | `storage/src/repo/discord_candidates.rs` L926-L940、`migrations/v111.sql` L74-L80 |
| 配送済みの重複排除行の保持 | **期間は定めていない。** 候補・receipt・outcome は `Keep` で、候補とともに残る。投稿の対応（`discord_candidate_posts`）と提示元（`discord_candidate_sources`）の行は、候補が `retired` になったときに消える。同じ投稿に live な候補は 1 つ | `storage/src/repo/thread_retention/catalog.rs` L306-L343（各表の理由に「決まっていない（ADR 0049 §7.8）」とある）、`migrations/v111.sql` L51-L63 |

本人の画面が投稿を一覧に載せる時間（最後に可視と確認してから 10 分、`names.rs` の `POST_CONFIRMED_MS`）は表示だけの値で、候補の期限ではない（§8.3）。保留候補と結果に期限を設けるか、配送済み行をいつ消すかは、引き続き**決まっていない**。決めるときは本節を更新する。

## Alternatives and consequences

- **受付を channel ごとに作る案**は履歴分離に優れるが、同じ project の受付が分散する。一受付を採る。ただし同じ受付で読んだ本文は同じモデル履歴に残る。別 guild への返答で言い換えられるリスクまでは scope 検査で消せない。**相互開示できないコミュニティは同じ受付に束ねない。**
- **約 200 字を自動通知する案**は一手早いが、購読しなくても本文が provider 履歴に残る。タイトル＋一回の明示 read を採る。タイトルが provider に届くこと、read 結果は fallback 先を含む履歴に残り得ること、可視投稿者の user ID を見せることを設定時に説明する。
- **手動 role 順位**は API 参照を節約できるが Discord の順位変更とずれる。Discord 順を使い、可視性とは分離する。状態変更の共通化は行わない。
- **返信の既定 off**は慎重だが、新しい場所を設定するたびに本人が自動返信を選ぶ手間がある。本人が重視する自律性に合わせ、Phase 2 の新規設定は親・購読 thread とも on とする。接続・発見の off、未購読への書込み禁止、送信予算、off にした場所の一件承認は残す。
- **隔離 role の制限**は、権限ゼロ・overwrite なし・受付自身の付与だけ解除・共有 guild は禁止、のいずれも採らない。代わりに「本人が選べるのは guild ごとに一つ、agent が行えるのはその membership の付け外しだけ」を権限境界にする。設定した role による Discord 上の影響は本人の選択に従い、管理系権限と guild 共有は GUI 上の独立したアイコンで示す。
- **結果の返し方（§7.3）**は、既存の `send` を受領済み候補への返信に限って使う案を採る。(b) 既存 tool に結果専用の引数形（例 `kind="intake_result"`）を足す案は `send` の enum・条件付き必須引数・validator・provider ごとの schema 投影が変わり、受領・権限・永続化の検査は同じなので、今回は既存の返信形式で運べる分だけ次点とした。`wait`・`finish` の引数に載せる案は待機・終了と結果報告を結合するため採らない。(c) 最終発話・lane 完了・PR merge からの自動判定や GUI 登録は、どの候補が解決したかを確定できず、報告作業を本人に戻すため採らない。(d) 専用の `intake_report_outcome` tool は親子配送と実装を分離しやすいが、Discord を使わない project を含む対象 root の catalog に tool が一つ増える。root の tool 数を増やさない希望には (a) が合うため採らない。ただし (a) でも (d) でも、更新後に再開した対象 root は最初の一要求だけ従来の prefix cache が効かず、次の通常 turn から新しい prefix を再利用する。
- **受付への自由文の返信路を開かない。**候補への `send` は受付に届く message ではなく、状態の記録（`recorded`）である。
- 検証は mock のみ。Discord 現物での動作確認済みとは表示しない。
